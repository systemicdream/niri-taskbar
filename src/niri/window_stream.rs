use async_channel::{Receiver, Sender};
use niri_ipc::{Event, Request};

use crate::error::Error;

use super::{
    next_event, reply, socket,
    state::{Snapshot, WindowSet},
};

/// An item produced by [`WindowStream`].
pub enum StreamEvent {
    Snapshot(Snapshot),
    WorkspacesChanged,
}

/// A stream that receives events from Niri and produces window [`Snapshot`]s and workspace change
/// notifications over a single Niri event stream connection.
pub struct WindowStream {
    rx: Receiver<StreamEvent>,
}

impl WindowStream {
    pub(super) fn new() -> Self {
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            if let Err(e) = window_stream(tx) {
                tracing::error!(%e, "Niri taskbar window stream error");
            }
        });

        Self { rx }
    }

    /// Awaits the next [`StreamEvent`].
    pub async fn next(&self) -> Option<StreamEvent> {
        self.rx.recv().await.ok()
    }
}

fn window_stream(tx: Sender<StreamEvent>) -> Result<(), Error> {
    let mut socket = socket()?;
    let reply = socket.send(Request::EventStream).map_err(Error::NiriIpc)?;
    reply::typed!(Handled, reply)?;
    let mut next = socket.read_events();

    let mut state = WindowSet::new();
    loop {
        // There appears to be no EOF state, presumably on the assumption that if Niri goes away it
        // doesn't matter what happens to this process.
        match next_event(&mut next) {
            Ok(event) => {
                let workspaces_changed = matches!(event, Event::WorkspacesChanged { .. });
                if workspaces_changed {
                    tx.send_blocking(StreamEvent::WorkspacesChanged)
                        .map_err(|_| Error::WindowStreamSend)?;
                }
                if let Some(snapshot) = state.with_event(event) {
                    tx.send_blocking(StreamEvent::Snapshot(snapshot))
                        .map_err(|_| Error::WindowStreamSend)?;
                }
            }
            Err(e) => {
                tracing::error!(%e, "Niri IPC error reading from event stream");
                return Err(Error::NiriIpc(e));
            }
        }
    }
}
