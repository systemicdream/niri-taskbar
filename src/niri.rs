use std::{collections::HashMap, io};

use async_channel::{Receiver, Sender};
use niri_ipc::{Action, Event, Output, Reply, Request, Workspace, socket::Socket};
pub use state::{Snapshot, Window};
pub use window_stream::WindowStream;

use crate::error::Error;

mod reply;
mod state;
mod window_stream;

/// The top level client for Niri.
#[derive(Debug, Clone, Copy)]
pub struct Niri {}

impl Niri {
    pub fn new() -> Self {
        // Since niri_ipc is essentially stateless, we don't maintain anything much here.
        Self {}
    }

    /// Requests that the given window ID should be activated.
    #[tracing::instrument(level = "TRACE", err)]
    pub fn activate_window(&self, id: u64) -> Result<(), Error> {
        let reply = request(Request::Action(Action::FocusWindow { id }))?;
        reply::typed!(Handled, reply)
    }

    /// Performs the given actions in order, stopping at the first error.
    #[tracing::instrument(level = "DEBUG", err)]
    pub fn perform(&self, actions: Vec<Action>) -> Result<(), Error> {
        for action in actions {
            let reply = request(Request::Action(action))?;
            reply::typed!(Handled, reply)?;
        }

        Ok(())
    }

    /// Returns the current outputs.
    pub fn outputs(&self) -> Result<HashMap<String, Output>, Error> {
        let reply = request(Request::Outputs)?;
        reply::typed!(Outputs, reply)
    }

    /// Returns the focused output, if there is one.
    pub fn focused_output(&self) -> Result<Option<Output>, Error> {
        let reply = request(Request::FocusedOutput)?;
        reply::typed!(FocusedOutput, reply)
    }

    /// Returns a stream of window snapshots.
    pub fn window_stream(&self) -> WindowStream {
        WindowStream::new()
    }

    /// Returns a stream of workspace changes.
    pub fn workspace_stream(&self) -> Receiver<Vec<Workspace>> {
        // Reading from the Niri socket blocks, so this needs its own thread.
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            if let Err(e) = workspace_stream(tx) {
                tracing::error!(%e, "Niri taskbar workspace stream error");
            }
        });

        rx
    }
}

fn workspace_stream(tx: Sender<Vec<Workspace>>) -> Result<(), Error> {
    let mut socket = socket()?;
    let reply = socket.send(Request::EventStream).map_err(Error::NiriIpc)?;
    reply::typed!(Handled, reply)?;
    let mut next = socket.read_events();

    loop {
        if let Event::WorkspacesChanged { workspaces } =
            next_event(&mut next).map_err(Error::NiriIpc)?
        {
            if tx.send_blocking(workspaces).is_err() {
                // Nobody is listening any more.
                return Ok(());
            }
        }
    }
}

// Helper to marshal request errors into our own type system.
//
// This can't be used for event streams, since the stream callback is thrown away in this function.
#[tracing::instrument(level = "TRACE", err)]
fn request(request: Request) -> Result<Reply, Error> {
    socket()?.send(request).map_err(Error::NiriIpc)
}

// Helper to connect to the Niri socket.
#[tracing::instrument(level = "TRACE", err)]
fn socket() -> Result<Socket, Error> {
    Socket::connect().map_err(Error::NiriIpc)
}

// Helper to read the next event that we can understand from an event stream.
//
// Newer versions of Niri may send events that our version of niri_ipc doesn't know about. Those
// can't be relevant to us, so we skip them instead of tearing down the stream. Each event is a
// single line that has already been consumed by the time it's parsed, so it's safe to keep reading.
//
// Any other error, including Niri closing the socket, is returned.
fn next_event(mut next: impl FnMut() -> io::Result<Event>) -> io::Result<Event> {
    loop {
        match next() {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                tracing::warn!(%e, "skipping unrecognised Niri event");
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        thread,
    };

    use super::*;

    /// Serves the given event stream lines over a real socket, and returns what we read from it.
    fn read_stream(name: &str, lines: &'static str) -> (Vec<Event>, io::Error) {
        let path = std::env::temp_dir().join(format!(
            "niri-taskbar-test-{}-{name}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            stream.write_all(b"{\"Ok\":\"Handled\"}\n").unwrap();
            stream.write_all(lines.as_bytes()).unwrap();
        });

        let mut socket = Socket::connect_to(&path).unwrap();
        socket.send(Request::EventStream).unwrap().unwrap();
        let mut next = socket.read_events();

        let mut events = Vec::new();
        let error = loop {
            match next_event(&mut next) {
                Ok(event) => events.push(event),
                Err(e) => break e,
            }
        };

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
        (events, error)
    }

    #[test]
    fn unknown_events_are_skipped() {
        let (events, error) = read_stream(
            "unknown",
            concat!(
                "{\"WindowClosed\":{\"id\":1}}\n",
                "{\"EventFromTheFuture\":{\"id\":2}}\n",
                "\"UnitEventFromTheFuture\"\n",
                "{\"WindowClosed\":{\"id\":3}}\n",
            ),
        );

        assert!(matches!(
            events.as_slice(),
            [Event::WindowClosed { id: 1 }, Event::WindowClosed { id: 3 }]
        ));
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn closed_socket_is_an_error() {
        let (events, error) = read_stream("closed", "");

        assert!(events.is_empty());
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}
