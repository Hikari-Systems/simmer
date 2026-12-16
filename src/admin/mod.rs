//! §9 control plane: metrics (§9.1), reads (§9.2), writes (§9.3), dry run
//! (§9.4).
//!
//! axum rather than the house actix-web, per `SPEC.md` §12.1 — see
//! `DECISIONS.md` D-003.
//!
//! ## What is open and what is not
//!
//! `/health`, `/healthcheck` and `/metrics` are unauthenticated; everything else
//! needs §9.3's bearer token, including §9.2's reads. That is wider than §9.3
//! asks for and the reasoning is in [`auth`] and D-055.
//!
//! ## What this module must never emit
//!
//! No recipient, no recipient key, no per-recipient count. §7.3 hashes so that
//! the container does not accumulate a record of who was mailed, and an endpoint
//! that returned any of it would hand that record straight back out — which is
//! also why `simmer_recipient_events_evicted_total` carries no labels. The one
//! place a plaintext address enters the control plane at all is §9.4's dry-run
//! request body, which is supplied by the operator, evaluated, and never stored.
//!
//! ## And what a mutation must never become
//!
//! §14.1. Nothing here can change the *class* of reply a client receives: a
//! paused route and an allowance of zero both steer to §10.3's `451`, which is
//! temporary, which is the point. What they can do is make every message on a
//! chain get that answer, so [`mutate`] computes which chains a mutation
//! exhausts and says so — in the response, and at `WARN`.

pub mod auth;
pub mod config_api;
pub mod config_write;
pub mod dryrun;
pub mod error;
pub mod mutate;
pub mod view;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use chrono::Utc;
use metrics_exporter_prometheus::PrometheusHandle;
use serde_json::json;

use crate::quota::store::UsageKey;
use crate::quota::{self, QuotaStore};
use crate::relay::Engine;

use auth::Actor;
use error::ApiError;

#[derive(Clone)]
pub struct AdminState {
    /// The same engine the SMTP listener holds — the same configuration, the
    /// same quota store, the same compiled rewrites. §9.4 is only worth having
    /// if what it reports is what would actually happen, and sharing the engine
    /// is what makes that true by construction rather than by care.
    pub engine: Engine,
    /// `None` when no recorder is installed, which is every test that does not
    /// ask for one: `metrics` allows exactly one global recorder per process, so
    /// installing it per test would fail on the second.
    pub metrics: Option<PrometheusHandle>,
    /// §5.1's session semaphore — the one every listener shares — for
    /// `simmer_sessions_active` (D-075). `None` in tests that do not run a
    /// listener; the gauge is then not written.
    pub sessions: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    /// The storage pool, for `simmer_db_pool_*` (D-075). `engine.quota` is a
    /// `dyn QuotaStore` and deliberately says nothing about connections; this is
    /// whichever backend the build has (D-084), reduced to its occupancy.
    pub db: Option<std::sync::Arc<dyn crate::db::PoolGauge>>,
    /// D-119 — the process's reload handle, for `GET /config` and
    /// `POST /reload`. `None` in tests that build a state without a file; both
    /// endpoints then answer `503`.
    pub reload: Option<crate::lifecycle::ReloadControl>,
}

impl AdminState {
    fn store(&self) -> &std::sync::Arc<dyn QuotaStore> {
        &self.engine.quota
    }

    fn config(&self) -> &crate::config::Config {
        &self.engine.config
    }
}

