//! JSONL session store under concurrency: cold starts, cancelled writes,
//! forks, deletes and leaf moves racing appends (#138).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use loop_agent::harness::session::PendingSessionWrite;
use loop_agent::harness::{
    create_jsonl_session_store, HostExecutionEnv, SessionForkSelection, SessionStore,
    SessionTreeEntry,
};
use loop_agent::AgentMessage;

fn store_at(dir: &Path) -> Arc<dyn SessionStore> {
    let env = Arc::new(HostExecutionEnv::new(dir));
    create_jsonl_session_store(env, dir.join("sessions"))
}

fn msg(label: impl Into<String>) -> PendingSessionWrite {
    PendingSessionWrite::Message {
        message: AgentMessage::user_text(label.into()),
    }
}

/// What a brand-new store reads from disk.
async fn on_disk(dir: &Path, id: &str) -> Vec<SessionTreeEntry> {
    store_at(dir)
        .load(id)
        .await
        .unwrap()
        .read_entries(None)
        .await
        .unwrap()
}

fn chain_breaks(entries: &[SessionTreeEntry]) -> usize {
    let mut parent: Option<&str> = None;
    let mut breaks = 0;
    for e in entries {
        if e.parent_id() != parent {
            breaks += 1;
        }
        parent = Some(e.id());
    }
    breaks
}

