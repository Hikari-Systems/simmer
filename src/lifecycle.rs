//! The process and its generations: startup, §10.4's shutdown, and D-119's
//! in-process reload.
//!
//! A **generation** is everything one configuration builds: the database pool
//! and its migrations, the engine (pools, rewriters, preflight, grouping,
//! capture), every listener — SMTP, admin and link proxy — and every task.
//! [`Generation::drain`] is §10.4's shutdown, unchanged; [`Generation::start`]
//! is what `main.rs` used to do between installing the recorder and waiting for
//! a signal.
//!
//! The **process** is what outlives a reload: the tracing subscriber, the
//! telemetry exporters and the metrics recorder (each global, each installed
//! once — see [`crate::config::reload`]), the signal handlers, and the
//! [`ReloadControl`] that records what each reload did.
//!
//! ## What a reload is, and what it must never become
//!
//! A reload is a restart that does not exit. The candidate is validated first —
//! the whole of §4.2 through [`config::from_str`], so §6.6's stability probe and
//! D-069 run exactly as at startup — and a candidate that fails is refused while
//! the running generation carries on. One that passes drains the running
//! generation completely (every port closes, the admin port included) and only
//! then is the next one built.
//!
//! **Nothing is swapped under a live transaction.** A session runs to its end
//! on the generation that accepted it, or is ended by §10.4's hard stop, before
//! the next generation exists. That is what keeps §1.1 true across a reload by
//! construction: no message can be routed by one configuration and rewritten by
//! another. A "faster" reload that kept listeners open, or shared an engine
//! between generations, would give that up — see D-119.
//!
//! If the next generation cannot start — a port that will not bind, a capture
//! directory that has gone — the previous configuration is started again and the
//! reload is recorded as `failed_rolled_back`. Only the first start is allowed to
//! fail the process: a reload never leaves it serving nothing.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::PrometheusHandle;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::config::archive::Archive;
use crate::config::{self, Config, LoadError};
use crate::{admin, db, quota, relay, smtp};

/// §10.4 — "allow in-flight sessions to complete up to a grace period (default
/// 30s)". Not in the §4.1 schema, so not configurable.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// D-085 — how long to wait for the capture writer to flush after every session
/// has ended. A backstop against a task wedged on a hung filesystem, not a
/// tuning knob; not in the §4.1 schema, like [`SHUTDOWN_GRACE`].
pub const CAPTURE_FLUSH_GRACE: Duration = Duration::from_secs(5);

/// D-076 — how often the metrics exporter's buffered samples are drained. The
/// exporter's own `install()` default.
const METRICS_UPKEEP: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// a configuration as read from disk
// ---------------------------------------------------------------------------

/// A configuration file as it was read: the text, its hash, and what it parsed
/// to. The text is kept because D-119's comparisons and reports are about the
/// *document* — `${VAR}` references and all — and never about resolved values.
#[derive(Clone)]
pub struct Loaded {
    pub config: Arc<Config>,
    pub text: Arc<str>,
    /// Lowercase hex SHA-256 of the file's bytes.
    pub sha256: String,
}

impl Loaded {
    /// Read and fully validate a configuration file — §4.2, all of it.
    pub fn from_file(path: &Path) -> Result<Loaded, LoadError> {
        let display = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|source| LoadError::Read {
            path: display.clone(),
            source,
        })?;
        Loaded::from_text(text, &display)
    }

    pub fn from_text(text: String, origin: &str) -> Result<Loaded, LoadError> {
        let config = config::from_str(&text, origin)?;
        Ok(Loaded {
            config: Arc::new(config),
            sha256: sha256_hex(text.as_bytes()),
            text: Arc::from(text),
        })
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A load failure as the list of things to fix, one line each — the form a
/// reload outcome reports and an HTTP response will carry.
pub fn violations(e: &LoadError) -> Vec<String> {
    match e {
        LoadError::Invalid(list) => list.0.iter().map(ToString::to_string).collect(),
        LoadError::Unresolved(missing) => missing
            .iter()
            .map(|m| format!("{}: references ${{{}}}, which is not set", m.path, m.var))
            .collect(),
        other => vec![other.to_string()],
    }
}

// ---------------------------------------------------------------------------
// reload state and control
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Running,
    Draining,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Draining => "draining",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The new configuration is running.
    Applied,
    /// The file failed validation; nothing restarted.
    Rejected,
    /// The file was valid but its generation would not start; the previous
    /// configuration is running again.
    FailedRolledBack,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Applied => "applied",
            Outcome::Rejected => "rejected",
            Outcome::FailedRolledBack => "failed_rolled_back",
        }
    }
}

/// What the last reload request came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReloadOutcome {
    /// The generation it produced — the new one when applied, the restarted
    /// previous one when rolled back, `None` when rejected.
    pub generation: Option<u64>,
    pub requested_by: String,
    pub requested_at: DateTime<Utc>,
    pub outcome: Outcome,
    pub error: Option<String>,
    pub violations: Vec<String>,
    pub drain_ms: Option<u64>,
    pub process_restart_required: Vec<String>,
}

/// Where each listener of the running generation is bound. Not part of any
/// response a client sees — the configuration already says where — but a test
/// binding port 0 has no other way to find out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addrs {
    pub smtp: Vec<SocketAddr>,
    /// `None` when `admin.listen` is not set (D-120).
    pub admin: Option<SocketAddr>,
    pub link_proxy: Option<SocketAddr>,
}

