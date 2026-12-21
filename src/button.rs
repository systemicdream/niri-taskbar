use std::{
    cell::{Cell, RefCell},
    fmt::Debug,
    path::PathBuf,
    rc::Rc,
};

use waybar_cffi::gtk::{
    self as gtk, Border, CssProvider, IconLookupFlags, IconSize, IconTheme, ReliefStyle,
    StateFlags,
    gdk::{EventButton, EventMask},
    gdk_pixbuf::Pixbuf,
    glib::{self, Propagation},
    prelude::{
        BinExt, BoxExt, ButtonExt, Cast, ContainerExt, CssProviderExt, GdkPixbufExt, IconThemeExt,
        ImageExt, IsA, OverlayExt, StyleContextExt, WidgetExt, WidgetExtManual,
    },
};

use crate::state::{Event, State};

/// A taskbar button.
pub struct Button {
    app_id: Option<String>,
    button: gtk::Button,
    drag: Rc<Drag>,
    state: State,
}

/// How a button is laid out within its column.
///
/// This is kept in the button's style classes, so that it can be read from any button widget and
/// styled, and so that dragging can swap the halves of a split column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// The only window in its column.
    Single,
    /// One of three or more windows in a column, which are stacked in horizontal bands.
    Stacked,
    /// The top of two windows in a column, which get a triangle each, split diagonally.
    TopLeft,
    /// The bottom of two windows in a column.
    BottomRight,
}

impl Layout {
    const CLASSES: [&str; 3] = ["stacked", "top-left", "bottom-right"];

    /// The share of the button's height that an icon gets in a triangle.
    ///
    /// Icons sit in their triangle's corner, and only their inner corner is cut off by the
    /// diagonal, which is usually transparent anyway.
    const CORNER_ICON_SCALE: f64 = 0.7;

    /// Reads the layout of a button.
    pub fn of(button: &impl IsA<gtk::Widget>) -> Self {
        let context = button.style_context();
        if context.has_class("top-left") {
            Self::TopLeft
        } else if context.has_class("bottom-right") {
            Self::BottomRight
        } else if context.has_class("stacked") {
            Self::Stacked
        } else {
            Self::Single
        }
    }

    fn class(self) -> Option<&'static str> {
        match self {
            Self::Single => None,
            Self::Stacked => Some("stacked"),
            Self::TopLeft => Some("top-left"),
            Self::BottomRight => Some("bottom-right"),
        }
    }

    fn is_corner(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomRight)
    }

    fn opposite(self) -> Self {
        match self {
            Self::TopLeft => Self::BottomRight,
            Self::BottomRight => Self::TopLeft,
            other => other,
        }
    }

    /// Sets the layout of a button: its classes, how its icon is aligned, and the area that
    /// responds to the pointer.
    fn apply(self, button: &gtk::Button) {
        let context = button.style_context();
        for class in Self::CLASSES {
            context.remove_class(class);
        }
        if let Some(class) = self.class() {
            context.add_class(class);
        }

        align_image(button);
        update_input_shape(button);
        button.queue_draw();
    }

    /// Returns the range of x within a triangle of a `width` by `height` button on row `y`.
    fn row(self, y: i32, width: i32, height: i32) -> (i32, i32) {
        let diagonal = width - (y * width + height / 2) / height.max(1);
        match self {
            Self::TopLeft => (0, diagonal),
            Self::BottomRight => (diagonal, width),
            _ => (0, width),
        }
    }
}

/// Aligns a button's icon to its corner, if it has one.
fn align_image(button: &gtk::Button) {
    let (halign, valign) = match Layout::of(button) {
        Layout::TopLeft => (gtk::Align::Start, gtk::Align::Start),
        Layout::BottomRight => (gtk::Align::End, gtk::Align::End),
        _ => (gtk::Align::Center, gtk::Align::Center),
    };

    // The image may be wrapped in other widgets inside the button, which also need aligning.
    let mut widget = button.image();
    while let Some(current) = widget {
        if current == *button.upcast_ref::<gtk::Widget>() {
            break;
        }
        current.set_halign(halign);
        current.set_valign(valign);
        widget = current.parent();
    }
}

