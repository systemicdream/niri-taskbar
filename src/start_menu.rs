//! A start menu in the style of Windows 7: programs and a search box on the left, places and the
//! shut down button on the right.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

use apps::{App, Row, Usage};
pub(crate) use apps::{Pins, desktop_id_for_app};
use files::{File, Index, Scope};
use layer::{Edge, LayerShell};
use niri_ipc::Action;
use thumbnail::Thumbnail;
use waybar_cffi::gtk::{
    self as gtk, Align, CssProvider, Orientation, PolicyType, ReliefStyle, StyleContext,
    WindowType,
    gdk::{self, keys::constants as key},
    gdk_pixbuf::Pixbuf,
    gio,
    glib::{
        self, Propagation, UserDirectory,
        translate::{ToGlibPtr, from_glib_full},
    },
    pango::EllipsizeMode,
    prelude::*,
};

use crate::{button::add_base_css, config::Link, output::Matcher, state::State};

mod apps;
mod files;
mod layer;
mod thumbnail;

/// The size of the list of programs, in logical pixels.
const LIST_SIZE: (i32, i32) = (270, 420);

const PLACES_WIDTH: i32 = 160;

const PICTURE_SIZE: i32 = 48;

/// The size of the icons and thumbnails of files.
const FILE_ICON_SIZE: i32 = 32;

/// How long to wait after an application is installed or removed before looking at them again, since
/// package managers tend to change a lot of files at once.
const RELOAD_DELAY: Duration = Duration::from_secs(1);

/// How long to reuse a file index before re-walking the configured directories on menu open.
const FILE_INDEX_TTL: Duration = Duration::from_secs(15);

/// How long to wait after typing before scanning the file index, so rapid typing skips intermediate
/// searches.
const FILE_SEARCH_DEBOUNCE: Duration = Duration::from_millis(40);

struct CachedFiles {
    scope: Scope,
    index: Arc<Index>,
    /// When this index was loaded, or `None` if it's an empty fallback after an error.
    loaded_at: Option<Instant>,
}

