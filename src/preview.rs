//! Live previews of windows, shown when hovering over their buttons.

use std::{
    cell::{Cell, RefCell},
    io::Read,
    process::{Child, Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use async_channel::{Receiver, Sender};
use futures::{FutureExt, StreamExt, select_biased};
use waybar_cffi::gtk::{
    self as gtk, cairo,
    gdk::{AnchorHints, Gravity, Rectangle, WindowTypeHint},
    glib,
    pango::EllipsizeMode,
    prelude::{
        BoxExt, Cast, ContainerExt, GtkWindowExt, ImageExt, LabelExt, StyleContextExt, WidgetExt,
        WidgetExtManual,
    },
};
use zbus::{
    Connection, Proxy,
    zvariant::{OwnedObjectPath, Value},
};

use crate::button::add_base_css;

/// The largest a preview can be, in logical pixels.
const MAX_SIZE: (i32, i32) = (320, 200);

/// How long the pointer has to rest on a button before its preview is shown.
const SHOW_DELAY: Duration = Duration::from_millis(400);

/// How long the pointer has to rest on a button if another preview was only just hidden, so that
/// moving along the taskbar switches between previews.
const SWITCH_DELAY: Duration = Duration::from_millis(50);

/// How recently another preview has to have been hidden for [`SWITCH_DELAY`] to apply.
const SWITCH_WINDOW: Duration = Duration::from_millis(400);

/// How much longer to wait for a picture before showing only the title.
const PICTURE_DELAY: Duration = Duration::from_millis(500);

/// How long to wait before capturing a window, so that moving the pointer along the taskbar doesn't
/// capture every window on the way.
const START_DELAY: Duration = Duration::from_millis(50);

/// How long to wait for Niri to start capturing a window.
const START_TIMEOUT: Duration = Duration::from_secs(3);

/// The space between the button and its preview, in logical pixels.
const GAP: i32 = 6;

thread_local! {
    /// When a preview was last hidden.
    static LAST_HIDDEN: Cell<Option<Instant>> = const { Cell::new(None) };

    /// Cached session D-Bus connection reused across preview captures.
    static DBUS_CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

/// A popup with a window's title and a live picture of the window, shown next to its button while
/// the pointer is on it.
///
/// This isn't a tooltip because Gtk puts those at the pointer, where they'd cover the button.
///
/// If the window can't be captured, only the title is shown.
#[derive(Debug, Clone)]
pub struct Preview(Rc<Inner>);

#[derive(Debug)]
struct Inner {
    window_id: u64,
    /// Whether to capture the window, or only show its title.
    pictures: bool,
    button: gtk::Button,
    popup: gtk::Window,
    image: gtk::Image,
    label: gtk::Label,
    window_size: Cell<(i32, i32)>,
    /// The size the popup was when it was last put in place.
    placed_size: Cell<(i32, i32)>,
    /// Ends the current hover when it's dropped.
    hover: RefCell<Option<Sender<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Gtk keeps its own reference to toplevel windows, even unused ones.
        unsafe { self.popup.destroy() };
    }
}

impl Preview {
    pub fn new(window_id: u64, button: &gtk::Button, pictures: bool) -> Self {
        let popup = gtk::Window::new(gtk::WindowType::Popup);
        popup.set_type_hint(WindowTypeHint::Tooltip);
        popup.set_resizable(false);
        // The contents have the visible background, which can have rounded corners, so the window
        // itself has to be see-through.
        popup.style_context().add_class("niri-taskbar-popup");
        add_base_css(&popup);
        popup.set_visual(
            WidgetExt::screen(&popup)
                .and_then(|screen| screen.rgba_visual())
                .as_ref(),
        );
        // The pointer passes straight through, so the popup can't take it from the button.
        popup.input_shape_combine_region(Some(&cairo::Region::create()));

        let contents = gtk::Box::new(gtk::Orientation::Vertical, 6);
        contents.style_context().add_class("niri-taskbar-preview");
        add_base_css(&contents);
        // This leaves a gap whichever side of the button the popup ends up on.
        contents.set_margin_top(GAP);
        contents.set_margin_bottom(GAP);
        popup.add(&contents);

        let label = gtk::Label::new(None);
        label.set_ellipsize(EllipsizeMode::End);
        label.set_max_width_chars(36);
        contents.pack_start(&label, false, false, 0);

        // This stays hidden until there's a picture to show.
        let image = gtk::Image::new();
        contents.pack_start(&image, false, false, 0);

        label.show();
        contents.show();

        Self(Rc::new(Inner {
            window_id,
            pictures,
            button: button.clone(),
            popup,
            image,
            label,
            window_size: Cell::new((0, 0)),
            placed_size: Cell::default(),
            hover: RefCell::default(),
        }))
    }

    pub fn set_title(&self, title: Option<&str>) {
        self.0.label.set_text(title.unwrap_or_default());
    }

    pub fn set_window_size(&self, size: (i32, i32)) {
        self.0.window_size.set(size);
    }

    /// Handles the pointer moving onto the button: captures the window, and shows the popup once
    /// the pointer has rested there for a bit.
    pub fn enter(&self) {
        let (tx, left) = async_channel::bounded(1);
        self.0.hover.replace(Some(tx));

        let switching = LAST_HIDDEN
            .get()
            .is_some_and(|hidden| hidden.elapsed() < SWITCH_WINDOW);
        let delay = if switching { SWITCH_DELAY } else { SHOW_DELAY };
        // Whether the popup can be shown as soon as there's a picture.
        let due = Rc::new(Cell::new(false));

        let inner = Rc::downgrade(&self.0);
        glib::spawn_future_local({
            let (due, left) = (due.clone(), left.clone());
            async move {
                if !rest(delay, &left).await {
                    return;
                }
                due.set(true);

                let waiting = inner
                    .upgrade()
                    .is_some_and(|inner| inner.pictures && !inner.image.get_visible());
                if waiting && !rest(PICTURE_DELAY, &left).await {
                    return;
                }
                if let Some(inner) = inner.upgrade() {
                    inner.show();
                }
            }
        });

        if self.0.pictures {
            self.capture(left, due);
        }
    }

    /// Handles the pointer leaving the button, or anything else that should hide the popup.
    pub fn leave(&self) {
        self.0.hover.take();
        if self.0.popup.get_visible() {
            self.0.popup.hide();
            LAST_HIDDEN.set(Some(Instant::now()));
        }
    }

    /// Keeps the picture up to date until the pointer leaves. The last picture is kept, to show
    /// next time until there's a new one.
    fn capture(&self, left: Receiver<()>, due: Rc<Cell<bool>>) {
        let scale = self.0.button.scale_factor();
        let Some((width, height)) = fit(self.0.window_size.get(), MAX_SIZE)
            .map(|(width, height)| (width * scale, height * scale))
        else {
            return;
        };

        let inner = Rc::downgrade(&self.0);
        let window_id = self.0.window_id;
        glib::spawn_future_local(async move {
            if !rest(START_DELAY, &left).await {
                return;
            }

            let show = |frame| {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                match surface(frame, width, height, scale) {
                    Ok(surface) => {
                        inner.image.set_from_surface(Some(&surface));
                        inner.image.show();
                        if due.get() {
                            inner.show();
                        }
                    }
                    Err(e) => tracing::warn!(%e, window_id, "error drawing window preview"),
                }
            };
            if let Err(e) = capture(window_id, (width, height), &left, show).await {
                tracing::warn!(%e, window_id, "cannot capture window preview");
            }
        });
    }
}

impl Inner {
    /// Shows the popup centred next to the button, if it isn't already there.
    fn show(&self) {
        if self.label.text().is_empty() && !self.image.get_visible() {
            return;
        }

        let (_, size) = self.popup.preferred_size();
        let size = (size.width, size.height);
        if self.popup.get_visible() {
            if self.placed_size.get() == size {
                return;
            }
            // Popups can't be moved once they're shown, and this one is no longer centred.
            self.popup.hide();
        }

        let Some(bar) = self
            .button
            .toplevel()
            .and_then(|toplevel| toplevel.downcast::<gtk::Window>().ok())
        else {
            return;
        };
        let Some((x, y)) = self.button.translate_coordinates(&bar, 0, 0) else {
            return;
        };

        self.popup.set_transient_for(Some(&bar));
        self.popup.realize();
        self.popup.resize(size.0.max(1), size.1.max(1));
        let Some(window) = self.popup.window() else {
            return;
        };

        // Above the button, or below it if the taskbar is at the top of the screen.
        window.move_to_rect(
            &Rectangle::new(
                x,
                y,
                self.button.allocated_width(),
                self.button.allocated_height(),
            ),
            Gravity::North,
            Gravity::South,
            AnchorHints::FLIP_Y | AnchorHints::SLIDE_X,
            0,
            0,
        );
        self.placed_size.set(size);
        self.popup.show();
    }
}

/// Waits for the given time, and returns whether the pointer is still on the button after it.
async fn rest(delay: Duration, left: &Receiver<()>) -> bool {
    select_biased! {
        _ = left.recv().fuse() => false,
        _ = glib::timeout_future(delay).fuse() => true,
    }
}

/// Scales a size down to fit within `max`, keeping its aspect ratio.
///
/// Returns `None` if the size is empty.
fn fit((width, height): (i32, i32), max: (i32, i32)) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }

    let scale = (f64::from(max.0) / f64::from(width))
        .min(f64::from(max.1) / f64::from(height))
        .min(1.0);
    let scaled = |length: i32| ((f64::from(length) * scale).round() as i32).max(1);
    Some((scaled(width), scaled(height)))
}