pub fn router(state: AdminState) -> Router {
    // D-093: `/metrics` exists only when `admin.metrics` enables it. Absent
    // rather than a 503, because a switched-off endpoint is configuration, not
    // a fault — a scraper pointed at it should read 404 and stop.
    let metrics_enabled = state.engine.config.admin.metrics().enabled;
    let router = Router::new()
        // -- open ------------------------------------------------------
        .route("/health", get(health))
        // The house probe path. [`crate::healthcheck::check_subcommand`] — what
        // `HEALTHCHECK CMD ["/app/server", "healthcheck"]` invokes — issues
        // `GET /healthcheck`, whereas §9.2 names `/health`. Serving both is
        // cheaper than diverging from either, and the two are not redundant:
        // this one is liveness-only by default, so a database outage does not
        // make Docker restart-loop a container that a restart cannot fix.
        .route("/healthcheck", get(healthcheck))
        // -- §9.2 read -------------------------------------------------
        .route("/ramps", get(ramps))
        .route("/ramps/{ramp}", get(ramp_by_name))
        .route("/ramps/{ramp}/routes", get(routes))
        .route("/ramps/{ramp}/routes/{name}", get(route_by_name))
        .route("/quota", get(quota_detail))
        .route("/ramp-groups", get(ramp_groups))
        .route("/ramp-groups/{name}", get(ramp_group_by_name))
        // -- §9.3 write ------------------------------------------------
        .route("/ramps/{ramp}/routes/{name}/pause", post(mutate::pause))
        .route("/ramps/{ramp}/routes/{name}/resume", post(mutate::resume))
        .route(
            "/ramps/{ramp}/routes/{name}/graduate",
            post(mutate::graduate),
        )
        .route(
            "/ramps/{ramp}/routes/{name}/allowance",
            post(mutate::allowance),
        )
        .route("/quota/reset", post(mutate::reset))
        // -- D-119: the configuration file and its reload --------------
        .route(
            "/config",
            get(config_api::get_config)
                .put(config_write::put)
                .patch(config_write::patch),
        )
        .route("/config/validate", post(config_write::validate))
        .route(
            "/config/restore-previous",
            post(config_write::restore_previous),
        )
        .route("/reload", post(config_api::reload))
        // -- D-099: the pre-ramp paths, gone rather than aliased ---------
        .route("/routes", any(gone))
        .route("/routes/{*rest}", any(gone))
        // -- §9.4 ------------------------------------------------------
        .route("/dryrun", post(dryrun::dryrun));
    let router = if metrics_enabled {
        router.route("/metrics", get(metrics_endpoint))
    } else {
        router
    };
    router
        .layer(axum::middleware::from_fn(request_span))
        .with_state(state)
}

/// §9.6 (D-111) — one span per admin request, so a mutation's audit line and
/// any auth refusal arrive attached to the request that caused them.
///
/// The route **template** (`/ramps/{ramp}/routes/{name}/pause`), never the raw
/// path, and nothing from the headers: the bearer token is in one. The probe
/// and scrape paths get no span — a load balancer's health check every few
/// seconds is not an event of significance, and would bury the ones that are.
async fn request_span(
    matched: Option<axum::extract::MatchedPath>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let route = matched.as_ref().map_or("unmatched", |m| m.as_str());
    if matches!(route, "/health" | "/healthcheck" | "/metrics") {
        return next.run(req).await;
    }
    let span = tracing::info_span!(
        "admin.request",
        otel.name = format!("{} {route}", req.method()),
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.request.method = %req.method(),
        http.route = route,
        http.response.status_code = tracing::field::Empty,
    );
    let resp = tracing::Instrument::instrument(next.run(req), span.clone()).await;
    let status = resp.status().as_u16();
    span.record("http.response.status_code", status);
    if status >= 500 {
        span.record("otel.status_code", "ERROR");
    }
    resp
}

// ---------------------------------------------------------------------------
// §9.2 health
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub struct DepsQuery {
    deps: Option<String>,
}

/// §9.2: "GET /health — liveness; includes database reachability."
///
/// Returns 503 when the database is unreachable. With `fail_closed: true` (§7.5)
/// that state means every message is being answered `451`, so the instance is not
/// usefully serving and a load balancer should be told so.
async fn health(State(state): State<AdminState>) -> (StatusCode, Json<serde_json::Value>) {
    report(&state, true).await
}

/// The house liveness probe.
///
/// Liveness only by default, and dependency-aware with `?deps=true`. The
/// distinction matters because this is the path Docker's `HEALTHCHECK` drives,
/// and Docker reacts to an unhealthy container by restarting it. A database
/// outage is not something a restart fixes, so making it fail here would turn a
/// dependency blip into a restart loop on top of an outage. Operators and load
/// balancers get the full picture from `/health`.
async fn healthcheck(
    State(state): State<AdminState>,
    Query(q): Query<DepsQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    let check_deps = matches!(q.deps.as_deref(), Some("true") | Some("1"));
    report(&state, check_deps).await
}

async fn report(state: &AdminState, check_db: bool) -> (StatusCode, Json<serde_json::Value>) {
    if !check_db {
        return (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
            })),
        );
    }

    let db_ok = state.store().is_available().await;
    let status = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status,
        Json(json!({
            "status": if db_ok { "ok" } else { "degraded" },
            "database": if db_ok { "up" } else { "down" },
            "fail_closed": state.config().database.fail_closed,
            "backend": crate::db::BACKEND,
            "version": env!("CARGO_PKG_VERSION"),
        })),
    )
}

