//! JSONL session store stress test (#138).
//! Multi-threaded runtime, several sessions, concurrent appends mixed with
//! barrier ops (list) and reads. Re-reads every session from disk with a
//! fresh store and checks entry count + a linear parent chain.

use std::sync::Arc;
use std::time::Duration;

use loop_agent::harness::{
    create_jsonl_session_store, create_session_repository, HostExecutionEnv,
};
use loop_agent::AgentMessage;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stress_concurrent_appends_lists_and_reads() {
    for round in 0..15 {
        tokio::time::timeout(Duration::from_secs(60), one_round(round))
            .await
            .unwrap_or_else(|_| panic!("round {round}: timed out (deadlock?)"));
    }
}

async fn one_round(round: usize) {
    let dir = tempfile::tempdir().unwrap();
    let env = Arc::new(HostExecutionEnv::new(dir.path()));
    let root = dir.path().join("sessions");
    let store = create_jsonl_session_store(Arc::clone(&env) as Arc<_>, root.clone());
    let repo = create_session_repository(Arc::clone(&store), None);

    let sessions = 4usize;
    let per = 40usize;
    let mut ids = Vec::new();
    let mut handles = Vec::new();
    for s in 0..sessions {
        let session = Arc::new(
            repo.create(Some(format!("/tmp/p{}", s % 2)), Some(format!("s{s}")))
                .await
                .unwrap(),
        );
        ids.push(session.metadata().id.clone());
        for i in 0..per {
            let session = Arc::clone(&session);
            handles.push(tokio::spawn(async move {
                session
                    .append_message(AgentMessage::user_text(format!("s{s}-m{i}")))
                    .await
                    .unwrap();
            }));
        }
    }
    // Barriers and reads racing with the writes.
    for k in 0..10 {
        let store = Arc::clone(&store);
        let id = ids[k % sessions].clone();
        handles.push(tokio::spawn(async move {
            store.list(None).await.unwrap();
            let r = store.load(&id).await.unwrap();
            let _ = r.read_entries(None).await.unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Fresh store: read what actually landed on disk.
    let store2 = create_jsonl_session_store(Arc::clone(&env) as Arc<_>, root);
    for id in &ids {
        let loaded = store2.load(id).await.unwrap();
        let entries = loaded.read_entries(None).await.unwrap();
        assert_eq!(
            entries.len(),
            per,
            "round {round}: session {id} lost entries"
        );
        let mut parent: Option<&str> = None;
        for e in &entries {
            assert_eq!(e.parent_id(), parent, "round {round}: broken chain in {id}");
            parent = Some(e.id());
        }
    }
}