/// Wraps a frame of premultiplied BGRA pixels in a surface.
fn surface(
    frame: Vec<u8>,
    width: i32,
    height: i32,
    scale: i32,
) -> Result<cairo::ImageSurface, cairo::Error> {
    let surface = cairo::ImageSurface::create_for_data(
        frame,
        cairo::Format::ARgb32,
        width,
        height,
        width * 4,
    )?;
    surface.set_device_scale(scale.into(), scale.into());
    Ok(surface)
}

async fn session_connection() -> zbus::Result<Connection> {
    if let Some(conn) = DBUS_CONNECTION.with_borrow(Clone::clone) {
        return Ok(conn);
    }
    let conn = Connection::session().await?;
    DBUS_CONNECTION.set(Some(conn.clone()));
    Ok(conn)
}

/// Captures a window until `left` is closed, calling `show` with each frame.
///
/// Niri's own screenshot action isn't suitable for this, since it replaces the clipboard's contents
/// and shows a notification. Instead, this uses the interface Niri provides for screencasts.
async fn capture(
    window_id: u64,
    size: (i32, i32),
    left: &Receiver<()>,
    show: impl Fn(Vec<u8>),
) -> anyhow::Result<()> {
    let conn = session_connection().await?;
    let screencast = proxy(&conn, "/org/gnome/Mutter/ScreenCast", "").await?;
    let path: OwnedObjectPath = match screencast
        .call("CreateSession", &(Properties::new(),))
        .await
    {
        Ok(path) => path,
        Err(e) => {
            // Drop the cached connection in case it was closed or reset.
            DBUS_CONNECTION.set(None);
            return Err(e.into());
        }
    };
    let session = proxy(&conn, path, ".Session").await?;

    // From here on, the session has to be left, whatever happens.
    let result = stream(&conn, &session, window_id, size, left, show).await;
    if let Err(e) = session.call::<_, _, ()>("Stop", &()).await {
        // This is expected if the window was closed, since that also ends the session.
        tracing::debug!(%e, window_id, "error stopping screencast session");
    }
    result
}