/// Limits the part of a button that responds to the pointer to its triangle, if it has one.
///
/// Only the bottom right button of a split column needs this: it lies on top of the top left
/// button in an overlay, which gives it its own window that can be shaped. Pointer events outside
/// the shape fall through to the top left button underneath.
fn update_input_shape(button: &gtk::Button) {
    if button
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Overlay>().ok())
        .is_none()
    {
        return;
    }
    let Some(window) = button.window() else {
        return;
    };

    let layout = Layout::of(button);
    let (width, height) = (button.allocated_width(), button.allocated_height());
    let region = gtk::cairo::Region::create();
    for y in 0..height {
        let (left, right) = layout.row(y, width, height);
        if right > left {
            let _ =
                region.union_rectangle(&gtk::cairo::RectangleInt::new(left, y, right - left, 1));
        }
    }
    window.input_shape_combine_region(&region, 0, 0);
}

/// Returns the buttons of a column, from the top of the column to the bottom.
pub fn column_buttons(column: &gtk::Widget) -> Vec<gtk::Button> {
    let mut buttons: Vec<gtk::Button> = Vec::new();
    if let Some(column) = column.downcast_ref::<gtk::Container>() {
        for child in column.children() {
            if let Ok(button) = child.clone().downcast::<gtk::Button>() {
                buttons.push(button);
            } else if let Some(stack) = child.downcast_ref::<gtk::Container>() {
                buttons.extend(
                    stack
                        .children()
                        .into_iter()
                        .filter_map(|child| child.downcast::<gtk::Button>().ok()),
                );
            }
        }
    }

    // A split column's buttons are wherever they were put, but their layout says which is on top.
    if buttons.iter().any(|button| Layout::of(button).is_corner()) {
        buttons.sort_by_key(|button| Layout::of(button) != Layout::TopLeft);
    }
    buttons
}

/// Finds the nearest ancestor of a widget with the given style class.
fn ancestor_with_class(widget: &impl IsA<gtk::Widget>, class: &str) -> Option<gtk::Widget> {
    let mut current = widget.parent();
    while let Some(widget) = current {
        if widget.style_context().has_class(class) {
            return Some(widget);
        }
        current = widget.parent();
    }
    None
}

/// The state of a drag of a button.
#[derive(Debug, Default)]
struct Drag {
    /// Where the primary button was pressed, relative to the button.
    start: Cell<Option<(f64, f64)>>,
    /// Whether the pointer has moved far enough for this to be a drag.
    active: Cell<bool>,
    /// Set briefly after a drag, so that releasing the button doesn't also count as a click.
    suppress_click: Cell<bool>,
    /// The copy of the button that follows the pointer during a drag.
    ghost: RefCell<Option<Ghost>>,
}

/// A copy of a dragged button that follows the pointer.
///
/// The real button can't follow the pointer itself: it has to stay in the taskbar's box, which
/// lays its children out side by side, and moving it to another container would lose the pointer
/// grab that the drag relies on. Instead, the real button is hidden in place, leaving a gap where
/// the window will go, and this copy floats above the taskbar in an overlay.
#[derive(Debug)]
struct Ghost {
    button: gtk::Button,
    overlay: gtk::Overlay,
    width: i32,
    height: i32,
}

