use std::{collections::BTreeMap, fmt::Display, ops::Deref};

use niri_ipc::{Event, Window as NiriWindow, WindowLayout, Workspace};

/// The toplevel window set within Niri, updated via the Niri event stream.
#[derive(Debug)]
pub struct WindowSet(Option<Inner>);

impl WindowSet {
    /// Creates a new window set.
    pub fn new() -> Self {
        Self(None)
    }

    /// Updates the window set based on the given [`niri_ipc::Event`].
    #[tracing::instrument(level = "TRACE", skip(self))]
    pub fn with_event(&mut self, event: Event) -> Option<Snapshot> {
        // This is mildly annoying, because Niri actually has the same state within it and could
        // easily send it on each event, but we have to replicate Niri's own logic and hope we get
        // it right.
        match event {
            Event::WindowsChanged { windows } => match self.0.take() {
                Some(Inner::WorkspacesOnly(workspaces)) => {
                    self.0 = Some(Inner::Ready(Niri::new(windows, workspaces)));
                }
                Some(Inner::WindowsOnly(_)) | None => {
                    self.0 = Some(Inner::WindowsOnly(windows));
                }
                Some(Inner::Ready(mut state)) => {
                    state.replace_windows(windows);
                    self.0 = Some(Inner::Ready(state));
                }
            },
            Event::WorkspacesChanged { workspaces } => match self.0.take() {
                Some(Inner::WindowsOnly(windows)) => {
                    self.0 = Some(Inner::Ready(Niri::new(windows, workspaces)));
                }
                Some(Inner::WorkspacesOnly(_)) | None => {
                    self.0 = Some(Inner::WorkspacesOnly(workspaces));
                }
                Some(Inner::Ready(mut state)) => {
                    state.replace_workspaces(workspaces);
                    self.0 = Some(Inner::Ready(state));
                }
            },
            Event::WindowClosed { id } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.remove_window(id);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowClosed event");
                }
            }
            Event::WindowOpenedOrChanged { window } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.upsert_window(window);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowOpenedOrChanged event");
                }
            }
            Event::WindowFocusChanged { id } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.set_focus(id);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowFocusChanged event");
                }
            }
            Event::WorkspaceActivated { id, focused } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.activate_workspace(id, focused);
                } else {
                    tracing::warn!(%self, "unexpected state for WorkspaceActivated event");
                }
            }
            Event::WindowUrgencyChanged { id, urgent } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.set_urgency(id, urgent);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowUrgencyChanged event");
                }
            }
            Event::WindowLayoutsChanged { changes } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    for (window_id, layout) in changes.into_iter() {
                        state.update_window_layout(window_id, layout);
                    }
                }
            }
            _ => return None,
        }

        if let Some(Inner::Ready(state)) = &self.0 {
            Some(state.snapshot())
        } else {
            None
        }
    }
}

impl Display for WindowSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match &self.0 {
                Some(Inner::Ready(_)) => "ready",
                Some(Inner::WindowsOnly(_)) => "windows only",
                Some(Inner::WorkspacesOnly(_)) => "workspaces only",
                None => "uninitialised",
            }
        )
    }
}

/// The inner state machine as we establish a new event stream.
///
/// Niri guarantees that we will get [`niri_ipc::Event::WindowsChanged`] and
/// [`niri_ipc::Event::WorkspacesChanged`] events at the start of the stream before getting any
/// update events, but not which order they'll come in, so we have to handle that as we build up
/// the window set.
#[derive(Debug)]
enum Inner {
    WindowsOnly(Vec<NiriWindow>),
    WorkspacesOnly(Vec<Workspace>),
    Ready(Niri),
}

/// The Niri state, as best as we can reconstruct it based on the event stream.
#[derive(Debug)]
struct Niri {
    windows: BTreeMap<u64, NiriWindow>,
    workspaces: BTreeMap<u64, Workspace>,
}

impl Niri {
    fn new(windows: Vec<NiriWindow>, workspaces: Vec<Workspace>) -> Self {
        let mut niri = Niri {
            windows: Default::default(),
            workspaces: Default::default(),
        };

        niri.replace_workspaces(workspaces);
        niri.replace_windows(windows);

        niri
    }

