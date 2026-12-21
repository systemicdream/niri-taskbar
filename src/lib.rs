use std::{
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    sync::{Arc, LazyLock, Mutex},
};

use button::{Button, Layout};
use config::Config;
use error::Error;
use futures::StreamExt;
use niri::{Snapshot, Window};
use notify::EnrichedNotification;
use output::Matcher;
use process::Process;
use state::{Event, State};
use tracing_subscriber::{EnvFilter, fmt::format::FmtSpan};
use waybar_cffi::{
    Module,
    gtk::{
        self, Orientation, gio,
        glib::MainContext,
        prelude::{Cast, OverlayExt},
        traits::{BoxExt, ContainerExt, StyleContextExt, WidgetExt},
    },
    waybar_module,
};

mod button;
mod config;
mod error;
mod icon;
mod niri;
mod notify;
mod output;
mod process;
mod reorder;
mod state;

static TRACING: LazyLock<()> = LazyLock::new(|| {
    if let Err(e) = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_span_events(FmtSpan::CLOSE)
        .try_init()
    {
        eprintln!("cannot install global tracing subscriber: {e}");
    }
});

struct TaskbarModule {}

impl Module for TaskbarModule {
    type Config = Config;

    fn init(info: &waybar_cffi::InitInfo, config: Config) -> Self {
        // Ensure tracing-subscriber is initialised.
        *TRACING;

        let module = Self {};
        let state = State::new(config);

        let context = MainContext::default();
        if let Err(e) = context.block_on(init(info, state)) {
            tracing::error!(%e, "Niri taskbar module init failed");
        }

        module
    }
}

waybar_module!(TaskbarModule);

#[tracing::instrument(level = "DEBUG", skip_all, err)]
async fn init(info: &waybar_cffi::InitInfo, state: State) -> Result<(), Error> {
    // Set up the box that we'll use to contain the actual window buttons.
    let root = info.get_root_widget();
    let container = gtk::Box::new(Orientation::Horizontal, 0);
    container.style_context().add_class("niri-taskbar");

    // The overlay lets a dragged button float above the others.
    let overlay = gtk::Overlay::new();
    overlay.style_context().add_class("niri-taskbar-overlay");
    overlay.add(&container);
    overlay.show();
    root.add(&overlay);

    // We need to spawn a task to receive the window snapshots and update the container.
    let context = MainContext::default();
    context.spawn_local(async move { Instance::new(state, container).task().await });

    Ok(())
}

struct Instance {
    buttons: BTreeMap<u64, Button>,
    /// The widgets that hold the buttons of each column.
    columns: BTreeMap<ColumnKey, Column>,
    container: gtk::Box,
    last_snapshot: Option<Snapshot>,
    state: State,
}

impl Instance {
    pub fn new(state: State, container: gtk::Box) -> Self {
        Self {
            buttons: Default::default(),
            columns: Default::default(),
            container,
            last_snapshot: None,
            state,
        }
    }

    pub async fn task(&mut self) {
        // We have to build the output filter here, because until the Glib event loop has run the
        // container hasn't been realised, which means we can't figure out which output we're on.
        let output_filter = Arc::new(Mutex::new(
            self.build_output_filter(output::Filter::ShowAll).await,
        ));

        let mut stream = Box::pin(self.state.event_stream());
        while let Some(event) = stream.next().await {
            match event {
                Event::Notification(notification) => self.process_notification(notification).await,
                Event::WindowSnapshot(windows) => {
                    self.process_window_snapshot(windows, output_filter.clone())
                        .await
                }
                Event::WindowDropped(id) => self.process_drop(id, output_filter.clone()).await,
                Event::OutputsChanged => {
                    let current = output_filter.lock().expect("output filter lock").clone();
                    let new_filter = self.build_output_filter(current).await;
                    *output_filter.lock().expect("output filter lock") = new_filter;

                    // Apply the new filter now, rather than waiting for the next window event.
                    if let Some(windows) = self.last_snapshot.take() {
                        self.process_window_snapshot(windows, output_filter.clone())
                            .await;
                    }
                }
            }
        }
    }

