// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! One computation per key at a time, shared by every caller that asks
//! for it while it runs.
//!
//! A track view is asked for by every surface that shows the track: the
//! page, the kiosk, each open browser. The requests arrive together and
//! are identical. Run separately, each queues its own provider calls
//! behind the same rate limiters, so the view takes as many times longer
//! as there are surfaces and the providers are asked the same question
//! as many times. Under [`SingleFlight`] the first caller for a key runs
//! the computation and every caller that arrives before it finishes
//! receives a clone of its outcome.
//!
//! Sharing is orthogonal to caching: a cache answers a later request
//! from a finished result; this answers a concurrent request from a
//! result that is still being computed.
//!
//! ## Cancellation
//!
//! The entry for a key is removed when the caller running the
//! computation finishes, panics or is dropped. A waiter whose runner
//! went away without an outcome, or that has waited past the deadline,
//! runs the computation itself (or joins a newer run for the key).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;

/// Single-flight sharing of an in-progress computation, keyed by string.
pub struct SingleFlight<Out: Clone + Send + 'static> {
    inflight: Arc<Mutex<HashMap<String, broadcast::Sender<Out>>>>,
    wait_deadline: Duration,
}

impl<Out: Clone + Send + 'static> SingleFlight<Out> {
    /// A new, empty instance. A waiter waits at most `wait_deadline`
    /// for the caller that is running the computation.
    pub fn new(wait_deadline: Duration) -> Self {
        Self {
            inflight: Arc::new(Mutex::new(HashMap::new())),
            wait_deadline,
        }
    }

    /// Return the outcome of `compute` for `key`.
    ///
    /// When no computation for `key` is running, this caller runs
    /// `compute` and its outcome goes to every caller that joined
    /// meanwhile. Otherwise this caller waits for the running one and
    /// returns a clone of its outcome without running `compute`.
    pub async fn run<F, Fut>(&self, key: String, compute: F) -> Out
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Out> + Send,
    {
        let tx = loop {
            // Join a running computation, or become the runner. The
            // lock is never held across an await.
            let joined = {
                let mut inflight =
                    self.inflight.lock().expect("single-flight lock poisoned");
                match inflight.get(&key) {
                    Some(running) => Ok(running.subscribe()),
                    None => {
                        let (tx, _rx) = broadcast::channel(1);
                        inflight.insert(key.clone(), tx.clone());
                        Err(tx)
                    }
                }
            };
            match joined {
                Err(tx) => break tx,
                Ok(mut rx) => {
                    match tokio::time::timeout(self.wait_deadline, rx.recv())
                        .await
                    {
                        Ok(Ok(outcome)) => return outcome,
                        // The runner went away without an outcome:
                        // join a newer run for the key, or become
                        // the runner.
                        Ok(Err(_)) => continue,
                        // The deadline passed. Stop waiting on a
                        // wedged runner: run alone, outside the map.
                        Err(_) => return compute().await,
                    }
                }
            }
        };

        // Whatever happens to this future (completion, panic,
        // cancellation), the entry is removed when the guard drops.
        let _guard = Entry {
            inflight: Arc::clone(&self.inflight),
            key,
        };
        let outcome = compute().await;
        // No receiver is not an error: nobody joined.
        let _ = tx.send(outcome.clone());
        outcome
    }
}

struct Entry<Out: Clone + Send + 'static> {
    inflight: Arc<Mutex<HashMap<String, broadcast::Sender<Out>>>>,
    key: String,
}

impl<Out: Clone + Send + 'static> Drop for Entry<Out> {
    fn drop(&mut self) {
        if let Ok(mut m) = self.inflight.lock() {
            m.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn flight(deadline_ms: u64) -> Arc<SingleFlight<String>> {
        Arc::new(SingleFlight::new(Duration::from_millis(deadline_ms)))
    }

    #[tokio::test]
    async fn concurrent_callers_for_one_key_share_one_run() {
        let f = flight(5_000);
        let runs = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let (f, runs) = (Arc::clone(&f), Arc::clone(&runs));
            handles.push(tokio::spawn(async move {
                f.run("abba".to_string(), || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    "bio".to_string()
                })
                .await
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), "bio");
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(f.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn different_keys_run_separately() {
        let f = flight(5_000);
        let runs = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for key in ["abba", "sting", "queen"] {
            let (f, runs) = (Arc::clone(&f), Arc::clone(&runs));
            handles.push(tokio::spawn(async move {
                f.run(key.to_string(), || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    key.to_string()
                })
                .await
            }));
        }
        let mut got = Vec::new();
        for h in handles {
            got.push(h.await.unwrap());
        }
        assert_eq!(got, ["abba", "sting", "queen"]);
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_later_caller_runs_again_once_the_first_has_finished() {
        let f = flight(5_000);
        let runs = Arc::new(AtomicUsize::new(0));
        for expected in 1..=2 {
            let r = Arc::clone(&runs);
            let out = f
                .run("abba".to_string(), || async move {
                    r.fetch_add(1, Ordering::SeqCst).to_string()
                })
                .await;
            assert_eq!(out, (expected - 1).to_string());
            assert_eq!(runs.load(Ordering::SeqCst), expected);
        }
    }

    #[tokio::test]
    async fn a_waiter_takes_over_when_the_runner_is_cancelled() {
        let f = flight(5_000);
        let runner = {
            let f = Arc::clone(&f);
            tokio::spawn(async move {
                f.run("abba".to_string(), || async {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    "never".to_string()
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let waiter = {
            let f = Arc::clone(&f);
            tokio::spawn(async move {
                f.run("abba".to_string(), || async { "second".to_string() })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        runner.abort();
        let out = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the waiter does not hang on a cancelled runner")
            .unwrap();
        assert_eq!(out, "second");
        assert!(f.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_waiter_stops_waiting_on_a_wedged_runner_at_the_deadline() {
        let f = flight(60);
        let runner = {
            let f = Arc::clone(&f);
            tokio::spawn(async move {
                f.run("abba".to_string(), || async {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    "never".to_string()
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            f.run("abba".to_string(), || async { "alone".to_string() }),
        )
        .await
        .expect("the waiter runs alone after the deadline");
        assert_eq!(out, "alone");
        assert!(
            f.inflight.lock().unwrap().contains_key("abba"),
            "the wedged runner keeps its entry; the waiter did not take it"
        );
        runner.abort();
    }
}
