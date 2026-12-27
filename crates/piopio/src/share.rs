//! Sharing the screen, or one window, in a call: the desktop's
//! screen-sharing portal asks which, and gives a PipeWire stream of it,
//! sent in place of the camera. To the other side it's our video, so any
//! app can see it.
//!
//! `PIOPIO_SCREEN_SOURCE` (a GStreamer description) stands in for the
//! portal, for testing.

use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::Arc;

use ashpd::desktop::Session;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use futures_util::StreamExt;

use crate::client::run;

/// A screen or window being shared, until [`Share::stop`] or the desktop
/// stops it.
pub struct Share(Shared);

enum Shared {
    Portal {
        session: Arc<Session<Screencast>>,
        /// The portal's PipeWire connection.
        remote: OwnedFd,
        node: u32,
    },
    /// From `PIOPIO_SCREEN_SOURCE`.
    Plain(String),
}

fn stand_in() -> Option<String> {
    std::env::var("PIOPIO_SCREEN_SOURCE")
        .ok()
        .filter(|s| !s.is_empty())
}

/// What came of asking.
pub enum Asked {
    Shared(Share),
    /// The user chose nothing.
    Cancelled,
    Failed(String),
}

/// Whether the desktop can share a screen or window here.
pub async fn available() -> bool {
    if stand_in().is_some() {
        return true;
    }
    run(async {
        let Ok(portal) = Screencast::new().await else {
            return false;
        };
        portal
            .available_source_types()
            .await
            .is_ok_and(|t| t.intersects(SourceType::MONITOR | SourceType::WINDOW))
    })
    .await
}

/// Asks the desktop which screen or window to share (its own dialog).
pub async fn ask() -> Asked {
    if let Some(description) = stand_in() {
        return Asked::Shared(Share(Shared::Plain(description)));
    }
    let asked = run(async {
        let portal = Screencast::new().await?;
        let session = portal.create_session(Default::default()).await?;
        let types = portal
            .available_source_types()
            .await
            .unwrap_or(SourceType::MONITOR);
        let cursor = match portal.available_cursor_modes().await {
            Ok(m) if m.contains(CursorMode::EMBEDDED) => Some(CursorMode::EMBEDDED),
            _ => None,
        };
        portal
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor)
                    .set_sources(types & (SourceType::MONITOR | SourceType::WINDOW))
                    .set_multiple(false),
            )
            .await?
            .response()?;
        let streams = portal
            .start(&session, None, Default::default())
            .await?
            .response()?;
        let Some(stream) = streams.streams().first() else {
            let _ = session.close().await;
            return Ok(None);
        };
        let node = stream.pipe_wire_node_id();
        let remote = portal
            .open_pipe_wire_remote(&session, Default::default())
            .await?;
        Ok::<_, ashpd::Error>(Some(Share(Shared::Portal {
            session: Arc::new(session),
            remote,
            node,
        })))
    })
    .await;
    match asked {
        Ok(Some(share)) => Asked::Shared(share),
        Ok(None) | Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
            Asked::Cancelled
        }
        Err(e) => Asked::Failed(e.to_string()),
    }
}

impl Share {
    /// The stream as a source for the call, with its own copy of the
    /// connection (the source closes it).
    pub fn describe(&self) -> Option<String> {
        let (remote, node) = match &self.0 {
            Shared::Plain(description) => return Some(description.clone()),
            Shared::Portal { remote, node, .. } => (remote, node),
        };
        let fd = remote.try_clone().ok()?.into_raw_fd();
        // Frames come only as the screen changes; the last is sent again
        // meanwhile, so the other side's picture doesn't wait.
        Some(format!(
            "pipewiresrc fd={fd} path={node} do-timestamp=true keepalive-time=500 always-copy=true \
             ! videoconvert"
        ))
    }

    /// Resolves once the desktop stops the sharing (from its own
    /// indicator, or as the window closes).
    pub fn closed(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::bounded(1);
        let Shared::Portal { session, .. } = &self.0 else {
            return rx;
        };
        let session = session.clone();
        crate::client::runtime().spawn(async move {
            if let Ok(closed) = session.receive_closed().await {
                let mut closed = std::pin::pin!(closed);
                if closed.next().await.is_some() {
                    let _ = tx.send(()).await;
                }
            }
        });
        rx
    }

    /// Stops sharing: the desktop's indicator goes.
    pub async fn stop(self) {
        let Shared::Portal { session, .. } = self.0 else {
            return;
        };
        run(async move {
            let _ = session.close().await;
        })
        .await;
    }
}