async fn within<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), fut)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// S1. The process restarts, then several writes hit a session that the new
/// store has not loaded yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s1_concurrent_appends_right_after_restart() {
    let mut bad_rounds = 0;
    let rounds = 30;
    for round in 0..rounds {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let store = store_at(dir.path());
            let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
            let id = r.metadata().id.clone();
            for i in 0..3 {
                store
                    .append_entry(&id, msg(format!("old-{i}")))
                    .await
                    .unwrap();
            }
            id
        };
        // "Restart": a store that has never seen this session.
        let store = store_at(dir.path());
        let mut handles = Vec::new();
        for i in 0..24 {
            let (store, id) = (Arc::clone(&store), id.clone());
            handles.push(tokio::spawn(async move {
                store
                    .append_entry(&id, msg(format!("new-{i}")))
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            within("s1", h).await.unwrap();
        }
        let entries = on_disk(dir.path(), &id).await;
        assert_eq!(entries.len(), 27, "round {round}: entries lost");
        if chain_breaks(&entries) != 0 {
            bad_rounds += 1;
        }
    }
    assert_eq!(
        bad_rounds, 0,
        "{bad_rounds}/{rounds} rounds had a broken parent chain after a cold start"
    );
}

/// S1b. Same, but the session is loaded (read) while the first writes arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s1b_load_racing_first_appends_after_restart() {
    let mut bad_rounds = 0;
    let rounds = 30;
    for _ in 0..rounds {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let store = store_at(dir.path());
            let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
            let id = r.metadata().id.clone();
            store.append_entry(&id, msg("old")).await.unwrap();
            id
        };
        let store = store_at(dir.path());
        let mut handles = Vec::new();
        for i in 0..12 {
            let (store, id) = (Arc::clone(&store), id.clone());
            handles.push(tokio::spawn(async move {
                if i % 3 == 0 {
                    let r = store.load(&id).await.unwrap();
                    r.read_entries(None).await.unwrap();
                }
                store
                    .append_entry(&id, msg(format!("new-{i}")))
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            within("s1b", h).await.unwrap();
        }
        let entries = on_disk(dir.path(), &id).await;
        assert_eq!(entries.len(), 13);
        if chain_breaks(&entries) != 0 {
            bad_rounds += 1;
        }
    }
    assert_eq!(
        bad_rounds, 0,
        "{bad_rounds}/{rounds} rounds had a broken chain"
    );
}

/// S2. Writes that are cancelled part-way (caller dropped / task aborted).
/// Afterwards the store's own view and the file must agree, and later writes
/// must still form one chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s2_cancelled_appends_leave_a_consistent_session() {
    let mut diverged = 0;
    let mut broken = 0;
    let rounds = 40;
    for round in 0..rounds {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at(dir.path());
        let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
        let id = r.metadata().id.clone();
        let mut handles = Vec::new();
        for i in 0..20 {
            let (store, id) = (Arc::clone(&store), id.clone());
            handles.push(tokio::spawn(async move {
                let _ = store.append_entry(&id, msg(format!("m-{i}"))).await;
            }));
        }
        // Abort half of them at slightly different moments.
        for (i, h) in handles.iter().enumerate() {
            if i % 2 == 0 {
                tokio::time::sleep(Duration::from_micros(50 * (round as u64 % 7))).await;
                h.abort();
            }
        }
        for h in handles {
            let _ = within("s2", h).await;
        }
        for i in 0..3 {
            store
                .append_entry(&id, msg(format!("after-{i}")))
                .await
                .unwrap();
        }
        let live: Vec<String> = r
            .read_entries(None)
            .await
            .unwrap()
            .iter()
            .map(|e| e.id().to_string())
            .collect();
        let disk = on_disk(dir.path(), &id).await;
        let disk_ids: Vec<String> = disk.iter().map(|e| e.id().to_string()).collect();
        if live != disk_ids {
            diverged += 1;
        }
        if chain_breaks(&disk) != 0 {
            broken += 1;
        }
    }
    assert_eq!(
        (diverged, broken),
        (0, 0),
        "of {rounds} rounds: {diverged} where the running store and the file disagree, {broken} with a broken chain on disk"
    );
}

/// S3. Forking while the source session is being written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s3_fork_during_appends_gets_a_clean_prefix() {
    for round in 0..15 {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at(dir.path());
        let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
        let id = r.metadata().id.clone();
        let mut writes = Vec::new();
        for i in 0..40 {
            let (store, id) = (Arc::clone(&store), id.clone());
            writes.push(tokio::spawn(async move {
                store
                    .append_entry(&id, msg(format!("m-{i}")))
                    .await
                    .unwrap();
            }));
        }
        let mut forks = Vec::new();
        for i in 0..6 {
            let (store, id) = (Arc::clone(&store), id.clone());
            forks.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_micros(100 * i)).await;
                let f = store
                    .fork(&id, SessionForkSelection::All, None, None)
                    .await
                    .unwrap();
                f.metadata().id.clone()
            }));
        }
        for h in writes {
            within("s3 write", h).await.unwrap();
        }
        let source = on_disk(dir.path(), &id).await;
        assert_eq!(source.len(), 40, "round {round}");
        assert_eq!(
            chain_breaks(&source),
            0,
            "round {round}: source chain broken"
        );
        let source_ids: Vec<&str> = source.iter().map(|e| e.id()).collect();
        for h in forks {
            let fork_id = within("s3 fork", h).await.unwrap();
            let fork = on_disk(dir.path(), &fork_id).await;
            assert_eq!(chain_breaks(&fork), 0, "round {round}: fork chain broken");
            let fork_ids: Vec<&str> = fork.iter().map(|e| e.id()).collect();
            assert_eq!(
                fork_ids,
                source_ids[..fork_ids.len()],
                "round {round}: fork is not a prefix of its source"
            );
        }
    }
}

/// S4. Deleting a session while writes are queued on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s4_delete_during_appends_does_not_hang_or_resurrect() {
    for round in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at(dir.path());
        let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
        let id = r.metadata().id.clone();
        let path = r.metadata().path.clone().unwrap();
        let mut handles = Vec::new();
        for i in 0..30 {
            let (store, id) = (Arc::clone(&store), id.clone());
            handles.push(tokio::spawn(async move {
                store.append_entry(&id, msg(format!("m-{i}"))).await.is_ok()
            }));
        }
        tokio::time::sleep(Duration::from_micros(200)).await;
        within("s4 delete", store.delete(&id)).await.unwrap();
        for h in handles {
            within("s4 append", h).await.unwrap();
        }
        assert!(
            !Path::new(&path).exists(),
            "round {round}: a late append re-created the deleted file"
        );
        assert!(store.append_entry(&id, msg("late")).await.is_err());
        assert!(within("s4 list", store.list(None))
            .await
            .unwrap()
            .is_empty());
    }
}

