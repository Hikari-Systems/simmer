//! §9.1's Prometheus exposition, against a real recorder.
//!
//! **This suite exists as its own binary on purpose.** `metrics` permits exactly
//! one global recorder per process and installing a second fails, so any test
//! that needs a real one has to be alone with it. Every other suite builds its
//! `AdminState` with `metrics: None` and gets the no-op recorder phases 2–6 ran
//! against (D-021).
//!
//! **And every test here takes [`exclusive`] first.** The recorder is global and
//! a gauge is keyed only by its labels, so two tests scraping in parallel read
//! each other's `simmer_quota_allowance{route="warming",…}` — each has its own
//! `#[sqlx::test]` database, but they share one series. Serialising the whole
//! file costs about a second and is the only thing that makes an equality
//! assertion on a gauge mean anything.

// Postgres-backed: the storage layer under test is `PgQuotaStore`. The SQL
// Server build runs the backend-neutral suite instead (tests/store_mssql.rs,
// D-084).
#![cfg(feature = "postgres")]

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use simmer::admin::{self, AdminState};
use simmer::config::Config;
use simmer::quota::store::ReserveRequest;
use simmer::quota::{self, PgQuotaStore};
use simmer::relay::Engine;
use sqlx::PgPool;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef-default";

const CFG: &str = r#"
server:
  listeners:
    - address: "127.0.0.1:0"
  hostname: simmer.test
  max_message_bytes: 100000
  max_recipients: 1
  max_concurrent_sessions: 16
  allowed_cidrs: ["127.0.0.0/8"]
  timeouts: { command: 5s, data: 5s, session: 60s }
  auth: { allow_insecure_auth: true }
database: { url: "postgres://u:p@localhost/simmer", connect_timeout: 5s }
admin: { listen: "127.0.0.1:0", auth_token: "0123456789abcdef-default", metrics: true }
logging: { level: warn, format: text }
default_ramp: main
ramps:
 main:
  domain_groups:
  - { name: google, domains: ["gmail.com"] }
  - { name: catchall, domains: ["*"] }
  senders:
  - { match: "oldbrand.com", match_on: envelope, chain: [warming, overflow] }
  default_chain: [overflow]
  routes:
  - name: warming
    downstream:
      host: "127.0.0.1"
      port: 2525
      tls: off
      pool: { max_connections: 1, idle_ttl: 60s, max_messages_per_connection: 10 }
    downstream_overrides:                # D-112: its own pool, so its own series
      google:
        host: "127.0.0.1"
        port: 2526
        tls: off
        pool: { max_connections: 2, idle_ttl: 60s, max_messages_per_connection: 10 }
    identity: { envelope_from: "bounce@newbrand.com" }
    warmup:
      started: "2020-01-01T00:00:00Z"
      schedule:
        default: [3]
        overrides:
          google: [7]
  - name: overflow
    overflow: true
    downstream:
      host: "127.0.0.1"
      port: 2525
      tls: off
      pool: { max_connections: 1, idle_ttl: 60s, max_messages_per_connection: 10 }
    identity: { envelope_from: "bounce@established.com" }
"#;

/// Serialise the whole file against the one global recorder.
///
/// `tokio::sync::Mutex` rather than `std::sync::Mutex`: the guard is held across
/// `.await` points, which a `std` guard is not `Send` enough for. There is no
/// poisoning to handle, which is the other reason.
async fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// Install the recorder exactly once, however many tests run.
fn handle() -> metrics_exporter_prometheus::PrometheusHandle {
    use std::sync::OnceLock;
    static HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            simmer::metrics::install(simmer::config::Metrics::DEFAULT_IDLE_TIMEOUT)
                .expect("no recorder installed yet")
        })
        .clone()
}

fn state(pool: PgPool) -> AdminState {
    state_with(pool, "")
}

/// [`state`], with `extra` appended to the configuration.
fn state_with(pool: PgPool, extra: &str) -> AdminState {
    let cfg: Arc<Config> =
        Arc::new(simmer::config::from_str(&format!("{CFG}{extra}"), "test").expect("valid"));
    let (tls, _) = simmer::downstream::TlsConfigs::load().expect("tls");
    let rewriters = simmer::rewrite::Rewriters::compile(&cfg).expect("templates compile");

    AdminState {
        engine: Engine {
            config: Arc::clone(&cfg),
            tls: Arc::new(tls),
            pools: Arc::new(simmer::downstream::Pool::build(&cfg)),
            quota: Arc::new(PgQuotaStore::new(pool)),
            registry: quota::ReservationRegistry::new(),
            rewriters: Arc::new(rewriters),
            frequency: Arc::new(simmer::frequency::Frequency::with_salt(
                b"test salt".to_vec(),
            )),
            preflight: Arc::new(simmer::preflight::Registry::new()),
            groups: Arc::new(simmer::routing::domain_group::Grouper::literal()),
            capture: None,
        },
        metrics: Some(handle()),
        sessions: None,
        db: None,
        reload: None,
    }
}