thread_local! {
    /// The files that were there when a menu was last opened, and where they were looked for. The
    /// menus on every output share this, because it can take up a lot of memory.
    static FILES: RefCell<Option<CachedFiles>> = const { RefCell::new(None) };

    /// Installs the base CSS, which users can then extend, once for every menu.
    static CSS: () = {
        let css = CssProvider::new();
        if let Err(e) = css.load_from_data(include_bytes!("start_menu/style.css")) {
            tracing::error!(%e, "CSS parse error");
        }
        if let Some(screen) = gdk::Screen::default() {
            StyleContext::add_provider_for_screen(
                &screen,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    };
}

/// The start menu for one bar, along with its button.
pub struct StartMenu(Rc<Inner>);

struct Inner {
    state: State,
    layer: LayerShell,
    /// The part of the bar that the module is in.
    bar: gtk::Box,
    button: Option<gtk::Button>,
    window: gtk::Window,
    search: gtk::SearchEntry,
    list: gtk::ListBox,
    list_overlay: gtk::Overlay,
    scroll: gtk::ScrolledWindow,
    all_programs: gtk::Button,
    /// The arrow next to the shut down button.
    power_options: gtk::MenuButton,
    /// This is a popover because, unlike a menu, it's a part of the window: dismissing a menu leaves
    /// Gtk waiting for a button release that never comes, and nothing can be clicked after that.
    power_popover: gtk::Popover,
    /// What's shown after right clicking on an application or file, which is a popover for the
    /// same reason.
    pin_popover: gtk::Popover,
    pin_box: gtk::Box,
    /// Recognises right clicks on the list, for as long as this exists.
    right_click: gtk::GestureMultiPress,
    /// Recognises dragging pinned applications to reorder them, for as long as this exists.
    pin_drag_gesture: gtk::GestureDrag,
    pin_drag: RefCell<Option<PinDrag>>,
    /// Set briefly after a pin drag ends so releasing the button doesn't also launch the app.
    suppress_activate: Cell<bool>,
    /// Invisible windows that cover every output while the menu is open, so that clicking outside
    /// the menu closes it.
    catchers: RefCell<Vec<gtk::Window>>,
    apps: RefCell<Vec<App>>,
    /// Whether applications have been installed or removed since they were loaded.
    stale: Cell<bool>,
    monitor: gio::AppInfoMonitor,
    usage: RefCell<Usage>,
    pins: RefCell<Pins>,
    view: RefCell<View>,
    /// What's in the list at the moment.
    rows: RefCell<Vec<Row>>,
    /// Where to search for files, or `None` if they shouldn't be.
    scope: Option<Scope>,
    /// Whether files are being looked for at the moment.
    finding_files: Cell<bool>,
    /// How many of the rows come before the ones for files.
    file_rows_start: Cell<usize>,
    /// The thumbnails that have been loaded since the menu was opened, or `None` for files that don't
    /// have one.
    thumbnails: RefCell<HashMap<String, Option<Pixbuf>>>,
    /// Changes whenever the list does, so that results for an old search can be ignored.
    search_id: Cell<u64>,
}

/// What kind of row is being dragged in the home view.
enum PinDragKind {
    /// Reordering an already-pinned application within the pinned section.
    Pinned,
    /// Dragging a frequent application; dropping it above `separator` pins it there.
    Frequent {
        app_id: String,
        separator: gtk::ListBoxRow,
        /// Whether the dragged row is currently positioned above the separator.
        in_pinned: bool,
    },
}

/// State of an in-progress drag to reorder or pin an application in the home view.
struct PinDrag {
    kind: PinDragKind,
    row: gtk::ListBoxRow,
    app_index: usize,
    start_index: usize,
    current_index: usize,
    /// The pinned `ListBoxRow` widgets at the start of the drag.
    pinned_rows: Vec<gtk::ListBoxRow>,
    /// Desired order of all rows in `list` during the drag, used by `list`'s sort function so
    /// rows reorder in place without being removed or unrealized.
    order: Rc<RefCell<Vec<gtk::ListBoxRow>>>,
    /// Visible pinned application IDs at the start of the drag, in order.
    visible_pins: Vec<String>,
    /// Pointer y in `list` coordinates where the press began.
    start_y: f64,
    /// Offset from the row's top edge to where it was grabbed.
    grab_offset_y: f64,
    /// Floating copy of the row (inside a single-row ListBox so it matches the theme's `list row`
    /// and `:selected` CSS rules) once the drag threshold has been crossed.
    ghost: Option<gtk::ListBox>,
}

/// What to list when there's nothing in the search box.
#[derive(Debug, Default)]
enum View {
    #[default]
    Home,
    /// All the programs, with these folders open.
    All(Vec<&'static str>),
}

impl Drop for Inner {
    fn drop(&mut self) {
        for catcher in self.catchers.take() {
            // SAFETY: nothing else uses the catchers.
            unsafe { catcher.destroy() };
        }
        // SAFETY: Gtk keeps its own reference to toplevel windows, and this was the last of ours.
        unsafe { self.window.destroy() };
    }
}

impl StartMenu {
    /// Creates the menu, and adds its button to `bar` if there should be one.
    pub fn new(state: &State, bar: &gtk::Box) -> Option<Self> {
        let Some(layer) = LayerShell::load() else {
            tracing::error!("cannot find gtk-layer-shell, so there won't be a start menu");
            return None;
        };
        CSS.with(|()| ());

        let config = state.config().start_menu();
        let button = config.button.then(|| {
            let button = gtk::Button::new();
            button.set_relief(ReliefStyle::None);
            button.set_image(Some(&icon(&config.icon, config.icon_size)));
            button.set_always_show_image(true);
            button.set_tooltip_text(Some("Start"));
            button.style_context().add_class("niri-taskbar-start");
            bar.add(&button);
            button.show_all();
            button
        });

        let window = gtk::Window::new(WindowType::Toplevel);
        window.set_title("Start");
        see_through(&window);
        layer.init(&window, c"niri-taskbar-start-menu", true, false);

        let menu = gtk::Box::new(Orientation::Horizontal, 0);
        menu.style_context().add_class("niri-taskbar-start-menu");
        window.add(&menu);

        // The programs.
        let programs = gtk::Box::new(Orientation::Vertical, 0);
        programs.style_context().add_class("programs");
        menu.pack_start(&programs, true, true, 0);

        let list = gtk::ListBox::new();
        list.set_activate_on_single_click(true);
        list.add_events(gdk::EventMask::BUTTON_MOTION_MASK);
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        scroll.set_size_request(LIST_SIZE.0, LIST_SIZE.1);
        scroll.add(&list);
        if let Some(viewport) = scroll.child() {
            viewport.add_events(gdk::EventMask::BUTTON_MOTION_MASK);
        }
        let list_overlay = gtk::Overlay::new();
        list_overlay.add(&scroll);
        programs.pack_start(&list_overlay, true, true, 0);

        let all_programs = gtk::Button::new();
        all_programs.set_relief(ReliefStyle::None);
        all_programs.style_context().add_class("all-programs");
        programs.pack_start(&all_programs, false, false, 0);

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some(if config.files.enabled {
            "Search programs and files"
        } else {
            "Search programs"
        }));
        programs.pack_start(&search, false, false, 0);

        let places = gtk::Box::new(Orientation::Vertical, 0);
        places.style_context().add_class("places");
        places.set_size_request(PLACES_WIDTH, -1);
        menu.pack_start(&places, false, false, 0);
        menu.show_all();

        let power_options = gtk::MenuButton::new();
        power_options.set_relief(ReliefStyle::None);
        MenuButtonExt::set_direction(&power_options, gtk::ArrowType::Up);
        let power_popover = gtk::Popover::new(Some(&power_options));
        power_popover
            .style_context()
            .add_class("niri-taskbar-power-options");

        let pin_popover = gtk::Popover::new(Some(&list));
        pin_popover
            .style_context()
            .add_class("niri-taskbar-pin-options");
        let pin_box = gtk::Box::new(Orientation::Vertical, 0);
        pin_popover.add(&pin_box);
        let right_click = gtk::GestureMultiPress::new(&list);
        right_click.set_button(gdk::BUTTON_SECONDARY);
        let pin_drag_gesture = gtk::GestureDrag::new(&list);
        pin_drag_gesture.set_button(gdk::BUTTON_PRIMARY);
        pin_drag_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);

        let menu = Self(Rc::new(Inner {
            state: state.clone(),
            layer,
            bar: bar.clone(),
            button,
            window,
            search,
            list,
            list_overlay,
            scroll,
            all_programs,
            power_options,
            power_popover,
            pin_popover,
            pin_box,
            right_click,
            pin_drag_gesture,
            pin_drag: RefCell::default(),
            suppress_activate: Cell::default(),
            catchers: RefCell::default(),
            apps: RefCell::default(),
            stale: Cell::new(true),
            monitor: gio::AppInfoMonitor::get(),
            usage: RefCell::default(),
            pins: RefCell::default(),
            view: RefCell::default(),
            rows: RefCell::default(),
            scope: config.files.enabled.then(|| Scope::new(&config.files)),
            finding_files: Cell::default(),
            file_rows_start: Cell::default(),
            thumbnails: RefCell::default(),
            search_id: Cell::default(),
        }));
        menu.0.fill_places(&places);
        menu.connect_handlers();
        // Load the applications now, so that the menu is quick to open the first time.
        let inner = Rc::downgrade(&menu.0);
        glib::idle_add_local_once(move || {
            if let Some(inner) = inner.upgrade() {
                inner.reload();
            }
        });
        Some(menu)
    }

    /// Closes the menu, or opens it if this bar is on the focused output.
    ///
    /// Waybar sends signals to the module on every bar, but only one of them should open its menu.
    pub async fn toggle_if_focused(&self) {
        if self.0.is_open() {
            self.0.close();
            return;
        }

        let niri = *self.0.state.niri();
        let output = match gio::spawn_blocking(move || niri.focused_output()).await {
            Ok(Ok(Some(output))) => output,
            Ok(Ok(None)) => return,
            Ok(Err(e)) => {
                tracing::warn!(%e, "cannot get the focused output");
                return;
            }
            Err(_) => {
                tracing::error!("error received from gio while waiting for task");
                return;
            }
        };
        if self
            .0
            .gdk_monitor()
            .is_some_and(|monitor| Matcher::new(&monitor, &output) == Matcher::all())
        {
            self.0.open();
        }
    }

    fn connect_handlers(&self) {
        let inner = &self.0;

        if let Some(button) = &inner.button {
            button.connect_clicked(inner.handler(|inner| {
                if inner.is_open() {
                    inner.close();
                } else {
                    inner.open();
                }
            }));
        }

        inner
            .all_programs
            .connect_clicked(inner.handler(|inner| inner.toggle_all_programs()));

        inner
            .search
            .connect_changed(inner.handler(|inner| inner.fill_list()));
        inner.search.connect_activate(inner.handler(|inner| {
            if let Some(row) = inner.list.selected_row() {
                inner.activate(row.index());
            }
        }));

        let weak = Rc::downgrade(inner);
        inner.list.connect_row_activated(move |_, row| {
            if let Some(inner) = weak.upgrade()
                && inner.suppress_activate.get()
            {
                return;
            }
            // Activating a row can replace all of the rows, which Gtk isn't ready for yet.
            let (weak, index) = (weak.clone(), row.index());
            glib::idle_add_local_once(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.activate(index);
                }
            });
        });

        let weak = Rc::downgrade(inner);
        inner.pin_drag_gesture.connect_drag_begin(move |_, _, y| {
            if let Some(inner) = weak.upgrade() {
                inner.begin_pin_drag(y);
            }
        });
        let weak = Rc::downgrade(inner);
        inner
            .pin_drag_gesture
            .connect_drag_update(move |gesture, offset_x, offset_y| {
                if let Some(inner) = weak.upgrade() {
                    inner.update_pin_drag(gesture, offset_x, offset_y);
                }
            });
        let weak = Rc::downgrade(inner);
        inner.pin_drag_gesture.connect_drag_end(move |_, _, _| {
            if let Some(inner) = weak.upgrade() {
                inner.end_pin_drag();
            }
        });
        let weak = Rc::downgrade(inner);
        inner.pin_drag_gesture.connect_cancel(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.cancel_pin_drag();
            }
        });

        let weak = Rc::downgrade(inner);
        // Waiting for the release means that it can't go missing when the popover opens.
        inner.right_click.connect_released(move |_, _, _, y| {
            if let Some(inner) = weak.upgrade() {
                inner.show_row_popover(y as i32);
            }
        });
        inner
            .pin_popover
            .connect_closed(inner.handler(|inner| inner.search.grab_focus_without_selecting()));

        let weak = Rc::downgrade(inner);
        inner.window.connect_key_press_event(move |_, event| {
            weak.upgrade()
                .map_or(Propagation::Proceed, |inner| inner.key_pressed(event))
        });

        // The compositor can also close the window, such as when its output is unplugged.
        let weak = Rc::downgrade(inner);
        inner.window.connect_delete_event(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.close();
            }
            Propagation::Stop
        });

        let weak = Rc::downgrade(inner);
        inner.monitor.connect_changed(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            // If this was already set, there's already a timer.
            if !inner.stale.replace(true) {
                let weak = weak.clone();
                glib::timeout_add_local_once(RELOAD_DELAY, move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.reload();
                    }
                });
            }
        });
    }
}

