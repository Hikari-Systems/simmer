//! D-119 — changing the configuration file through the admin API.
//!
//! `POST /config/validate`, `PUT /config`, `PATCH /config` and
//! `POST /config/restore-previous` share one pipeline, in this order:
//!
//! 1. `admin.config_writable` — `405` without it (validate excepted: it writes
//!    nothing).
//! 2. `If-Match` against the file's current sha256 — `428` without one, `412`
//!    when it is stale. Two operators editing at once cannot overwrite each
//!    other's change unseen.
//! 3. The secret check ([`crate::config::secrets`]) — `400` and the paths.
//! 4. All of §4.2, through [`crate::config::from_str`] — `422` and every
//!    violation. The same function startup and every reload call, so the API
//!    cannot accept what a restart would refuse.
//! 5. The file is written atomically — a temporary file beside it, fsync,
//!    rename — keeping the previous version as `<file>.prev`.
//! 6. A reload, unless `?reload=false` — `202 restart initiated`.
//!
//! Every answer that gets as far as step 3 carries a unified diff, the
//! warnings, and the sections that need a process restart. Warnings never block:
//! they describe what the change will do that is easy not to expect.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use serde_yaml_ng::Value as Yaml;

use super::auth::Actor;
use super::config_api::{comment, error_with};
use super::error::ApiError;
use super::AdminState;
use crate::config::{patch, reload, secrets, Config};
use crate::lifecycle::{self, Loaded, Refused, ReloadControl};

/// What a candidate document would be, and do, if it were written.
pub struct Evaluation {
    pub literal: Vec<String>,
    pub violations: Vec<String>,
    pub candidate: Option<Loaded>,
    /// `None` when either side holds a literal secret: a diff line is the
    /// value itself, and this API never hands one back (D-119).
    pub diff: Option<String>,
    pub warnings: Vec<String>,
    pub process_restart_required: Vec<String>,
}

impl Evaluation {
    fn valid(&self) -> bool {
        self.literal.is_empty() && self.candidate.is_some()
    }

    fn report(&self) -> serde_json::Value {
        json!({
            "valid": self.valid(),
            "violations": self.violations,
            "literal_secret_paths": self.literal,
            "diff": self.diff,
            "diff_withheld": self.diff.is_none(),
            "warnings": self.warnings,
            "process_restart_required": self.process_restart_required,
        })
    }
}

pub async fn evaluate(
    state: &AdminState,
    control: &ReloadControl,
    file_text: &str,
    candidate_text: String,
) -> Evaluation {
    let literal = match secrets::literal_secrets(&candidate_text) {
        Ok(paths) => paths,
        Err(e) => {
            return Evaluation {
                literal: Vec::new(),
                violations: vec![format!("the document is not YAML: {e}")],
                candidate: None,
                // Not YAML, so there is no telling which lines are secrets.
                diff: None,
                warnings: Vec::new(),
                process_restart_required: Vec::new(),
            };
        }
    };

    // The file on disk may have been edited by hand, so it is checked too: a
    // `-` line would otherwise return what GET /config refuses to serve.
    let file_clean = secrets::literal_secrets(file_text).is_ok_and(|p| p.is_empty());
    let diff = (literal.is_empty() && file_clean).then(|| {
        similar::TextDiff::from_lines(file_text, candidate_text.as_str())
            .unified_diff()
            .context_radius(3)
            .header("current", "candidate")
            .to_string()
    });

    let running = control.running_text();
    let process_restart_required = running
        .as_deref()
        .map(|r| reload::process_scope_changes(r, &candidate_text))
        .unwrap_or_default();
    let mut warnings = running
        .as_deref()
        .map(|r| structural_warnings(r, &candidate_text))
        .unwrap_or_default();

    let (candidate, violations) = match Loaded::from_text(candidate_text, "candidate") {
        Ok(l) => (Some(l), Vec::new()),
        Err(e) => (None, lifecycle::violations(&e)),
    };

    if let Some(c) = &candidate {
        match exhaustion_delta(state, &c.config).await {
            Ok(w) => warnings.extend(w),
            Err(e) => warnings.push(format!(
                "could not check which chains the change would leave with no eligible route: {e}"
            )),
        }
    }
    for section in &process_restart_required {
        warnings.push(format!(
            "{section} changed, but it is fixed for the life of the process: the change takes \
             effect only when the process restarts (D-119)"
        ));
    }

    Evaluation {
        literal,
        violations,
        candidate,
        diff,
        warnings,
        process_restart_required,
    }
}