/// S5. Moving the leaf (branching) while messages are appended: the file must
/// still be a valid tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s5_leaf_moves_racing_appends_keep_a_valid_tree() {
    for round in 0..15 {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at(dir.path());
        let r = store.create(Some("/tmp/p".into()), None).await.unwrap();
        let id = r.metadata().id.clone();
        let mut base = Vec::new();
        for i in 0..5 {
            base.push(
                store
                    .append_entry(&id, msg(format!("b-{i}")))
                    .await
                    .unwrap()
                    .id()
                    .to_string(),
            );
        }
        let mut handles = Vec::new();
        for i in 0..40usize {
            let (store, id, base) = (Arc::clone(&store), id.clone(), base.clone());
            handles.push(tokio::spawn(async move {
                let w = if i % 8 == 0 {
                    PendingSessionWrite::Leaf {
                        target_id: Some(base[i % base.len()].clone()),
                    }
                } else {
                    msg(format!("m-{i}"))
                };
                store.append_entry(&id, w).await.unwrap();
            }));
        }
        for h in handles {
            within("s5", h).await.unwrap();
        }
        let entries = on_disk(dir.path(), &id).await;
        assert_eq!(entries.len(), 45, "round {round}");
        // Every parent must already exist earlier in the file, and each write
        // must hang off the leaf that the writes before it left behind.
        let mut seen: HashSet<&str> = HashSet::new();
        let mut leaf: Option<&str> = None;
        for e in &entries {
            assert_eq!(
                e.parent_id(),
                leaf,
                "round {round}: entry {} has the wrong parent",
                e.id()
            );
            if let Some(p) = e.parent_id() {
                assert!(seen.contains(p));
            }
            seen.insert(e.id());
            leaf = match e {
                SessionTreeEntry::Leaf { target_id, .. } => target_id.as_deref(),
                other => Some(other.id()),
            };
        }
    }
}

/// S6. Two store objects in one process (or two processes) writing the same
/// session file. The queue lives inside one store, so it cannot help here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "two stores on one file are not coordinated: the JSONL store has no lease"]
async fn s6_two_store_instances_on_the_same_session() {
    let dir = tempfile::tempdir().unwrap();
    let a = store_at(dir.path());
    let r = a.create(Some("/tmp/p".into()), None).await.unwrap();
    let id = r.metadata().id.clone();
    a.append_entry(&id, msg("first")).await.unwrap();
    let b = store_at(dir.path());
    for i in 0..5 {
        a.append_entry(&id, msg(format!("a-{i}"))).await.unwrap();
        b.append_entry(&id, msg(format!("b-{i}"))).await.unwrap();
    }
    let entries = on_disk(dir.path(), &id).await;
    assert_eq!(entries.len(), 11);
    assert_eq!(
        chain_breaks(&entries),
        0,
        "two stores on one file fork the chain"
    );
}

/// S7. More live sessions than the global limit (4), with list() barriers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s7_many_sessions_over_the_global_limit() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_at(dir.path());
    let mut ids = Vec::new();
    for s in 0..12 {
        let r = store
            .create(Some(format!("/tmp/p{}", s % 3)), None)
            .await
            .unwrap();
        ids.push(r.metadata().id.clone());
    }
    let mut handles = Vec::new();
    for (s, id) in ids.iter().enumerate() {
        for i in 0..25 {
            let (store, id) = (Arc::clone(&store), id.clone());
            handles.push(tokio::spawn(async move {
                store
                    .append_entry(&id, msg(format!("s{s}-{i}")))
                    .await
                    .unwrap();
            }));
        }
        let store = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            assert_eq!(store.list(None).await.unwrap().len(), 12);
        }));
    }
    for h in handles {
        within("s7", h).await.unwrap();
    }
    for id in &ids {
        let entries = on_disk(dir.path(), id).await;
        assert_eq!(entries.len(), 25);
        assert_eq!(chain_breaks(&entries), 0);
    }
}
