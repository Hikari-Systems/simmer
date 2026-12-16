//! D-119 — the configuration file and its reload, on the admin port.
//!
//! - `GET /config` — the file as it is on disk, YAML; `?format=json` adds what
//!   the process is actually running and what the last reload came to. A file
//!   holding a literal secret is `409` with the offending paths and no YAML
//!   ([`crate::config::secrets`]): this endpoint never hands a secret out.
//! - `POST /reload` — validate the file, then answer `202 restart initiated`,
//!   then drain and rebuild every component, this listener included. The `202`
//!   is written before the listener closes because axum's graceful shutdown lets
//!   a request in flight finish ([`crate::lifecycle`]).
//!
//! Both sit behind §9.3's bearer token like every other non-probe path (D-055),
//! and both are audited with the token's name.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::auth::Actor;
use super::error::ApiError;
use super::AdminState;
use crate::config::secrets;
use crate::lifecycle::{self, Refused, ReloadControl};

/// The longest `X-Simmer-Comment` kept for the audit line. A comment is for a
/// human reading the log, not a payload.
const MAX_COMMENT: usize = 500;

#[derive(Debug, Deserialize)]
pub struct ConfigQuery {
    #[serde(default)]
    format: Option<String>,
}

/// An error that carries more than §9's `{error, message}` — a list of paths
/// or violations, which the caller needs to act on.
pub(crate) fn error_with(status: StatusCode, code: &str, message: &str, extra: Value) -> Response {
    let mut body = json!({ "error": code, "message": message });
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            body.insert(k.clone(), v.clone());
        }
    }
    (status, Json(body)).into_response()
}

fn control(state: &AdminState) -> Result<&ReloadControl, ApiError> {
    state.reload.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "reload_unavailable",
            "this instance was not started with a configuration file to read or reload",
        )
    })
}

/// [`comment`] as an extractor, for the §9.3 audit lines: a client acting for a
/// person behind a shared token (simmer-mcp) names that person here.
pub struct Comment(pub Option<String>);

impl Comment {
    pub fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or("")
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Comment {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Comment(comment(&parts.headers)))
    }
}

pub(crate) fn comment(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-simmer-comment")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(MAX_COMMENT).collect())
}

pub async fn get_config(
    State(state): State<AdminState>,
    _actor: Actor,
    Query(q): Query<ConfigQuery>,
) -> Result<Response, ApiError> {
    let json_format = match q.format.as_deref() {
        None | Some("yaml") => false,
        Some("json") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown format '{other}'; use 'yaml' or 'json'"
            )))
        }
    };
    let control = control(&state)?;
    let text = tokio::fs::read_to_string(control.path())
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "config_unreadable",
                format!("reading {}: {e}", control.path().display()),
            )
        })?;
    let file_sha256 = lifecycle::sha256_hex(text.as_bytes());
    let snapshot = control.snapshot();

    let literal = match secrets::literal_secrets(&text) {
        Ok(paths) => paths,
        Err(_) => {
            // Not YAML at all: there is no telling what it holds, so it is not
            // served. Not 422 — the request was fine; the file is not.
            return Ok(error_with(
                StatusCode::CONFLICT,
                "config_unparseable",
                "the configuration file on disk is not valid YAML, so it is not served",
                json!({ "file_sha256": file_sha256 }),
            ));
        }
    };

    if json_format {
        let differs = snapshot.loaded_sha256.as_deref() != Some(file_sha256.as_str());
        return Ok(Json(json!({
            "yaml": if literal.is_empty() { Value::String(text) } else { Value::Null },
            "file_sha256": file_sha256,
            "loaded_sha256": snapshot.loaded_sha256,
            "file_differs_from_running": differs,
            "file_has_literal_secrets": !literal.is_empty(),
            "literal_secret_paths": literal,
            "generation": snapshot.generation,
            "loaded_at": snapshot.loaded_at,
            "state": snapshot.state,
            "reload": snapshot.reload,
        }))
        .into_response());
    }

    if !literal.is_empty() {
        return Ok(error_with(
            StatusCode::CONFLICT,
            "literal_secret",
            "the configuration file holds a literal secret where a ${VAR} reference belongs, \
             so it is not served; replace each listed value with an environment reference",
            json!({ "paths": literal, "file_sha256": file_sha256 }),
        ));
    }

    let mut response = (StatusCode::OK, text).into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/yaml"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("\"{file_sha256}\"")) {
        h.insert(header::ETAG, v);
    }
    h.insert(
        "x-simmer-generation",
        HeaderValue::from(snapshot.generation),
    );
    if let Some(r) = &snapshot.reload {
        h.insert(
            "x-simmer-reload-outcome",
            HeaderValue::from_static(r.outcome.as_str()),
        );
    }
    Ok(response)
}

pub async fn reload(
    State(state): State<AdminState>,
    actor: Actor,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let control = control(&state)?;
    let comment = comment(&headers);
    tracing::info!(actor = %actor, comment = comment.as_deref().unwrap_or(""), "reload requested (D-119)");

    match control.request(&actor.name) {
        Ok(accepted) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "restart initiated",
                "generation": accepted.generation,
                "file_sha256": accepted.file_sha256,
                "admin_listen": accepted.admin_listen,
                "process_restart_required": accepted.process_restart_required,
            })),
        )
            .into_response()),
        Err(Refused::Busy(phase)) => Ok(error_with(
            StatusCode::CONFLICT,
            "reload_in_progress",
            "a reload is already in progress; wait for the admin port to answer again",
            json!({ "state": phase }),
        )),
        Err(Refused::BackupFailed(message)) => Ok(error_with(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_backup_failed",
            &message,
            json!({}),
        )),
        Err(Refused::Invalid(violations)) => {
            tracing::warn!(
                actor = %actor,
                violations = violations.len(),
                "reload refused: the configuration file is invalid; nothing was restarted"
            );
            Ok(error_with(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_config",
                "the configuration file is invalid; nothing was restarted",
                json!({ "violations": violations }),
            ))
        }
    }
}
