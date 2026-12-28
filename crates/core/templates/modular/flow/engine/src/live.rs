//! What runs send while they go, to whoever watches them from this process.
//! Nothing of it is kept once the run stops working.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::Value;
use tokio::sync::broadcast;

/// How many things a watcher may be behind before it misses some.
const BUFFER: usize = 1_024;
/// How much of what was sent is told again to one who comes late.
const MOST_KEPT: usize = 20_000;

/// What was sent, and its place in the order of all that was.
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
            // Counted under the lock, so that the numbers go up for each watcher.
            let value = (self.count.fetch_add(1, Ordering::SeqCst) + 1, value);
            let _ = live.sender.send(value.clone());
            if live.sent.len() < MOST_KEPT {
                live.sent.push(value);
            }
        }
    }

    /// What was sent so far, and what will be: together, everything once. The
    /// receiver closes when the run stops working. Who watches again skips what
    /// they have by its number.
    pub fn watch(&self, run_id: &str) -> (Vec<Numbered>, broadcast::Receiver<Numbered>) {
        let Ok(mut lives) = self.runs.lock() else {
            return (Vec::new(), broadcast::channel(1).1);
        };
        lives.retain(|_, live| live.sender.receiver_count() > 0 || !live.sent.is_empty());
        let live = lives.entry(run_id.to_owned()).or_default();
        (live.sent.clone(), live.sender.subscribe())
    }

    /// Lets go of the run, which tells its watchers to look at it anew.
    pub fn close(&self, run_id: &str) {
        if let Ok(mut lives) = self.runs.lock() {
            lives.remove(run_id);
        }
    }

    /// Lets go of every watcher, as the process stops.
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
    fn who_watches_again_can_tell_what_they_have() {
        let lives = Lives::default();
        lives.send("run", json!("a"));
        let (sent, mut live) = lives.watch("run");
        lives.send("run", json!("b"));
        let heard = live.try_recv().unwrap();
        assert!(heard.0 > sent[0].0);
        let (again, _) = lives.watch("run");
        assert_eq!(again, [sent[0].clone(), heard.clone()]);
        // The count goes on when the run stops here and begins again.
        lives.close("run");
        lives.send("run", json!("c"));
        assert!(lives.watch("run").0[0].0 > heard.0);
    }
}