/// One sample from a scrape: its label set, and its value as text.
///
/// Parsed rather than string-matched because the exporter renders labels in the
/// order the call site declared them, and asserting on that order would make
/// every test here fail the day a label is added — which is a change to the
/// call site, not to what the series means.
fn samples(body: &str, name: &str) -> Vec<(std::collections::BTreeMap<String, String>, String)> {
    let mut out = Vec::new();

    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('#') || !line.starts_with(name) {
            continue;
        }
        let rest = &line[name.len()..];
        // `simmer_quota_allowance` must not match `simmer_quota_allowance_foo`.
        if !(rest.starts_with('{') || rest.starts_with(' ')) {
            continue;
        }

        let (labels, value) = match rest.split_once('}') {
            Some((labels, value)) => (labels.trim_start_matches('{'), value),
            None => ("", rest),
        };

        let labels = labels
            .split(',')
            .filter(|p| !p.is_empty())
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim_matches('"').to_string()))
            .collect();

        out.push((labels, value.trim().to_string()));
    }

    out
}

/// The value of one series, by name and label set.
#[track_caller]
fn value(body: &str, name: &str, labels: &[(&str, &str)]) -> String {
    let wanted: std::collections::BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    samples(body, name)
        .into_iter()
        .find(|(have, _)| *have == wanted)
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("no series {name}{labels:?} in:\n{body}"))
}

async fn scrape(state: &AdminState) -> (StatusCode, String) {
    let response = admin::router(state.clone())
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .expect("router responded");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[sqlx::test]
async fn the_endpoint_renders_prometheus_text_without_a_token(pool: PgPool) {
    let _serialised = exclusive().await;
    // D-055 — a scraper cannot usually carry a credential, and a blind dashboard
    // is its own outage.
    let (status, body) = scrape(&state(pool)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("# HELP") || body.contains("simmer_"),
        "not Prometheus exposition: {body}"
    );
}

#[sqlx::test]
async fn quota_gauges_are_refreshed_from_storage_on_every_scrape(pool: PgPool) {
    let _serialised = exclusive().await;
    // The trap this closes: the gauges were only ever set by a message that
    // relayed, so a route that has sent nothing today would export *yesterday's*
    // numbers under a label set claiming to describe today. Nothing has relayed
    // in this process at all, and the gauges must still be right.
    let state = state(pool.clone());
    let (_, body) = scrape(&state).await;

    let allowance = |group, route| {
        value(
            &body,
            "simmer_quota_allowance",
            &[("domain_group", group), ("ramp", "main"), ("route", route)],
        )
    };

    assert_eq!(allowance("google", "warming"), "7", "the override series");
    assert_eq!(allowance("catchall", "warming"), "3", "the default series");
    // §3.1: an overflow route is never quota-limited, and an infinite ceiling
    // says so in a form a dashboard can plot beside the warming routes (D-024).
    assert_eq!(
        allowance("catchall", "overflow").parse::<f64>().unwrap(),
        f64::INFINITY
    );
}

#[sqlx::test]
async fn a_reservation_moves_the_gauges_without_a_relay(pool: PgPool) {
    let _serialised = exclusive().await;
    let state = state(pool.clone());
    let cfg = Arc::clone(&state.engine.config);
    let day = quota::day::for_route(
        cfg.default_ramp().route("warming").unwrap(),
        chrono::Utc::now(),
    );

    let taken = state
        .engine
        .quota
        .reserve(&ReserveRequest {
            ramp: "main".into(),
            route: "warming".into(),
            domain_group: "google".into(),
            day_index: day,
            allowance: Some(7),
            count: 1,
            correlation_id: "metrics".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            over_cap: false,
            ..Default::default()
        })
        .await
        .expect("reserve");
    let simmer::quota::Reserved::Taken(taken) = taken else {
        panic!("expected a reservation");
    };

    let labels = [
        ("domain_group", "google"),
        ("ramp", "main"),
        ("route", "warming"),
    ];

    let (_, body) = scrape(&state).await;
    assert_eq!(
        value(&body, "simmer_quota_reserved", &labels),
        "1",
        "reserved should be visible before the send completes"
    );

    state
        .engine
        .quota
        .commit(&taken, &[])
        .await
        .expect("commit");

    let (_, body) = scrape(&state).await;
    assert_eq!(value(&body, "simmer_quota_committed", &labels), "1");
    assert_eq!(value(&body, "simmer_quota_reserved", &labels), "0");
}

#[sqlx::test]
async fn an_allowance_override_is_what_the_gauge_reports(pool: PgPool) {
    let _serialised = exclusive().await;
    // §7.4 enforces the override, so the gauge has to show it. A dashboard
    // showing the schedule while the reservation protocol honours something else
    // is the D-026 trap in the place nobody checks.
    let state = state(pool.clone());
    let request = Request::post("/ramps/main/routes/warming/allowance")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"domain_group":"google","allowance":99}"#.to_string(),
        ))
        .unwrap();
    let response = admin::router(state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let (_, body) = scrape(&state).await;
    assert_eq!(
        value(
            &body,
            "simmer_quota_allowance",
            &[
                ("domain_group", "google"),
                ("ramp", "main"),
                ("route", "warming")
            ]
        ),
        "99"
    );
}