/// D-057, for a candidate: the `(chain, domain group)` pairs it would leave
/// with no eligible route that the running configuration does not already.
async fn exhaustion_delta(
    state: &AdminState,
    candidate: &Config,
) -> Result<Vec<String>, crate::quota::QuotaError> {
    let store = state.engine.quota.as_ref();
    let mut out = Vec::new();
    for ramp in candidate.ramps.iter() {
        let now = super::mutate::exhaustion_for(store, ramp).await?;
        let before = match state.config().ramps.get(&ramp.name) {
            Some(old) => super::mutate::exhaustion_for(store, old).await?,
            None => Vec::new(),
        };
        for w in now.into_iter().filter(|w| !before.contains(w)) {
            out.push(format!("ramp '{}': {w}", ramp.name));
        }
    }
    Ok(out)
}

fn mapping_keys(v: &Yaml) -> Vec<String> {
    v.as_mapping()
        .map(|m| {
            m.keys()
                .filter_map(|k| k.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn named(v: &Yaml) -> Vec<(String, &Yaml)> {
    v.as_sequence()
        .map(|items| {
            items
                .iter()
                .filter_map(|i| {
                    i.get("name")
                        .and_then(Yaml::as_str)
                        .map(|n| (n.to_string(), i))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a change does that is easy not to expect, read from the two raw
/// documents. Pure, so it is tested without a store.
pub fn structural_warnings(old: &str, new: &str) -> Vec<String> {
    let (Ok(old), Ok(new)) = (
        serde_yaml_ng::from_str::<Yaml>(old),
        serde_yaml_ng::from_str::<Yaml>(new),
    ) else {
        return Vec::new();
    };
    let null = Yaml::Null;
    let mut out = Vec::new();

    let old_ramps = old.get("ramps").unwrap_or(&null);
    let new_ramps = new.get("ramps").unwrap_or(&null);
    for name in mapping_keys(old_ramps) {
        if new_ramps.get(&name).is_none() {
            out.push(format!(
                "ramp '{name}' is removed: its quota and route state stay in storage, unused \
                 unless a ramp of that name returns (D-099)"
            ));
        }
    }
    for name in mapping_keys(new_ramps) {
        let Some(old_ramp) = old_ramps.get(&name) else {
            out.push(format!(
                "ramp '{name}' is new: it starts with no quota history. If it replaces a \
                 removed ramp, that ramp's history does not follow the name"
            ));
            continue;
        };
        let new_ramp = &new_ramps[name.as_str()];
        let old_routes = named(old_ramp.get("routes").unwrap_or(&null));
        let new_routes = named(new_ramp.get("routes").unwrap_or(&null));
        for (route, _) in &old_routes {
            if !new_routes.iter().any(|(n, _)| n == route) {
                out.push(format!(
                    "route '{name}/{route}' is removed: its quota state stays in storage, \
                     unused unless a route of that name returns"
                ));
            }
        }
        for (route, new_route) in &new_routes {
            match old_routes.iter().find(|(n, _)| n == route) {
                None => out.push(format!(
                    "route '{name}/{route}' is new: it starts its warm-up with no history. If it \
                     replaces a removed route, that route's progress does not follow the name"
                )),
                Some((_, old_route)) => {
                    if old_route.get("warmup") != new_route.get("warmup") {
                        out.push(format!(
                            "route '{name}/{route}': its warm-up changed. A domain group that \
                             already has today's row keeps today's allowance; the change \
                             applies from the route's next day boundary (D-026)"
                        ));
                    }
                }
            }
        }
    }

    let old_groups = old.get("ramp_groups").unwrap_or(&null);
    let new_groups = new.get("ramp_groups").unwrap_or(&null);
    for name in mapping_keys(old_groups) {
        match new_groups.get(&name) {
            None => out.push(format!(
                "ramp group '{name}' is removed: its member ramps share no ceiling from now on"
            )),
            Some(g) => {
                let og = &old_groups[name.as_str()];
                if ["schedule", "advance", "started"]
                    .iter()
                    .any(|k| og.get(k) != g.get(k))
                {
                    out.push(format!(
                        "ramp group '{name}': its warm-up changed. If today's group row exists, \
                         today's ceiling stands; the change applies from the next day boundary \
                         (D-026, D-116)"
                    ));
                }
            }
        }
    }
    for name in mapping_keys(new_groups) {
        if old_groups.get(&name).is_none() {
            out.push(format!(
                "ramp group '{name}' is new: its ceiling starts with no history (D-116)"
            ));
        }
    }

    let listen = |t: &Yaml| t.get("admin").and_then(|a| a.get("listen")).cloned();
    if listen(&old) != listen(&new) {
        out.push(
            match listen(&new).and_then(|v| v.as_str().map(String::from)) {
                Some(to) => format!(
                    "admin.listen changes to {to}: after the reload this API answers there, not here"
                ),
                // D-120: no port is a valid configuration, and the last thing
                // this API will ever answer.
                None => "admin.listen is removed: after the reload there is no admin port, \
                         so this API stops answering. Only SIGHUP can reload from then on"
                    .to_string(),
            },
        );
    }

    out
}

// ---------------------------------------------------------------------------
// the handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct WriteQuery {
    #[serde(default)]
    reload: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    pub ops: Vec<patch::Op>,
    #[serde(default)]
    pub comment: Option<String>,
}

fn parse_ops(body: &str) -> Result<PatchBody, ApiError> {
    serde_json::from_str(body)
        .map_err(|e| ApiError::bad_request(format!("the body is not {{\"ops\": [...]}}: {e}")))
}

fn control(state: &AdminState) -> Result<&ReloadControl, ApiError> {
    state.reload.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "reload_unavailable",
            "this instance was not started with a configuration file to change",
        )
    })
}

async fn read_file(path: &Path) -> Result<String, ApiError> {
    tokio::fs::read_to_string(path).await.map_err(|e| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "config_unreadable",
            format!("reading {}: {e}", path.display()),
        )
    })
}

/// `Some` is the refusal to send.
fn writable(state: &AdminState) -> Option<Response> {
    if state.config().admin.config_writable {
        return None;
    }
    let mut r = ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "config_not_writable",
        "admin.config_writable is false: the configuration file can be read and reloaded \
         through this API, but not changed",
    )
    .into_response();
    r.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("GET"));
    Some(r)
}

/// `If-Match`, in any of the forms a client is likely to send.
/// `Some` is the refusal to send.
fn if_match(headers: &HeaderMap, current: &str) -> Option<Response> {
    let Some(v) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) else {
        return Some(error_with(
            StatusCode::PRECONDITION_REQUIRED,
            "if_match_required",
            "send If-Match with the sha256 GET /config returned as its ETag, so a change \
             made since cannot be overwritten unseen",
            json!({ "file_sha256": current }),
        ));
    };
    let presented = v.trim().trim_start_matches("W/").trim_matches('"');
    if presented == current {
        None
    } else {
        Some(error_with(
            StatusCode::PRECONDITION_FAILED,
            "stale",
            "the configuration file has changed since that version was read; read it again",
            json!({ "file_sha256": current }),
        ))
    }
}

