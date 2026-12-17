//! Per-key serial operation queue with a global concurrency limit.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};

use parking_lot::Mutex as SyncMutex;
use tokio::sync::{Mutex, RwLock, Semaphore};

/// Serializes operations per key while allowing concurrent operations on different keys.
pub struct KeyedOperationQueue {
    semaphore: Arc<Semaphore>,
    barrier: RwLock<()>,
    keys: SyncMutex<HashMap<String, Weak<Mutex<()>>>>,
}

struct KeyCleanup<'a> {
    keys: &'a SyncMutex<HashMap<String, Weak<Mutex<()>>>>,
    key: String,
}

impl Drop for KeyCleanup<'_> {
    fn drop(&mut self) {
        let mut keys = self.keys.lock();
        if keys.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            keys.remove(&self.key);
        }
    }
}

impl KeyedOperationQueue {
    /// Create a queue with at most `max_concurrent` operations running at once.
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            barrier: RwLock::new(()),
            keys: SyncMutex::new(HashMap::new()),
        }
    }

    fn key_mutex(&self, key: &str) -> Arc<Mutex<()>> {
        let mut keys = self.keys.lock();
        if let Some(existing) = keys.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let created = Arc::new(Mutex::new(()));
        keys.insert(key.to_owned(), Arc::downgrade(&created));
        created
    }

    /// Enqueue an operation for `key`, waiting for prior operations on the same key.
    pub async fn enqueue<F, Fut, T>(&self, key: String, f: F) -> T
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = T> + Send,
        T: Send,
    {
        let _barrier = self.barrier.read().await;
        // Declared before `_key_guard` so the guard (or a cancelled lock future)
        // drops its `Arc` before `KeyCleanup` checks `strong_count() == 0`.
        let _cleanup = KeyCleanup {
            keys: &self.keys,
            key: key.clone(),
        };
        let _key_guard = self.key_mutex(&key).lock_owned().await;
        let _permit = self
            .semaphore
            .acquire()
            .await
            .expect("invariant: keyed operation semaphore is never closed");
        f().await
    }

    /// Run `f` after all in-flight keyed operations complete.
    pub async fn enqueue_barrier<F, Fut, T>(&self, f: F) -> T
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = T> + Send,
        T: Send,
    {
        let _barrier = self.barrier.write().await;
        let _permit = self
            .semaphore
            .acquire()
            .await
            .expect("invariant: keyed operation semaphore is never closed");
        f().await
    }

    /// Wait until all queued operations finish.
    #[allow(dead_code)]
    pub async fn drain(&self) {
        self.enqueue_barrier(|| async {}).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Barrier, Notify};

    #[tokio::test]
    async fn serializes_same_key() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));

        let mut handles = Vec::new();
        for i in 0..8usize {
            let queue = Arc::clone(&queue);
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let events = Arc::clone(&events);
            handles.push(tokio::spawn(async move {
                queue
                    .enqueue("a".into(), || async move {
                        let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(current, Ordering::SeqCst);
                        events.lock().await.push(("start", i));
                        tokio::task::yield_now().await;
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                        events.lock().await.push(("end", i));
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        let events = events.lock().await;
        for [start, end] in events.as_chunks::<2>().0 {
            assert_eq!(start.0, "start");
            assert_eq!(end.0, "end");
            assert_eq!(start.1, end.1);
        }
        assert!(queue.keys.lock().is_empty());
    }

    #[tokio::test]
    async fn runs_different_keys_concurrently() {
        let queue = Arc::new(KeyedOperationQueue::new(2));
        let sync = Arc::new(Barrier::new(2));

        let q1 = Arc::clone(&queue);
        let s1 = Arc::clone(&sync);
        let h1 = tokio::spawn(async move {
            q1.enqueue("a".into(), || async move {
                s1.wait().await;
            })
            .await
        });

        let q2 = Arc::clone(&queue);
        let s2 = Arc::clone(&sync);
        let h2 = tokio::spawn(async move {
            q2.enqueue("b".into(), || async move {
                s2.wait().await;
            })
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            h1.await.unwrap();
            h2.await.unwrap();
        })
        .await
        .expect("different keys should run concurrently");
        assert!(queue.keys.lock().is_empty());
    }

    #[tokio::test]
    async fn barrier_waits_for_in_flight_and_blocks_following_ops() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let barrier_started = Arc::new(Notify::new());
        let release_barrier = Arc::new(Notify::new());
        let log = Arc::new(Mutex::new(Vec::new()));

        let h1 = {
            let queue = Arc::clone(&queue);
            let started = Arc::clone(&started);
            let release_first = Arc::clone(&release_first);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                queue
                    .enqueue("a".into(), || async move {
                        log.lock().await.push("first-start");
                        started.notify_one();
                        release_first.notified().await;
                        log.lock().await.push("first-end");
                    })
                    .await
            })
        };
        started.notified().await;

        let hb = {
            let queue = Arc::clone(&queue);
            let barrier_started = Arc::clone(&barrier_started);
            let release_barrier = Arc::clone(&release_barrier);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                queue
                    .enqueue_barrier(|| async move {
                        log.lock().await.push("barrier-start");
                        barrier_started.notify_one();
                        release_barrier.notified().await;
                        log.lock().await.push("barrier-end");
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;

        let h2 = {
            let queue = Arc::clone(&queue);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                queue
                    .enqueue("b".into(), || async move {
                        log.lock().await.push("after-barrier");
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;

        // Barrier must wait for `h1`.
        assert_eq!(*log.lock().await, vec!["first-start"]);
        release_first.notify_one();
        barrier_started.notified().await;

        // `h2` must wait for the barrier to finish.
        tokio::task::yield_now().await;
        assert_eq!(
            *log.lock().await,
            vec!["first-start", "first-end", "barrier-start"]
        );
        release_barrier.notify_one();

        h1.await.unwrap();
        hb.await.unwrap();
        h2.await.unwrap();
        assert_eq!(
            *log.lock().await,
            vec![
                "first-start",
                "first-end",
                "barrier-start",
                "barrier-end",
                "after-barrier",
            ]
        );
    }

    #[tokio::test]
    async fn cancelled_waiter_does_not_break_serialization_or_leak_keys() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let third_ran = Arc::new(AtomicUsize::new(0));

        let h1 = {
            let queue = Arc::clone(&queue);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                queue
                    .enqueue("k".into(), || async move {
                        started.notify_one();
                        release.notified().await;
                    })
                    .await
            })
        };
        started.notified().await;

        let h2 = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move {
                queue.enqueue("k".into(), || async {}).await;
            })
        };
        tokio::task::yield_now().await;

        let h3 = {
            let queue = Arc::clone(&queue);
            let third_ran = Arc::clone(&third_ran);
            tokio::spawn(async move {
                queue
                    .enqueue("k".into(), || async move {
                        third_ran.store(1, Ordering::SeqCst);
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;

        // Abort the middle waiter while `h1` is still running.
        h2.abort();
        let _ = h2.await;
        tokio::task::yield_now().await;
        assert_eq!(
            third_ran.load(Ordering::SeqCst),
            0,
            "third waiter must not run while first op is still in flight"
        );

        release.notify_one();
        h1.await.unwrap();
        h3.await.unwrap();
        assert_eq!(third_ran.load(Ordering::SeqCst), 1);
        assert!(queue.keys.lock().is_empty());
    }

    // Edge cases: ordering, panics, cancellation, limits, starvation, nesting.
    use std::time::Duration;

    struct Dec(Vec<Arc<AtomicUsize>>);
    impl Drop for Dec {
        fn drop(&mut self) {
            for c in &self.0 {
                c.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    async fn within<T>(what: &str, fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .unwrap_or_else(|_| panic!("timed out: {what}"))
    }

    #[tokio::test]
    async fn q1_same_key_runs_in_arrival_order() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let order = Arc::new(SyncMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for i in 0..200usize {
            let queue = Arc::clone(&queue);
            let order = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                queue
                    .enqueue("k".into(), || async move {
                        tokio::task::yield_now().await;
                        order.lock().push(i);
                    })
                    .await
            }));
            // Let task i reach the queue before task i+1 is spawned.
            tokio::task::yield_now().await;
        }
        for h in handles {
            within("fifo", h).await.unwrap();
        }
        assert_eq!(*order.lock(), (0..200).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn q2_panicking_op_releases_key_barrier_and_permit() {
        let queue = Arc::new(KeyedOperationQueue::new(1));
        let q = Arc::clone(&queue);
        let h =
            tokio::spawn(async move { q.enqueue("k".into(), || async { panic!("boom") }).await });
        assert!(h.await.unwrap_err().is_panic());
        within(
            "same key after panic",
            queue.enqueue("k".into(), || async {}),
        )
        .await;
        within(
            "other key after panic",
            queue.enqueue("j".into(), || async {}),
        )
        .await;
        within("barrier after panic", queue.enqueue_barrier(|| async {})).await;
        assert!(queue.keys.lock().is_empty());

        let q = Arc::clone(&queue);
        let h = tokio::spawn(async move { q.enqueue_barrier(|| async { panic!("boom") }).await });
        assert!(h.await.unwrap_err().is_panic());
        within(
            "op after barrier panic",
            queue.enqueue("k".into(), || async {}),
        )
        .await;
        within(
            "barrier after barrier panic",
            queue.enqueue_barrier(|| async {}),
        )
        .await;
    }

    #[tokio::test]
    async fn q3_cancel_while_running_and_while_waiting_for_permit() {
        let queue = Arc::new(KeyedOperationQueue::new(1));
        let started = Arc::new(Notify::new());
        let never = Arc::new(Notify::new());

        // A holds the only permit, forever.
        let a = {
            let (queue, started, never) =
                (Arc::clone(&queue), Arc::clone(&started), Arc::clone(&never));
            tokio::spawn(async move {
                queue
                    .enqueue("a".into(), || async move {
                        started.notify_one();
                        never.notified().await;
                    })
                    .await
            })
        };
        started.notified().await;
        // B owns key "b" but waits for a permit.
        let b = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move { queue.enqueue("b".into(), || async {}).await })
        };
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(queue.keys.lock().len(), 2);
        b.abort();
        let _ = b.await;
        assert_eq!(
            queue.keys.lock().len(),
            1,
            "cancelled permit-waiter leaked its key"
        );
        // Cancel A in the middle of its operation.
        a.abort();
        let _ = a.await;
        assert!(
            queue.keys.lock().is_empty(),
            "cancelled running op leaked its key"
        );
        within("a after cancel", queue.enqueue("a".into(), || async {})).await;
        within("b after cancel", queue.enqueue("b".into(), || async {})).await;
        within("barrier after cancel", queue.enqueue_barrier(|| async {})).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn q4_global_limit_is_respected_across_keys() {
        let queue = Arc::new(KeyedOperationQueue::new(3));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for i in 0..40usize {
            let (queue, in_flight, max) =
                (Arc::clone(&queue), Arc::clone(&in_flight), Arc::clone(&max));
            handles.push(tokio::spawn(async move {
                queue
                    .enqueue(format!("k{i}"), || async move {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(3)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
            }));
        }
        for h in handles {
            within("limit", h).await.unwrap();
        }
        assert_eq!(max.load(Ordering::SeqCst), 3);
        assert!(queue.keys.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn q5_random_mix_keeps_every_invariant() {
        for round in 0..20u64 {
            let queue = Arc::new(KeyedOperationQueue::new(4));
            let keys: Arc<Vec<Arc<AtomicUsize>>> =
                Arc::new((0..5).map(|_| Arc::new(AtomicUsize::new(0))).collect());
            let ops = Arc::new(AtomicUsize::new(0));
            let barriers = Arc::new(AtomicUsize::new(0));
            let violations = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for i in 0..300u64 {
                let (queue, keys, ops, barriers, violations) = (
                    Arc::clone(&queue),
                    Arc::clone(&keys),
                    Arc::clone(&ops),
                    Arc::clone(&barriers),
                    Arc::clone(&violations),
                );
                let x = (i
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(round.wrapping_mul(1442695040888963407)))
                    >> 33;
                handles.push(tokio::spawn(async move {
                    if x % 10 == 0 {
                        queue
                            .enqueue_barrier(|| async move {
                                if barriers.fetch_add(1, Ordering::SeqCst) != 0
                                    || ops.load(Ordering::SeqCst) != 0
                                {
                                    violations.fetch_add(1, Ordering::SeqCst);
                                }
                                let _g = Dec(vec![Arc::clone(&barriers)]);
                                tokio::task::yield_now().await;
                                if ops.load(Ordering::SeqCst) != 0 {
                                    violations.fetch_add(1, Ordering::SeqCst);
                                }
                            })
                            .await;
                    } else {
                        let k = (x % 5) as usize;
                        queue
                            .enqueue(format!("k{k}"), || async move {
                                let total = ops.fetch_add(1, Ordering::SeqCst) + 1;
                                let mine = keys[k].fetch_add(1, Ordering::SeqCst);
                                let _g = Dec(vec![Arc::clone(&ops), Arc::clone(&keys[k])]);
                                if mine != 0 || barriers.load(Ordering::SeqCst) != 0 || total > 4 {
                                    violations.fetch_add(1, Ordering::SeqCst);
                                }
                                if x % 3 == 0 {
                                    tokio::time::sleep(Duration::from_micros(200)).await;
                                } else {
                                    tokio::task::yield_now().await;
                                }
                            })
                            .await;
                    }
                }));
            }
            // Cancel a few at random points.
            for (i, h) in handles.iter().enumerate() {
                if i % 17 == 3 {
                    h.abort();
                }
            }
            for h in handles {
                let _ = within("random mix", h).await;
            }
            assert_eq!(violations.load(Ordering::SeqCst), 0, "round {round}");
            within("final drain", queue.drain()).await;
            assert!(queue.keys.lock().is_empty(), "round {round}: keys leaked");
        }
    }

    #[tokio::test]
    async fn q6_cancelled_pending_barrier_unblocks_ops() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let a = {
            let (queue, started, release) = (
                Arc::clone(&queue),
                Arc::clone(&started),
                Arc::clone(&release),
            );
            tokio::spawn(async move {
                queue
                    .enqueue("a".into(), || async move {
                        started.notify_one();
                        release.notified().await;
                    })
                    .await
            })
        };
        started.notified().await;
        let barrier = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move { queue.enqueue_barrier(|| async {}).await })
        };
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let b = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move { queue.enqueue("b".into(), || async {}).await })
        };
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!b.is_finished(), "op must queue behind the pending barrier");
        barrier.abort();
        let _ = barrier.await;
        // A is still running; B must now get through.
        within("op after cancelled barrier", b).await.unwrap();
        release.notify_one();
        within("a", a).await.unwrap();
    }

    #[tokio::test]
    async fn q7_many_keys_do_not_leak() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let mut handles = Vec::new();
        for i in 0..5000usize {
            let queue = Arc::clone(&queue);
            handles.push(tokio::spawn(async move {
                queue
                    .enqueue(format!("key-{i}"), || async {
                        tokio::task::yield_now().await
                    })
                    .await
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(queue.keys.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn q8_no_starvation_either_way() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let counts: Vec<Arc<AtomicUsize>> = (0..3).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        let barrier_count = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        // A constant stream of ops on three keys.
        for (k, count) in counts.iter().enumerate() {
            let (queue, stop, count) = (Arc::clone(&queue), Arc::clone(&stop), Arc::clone(count));
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    queue
                        .enqueue(format!("k{k}"), || async { tokio::task::yield_now().await })
                        .await;
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        // And a constant stream of barriers from two tasks.
        for _ in 0..2 {
            let (queue, stop, n) = (
                Arc::clone(&queue),
                Arc::clone(&stop),
                Arc::clone(&barrier_count),
            );
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    queue
                        .enqueue_barrier(|| async { tokio::task::yield_now().await })
                        .await;
                    n.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        // Every stream must keep making progress while the others run.
        within("all streams reach 300", async {
            loop {
                if counts.iter().all(|c| c.load(Ordering::SeqCst) >= 300)
                    && barrier_count.load(Ordering::SeqCst) >= 300
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        stop.store(true, Ordering::SeqCst);
        for t in tasks {
            within("stream stops", t).await.unwrap();
        }
        let c: Vec<_> = counts.iter().map(|c| c.load(Ordering::SeqCst)).collect();
        eprintln!(
            "REVIEW fairness: ops per key {c:?}, barriers {}",
            barrier_count.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn q9_drain_waits_for_in_flight_ops() {
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let done = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let op = {
            let (queue, done, started) =
                (Arc::clone(&queue), Arc::clone(&done), Arc::clone(&started));
            tokio::spawn(async move {
                queue
                    .enqueue("a".into(), || async move {
                        started.notify_one();
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        done.store(1, Ordering::SeqCst);
                    })
                    .await
            })
        };
        started.notified().await;
        within("drain", queue.drain()).await;
        assert_eq!(done.load(Ordering::SeqCst), 1);
        op.await.unwrap();
    }

    /// Characterisation, not a requirement: an op that enqueues again from
    /// inside itself.
    #[tokio::test]
    async fn q10_nested_enqueue_behaviour() {
        // Different key, no barrier pending: fine.
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let q = Arc::clone(&queue);
        within(
            "nested other key",
            queue.enqueue("a".into(), || async move {
                q.enqueue("b".into(), || async {}).await
            }),
        )
        .await;

        // Same key: waits on itself forever.
        let q = Arc::clone(&queue);
        let same = tokio::time::timeout(
            Duration::from_millis(300),
            queue.enqueue("a".into(), || async move {
                q.enqueue("a".into(), || async {}).await
            }),
        )
        .await;
        eprintln!(
            "REVIEW nested same key: {}",
            if same.is_err() { "DEADLOCK" } else { "ok" }
        );

        // Different key, but a barrier arrives in between.
        let queue = Arc::new(KeyedOperationQueue::new(4));
        let inside = Arc::new(Notify::new());
        let go = Arc::new(Notify::new());
        let outer = {
            let (queue, inside, go) = (Arc::clone(&queue), Arc::clone(&inside), Arc::clone(&go));
            tokio::spawn(async move {
                let q = Arc::clone(&queue);
                queue
                    .enqueue("a".into(), || async move {
                        inside.notify_one();
                        go.notified().await;
                        q.enqueue("b".into(), || async {}).await
                    })
                    .await
            })
        };
        inside.notified().await;
        let q = Arc::clone(&queue);
        let barrier = tokio::spawn(async move { q.enqueue_barrier(|| async {}).await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        go.notify_one();
        let r = tokio::time::timeout(Duration::from_millis(300), outer).await;
        eprintln!(
            "REVIEW nested other key with pending barrier: {}",
            if r.is_err() { "DEADLOCK" } else { "ok" }
        );
        barrier.abort();
    }
}
