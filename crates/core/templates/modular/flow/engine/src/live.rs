//! Live output of runs for clients that watch them in this process. It is discarded when the run
//! stops working.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::Value;
use tokio::sync::broadcast;

/// How many messages a watcher can lag behind before it misses some.
const BUFFER: usize = 1_024;
/// How many past messages a new watcher receives.
const MOST_KEPT: usize = 20_000;

/// A message and its sequence number.
pub(crate) type Numbered = (u64, Value);

struct Live {
    sender: broadcast::Sender<Numbered>,
    sent: Vec<Numbered>,
}

impl Default for Live {
    fn default() -> Self {
        Self { sender: broadcast::channel(BUFFER).0, sent: Vec::new() }
    }
}

#[derive(Default)]
pub(crate) struct Lives {
    runs: Mutex<HashMap<String, Live>>,
    count: AtomicU64,
    stopped: AtomicBool,
}

impl Lives {
    pub fn send(&self, run_id: &str, value: Value) {
        if let Ok(mut lives) = self.runs.lock() {
            let live = lives.entry(run_id.to_owned()).or_default();
            // Numbered under the lock, so that the numbers increase for each watcher.
            let value = (self.count.fetch_add(1, Ordering::SeqCst) + 1, value);
            let _ = live.sender.send(value.clone());
            if live.sent.len() < MOST_KEPT {
                live.sent.push(value);
            }
        }
    }

    /// The messages so far and a receiver for the next ones, without gaps or duplicates. The
    /// receiver closes when the run stops working. A reconnecting client skips known messages by
    /// number.
    pub fn watch(&self, run_id: &str) -> (Vec<Numbered>, broadcast::Receiver<Numbered>) {
        let Ok(mut lives) = self.runs.lock() else {
            return (Vec::new(), broadcast::channel(1).1);
        };
        lives.retain(|_, live| live.sender.receiver_count() > 0 || !live.sent.is_empty());
        let live = lives.entry(run_id.to_owned()).or_default();
        (live.sent.clone(), live.sender.subscribe())
    }

    /// Removes the run. Its watchers then read its state again.
    pub fn close(&self, run_id: &str) {
        if let Ok(mut lives) = self.runs.lock() {
            lives.remove(run_id);
        }
    }

    /// Disconnects all watchers when the process stops.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut lives) = self.runs.lock() {
            lives.clear();
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Lives;

    #[test]
    fn reconnecting_clients_skip_known_messages() {
        let lives = Lives::default();
        lives.send("run", json!("a"));
        let (sent, mut live) = lives.watch("run");
        lives.send("run", json!("b"));
        let heard = live.try_recv().unwrap();
        assert!(heard.0 > sent[0].0);
        let (again, _) = lives.watch("run");
        assert_eq!(again, [sent[0].clone(), heard.clone()]);
        // The numbering continues when the run stops here and starts again.
        lives.close("run");
        lives.send("run", json!("c"));
        assert!(lives.watch("run").0[0].0 > heard.0);
    }
}