type Properties<'a> = std::collections::HashMap<&'a str, Value<'a>>;

async fn proxy<'a, P>(conn: &Connection, path: P, interface: &str) -> zbus::Result<Proxy<'a>>
where
    P: TryInto<zbus::zvariant::ObjectPath<'a>>,
    P::Error: Into<zbus::Error>,
{
    Proxy::new(
        conn,
        "org.gnome.Mutter.ScreenCast",
        path,
        format!("org.gnome.Mutter.ScreenCast{interface}"),
    )
    .await
}

async fn stream(
    conn: &Connection,
    session: &Proxy<'_>,
    window_id: u64,
    size: (i32, i32),
    left: &Receiver<()>,
    show: impl Fn(Vec<u8>),
) -> anyhow::Result<()> {
    let path: OwnedObjectPath = session
        .call(
            "RecordWindow",
            &(Properties::from([("window-id", Value::from(window_id))]),),
        )
        .await?;
    let stream = proxy(conn, path, ".Stream").await?;
    let mut added = stream.receive_signal("PipeWireStreamAdded").await?;
    session.call::<_, _, ()>("Start", &()).await?;

    let node: u32 = select_biased! {
        _ = left.recv().fuse() => return Ok(()),
        message = added.next().fuse() => match message {
            Some(message) => message.body().deserialize()?,
            None => anyhow::bail!("lost connection to Niri"),
        },
        _ = glib::timeout_future(START_TIMEOUT).fuse() => {
            anyhow::bail!("timed out waiting for Niri to start the screencast")
        }
    };

    let (_pipeline, frames) = Pipeline::new(node, size)?;
    let mut shown = false;
    loop {
        select_biased! {
            _ = left.recv().fuse() => return Ok(()),
            frame = frames.recv().fuse() => match frame {
                Ok(frame) => {
                    shown = true;
                    show(frame);
                }
                // The window was closed.
                Err(_) if shown => return Ok(()),
                Err(_) => anyhow::bail!("GStreamer left without producing a picture"),
            },
        }
    }
}

