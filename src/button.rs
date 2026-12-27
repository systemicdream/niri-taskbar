use std::{
    cell::{Cell, RefCell},
    fmt::Debug,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use niri_ipc::Action;
use waybar_cffi::gtk::{
    self as gtk, Border, CssProvider, IconLookupFlags, IconSize, IconTheme, ReliefStyle,
    StateFlags,
    gdk::{self, EventButton, EventMask, Gravity},
    gdk_pixbuf::Pixbuf,
    gio,
    glib::{self, Propagation},
    prelude::{
        BoxExt, ButtonExt, Cast, ContainerExt, CssProviderExt, GdkPixbufExt, GtkMenuExt,
        GtkMenuItemExt, IconThemeExt, ImageExt, IsA, MenuShellExt, OverlayExt, StaticType,
        StyleContextExt, WidgetExt, WidgetExtManual,
    },
};

use crate::{
    column::Columns,
    preview::Preview,
    start_menu::{Pins, desktop_id_for_app},
    state::{Event, State},
};

/// The mouse button that drags a window.
const PRIMARY: u32 = 1;

/// The mouse button that drags a window's whole column.
const MIDDLE: u32 = 2;

/// How long a button has to be held over another column before it'll be stacked onto it.
const STACK_DELAY: Duration = Duration::from_millis(400);

/// How much of a column's width, at each side, a button can be dragged over without being held over
/// the column. Beyond the far side, the column moves out of the way.
const STACK_MARGIN: f64 = 0.25;

/// A taskbar button.
pub struct Button {
    app_id: Option<String>,
    button: gtk::Button,
    columns: Columns,
    drag: Rc<Drag>,
    floating: Rc<Cell<bool>>,
    focused: Cell<bool>,
    menu: Rc<RefCell<Option<gtk::Menu>>>,
    niri_urgent: Cell<bool>,
    notify_urgent: Cell<bool>,
    preview: Preview,
    /// How many buttons share this button's column.
    rows: Rc<Cell<usize>>,
    state: State,
    title: RefCell<Option<String>>,
}

/// Where a dragged button was dropped.
#[derive(Debug)]
pub enum DropTarget {
    /// The button, or its column, was moved to a new place in the taskbar.
    Rearrange,
    /// The button was held over this column.
    Stack(gtk::Box),
    /// The button was dragged out of its column, and dropped before the column with this index in
    /// the taskbar.
    Unstack(usize),
}

/// The state of a drag of a button.
#[derive(Debug, Default)]
struct Drag {
    /// Which mouse button was pressed, and where, relative to the button.
    start: Cell<Option<(u32, (f64, f64))>>,
    /// Whether the pointer has moved far enough for this to be a drag.
    active: Cell<bool>,
    /// Set briefly after a drag, so that releasing the button doesn't also count as a click.
    suppress_click: Cell<bool>,
    /// The copy of the button that follows the pointer during a drag.
    ghost: RefCell<Option<Ghost>>,
    /// A gap showing where the button will go, if it's been dragged out of a column it shares.
    gap: RefCell<Option<gtk::Box>>,
    /// The column the button is being held over.
    hover: RefCell<Option<Hover>>,
    /// Where the button was dropped, until that's been dealt with.
    dropped: RefCell<Option<DropTarget>>,
}

/// A column that a dragged button is being held over.
#[derive(Debug)]
struct Hover {
    column: gtk::Box,
    /// The timer that makes this a stack, or `None` once it has.
    timer: Option<glib::SourceId>,
}

impl Drag {
    /// Sets which column, if any, the button is being held over.
    ///
    /// Once it's been held over the same column for [`STACK_DELAY`], dropping it stacks it there.
    fn set_hover(self: &Rc<Self>, column: Option<gtk::Box>) {
        if self.hover.borrow().as_ref().map(|hover| &hover.column) == column.as_ref() {
            return;
        }

        self.take_hover();
        if let Some(column) = column {
            let drag = Rc::downgrade(self);
            let timer = glib::timeout_add_local_once(STACK_DELAY, move || {
                let Some(drag) = drag.upgrade() else {
                    return;
                };
                if let Some(hover) = drag.hover.borrow_mut().as_mut() {
                    hover.timer = None;
                    hover.column.style_context().add_class("stack-target");
                }
                if let Some(ghost) = drag.ghost.borrow().as_ref() {
                    ghost.button.style_context().add_class("stacking");
                }
            });
            self.hover.replace(Some(Hover {
                column,
                timer: Some(timer),
            }));
        }
    }

    /// Stops holding the button over a column, and returns the column if the button had been held
    /// there for long enough to stack it.
    fn take_hover(&self) -> Option<gtk::Box> {
        let hover = self.hover.take()?;
        if let Some(timer) = hover.timer {
            timer.remove();
            return None;
        }

        hover.column.style_context().remove_class("stack-target");
        if let Some(ghost) = self.ghost.borrow().as_ref() {
            ghost.button.style_context().remove_class("stacking");
        }
        Some(hover.column)
    }

    /// Opens a gap for the button at the given index in the taskbar, or moves it there.
    fn open_gap(&self, container: &gtk::Box, index: usize, width: i32) {
        let mut gap = self.gap.borrow_mut();
        let gap = gap.get_or_insert_with(|| {
            let gap = gtk::Box::new(gtk::Orientation::Vertical, 0);
            gap.style_context().add_class("column");
            gap.set_size_request(width, -1);
            container.add(&gap);
            gap.show();
            gap
        });
        container.reorder_child(gap, index as i32);
    }

    /// Closes the gap, if there is one, and returns the index it was at.
    fn close_gap(&self) -> Option<usize> {
        let gap = self.gap.take()?;
        let container = gap.parent()?.downcast::<gtk::Box>().ok()?;
        let index = container.children().iter().position(|child| child == &gap);
        container.remove(&gap);
        index
    }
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
        let overlay = button
            .ancestor(gtk::Overlay::static_type())?
            .downcast::<gtk::Overlay>()
            .ok()?;
        let (left, top) = button.translate_coordinates(&overlay, 0, 0)?;
        let width = button.allocated_width();
        let height = button.allocated_height();

        let ghost = gtk::Button::new();
        ghost.set_always_show_image(true);
        ghost.set_relief(ReliefStyle::None);
        add_base_css(&ghost);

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

/// Provides the base CSS for part of the taskbar, which users can then extend.
pub fn add_base_css(widget: &impl IsA<gtk::Widget>) {
    BUTTON_CSS_PROVIDER.with(|provider| {
        widget
            .style_context()
            .add_provider(provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    });
}

impl Button {
    /// Instantiates a new button, including creating a new Gtk button internally.
    #[tracing::instrument(level = "TRACE", skip(columns), fields(app_id = &window.app_id))]
    pub fn new(state: &State, columns: &Columns, window: &niri_ipc::Window) -> Self {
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
        add_base_css(&button);

        let app_id = window.app_id.clone();
        let icon_path = app_id
            .as_deref()
            .and_then(|id| state.icon_cache().lookup(id));

        let button = Self {
            app_id,
            preview: Preview::new(window.id, &button, state.config().previews_enabled()),
            button,
            columns: columns.clone(),
            drag: Rc::default(),
            floating: Rc::new(Cell::new(false)),
            focused: Cell::new(false),
            menu: Rc::default(),
            niri_urgent: Cell::new(false),
            notify_urgent: Cell::new(false),
            rows: Rc::new(Cell::new(1)),
            state,
            title: RefCell::new(None),
        };

        // Set up our event handlers. It's easier to do this with self already available.
        button.connect_click_handler(window.id);
        button.connect_drag_handlers(window.id);
        button.connect_preview_handlers();
        button.connect_context_menu_handler(window.id);
        button.connect_size_allocate(icon_path);

        button
    }

    /// Sets whether the window represented by this button is currently focused.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_focus(&self, focus: bool) {
        if self.focused.replace(focus) == focus {
            return;
        }

        let context = self.button.style_context();
        if focus {
            context.add_class("focused");
            if self.notify_urgent.replace(false) {
                self.sync_urgent();
            }
        } else {
            context.remove_class("focused");
        }
    }

    /// Sets the window title.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_title(&self, title: Option<&str>) {
        if self.title.borrow().as_deref() == title {
            return;
        }
        self.title.replace(title.map(str::to_owned));
        self.preview.set_title(title);

        // Apply any app styling rules.
        if let Some(app_id) = &self.app_id {
            let config = self.state.config();
            let context = self.button.style_context();

            // First, remove all the possible classes for this app.
            for class in config.app_classes(app_id) {
                context.remove_class(class);
            }

            // Now add the classes that actually do match.
            if let Some(title) = title {
                for class in config.app_matches(app_id, title) {
                    context.add_class(class);
                }
            }
        }
    }

    /// Sets the size of the window, which the preview is sized to match.
    pub fn set_window_size(&self, size: (i32, i32)) {
        self.preview.set_window_size(size);
    }

    /// Sets whether Niri itself reports this window as urgent.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_niri_urgent(&self, urgent: bool) {
        if self.niri_urgent.replace(urgent) != urgent {
            self.sync_urgent();
        }
    }

    /// Sets the window to urgent from a notification.
    ///
    /// This state is automatically cleared the next time the window is focused.
    #[tracing::instrument(level = "TRACE")]
    pub fn set_urgent(&self) {
        if self.focused.get() {
            return;
        }
        if !self.notify_urgent.replace(true) {
            self.sync_urgent();
        }
    }

    fn sync_urgent(&self) {
        let context = self.button.style_context();
        if self.niri_urgent.get() || self.notify_urgent.get() {
            context.add_class("urgent");
        } else {
            context.remove_class("urgent");
        }
    }

    /// Sets whether the window represented by this button is currently floating.
    pub fn set_floating(&self, floating: bool) {
        if self.floating.replace(floating) != floating {
            let context = self.button.style_context();
            if floating {
                context.add_class("floating");
            } else {
                context.remove_class("floating");
            }
        }
    }

    /// Sets how many buttons share this button's column.
    pub fn set_rows(&self, rows: usize) {
        if self.rows.replace(rows) != rows {
            let context = self.button.style_context();
            if rows > 1 {
                context.add_class("stacked");
            } else {
                context.remove_class("stacked");
            }

            // The icon is sized to fit the button, but the button can't shrink below the icon's
            // current size, so the old icon would make the column (and the bar) grow to fit all
            // the buttons at their old size. Without an icon, the button is sized from the bar,
            // and the icon is reloaded to fit that.
            self.button.set_image(None::<&gtk::Widget>);
        }
    }

    /// Returns whether this button is currently being dragged, or has been dropped but the drop
    /// hasn't been taken yet.
    pub fn is_dragging_or_dropped(&self) -> bool {
        self.drag.active.get() || self.drag.dropped.borrow().is_some()
    }

    /// Takes where this button was last dropped, if that hasn't been done already.
    pub fn take_drop(&self) -> Option<DropTarget> {
        self.drag.dropped.take()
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

            let niri = *state.niri();
            glib::spawn_future_local(async move {
                match gio::spawn_blocking(move || niri.activate_window(window_id)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::warn!(%e, id = window_id, "error trying to activate window");
                    }
                    Err(_) => {
                        tracing::error!("error received from gio while waiting for task");
                    }
                }
            });
        });
    }

    /// Shows a preview of the window while the pointer is on the button.
    fn connect_preview_handlers(&self) {
        let drag = self.drag.clone();
        let menu = self.menu.clone();
        let preview = self.preview.clone();
        self.button.connect_enter_notify_event(move |_, _| {
            // Previews would get in the way of dragging or the context menu.
            if drag.start.get().is_none() && menu.borrow().is_none() {
                preview.enter();
            }
            Propagation::Proceed
        });

        let preview = self.preview.clone();
        self.button.connect_leave_notify_event(move |_, _| {
            preview.leave();
            Propagation::Proceed
        });

        let preview = self.preview.clone();
        self.button.connect_button_press_event(move |_, _| {
            preview.leave();
            Propagation::Proceed
        });

        let preview = self.preview.clone();
        let menu = self.menu.clone();
        self.button.connect_unmap(move |_| {
            preview.leave();
            if let Some(menu) = menu.take() {
                menu.popdown();
            }
        });
    }

    /// Shows a context menu on right-click with window management actions.
    fn connect_context_menu_handler(&self, window_id: u64) {
        let state = self.state.clone();
        let floating = self.floating.clone();
        let rows = self.rows.clone();
        let app_id = self.app_id.clone();
        let active_menu = self.menu.clone();

        self.button.connect_button_press_event(move |button, event| {
            if event.button() != gdk::BUTTON_SECONDARY {
                return Propagation::Proceed;
            }

            let menu = gtk::Menu::new();
            menu.style_context().add_class("niri-taskbar-menu");
            add_base_css(&menu);

            let float_label = if floating.get() {
                "Tile window"
            } else {
                "Float window"
            };
            let float_item = gtk::MenuItem::with_label(float_label);
            {
                let state = state.clone();
                float_item.connect_activate(move |_| {
                    perform_action(
                        &state,
                        window_id,
                        Action::ToggleWindowFloating {
                            id: Some(window_id),
                        },
                        "toggling window floating",
                    );
                });
            }
            menu.append(&float_item);

            if !floating.get() && rows.get() > 1 {
                let expel_item = gtk::MenuItem::with_label("Expel from column");
                let state = state.clone();
                expel_item.connect_activate(move |_| {
                    perform_action(
                        &state,
                        window_id,
                        Action::ConsumeOrExpelWindowRight {
                            id: Some(window_id),
                        },
                        "expelling window from column",
                    );
                });
                menu.append(&expel_item);
            }

            if state.config().start_menu().enabled
                && let Some(desktop_id) = app_id.as_deref().and_then(desktop_id_for_app)
            {
                let configured = state.config().start_menu().pinned.as_deref();
                let pinned = Pins::load(configured).contains(&desktop_id);
                let pin_item = gtk::MenuItem::with_label(if pinned {
                    "Unpin from Start Menu"
                } else {
                    "Pin to Start Menu"
                });
                let state = state.clone();
                pin_item.connect_activate(move |_| {
                    let configured = state.config().start_menu().pinned.clone();
                    let desktop_id = desktop_id.clone();
                    glib::spawn_future_local(async move {
                        match gio::spawn_blocking(move || {
                            Pins::toggle(configured.as_deref(), &desktop_id)
                        })
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                tracing::warn!(%e, "cannot save pinned applications");
                            }
                            Err(_) => {
                                tracing::error!("error received from gio while waiting for task");
                            }
                        }
                    });
                });
                menu.append(&pin_item);
            }

            menu.append(&gtk::SeparatorMenuItem::new());

            let close_item = gtk::MenuItem::with_label("Close");
            {
                let state = state.clone();
                close_item.connect_activate(move |_| {
                    perform_action(
                        &state,
                        window_id,
                        Action::CloseWindow {
                            id: Some(window_id),
                        },
                        "closing window",
                    );
                });
            }
            menu.append(&close_item);

            menu.show_all();
            let weak_menu = active_menu.clone();
            menu.connect_deactivate(move |_| {
                weak_menu.take();
            });

            if let Some(old) = active_menu.replace(Some(menu.clone())) {
                old.popdown();
            }
            menu.popup_at_widget(button, Gravity::North, Gravity::South, Some(event));
            Propagation::Stop
        });
    }

    /// Lets the button be dragged along the taskbar to move its window.
    ///
    /// While the button is dragged, the taskbar is rearranged to show where it'll go; when it's
    /// dropped, [`Event::WindowDropped`] is sent so the window can be moved to match.
    ///
    /// Dragging with the primary button moves just this window, while dragging with the middle
    /// button moves its whole column.
    fn connect_drag_handlers(&self, window_id: u64) {
        // Without this, the button only gets motion events when the pointer enters or leaves it,
        // and won't forward scroll events up to the taskbar container.
        self.button.add_events(
            EventMask::BUTTON_MOTION_MASK | EventMask::SCROLL_MASK | EventMask::SMOOTH_SCROLL_MASK,
        );

        let drag = self.drag.clone();
        self.button.connect_button_press_event(move |_, event| {
            if matches!(event.button(), PRIMARY | MIDDLE) && !drag.active.get() {
                drag.start.set(Some((event.button(), event.position())));
            }
            Propagation::Proceed
        });

        let drag = self.drag.clone();
        let columns = self.columns.clone();
        self.button
            .connect_motion_notify_event(move |button, event| {
                let Some((pressed, (start_x, start_y))) = drag.start.get() else {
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
                    drag.dropped.replace(None);
                    drag.ghost.replace(Ghost::new(button));
                }

                // Keep the point the button was grabbed at under the pointer.
                let centre = {
                    let ghost = drag.ghost.borrow();
                    let Some(ghost) = ghost.as_ref() else {
                        return Propagation::Stop;
                    };
                    let (x, y) = event.position();
                    let Some((x, y)) =
                        button.translate_coordinates(&ghost.overlay, x as i32, y as i32)
                    else {
                        return Propagation::Stop;
                    };
                    let (left, top) = (x - start_x as i32, y - start_y as i32);
                    ghost.move_to(left, top);

                    // This is where the ghost would be if it could leave the taskbar: it stops
                    // level with the end buttons, and dragging further should still count as
                    // passing them.
                    (left + ghost.width / 2, top + ghost.height / 2)
                };
                drag_to(&drag, &columns, button, pressed == MIDDLE, centre);

                Propagation::Stop
            });

        let drag = self.drag.clone();
        let state = self.state.clone();
        let finish = move |button: &gtk::Button| -> bool {
            drag.start.set(None);
            if drag.active.replace(false) {
                let stack = drag.take_hover();
                let gap = drag.close_gap();
                drag.dropped.replace(Some(match (stack, gap) {
                    (Some(column), _) => DropTarget::Stack(column),
                    (None, Some(index)) => DropTarget::Unstack(index),
                    (None, None) => DropTarget::Rearrange,
                }));
                if let Some(ghost) = drag.ghost.take() {
                    ghost.remove(button);
                }

                // Releasing the button will also emit a click straight after this, which we
                // don't want.
                drag.suppress_click.set(true);
                let drag = drag.clone();
                glib::idle_add_local_once(move || drag.suppress_click.set(false));

                state.send_event(Event::WindowDropped(window_id));
                true
            } else {
                false
            }
        };

        let release = finish.clone();
        let drag = self.drag.clone();
        let state = self.state.clone();
        self.button
            .connect_button_release_event(move |button, event: &EventButton| {
                if drag
                    .start
                    .get()
                    .is_some_and(|(pressed, _)| pressed == event.button())
                {
                    let was_drag = release(button);
                    if !was_drag
                        && event.button() == MIDDLE
                        && state.config().middle_click_close()
                    {
                        let (x, y) = event.position();
                        let inside = x >= 0.0
                            && y >= 0.0
                            && x <= f64::from(button.allocated_width())
                            && y <= f64::from(button.allocated_height());
                        if inside {
                            let niri = *state.niri();
                            glib::spawn_future_local(async move {
                                match gio::spawn_blocking(move || niri.close_window(window_id))
                                    .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => {
                                        tracing::warn!(%e, id = window_id, "error closing window");
                                    }
                                    Err(_) => {
                                        tracing::error!(
                                            "error received from gio while waiting for task"
                                        );
                                    }
                                }
                            });
                        }
                    }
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
                // Figure out if we actually need to redraw, since it's relatively expensive:
                // either there is no image yet (first draw or after `set_rows`), or the size
                // allocation has changed since the last draw.
                let must_redraw =
                    button.image().is_none() || last_size.borrow().as_ref() != Some(allocation);
                last_size.replace(Some(*allocation));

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

                    let size = allocation.height()
                        - border.vertical_size()
                        - margin.vertical_size()
                        - padding.vertical_size();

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

/// Rearranges the taskbar to show where the dragged button will go, given where the centre of its
/// ghost is.
///
/// The real (invisible) button has to stay in its column, so if it has the column to itself, or
/// `whole_column` is set, the column moves among the others. Otherwise, the button moves within its
/// column until it's dragged out of the side, when a gap is opened to show where it'll go.
///
/// If the button is over the middle of a column it can be stacked onto, that column stays put
/// instead of making room, so that the button can be held there.
fn drag_to(
    drag: &Rc<Drag>,
    columns: &Columns,
    button: &gtk::Button,
    whole_column: bool,
    (centre_x, centre_y): (i32, i32),
) {
    let Some(overlay) = drag.ghost.borrow().as_ref().map(|g| g.overlay.clone()) else {
        return;
    };
    let Some(own) = button
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Box>().ok())
    else {
        return;
    };
    let Some(container) = own
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Box>().ok())
    else {
        return;
    };
    let own_widget = own.upcast_ref::<gtk::Widget>();
    let own_key = columns.key_of(own_widget);

    // The left edge and width of a child of the container.
    let extent = |child: &gtk::Widget| {
        let (left, _) = child.translate_coordinates(&overlay, 0, 0)?;
        Some((left, child.allocated_width()))
    };

    let children = container.children();
    let position = |widget: &gtk::Widget| children.iter().position(|child| child == widget);
    let Some(own_position) = position(own_widget) else {
        return;
    };
    let gap_position = drag
        .gap
        .borrow()
        .as_ref()
        .and_then(|gap| position(gap.upcast_ref()));
    // Where the button currently would go.
    let current = gap_position.unwrap_or(own_position);

    let detachable = !whole_column && own.children().len() > 1;
    let mut index = 0;
    if detachable {
        let Some((mut left, width)) = extent(own_widget) else {
            return;
        };
        // A gap just before the column has pushed it along. Without allowing for that, dragging the
        // button back to the column would close the gap, and move the column out from under it.
        if gap_position.is_some_and(|gap| gap + 1 == own_position) {
            left -= extent(&children[current]).map_or(0, |(_, width)| width);
        }

        if (left..left + width).contains(&centre_x) {
            drag.set_hover(None);
            drag.close_gap();
            reorder_within(&own, button, &overlay, centre_y);
            return;
        }
        if centre_x >= left + width {
            index += 1;
        }
    }

    // Count the columns the button has passed.
    let mut hover = None;
    for (i, child) in children.iter().enumerate() {
        if i == own_position || Some(i) == gap_position {
            continue;
        }
        let Some((left, width)) = extent(child) else {
            continue;
        };

        let stackable = !whole_column
            && own_key
                .zip(columns.key_of(child))
                .is_some_and(|(own, other)| own.can_stack_onto(&other));
        let margin = if stackable { STACK_MARGIN } else { 0.5 };
        let x = f64::from(centre_x - left);
        let near = f64::from(width) * margin;
        let far = f64::from(width) * (1.0 - margin);

        if stackable && (near..=far).contains(&x) {
            hover = child.downcast_ref::<gtk::Box>().cloned();
        }
        // The column only changes sides once the button gets to its far side.
        if if i < current { x >= near } else { x > far } {
            index += 1;
        }
    }

    drag.set_hover(hover);
    if detachable {
        drag.open_gap(&container, index, own.allocated_width());
    } else {
        container.reorder_child(&own, index as i32);
        if !whole_column {
            reorder_within(&own, button, &overlay, centre_y);
        }
    }
}

/// Moves a button within its column, to where the centre of its ghost is.
fn reorder_within(column: &gtk::Box, button: &gtk::Button, overlay: &gtk::Overlay, centre_y: i32) {
    let index = column
        .children()
        .iter()
        .filter(|child| *child != button.upcast_ref::<gtk::Widget>())
        .filter(|child| {
            let height = child.allocated_height();
            child
                .translate_coordinates(overlay, 0, height / 2)
                .is_some_and(|(_, y)| y < centre_y)
        })
        .count();
    column.reorder_child(button, index as i32);
}

trait BorderExt {
    fn vertical_size(&self) -> i32;
}

impl BorderExt for Border {
    fn vertical_size(&self) -> i32 {
        (self.top + self.bottom).into()
    }
}

fn perform_action(state: &State, window_id: u64, action: Action, description: &'static str) {
    let niri = *state.niri();
    glib::spawn_future_local(async move {
        match gio::spawn_blocking(move || niri.perform(vec![action])).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(%e, id = window_id, "error {description}"),
            Err(_) => tracing::error!("error received from gio while waiting for task"),
        }
    });
}