    /// Figures out which output this bar is on.
    ///
    /// If that can't be determined, the current filter is kept: Niri and Gdk can briefly disagree
    /// while outputs are changing.
    #[tracing::instrument(level = "DEBUG", skip(self), ret)]
    async fn build_output_filter(&self, current: output::Filter) -> output::Filter {
        if self.state.config().show_all_outputs() {
            return output::Filter::ShowAll;
        }

        // OK, so we need to figure out what output we're on. Easy, right?
        //
        // Not so fast!
        //
        // In-tree Waybar modules have access to a Wayland client called `Client`, which they can
        // use to access the `wl_display` the bar is created against, and further access metadata
        // from there. Unfortunately, none of that is exposed in CFFI, and, honestly, I'm not really
        // sure how you would trivially wrap it in a C API.
        //
        // We have the Gtk 3 container, though, so that's something — we have to wait until the
        // window has been realised, but that's happened by the time we're in the main loop
        // callback. The problem is that we're also using Gdk 3, which doesn't expose the connection
        // name of the monitor in use, which is the only thing we can match against the Niri output
        // configuration.
        //
        // Now, this wouldn't be so bad on its own, because we _can_ get to the `wl_output` via
        // `gdkwayland`, and version 4 of the core Wayland protocol includes the output name.
        // Unfortunately, we have no way of accessing Gdk's Wayland connection, and Wayland
        // identifiers aren't stable across connections, so we can't just connect to Wayland
        // ourselves and enumerate the outputs. (Trust me, I tried.)
        //
        // So, until Waybar migrates to Gtk 4, that leaves us without a truly reliable solution.
        //
        // What we'll do instead is match up what we can. Niri can tell us everything we want to
        // know about the output, and Gdk 3 does include things like the output geometry, make, and
        // model. So we'll match on those and hope for the best.
        let niri = *self.state.niri();
        let outputs = match gio::spawn_blocking(move || niri.outputs()).await {
            Ok(Ok(outputs)) => outputs,
            Ok(Err(e)) => {
                tracing::warn!(%e, "cannot get Niri outputs");
                return current;
            }
            Err(_) => {
                tracing::error!("error received from gio while waiting for task");
                return current;
            }
        };

        // If there's only one output, then none of this matching stuff matters anyway.
        if outputs.len() == 1 {
            return output::Filter::ShowAll;
        }

        let Some(window) = self.container.window() else {
            tracing::warn!("cannot get Gdk window for container");
            return current;
        };

        let display = window.display();
        let Some(monitor) = display.monitor_at_window(&window) else {
            tracing::warn!(display = ?window.display(), geometry = ?window.geometry(), "cannot get monitor for window");
            return current;
        };

        for (name, output) in outputs.into_iter() {
            let matches = output::Matcher::new(&monitor, &output);
            if matches == Matcher::all() {
                return output::Filter::Only(name);
            }
        }

        tracing::warn!(?monitor, "no Niri output matched the Gdk monitor");
        current
    }

    #[tracing::instrument(level = "TRACE", skip(self))]
    async fn process_notification(&mut self, notification: Box<EnrichedNotification>) {
        // We'll try to set the urgent class on the relevant window if we can
        // figure out which toplevel is associated with the notification.
        //
        // Obviously, for that, we need toplevels.
        let Some(toplevels) = &self.last_snapshot else {
            return;
        };

        if let Some(mut pid) = notification.pid() {
            tracing::trace!(
                pid,
                "got notification with PID; trying to match it to a toplevel"
            );

            // If we have the sender PID — either from the notification itself,
            // or D-Bus — then the heuristic we'll use is to walk up from the
            // sender PID and see if any of the parents are toplevels.
            //
            // The easiest way to do that is with a map, which we can build from
            // the toplevels.
            let pids = PidWindowMap::new(toplevels.iter());

            // We'll track if we found anything, since we might fall back to
            // some fuzzy matching.
            let mut found = false;

            loop {
                if let Some(window) = pids.get(pid) {
                    // If the window is already focused, there isn't really much
                    // to do.
                    if !window.is_focused {
                        if let Some(button) = self.buttons.get(&window.id) {
                            tracing::trace!(
                                ?button,
                                ?window,
                                pid,
                                "found matching window; setting urgent"
                            );
                            button.set_urgent();
                            found = true;
                        }
                    }
                }

                match Process::new(pid).await {
                    Ok(Process { ppid }) => {
                        if let Some(ppid) = ppid {
                            // Keep walking up.
                            pid = ppid;
                        } else {
                            // There are no more parents.
                            break;
                        }
                    }
                    Err(e) => {
                        // On error, we'll log but do nothing else: this
                        // shouldn't be fatal for the bar, since it's possible
                        // the process has simply already exited.
                        tracing::info!(pid, %e, "error walking up process tree");
                        break;
                    }
                }
            }

            // If we marked one or more toplevels as urgent, then we're done.
            if found {
                return;
            }
        }

        tracing::trace!("no PID in notification, or no match found");

        // Otherwise, we'll fall back to the desktop entry if we got one, and
        // see what we can find.
        //
        // There are a bunch of things that can get in the way here.
        // Applications don't necessarily know the application ID they're
        // registered under on the system: Flatpaks, for instance, have no idea
        // what the Flatpak actually called them when installed. So we'll do our
        // best and make some educated guesses, but that's really what it is.
        if !self.state.config().notifications_use_desktop_entry() {
            tracing::trace!("use of desktop entries is disabled; no match found");
            return;
        }
        let Some(desktop_entry) = &notification.notification().hints.desktop_entry else {
            tracing::trace!("no desktop entry found in notification; nothing more to be done");
            return;
        };

        // So we only have to walk the window list once, we'll keep track of the
        // fuzzy matches we find, even if we don't use them.
        let use_fuzzy = self.state.config().notifications_use_fuzzy_matching();
        let mut fuzzy = Vec::new();

        // XXX: do we still need this with fuzzy matching?
        let mapped = self
            .state
            .config()
            .notifications_app_map(desktop_entry)
            .unwrap_or(desktop_entry);
        let mapped_lower = mapped.to_lowercase();
        let mapped_last_lower = mapped
            .split('.')
            .next_back()
            .unwrap_or_default()
            .to_lowercase();

        let mut found = false;
        for window in toplevels.iter() {
            let Some(app_id) = window.app_id.as_deref() else {
                continue;
            };

            if app_id == mapped {
                if let Some(button) = self.buttons.get(&window.id) {
                    tracing::trace!(app_id, ?button, ?window, "toplevel match found via app ID");
                    button.set_urgent();
                    found = true;
                }
            } else if use_fuzzy {
                // See if we have a fuzzy match, which we'll basically specify
                // as "does the app ID match case insensitively, or does the
                // last component of the app ID match the last component of the
                // desktop entry?".
                if app_id.to_lowercase() == mapped_lower {
                    tracing::trace!(
                        app_id,
                        ?window,
                        "toplevel match found via case-transformed app ID"
                    );
                    fuzzy.push(window.id);
                } else if app_id.contains('.') {
                    tracing::trace!(
                        app_id,
                        ?window,
                        "toplevel match found via last element of app ID"
                    );
                    if let Some(last) = app_id.split('.').next_back() {
                        if last.to_lowercase() == mapped_last_lower {
                            fuzzy.push(window.id);
                        }
                    }
                }
            }
        }

        if !found {
            for id in fuzzy.into_iter() {
                if let Some(button) = self.buttons.get(&id) {
                    button.set_urgent();
                }
            }
        }
    }