/// The reload state as the control plane reports it.
#[derive(Debug, Clone, Serialize)]
pub struct ReloadState {
    pub state: Phase,
    /// 1 for the configuration the process started with; +1 per generation.
    pub generation: u64,
    pub loaded_at: Option<DateTime<Utc>>,
    pub loaded_sha256: Option<String>,
    /// The last reload request and what came of it. `None` until there is one.
    pub reload: Option<ReloadOutcome>,
    #[serde(skip)]
    pub addrs: Option<Addrs>,
}

/// A reload that has been accepted: the candidate is valid and the running
/// generation is about to drain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Accepted {
    pub generation: u64,
    pub file_sha256: String,
    /// Where the admin API will answer once the new generation is up; `None`
    /// if it will have no admin port (D-120).
    pub admin_listen: Option<String>,
    pub process_restart_required: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Another reload is in progress, or the process is stopping.
    Busy(Phase),
    /// The file failed §4.2.
    Invalid(Vec<String>),
    /// D-122 — the running configuration, which the reload would replace, could
    /// not be archived. Nothing was replaced.
    BackupFailed(String),
}

/// A request to the generation loop.
pub enum Request {
    Reload {
        candidate: Loaded,
        requested_by: String,
        requested_at: DateTime<Utc>,
        process_restart_required: Vec<String>,
    },
    Stop,
}

/// The process's handle on reloading: shared by the SIGHUP task, the admin API
/// of every generation, and the loop.
#[derive(Clone)]
pub struct ReloadControl {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    tx: mpsc::Sender<Request>,
    state: Mutex<Shared>,
}

struct Shared {
    public: ReloadState,
    /// The text of the running configuration, for process-scope comparison,
    /// and what a reload archives before replacing it (D-122).
    running_text: Option<Arc<str>>,
    /// D-122 — where the running generation's configuration says replaced
    /// versions go.
    archive: Option<Archive>,
    /// A request has been accepted and the loop has not finished acting on it.
    pending: bool,
}

/// The loop's end of [`ReloadControl`].
pub struct Requests(mpsc::Receiver<Request>);

impl ReloadControl {
    pub fn new(path: impl Into<PathBuf>) -> (ReloadControl, Requests) {
        let (tx, rx) = mpsc::channel(1);
        let control = ReloadControl {
            inner: Arc::new(Inner {
                path: path.into(),
                tx,
                state: Mutex::new(Shared {
                    public: ReloadState {
                        state: Phase::Starting,
                        generation: 0,
                        loaded_at: None,
                        loaded_sha256: None,
                        reload: None,
                        addrs: None,
                    },
                    running_text: None,
                    archive: None,
                    pending: false,
                }),
            }),
        };
        (control, Requests(rx))
    }

