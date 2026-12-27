use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    sync::{Arc, LazyLock, Mutex},
};

use button::{Button, DropTarget};
use column::{ColumnKey, Columns};
use config::Config;
use error::Error;
use futures::StreamExt;
use niri::{Snapshot, Window};
use notify::EnrichedNotification;
use output::Matcher;
use process::Process;
use start_menu::StartMenu;
use state::{Event, State};
use tracing_subscriber::{EnvFilter, fmt::format::FmtSpan};
use waybar_cffi::{
    Module,
    gtk::{
        self, Orientation,
        gdk::{EventMask, ScrollDirection},
        gio,
        glib::{MainContext, Propagation},
        prelude::{Cast, EventBoxExt, WidgetExtManual},
        traits::{BoxExt, ContainerExt, StyleContextExt, WidgetExt},
    },
    waybar_module,
};

mod button;
mod column;
mod config;
mod error;
mod icon;
mod niri;
mod notify;
mod output;
mod preview;
mod process;
mod reorder;
mod start_menu;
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

struct TaskbarModule {
    state: State,
}

impl Module for TaskbarModule {
    type Config = Config;

    fn init(info: &waybar_cffi::InitInfo, config: Config) -> Self {
        // Ensure tracing-subscriber is initialised.
        *TRACING;

        let state = State::new(config);
        let module = Self {
            state: state.clone(),
        };

        let context = MainContext::default();
        if let Err(e) = context.block_on(init(info, state)) {
            tracing::error!(%e, "Niri taskbar module init failed");
        }

        module
    }

