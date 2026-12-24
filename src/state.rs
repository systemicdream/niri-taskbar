use std::sync::Arc;

use async_channel::{Receiver, Sender};
use futures::{Stream, StreamExt};
use niri_ipc::Workspace;
use waybar_cffi::gtk::{gdk, glib};

use crate::{
    config::Config,
    icon,
    niri::{Niri, Snapshot, WindowStream},
    notify::{self, EnrichedNotification},
};

/// Global state for the taskbar.
#[derive(Debug, Clone)]
pub struct State(Arc<Inner>);

impl State {
    /// Instantiates the global state.
    pub fn new(config: Config) -> Self {
        Self(Arc::new(Inner {
            config,
            icon_cache: icon::Cache::default(),
            niri: Niri::new(),
            ui: async_channel::unbounded(),
        }))
    }

    /// Returns the taskbar configuration.
    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// Accesses the global icon cache.
    pub fn icon_cache(&self) -> &icon::Cache {
        &self.0.icon_cache
    }

    /// Accesses the global [`Niri`] instance.
    pub fn niri(&self) -> &Niri {
        &self.0.niri
    }

    /// Sends an event from the taskbar's own UI to the event stream.
    pub fn send_event(&self, event: Event) {
        if let Err(e) = self.0.ui.0.try_send(event) {
            tracing::error!(%e, "error sending UI event");
        }
    }

    pub fn event_stream(&self) -> impl Stream<Item = Event> + use<> {
        let (tx, rx) = async_channel::unbounded();

        glib::spawn_future_local(ui_stream(tx.clone(), self.0.ui.1.clone()));

        if self.config().notifications_enabled() {
            glib::spawn_future_local(notify_stream(tx.clone()));
        }

        glib::spawn_future_local(window_stream(tx.clone(), self.niri().window_stream()));
        glib::spawn_future_local(workspace_stream(tx.clone(), self.niri().workspace_stream()));

        // Niri and Gdk find out about output changes independently, and we need both of them to be
        // up to date to match outputs, so we have to listen to both.
        if let Some(screen) = gdk::Screen::default() {
            screen.connect_monitors_changed(move |_| {
                if let Err(e) = tx.try_send(Event::OutputsChanged) {
                    tracing::error!(%e, "error sending monitor change");
                }
            });
        }

        async_stream::stream! {
            while let Ok(event) = rx.recv().await {
                yield event;
            }
        }
    }
}

#[derive(Debug)]
struct Inner {
    config: Config,
    icon_cache: icon::Cache,
    niri: Niri,
    ui: (Sender<Event>, Receiver<Event>),
}

pub enum Event {
    Notification(Box<EnrichedNotification>),
    WindowSnapshot(Snapshot),
    /// The outputs may have changed.
    OutputsChanged,
    /// The button for the window with this ID was dragged somewhere new.
    WindowDropped(u64),
    /// Waybar got the signal that opens or closes the start menu.
    ToggleStartMenu,
}

async fn ui_stream(tx: Sender<Event>, ui: Receiver<Event>) {
    while let Ok(event) = ui.recv().await {
        if tx.send(event).await.is_err() {
            break;
        }
    }
}

async fn notify_stream(tx: Sender<Event>) {
    let mut stream = Box::pin(notify::stream());

    while let Some(notification) = stream.next().await {
        if let Err(e) = tx.send(Event::Notification(Box::new(notification))).await {
            tracing::error!(%e, "error sending notification");
        }
    }
}

async fn window_stream(tx: Sender<Event>, window_stream: WindowStream) {
    while let Some(snapshot) = window_stream.next().await {
        if let Err(e) = tx.send(Event::WindowSnapshot(snapshot)).await {
            tracing::error!(%e, "error sending window snapshot");
        }
    }
}

async fn workspace_stream(tx: Sender<Event>, workspace_stream: Receiver<Vec<Workspace>>) {
    while workspace_stream.recv().await.is_ok() {
        if let Err(e) = tx.send(Event::OutputsChanged).await {
            tracing::error!(%e, "error sending workspaces");
        }
    }
}