    /// The configuration file every reload reads.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn snapshot(&self) -> ReloadState {
        self.lock().public.clone()
    }

    /// The text of the configuration the running generation was built from —
    /// what a candidate's warnings and process-scope changes are measured
    /// against, which may differ from the file if it was edited since.
    pub fn running_text(&self) -> Option<Arc<str>> {
        self.lock().running_text.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        // A panic while holding this lock leaves plain data behind; the state is
        // still the best answer available, so a poisoned lock is not fatal.
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reload from the file as it is now — the one path for SIGHUP and for the
    /// admin API. Validates **before** accepting: a refused candidate leaves the
    /// running generation untouched and is recorded as `rejected`.
    pub fn request(&self, requested_by: &str) -> Result<Accepted, Refused> {
        let requested_at = Utc::now();
        let mut shared = self.lock();
        if shared.pending || shared.public.state != Phase::Running {
            return Err(Refused::Busy(shared.public.state));
        }

        let candidate = match Loaded::from_file(&self.inner.path) {
            Ok(c) => c,
            Err(e) => {
                let list = violations(&e);
                // D-121 — a refused reload is an event too: nothing restarted, so
                // nothing changed, and the hash says which file was refused.
                let candidate_sha = std::fs::read(&self.inner.path)
                    .map(|b| sha256_hex(&b))
                    .unwrap_or_default();
                crate::metrics::config_reload(Outcome::Rejected.as_str(), false);
                let span = tracing::info_span!(
                    "simmer.config.reload",
                    config.reload.outcome = Outcome::Rejected.as_str(),
                    config.reload.requested_by = requested_by,
                    config.candidate_sha256 = %candidate_sha,
                    config.generation = shared.public.generation,
                    config.sha256 = shared.public.loaded_sha256.as_deref().unwrap_or(""),
                    config.changed = false,
                );
                let _entered = span.enter();
                warn!(
                    event = "simmer.config.reload",
                    config.reload.outcome = Outcome::Rejected.as_str(),
                    config.reload.requested_by = requested_by,
                    config.reload.violations = list.len(),
                    config.candidate_sha256 = %candidate_sha,
                    config.generation = shared.public.generation,
                    config.sha256 = shared.public.loaded_sha256.as_deref().unwrap_or(""),
                    config.changed = false,
                    "reload refused: the configuration file is invalid (D-119)"
                );
                shared.public.reload = Some(ReloadOutcome {
                    generation: None,
                    requested_by: requested_by.to_string(),
                    requested_at,
                    outcome: Outcome::Rejected,
                    error: None,
                    violations: list.clone(),
                    drain_ms: None,
                    process_restart_required: Vec::new(),
                });
                return Err(Refused::Invalid(list));
            }
        };

        let process_restart_required = shared
            .running_text
            .as_deref()
            .map(|old| config::reload::process_scope_changes(old, &candidate.text))
            .unwrap_or_default();
        // D-122 — the running configuration is about to be replaced, so it is
        // archived first, and a version that cannot be archived is not replaced.
        // A write that preceded this reload has usually archived the same text
        // already, and the archive does not record it twice.
        if let (Some(text), Some(archive)) = (shared.running_text.clone(), shared.archive.clone()) {
            match archive.record(&text, requested_at) {
                Ok(recorded) => info!(
                    archived = %recorded.path().display(),
                    requested_by,
                    "running configuration archived before reload (D-122)"
                ),
                Err(e) => {
                    let message = format!(
                        "the running configuration could not be archived in {}: {e}; nothing \
                         was reloaded (D-122)",
                        archive.dir().display()
                    );
                    error!(requested_by, archive = %archive.dir().display(), error = %e, "reload refused: {message}");
                    crate::metrics::config_reload(Outcome::Rejected.as_str(), false);
                    shared.public.reload = Some(ReloadOutcome {
                        generation: None,
                        requested_by: requested_by.to_string(),
                        requested_at,
                        outcome: Outcome::Rejected,
                        error: Some(message.clone()),
                        violations: Vec::new(),
                        drain_ms: None,
                        process_restart_required: Vec::new(),
                    });
                    return Err(Refused::BackupFailed(message));
                }
            }
        }

        let accepted = Accepted {
            generation: shared.public.generation + 1,
            file_sha256: candidate.sha256.clone(),
            admin_listen: candidate.config.admin.listen.clone(),
            process_restart_required: process_restart_required.clone(),
        };

        // Capacity 1 and `pending` guarded by the same lock: the slot is free.
        if self
            .inner
            .tx
            .try_send(Request::Reload {
                candidate,
                requested_by: requested_by.to_string(),
                requested_at,
                process_restart_required,
            })
            .is_err()
        {
            return Err(Refused::Busy(shared.public.state));
        }
        shared.pending = true;
        Ok(accepted)
    }

    /// Ask the loop to drain and return, as SIGTERM does. For tests and for an
    /// embedding that has no signals.
    pub async fn stop(&self) {
        let _ = self.inner.tx.send(Request::Stop).await;
    }

    fn set_phase(&self, phase: Phase) {
        self.lock().public.state = phase;
    }

    fn started(
        &self,
        generation: u64,
        loaded: &Loaded,
        addrs: Addrs,
        outcome: Option<ReloadOutcome>,
    ) {
        let mut shared = self.lock();
        shared.public.state = Phase::Running;
        shared.public.generation = generation;
        shared.public.loaded_at = Some(Utc::now());
        shared.public.loaded_sha256 = Some(loaded.sha256.clone());
        shared.public.addrs = Some(addrs);
        if outcome.is_some() {
            shared.public.reload = outcome;
        }
        shared.running_text = Some(Arc::clone(&loaded.text));
        let archive = Archive::for_config(&self.inner.path, &loaded.config.admin);
        // D-122 — said at start, so a refused change is not how an operator
        // finds out that the archive cannot be written.
        if let Err(e) = archive.probe() {
            warn!(
                archive = %archive.dir().display(),
                error = %e,
                "the configuration archive cannot be written: every reload and API write \
                 will be refused until it can. Set admin.config_archive_dir to a writable \
                 directory (D-122)"
            );
        }
        shared.archive = Some(archive);
        shared.pending = false;
    }
}

// ---------------------------------------------------------------------------
// the process
// ---------------------------------------------------------------------------

/// How a generation opens its storage. `db::open` in the binary; tests supply a
/// store that needs no database.
pub type OpenStore = Arc<
    dyn Fn(config::Database) -> Pin<Box<dyn Future<Output = anyhow::Result<db::Backend>> + Send>>
        + Send
        + Sync,
>;

/// The real one: the build's backend, migrations applied (§11, D-084).
pub fn open_database() -> OpenStore {
    Arc::new(|cfg: config::Database| Box::pin(async move { db::open(&cfg).await }))
}

/// What outlives every generation.
pub struct Process {
    pub control: ReloadControl,
    /// The Prometheus recorder's handle, installed once by `main` (D-093).
    pub metrics: Option<PrometheusHandle>,
    /// D-111 — the OTLP gauge interval, when the export is on.
    pub gauge_interval: Option<Duration>,
    pub open_store: OpenStore,
    /// D-120 — where the heartbeat the container's health probe reads is
    /// written. `None` writes none.
    pub health_file: Option<std::path::PathBuf>,
}

