//! `simmer` — an SMTP relay facade that applies a domain reputation warm-up ramp.
//!
//! See `docs/SPEC.md`. The constraint that shapes everything is the cutover
//! invariant (§1.1): Simmer is temporary infrastructure, so its output must
//! always be exactly expressible as application-side configuration, and it must
//! never write permanent state into the systems around it.
//!
//! Everything of substance lives in the library; this is the process's own
//! setup — the subscriber, the exporters and the recorder, each installed once —
//! and then [`simmer::lifecycle::run`], which owns startup, reload and shutdown.

use std::process::ExitCode;
use std::sync::Arc;

use simmer::{config, db, hash_password, healthcheck, logging};
use tracing::{info, warn};

/// D-078 (finding F15): not glibc's malloc, which kept every AUTH's 19 MiB
/// argon2 block resident in a per-thread arena until the container hit its
/// memory limit.
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Where the §4 YAML lives. Overridable so the compose stack can mount an
/// environment-specific file without rebuilding the image.
const DEFAULT_CONFIG_PATH: &str = "simmer.yaml";
const CONFIG_PATH_ENV: &str = "SIMMER_CONFIG";

fn config_path() -> String {
    std::env::var(CONFIG_PATH_ENV).unwrap_or_else(|_| DEFAULT_CONFIG_PATH.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    // No-op unless argv[1] == "hash-password" (D-071). First, and before the
    // config is read: minting a credential must not need a valid config, since
    // the config is what needs the credential.
    hash_password::check_subcommand();

    // No-op unless argv[1] == "replay" (D-085). Before the config is read, like
    // the two above and for the same kind of reason: a replay is told everything
    // on the command line, so it must work from a machine that has a capture
    // directory and no `simmer.yaml` at all. Unlike them it needs the runtime,
    // which `main` already is.
    simmer::capture::replay::check_subcommand().await;

    // No-op unless argv[1] == "healthcheck". Must run before anything else: it is
    // what `HEALTHCHECK CMD ["/app/server","healthcheck"]` invokes, and the
    // runtime image has no curl. Falls back to the §4.1 default admin port when
    // the config cannot be read, so a broken config still fails the healthcheck
    // rather than panicking inside it.
    // The bare probe reads the heartbeat file and nothing else (D-120); only the
    // HTTP forms ask for the admin port, from the configuration.
    healthcheck::check_subcommand(|| match config::load(config_path()) {
        Ok(c) => c.admin.listen_addr().map(|a| a.port()),
        Err(_) => Some(8080),
    });

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Startup failures are reported before the subscriber is guaranteed
            // to exist, and a validation report is for a human at a terminal, so
            // it goes to stderr in full rather than as a JSON log line.
            eprintln!("simmer: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let path = config_path();

    // §4.2: the process refuses to start on any violation, and reports all of
    // them. `config::from_str` is the only way to obtain a `Config`, so this
    // cannot be skipped later — and a reload goes through the same function.
    let loaded = simmer::lifecycle::Loaded::from_file(std::path::Path::new(&path))?;
    let config = Arc::clone(&loaded.config);

    // §9.6 (D-111) — the OTLP export, when configured. Built before the
    // subscriber, which takes its span and log layers from it, and inside the
    // runtime, where tonic spawns its channel. A configured export that cannot
    // be built refuses to start, like a configured capture: running with an
    // export that silently sends nothing is the worst outcome available. A
    // collector that is merely down is not this — the channel connects lazily.
    let telemetry = match config.telemetry() {
        Some(t) => Some(simmer::telemetry::init(t, db::BACKEND)?),
        None => None,
    };

    logging::init(
        &config.logging.level,
        config.logging.format,
        telemetry.as_ref(),
    );

    // §9.1 — install the Prometheus recorder before anything that counts. Every
    // `metrics::` call before this point is a no-op against a null recorder
    // (D-021), and there are none: nothing has relayed a message yet. A failure
    // here means a recorder is already installed, which cannot happen in a
    // process with one `main`, so it is reported and the service carries on
    // without an exporter rather than refusing to relay mail over it.
    //
    // D-093: only when `admin.metrics` enables it. Otherwise no recorder is
    // installed, every `metrics::` call stays a no-op, nothing is held for a
    // scrape that will never come, and `/metrics` is not served.
    //
    // D-111: the OTLP metric export is a second recorder beside it, fanned out
    // from the same facade, and independent of `admin.metrics`. Neither on
    // still means no recorder at all.
    let otel_recorder = telemetry.as_ref().and_then(|t| t.recorder());
    if !config.admin.metrics().enabled {
        info!("admin.metrics is off: no Prometheus recorder, and /metrics is not served (D-093)");
    }
    let prometheus = config
        .admin
        .metrics()
        .enabled
        .then(|| config.admin.metrics().idle_timeout);
    let metrics_handle = if prometheus.is_none() && otel_recorder.is_none() {
        None
    } else {
        match simmer::metrics::install_with(prometheus, otel_recorder) {
            Ok(handle) => handle,
            Err(e) => {
                warn!(error = %e, "could not install the metrics recorder; /metrics and the OTLP metric export will be empty");
                None
            }
        }
    };

    // D-119 — everything from here is a generation, which a reload drains and
    // builds again. The subscriber, the exporters and the recorder above are the
    // process's, installed once.
    let (control, requests) = simmer::lifecycle::ReloadControl::new(&path);
    let process = simmer::lifecycle::Process {
        control,
        metrics: metrics_handle,
        gauge_interval: telemetry.as_ref().and_then(|t| t.gauge_interval()),
        open_store: simmer::lifecycle::open_database(),
        health_file: Some(simmer::healthcheck::health_file()),
    };
    let result = simmer::lifecycle::run(process, requests, loaded).await;
    if result.is_ok() {
        info!("shutdown complete");
    }

    // D-111 — last, so the spans and log lines of everything above, the final
    // drained sessions included, are in the final export. Blocking (each
    // provider waits for its last export), hence `spawn_blocking`, and bounded,
    // since a collector that has gone away must not hold up a shutdown that
    // has otherwise finished.
    if let Some(t) = telemetry {
        let flush = tokio::task::spawn_blocking(move || t.shutdown());
        if tokio::time::timeout(TELEMETRY_FLUSH_GRACE, flush)
            .await
            .is_err()
        {
            eprintln!(
                "simmer: the telemetry export did not flush within {}s; the last spans may be missing",
                TELEMETRY_FLUSH_GRACE.as_secs()
            );
        }
    }
    result
}

/// D-111 — how long the final telemetry flush may take. A backstop against a
/// collector that accepts connections and never answers; the export timeout
/// already bounds each individual call.
const TELEMETRY_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