#[sqlx::test]
async fn a_route_that_has_not_started_reports_a_ceiling_of_zero_not_infinity(pool: PgPool) {
    let _serialised = exclusive().await;
    // The two available wrong answers here are opposites. A not-started route has
    // no `Allowance` column, and passing that through as "no ceiling" would export
    // +Inf — which reads on a dashboard as *unlimited* for a route that cannot
    // send at all. `simmer_warmup_day` going negative is what says why.
    let cfg: Arc<Config> = Arc::new(
        simmer::config::from_str(
            &CFG.replace("2020-01-01T00:00:00Z", "2099-01-01T00:00:00Z"),
            "test",
        )
        .expect("valid"),
    );
    let (tls, _) = simmer::downstream::TlsConfigs::load().expect("tls");
    let rewriters = simmer::rewrite::Rewriters::compile(&cfg).expect("templates compile");
    let state = AdminState {
        engine: Engine {
            config: Arc::clone(&cfg),
            tls: Arc::new(tls),
            pools: Arc::new(simmer::downstream::Pool::build(&cfg)),
            quota: Arc::new(PgQuotaStore::new(pool)),
            registry: quota::ReservationRegistry::new(),
            rewriters: Arc::new(rewriters),
            frequency: Arc::new(simmer::frequency::Frequency::with_salt(
                b"test salt".to_vec(),
            )),
            preflight: Arc::new(simmer::preflight::Registry::new()),
            groups: Arc::new(simmer::routing::domain_group::Grouper::literal()),
            capture: None,
        },
        metrics: Some(handle()),
        sessions: None,
        db: None,
        reload: None,
    };

    let (_, body) = scrape(&state).await;

    assert_eq!(
        value(
            &body,
            "simmer_quota_allowance",
            &[
                ("domain_group", "google"),
                ("ramp", "main"),
                ("route", "warming")
            ]
        ),
        "0"
    );
    assert!(
        value(
            &body,
            "simmer_warmup_day",
            &[("ramp", "main"), ("route", "warming")]
        )
        .parse::<f64>()
        .unwrap()
            < 0.0,
        "the day index is what says the route has not begun: {body}"
    );
    // The overflow route in the same configuration is unaffected.
    assert_eq!(
        value(
            &body,
            "simmer_quota_allowance",
            &[
                ("domain_group", "google"),
                ("ramp", "main"),
                ("route", "overflow")
            ]
        )
        .parse::<f64>()
        .unwrap(),
        f64::INFINITY
    );
}