    fn refresh(&mut self, signal: i32) {
        let config = self.state.config().start_menu();
        if config.enabled
            && config
                .signal
                .is_some_and(|wanted| signal == libc::SIGRTMIN() + wanted)
        {
            self.state.send_event(Event::ToggleStartMenu);
        }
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
    overlay.add(&container);
    overlay.show();

    // An invisible EventBox captures scroll events over both buttons and column gaps.
    let taskbar = gtk::EventBox::new();
    taskbar.set_visible_window(false);
    taskbar.set_above_child(false);
    taskbar.add(&overlay);
    if state.config().scroll_to_switch() {
        taskbar.add_events(EventMask::SCROLL_MASK | EventMask::SMOOTH_SCROLL_MASK);
        let scroll_acc = Cell::new(0.0_f64);
        let scroll_state = state.clone();
        taskbar.connect_scroll_event(move |_, event| {
            let step = match event.direction() {
                ScrollDirection::Up | ScrollDirection::Left => {
                    scroll_acc.set(0.0);
                    Some(-1)
                }
                ScrollDirection::Down | ScrollDirection::Right => {
                    scroll_acc.set(0.0);
                    Some(1)
                }
                ScrollDirection::Smooth => {
                    let (dx, dy) = event.delta();
                    let delta = if dy.abs() >= dx.abs() { dy } else { dx };
                    let next = scroll_acc.get() + delta;
                    if next.abs() >= 1.0 {
                        let dir = if next > 0.0 { 1 } else { -1 };
                        scroll_acc.set(next - f64::from(dir));
                        Some(dir)
                    } else {
                        scroll_acc.set(next);
                        None
                    }
                }
                _ => None,
            };
            if let Some(step) = step {
                scroll_state.send_event(Event::CycleFocus(step));
                Propagation::Stop
            } else {
                Propagation::Proceed
            }
        });
    }
    taskbar.show();

    let start_menu = if state.config().start_menu().enabled {
        // The start button can't go in the taskbar's own box, where everything is a column.
        let outer = gtk::Box::new(Orientation::Horizontal, 0);
        let start_menu = StartMenu::new(&state, &outer);
        outer.add(&taskbar);
        outer.show();
        root.add(&outer);
        start_menu
    } else {
        root.add(&taskbar);
        None
    };

    // We need to spawn a task to receive the window snapshots and update the container.
    let context = MainContext::default();
    context.spawn_local(async move { Instance::new(state, container, start_menu).task().await });

    Ok(())
}

struct Instance {
    buttons: BTreeMap<u64, Button>,
    columns: Columns,
    container: gtk::Box,
    last_snapshot: Option<Snapshot>,
    start_menu: Option<StartMenu>,
    state: State,
}

impl Instance {
    pub fn new(state: State, container: gtk::Box, start_menu: Option<StartMenu>) -> Self {
        Self {
            buttons: Default::default(),
            columns: Default::default(),
            container,
            last_snapshot: None,
            start_menu,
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
                Event::CycleFocus(step) => self.cycle_focus(step, &output_filter).await,
                Event::ToggleStartMenu => {
                    if let Some(start_menu) = &self.start_menu {
                        start_menu.toggle_if_focused().await;
                    }
                }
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
        if self.buttons.values().any(Button::is_dragging_or_dropped) {
            self.last_snapshot = Some(windows);
            return;
        }

        // We need to track which, if any, windows and columns are no longer present.
        let mut omitted = self.buttons.keys().copied().collect::<BTreeSet<_>>();
        let mut omitted_columns = self.columns.keys().into_iter().collect::<BTreeSet<_>>();

        let shown: Vec<&Window> = windows
            .iter()
            .filter(|window| {
                filter
                    .lock()
                    .expect("output filter lock")
                    .should_show(window.output().unwrap_or_default())
            })
            .collect();
        let mut rows = BTreeMap::<ColumnKey, usize>::new();
        for window in &shown {
            *rows.entry(ColumnKey::of(window)).or_default() += 1;
        }

        for window in shown {
            // Each column gets a box that stacks its windows' buttons from top to bottom, like
            // the windows themselves.
            let key = ColumnKey::of(window);
            omitted_columns.remove(&key);
            let column = self.columns.get_or_insert_with(key, || {
                let column = gtk::Box::new(Orientation::Vertical, 0);
                column.set_homogeneous(true);
                column.style_context().add_class("column");
                button::add_base_css(&column);
                self.container.add(&column);
                column
            });

            let button = match self.buttons.entry(window.id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(Button::new(&self.state, &self.columns, window))
                }
            };

            // Windows move between columns, so the button may be in another column's box.
            let widget = button.widget().upcast_ref::<gtk::Widget>();
            if widget.parent().as_ref() != Some(column.upcast_ref()) {
                if let Some(parent) = widget
                    .parent()
                    .and_then(|parent| parent.downcast::<gtk::Container>().ok())
                {
                    parent.remove(widget);
                }
                column.add(widget);
            }

            // Update the window properties.
            button.set_rows(rows.get(&key).copied().unwrap_or(1));
            button.set_floating(window.is_floating);
            button.set_focus(window.is_focused);
            button.set_niri_urgent(window.is_urgent);
            button.set_title(window.title.as_deref());
            button.set_window_size(window.layout.window_size);

            // Ensure we don't remove this button from the container.
            omitted.remove(&window.id);

            // Since we get the windows in order in the snapshot, with each column's windows
            // together, we can just push this to the back and then let other widgets push in
            // front as we iterate.
            self.container.reorder_child(&column, -1);
            column.reorder_child(widget, -1);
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
                self.container.remove(&column);
            }
        }

        // Ensure everything is rendered.
        self.container.show_all();

        // Update the last snapshot.
        self.last_snapshot = Some(windows);
    }
}

impl Instance {
    /// Returns the IDs of the windows with buttons in the given column boxes, in order.
    fn windows_in(&self, columns: &[gtk::Widget]) -> Vec<u64> {
        columns
            .iter()
            .filter_map(|column| column.downcast_ref::<gtk::Container>())
            .flat_map(|column| column.children())
            .filter_map(|child| {
                self.buttons
                    .iter()
                    .find(|(_, button)| button.widget().upcast_ref::<gtk::Widget>() == &child)
                    .map(|(id, _)| *id)
            })
            .collect()
    }