/// Run generations until a stop. `first` is the configuration the process
/// started with; a failure to start it is returned, as before D-119. After that,
/// a reload's failure to start rolls back and never returns an error unless the
/// rollback itself cannot start.
pub async fn run(process: Process, mut requests: Requests, first: Loaded) -> anyhow::Result<()> {
    let hup = tokio::spawn(sighup(process.control.clone()));
    let beat = process
        .health_file
        .clone()
        .map(|path| tokio::spawn(heartbeat(process.control.clone(), path)));

    let mut current = first;
    let mut previous_good: Option<Loaded> = None;
    let mut number: u64 = 1;
    let mut outcome: Option<ReloadOutcome> = None;
    // The hash of the file the running generation came from (D-121), and
    // whether the generation being started is a rollback.
    let mut running_sha: Option<String> = None;
    let mut rolled_back = false;

    let result = loop {
        process.control.set_phase(Phase::Starting);
        let generation = match Generation::start(&process, &current.config).await {
            Ok(g) => g,
            Err(e) => match previous_good.take() {
                Some(previous) => {
                    error!(
                        error = %format!("{e:#}"),
                        generation = number,
                        "the reloaded configuration could not start; starting the previous one again (D-119)"
                    );
                    if let Some(o) = outcome.as_mut() {
                        o.outcome = Outcome::FailedRolledBack;
                        o.error = Some(format!("{e:#}"));
                    }
                    current = previous;
                    rolled_back = true;
                    continue;
                }
                None => break Err(e),
            },
        };

        // D-121 — what is running, as an OTel event and a gauge: the file's hash
        // and the generation, never its contents. `config.changed` compares the
        // hash with the generation before, so a reload of an unchanged file, or a
        // rollback, says so.
        let previous_sha = running_sha.replace(current.sha256.clone());
        let changed = previous_sha.as_deref().is_some_and(|p| p != current.sha256);
        crate::metrics::config_generation(number);
        // D-121 — the same facts as a span, so a trace backend (Jaeger) shows
        // every load and reload; the events below sit inside it as span events.
        let loaded_span = tracing::info_span!(
            "simmer.config.loaded",
            config.source = if previous_sha.is_none() { "startup" } else if rolled_back { "rollback" } else { "reload" },
            config.generation = number,
            config.sha256 = %current.sha256,
            config.previous_sha256 = previous_sha.as_deref().unwrap_or(""),
            config.changed = changed,
        );
        let entered = loaded_span.enter();
        match &previous_sha {
            None => info!(
                event = "simmer.config.loaded",
                config.source = "startup",
                config.generation = number,
                config.sha256 = %current.sha256,
                config.path = %process.control.path().display(),
                "configuration loaded"
            ),
            Some(previous) => info!(
                event = "simmer.config.loaded",
                config.source = if rolled_back { "rollback" } else { "reload" },
                config.generation = number,
                config.sha256 = %current.sha256,
                config.previous_sha256 = %previous,
                config.changed = changed,
                config.path = %process.control.path().display(),
                "configuration loaded"
            ),
        }
        drop(entered);
        if let Some(o) = outcome.as_mut() {
            o.generation = Some(number);
            let reload_span = tracing::info_span!(
                "simmer.config.reload",
                config.reload.outcome = o.outcome.as_str(),
                config.reload.requested_by = %o.requested_by,
                config.reload.drain_ms = o.drain_ms,
                config.generation = number,
                config.sha256 = %current.sha256,
                config.previous_sha256 = previous_sha.as_deref().unwrap_or(""),
                config.changed = changed,
            );
            let _entered = reload_span.enter();
            crate::metrics::config_reload(o.outcome.as_str(), changed);
            info!(
                event = "simmer.config.reload",
                config.reload.outcome = o.outcome.as_str(),
                config.reload.requested_by = %o.requested_by,
                config.reload.drain_ms = o.drain_ms,
                config.reload.error = o.error.as_deref().unwrap_or(""),
                config.reload.process_restart_required = %o.process_restart_required.join(","),
                config.generation = number,
                config.sha256 = %current.sha256,
                config.previous_sha256 = previous_sha.as_deref().unwrap_or(""),
                config.changed = changed,
                "reload complete (D-119)"
            );
            for section in &o.process_restart_required {
                warn!(
                    section = %section,
                    "this section changed but is fixed for the life of the process; restart the process to apply it (D-119)"
                );
            }
        }
        rolled_back = false;
        // D-119 — §4.2 accepts a literal secret, so startup and reload do too;
        // the admin API will not serve or accept such a file, and says why.
        if let Ok(paths) = config::secrets::literal_secrets(&current.text) {
            for path in paths {
                warn!(
                    path = %path,
                    "a likely secret holds a literal value rather than a ${{VAR}} reference; GET /config will refuse to serve this file (D-119)"
                );
            }
        }
        process
            .control
            .started(number, &current, generation.addrs.clone(), outcome.take());

        match wait(&mut requests).await {
            Event::Stop => {
                process.control.set_phase(Phase::Draining);
                generation.drain().await;
                break Ok(());
            }
            Event::Reload {
                candidate,
                requested_by,
                requested_at,
                process_restart_required,
            } => {
                info!(
                    requested_by = %requested_by,
                    from = number,
                    sha256 = %candidate.sha256,
                    "reload accepted: draining every listener (D-119)"
                );
                process.control.set_phase(Phase::Draining);
                let began = Instant::now();
                generation.drain().await;
                outcome = Some(ReloadOutcome {
                    generation: None,
                    requested_by,
                    requested_at,
                    outcome: Outcome::Applied,
                    error: None,
                    violations: Vec::new(),
                    drain_ms: Some(u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX)),
                    process_restart_required,
                });
                previous_good = Some(std::mem::replace(&mut current, candidate));
                number += 1;
            }
        }
    };

    hup.abort();
    if let Some(beat) = beat {
        beat.abort();
        let _ = beat.await;
        // A stopped process is not healthy. Removed so that the probe says so at
        // once, rather than after the file goes stale.
        if let Some(path) = &process.health_file {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

/// D-120 — the heartbeat the container's health probe reads. Process scope, so
/// it beats through a reload: the probe sees `draining`/`starting` and stays
/// healthy, and a reload that never finishes still shows, as a state held too
/// long ([`crate::healthcheck::judge`]).
async fn heartbeat(control: ReloadControl, path: std::path::PathBuf) {
    use crate::healthcheck::{unix_now, write_beat, Beat, BEAT_EVERY};

    let pid = std::process::id();
    let mut held: Option<(Phase, u64)> = None;
    let mut warned = false;
    let mut every = tokio::time::interval(BEAT_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let snapshot = control.snapshot();
        let now = unix_now();
        let since = match held {
            Some((phase, since)) if phase == snapshot.state => since,
            _ => now,
        };
        held = Some((snapshot.state, since));
        let beat = Beat {
            state: snapshot.state.as_str().to_string(),
            generation: snapshot.generation,
            at: now,
            since,
            pid,
        };
        let target = path.clone();
        match tokio::task::spawn_blocking(move || write_beat(&target, &beat)).await {
            Ok(Ok(())) => warned = false,
            Ok(Err(e)) if !warned => {
                warned = true;
                warn!(
                    path = %path.display(),
                    error = %e,
                    "cannot write the heartbeat file; the container's health probe will fail. \
                     Set {} to a writable path (D-120)",
                    crate::healthcheck::HEALTH_FILE_ENV
                );
            }
            _ => {}
        }
    }
}

enum Event {
    Stop,
    Reload {
        candidate: Loaded,
        requested_by: String,
        requested_at: DateTime<Utc>,
        process_restart_required: Vec<String>,
    },
}

async fn wait(requests: &mut Requests) -> Event {
    tokio::select! {
        () = shutdown_signal() => Event::Stop,
        r = requests.0.recv() => match r {
            Some(Request::Reload { candidate, requested_by, requested_at, process_restart_required }) => {
                Event::Reload { candidate, requested_by, requested_at, process_restart_required }
            }
            Some(Request::Stop) | None => Event::Stop,
        },
    }
}

/// SIGTERM or SIGINT. Never resolves if neither handler can be installed, which
/// leaves the process stoppable only by SIGKILL — logged, as before.
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            error!("cannot listen for SIGTERM: {e}");
            return std::future::pending().await;
        }
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("SIGINT received, shutting down"),
        _ = term.recv() => info!("SIGTERM received, shutting down"),
    }
}