    #[tracing::instrument(level = "DEBUG", skip(self))]
    async fn process_window_snapshot(
        &mut self,
        windows: Snapshot,
        filter: Arc<Mutex<output::Filter>>,
    ) {
        // Reordering the buttons now would yank the dragged button away from the pointer, so
        // hold on to the snapshot until the drop.
        if self.buttons.values().any(Button::is_dragging) {
            self.last_snapshot = Some(windows);
            return;
        }

        // We need to track which, if any, windows and columns are no longer present.
        let mut omitted = self.buttons.keys().copied().collect::<BTreeSet<_>>();
        let mut omitted_columns = self.columns.keys().copied().collect::<BTreeSet<_>>();

        let shown: Vec<&Window> = windows
            .iter()
            .filter(|window| {
                filter
                    .lock()
                    .expect("output filter lock")
                    .should_show(window.output().unwrap_or_default())
            })
            .collect();

        // The snapshot has each column's windows together, from top to bottom.
        let mut groups: Vec<(ColumnKey, Vec<&Window>)> = Vec::new();
        for window in shown {
            let key = ColumnKey::of(window);
            match groups.last_mut() {
                Some((last, windows)) if *last == key => windows.push(window),
                _ => groups.push((key, vec![window])),
            }
        }

        for (key, group) in groups {
            omitted_columns.remove(&key);
            let column = self
                .columns
                .entry(key)
                .or_insert_with(|| Column::new(&self.container))
                .clone();

            // Two windows split the column diagonally, so their icons can be bigger; more than
            // that are stacked in bands.
            let split = group.len() == 2;
            for (index, window) in group.iter().enumerate() {
                let button = match self.buttons.entry(window.id) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(Button::new(&self.state, window)),
                };

                button.set_layout(match (split, group.len(), index) {
                    (true, _, 0) => Layout::TopLeft,
                    (true, _, _) => Layout::BottomRight,
                    (false, 1, _) => Layout::Single,
                    _ => Layout::Stacked,
                });
                button.set_focus(window.is_focused);
                button.set_title(window.title.as_deref());

                // Ensure we don't remove this button from the container.
                omitted.remove(&window.id);

                // Windows move between columns, so the button may be somewhere else.
                let widget = button.widget().upcast_ref::<gtk::Widget>();
                if split && index == 1 {
                    column.put_on_top(widget);
                } else {
                    column.put_in_stack(widget);
                }
            }

            // Since we get the windows in order in the snapshot, we can just push this to the
            // back and then let other widgets push in front as we iterate.
            self.container.reorder_child(&column.overlay, -1);
        }