// ---------------------------------------------------------------------------
// §9.1 metrics
// ---------------------------------------------------------------------------

/// §9.1 — Prometheus exposition.
///
/// Refreshes the §7 quota gauges from storage before rendering. Without that
/// they would only ever be set by a message that relayed, so a route that has
/// sent nothing today would export *yesterday's* numbers under a label set that
/// claims to describe today — the same trap D-026 sets for the read API, in the
/// place an operator is least likely to check. Reading it here also means
/// `/metrics` and `/routes` are computed from one projection and cannot
/// disagree.
///
/// A storage failure logs and renders anyway: a metrics endpoint that fails
/// during an outage takes away the instrument at the moment it is wanted.
async fn metrics_endpoint(State(state): State<AdminState>) -> Response {
    // §8.3's gauges are read here for the same reason and by the same rule
    // (D-056), and one extra: writing them from the relay would put a metric
    // update on the latency path of every message to say something a scrape can
    // read straight off the pool. A route nothing has sent through publishes
    // `0`, which is the answer — not silence.
    if let Err(e) = refresh_gauges(&state).await {
        tracing::warn!(error = %e, "could not refresh quota gauges for /metrics");
    }

    match &state.metrics {
        Some(handle) => {
            handle.run_upkeep();
            (
                StatusCode::OK,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; version=0.0.4",
                )],
                handle.render(),
            )
                .into_response()
        }
        // Enabled, but no recorder: a test that built the state without one, or
        // a second install in one process. A switched-off endpoint never gets
        // here — the route does not exist (D-093).
        None => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_recorder",
            "no metrics recorder is installed in this process",
        )
        .into_response(),
    }
}

/// Recompute every gauge §9.1 reads at scrape time (D-056, D-075): the pools,
/// the process and runtime, and the quota projection. Called by `/metrics` and,
/// when §9.6's metric export is on, by `main`'s gauge task on the export
/// interval — without which an OTLP-only deployment would export whatever the
/// last relayed message happened to set, which is D-056's bug again (D-111).
///
/// Only the quota half touches storage, and only it can fail; the other two
/// are refreshed whatever it does.
pub async fn refresh_gauges(state: &AdminState) -> Result<(), quota::QuotaError> {
    refresh_pool_gauges(state);
    refresh_runtime_gauges(state);
    refresh_quota_gauges(state).await
}

/// D-075 — the process, the session bound, the §10.4 registry, the Postgres
/// pool and the tokio runtime, read on the scrape like everything else here. No
/// storage, so nothing can fail.
fn refresh_runtime_gauges(state: &AdminState) {
    crate::metrics::process(crate::metrics::ProcessStats::read());

    if let Some(sessions) = &state.sessions {
        let max = state.config().server.max_concurrent_sessions;
        let active = max.saturating_sub(sessions.available_permits());
        crate::metrics::sessions(active, max);
    }

    crate::metrics::reservations_in_flight(state.engine.registry.len());

    if let Some(db) = &state.db {
        let s = db.stats();
        crate::metrics::db_pool(s.in_use, s.idle, s.max);
    }

    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        crate::metrics::tasks_alive(runtime.metrics().num_alive_tasks());
    }
}

/// §9.1 `simmer_pool_connections{route,downstream,state}`, read off the pools
/// themselves — one series per downstream, overrides included (D-112).
///
/// Unlike the quota gauges this needs no storage, so it cannot fail and is not
/// inside the fallible path above.
fn refresh_pool_gauges(state: &AdminState) {
    for target in state.config().all_routes().flat_map(|r| r.targets()) {
        let route = target.route;
        let Some(stats) = state
            .engine
            .pools
            .stats_for(&route.ramp, &route.name, target.group)
        else {
            continue;
        };
        let (ramp, name, ds) = (&route.ramp, &route.name, target.label());
        crate::metrics::pool_connections(ramp, name, ds, "idle", stats.idle as f64);
        crate::metrics::pool_connections(ramp, name, ds, "active", stats.active as f64);
    }
}