    fn remove_window(&mut self, id: u64) {
        self.windows.remove(&id);
    }

    fn replace_windows(&mut self, windows: Vec<NiriWindow>) {
        self.windows = windows
            .into_iter()
            .map(|window| (window.id, window))
            .collect();
    }

    fn replace_workspaces(&mut self, workspaces: Vec<Workspace>) {
        self.workspaces = workspaces.into_iter().map(|ws| (ws.id, ws)).collect();
    }

    fn activate_workspace(&mut self, id: u64, focused: bool) {
        let Some(output) = self.workspaces.get(&id).map(|ws| ws.output.clone()) else {
            tracing::warn!(id, "got activation for unknown workspace");
            return;
        };

        // As in Niri itself, the other workspaces on the same output are no longer active.
        for ws in self.workspaces.values_mut() {
            let activated = ws.id == id;
            if ws.output == output {
                ws.is_active = activated;
            }
            if focused {
                ws.is_focused = activated;
            }
        }
    }

    fn set_focus(&mut self, id: Option<u64>) {
        // We have to manually patch up the window is_focused values.
        for window in self.windows.values_mut() {
            window.is_focused = Some(window.id) == id;
        }
    }

    fn set_urgency(&mut self, id: u64, urgent: bool) {
        if let Some(window) = self.windows.get_mut(&id) {
            window.is_urgent = urgent;
        } else {
            tracing::warn!(id, urgent, "got window urgency for unknown window");
        }
    }

    fn update_window_layout(&mut self, window_id: u64, layout: WindowLayout) {
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.layout = layout;
        } else {
            tracing::warn!(window_id, ?layout, "got window layout for unknown window");
        }
    }

    fn upsert_window(&mut self, window: NiriWindow) {
        // Ensure that we update other windows if the new window is focused.
        if window.is_focused {
            self.windows.values_mut().for_each(|window| {
                window.is_focused = false;
            })
        }

        self.windows.insert(window.id, window);
    }

    /// Create a snapshot of the windows on active workspaces, ordered by workspace index.
    fn snapshot(&self) -> Snapshot {
        struct WindowWorkspace<'a> {
            window: &'a NiriWindow,
            workspace: &'a Workspace,
        }

        let mut wws: Vec<_> = self
            .windows
            .values()
            .filter_map(|window| {
                if let Some(ws_id) = window.workspace_id {
                    if let Some(workspace) = self.workspaces.get(&ws_id) {
                        // Only windows that can currently be seen on an output are shown.
                        if workspace.is_active {
                            return Some(WindowWorkspace { window, workspace });
                        }
                    }
                }
                None
            })
            .collect();
        wws.sort_by(|a, b| {
            // Compare by workspace ID first, then window position, then window ID as a last
            // fallback.
            a.workspace
                .idx
                .cmp(&b.workspace.idx)
                .then_with(|| {
                    let a_pos = a.window.layout.pos_in_scrolling_layout.unwrap_or_default();
                    let b_pos = b.window.layout.pos_in_scrolling_layout.unwrap_or_default();

                    // Compare by column index, then tile index within the column.
                    a_pos.0.cmp(&b_pos.0).then_with(|| a_pos.1.cmp(&b_pos.1))
                })
                .then_with(|| a.window.id.cmp(&b.window.id))
        });

        wws.into_iter()
            .map(|ww| Window {
                window: ww.window.clone(),
                output: ww.workspace.output.clone(),
            })
            .collect()
    }
}

/// A snapshot of the toplevel windows on active workspaces, ordered by workspace index.
pub type Snapshot = Vec<Window>;

#[derive(Debug, Clone)]
pub struct Window {
    window: NiriWindow,
    output: Option<String>,
}

impl Window {
    pub fn output(&self) -> Option<&str> {
        self.output.as_deref()
    }
}

impl Deref for Window {
    type Target = NiriWindow;

    fn deref(&self) -> &Self::Target {
        &self.window
    }
}