impl Inner {
    /// Wraps a function to use as a signal handler, without keeping the menu alive.
    fn handler<T>(self: &Rc<Self>, f: impl Fn(&Rc<Self>) + 'static) -> impl Fn(&T) + 'static {
        let weak: Weak<Self> = Rc::downgrade(self);
        move |_| {
            if let Some(inner) = weak.upgrade() {
                f(&inner);
            }
        }
    }

    fn is_open(&self) -> bool {
        self.window.get_visible()
    }

    fn bar_window(&self) -> Option<gtk::Window> {
        self.bar.toplevel()?.downcast().ok()
    }

    /// Returns the monitor that the bar is on.
    fn gdk_monitor(&self) -> Option<gdk::Monitor> {
        let window = self.bar.window()?;
        window.display().monitor_at_window(&window)
    }

    fn open(self: &Rc<Self>) {
        let (Some(bar), Some(monitor)) = (self.bar_window(), self.gdk_monitor()) else {
            tracing::warn!("cannot find the bar to open the start menu next to");
            return;
        };

        self.reload_apps();
        self.find_files();
        // The files might have changed.
        self.thumbnails.take();
        self.usage.replace(Usage::load());
        self.load_pins();
        self.view.replace(View::Home);
        if self.search.text().is_empty() {
            self.fill_list();
        } else {
            // Clearing non-empty text emits `changed`, which calls `fill_list`.
            self.search.set_text("");
        }
        self.search.grab_focus();

        self.layer.set_monitor(&self.window, &monitor);
        self.place(&bar, &monitor);

        // These have to be opened first, so that they're below the menu.
        self.open_catchers();
        self.window.show();
        if let Some(button) = &self.button {
            button.style_context().add_class("open");
        }
    }

    /// Puts the menu against the bar, lined up with the start button.
    fn place(&self, bar: &gtk::Window, monitor: &gdk::Monitor) {
        let anchored = |edge| self.layer.is_anchored(bar, edge);
        let vertical = anchored(Edge::Top) && anchored(Edge::Bottom);
        let (x, y) = self
            .button
            .as_ref()
            .and_then(|button| button.translate_coordinates(bar, 0, 0))
            .unwrap_or_default();

        let (_, size) = self.window.preferred_size();
        let area = monitor.geometry();
        let edges = if vertical {
            let side = if anchored(Edge::Left) {
                Edge::Left
            } else {
                Edge::Right
            };
            let y = y.min(area.height() - size.height).max(0);
            [(side, 0), (Edge::Top, y)]
        } else {
            let side = if anchored(Edge::Bottom) {
                Edge::Bottom
            } else {
                Edge::Top
            };
            let x = x.min(area.width() - size.width).max(0);
            [(side, 0), (Edge::Left, x)]
        };
        self.layer.anchor(&self.window, &edges);
    }

    fn open_catchers(self: &Rc<Self>) {
        let display = self.window.display();
        let catchers = (0..display.n_monitors())
            .filter_map(|n| display.monitor(n))
            .map(|monitor| {
                let catcher = gtk::Window::new(WindowType::Toplevel);
                see_through(&catcher);
                self.layer
                    .init(&catcher, c"niri-taskbar-start-menu-outside", false, true);
                self.layer.set_monitor(&catcher, &monitor);
                self.layer.anchor(
                    &catcher,
                    &[
                        (Edge::Left, 0),
                        (Edge::Right, 0),
                        (Edge::Top, 0),
                        (Edge::Bottom, 0),
                    ],
                );
                catcher.add_events(
                    gdk::EventMask::BUTTON_PRESS_MASK | gdk::EventMask::BUTTON_RELEASE_MASK,
                );
                let weak = Rc::downgrade(self);
                // If the window went away before the button was released, Gtk would keep waiting for
                // the release, and nothing in the bar could be clicked.
                catcher.connect_button_release_event(move |_, _| {
                    // This destroys the window that the event is for, so do it afterwards.
                    let weak = weak.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(inner) = weak.upgrade() {
                            inner.close();
                        }
                    });
                    Propagation::Stop
                });
                catcher.show();
                catcher
            })
            .collect();
        self.catchers.replace(catchers);
    }

    fn close(&self) {
        self.clear_pin_drag();
        self.power_popover.hide();
        self.pin_popover.hide();
        self.window.hide();
        for catcher in self.catchers.take() {
            // SAFETY: nothing else uses the catchers.
            unsafe { catcher.destroy() };
        }
        if let Some(button) = &self.button {
            button.style_context().remove_class("open");
        }
    }

    /// Loads the applications again, if they've changed.
    fn reload_apps(&self) -> bool {
        if self.stale.replace(false) {
            self.apps.replace(apps::load());
            true
        } else {
            false
        }
    }

    /// Loads the applications again if they've changed, and refreshes the list if the menu is open.
    fn reload(self: &Rc<Self>) {
        if self.reload_apps() && self.is_open() {
            // The list refers to the old applications.
            self.fill_list();
        }
    }

    fn load_pins(&self) {
        let configured = self.state.config().start_menu().pinned.as_deref();
        self.pins.replace(Pins::load(configured));
    }

    /// Shows a context popover for the application or file at this height in the list.
    fn show_row_popover(self: &Rc<Self>, y: i32) {
        let Some(row) = self.list.row_at_y(y) else {
            return;
        };
        let target = self.rows.borrow().get(row.index() as usize).cloned();

        for child in self.pin_box.children() {
            self.pin_box.remove(&child);
        }

        match target {
            Some(Row::App { index, .. }) => {
                let app_info = self
                    .apps
                    .borrow()
                    .get(index)
                    .map(|app| (app.id.clone(), apps::actions(app)));
                let Some((id, actions)) = app_info else {
                    return;
                };

                for action in &actions {
                    let button = popover_button(&action.name);
                    let id = id.clone();
                    let command = action.command.clone();
                    button.connect_clicked(self.handler(move |inner| {
                        record_usage(id.clone());
                        inner.spawn(command.clone());
                    }));
                    self.pin_box.pack_start(&button, false, false, 0);
                }

                if !actions.is_empty() {
                    let divider = separator();
                    divider.set_margin_top(3);
                    divider.set_margin_bottom(3);
                    self.pin_box.pack_start(&divider, false, false, 0);
                }

                let pin_label = if self.pins.borrow().contains(&id) {
                    "Unpin from Start Menu"
                } else {
                    "Pin to Start Menu"
                };
                let pin_button = popover_button(pin_label);
                pin_button.connect_clicked(self.handler(move |inner| inner.toggle_pin(&id)));
                self.pin_box.pack_start(&pin_button, false, false, 0);
            }
            Some(Row::File(file)) => {
                let open = popover_button("Open");
                {
                    let path = file.path.clone();
                    open.connect_clicked(
                        self.handler(move |inner| inner.spawn(vec!["xdg-open".into(), path.clone()])),
                    );
                }
                self.pin_box.pack_start(&open, false, false, 0);

                if let Some(parent) = Path::new(&file.path).parent().map(path_string) {
                    let open_folder = popover_button("Open containing folder");
                    open_folder.connect_clicked(self.handler(move |inner| {
                        inner.spawn(vec!["xdg-open".into(), parent.clone()]);
                    }));
                    self.pin_box.pack_start(&open_folder, false, false, 0);
                }

                let copy = popover_button("Copy path");
                {
                    let path = file.path.clone();
                    copy.connect_clicked(self.handler(move |inner| {
                        gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&path);
                        inner.close();
                    }));
                }
                self.pin_box.pack_start(&copy, false, false, 0);
            }
            _ => return,
        }

        self.pin_box.show_all();
        self.list.select_row(Some(&row));
        self.pin_popover.set_pointing_to(&row.allocation());
        self.pin_popover.popup();
    }

    /// Pins or unpins the given application.
    fn toggle_pin(self: &Rc<Self>, id: &str) {
        self.pin_popover.hide();
        self.search.grab_focus_without_selecting();

        let configured = self.state.config().start_menu().pinned.as_deref();
        if let Err(e) = Pins::toggle(configured, id) {
            tracing::warn!(%e, "cannot save pinned applications");
            return;
        }
        self.load_pins();
        // Nothing else that can be listed depends on what's pinned.
        if matches!(*self.view.borrow(), View::Home) && self.search.text().trim().is_empty() {
            self.fill_list();
        }
    }

    /// Returns the IDs of the pinned applications currently shown at the top of the home view.
    fn visible_pinned_ids(&self) -> Vec<String> {
        if !matches!(*self.view.borrow(), View::Home) || !self.search.text().trim().is_empty() {
            return Vec::new();
        }
        let apps = self.apps.borrow();
        let pins = self.pins.borrow();
        self.rows
            .borrow()
            .iter()
            .take_while(|row| match row {
                Row::App { index, .. } => apps
                    .get(*index)
                    .is_some_and(|app| pins.contains(&app.id)),
                _ => false,
            })
            .filter_map(|row| match row {
                Row::App { index, .. } => apps.get(*index).map(|app| app.id.clone()),
                _ => None,
            })
            .collect()
    }

    fn begin_pin_drag(&self, start_y: f64) {
        self.clear_pin_drag();
        if self.pin_popover.get_visible() || self.power_popover.get_visible() {
            return;
        }

        let visible_pins = self.visible_pinned_ids();
        if visible_pins.is_empty() {
            return;
        }

        let Some(row) = self.list.row_at_y(start_y as i32) else {
            return;
        };
        let Ok(index) = usize::try_from(row.index()) else {
            return;
        };
        let Some(&Row::App {
            index: app_index, ..
        }) = self.rows.borrow().get(index)
        else {
            return;
        };

        let kind = if index < visible_pins.len() {
            if visible_pins.len() < 2 {
                return;
            }
            PinDragKind::Pinned
        } else {
            if !matches!(self.rows.borrow().get(visible_pins.len()), Some(Row::Separator)) {
                return;
            }
            let Some(separator) = self.list.row_at_index(visible_pins.len() as i32) else {
                return;
            };
            let Some(app_id) = self.apps.borrow().get(app_index).map(|app| app.id.clone()) else {
                return;
            };
            PinDragKind::Frequent {
                app_id,
                separator,
                in_pinned: false,
            }
        };

        let pinned_rows: Vec<gtk::ListBoxRow> = (0..visible_pins.len())
            .filter_map(|i| self.list.row_at_index(i as i32))
            .collect();

        let grab_offset_y = start_y - f64::from(row.allocation().y());
        self.pin_drag.replace(Some(PinDrag {
            kind,
            row,
            app_index,
            start_index: index,
            current_index: index,
            pinned_rows,
            order: Rc::default(),
            visible_pins,
            start_y,
            grab_offset_y,
            ghost: None,
        }));
    }

    fn update_pin_drag(&self, gesture: &gtk::GestureDrag, offset_x: f64, offset_y: f64) {
        let mut drag = self.pin_drag.borrow_mut();
        let Some(drag) = drag.as_mut() else {
            return;
        };

        if drag.ghost.is_none() {
            if !self
                .list
                .drag_check_threshold(0, 0, offset_x as i32, offset_y as i32)
            {
                return;
            }

            tracing::debug!(index = drag.start_index, "start menu pin drag started");

            // Claim the gesture in the capture phase so GTK's ListBox cancels its single-click
            // activation without losing the pointer grab.
            gesture.set_state(gtk::EventSequenceState::Claimed);

            // Reorder via a sort function instead of remove/insert: removing a ListBoxRow
            // unrealizes its GdkWindow and breaks the active pointer grab.
            let rows: Vec<gtk::ListBoxRow> = self
                .list
                .children()
                .into_iter()
                .filter_map(|child| child.downcast().ok())
                .collect();
            drag.order.replace(rows);
            let order = drag.order.clone();
            self.list.set_sort_func(Some(Box::new(move |a, b| {
                let order = order.borrow();
                let pos_a = order.iter().position(|r| r == a).unwrap_or(usize::MAX);
                let pos_b = order.iter().position(|r| r == b).unwrap_or(usize::MAX);
                pos_a.cmp(&pos_b) as i32
            })));

            let apps = self.apps.borrow();
            let ghost_row = row_widget(
                &apps,
                &Row::App {
                    index: drag.app_index,
                    nested: false,
                },
            );
            ghost_row.style_context().add_class("dragging");
            ghost_row.set_size_request(drag.row.allocated_width(), drag.row.allocated_height());

            // Wrap the ghost row in a single-row ListBox and select it so it automatically
            // inherits the active theme's `list row` and `row:selected` styling.
            let ghost = gtk::ListBox::new();
            ghost.set_selection_mode(gtk::SelectionMode::Single);
            ghost.add(&ghost_row);
            ghost.select_row(Some(&ghost_row));
            ghost.set_halign(Align::Start);
            ghost.set_valign(Align::Start);
            if let Some((left, _)) = drag.row.translate_coordinates(&self.list_overlay, 0, 0) {
                ghost.set_margin_start(left.max(0));
            }
            self.list_overlay.add_overlay(&ghost);
            self.list_overlay.set_overlay_pass_through(&ghost, true);
            ghost.show_all();
            drag.row.set_opacity(0.0);
            drag.ghost = Some(ghost);
        }

        let pin_count = drag.visible_pins.len();
        let row_height = drag.row.allocated_height();
        let min_y = self
            .list
            .row_at_index(0)
            .map_or(0, |first| first.allocation().y());
        let last_index = match drag.kind {
            PinDragKind::Pinned => pin_count as i32 - 1,
            PinDragKind::Frequent { .. } => self.rows.borrow().len() as i32 - 1,
        };
        let max_y = self.list.row_at_index(last_index).map_or(min_y, |last| {
            let alloc = last.allocation();
            (alloc.y() + alloc.height() - row_height).max(min_y)
        });

        let row_top = ((drag.start_y + offset_y - drag.grab_offset_y).round() as i32)
            .clamp(min_y, max_y);
        if let Some(ghost) = &drag.ghost
            && let Some((_, top)) = self.list.translate_coordinates(&self.list_overlay, 0, row_top)
        {
            ghost.set_margin_top(top.max(0));
        }

        let center_y = row_top + row_height / 2;
        let target_index = match &mut drag.kind {
            PinDragKind::Pinned => drag
                .pinned_rows
                .iter()
                .filter(|other| *other != &drag.row)
                .filter(|other| {
                    let alloc = other.allocation();
                    alloc.y() + alloc.height() / 2 < center_y
                })
                .count(),
            PinDragKind::Frequent {
                separator,
                in_pinned,
                ..
            } => {
                let sep_alloc = separator.allocation();
                let sep_mid = sep_alloc.y() + sep_alloc.height() / 2;
                if center_y < sep_mid {
                    *in_pinned = true;
                    drag.pinned_rows
                        .iter()
                        .filter(|other| {
                            let alloc = other.allocation();
                            alloc.y() + alloc.height() / 2 < center_y
                        })
                        .count()
                } else {
                    *in_pinned = false;
                    drag.start_index
                }
            }
        };

        if target_index != drag.current_index {
            {
                let mut order = drag.order.borrow_mut();
                if let Some(pos) = order.iter().position(|r| r == &drag.row) {
                    let moved = order.remove(pos);
                    let len = order.len();
                    order.insert(target_index.min(len), moved);
                }
            }
            drag.current_index = target_index;
            self.list.invalidate_sort();
        }
    }

    fn end_pin_drag(self: &Rc<Self>) {
        let Some(drag) = self.pin_drag.take() else {
            return;
        };
        let was_dragging = drag.ghost.is_some();
        if let Some(ghost) = drag.ghost {
            self.list_overlay.remove(&ghost);
        }
        drag.row.set_opacity(1.0);
        self.list.set_sort_func(None);
        if !was_dragging {
            return;
        }

        self.suppress_activate.set(true);
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.suppress_activate.set(false);
            }
        });

        let configured = self.state.config().start_menu().pinned.as_deref();
        match drag.kind {
            PinDragKind::Pinned if drag.current_index != drag.start_index => {
                let mut remaining = drag.visible_pins;
                let dragged_id = remaining.remove(drag.start_index);
                let before_id = remaining.get(drag.current_index).map(String::as_str);
                if let Err(e) = Pins::pin_before(configured, &dragged_id, before_id) {
                    tracing::warn!(%e, "cannot save pinned applications");
                }
                self.load_pins();
                self.fill_list();
                self.select(drag.current_index as i32);
            }
            PinDragKind::Frequent {
                app_id,
                in_pinned: true,
                ..
            } => {
                let before_id = drag.visible_pins.get(drag.current_index).map(String::as_str);
                if let Err(e) = Pins::pin_before(configured, &app_id, before_id) {
                    tracing::warn!(%e, "cannot save pinned applications");
                }
                self.load_pins();
                self.fill_list();
                self.select(drag.current_index as i32);
            }
            _ => {}
        }
        self.search.grab_focus_without_selecting();
    }

    fn cancel_pin_drag(self: &Rc<Self>) {
        let moved = self.clear_pin_drag();
        if moved {
            self.fill_list();
        }
    }

    /// Cleans up any active pin drag visuals and returns whether rows had been moved.
    fn clear_pin_drag(&self) -> bool {
        let Some(drag) = self.pin_drag.take() else {
            return false;
        };
        if let Some(ghost) = drag.ghost {
            self.list_overlay.remove(&ghost);
        }
        drag.row.set_opacity(1.0);
        self.list.set_sort_func(None);
        drag.current_index != drag.start_index
    }

    fn toggle_all_programs(self: &Rc<Self>) {
        let view = match *self.view.borrow() {
            View::Home => View::All(Vec::new()),
            View::All(_) => View::Home,
        };
        self.view.replace(view);
        self.fill_list();
        self.search.grab_focus();
    }

    /// Lists whatever should be listed at the moment.
    fn fill_list(self: &Rc<Self>) {
        self.clear_pin_drag();
        let apps = self.apps.borrow();
        let query = self.search.text();
        let searching = !query.trim().is_empty();
        let rows = if searching {
            apps::search(&apps, &self.usage.borrow(), &query)
        } else {
            match &*self.view.borrow() {
                View::Home => apps::home(&apps, &self.pins.borrow(), &self.usage.borrow()),
                View::All(open) => apps::all(&apps, open),
            }
        };

        for child in self.list.children() {
            self.list.remove(&child);
        }
        for row in &rows {
            self.list.add(&row_widget(&apps, row));
        }
        self.list.show_all();

        self.file_rows_start.set(rows.len());
        self.rows.replace(rows);
        self.search_id.set(self.search_id.get() + 1);
        if searching {
            self.select_best_match();
            self.search_files(true);
        }

        // This isn't useful during a search, but hiding it would change the size of the menu.
        self.all_programs.set_sensitive(!searching);
        self.all_programs
            .set_opacity(if searching { 0.0 } else { 1.0 });
        self.all_programs.set_label(match *self.view.borrow() {
            View::Home => "▸  All Programs",
            View::All(_) => "◂  Back",
        });
        align_label(&self.all_programs);
    }

    /// Selects the first result, so that pressing enter opens it.
    fn select_best_match(&self) {
        let first = self
            .rows
            .borrow()
            .iter()
            .position(|row| matches!(row, Row::App { .. } | Row::File(_)));
        if let Some(first) = first {
            self.list
                .select_row(self.list.row_at_index(first as i32).as_ref());
        }
    }

    /// Looks for files in the background, unless that's already happening or a fresh index exists.
    ///
    /// Until that's done, searches use the files from the last time.
    fn find_files(self: &Rc<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let fresh = FILES.with_borrow(|files| {
            files.as_ref().is_some_and(|cached| {
                cached.scope == scope
                    && cached
                        .loaded_at
                        .is_some_and(|loaded_at| loaded_at.elapsed() < FILE_INDEX_TTL)
            })
        });
        if fresh || self.finding_files.replace(true) {
            return;
        }

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let index = gio::spawn_blocking({
                let scope = scope.clone();
                move || Index::load(&scope)
            })
            .await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.finding_files.set(false);
            match index {
                Ok(index) => {
                    FILES.set(Some(CachedFiles {
                        scope,
                        index: Arc::new(index),
                        loaded_at: Some(Instant::now()),
                    }));
                }
                Err(_) => {
                    tracing::error!("error received from gio while waiting for task");
                    // Without this, it would look like they're still being looked for.
                    if inner.files().is_none() {
                        FILES.set(Some(CachedFiles {
                            scope,
                            index: Arc::default(),
                            loaded_at: None,
                        }));
                    }
                }
            }
            if inner.is_open() && !inner.search.text().trim().is_empty() {
                inner.search_files(false);
            }
        });
    }

    /// Returns the files to search, if they've been found.
    fn files(&self) -> Option<Arc<Index>> {
        FILES.with_borrow(|files| {
            let cached = files.as_ref()?;
            (Some(&cached.scope) == self.scope.as_ref()).then(|| cached.index.clone())
        })
    }

    /// Searches for files in the background, and lists them after the applications.
    fn search_files(self: &Rc<Self>, debounce: bool) {
        if self.scope.is_none() {
            self.set_file_rows(Vec::new());
            return;
        }
        let Some(index) = self.files() else {
            // This is called again once the files have been found.
            self.set_file_rows(vec![Row::Heading("Looking for files…".into())]);
            return;
        };

        let id = self.search_id.get() + 1;
        self.search_id.set(id);
        let query = self.search.text();
        let limit = self.state.config().start_menu().files.max_results;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if debounce {
                glib::timeout_future(FILE_SEARCH_DEBOUNCE).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if !inner.is_open() || inner.search_id.get() != id {
                    return;
                }
            }

            let result = gio::spawn_blocking(move || index.search(&query, limit)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !inner.is_open() || inner.search_id.get() != id {
                return;
            }
            let Ok((total, files)) = result else {
                tracing::error!("error received from gio while waiting for task");
                return;
            };
            let heading = (!files.is_empty()).then(|| Row::Heading(format!("Files ({total})")));
            inner.set_file_rows(
                heading
                    .into_iter()
                    .chain(files.into_iter().map(Row::File))
                    .collect(),
            );
        });
    }

    /// Replaces the rows after the applications, without changing what's selected if possible.
    fn set_file_rows(self: &Rc<Self>, mut new: Vec<Row>) {
        let start = self.file_rows_start.get();
        if start == 0 && new.is_empty() {
            new.push(Row::Heading("No items match your search.".into()));
        }
        if self.rows.borrow()[start..] == new {
            return;
        }

        let selected = self
            .list
            .selected_row()
            .and_then(|row| self.rows.borrow().get(row.index() as usize).cloned());
        for child in self.list.children().into_iter().skip(start) {
            self.list.remove(&child);
        }
        let mut images = Vec::new();
        for row in &new {
            let widget = row_widget(&self.apps.borrow(), row);
            widget.show_all();
            self.list.add(&widget);
            if let (Row::File(file), Some(image)) = (row, row_image(&widget))
                && !file.directory
            {
                images.push((file.path.clone(), image));
            }
        }
        if self.state.config().start_menu().files.thumbnails {
            self.load_thumbnails(images);
        }
        let mut rows = self.rows.borrow_mut();
        rows.truncate(start);
        rows.extend(new);
        let selected = selected.and_then(|selected| rows.iter().position(|row| *row == selected));
        drop(rows);

        match selected {
            Some(index) => self
                .list
                .select_row(self.list.row_at_index(index as i32).as_ref()),
            None => self.select_best_match(),
        }
    }

    /// Replaces the icons of files with thumbnails, as they're loaded in the background.
    fn load_thumbnails(self: &Rc<Self>, images: Vec<(String, gtk::Image)>) {
        let scale = self.window.scale_factor();
        let mut missing = Vec::new();
        for (path, image) in images {
            match self.thumbnails.borrow().get(&path) {
                Some(Some(thumbnail)) => show_thumbnail(&image, thumbnail, scale),
                Some(None) => {}
                None => missing.push((path, image.downgrade())),
            }
        }

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // Loading one at a time leaves threads free for the next search.
            for (path, image) in missing {
                // Once there are other results, there's no point in loading the rest.
                if image.upgrade().is_none() {
                    return;
                }
                let thumbnail = gio::spawn_blocking({
                    let path = path.clone();
                    move || Thumbnail::load(&path, FILE_ICON_SIZE * scale)
                })
                .await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let thumbnail = thumbnail.ok().flatten().map(Thumbnail::into_pixbuf);
                if let (Some(image), Some(thumbnail)) = (image.upgrade(), &thumbnail) {
                    show_thumbnail(&image, thumbnail, scale);
                }
                inner.thumbnails.borrow_mut().insert(path, thumbnail);
            }
        });
    }

    /// Opens the directory that the selected file is in.
    fn open_parent(&self) {
        let parent = self.list.selected_row().and_then(|row| {
            match self.rows.borrow().get(row.index() as usize)? {
                Row::File(file) => Path::new(&file.path).parent().map(path_string),
                _ => None,
            }
        });
        if let Some(parent) = parent {
            self.spawn(vec!["xdg-open".into(), parent]);
        }
    }

    fn activate(self: &Rc<Self>, index: i32) {
        let row = usize::try_from(index)
            .ok()
            .and_then(|index| self.rows.borrow().get(index).cloned());
        match row {
            Some(Row::App { index, .. }) => {
                let app = self
                    .apps
                    .borrow()
                    .get(index)
                    .map(|app| (app.id.clone(), path_string(&app.path)));
                if let Some((id, path)) = app {
                    record_usage(id);
                    self.spawn(vec!["gio".into(), "launch".into(), path]);
                }
            }
            Some(Row::Folder { name, .. }) => {
                if let View::All(open) = &mut *self.view.borrow_mut() {
                    if open.contains(&name) {
                        open.retain(|folder| *folder != name);
                    } else {
                        open.push(name);
                    }
                }
                let position = self.scroll.vadjustment().value();
                self.fill_list();
                self.select(index);
                self.scroll.vadjustment().set_value(position);
            }
            Some(Row::File(file)) => self.spawn(vec!["xdg-open".into(), file.path]),
            Some(Row::Heading(_) | Row::Separator) | None => {}
        }
    }

    /// Closes the menu and runs a command.
    ///
    /// Niri runs it instead of us, so that it doesn't end up as a part of Waybar: that could, for
    /// instance, take every application down with it when it's restarted.
    fn spawn(&self, command: Vec<String>) {
        self.close();

        let niri = *self.state.niri();
        glib::spawn_future_local(async move {
            let action = Action::Spawn { command };
            match gio::spawn_blocking(move || niri.perform(vec![action])).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(%e, "error running command"),
                Err(_) => tracing::error!("error received from gio while waiting for task"),
            }
        });
    }

    fn key_pressed(self: &Rc<Self>, event: &gdk::EventKey) -> Propagation {
        match event.keyval() {
            // The popovers handle their own keys.
            _ if self.power_popover.get_visible() || self.pin_popover.get_visible() => {
                Propagation::Proceed
            }
            key::Escape => {
                let home = matches!(*self.view.borrow(), View::Home);
                if home && self.search.text().is_empty() {
                    self.close();
                } else {
                    self.view.replace(View::Home);
                    self.search.set_text("");
                    self.fill_list();
                    self.search.grab_focus();
                }
                Propagation::Stop
            }
            key::Return | key::KP_Enter
                if self.search.has_focus()
                    && event.state().contains(gdk::ModifierType::CONTROL_MASK) =>
            {
                self.open_parent();
                Propagation::Stop
            }
            key::Down | key::KP_Down if self.search.has_focus() => {
                self.move_selection(1);
                Propagation::Stop
            }
            key::Up | key::KP_Up if self.search.has_focus() => {
                self.move_selection(-1);
                Propagation::Stop
            }
            _ => Propagation::Proceed,
        }
    }

    /// Selects the next row in the given direction that can be, wrapping around at the ends.
    fn move_selection(&self, step: i32) {
        let next = next_row(
            &self.rows.borrow(),
            self.list.selected_row().map(|row| row.index()),
            step,
        );
        if let Some(next) = next {
            self.select(next);
        }
    }

    /// Selects a row, and scrolls to it.
    ///
    /// The search box keeps the keyboard focus, so Gtk doesn't do the scrolling for us.
    fn select(&self, index: i32) {
        let Some(row) = self.list.row_at_index(index) else {
            return;
        };
        self.list.select_row(Some(&row));
        let area = row.allocation();
        self.scroll
            .vadjustment()
            .clamp_page(area.y().into(), (area.y() + area.height()).into());
    }

    /// Fills in the right hand side.
    fn fill_places(self: &Rc<Self>, places: &gtk::Box) {
        let config = self.state.config().start_menu();

        let picture = user_picture(places.scale_factor());
        picture.style_context().add_class("picture");
        picture.set_halign(Align::Center);
        places.pack_start(&picture, false, false, 0);

        let home = glib::home_dir();
        let name = Some(glib::real_name())
            .filter(|name| !name.is_empty() && name != "Unknown")
            .unwrap_or_else(glib::user_name);
        let name = name.to_string_lossy();
        self.add_place(places, &name, vec!["xdg-open".into(), path_string(&home)]);
        for (name, directory) in [
            ("Documents", UserDirectory::Documents),
            ("Pictures", UserDirectory::Pictures),
            ("Music", UserDirectory::Music),
            ("Videos", UserDirectory::Videos),
            ("Downloads", UserDirectory::Downloads),
        ] {
            // Directories that are turned off are set to the home directory.
            if let Some(path) = glib::user_special_dir(directory).filter(|path| *path != home) {
                self.add_place(places, name, vec!["xdg-open".into(), path_string(&path)]);
            }
        }

        // CSS margins would count towards the separator's height, and hide it.
        let divider = separator();
        divider.set_margin_top(4);
        divider.set_margin_bottom(4);
        places.pack_start(&divider, false, false, 0);
        self.add_place(places, "Computer", vec!["xdg-open".into(), "/".into()]);
        let settings = ["systemsettings.desktop", "org.gnome.Settings.desktop"]
            .into_iter()
            .find_map(gio::DesktopAppInfo::new)
            .and_then(|info| info.filename());
        if let Some(path) = settings {
            self.add_place(
                places,
                "Control Panel",
                vec!["gio".into(), "launch".into(), path_string(&path)],
            );
        }
        for Link {
            name,
            command,
            icon: icon_name,
        } in &config.links
        {
            let button = self.add_place(places, name, shell(command));
            if let Some(name) = icon_name {
                button.set_image(Some(&icon(name, 16)));
                button.set_always_show_image(true);
            }
        }

        let power = gtk::Box::new(Orientation::Horizontal, 0);
        power.style_context().add_class("power");
        places.pack_end(&power, false, false, 0);

        let commands = &config.power;
        let shut_down = self.place_button("Shut down", shell(&commands.shut_down));
        power.pack_start(&shut_down, true, true, 0);

        let options = gtk::Box::new(Orientation::Vertical, 0);
        for (name, command) in [
            ("Log off", &commands.log_off),
            ("Lock", &commands.lock),
            ("Restart", &commands.restart),
            ("Sleep", &commands.sleep),
        ] {
            let button = self.place_button(name, shell(command));
            options.pack_start(&button, false, false, 0);
        }
        options.show_all();
        let more = &self.power_options;
        self.power_popover.add(&options);
        more.set_popover(Some(&self.power_popover));
        power.pack_start(more, false, false, 0);

        places.show_all();
    }

    fn add_place(
        self: &Rc<Self>,
        places: &gtk::Box,
        name: &str,
        command: Vec<String>,
    ) -> gtk::Button {
        let button = self.place_button(name, command);
        places.pack_start(&button, false, false, 0);
        button
    }

    /// Creates a button that runs a command.
    fn place_button(self: &Rc<Self>, name: &str, command: Vec<String>) -> gtk::Button {
        let button = gtk::Button::with_label(name);
        button.set_relief(ReliefStyle::None);
        align_label(&button);
        button.connect_clicked(self.handler(move |inner| inner.spawn(command.clone())));
        button
    }
}