impl Ghost {
    fn new(button: &gtk::Button) -> Option<Self> {
        let overlay = ancestor_with_class(button, "niri-taskbar-overlay")?
            .downcast::<gtk::Overlay>()
            .ok()?;
        let (left, top) = button.translate_coordinates(&overlay, 0, 0)?;
        let width = button.allocated_width();
        let height = button.allocated_height();

        let ghost = gtk::Button::new();
        ghost.set_always_show_image(true);
        ghost.set_relief(ReliefStyle::None);
        BUTTON_CSS_PROVIDER.with(|provider| {
            ghost
                .style_context()
                .add_provider(provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        });

        // Look the same as the real button, including any classes from app rules.
        for class in button.style_context().list_classes() {
            ghost.style_context().add_class(&class);
        }
        ghost.style_context().add_class("dragging");
        if let Some(image) = button
            .image()
            .and_then(|image| image.downcast::<gtk::Image>().ok())
        {
            let copy = match image.surface() {
                Some(surface) => gtk::Image::from_surface(Some(&surface)),
                None => gtk::Image::from_icon_name(image.icon_name().as_deref(), IconSize::Button),
            };
            ghost.set_image(Some(&copy));
        }

        ghost.set_size_request(width, height);
        ghost.set_halign(gtk::Align::Start);
        ghost.set_valign(gtk::Align::Start);

        overlay.add_overlay(&ghost);
        overlay.set_overlay_pass_through(&ghost, true);
        ghost.show_all();
        button.set_opacity(0.0);

        let ghost = Self {
            button: ghost,
            overlay,
            width,
            height,
        };
        ghost.move_to(left, top);
        Some(ghost)
    }

    /// Moves the ghost so its top left corner is at (`x`, `y`) in the overlay, keeping it within
    /// the taskbar.
    fn move_to(&self, x: i32, y: i32) {
        let x = x.clamp(0, (self.overlay.allocated_width() - self.width).max(0));
        let y = y.clamp(0, (self.overlay.allocated_height() - self.height).max(0));
        self.button.set_margin_start(x);
        self.button.set_margin_top(y);
    }

    fn remove(self, button: &gtk::Button) {
        self.overlay.remove(&self.button);
        button.set_opacity(1.0);
    }
}

impl Debug for Button {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Button")
            .field("app_id", &self.app_id)
            .finish()
    }
}

// These have to be declared as thread locals because Gtk objects are (generally) not Send.
// Practically, we're likely to be doing everything from the main thread anyway, but Glib can
// figure that out.
thread_local! {
    static BUTTON_CSS_PROVIDER: CssProvider = {
        let css = CssProvider::new();
        if let Err(e) = css.load_from_data(include_bytes!("style.css")) {
            tracing::error!(%e, "CSS parse error");
        }

        css
    };

    static ICON_THEME: IconTheme = {
        IconTheme::default().unwrap_or_default()
    }
}

impl Button {
    /// Instantiates a new button, including creating a new Gtk button internally.
    #[tracing::instrument(level = "TRACE", fields(app_id = &window.app_id))]
    pub fn new(state: &State, window: &niri_ipc::Window) -> Self {
        let state = state.clone();

        // Set up the basic image button.
        //
        // Note that we don't actually set the image here: we need to know the size before doing so
        // in order to load the most appropriate icon from the icon theme, and we won't know that
        // until we get an actual size allocation.
        let button = gtk::Button::new();
        button.set_always_show_image(true);
        button.set_relief(ReliefStyle::None);

        // Provide the base CSS for each button that users can then extend.
        BUTTON_CSS_PROVIDER.with(|provider| {
            button
                .style_context()
                .add_provider(provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        });

        let app_id = window.app_id.clone();
        let icon_path = app_id
            .as_deref()
            .and_then(|id| state.icon_cache().lookup(id));

        let button = Self {
            app_id,
            button,
            drag: Rc::default(),
            state,
        };

        // Set up our event handlers. It's easier to do this with self already available.
        button.connect_click_handler(window.id);
        button.connect_drag_handlers(window.id);
        button.connect_triangle_handlers();
        button.connect_size_allocate(icon_path);

        button
    }

    /// Sets whether the window represented by this button is currently focused.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_focus(&self, focus: bool) {
        let context = self.button.style_context();

        if focus {
            context.add_class("focused");
            context.remove_class("urgent");
        } else {
            context.remove_class("focused");
        }
    }

    /// Sets the window title.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_title(&self, title: Option<&str>) {
        self.button.set_tooltip_text(title);