        // Remove any windows and columns that no longer exist.
        for id in omitted.into_iter() {
            if let Some(button) = self.buttons.remove(&id) {
                if let Some(parent) = button
                    .widget()
                    .parent()
                    .and_then(|parent| parent.downcast::<gtk::Container>().ok())
                {
                    parent.remove(button.widget());
                }
            }
        }
        for key in omitted_columns.into_iter() {
            if let Some(column) = self.columns.remove(&key) {
                self.container.remove(&column.overlay);
            }
        }

        // Ensure everything is rendered.
        self.container.show_all();

        // Update the last snapshot.
        self.last_snapshot = Some(windows);
    }
}

impl Instance {
    /// Moves a window in Niri to match where its button was dropped.
    #[tracing::instrument(level = "DEBUG", skip(self, filter))]
    async fn process_drop(&mut self, id: u64, filter: Arc<Mutex<output::Filter>>) {
        let actions = match &self.last_snapshot {
            Some(windows) => {
                let order: Vec<reorder::Tile> = self
                    .container
                    .children()
                    .iter()
                    .flat_map(button::column_buttons)
                    .filter_map(|child| {
                        let (id, _) = self
                            .buttons
                            .iter()
                            .find(|(_, button)| button.widget() == &child)?;
                        let window = windows.iter().find(|window| window.id == *id)?;
                        Some(reorder::Tile {
                            id: *id,
                            workspace_id: window.workspace_id,
                            pos: window.layout.pos_in_scrolling_layout,
                        })
                    })
                    .collect();
                reorder::plan(&order, id)
            }
            None => Vec::new(),
        };

        let moved = if actions.is_empty() {
            false
        } else {
            let niri = *self.state.niri();
            match gio::spawn_blocking(move || niri.perform(actions)).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    tracing::warn!(%e, id, "error moving window");
                    false
                }
                Err(_) => {
                    tracing::error!("error received from gio while waiting for task");
                    false
                }
            }
        };

        // Niri will send us the new layout if the window moved. Otherwise, or if anything
        // arrived during the drag, put the buttons back the way Niri has them.
        if let Some(windows) = self.last_snapshot.take() {
            if moved {
                self.last_snapshot = Some(windows);
            } else {
                self.process_window_snapshot(windows, filter).await;
            }
        }
    }
}

/// The widgets for one column on the taskbar.
///
/// Buttons normally go in the stack, a box that lays them out top to bottom. When a column is split
/// diagonally, the bottom right button goes on top of the stack instead, filling the same space.
#[derive(Debug, Clone)]
struct Column {
    overlay: gtk::Overlay,
    stack: gtk::Box,
}

impl Column {
    fn new(container: &gtk::Box) -> Self {
        let stack = gtk::Box::new(Orientation::Vertical, 0);
        stack.set_homogeneous(true);

        let overlay = gtk::Overlay::new();
        overlay.style_context().add_class("column");
        overlay.add(&stack);
        container.add(&overlay);

        Self { overlay, stack }
    }

    /// Puts a button at the bottom of the stack.
    fn put_in_stack(&self, widget: &gtk::Widget) {
        if widget.parent().as_ref() != Some(self.stack.upcast_ref()) {
            remove_from_parent(widget);
            self.stack.add(widget);
        }
        self.stack.reorder_child(widget, -1);
    }

    /// Puts a button on top of the stack, filling the column.
    fn put_on_top(&self, widget: &gtk::Widget) {
        if widget.parent().as_ref() != Some(self.overlay.upcast_ref()) {
            remove_from_parent(widget);
            self.overlay.add_overlay(widget);
        }
    }
}

fn remove_from_parent(widget: &gtk::Widget) {
    if let Some(parent) = widget
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Container>().ok())
    {
        parent.remove(widget);
    }
}

/// Identifies the taskbar column a window's button goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ColumnKey {
    /// A column in a workspace's scrolling layout.
    Tiled { workspace_id: u64, column: usize },
    /// Anything else, such as a floating window, gets a column to itself.
    Own(u64),
}

impl ColumnKey {
    fn of(window: &Window) -> Self {
        match (window.workspace_id, window.layout.pos_in_scrolling_layout) {
            (Some(workspace_id), Some((column, _))) => Self::Tiled {
                workspace_id,
                column,
            },
            _ => Self::Own(window.id),
        }
    }
}

/// A basic map of PIDs to windows.
///
/// Windows that don't have a PID are ignored, since we can't match on them
/// anyway. (Also, how does that happen?)
struct PidWindowMap<'a>(HashMap<i64, &'a Window>);

impl<'a> PidWindowMap<'a> {
    fn new(iter: impl Iterator<Item = &'a Window>) -> Self {
        Self(
            iter.filter_map(|window| window.pid.map(|pid| (i64::from(pid), window)))
                .collect(),
        )
    }

    fn get(&self, pid: i64) -> Option<&'a Window> {
        self.0.get(&pid).copied()
    }
}