#[sqlx::test]
async fn a_paused_route_is_visible_on_a_dashboard_with_no_traffic(pool: PgPool) {
    let _serialised = exclusive().await;
    // `simmer_route_skipped_total{reason="paused"}` only moves when a message is
    // steered past the route. A route paused three weeks ago on a chain nothing
    // reaches leaves no other trace, and that is the state somebody eventually
    // goes looking for. D-056.
    let state = state(pool);

    let (_, body) = scrape(&state).await;
    assert_eq!(
        value(
            &body,
            "simmer_route_paused",
            &[("ramp", "main"), ("route", "warming")]
        ),
        "0"
    );

    let request = Request::post("/ramps/main/routes/warming/pause")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = admin::router(state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let (_, body) = scrape(&state).await;
    assert_eq!(
        value(
            &body,
            "simmer_route_paused",
            &[("ramp", "main"), ("route", "warming")]
        ),
        "1"
    );
    assert_eq!(
        value(
            &body,
            "simmer_route_paused",
            &[("ramp", "main"), ("route", "overflow")]
        ),
        "0",
        "only the route that was paused"
    );
}

#[sqlx::test]
async fn the_warmup_day_gauge_is_exported_for_every_route(pool: PgPool) {
    let _serialised = exclusive().await;
    let (_, body) = scrape(&state(pool)).await;
    assert!(!value(
        &body,
        "simmer_warmup_day",
        &[("ramp", "main"), ("route", "warming")]
    )
    .is_empty());
    assert!(!value(
        &body,
        "simmer_warmup_day",
        &[("ramp", "main"), ("route", "overflow")]
    )
    .is_empty());
}

#[sqlx::test]
async fn the_pool_gauges_are_exported_for_a_route_that_has_never_sent(pool: PgPool) {
    // §9.1's `simmer_pool_connections{route,state}`, and the D-056 rule that
    // decides where it is written. A gauge set by the relay would publish no
    // series at all here — no message has ever been sent in this process — and
    // an absent series reads on a dashboard as a route that does not exist.
    // Zero is the answer, and it comes off the pool at scrape time.
    let _serialised = exclusive().await;
    let (_, body) = scrape(&state(pool)).await;

    for route in ["warming", "overflow"] {
        for state_label in ["idle", "active"] {
            assert_eq!(
                value(
                    &body,
                    "simmer_pool_connections",
                    &[
                        ("ramp", "main"),
                        ("route", route),
                        ("downstream", "default"),
                        ("state", state_label),
                    ]
                ),
                "0",
                "{route}/{state_label} in:\n{body}"
            );
        }
    }

    // D-112: an override's pool is a series of its own, labelled by its group,
    // before anything has been sent through it either.
    for state_label in ["idle", "active"] {
        assert_eq!(
            value(
                &body,
                "simmer_pool_connections",
                &[
                    ("ramp", "main"),
                    ("route", "warming"),
                    ("downstream", "google"),
                    ("state", state_label),
                ]
            ),
            "0",
            "warming/google/{state_label} in:\n{body}"
        );
    }
}

#[sqlx::test]
async fn counters_recorded_through_the_named_functions_reach_the_scrape(pool: PgPool) {
    let _serialised = exclusive().await;
    // The D-021 claim, finally testable: the call sites written in phases 2–6
    // against a null recorder produce real series once one is installed, with no
    // change to any of them.
    let state = state(pool);

    simmer::metrics::message(
        "main",
        "warming",
        "google",
        simmer::metrics::MessageResult::Delivered,
    );
    simmer::metrics::route_skipped("main", "warming", "quota");
    simmer::metrics::downstream_latency("main", "warming", "default", 0.42);
    simmer::metrics::body_rewrite_skipped("main", "warming", "signed");
    simmer::metrics::recipient_events_evicted(3);

    let (_, body) = scrape(&state).await;

    // D-054 — the domain_group label must be real, not phase 2's placeholder.
    assert_eq!(
        value(
            &body,
            "simmer_messages_total",
            &[
                ("domain_group", "google"),
                ("result", "delivered"),
                ("ramp", "main"),
                ("route", "warming")
            ]
        ),
        "1"
    );
    assert!(!body.contains(r#"domain_group="-""#), "{body}");

    assert_eq!(
        value(
            &body,
            "simmer_route_skipped_total",
            &[("reason", "quota"), ("ramp", "main"), ("route", "warming")]
        ),
        "1"
    );
    assert_eq!(
        value(
            &body,
            "simmer_body_rewrite_skipped_total",
            &[("reason", "signed"), ("ramp", "main"), ("route", "warming")]
        ),
        "1"
    );
    // §9.1 says histogram, and a histogram has buckets — the exporter's default
    // for a histogram is a summary with in-process quantiles, which cannot be
    // aggregated across instances.
    assert!(
        body.contains("simmer_downstream_latency_seconds_bucket"),
        "{body}"
    );

    // §7.3 — deliberately unlabelled. A per-route label would accumulate exactly
    // what the hashing exists to avoid.
    assert!(
        body.contains("simmer_recipient_events_evicted_total"),
        "{body}"
    );
    assert!(
        !body.contains("simmer_recipient_events_evicted_total{"),
        "this counter must carry no labels: {body}"
    );
}

#[sqlx::test]
async fn the_metrics_carry_help_text(pool: PgPool) {
    let _serialised = exclusive().await;
    // The audience for a metric name at 3am is not the person who chose it.
    let state = state(pool);
    simmer::metrics::unmatched_sender("main", "example.com");

    let (_, body) = scrape(&state).await;
    assert!(
        body.contains("# HELP simmer_unmatched_sender_total"),
        "{body}"
    );
    // §14.2's caveat, in the exposition itself.
    assert!(body.contains("ALERT ON THIS"), "{body}");

    // D-090's counter, labelled ramp, route and outcome (§9.1: every series
    // labelled `route` carries `ramp` first).
    simmer::metrics::thread_affinity("main", "warming", "over_cap");
    let (_, body) = scrape(&state).await;
    assert!(
        body.contains("# HELP simmer_thread_affinity_total"),
        "{body}"
    );
    assert!(
        body.contains(
            r#"simmer_thread_affinity_total{ramp="main",route="warming",outcome="over_cap"} 1"#
        ),
        "{body}"
    );
}

#[sqlx::test]
async fn no_scrape_exposes_a_recipient(pool: PgPool) {
    let _serialised = exclusive().await;
    // §7.3, applied to the one place where a high-cardinality label would be
    // easiest to add and hardest to notice.
    let state = state(pool);
    simmer::metrics::recipient_events_evicted(9);

    let (_, body) = scrape(&state).await;
    assert!(!body.contains('@'), "{body}");
    assert!(!body.contains("recipient_hash"), "{body}");
}

/// **F7** — `simmer_unmatched_sender_total{domain}` takes its label from the
/// client.
///
/// `relay.rs` passes the unmatched sender's domain — from `From:`, else the
/// envelope — straight into the label, and a Prometheus series never expires in
/// this exporter. Two hundred distinct domains are two hundred series held for
/// the life of the process, and nothing but the ACL (D-071) bounds how many a
/// client can mint: an `auth: optional` listener, like this fixture's, bounds
/// nothing. Capping the label is a divergence from §9.1, which names it, so the
/// fix needs the spec author; until then this stays pinned. See
/// `tests/findings.rs` for how `xfail` works.
#[sqlx::test]
async fn the_runtime_gauges_are_exported_on_every_scrape(pool: PgPool) {
    // D-075. What the stress and soak tiers read, and what production alerts on:
    // the session bound, the §10.4 registry, the Postgres pool, the process and
    // the runtime — each driven here to a known value and read back.
    let _serialised = exclusive().await;
    let mut state = state(pool.clone());

    // One session permit held, against the config's cap of 16.
    let sessions = Arc::new(tokio::sync::Semaphore::new(16));
    let _held = Arc::clone(&sessions).try_acquire_owned().expect("a permit");
    state.sessions = Some(sessions);
    state.db = Some(Arc::new(pool.clone()));

    // One reservation the process is holding.
    state
        .engine
        .registry
        .insert(&simmer::quota::store::Reservation {
            ramp: "main".into(),
            id: uuid::Uuid::new_v4(),
            route: "warming".into(),
            domain_group: "catchall".into(),
            day_index: 0,
            count: 1,
            created_row: false,
            ramp_group: None,
            created_group_row: false,
        });

    let (_, body) = scrape(&state).await;
    let number = |name: &str, labels: &[(&str, &str)]| -> f64 {
        value(&body, name, labels).parse().expect("a number")
    };

    assert_eq!(number("simmer_sessions_active", &[]), 1.0);
    assert_eq!(number("simmer_sessions_max", &[]), 16.0);
    assert_eq!(number("simmer_reservations_in_flight", &[]), 1.0);
    assert_eq!(
        number("simmer_db_pool_max", &[]),
        f64::from(pool.options().get_max_connections())
    );
    let in_use = number("simmer_db_pool_connections", &[("state", "in_use")]);
    let idle = number("simmer_db_pool_connections", &[("state", "idle")]);
    // Bounded rather than equal to `pool.size()`: the gauges are a snapshot
    // taken early in the scrape, and the quota refresh that follows opens
    // connections of its own, so the pool can have grown by the time the test
    // looks.
    assert!(
        (1.0..=number("simmer_db_pool_max", &[])).contains(&(in_use + idle)),
        "in_use {in_use} + idle {idle} should be between 1 and the pool's maximum"
    );

    // The process, as procfs reports it — plausible rather than exact.
    assert!(number("process_resident_memory_bytes", &[]) > 1024.0 * 1024.0);
    assert!(number("process_open_fds", &[]) >= 3.0);
    assert!(number("process_max_fds", &[]) >= number("process_open_fds", &[]));
    assert!(number("process_threads", &[]) >= 1.0);
    assert!(number("simmer_tasks_alive", &[]) >= 1.0);
    assert!(
        body.contains("# HELP simmer_sessions_active"),
        "the new gauges carry help text"
    );
}

#[tokio::test]
async fn f7_unmatched_sender_series_are_bounded() {
    let _serial = exclusive().await;
    let prometheus = handle();

    support::xfail("F7", &["series after"], async move {
        const DOMAINS: usize = 200;
        const ALLOWED_SERIES: usize = 50;

        let down = support::FakeDownstream::start(support::Script::default()).await;
        let simmer = support::Simmer::start(&support::config_for(down.addr, "")).await;
        let mut c = simmer.connect().await;
        c.hello().await;
        for i in 0..DOMAINS {
            let sender = format!("x@d{i}.unmatched.test");
            let r = c
                .deliver(
                    &sender,
                    "bob@example.net",
                    &format!("From: {sender}\r\nSubject: {i}\r\n\r\nhi\r\n"),
                )
                .await;
            assert_eq!(r.code, 250, "message {i}: {r:?}");
        }

        let body = prometheus.render();
        let series = body
            .lines()
            .filter(|l| l.starts_with("simmer_unmatched_sender_total{"))
            .filter(|l| l.contains(".unmatched.test"))
            .count();
        assert!(
            series <= ALLOWED_SERIES,
            "{series} simmer_unmatched_sender_total series after {DOMAINS} distinct sender \
             domains; the label is client-controlled"
        );
    })
    .await;
}

#[sqlx::test]
async fn ramp_selection_is_counted_and_a_rejected_value_never_becomes_a_label(pool: PgPool) {
    let _serialised = exclusive().await;
    let state = state(pool);
    simmer::metrics::ramp_selected("main", "header");
    simmer::metrics::ramp_header_rejected("unknown");

    let (_, body) = scrape(&state).await;
    assert_eq!(
        value(
            &body,
            "simmer_ramp_selected_total",
            &[("ramp", "main"), ("source", "header")]
        ),
        "1"
    );
    assert_eq!(
        value(
            &body,
            "simmer_ramp_header_rejected_total",
            &[("reason", "unknown")]
        ),
        "1",
        "reason is the only label: the value is the client's, and D-093's lesson is \
         that a client-chosen label grows without bound"
    );
    assert!(
        body.contains("# HELP simmer_ramp_header_rejected_total"),
        "{body}"
    );
}

// -- D-115: the schedule step, as a dashboard sees it -------------------------

/// Write a committed row for `day` at `step`, planned at `allowance`.
async fn sent_on(state: &AdminState, group: &str, day: i64, step: i64, allowance: i64, n: i64) {
    let taken = state
        .engine
        .quota
        .reserve(&ReserveRequest {
            ramp: "main".into(),
            route: "warming".into(),
            domain_group: group.into(),
            day_index: day,
            allowance: Some(allowance),
            step: Some(step),
            count: n,
            correlation_id: "metrics".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            ..Default::default()
        })
        .await
        .expect("reserve");
    let simmer::quota::Reserved::Taken(taken) = taken else {
        panic!("expected a reservation");
    };
    state
        .engine
        .quota
        .commit(&taken, &[])
        .await
        .expect("commit");
}

/// One real walk for a recipient in `group`, committed.
async fn walk_once(state: &AdminState, recipient: &str) {
    let cfg = Arc::clone(&state.engine.config);
    let mut evaluation = Vec::new();
    let walked = simmer::routing::chain::walk_and_reserve(
        cfg.default_ramp(),
        &state.engine.groups,
        &cfg.dot_insensitive_domains,
        &state.engine.quota,
        &state.engine.frequency,
        &state.engine.preflight,
        &["warming".to_string(), "overflow".to_string()],
        None,
        &[recipient.to_string()],
        "metrics-walk",
        &mut evaluation,
        chrono::Utc::now(),
    )
    .await
    .expect("walk");
    if let simmer::routing::chain::Walk::Selected(s) = walked {
        state
            .engine
            .quota
            .commit(&s.reservation, &[])
            .await
            .expect("commit");
    }
}

fn warming_day(state: &AdminState) -> i64 {
    quota::day::for_route(
        state.engine.config.default_ramp().route("warming").unwrap(),
        chrono::Utc::now(),
    )
}

#[sqlx::test]
async fn a_held_window_reports_its_step_held_days_and_attainment(pool: PgPool) {
    let _serialised = exclusive().await;
    let state = state(pool);
    let day = warming_day(&state);

    // Yesterday, catchall committed 1 of a planned 3 at step 0: held.
    sent_on(&state, "catchall", day - 1, 0, 3, 1).await;
    // google committed 7 of 7 yesterday at step 4: advanced to 5.
    sent_on(&state, "google", day - 1, 4, 7, 7).await;

    let (_, body) = scrape(&state).await;
    let labels = |g| [("domain_group", g), ("ramp", "main"), ("route", "warming")];

    assert_eq!(value(&body, "simmer_warmup_step", &labels("catchall")), "0");
    assert_eq!(
        value(&body, "simmer_warmup_held_days", &labels("catchall")),
        day.to_string()
    );
    let attainment: f64 = value(
        &body,
        "simmer_warmup_previous_attainment",
        &labels("catchall"),
    )
    .parse()
    .unwrap();
    assert!((attainment - 1.0 / 3.0).abs() < 1e-9, "{attainment}");

    assert_eq!(value(&body, "simmer_warmup_step", &labels("google")), "5");
    assert_eq!(
        value(
            &body,
            "simmer_warmup_previous_attainment",
            &labels("google")
        ),
        "1"
    );

    // The threshold is the route's, and the default is 0.9.
    assert_eq!(
        value(
            &body,
            "simmer_warmup_advance_threshold",
            &[("ramp", "main"), ("route", "warming")]
        ),
        "0.9"
    );
    // The calendar day is unchanged beside it, so the two can be compared.
    assert_eq!(
        value(
            &body,
            "simmer_warmup_day",
            &[("ramp", "main"), ("route", "warming")]
        ),
        day.to_string()
    );
}

#[sqlx::test]
async fn each_days_decision_is_counted_once_by_outcome(pool: PgPool) {
    let _serialised = exclusive().await;
    let state = state(pool);
    let day = warming_day(&state);
    let count = |body: &str, group: &str, outcome: &str| -> f64 {
        samples(body, "simmer_warmup_advance_total")
            .into_iter()
            .find(|(l, _)| {
                l.get("domain_group").map(String::as_str) == Some(group)
                    && l.get("outcome").map(String::as_str) == Some(outcome)
                    && l.get("route").map(String::as_str) == Some("warming")
            })
            .map_or(0.0, |(_, v)| v.parse().unwrap())
    };
    let (_, before) = scrape(&state).await;
    let held_before = count(&before, "catchall", "held");
    let advanced_before = count(&before, "google", "advanced");

    // catchall fell short yesterday, google met.
    sent_on(&state, "catchall", day - 1, 0, 3, 1).await;
    sent_on(&state, "google", day - 1, 0, 7, 7).await;

    // Three messages each today: only the first creates the row and is counted.
    for i in 0..3 {
        walk_once(&state, &format!("r{i}@example.com")).await;
        walk_once(&state, &format!("r{i}@gmail.com")).await;
    }

    let (_, body) = scrape(&state).await;
    assert_eq!(count(&body, "catchall", "held") - held_before, 1.0);
    assert_eq!(count(&body, "google", "advanced") - advanced_before, 1.0);
}

#[sqlx::test]
async fn the_new_series_carry_help_text_and_no_recipient(pool: PgPool) {
    let _serialised = exclusive().await;
    let state = state(pool);
    walk_once(&state, "someone@example.com").await;
    let (_, body) = scrape(&state).await;
    for name in [
        "simmer_warmup_step",
        "simmer_warmup_held_days",
        "simmer_warmup_advance_threshold",
    ] {
        assert!(body.contains(&format!("# HELP {name} ")), "{name}: {body}");
    }
    assert!(!body.contains('@'), "{body}");
}

#[sqlx::test]
async fn the_partial_ramp_member_series_reach_the_scrape_with_help_and_no_key(pool: PgPool) {
    let _serialised = exclusive().await;
    // D-118: three series, labelled ramp and route only. A count of members is
    // what an operator needs; a key would be a record of who was mailed.
    let state = state(pool);
    simmer::metrics::partial_ramp_member_offered("main", "warming");
    simmer::metrics::partial_ramp_member_offered("main", "warming");
    simmer::metrics::partial_ramp_members("main", "warming", 42);
    simmer::metrics::partial_ramp_members_evicted("main", "warming", 7);

    let (_, body) = scrape(&state).await;
    let labels = [("ramp", "main"), ("route", "warming")];
    assert_eq!(
        value(&body, "simmer_partial_ramp_member_offered_total", &labels),
        "2"
    );
    assert_eq!(value(&body, "simmer_partial_ramp_members", &labels), "42");
    assert_eq!(
        value(&body, "simmer_partial_ramp_members_evicted_total", &labels),
        "7"
    );
    for name in [
        "simmer_partial_ramp_member_offered_total",
        "simmer_partial_ramp_members",
        "simmer_partial_ramp_members_evicted_total",
    ] {
        assert!(body.contains(&format!("# HELP {name}")), "{name}: {body}");
    }
    assert!(!body.contains('@'), "{body}");
}

#[sqlx::test]
async fn the_ramp_group_series_reach_the_scrape_with_help_and_no_recipient(pool: PgPool) {
    let _serialised = exclusive().await;
    // D-116: a group of one ramp with a ceiling of 1, so one message fills it,
    // the next is steered for `group_quota`, and a pinned reply passes it.
    let state = state_with(
        pool,
        r#"
ramp_groups:
  metrics-brands:
    ramps: [main]
    started: "2020-01-01T00:00:00Z"
    schedule: [1, 2]
"#,
    );
    let group_day = quota::day::index("2020-01-01T00:00:00Z".parse().unwrap(), chrono::Utc::now());

    // Before anything is sent: the gauges exist from the scrape alone (D-056).
    let (_, body) = scrape(&state).await;
    let labels = [("ramp_group", "metrics-brands")];
    assert_eq!(value(&body, "simmer_ramp_group_allowance", &labels), "1");
    assert_eq!(value(&body, "simmer_ramp_group_committed", &labels), "0");
    assert_eq!(value(&body, "simmer_ramp_group_step", &labels), "0");
    assert_eq!(
        value(&body, "simmer_ramp_group_day", &labels),
        group_day.to_string()
    );
    assert_eq!(
        value(&body, "simmer_ramp_group_held_days", &labels),
        group_day.to_string()
    );

    walk_once(&state, "a@example.com").await; // fills the group
    walk_once(&state, "b@example.com").await; // steered: group_quota

    // A pinned reply past the full group.
    let cfg = Arc::clone(&state.engine.config);
    let mut evaluation = Vec::new();
    let walked = simmer::routing::chain::walk_and_reserve(
        cfg.default_ramp(),
        &state.engine.groups,
        &cfg.dot_insensitive_domains,
        &state.engine.quota,
        &state.engine.frequency,
        &state.engine.preflight,
        &["warming".to_string(), "overflow".to_string()],
        Some("warming"),
        &["c@example.com".to_string()],
        "metrics-walk",
        &mut evaluation,
        chrono::Utc::now(),
    )
    .await
    .expect("walk");
    let simmer::routing::chain::Walk::Selected(s) = walked else {
        panic!("selected");
    };
    assert!(s.over_cap);
    state
        .engine
        .quota
        .commit(&s.reservation, &[])
        .await
        .unwrap();

    let (_, body) = scrape(&state).await;
    assert_eq!(value(&body, "simmer_ramp_group_committed", &labels), "2");
    assert_eq!(value(&body, "simmer_ramp_group_reserved", &labels), "0");
    assert_eq!(
        value(&body, "simmer_ramp_group_over_cap_total", &labels),
        "1"
    );
    assert_eq!(
        value(
            &body,
            "simmer_ramp_group_advance_total",
            &[("ramp_group", "metrics-brands"), ("outcome", "first")]
        ),
        "1"
    );
    assert_eq!(
        value(
            &body,
            "simmer_route_skipped_total",
            &[
                ("ramp", "main"),
                ("route", "warming"),
                ("reason", "group_quota")
            ]
        ),
        "1"
    );
    for name in [
        "simmer_ramp_group_allowance",
        "simmer_ramp_group_committed",
        "simmer_ramp_group_reserved",
        "simmer_ramp_group_day",
        "simmer_ramp_group_step",
        "simmer_ramp_group_held_days",
        "simmer_ramp_group_advance_total",
        "simmer_ramp_group_over_cap_total",
    ] {
        assert!(body.contains(&format!("# HELP {name}")), "{name}");
    }
    assert!(!body.contains('@'), "{body}");
}