        // Apply any app styling rules.
        if let Some(app_id) = &self.app_id {
            if let Some(title) = title {
                let config = self.state.config();
                let context = self.button.style_context();

                // First, remove all the possible classes for this app.
                for class in config.app_classes(app_id) {
                    context.remove_class(class);
                }

                // Now add the classes that actually do match.
                for class in config.app_matches(app_id, title) {
                    context.add_class(class);
                }
            }
        }
    }

    /// Sets the window to urgent: that is, needing attention.
    ///
    /// This state is automatically cleared the next time the window is focused.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_urgent(&self) {
        self.button.style_context().add_class("urgent");
    }

    /// Sets how the button is laid out within its column.
    pub fn set_layout(&self, layout: Layout) {
        let old = Layout::of(&self.button);
        if old == layout {
            return;
        }
        layout.apply(&self.button);

        // The icon is sized to fit the button, but the button can't shrink below the icon's
        // current size, so an old icon could make the column (and the bar) grow. Without an icon,
        // the button is sized from the bar, and the icon is reloaded to fit that. Swapping
        // corners doesn't change the size.
        if old.is_corner() != layout.is_corner()
            || (old == Layout::Stacked) != (layout == Layout::Stacked)
        {
            self.button.set_image(None::<&gtk::Widget>);
        }
    }

    /// Returns whether this button is currently being dragged.
    pub fn is_dragging(&self) -> bool {
        self.drag.active.get()
    }

    /// Returns the actual [`gtk::Button`] widget.
    pub fn widget(&self) -> &gtk::Button {
        &self.button
    }

    fn connect_click_handler(&self, window_id: u64) {
        let state = self.state.clone();

        let drag = self.drag.clone();

        self.button.connect_clicked(move |_| {
            if drag.suppress_click.get() {
                return;
            }

            if let Err(e) = state.niri().activate_window(window_id) {
                tracing::warn!(%e, id = window_id, "error trying to activate window");
            }
        });
    }

    /// Draws and shapes the button as a triangle when it shares a split column.
    fn connect_triangle_handlers(&self) {
        // Gtk restores the drawing state after each draw handler, so a clip set here wouldn't
        // apply to the button drawing itself afterwards. Instead, a triangle button is drawn here,
        // the same way the button would draw itself: background, frame, then its icon.
        self.button.connect_draw(|button, cr| {
            let layout = Layout::of(button);
            if layout.is_corner() {
                let (width, height) = (
                    f64::from(button.allocated_width()),
                    f64::from(button.allocated_height()),
                );
                match layout {
                    Layout::TopLeft => {
                        cr.move_to(0.0, 0.0);
                        cr.line_to(width, 0.0);
                        cr.line_to(0.0, height);
                    }
                    _ => {
                        cr.move_to(width, 0.0);
                        cr.line_to(width, height);
                        cr.line_to(0.0, height);
                    }
                }
                cr.close_path();
                cr.clip();

                let context = button.style_context();
                gtk::render_background(&context, cr, 0.0, 0.0, width, height);
                gtk::render_frame(&context, cr, 0.0, 0.0, width, height);
                if let Some(child) = button.child() {
                    button.propagate_draw(&child, cr);
                }
                return Propagation::Stop;
            }
            Propagation::Proceed
        });

        self.button
            .connect_size_allocate(|button, _| update_input_shape(button));
    }

    /// Lets the button be dragged along the taskbar to move its window.
    ///
    /// While the button is dragged, it's moved within the taskbar to follow the pointer; when it's
    /// dropped, [`Event::WindowDropped`] is sent so the window can be moved to match.
    fn connect_drag_handlers(&self, window_id: u64) {
        // Without this, the button only gets motion events when the pointer enters or leaves it.
        self.button.add_events(EventMask::BUTTON_MOTION_MASK);

        let drag = self.drag.clone();
        self.button.connect_button_press_event(move |_, event| {
            if event.button() == 1 {
                drag.start.set(Some(event.position()));
            }
            Propagation::Proceed
        });

        let drag = self.drag.clone();
        self.button
            .connect_motion_notify_event(move |button, event| {
                let Some((start_x, start_y)) = drag.start.get() else {
                    return Propagation::Proceed;
                };

                if !drag.active.get() {
                    // The button hasn't moved yet, so this is relative to the same place as the
                    // press.
                    let (x, y) = event.position();
                    if !button.drag_check_threshold(
                        start_x as i32,
                        start_y as i32,
                        x as i32,
                        y as i32,
                    ) {
                        return Propagation::Proceed;
                    }

                    tracing::debug!(window_id, "drag started");
                    drag.active.set(true);
                    drag.ghost.replace(Ghost::new(button));
                }

                let ghost = drag.ghost.borrow();
                let Some(ghost) = ghost.as_ref() else {
                    return Propagation::Stop;
                };

                // Keep the point the button was grabbed at under the pointer.
                let (x, y) = event.position();
                let Some((x, y)) = button.translate_coordinates(&ghost.overlay, x as i32, y as i32)
                else {
                    return Propagation::Stop;
                };
                let (left, top) = (x - start_x as i32, y - start_y as i32);
                ghost.move_to(left, top);

                // Move the real (invisible) button to the slot the ghost is over, so the other
                // buttons make room for it: sideways, its whole column moves among the columns,
                // and up or down, it moves within its column. This uses where the ghost would be
                // if it could leave the taskbar: it stops level with the end buttons, and dragging
                // further should still count as passing them.
                let (centre_x, centre_y) = (left + ghost.width / 2, top + ghost.height / 2);
                let column = ancestor_with_class(button, "column");
                let container = column
                    .as_ref()
                    .and_then(|column| column.parent())
                    .and_then(|parent| parent.downcast::<gtk::Box>().ok());
                if let (Some(column), Some(container)) = (column, container) {
                    let index = container
                        .children()
                        .iter()
                        .filter(|child| *child != column.upcast_ref::<gtk::Widget>())
                        .filter(|child| {
                            let width = child.allocated_width();
                            child
                                .translate_coordinates(&ghost.overlay, width / 2, 0)
                                .is_some_and(|(x, _)| x < centre_x)
                        })
                        .count();
                    container.reorder_child(&column, index as i32);

                    let layout = Layout::of(button);
                    if layout.is_corner() {
                        // In a split column, dragging up or down swaps the halves. Only vertical
                        // movement counts, since the column itself follows the ghost sideways, and
                        // the ghost has to move a quarter of the way past the middle, so that the
                        // halves don't swap back and forth around it.
                        if let Some((_, y)) = column.translate_coordinates(&ghost.overlay, 0, 0) {
                            let down = f64::from(centre_y - y)
                                / f64::from(column.allocated_height().max(1));
                            let wanted = if down < 0.25 {
                                Layout::TopLeft
                            } else if down > 0.75 {
                                Layout::BottomRight
                            } else {
                                layout
                            };
                            if wanted != layout {
                                for other in column_buttons(&column) {
                                    let other_layout = Layout::of(&other);
                                    other_layout.opposite().apply(&other);
                                }
                            }
                        }
                    } else if let Some(stack) = button
                        .parent()
                        .and_then(|parent| parent.downcast::<gtk::Box>().ok())
                    {
                        let index = stack
                            .children()
                            .iter()
                            .filter(|child| *child != button.upcast_ref::<gtk::Widget>())
                            .filter(|child| {
                                let height = child.allocated_height();
                                child
                                    .translate_coordinates(&ghost.overlay, 0, height / 2)
                                    .is_some_and(|(_, y)| y < centre_y)
                            })
                            .count();
                        stack.reorder_child(button, index as i32);
                    }
                }

                Propagation::Stop
            });

        let drag = self.drag.clone();
        let state = self.state.clone();
        let finish = move |button: &gtk::Button| {
            drag.start.set(None);
            if drag.active.replace(false) {
                if let Some(ghost) = drag.ghost.take() {
                    ghost.remove(button);
                }

                // Releasing the button will also emit a click straight after this, which we
                // don't want.
                drag.suppress_click.set(true);
                let drag = drag.clone();
                glib::idle_add_local_once(move || drag.suppress_click.set(false));

                state.send_event(Event::WindowDropped(window_id));
            }
        };

        let release = finish.clone();
        self.button
            .connect_button_release_event(move |button, event: &EventButton| {
                if event.button() == 1 {
                    release(button);
                }
                Propagation::Proceed
            });

        // If something else takes the pointer mid-drag, we won't get a release.
        self.button.connect_grab_broken_event(move |widget, _| {
            if let Some(button) = widget.downcast_ref::<gtk::Button>() {
                finish(button);
            }
            Propagation::Proceed
        });
    }

    #[tracing::instrument(level = "TRACE")]
    fn connect_size_allocate(&self, icon_path: Option<PathBuf>) {
        let last_size = RefCell::new(None);

        self.button
            .connect_size_allocate(move |button, allocation| {
                // Figure out if we actually need to redraw, since it's relatively expensive.
                //
                // The first condition is pretty easy: is there an image on the button? If not,
                // then it's the first draw, and we have no choice but to draw.
                let mut must_redraw = button.image().is_none();

                // Otherwise, let's check if the size allocation has changed since the last time
                // this was called.
                if !must_redraw {
                    if let Some(last_size) = last_size.take() {
                        if &last_size != allocation {
                            must_redraw = true;
                        }
                    } else {
                        must_redraw = true;
                    }

                    last_size.replace(Some(*allocation));
                }

                if must_redraw {
                    // Calculate the actual image size we need.
                    //
                    // Gtk3 doesn't provide a useful way to get the actual inner size of the
                    // element after applying style rules, so we have to do that here, otherwise we
                    // may draw the image too big and cause the container to grow. (Which will then
                    // result in another size allocate signal, which will result in another
                    // recalculation, which then results in your taskbar taking up your entire
                    // display within a few seconds.)
                    //
                    // Blindly using StateFlags::NORMAL probably isn't actually the right
                    // behaviour, but it's the best we've got for now.
                    //
                    // Note that we have to do this _after_ we figure out if we need to redraw:
                    // calculating the style information is apparently expensive enough that Gtk
                    // essentially busy-waits, which (a) burns CPU, and (b) means that :hover
                    // styles don't get applied. What that means in practice is that, if waybar's
                    // dynamically reloading CSS feature is enabled, sizing changes won't be
                    // applied after the button is first rendered.
                    //
                    // That seems to be the price we have to pay, though, so here we are.
                    let context = button.style_context();
                    let border = context.border(StateFlags::NORMAL);
                    let margin = context.margin(StateFlags::NORMAL);
                    let padding = context.padding(StateFlags::NORMAL);

                    let mut size = allocation.height()
                        - border.vertical_size()
                        - margin.vertical_size()
                        - padding.vertical_size();
                    if Layout::of(button).is_corner() {
                        size = (f64::from(size) * Layout::CORNER_ICON_SCALE) as i32;
                    }

                    // Now we know the size, we can actually load the image.
                    let image =
                        Self::icon_image(icon_path.as_ref(), button, size).unwrap_or_else(|| {
                            // If we can't find an application icon, then we need to use a
                            // fallback.
                            static FALLBACK_ICON: &str = "application-x-executable";

                            // We'll try to look the icon up in the default icon theme, since then
                            // we can load up the actual image and control its scaling and display.
                            ICON_THEME
                                .with(|theme| {
                                    theme.lookup_icon_for_scale(
                                        FALLBACK_ICON,
                                        size,
                                        button.scale_factor(),
                                        IconLookupFlags::empty(),
                                    )
                                })
                                .and_then(|info| {
                                    Self::icon_image(info.filename().as_ref(), button, size)
                                })
                                .unwrap_or_else(|| {
                                    // But, if all else fails, we'll just use the default button
                                    // size and YOLO it.
                                    gtk::Image::from_icon_name(
                                        Some(FALLBACK_ICON),
                                        IconSize::Button,
                                    )
                                })
                        });

                    // Finally, we can set the button image. Doing this from the callback doesn't
                    // seem to work reliably for reasons I don't understand at all, but doing it
                    // from the main loop as soon as possible does. :shrug:
                    let button = button.clone();
                    gtk::glib::source::idle_add_local_once(move || {
                        button.set_image(Some(&image));
                        align_image(&button);
                    });
                }
            });
    }

    fn icon_image(
        icon_path: Option<&PathBuf>,
        button: &gtk::Button,
        size: i32,
    ) -> Option<gtk::Image> {
        let size = size * button.scale_factor();

        icon_path
            .and_then(
                |path| match Pixbuf::from_file_at_scale(path, size, size, true) {
                    Ok(pixbuf) => Some(pixbuf),
                    Err(e) => {
                        tracing::info!(%e, ?path, "cannot load icon");
                        None
                    }
                },
            )
            .and_then(|pixbuf| pixbuf.create_surface(0, button.window().as_ref()))
            .map(|surface| gtk::Image::from_surface(Some(&surface)))
    }
}

trait BorderExt {
    fn vertical_size(&self) -> i32;
}

impl BorderExt for Border {
    fn vertical_size(&self) -> i32 {
        (self.top + self.bottom).into()
    }
}
