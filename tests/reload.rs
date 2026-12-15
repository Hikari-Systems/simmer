//! D-119 — the in-process reload, through [`simmer::lifecycle::run`].
//!
//! Every test runs the real loop against a configuration *file* and a fake
//! downstream, with [`GrantAllQuota`] in place of a database. What is asserted is
//! always the far side's view: what the downstream received, and whether a port
//! accepts a connection.
//!
//! The listeners are given fixed ports (reserved, then released) rather than
//! port 0, because what a reload must preserve is *the address*: a client that
//! connected to the SMTP port before the reload has to find it again after.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use simmer::lifecycle::{self, Outcome, Phase, Process, Refused, ReloadControl};
use support::{config_for, Client, FakeDownstream, GrantAllQuota, Script};

const BODY: &str = "From: jane@oldbrand.com\r\nSubject: hi\r\n\r\nhello\r\n";

struct NoGauge;
impl simmer::db::PoolGauge for NoGauge {
    fn stats(&self) -> simmer::db::PoolStats {
        simmer::db::PoolStats {
            in_use: 0,
            idle: 0,
            max: 0,
        }
    }
}

/// A port nothing is listening on, as far as anyone can tell right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("reserve a port")
        .local_addr()
        .expect("addr")
        .port()
}

struct Harness {
    control: ReloadControl,
    path: PathBuf,
    smtp: SocketAddr,
    admin: SocketAddr,
    quota: Arc<GrantAllQuota>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

/// The shared config, with fixed SMTP and admin ports and a given envelope.
fn config(down: SocketAddr, smtp: u16, admin: u16, envelope: &str) -> String {
    config_for(down, "")
        .replace(
            "    - address: \"127.0.0.1:0\"\n",
            &format!("    - address: \"127.0.0.1:{smtp}\"\n"),
        )
        .replace(
            "  listen: \"127.0.0.1:0\"\n",
            &format!("  listen: \"127.0.0.1:{admin}\"\n"),
        )
        .replace(
            "envelope_from: \"b@example.com\"",
            &format!("envelope_from: \"{envelope}\""),
        )
}

impl Harness {
    async fn start(yaml: &str) -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("simmer.yaml");
        std::fs::write(&path, yaml).expect("write config");

        let first = lifecycle::Loaded::from_file(&path).unwrap_or_else(|e| panic!("{e}"));
        let smtp: SocketAddr = first.config.server.listeners[0].address.parse().unwrap();
        let admin: SocketAddr = first.config.admin.listen.parse().unwrap();

        let quota = Arc::new(GrantAllQuota::new());
        let store: Arc<dyn simmer::quota::QuotaStore> = quota.clone();
        let (control, requests) = ReloadControl::new(&path);
        let process = Process {
            control: control.clone(),
            metrics: None,
            gauge_interval: None,
            open_store: Arc::new(move |_db| {
                let store = Arc::clone(&store);
                Box::pin(async move {
                    Ok(simmer::db::Backend {
                        store,
                        gauge: Arc::new(NoGauge),
                    })
                })
            }),
        };
        let task = tokio::spawn(lifecycle::run(process, requests, first));
        let h = Harness {
            control,
            path,
            smtp,
            admin,
            quota,
            task,
            _dir: dir,
        };
        h.running(1).await;
        h
    }

    /// Wait until generation `n` is running.
    async fn running(&self, n: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.control.snapshot();
            if s.state == Phase::Running && s.generation == n {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "generation {n} never ran; state is {s:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn rewrite(&self, yaml: &str) {
        std::fs::write(&self.path, yaml).expect("rewrite config");
    }

    async fn send(&self) {
        let mut c = Client::connect(self.smtp).await;
        c.hello().await;
        let r = c.deliver("jane@oldbrand.com", "r@example.net", BODY).await;
        assert_eq!(r.code, 250, "final dot: {r:?}");
        c.command("QUIT").await;
    }

    async fn stop(self) {
        self.control.stop().await;
        self.task
            .await
            .expect("the loop task")
            .expect("the loop ends cleanly");
    }
}

async fn refuses(addr: SocketAddr) -> bool {
    tokio::net::TcpStream::connect(addr).await.is_err()
}

#[tokio::test]
async fn a_reload_applies_the_new_identity_to_the_next_message() {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;

    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("old@example.com")
    );

    h.rewrite(&config(down.addr, smtp, admin, "new@example.com"));
    let accepted = h.control.request("test").expect("accepted");
    assert_eq!(accepted.generation, 2);
    assert!(accepted.process_restart_required.is_empty());
    h.running(2).await;

    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("new@example.com")
    );

    let s = h.control.snapshot();
    let outcome = s.reload.expect("an outcome is recorded");
    assert_eq!(outcome.outcome, Outcome::Applied);
    assert_eq!(outcome.generation, Some(2));
    assert_eq!(outcome.requested_by, "test");
    assert!(outcome.drain_ms.is_some());
    assert_eq!(
        s.loaded_sha256.as_deref(),
        Some(accepted.file_sha256.as_str())
    );
    h.stop().await;
}