async fn refresh_quota_gauges(state: &AdminState) -> Result<(), quota::QuotaError> {
    for ramp in state.config().ramps.iter() {
        refresh_ramp_quota_gauges(state, ramp).await?;
    }
    // D-116: every group's gauges, from the same reads `/ramp-groups` makes.
    let now = Utc::now();
    for group in state.config().ramp_groups.iter() {
        let (position, usage) = ramp_group_state(state, group, now).await?;
        crate::metrics::ramp_group(&group.name, &position, &usage.unwrap_or_default());
    }
    Ok(())
}

/// D-116 — a group's position and its row today (`None` when no row exists).
async fn ramp_group_state(
    state: &AdminState,
    group: &crate::config::RampGroup,
    now: chrono::DateTime<Utc>,
) -> Result<(quota::GroupPosition, Option<quota::Usage>), quota::QuotaError> {
    let store = state.store();
    // `quota::group_position`, split so its row read also says whether today's
    // row exists: an absent row is reported as absent, not as zeros.
    let day_index = quota::day::index(group.started, now);
    let rows = if day_index >= 0 {
        store.group_advance_rows(&group.name, day_index).await?
    } else {
        quota::AdvanceRows::default()
    };
    let position = quota::group_position_from(group, day_index, rows);
    let usage = match rows.today {
        Some(_) => Some(store.group_usage(&group.name, day_index).await?),
        None => None,
    };
    Ok((position, usage))
}

/// §9.2 (D-116) `GET /ramp-groups` — every ramp group, in document order.
async fn ramp_groups(
    State(state): State<AdminState>,
    _actor: Actor,
) -> Result<Json<serde_json::Value>, ApiError> {
    let now = Utc::now();
    let mut out = Vec::new();
    for group in state.config().ramp_groups.iter() {
        let (position, usage) = ramp_group_state(&state, group, now).await?;
        out.push(view::project_ramp_group(group, &position, usage));
    }
    Ok(Json(json!({ "ramp_groups": out })))
}

/// §9.2 (D-116) `GET /ramp-groups/{name}`.
async fn ramp_group_by_name(
    State(state): State<AdminState>,
    Path(name): Path<String>,
    _actor: Actor,
) -> Result<Json<view::RampGroupView>, ApiError> {
    let group = state
        .config()
        .ramp_groups
        .get(&name)
        .ok_or_else(|| ApiError::not_found("ramp group", &name))?;
    let (position, usage) = ramp_group_state(&state, group, Utc::now()).await?;
    Ok(Json(view::project_ramp_group(group, &position, usage)))
}

