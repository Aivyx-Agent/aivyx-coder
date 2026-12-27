//! What the MCP and language-server clients share: who waits for which
//! reply, and a task that writes messages one at a time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// Requests waiting for their reply. Once closed (the server is gone) it
/// takes no more, and everyone waiting is told.
#[derive(Clone)]
pub(crate) struct Pending(Arc<Mutex<Option<Waiters>>>);

type Waiters = HashMap<i64, oneshot::Sender<Value>>;

impl Pending {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Some(HashMap::new()))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Waiters>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` when the server is gone: no reply can come.
    pub(crate) fn register(&self, id: i64) -> Option<oneshot::Receiver<Value>> {
        let (tx, rx) = oneshot::channel();
        self.lock().as_mut()?.insert(id, tx);
        Some(rx)
    }

    pub(crate) fn resolve(&self, id: i64, reply: Value) {
        if let Some(tx) = self.lock().as_mut().and_then(|waiting| waiting.remove(&id)) {
            let _ = tx.send(reply);
        }
    }

    /// Whether `id` was still waiting.
    pub(crate) fn remove(&self, id: i64) -> bool {
        self.lock().as_mut().is_some_and(|waiting| waiting.remove(&id).is_some())
    }

    pub(crate) fn close(&self) {
        self.lock().take();
    }
}

/// Messages on their way to the server. A caller hands over a whole message
/// and may then be dropped (a timeout, Ctrl+C): written by the caller
/// itself, it could stop halfway and garble everything after it.
#[derive(Clone)]
pub(crate) struct Outbox(mpsc::UnboundedSender<Vec<u8>>);

impl Outbox {
    /// Ends, closing `pending`, when a write fails.
    pub(crate) fn spawn(
        mut writer: impl AsyncWrite + Unpin + Send + 'static,
        pending: Pending,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let task = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if writer.write_all(&message).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
            pending.close();
        });
        (Self(tx), task)
    }

    /// Whether the message was taken (the writing task still runs).
    pub(crate) fn send(&self, framed: Vec<u8>) -> bool {
        self.0.send(framed).is_ok()
    }
}