#[tokio::test]
async fn a_transaction_in_flight_finishes_under_the_configuration_that_accepted_it() {
    // §1.1 across a reload: a session that began before it is not re-routed or
    // re-written by the new configuration. And while it finishes, every port is
    // closed — the drain is §10.4's, and the next generation does not exist yet.
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;

    let mut c = Client::connect(h.smtp).await;
    c.hello().await;
    assert_eq!(c.command("MAIL FROM:<jane@oldbrand.com>").await.code, 250);
    assert_eq!(c.command("RCPT TO:<r@example.net>").await.code, 250);

    h.rewrite(&config(down.addr, smtp, admin, "new@example.com"));
    h.control.request("test").expect("accepted");

    // The loop is draining, held open by the session above.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.control.snapshot().state != Phase::Draining {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never started draining"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        refuses(h.smtp).await,
        "the SMTP port is closed during the drain"
    );
    assert!(
        refuses(h.admin).await,
        "the admin port is closed during the drain"
    );

    assert_eq!(c.command("DATA").await.code, 354);
    c.send_raw(BODY.as_bytes()).await;
    let r = c.command(".").await;
    assert_eq!(r.code, 250, "the transaction in flight completes: {r:?}");
    c.command("QUIT").await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("old@example.com")
    );

    h.running(2).await;
    assert!(!refuses(h.admin).await, "the admin port is back");
    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("new@example.com")
    );
    h.stop().await;
}

#[tokio::test]
async fn an_invalid_file_is_refused_and_the_running_generation_carries_on() {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let good = config(down.addr, smtp, admin, "old@example.com");
    let h = Harness::start(&good).await;

    // A templated envelope domain: perfectly stable, and refused by D-069.
    h.rewrite(&good.replace(
        "envelope_from: \"old@example.com\"",
        "envelope_from: \"b@{{original.envelope_from.domain}}\"",
    ));
    match h.control.request("test") {
        Err(Refused::Invalid(v)) => assert!(!v.is_empty(), "violations are listed"),
        other => panic!("expected a refusal, got {other:?}"),
    }

    let s = h.control.snapshot();
    assert_eq!(s.generation, 1, "nothing restarted");
    assert_eq!(s.state, Phase::Running);
    let outcome = s.reload.expect("the refusal is recorded");
    assert_eq!(outcome.outcome, Outcome::Rejected);
    assert_eq!(outcome.generation, None);
    assert!(!outcome.violations.is_empty());

    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("old@example.com")
    );
    h.stop().await;
}

#[tokio::test]
async fn a_generation_that_cannot_start_rolls_back_to_the_previous_configuration() {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;

    // Valid, and unbindable: something else holds the new admin port.
    let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = squatter.local_addr().unwrap().port();
    h.rewrite(&config(down.addr, smtp, taken, "new@example.com"));
    h.control.request("test").expect("valid, so accepted");

    h.running(2).await;
    let s = h.control.snapshot();
    let outcome = s.reload.expect("recorded");
    assert_eq!(outcome.outcome, Outcome::FailedRolledBack);
    assert!(
        outcome
            .error
            .as_deref()
            .unwrap_or("")
            .contains("admin listener"),
        "the error says what failed: {:?}",
        outcome.error
    );
    assert_eq!(
        s.addrs.unwrap().admin.port(),
        admin,
        "the old admin port again"
    );

    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("old@example.com"),
        "the previous configuration is the one running"
    );
    drop(squatter);
    h.stop().await;
}

#[tokio::test]
async fn a_process_scope_change_is_applied_around_and_reported() {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let before = config(down.addr, smtp, admin, "old@example.com");
    let h = Harness::start(&before).await;

    h.rewrite(&config(down.addr, smtp, admin, "new@example.com").replace(
        "logging: { level: warn, format: text }",
        "logging: { level: debug, format: text }",
    ));
    let accepted = h.control.request("test").expect("accepted");
    assert_eq!(
        accepted.process_restart_required,
        vec!["logging".to_string()]
    );
    h.running(2).await;

    let outcome = h.control.snapshot().reload.expect("recorded");
    assert_eq!(outcome.outcome, Outcome::Applied);
    assert_eq!(
        outcome.process_restart_required,
        vec!["logging".to_string()]
    );

    // Everything else in the file was applied.
    h.send().await;
    assert_eq!(
        down.last().unwrap().mail_from.as_deref(),
        Some("new@example.com")
    );
    h.stop().await;
}

#[tokio::test]
async fn a_second_request_while_one_is_pending_is_refused_as_busy() {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;

    // Hold the drain open with a session mid-transaction.
    let mut c = Client::connect(h.smtp).await;
    c.hello().await;
    h.control.request("first").expect("accepted");
    match h.control.request("second") {
        Err(Refused::Busy(_)) => {}
        other => panic!("expected busy, got {other:?}"),
    }
    c.command("QUIT").await;
    h.running(2).await;
    assert_eq!(h.control.snapshot().reload.unwrap().requested_by, "first");
    h.stop().await;
}

#[tokio::test]
async fn reservations_taken_before_a_reload_are_all_resolved() {
    // §7.4 across a reload: every reservation is committed or released by the
    // drain, so nothing is left for the sweeper.
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;
    h.send().await;
    h.send().await;
    h.control.request("test").expect("accepted");
    h.running(2).await;
    h.send().await;

    assert_eq!(h.quota.committed().len(), 3);
    assert!(h.quota.released().is_empty());
    h.stop().await;
}