    /// Moves a window in Niri to match where its button was dropped.
    #[tracing::instrument(level = "DEBUG", skip(self, filter))]
    async fn process_drop(&mut self, id: u64, filter: Arc<Mutex<output::Filter>>) {
        // Until the drop is taken, snapshots are held, so the buttons are still where they were
        // when the button was released.
        let Some(target) = self.buttons.get(&id).and_then(Button::take_drop) else {
            return;
        };

        let actions = match &self.last_snapshot {
            Some(windows) => {
                let tile = |window: &Window| reorder::Tile {
                    id: window.id,
                    workspace_id: window.workspace_id,
                    pos: window.layout.pos_in_scrolling_layout,
                };
                let tiles = || windows.iter().map(tile).collect::<Vec<_>>();
                let columns = self.container.children();

                match target {
                    DropTarget::Rearrange => {
                        let order: Vec<_> = self
                            .windows_in(&columns)
                            .into_iter()
                            .filter_map(|id| windows.iter().find(|window| window.id == id))
                            .map(tile)
                            .collect();
                        reorder::plan(&order, id)
                    }
                    DropTarget::Stack(column) => {
                        // Any window that's still in the column will do.
                        let tiles = tiles();
                        self.windows_in(&[column.upcast()])
                            .into_iter()
                            .find(|onto| tiles.iter().any(|tile| tile.id == *onto))
                            .map(|onto| reorder::stack(&tiles, id, onto))
                            .unwrap_or_default()
                    }
                    DropTarget::Unstack(index) => {
                        let before = self.windows_in(&columns[..index.min(columns.len())]);
                        reorder::unstack(&tiles(), id, &before)
                    }
                }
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

    /// Cycles window focus across the windows shown on this bar.
    #[tracing::instrument(level = "DEBUG", skip(self, filter))]
    async fn cycle_focus(&self, step: i32, filter: &Arc<Mutex<output::Filter>>) {
        if self.buttons.values().any(Button::is_dragging_or_dropped) {
            return;
        }
        let Some(windows) = &self.last_snapshot else {
            return;
        };

        let shown: Vec<(u64, bool)> = {
            let filter = filter.lock().expect("output filter lock");
            windows
                .iter()
                .filter(|window| filter.should_show(window.output().unwrap_or_default()))
                .map(|window| (window.id, window.is_focused))
                .collect()
        };
        let ids: Vec<u64> = shown.iter().map(|(id, _)| *id).collect();
        let focused = shown
            .iter()
            .find(|(_, is_focused)| *is_focused)
            .map(|(id, _)| *id);
        let Some(next) = cycle_window(&ids, focused, step) else {
            return;
        };

        let niri = *self.state.niri();
        match gio::spawn_blocking(move || niri.activate_window(next)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(%e, id = next, "error cycling window focus"),
            Err(_) => tracing::error!("error received from gio while waiting for task"),
        }
    }
}

/// Picks the next window ID to focus when stepping through `ids`, wrapping at the ends.
fn cycle_window(ids: &[u64], focused: Option<u64>, step: i32) -> Option<u64> {
    if ids.is_empty() || step == 0 {
        return None;
    }
    let len = ids.len() as isize;
    let next = match focused.and_then(|id| ids.iter().position(|&w| w == id)) {
        Some(index) => (index as isize + step as isize).rem_euclid(len) as usize,
        None if step > 0 => 0,
        None => ids.len() - 1,
    };
    let target = ids[next];
    (Some(target) != focused).then_some(target)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_windows_with_wrapping() {
        let ids = [10, 20, 30];
        assert_eq!(cycle_window(&ids, Some(10), 1), Some(20));
        assert_eq!(cycle_window(&ids, Some(30), 1), Some(10));
        assert_eq!(cycle_window(&ids, Some(10), -1), Some(30));
        assert_eq!(cycle_window(&ids, Some(20), -1), Some(10));
    }

    #[test]
    fn cycles_from_unfocused_and_edge_cases() {
        let ids = [10, 20, 30];
        assert_eq!(cycle_window(&ids, None, 1), Some(10));
        assert_eq!(cycle_window(&ids, None, -1), Some(30));
        assert_eq!(cycle_window(&[10], Some(10), 1), None);
        assert_eq!(cycle_window(&[10], None, 1), Some(10));
        assert_eq!(cycle_window(&[], None, 1), None);
        assert_eq!(cycle_window(&ids, Some(10), 0), None);
    }
}