pub async fn validate(
    State(state): State<AdminState>,
    _actor: Actor,
    headers: HeaderMap,
    body: String,
) -> Result<Response, ApiError> {
    let control = control(&state)?;
    let file_text = read_file(control.path()).await?;
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));

    let (candidate_text, comments_lost) = if is_json {
        let ops = parse_ops(&body)?;
        let text = patch::apply_to_text(&file_text, &ops.ops)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        (text, true)
    } else {
        (body, false)
    };

    let evaluation = evaluate(&state, control, &file_text, candidate_text).await;
    let mut report = evaluation.report();
    report["comments_lost"] = json!(comments_lost);
    Ok(Json(report).into_response())
}

pub async fn put(
    State(state): State<AdminState>,
    actor: Actor,
    Query(q): Query<WriteQuery>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, ApiError> {
    if let Some(r) = writable(&state) {
        return Ok(r);
    }
    let control = control(&state)?;
    let file_text = read_file(control.path()).await?;
    let current = lifecycle::sha256_hex(file_text.as_bytes());
    if let Some(r) = if_match(&headers, &current) {
        return Ok(r);
    }
    let note = comment(&headers);
    write_then_reload(
        &state, control, &actor, q, &file_text, body, "replace", note, false,
    )
    .await
}

pub async fn patch(
    State(state): State<AdminState>,
    actor: Actor,
    Query(q): Query<WriteQuery>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, ApiError> {
    // The body is parsed here rather than by axum's `Json`, whose rejections
    // (415, 422) would answer before the checks above it and, as 422, would read
    // as an invalid configuration. A malformed body is a 400, in its turn.
    if let Some(r) = writable(&state) {
        return Ok(r);
    }
    let control = control(&state)?;
    let file_text = read_file(control.path()).await?;
    let current = lifecycle::sha256_hex(file_text.as_bytes());
    if let Some(r) = if_match(&headers, &current) {
        return Ok(r);
    }
    let body = parse_ops(&body)?;
    let candidate = patch::apply_to_text(&file_text, &body.ops)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let note = body.comment.or_else(|| comment(&headers));
    write_then_reload(
        &state, control, &actor, q, &file_text, candidate, "patch", note, true,
    )
    .await
}

pub async fn restore_previous(
    State(state): State<AdminState>,
    actor: Actor,
    Query(q): Query<WriteQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(r) = writable(&state) {
        return Ok(r);
    }
    let control = control(&state)?;
    let file_text = read_file(control.path()).await?;
    let current = lifecycle::sha256_hex(file_text.as_bytes());
    if let Some(r) = if_match(&headers, &current) {
        return Ok(r);
    }
    let prev = previous_path(control.path());
    let previous = tokio::fs::read_to_string(&prev).await.map_err(|_| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "no_previous",
            "there is no previous version: nothing has been written through this API yet",
        )
    })?;
    let note = comment(&headers);
    write_then_reload(
        &state,
        control,
        &actor,
        q,
        &file_text,
        previous,
        "restore_previous",
        note,
        false,
    )
    .await
}