/// Finds the next application, folder, or file after the selected row, wrapping around at the ends.
fn next_row(rows: &[Row], selected: Option<i32>, step: i32) -> Option<i32> {
    let len = rows.len() as i32;
    let start = selected.unwrap_or(if step > 0 { -1 } else { len });
    (1..=len)
        .map(|n| (start + n * step).rem_euclid(len))
        .find(|index| {
            matches!(
                rows[*index as usize],
                Row::App { .. } | Row::Folder { .. } | Row::File(_)
            )
        })
}

fn row_widget(apps: &[App], row: &Row) -> gtk::ListBoxRow {
    let widget = gtk::ListBoxRow::new();
    // The search box keeps the keyboard focus.
    widget.set_can_focus(false);
    // ListBoxRow has its own GdkWindow and doesn't listen for motion events by default, which
    // GestureDrag needs to track pointer movement while a button is held.
    widget.add_events(gdk::EventMask::BUTTON_MOTION_MASK);

    let contents = gtk::Box::new(Orientation::Horizontal, 8);
    let label = |text: &str| {
        let label = gtk::Label::new(Some(text));
        label.set_xalign(0.0);
        label.set_ellipsize(EllipsizeMode::End);
        label
    };
    match row {
        Row::App { index, nested } => {
            let app = &apps[*index];
            let image = match &app.icon {
                Some(icon) => gtk::Image::from_gicon(icon, gtk::IconSize::LargeToolbar),
                None => gtk::Image::from_icon_name(
                    Some("application-x-executable"),
                    gtk::IconSize::LargeToolbar,
                ),
            };
            // Applications can have any size of icon, unless they're told otherwise.
            image.set_pixel_size(if *nested { 16 } else { 24 });
            contents.add(&image);
            contents.add(&label(&app.name));
            widget.set_tooltip_text(app.description.as_deref());
            if *nested {
                widget.style_context().add_class("nested");
            }
        }
        Row::Folder { name, open } => {
            // Themes for dark backgrounds can have small icons that don't show up on a light one, but
            // symbolic icons get their colour from the CSS.
            let icon = if *open {
                "folder-open-symbolic"
            } else {
                "folder-symbolic"
            };
            let image = gtk::Image::from_icon_name(Some(icon), gtk::IconSize::Menu);
            image.set_pixel_size(16);
            contents.add(&image);
            contents.add(&label(name));
            widget.style_context().add_class("folder");
        }
        Row::File(File { path, directory }) => {
            let path = Path::new(path);
            let kind = if *directory {
                "inode/directory".into()
            } else {
                content_type(&path.to_string_lossy())
            };
            let image = gtk::Image::from_gicon(
                &gio::content_type_get_icon(&kind),
                gtk::IconSize::LargeToolbar,
            );
            image.set_pixel_size(FILE_ICON_SIZE);
            // Thumbnails can be narrower, but the names should still line up.
            image.set_size_request(FILE_ICON_SIZE, FILE_ICON_SIZE);
            contents.add(&image);
            let name = path.file_name().unwrap_or(path.as_os_str());
            let text = gtk::Box::new(Orientation::Vertical, 0);
            text.set_valign(Align::Center);
            text.add(&label(&name.to_string_lossy()));
            if let Some(parent) = path.parent() {
                let location = label(&short_path(parent, &glib::home_dir()));
                // The end is what tells similar paths apart.
                location.set_ellipsize(EllipsizeMode::Start);
                location.style_context().add_class("location");
                text.add(&location);
            }
            contents.add(&text);
            widget.style_context().add_class("file");
            widget.set_tooltip_text(path.to_str());
        }
        Row::Heading(text) => {
            contents.add(&label(text));
            widget.style_context().add_class("heading");
        }
        Row::Separator => {
            let separator = separator();
            contents.pack_start(&separator, true, true, 0);
            widget.style_context().add_class("divider");
        }
    }
    if matches!(row, Row::Heading(_) | Row::Separator) {
        widget.set_activatable(false);
        widget.set_selectable(false);
    }
    widget.add(&contents);
    widget
}