#[cfg(test)]
mod tests {
    use niri_ipc::WindowLayout;

    use super::*;

    fn workspace(id: u64, idx: u8, output: &str, is_active: bool) -> Workspace {
        Workspace {
            id,
            idx,
            name: None,
            output: Some(output.into()),
            is_urgent: false,
            is_active,
            is_focused: false,
            active_window_id: None,
        }
    }

    fn window(id: u64, workspace_id: u64) -> NiriWindow {
        NiriWindow {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: Some(workspace_id),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: Some((1, 1)),
                tile_size: (0.0, 0.0),
                window_size: (0, 0),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn shown(snapshot: Option<Snapshot>) -> Vec<(u64, String)> {
        snapshot
            .expect("snapshot")
            .iter()
            .map(|window| (window.id, window.output().unwrap_or_default().to_string()))
            .collect()
    }

    /// Two outputs: A has workspaces 1 (active) and 2, B has workspace 3 (active).
    ///
    /// Windows are ordered by workspace index across all outputs.
    fn window_set() -> WindowSet {
        let mut set = WindowSet::new();
        set.with_event(Event::WorkspacesChanged {
            workspaces: vec![
                workspace(1, 1, "A", true),
                workspace(2, 2, "A", false),
                workspace(3, 1, "B", true),
            ],
        });
        set.with_event(Event::WindowsChanged {
            windows: vec![window(10, 1), window(20, 2), window(30, 3)],
        });
        set
    }

    #[test]
    fn only_windows_on_active_workspaces_are_shown() {
        let mut set = window_set();
        let snapshot = set.with_event(Event::WindowClosed { id: 999 });

        assert_eq!(shown(snapshot), [(10, "A".into()), (30, "B".into())]);
    }

    #[test]
    fn switching_workspaces_changes_the_windows_shown() {
        let mut set = window_set();

        // Switching workspaces on A replaces its windows, and leaves B alone.
        let snapshot = set.with_event(Event::WorkspaceActivated {
            id: 2,
            focused: true,
        });
        assert_eq!(shown(snapshot), [(30, "B".into()), (20, "A".into())]);

        let snapshot = set.with_event(Event::WorkspaceActivated {
            id: 1,
            focused: true,
        });
        assert_eq!(shown(snapshot), [(10, "A".into()), (30, "B".into())]);
    }

    #[test]
    fn new_windows_on_inactive_workspaces_are_hidden_until_shown() {
        let mut set = window_set();

        let snapshot = set.with_event(Event::WindowOpenedOrChanged {
            window: window(21, 2),
        });
        assert_eq!(shown(snapshot), [(10, "A".into()), (30, "B".into())]);

        let snapshot = set.with_event(Event::WorkspaceActivated {
            id: 2,
            focused: false,
        });
        assert_eq!(
            shown(snapshot),
            [(30, "B".into()), (20, "A".into()), (21, "A".into())]
        );
    }

    #[test]
    fn unknown_workspace_activation_is_ignored() {
        let mut set = window_set();
        let snapshot = set.with_event(Event::WorkspaceActivated {
            id: 999,
            focused: true,
        });

        assert_eq!(shown(snapshot), [(10, "A".into()), (30, "B".into())]);
    }

    #[test]
    fn window_urgency_is_tracked() {
        let mut set = window_set();
        let snapshot = set
            .with_event(Event::WindowUrgencyChanged {
                id: 10,
                urgent: true,
            })
            .expect("snapshot");
        assert!(snapshot.iter().find(|w| w.id == 10).unwrap().is_urgent);

        let snapshot = set
            .with_event(Event::WindowUrgencyChanged {
                id: 10,
                urgent: false,
            })
            .expect("snapshot");
        assert!(!snapshot.iter().find(|w| w.id == 10).unwrap().is_urgent);
    }

    #[test]
    fn unrelated_events_do_not_emit_snapshots() {
        let mut set = window_set();
        assert!(
            set.with_event(Event::OverviewOpenedOrClosed { is_open: true })
                .is_none()
        );
    }
}