pub fn previous_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".prev");
    path.with_file_name(name)
}

#[allow(clippy::too_many_arguments)]
async fn write_then_reload(
    state: &AdminState,
    control: &ReloadControl,
    actor: &Actor,
    q: WriteQuery,
    file_text: &str,
    candidate_text: String,
    action: &'static str,
    note: Option<String>,
    comments_lost: bool,
) -> Result<Response, ApiError> {
    let evaluation = evaluate(state, control, file_text, candidate_text).await;
    let mut report = evaluation.report();
    report["comments_lost"] = json!(comments_lost);
    report["written"] = json!(false);

    if !evaluation.literal.is_empty() {
        return Ok(with_report(
            StatusCode::BAD_REQUEST,
            "literal_secret",
            "a likely secret holds a literal value; write it as a ${VAR} reference. Nothing \
             was written",
            report,
        ));
    }
    let Some(candidate) = evaluation.candidate else {
        return Ok(with_report(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_config",
            "the configuration is invalid; nothing was written",
            report,
        ));
    };

    let reload = q.reload.unwrap_or(true);
    let phase = control.snapshot().state;
    if reload && phase != lifecycle::Phase::Running {
        report["state"] = json!(phase);
        return Ok(with_report(
            StatusCode::CONFLICT,
            "reload_in_progress",
            "a reload is in progress; nothing was written",
            report,
        ));
    }

    let path = control.path().to_path_buf();
    let text = candidate.text.to_string();
    let written = tokio::task::spawn_blocking(move || write_atomically(&path, &text))
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_write_failed",
                e.to_string(),
            )
        })?;
    if let Err(e) = written {
        tracing::error!(error = %e, action, "could not write the configuration file (D-119)");
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_write_failed",
            format!("writing {}: {e}", control.path().display()),
        ));
    }
    tracing::info!(
        actor = %actor,
        action,
        comment = note.as_deref().unwrap_or(""),
        from = %lifecycle::sha256_hex(file_text.as_bytes()),
        to = %candidate.sha256,
        warnings = evaluation.warnings.len(),
        "configuration file written (D-119)"
    );
    report["written"] = json!(true);
    report["file_sha256"] = json!(candidate.sha256);

    if !reload {
        report["reload_required"] = json!(true);
        return Ok((StatusCode::OK, Json(report)).into_response());
    }

    match control.request(&actor.name) {
        Ok(accepted) => {
            report["status"] = json!("restart initiated");
            report["generation"] = json!(accepted.generation);
            report["admin_listen"] = json!(accepted.admin_listen);
            report["file_sha256"] = json!(accepted.file_sha256);
            Ok((StatusCode::ACCEPTED, Json(report)).into_response())
        }
        Err(Refused::Busy(phase)) => {
            report["state"] = json!(phase);
            Ok(with_report(
                StatusCode::CONFLICT,
                "reload_in_progress",
                "the file WAS written, but a reload started in the meantime; POST /reload once \
                 the admin port answers again",
                report,
            ))
        }
        Err(Refused::Invalid(violations)) => {
            report["violations"] = json!(violations);
            Ok(with_report(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_config",
                "the file WAS written, but changed again before the reload read it and is now \
                 invalid; nothing was restarted",
                report,
            ))
        }
    }
}