/// Guesses the type of a file from its name, without looking at what's in it.
fn content_type(path: &str) -> glib::GString {
    // The safe version can't leave out the data. If it's given none, it takes the file to be empty
    // when there's more than one type with the same extension, which includes PNGs.
    //
    // SAFETY: the path is valid during the call, everything else can be null, and we own the result,
    // which is never null.
    unsafe {
        from_glib_full(gio::ffi::g_content_type_guess(
            path.to_glib_none().0,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
        ))
    }
}

/// Returns the image at the start of a row.
fn row_image(row: &gtk::ListBoxRow) -> Option<gtk::Image> {
    let contents = row.child()?.downcast::<gtk::Box>().ok()?;
    contents.children().into_iter().next()?.downcast().ok()
}

fn show_thumbnail(image: &gtk::Image, thumbnail: &Pixbuf, scale: i32) {
    let surface = thumbnail.create_surface(scale, None::<&gdk::Window>);
    if surface.is_some() {
        image.set_from_surface(surface.as_ref());
    }
}

/// Creates a separator that can be seen even if Waybar's style removes minimum heights.
fn separator() -> gtk::Separator {
    let separator = gtk::Separator::new(Orientation::Horizontal);
    separator.set_size_request(-1, 1);
    separator
}

/// Creates a button for a context popover.
fn popover_button(name: &str) -> gtk::Button {
    let button = gtk::Button::with_label(name);
    button.set_relief(ReliefStyle::None);
    align_label(&button);
    button
}

