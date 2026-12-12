//! The UI's handle to the worker that follows Kueue on the watched kube contexts, and what the
//! worker last learned. Nothing is polled: the worker holds Kubernetes watches for the contexts
//! it was last given and closes them when given none, which the app does whenever the Clusters
//! page is not in front of the user. The browser build has no kubeconfig and follows nothing.

use std::sync::{Arc, Mutex};

use rune::Waker;
#[cfg(target_arch = "wasm32")]
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::{self, UnboundedSender};

#[cfg(not(target_arch = "wasm32"))]
use crate::kueue::follow::run;

use crate::kueue::Snapshot;
use crate::net::{Handle, Task};

/// One context as last read, at Unix seconds `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub context: String,
    pub at: i64,
    pub snapshot: Result<Snapshot, String>,
}

/// What the worker last learned: the kubeconfig's contexts and a reading per watched one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub contexts: Result<Vec<String>, String>,
    pub readings: Vec<Reading>,
}

impl Default for Seen {
    fn default() -> Seen {
        Seen {
            contexts: Ok(Vec::new()),
            readings: Vec::new(),
        }
    }
}

pub type Shared = Arc<Mutex<(u64, Seen, Option<Waker>)>>;

/// The UI-side handle to the worker. Dropping it ends its task.
pub struct Client {
    tx: UnboundedSender<Option<Vec<String>>>,
    shared: Shared,
    _task: Option<Task>,
}

impl Client {
    pub fn spawn(runtime: Result<Handle, String>) -> Client {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared: Shared = Arc::new(Mutex::new((0, Seen::default(), None)));
        let task = runtime
            .ok()
            .map(|runtime| Task::spawn(&runtime, run(rx, Arc::clone(&shared))));
        Client {
            tx,
            shared,
            _task: task,
        }
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.2 = Some(waker);
        }
    }

    pub fn watch(&self, contexts: Vec<String>) {
        let _ = self.tx.send(Some(contexts));
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(None);
    }

    pub fn take(&self, seen: u64) -> Option<(u64, Seen)> {
        let shared = self.shared.lock().ok()?;
        (shared.0 > seen).then(|| (shared.0, shared.1.clone()))
    }
}

#[cfg(target_arch = "wasm32")]
async fn run(mut rx: UnboundedReceiver<Option<Vec<String>>>, _shared: Shared) {
    while rx.recv().await.is_some() {}
}