/// A GStreamer process that turns a PipeWire stream into frames we can draw.
///
/// Niri only provides frames as GPU buffers, in whatever layout the driver prefers, so they have to
/// be read back with OpenGL. Doing that in another process keeps it from affecting Waybar.
struct Pipeline(Child);

impl Pipeline {
    /// Starts the process, which will send frames of premultiplied BGRA pixels.
    fn new(node: u32, (width, height): (i32, i32)) -> anyhow::Result<(Self, Receiver<Vec<u8>>)> {
        // The scaler only handles RGBA, and only looks at the nearest few pixels, so scaling in two
        // steps keeps text from turning into noise.
        let caps = |format: &str, scale: i32| {
            format!(
                "video/x-raw(memory:GLMemory),format={format},width={},height={}",
                width * scale,
                height * scale
            )
        };
        let mut child = Command::new("gst-launch-1.0")
            .arg("-q")
            .args(["pipewiresrc", &format!("path={node}")])
            .args(["!", "glupload", "!", "glcolorconvert"])
            .args(["!", "glcolorscale", "!", &caps("RGBA", 2)])
            .args(["!", "glcolorscale", "!", &caps("RGBA", 1)])
            .args(["!", "glcolorconvert", "!", &caps("BGRA", 1)])
            .args(["!", "gldownload", "!", "fdsink", "fd=1", "sync=false"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Errors end up in the same place as our own logs.
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| anyhow::anyhow!("cannot run gst-launch-1.0: {e}"))?;

        let stdout = child.stdout.take();
        let pipeline = Self(child);
        let mut stdout = stdout.ok_or_else(|| anyhow::anyhow!("no output from GStreamer"))?;

        let (tx, rx) = async_channel::bounded(1);
        let len = width as usize * height as usize * 4;
        std::thread::spawn(move || {
            loop {
                let mut frame = vec![0; len];
                // This fails once the process exits.
                if stdout.read_exact(&mut frame).is_err() {
                    break;
                }
                // If the last frame hasn't been drawn yet, there's no point in drawing it now.
                if tx.force_send(frame).is_err() {
                    break;
                }
            }
        });

        Ok((pipeline, rx))
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // The process is killed outright, so waiting for it doesn't take any time to speak of.
        if let Err(e) = self.0.kill().and_then(|()| self.0.wait()) {
            tracing::warn!(%e, "error stopping GStreamer");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_keep_the_aspect_ratio() {
        assert_eq!(fit((1920, 1080), (320, 200)), Some((320, 180)));
        assert_eq!(fit((1000, 2000), (320, 200)), Some((100, 200)));
        assert_eq!(fit((10000, 10), (320, 200)), Some((320, 1)));
    }

    #[test]
    fn small_windows_are_not_enlarged() {
        assert_eq!(fit((100, 50), (320, 200)), Some((100, 50)));
    }

    #[test]
    fn empty_windows_have_no_preview() {
        assert_eq!(fit((0, 100), (320, 200)), None);
        assert_eq!(fit((100, -1), (320, 200)), None);
    }

    /// Captures the window with the ID in `PREVIEW_WINDOW_ID` from the running Niri session.
    #[test]
    #[ignore = "needs a running Niri session"]
    fn captures_a_real_window() {
        let id = std::env::var("PREVIEW_WINDOW_ID").unwrap().parse().unwrap();
        let context = glib::MainContext::new();
        let (tx, left) = async_channel::bounded(1);
        let tx = RefCell::new(Some(tx));
        let frames = RefCell::new(Vec::new());

        context
            .with_thread_default(|| {
                context.block_on(capture(id, (320, 200), &left, |frame| {
                    frames.borrow_mut().push(frame);
                    if frames.borrow().len() == 5 {
                        tx.take();
                    }
                }))
            })
            .unwrap()
            .unwrap();

        let frames = frames.into_inner();
        assert_eq!(frames.len(), 5);
        assert!(frames.iter().all(|frame| frame.len() == 320 * 200 * 4));
        assert!(frames[4].iter().any(|&byte| byte != 0));
    }
}