/// Records an application launch on a background thread.
fn record_usage(id: String) {
    glib::spawn_future_local(async move {
        if gio::spawn_blocking(move || Usage::record(&id))
            .await
            .is_err()
        {
            tracing::error!("error received from gio while waiting for task");
        }
    });
}

/// Puts a button's label at the start of the button, and lets it be cut short.
fn align_label(button: &gtk::Button) {
    if let Some(label) = button
        .child()
        .and_then(|child| child.downcast::<gtk::Label>().ok())
    {
        label.set_xalign(0.0);
        label.set_ellipsize(EllipsizeMode::End);
    }
}

/// Loads an icon from the icon theme, or a file if the name is an absolute path.
fn icon(name: &str, size: i32) -> gtk::Image {
    let image = if Path::new(name).is_absolute() {
        let icon = gio::FileIcon::new(&gio::File::for_path(name));
        gtk::Image::from_gicon(&icon, gtk::IconSize::Button)
    } else {
        gtk::Image::from_icon_name(Some(name), gtk::IconSize::Button)
    };
    image.set_pixel_size(size);
    image
}

/// Loads the picture that the user has chosen for their account, if there is one.
fn user_picture(scale: i32) -> gtk::Image {
    let home = glib::home_dir();
    let size = PICTURE_SIZE * scale;
    [
        PathBuf::from("/var/lib/AccountsService/icons").join(glib::user_name()),
        home.join(".face"),
        home.join(".face.icon"),
    ]
    .into_iter()
    .filter(|path| path.exists())
    .find_map(|path| Pixbuf::from_file_at_size(path, size, size).ok())
    .and_then(|picture| picture.create_surface(scale, None::<&gdk::Window>))
    .map(|surface| gtk::Image::from_surface(Some(&surface)))
    .unwrap_or_else(|| icon("avatar-default", PICTURE_SIZE))
}