/// SIGHUP is a reload from the file, through the same [`ReloadControl::request`]
/// the admin API calls. There is nobody to answer, so a refusal is logged.
async fn sighup(control: ReloadControl) {
    use tokio::signal::unix::{signal, SignalKind};

    let mut hup = match signal(SignalKind::hangup()) {
        Ok(s) => s,
        Err(e) => {
            warn!("cannot listen for SIGHUP; reload only through the admin API: {e}");
            return;
        }
    };
    while hup.recv().await.is_some() {
        info!("SIGHUP received, reloading the configuration");
        match control.request("SIGHUP") {
            Ok(a) => info!(generation = a.generation, sha256 = %a.file_sha256, "reload initiated"),
            Err(Refused::Busy(phase)) => {
                warn!(?phase, "a reload is already in progress; SIGHUP ignored")
            }
            Err(Refused::Invalid(list)) => {
                for v in &list {
                    error!(violation = %v, "the configuration file is invalid; nothing was reloaded");
                }
            }
            Err(Refused::BackupFailed(message)) => {
                error!("SIGHUP reload refused: {message}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// a generation
// ---------------------------------------------------------------------------

/// Everything one configuration builds, and what it takes to stop it.
pub struct Generation {
    config: Arc<Config>,
    pub addrs: Addrs,
    engine: relay::Engine,
    pools: Arc<crate::downstream::Pool>,
    sessions: Arc<tokio::sync::Semaphore>,
    stop_accepting: smtp::Shutdown,
    hard_stop: smtp::Shutdown,
    smtp_task: JoinHandle<smtp::Sessions>,
    link_proxy_task: Option<JoinHandle<()>>,
    /// Every other task: sweepers, preflight, upkeep, gauges, admin. Each stops
    /// on `stop_accepting`.
    tasks: Vec<JoinHandle<()>>,
    capture: Option<crate::capture::Capture>,
    capture_writer: Option<JoinHandle<()>>,
}

fn spawn_unit<F>(f: F) -> JoinHandle<()>
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    tokio::spawn(async move {
        let _ = f.await;
    })
}

impl Generation {
    /// Build and bind everything for `config`. A failure leaves nothing running:
    /// every listener is bound before any task is spawned, so an error drops the
    /// ones already bound, which closes them.
    pub async fn start(process: &Process, config: &Arc<Config>) -> anyhow::Result<Generation> {
        let config = Arc::clone(config);

        if let Some(t) = config.telemetry() {
            info!(
                endpoint = %t.endpoint,
                traces = t.traces,
                metrics = t.metrics,
                logs = t.logs,
                sample_ratio = t.sample_ratio,
                level = %t.level,
                "OTLP telemetry export enabled (§9.6)"
            );
        }

        info!(
            version = env!("CARGO_PKG_VERSION"),
            config = %process.control.path().display(),
            ramps = config.ramps.len(),
            default_ramp = %config.default_ramp,
            listeners = config.server.listeners.len(),
            admin = config.admin.listen.as_deref().unwrap_or("off (D-120)"),
            "starting simmer"
        );
        for ramp in config.ramps.iter() {
            info!(
                ramp = %ramp.name,
                routes = ramp.routes.len(),
                senders = ramp.senders.len(),
                domain_groups = ramp.domain_groups.len(),
                strict_senders = ramp.strict_senders,
                "ramp"
            );
        }

        // Non-fatal conditions worth a human's attention: migration-only headers
        // (§6.6), a future warm-up start (§7.2), recipient templates that force
        // splitting (§6.3), the §14.2 unmatched-sender caveat, and an unset
        // `admin.metrics`, which since v0.7.0 means /metrics is off (D-093).
        for w in config::validate::warnings(&config) {
            warn!(path = %w.path, "{}", w.message);
        }

        // §11: migrations are versioned and applied at startup. Which database is
        // a property of the build, not the config (D-084).
        let backend = (process.open_store)(config.database.clone()).await?;
        info!(backend = db::BACKEND, "migrations applied");

        // D-099 — move pre-ramps state into `default_ramp`, before any listener
        // binds. Migrations have just succeeded, so the database is reachable; a
        // failure here, or a legacy key that already exists under the ramp, stops
        // startup rather than letting the ramp count from zero beside its history.
        let default_ramp = config.default_ramp();
        let adopted = backend
            .store
            .adopt_legacy_rows(&default_ramp.name)
            .await
            .map_err(|e| {
                anyhow::anyhow!("adopting pre-ramps quota state into default_ramp (D-099): {e}")
            })?;
        if adopted.total() > 0 {
            info!(
                ramp = %default_ramp.name,
                quota_usage = adopted.quota_usage,
                quota_reservation = adopted.quota_reservation,
                route_state = adopted.route_state,
                recipient_event = adopted.recipient_event,
                "adopted pre-ramps state into the default ramp (D-099)"
            );
        }
        for route in adopted
            .routes
            .iter()
            .filter(|r| default_ramp.route(r).is_none())
        {
            warn!(
                ramp = %default_ramp.name,
                route = %route,
                "adopted state for a route the default ramp does not configure; it is kept, \
                 and unused unless the route is added back (D-099)"
            );
        }

        // §7.5: an unreachable database is not a startup failure — it means `451`
        // on every message while the listener stays up. Report it and carry on.
        if backend.store.is_available().await {
            info!("database reachable");
        } else {
            warn!(
                fail_closed = config.database.fail_closed,
                "database is not reachable at startup; messages will be answered 451 until it is"
            );
        }

        // §8.2 — built once per generation and shared. Loading the platform root
        // store is a filesystem walk and building a ClientConfig derives key
        // schedules; doing either per message would put both on the latency path.
        let (tls, roots) = crate::downstream::TlsConfigs::load()?;
        if roots == 0 {
            warn!("no platform root certificates loaded; tls: required_verify routes will fail");
        } else {
            info!(roots, "platform root certificates loaded");
        }

        let quota: Arc<dyn quota::QuotaStore> = Arc::clone(&backend.store);

        // §6 — templates compiled once. Infallible here: `config::from_str` has
        // already run §4.2, which compiles every one of them to check §6.6's
        // property.
        let rewriters = crate::rewrite::Rewriters::compile(&config)
            .map_err(|errors| anyhow::anyhow!("rewrite templates failed to compile: {errors:?}"))?;

        // §7.3 — the recipient-hash salt, resolved lazily (§7.5); this is a
        // best-effort warm so the first message does not pay for it.
        let frequency = Arc::new(crate::frequency::Frequency::new());
        if crate::frequency::any_configured(&config) {
            match frequency.keyer(quota.as_ref()).await {
                Ok(_) => info!("recipient-frequency salt loaded"),
                Err(e) => warn!(
                    error = %e,
                    "recipient-frequency salt could not be loaded yet; it will be resolved \
                     on the first message that needs it"
                ),
            }
        }

        // §6.7 — "checks run at startup and on an interval". The startup pass is
        // here, before the listener binds, so that a `strict` route is never
        // selected on the strength of an answer nobody has looked up yet. Every
        // part of it is non-blocking: an empty registry blocks nothing.
        let preflight = Arc::new(crate::preflight::Registry::new());
        let preflight_plans = crate::preflight::plan(&config);
        let mut preflight_resolver = None;
        if preflight_plans.is_empty() {
            info!("no route has a checkable preflight block; DNS preflight not started");
        } else {
            match crate::preflight::resolver::Hickory::from_system() {
                Ok(r) => {
                    let r: Arc<dyn crate::preflight::resolver::TxtResolver> = Arc::new(r);
                    crate::preflight::check_once(&preflight_plans, r.as_ref(), &preflight).await;
                    preflight_resolver = Some(r);
                }
                Err(e) => warn!(
                    error = %e,
                    "DNS resolver unavailable; preflight will not run. Routes are unaffected \
                     — a route with no preflight result is eligible (§6.7)"
                ),
            }
        }

        // §3.2 step 2, D-100 — MX grouping, only when some group asks for it.
        let wants_mx = config
            .ramps
            .iter()
            .any(|r| r.domain_groups.iter().any(|g| !g.mx.is_empty()));
        let groups = if wants_mx {
            match crate::preflight::resolver::Hickory::from_system() {
                Ok(r) => {
                    info!("MX domain grouping enabled (D-100)");
                    crate::routing::domain_group::Grouper::new(Arc::new(r))
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "DNS resolver unavailable; MX domain grouping disabled. Domains not \
                         listed literally in a group go to the catch-all (D-100)"
                    );
                    crate::routing::domain_group::Grouper::literal()
                }
            }
        } else {
            crate::routing::domain_group::Grouper::literal()
        };

        // §8.3 — one pool per downstream, opening nothing yet.
        let pools = Arc::new(crate::downstream::Pool::build(&config));

        // D-085 — the optional debugging capture. A configured capture that
        // cannot start refuses to start: silently writing nothing is worse.
        let (capture, capture_writer) = match &config.capture {
            Some(cfg) => {
                let (handle, task) = crate::capture::Capture::start(cfg)?;
                (Some(handle), Some(task))
            }
            None => (None, None),
        };

        let engine = relay::Engine {
            config: Arc::clone(&config),
            tls: Arc::new(tls),
            pools: Arc::clone(&pools),
            quota: Arc::clone(&quota),
            registry: quota::ReservationRegistry::new(),
            rewriters: Arc::new(rewriters),
            frequency,
            preflight: Arc::clone(&preflight),
            groups: Arc::new(groups),
            capture: capture.clone(),
        };

        // §5.1 — bind before announcing readiness, so a port clash is a startup
        // failure rather than a service that is up but deaf.
        let smtp = smtp::Listener::bind(engine.clone()).await?;
        let sessions = smtp.sessions();
        let mut smtp_addrs = Vec::new();
        for (addr, tls, auth) in smtp.local_addrs()? {
            info!(%addr, tls = tls.as_str(), auth = auth.as_str(), "SMTP listener bound");
            smtp_addrs.push(addr);
        }

        // §5.1 — "log the not-after date", and warn about what would otherwise be
        // discovered from refused handshakes.
        if let Some(cert) = smtp.certificate() {
            info!(
                not_after = cert
                    .not_after
                    .map_or_else(|| "unknown".to_string(), |t| t.to_rfc3339()),
                hostname = %config.server.hostname,
                "TLS certificate loaded"
            );
            for w in smtp::tls::advisories(cert, &config.server.hostname, Utc::now()) {
                warn!("{w}");
            }
        }

        let admin_state = admin::AdminState {
            // The same engine the SMTP listener has. §9.4's dry run is only worth
            // having if what it reports is what would actually happen.
            engine: engine.clone(),
            metrics: process.metrics.clone(),
            sessions: Some(Arc::clone(&sessions)),
            db: Some(Arc::clone(&backend.gauge)),
            reload: Some(process.control.clone()),
        };
        // D-120 — no `admin.listen`, no admin port.
        let admin_listener = match &config.admin.listen {
            Some(listen) => Some(
                tokio::net::TcpListener::bind(listen)
                    .await
                    .map_err(|e| anyhow::anyhow!("binding admin listener {listen}: {e}"))?,
            ),
            None => {
                info!("admin.listen is not set: no admin port (D-120)");
                None
            }
        };
        let admin_addr = match &admin_listener {
            Some(l) => {
                let addr = l.local_addr()?;
                info!(addr = %addr, "admin listener bound");
                Some(addr)
            }
            None => None,
        };

        // D-083 — the optional link proxy, bound with the other listeners.
        let link_proxy = match &config.link_proxy {
            Some(cfg) => {
                let listener =
                    crate::link_proxy::Listener::bind(cfg, (*engine.tls.verifying()).clone())
                        .await?;
                info!(
                    addr = %listener.local_addr()?,
                    upstream = %cfg.upstream,
                    "link proxy listener bound"
                );
                Some(listener)
            }
            None => None,
        };
        let link_proxy_addr = match &link_proxy {
            Some(l) => Some(l.local_addr()?),
            None => None,
        };

        // ---- everything is bound; from here nothing fails --------------------

        // §10.4 is two-phase: `stop_accepting` breaks every accept loop and ends
        // every task, then after the grace period `hard_stop` makes any session
        // still running emit `421`.
        let stop_accepting = smtp::Shutdown::new();
        let hard_stop = smtp::Shutdown::new();

        let smtp_task = tokio::spawn(smtp.serve(stop_accepting.clone(), hard_stop.clone()));
        let link_proxy_task =
            link_proxy.map(|l| tokio::spawn(l.serve(stop_accepting.clone(), hard_stop.clone())));

        let mut tasks = Vec::new();

        // §7.4 — release reservations stranded by a crash mid-send.
        tasks.push(spawn_unit(quota::sweeper::run(
            Arc::clone(&quota),
            stop_accepting.clone(),
        )));

        // §7.3 — evict expired recipient events. Not started when no route
        // declares a constraint: nothing writes them then.
        if let Some(retention) = crate::frequency::retention(&config) {
            tasks.push(spawn_unit(crate::frequency::sweeper::run(
                Arc::clone(&quota),
                retention,
                stop_accepting.clone(),
            )));
        }

        // D-118 — drop an auto partial ramp's members once its route has been
        // idle for `member_retention_days`. Always started.
        tasks.push(spawn_unit(crate::routing::partial_members::run(
            Arc::clone(&quota),
            Arc::clone(&config),
            stop_accepting.clone(),
        )));

        // D-085's retention. Not started when capture is off.
        if let Some(cfg) = config.capture.as_ref() {
            tasks.push(spawn_unit(crate::capture::sweeper::run(
                PathBuf::from(&cfg.directory),
                cfg.retention,
                stop_accepting.clone(),
            )));
        }

        // §6.7's interval. Not started when nothing is checkable, or when the
        // resolver could not be built.
        if let Some(resolver) = preflight_resolver {
            tasks.push(spawn_unit(crate::preflight::run(
                preflight_plans,
                resolver,
                Arc::clone(&preflight),
                stop_accepting.clone(),
            )));
        }

        // D-076 (finding F8) — drain the exporter's buffered histogram samples,
        // which only a scrape did before.
        if let Some(handle) = process.metrics.clone() {
            let stop = stop_accepting.clone();
            tasks.push(tokio::spawn(async move {
                let mut every = tokio::time::interval(METRICS_UPKEEP);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = every.tick() => handle.run_upkeep(),
                    }
                }
            }));
        }

        // D-111 — the scrape-time gauges, recomputed on the export interval when
        // nothing else would.
        if let Some(interval) = process.gauge_interval {
            let state = admin_state.clone();
            let stop = stop_accepting.clone();
            tasks.push(tokio::spawn(async move {
                let mut every = tokio::time::interval(interval);
                every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = every.tick() => {
                            if let Err(e) = admin::refresh_gauges(&state).await {
                                warn!(error = %e, "could not refresh quota gauges for the OTLP export");
                            }
                        }
                    }
                }
            }));
        }

        // D-092 — the soak tier's allocator counters. Off in every published image.
        match crate::alloc_stats::configured() {
            Some(path) if crate::alloc_stats::compiled_in() => {
                info!(path = %path.display(), "writing allocator stats (D-092)");
                tasks.push(spawn_unit(crate::alloc_stats::run(
                    path,
                    stop_accepting.clone(),
                )));
            }
            Some(path) => warn!(
                path = %path.display(),
                "{} is set but this build has no alloc-stats feature; nothing will be written (D-092)",
                crate::alloc_stats::ENV
            ),
            None => {}
        }

        // The admin API. Its graceful shutdown lets a request in flight finish —
        // which is what lets a reload's `202` reach its client before the port
        // it arrived on closes (D-119).
        if let Some(admin_listener) = admin_listener {
            let stop = stop_accepting.clone();
            tasks.push(spawn_unit(async move {
                axum::serve(admin_listener, admin::router(admin_state))
                    .with_graceful_shutdown(async move { stop.cancelled().await })
                    .await
            }));
        }

        Ok(Generation {
            config,
            addrs: Addrs {
                smtp: smtp_addrs,
                admin: admin_addr,
                link_proxy: link_proxy_addr,
            },
            engine,
            pools,
            sessions,
            stop_accepting,
            hard_stop,
            smtp_task,
            link_proxy_task,
            tasks,
            capture,
            capture_writer,
        })
    }

    /// §10.4, in its order. Unchanged by D-119 except that it is now also how a
    /// reload ends a generation.
    pub async fn drain(mut self) {
        self.stop_accepting.cancel();

        // §10.4: "allow in-flight sessions to complete up to a grace period".
        // Acquiring every session permit is exactly "no session is in flight".
        // D-083: the link proxy's requests in flight get the same grace; its
        // task returns once they have.
        let max = u32::try_from(self.config.server.max_concurrent_sessions).unwrap_or(u32::MAX);
        let sessions = Arc::clone(&self.sessions);
        let mut link_proxy_task = self.link_proxy_task.take();
        let drained = async {
            let _ = sessions.acquire_many(max).await;
            if let Some(task) = link_proxy_task.take() {
                let _ = task.await;
            }
        };
        match tokio::time::timeout(SHUTDOWN_GRACE, drained).await {
            Ok(()) => info!("all sessions drained"),
            Err(_) => warn!(
                grace_secs = SHUTDOWN_GRACE.as_secs(),
                "grace period expired with sessions in flight; sending 421"
            ),
        }
        self.hard_stop.cancel();

        // D-106 — a session in the downstream conversation finishes it; wait for
        // that, bounded, BEFORE releasing what is outstanding.
        let in_flight = match self.smtp_task.await {
            Ok(sessions) => sessions,
            Err(e) => {
                error!("SMTP listener task failed: {e}");
                smtp::Sessions::default()
            }
        };
        if !in_flight.is_empty() {
            info!(
                sessions = in_flight.len(),
                "waiting for relays in flight to finish"
            );
        }
        let aborted = in_flight
            .finish(smtp::relay_drain_bound(&self.config))
            .await;
        if aborted > 0 {
            warn!(
                aborted,
                "relays still in flight past the shutdown bound were cut; their reservations are released"
            );
        }

        // §10.4 — "release any reservations still outstanding".
        relay::release_outstanding(&self.engine).await;

        // §10.4 — "drain pools", last, so no connection is still checked out.
        self.pools.drain().await;

        if let Some(task) = link_proxy_task {
            let _ = task.await;
        }
        for task in self.tasks {
            let _ = task.await;
        }

        // D-085 — the capture writer outlives every session on purpose. Its
        // channel closes when the last `Capture` handle is dropped, so drop the
        // two held here and wait.
        drop(self.engine);
        drop(self.capture);
        if let Some(task) = self.capture_writer {
            match tokio::time::timeout(CAPTURE_FLUSH_GRACE, task).await {
                Ok(_) => info!("capture writer flushed"),
                Err(_) => warn!(
                    secs = CAPTURE_FLUSH_GRACE.as_secs(),
                    "the capture writer did not finish flushing; the last records may be missing"
                ),
            }
        }

        info!("generation drained");
    }
}
