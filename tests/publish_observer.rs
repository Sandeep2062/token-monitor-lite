//! The publish counter behind the event-driven delivery pass.
//!
//! The desktop UI no longer runs a repeating timer: it is woken by
//! `ApplicationService::publish`. That makes the counter itself load-bearing —
//! if it stopped moving, the window would freeze with no error. These tests pin
//! its contract: it starts non-zero, moves on every publish, and can be read
//! without taking the snapshot lock.
//!
//! What is *not* tested here is the Slint event loop (it needs a display); the GUI
//! acceptance harness covers that end to end.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use token_monitor_lite::application::{ApplicationCommand, ApplicationService};
use token_monitor_lite::discovery::{HostPaths, HostPlatform};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tm-publish-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn paths(&self) -> HostPaths {
        HostPaths {
            platform: HostPlatform::Linux,
            home: self.0.clone(),
            app_data: None,
            local_app_data: None,
            xdg_config_home: Some(self.0.join("config")),
            xdg_data_home: Some(self.0.join("data")),
            xdg_state_home: Some(self.0.join("state")),
            legacy_shared_override: Some(self.0.join("legacy-shared")),
            native_data_override: Some(self.0.join("store")),
            enabled_clients: ["claude".to_owned()].into_iter().collect(),
            env_paths: BTreeMap::new(),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Write one Claude usage record to a source file under the tree.
fn write_source(tree: &Tree, name: &str, id: &str, input: u64) -> PathBuf {
    let directory = tree.0.join("projects").join(name);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("session.jsonl");
    let mut line = serde_json::to_vec(&serde_json::json!({
        "type":"assistant",
        "timestamp":"2026-11-09T10:00:00Z",
        "message":{"id":id,"model":"claude","usage":{"input_tokens":input}}
    }))
    .unwrap();
    line.push(b'\n');
    fs::write(&path, line).unwrap();
    path
}

fn wait_until(timeout: Duration, predicate: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

#[test]
fn the_publish_counter_starts_non_zero_and_moves_on_each_publish() {
    // It starts non-zero so a consumer that samples it *after* bootstrap has
    // already published does not treat the initial snapshot as unseen work.
    let tree = Tree::new();
    write_source(&tree, "one", "m1", 1);
    let application = ApplicationService::bootstrap(tree.paths()).expect("bootstrap");
    let initial = application.published();
    assert!(initial > 0, "the counter must start above zero");

    // A refresh publishes a new snapshot; the counter must move.
    application
        .submit(ApplicationCommand::Refresh)
        .expect("submit");
    assert!(
        wait_until(Duration::from_secs(20), || application.published()
            > initial),
        "a publish must advance the counter: still {initial}"
    );
    application.shutdown().unwrap();
}

#[test]
fn the_counter_can_be_read_repeatedly_without_a_snapshot() {
    // The delivery pass reads this on every wakeup; it must not need the lock the
    // snapshot lives behind, or an idle tick would contend with the worker.
    let tree = Tree::new();
    let application = ApplicationService::bootstrap(tree.paths()).expect("bootstrap");
    let first = application.published();
    for _ in 0..10_000 {
        assert!(application.published() >= first);
    }
    application.shutdown().unwrap();
}

#[test]
fn the_observer_fires_for_a_publish_and_can_be_read_counted() {
    // This is the mechanism the UI is woken by. A publish must call the observer,
    // and the observer runs on the worker thread — so the test uses an atomic
    // rather than a channel to prove it was invoked at all.
    let tree = Tree::new();
    write_source(&tree, "one", "m1", 1);
    let application = ApplicationService::bootstrap(tree.paths()).expect("bootstrap");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    application.set_observer(Arc::new(move || {
        seen.fetch_add(1, Ordering::AcqRel);
    }));

    application
        .submit(ApplicationCommand::Refresh)
        .expect("submit");
    assert!(
        wait_until(Duration::from_secs(20), || {
            calls.load(Ordering::Acquire) > 0
        }),
        "the observer must be invoked when a snapshot is published"
    );
    application.shutdown().unwrap();
}

#[test]
fn the_observer_is_optional_and_never_required_to_publish() {
    // The headless agent never registers one. Publishing must not depend on it, or
    // the agent would stop producing snapshots entirely.
    let tree = Tree::new();
    write_source(&tree, "one", "m1", 1);
    let application = ApplicationService::bootstrap(tree.paths()).expect("bootstrap");
    let initial = application.published();
    application
        .submit(ApplicationCommand::Refresh)
        .expect("submit");
    assert!(
        wait_until(Duration::from_secs(20), || application.published()
            > initial),
        "publishing must work with no observer registered"
    );
    application.shutdown().unwrap();
}

#[test]
fn a_slow_observer_does_not_block_the_next_publish() {
    // The observer is taken out of the lock before it is called, so a slow one
    // delays *this* publish's wakeup but must not deadlock the worker.
    let tree = Tree::new();
    write_source(&tree, "one", "m1", 1);
    let application = ApplicationService::bootstrap(tree.paths()).expect("bootstrap");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let gate = Arc::new(Mutex::new(false));
    let gate_for_observer = Arc::clone(&gate);
    application.set_observer(Arc::new(move || {
        seen.fetch_add(1, Ordering::AcqRel);
        // Wait briefly for the test to permit progress.
        let started = Instant::now();
        while !*gate_for_observer.lock().unwrap() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }));

    application
        .submit(ApplicationCommand::Refresh)
        .expect("submit");
    assert!(wait_until(Duration::from_secs(10), || {
        calls.load(Ordering::Acquire) > 0
    }));
    *gate.lock().unwrap() = true;
    // A second command must still be processed after the observer returns.
    application
        .submit(ApplicationCommand::Refresh)
        .expect("second submit");
    assert!(
        wait_until(Duration::from_secs(20), || {
            calls.load(Ordering::Acquire) > 1
        }),
        "the worker must keep publishing after a slow observer"
    );
    application.shutdown().unwrap();
}