async fn refresh_ramp_quota_gauges(
    state: &AdminState,
    ramp: &crate::config::Ramp,
) -> Result<(), quota::QuotaError> {
    let now = Utc::now();
    let states = state.store().route_states(&ramp.name).await?;
    let usage = state
        .store()
        .usage_many(&ramp.name, &keys_for(ramp, now))
        .await?;
    let advance = advance_rows_for(state.store().as_ref(), ramp, None, now).await?;

    for route in &ramp.routes {
        let projected = view::project_route(
            ramp,
            route,
            states.get(&route.name).copied().unwrap_or_default(),
            &usage,
            &advance,
            &state.engine.preflight,
            &state.engine.pools,
            now,
        );
        crate::metrics::warmup_day(&route.ramp, &route.name, projected.day_index);
        if let Some(threshold) = route.warmup.as_ref().and_then(|w| w.advance().threshold()) {
            crate::metrics::warmup_advance_threshold(&route.ramp, &route.name, threshold);
        }
        if route.warmup.is_some() {
            let state_of = states.get(&route.name).copied().unwrap_or_default();
            for group in &ramp.domain_groups {
                let position = view::position_for(route, &group.name, state_of, &advance, now);
                crate::metrics::warmup_step(&route.ramp, &route.name, &group.name, &position);
            }
        }
        // §9.3's pause has no other trace on a dashboard. `route_skipped_total`
        // only moves when a message is steered, so a route paused three weeks ago
        // on a chain nothing reaches is invisible — which is exactly the state
        // somebody eventually goes looking for. Not in §9.1's list; see D-056.
        crate::metrics::route_paused(&route.ramp, &route.name, projected.paused);

        for group in &projected.groups {
            let allowance = match projected.status {
                // §7.2 — the route has not begun. Its ceiling today is nothing,
                // and the two available wrong answers are opposites: reporting
                // `None` here would export +Inf, which reads on a dashboard as
                // "unlimited" for a route that cannot send at all.
                // `simmer_warmup_day` is negative alongside this, which is what
                // says *why*.
                view::RouteStatus::NotStarted => 0.0,
                // §3.1's overflow route is "never quota-limited", and +Inf says
                // that in a form a dashboard can plot next to the warming routes
                // (D-024).
                _ => group
                    .allowance_override
                    .or(group.allowance)
                    .map_or(f64::INFINITY, |a| a as f64),
            };
            crate::metrics::quota_allowance(
                &route.ramp,
                &route.name,
                &group.domain_group,
                allowance,
            );
            crate::metrics::quota_committed(
                &route.ramp,
                &route.name,
                &group.domain_group,
                group.committed as f64,
            );
            crate::metrics::quota_reserved(
                &route.ramp,
                &route.name,
                &group.domain_group,
                group.reserved as f64,
            );
            // Absent, not 1, when every message is offered: the series existing
            // is what says a partial ramp is in force (D-091, D-097).
            if let Some(share) = group.partial_ramp_share {
                crate::metrics::partial_ramp_share(
                    &route.ramp,
                    &route.name,
                    &group.domain_group,
                    share,
                );
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// §9.2 read
// ---------------------------------------------------------------------------

/// Every `(route, domain_group, day_index)` the read API is about.
///
/// The day index is per route: a warming route's day begins on its own
/// `warmup.started` anniversary, an overflow route's on UTC midnight (D-024).
fn keys_for(ramp: &crate::config::Ramp, now: chrono::DateTime<Utc>) -> Vec<UsageKey> {
    let mut keys = Vec::with_capacity(ramp.routes.len() * ramp.domain_groups.len());
    for route in &ramp.routes {
        let day_index = quota::day::for_route(route, now);
        for group in &ramp.domain_groups {
            keys.push(UsageKey {
                route: route.name.clone(),
                domain_group: group.name.clone(),
                day_index,
            });
        }
    }
    keys
}

/// D-115 — the rows each threshold-mode warming `(route, domain_group)` decides
/// its step from. Under `auto`, and for an overflow route, nothing is read: the
/// step is the day index.
///
/// One unlocked read per such window. At warm-up scale — a handful of routes
/// times a handful of groups — that is cheaper than the statement it would take
/// to batch it on two backends.
pub(crate) async fn advance_rows_for(
    store: &dyn quota::QuotaStore,
    ramp: &crate::config::Ramp,
    only_route: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<view::AdvanceByRoute, quota::QuotaError> {
    let mut out = view::AdvanceByRoute::new();
    for route in &ramp.routes {
        if only_route.is_some_and(|r| r != route.name) {
            continue;
        }
        let day_index = quota::day::for_route(route, now);
        if !quota::position_reads_rows(route, day_index) {
            continue;
        }
        for group in &ramp.domain_groups {
            let rows = store
                .advance_rows(&ramp.name, &route.name, &group.name, day_index)
                .await?;
            out.insert((route.name.clone(), group.name.clone()), rows);
        }
    }
    Ok(out)
}

/// §9.2 `GET /ramps` — each ramp's name, whether it is `default_ramp`, the
/// listeners with affinity to it, and its routes' names (D-099).
async fn ramps(State(state): State<AdminState>, _actor: Actor) -> Json<serde_json::Value> {
    let cfg = state.config();
    Json(json!({
        "ramps": cfg.ramps.iter().map(|r| ramp_summary(cfg, r)).collect::<Vec<_>>(),
    }))
}

/// §9.2 `GET /ramps/{ramp}`.
async fn ramp_by_name(
    State(state): State<AdminState>,
    Path(ramp): Path<String>,
    _actor: Actor,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cfg = state.config();
    let ramp = ramp_named(cfg, &ramp)?;
    Ok(Json(ramp_summary(cfg, ramp)))
}

fn ramp_summary(cfg: &crate::config::Config, ramp: &crate::config::Ramp) -> serde_json::Value {
    json!({
        "name": ramp.name,
        "default": ramp.name == cfg.default_ramp,
        "listeners": cfg
            .server
            .listeners
            .iter()
            .filter(|l| l.ramp.as_deref() == Some(ramp.name.as_str()))
            .map(|l| l.address.clone())
            .collect::<Vec<_>>(),
        "routes": ramp.routes.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
        // D-116: the group whose shared ceiling this ramp's warming routes
        // count against, or null.
        "ramp_group": ramp.ramp_group.as_ref().map(|g| g.name.clone()),
    })
}

/// The ramp a read path names. Never `default_ramp` by omission (D-099).
fn ramp_named<'a>(
    cfg: &'a crate::config::Config,
    name: &str,
) -> Result<&'a crate::config::Ramp, ApiError> {
    cfg.ramps
        .get(name)
        .ok_or_else(|| ApiError::not_found("ramp", name))
}

/// D-099: `/routes` and everything under it moved to `/ramps/{ramp}/routes`.
/// `410`, not an alias for `default_ramp`: a mutation that silently landed on
/// the wrong ramp is the lie §9 exists to prevent. Behind the token like every
/// other path, and it names every ramp so the caller can pick.
async fn gone(State(state): State<AdminState>, uri: axum::http::Uri, _actor: Actor) -> ApiError {
    let replacement = format!("/ramps/{{ramp}}{}", uri.path());
    let names: Vec<&str> = state
        .config()
        .ramps
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    ApiError::new(
        axum::http::StatusCode::GONE,
        "gone",
        format!(
            "{} moved under /ramps/{{ramp}} when named ramps arrived (D-099). Use {replacement}, \
             where {{ramp}} is one of: {}",
            uri.path(),
            names.join(", ")
        ),
    )
}

/// §9.2 `GET /ramps/{ramp}/routes`.
async fn routes(
    State(state): State<AdminState>,
    Path(ramp): Path<String>,
    _actor: Actor,
) -> Result<Json<view::RoutesView>, ApiError> {
    let cfg = state.config();
    let ramp = ramp_named(cfg, &ramp)?;
    let now = Utc::now();
    let states = state.store().route_states(&ramp.name).await?;
    let usage = state
        .store()
        .usage_many(&ramp.name, &keys_for(ramp, now))
        .await?;
    let advance = advance_rows_for(state.store().as_ref(), ramp, None, now).await?;

    Ok(Json(view::project_routes(
        ramp,
        &states,
        &usage,
        &advance,
        &state.engine.preflight,
        &state.engine.pools,
        now,
    )))
}

/// §9.2 `GET /ramps/{ramp}/routes/{name}`.
async fn route_by_name(
    State(state): State<AdminState>,
    Path((ramp, name)): Path<(String, String)>,
    _actor: Actor,
) -> Result<Json<view::RouteView>, ApiError> {
    let cfg = state.config();
    let ramp = ramp_named(cfg, &ramp)?;
    let route = ramp
        .route(&name)
        .ok_or_else(|| ApiError::not_found("route", &name))?;

    let now = Utc::now();
    let states = state.store().route_states(&ramp.name).await?;
    let day_index = quota::day::for_route(route, now);
    let keys: Vec<UsageKey> = ramp
        .domain_groups
        .iter()
        .map(|g| UsageKey {
            route: name.clone(),
            domain_group: g.name.clone(),
            day_index,
        })
        .collect();
    let usage = state.store().usage_many(&ramp.name, &keys).await?;
    let advance = advance_rows_for(state.store().as_ref(), ramp, Some(&name), now).await?;

    Ok(Json(view::project_route(
        ramp,
        route,
        states.get(&name).copied().unwrap_or_default(),
        &usage,
        &advance,
        &state.engine.preflight,
        &state.engine.pools,
        now,
    )))
}

#[derive(serde::Deserialize)]
pub struct QuotaQuery {
    /// Required once more than one ramp is configured (§9.2, D-099). With one,
    /// there is nothing to choose between.
    ramp: Option<String>,
    route: Option<String>,
    group: Option<String>,
}

/// §9.2 `GET /quota?route=&group=` — "current window detail".
///
/// Both filters are optional and independent, so `?group=google` answers "what
/// is every route doing for Google today", which is the question a deliverability
/// problem actually starts as.
async fn quota_detail(
    State(state): State<AdminState>,
    Query(q): Query<QuotaQuery>,
    _actor: Actor,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cfg = state.config();
    let ramp = match &q.ramp {
        Some(name) => ramp_named(cfg, name)?,
        None if cfg.ramps.len() == 1 => cfg.default_ramp(),
        None => {
            return Err(ApiError::bad_request(
                "ramp is required when more than one ramp is configured (§9.2)",
            ))
        }
    };

    if let Some(route) = &q.route {
        if ramp.route(route).is_none() {
            return Err(ApiError::not_found("route", route));
        }
    }
    if let Some(group) = &q.group {
        if !ramp.domain_groups.iter().any(|g| &g.name == group) {
            return Err(ApiError::not_found("domain group", group));
        }
    }

    let now = Utc::now();
    let states = state.store().route_states(&ramp.name).await?;
    let usage = state
        .store()
        .usage_many(&ramp.name, &keys_for(ramp, now))
        .await?;
    let advance = advance_rows_for(state.store().as_ref(), ramp, None, now).await?;
    let projected = view::project_routes(
        ramp,
        &states,
        &usage,
        &advance,
        &state.engine.preflight,
        &state.engine.pools,
        now,
    );

    let windows: Vec<serde_json::Value> = projected
        .routes
        .into_iter()
        .filter(|r| q.route.as_ref().is_none_or(|name| &r.name == name))
        .flat_map(|r| {
            let route_name = r.name.clone();
            let status = r.status;
            let day_index = r.day_index;
            let day_started_at = r.day_started_at;
            let day_ends_at = r.day_ends_at;
            r.groups
                .into_iter()
                .filter(|g| q.group.as_ref().is_none_or(|name| &g.domain_group == name))
                .map(move |g| {
                    let mut value = serde_json::to_value(&g).unwrap_or(serde_json::Value::Null);
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("route".into(), json!(route_name));
                        obj.insert("status".into(), json!(status));
                        obj.insert("day_index".into(), json!(day_index));
                        obj.insert("day_started_at".into(), json!(day_started_at));
                        // §9.3: an allowance override "expires at the next day
                        // boundary". This is that instant, so the answer to "when
                        // does my override lapse" is in the same document as the
                        // override.
                        obj.insert("day_ends_at".into(), json!(day_ends_at));
                    }
                    value
                })
                .collect::<Vec<_>>()
        })
        .collect();

    Ok(Json(json!({
        "generated_at": now,
        "ramp": ramp.name,
        "windows": windows,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn config(yaml: &str) -> Config {
        crate::config::from_str(yaml, "test").expect("fixture is valid")
    }

    const CFG: &str = r#"
server:
  listeners:
    - address: "127.0.0.1:25"
  hostname: simmer.test
  max_message_bytes: 1024
  max_recipients: 1
  max_concurrent_sessions: 4
  allowed_cidrs: ["10.0.0.0/8"]
  timeouts: { command: 30s, data: 300s, session: 600s }
  auth: { allow_insecure_auth: true }
database: { url: "postgres://u:p@localhost/simmer", connect_timeout: 5s }
admin: { listen: "127.0.0.1:8080", auth_token: "0123456789abcdef" }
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
      host: w.example
      port: 587
      pool: { max_connections: 1, idle_ttl: 60s, max_messages_per_connection: 10 }
    identity: { envelope_from: "b@newbrand.com" }
    warmup:
      started: "2026-08-01T09:00:00Z"
      schedule: { default: [50, 100, 200] }
  - name: overflow
    overflow: true
    downstream:
      host: o.example
      port: 587
      pool: { max_connections: 1, idle_ttl: 60s, max_messages_per_connection: 10 }
    identity: { envelope_from: "b@established.com" }
"#;

    #[test]
    fn the_read_key_set_is_every_route_times_every_group() {
        let cfg = config(CFG);
        let now: chrono::DateTime<Utc> = "2026-08-03T15:00:00Z".parse().unwrap();
        let keys = keys_for(cfg.default_ramp(), now);
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn each_route_is_keyed_on_its_own_day_index() {
        // The trap this catches: asking for every route at one day index. The
        // warming route started at 09:00 on the 1st and the overflow route
        // buckets on UTC midnight (D-024), so on this instant they are on
        // different day numbers and a single index would read one of them from
        // the wrong row.
        let cfg = config(CFG);
        let now: chrono::DateTime<Utc> = "2026-08-03T15:00:00Z".parse().unwrap();
        let keys = keys_for(cfg.default_ramp(), now);

        let warming = keys.iter().find(|k| k.route == "warming").unwrap();
        let overflow = keys.iter().find(|k| k.route == "overflow").unwrap();
        assert_eq!(warming.day_index, 2);
        assert_eq!(overflow.day_index, 20668);
        assert_ne!(warming.day_index, overflow.day_index);
    }
}