fn with_report(
    status: StatusCode,
    code: &str,
    message: &str,
    report: serde_json::Value,
) -> Response {
    error_with(status, code, message, report)
}

/// A temporary file in the same directory, fsync, then rename — so a reader
/// (or a crash) sees the old file or the new one, never half of either. The
/// previous version is copied to `<file>.prev` first, for
/// `POST /config/restore-previous`.
fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("the configuration path names no file"))?
        .to_string_lossy()
        .to_string();
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));

    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
            std::fs::copy(path, previous_path(path))?;
        }
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = std::fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "
admin: { listen: 127.0.0.1:8080 }
ramps:
  main:
    routes:
      - { name: warming, warmup: { schedule: [10, 20] } }
      - { name: overflow, overflow: true }
  other:
    routes: []
ramp_groups:
  shared: { ramps: [main], schedule: [100] }
";

    #[test]
    fn an_unchanged_document_warns_of_nothing() {
        assert!(structural_warnings(OLD, OLD).is_empty());
    }

    #[test]
    fn each_kind_of_surprise_is_named() {
        let new = OLD
            .replace("schedule: [10, 20]", "schedule: [10, 40]")
            .replace("name: overflow", "name: spill")
            .replace("  other:\n    routes: []\n", "  fresh:\n    routes: []\n")
            .replace("schedule: [100]", "schedule: [200]")
            .replace("127.0.0.1:8080", "127.0.0.1:9090");
        let w = structural_warnings(OLD, &new).join("\n");
        for want in [
            "ramp 'other' is removed",
            "ramp 'fresh' is new",
            "route 'main/overflow' is removed",
            "route 'main/spill' is new",
            "route 'main/warming': its warm-up changed",
            "D-026",
            "ramp group 'shared': its warm-up changed",
            "admin.listen changes to 127.0.0.1:9090",
        ] {
            assert!(w.contains(want), "missing {want:?} in:\n{w}");
        }
    }

    #[test]
    fn removing_the_admin_port_says_the_api_goes_with_it() {
        let new = OLD.replace("admin: { listen: 127.0.0.1:8080 }\n", "");
        let w = structural_warnings(OLD, &new).join("\n");
        assert!(w.contains("there is no admin port"), "{w}");
    }

    #[test]
    fn the_previous_version_sits_beside_the_file() {
        assert_eq!(
            previous_path(Path::new("/app/config/simmer.yaml")),
            PathBuf::from("/app/config/simmer.yaml.prev")
        );
    }

    #[test]
    fn an_atomic_write_keeps_the_previous_version_and_its_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("simmer.yaml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        write_atomically(&path, "new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(
            std::fs::read_to_string(previous_path(&path)).unwrap(),
            "old\n"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "no temporary file is left behind");
    }
}