/// Makes a window's own background transparent.
fn see_through(window: &gtk::Window) {
    window.style_context().add_class("niri-taskbar-popup");
    add_base_css(window);
    window.set_visual(
        WidgetExt::screen(window)
            .and_then(|screen| screen.rgba_visual())
            .as_ref(),
    );
}

/// Returns true if any of the words in some text start with a prefix.
fn starts_word(text: &str, prefix: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(prefix))
}

fn shell(command: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), command.into()]
}

/// Formats a path to be read, with the home directory as `~`.
fn short_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path_string(path),
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_paths_start_from_home() {
        let short = |path: &str| short_path(Path::new(path), Path::new("/home/me"));
        assert_eq!(short("/home/me"), "~");
        assert_eq!(short("/home/me/a/b"), "~/a/b");
        assert_eq!(short("/home/melon/a"), "/home/melon/a");
        assert_eq!(short("/mnt"), "/mnt");
    }

    #[test]
    fn selection_skips_headings_and_wraps() {
        let app = |index| Row::App {
            index,
            nested: false,
        };
        let rows = [
            Row::Heading("Programs".into()),
            app(0),
            Row::Separator,
            app(1),
        ];
        assert_eq!(next_row(&rows, None, 1), Some(1));
        assert_eq!(next_row(&rows, None, -1), Some(3));
        assert_eq!(next_row(&rows, Some(1), 1), Some(3));
        assert_eq!(next_row(&rows, Some(3), 1), Some(1));
        assert_eq!(next_row(&rows, Some(1), -1), Some(3));
        assert_eq!(next_row(&rows[..1], None, 1), None);
        assert_eq!(next_row(&[], None, 1), None);
    }
}
