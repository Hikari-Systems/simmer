//! D-119 — writing the configuration file through the admin API:
//! `POST /config/validate`, `PUT` and `PATCH /config`, and
//! `POST /config/restore-previous`, through the real lifecycle loop.
//!
//! What every test here comes back to: **a refused write leaves the file
//! byte-for-byte as it was**, and an accepted one restarts the generation under
//! the new identity.

mod support;

use support::lifecycle::{config, free_port, http, http_with, Harness, TOKEN};
use support::{FakeDownstream, Script};

const WRITABLE: &str = "  config_writable: true\n";

fn writable(yaml: &str) -> String {
    let at = yaml.find("  auth_token:").expect("an admin token line");
    let end = at + yaml[at..].find('\n').unwrap() + 1;
    format!("{}{WRITABLE}{}", &yaml[..end], &yaml[end..])
}

struct World {
    down: FakeDownstream,
    h: Harness,
    smtp: u16,
    admin: u16,
}

impl World {
    async fn start(write: bool) -> World {
        let down = FakeDownstream::start(Script::default()).await;
        let (smtp, admin) = (free_port(), free_port());
        let yaml = config(down.addr, smtp, admin, "old@example.com");
        let yaml = if write { writable(&yaml) } else { yaml };
        let h = Harness::start(&yaml).await;
        World {
            down,
            h,
            smtp,
            admin,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(&self.h.path).unwrap()
    }

    fn etag(&self) -> String {
        simmer::lifecycle::sha256_hex(self.file().as_bytes())
    }

    fn prev(&self) -> std::path::PathBuf {
        simmer::admin::config_write::previous_path(&self.h.path)
    }

    /// D-122 — every archived version, oldest first.
    fn archived(&self) -> Vec<String> {
        simmer::config::archive::Archive::new(
            simmer::config::archive::default_dir(&self.h.path),
            None,
        )
        .entries()
        .unwrap()
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
    }

    /// Put a regular file where the archive directory goes, so no version can
    /// be archived.
    fn block_archive(&self) {
        let dir = simmer::config::archive::default_dir(&self.h.path);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::write(&dir, "in the way").unwrap();
    }

    /// The same document with a different envelope sender.
    fn with_envelope(&self, envelope: &str) -> String {
        writable(&config(self.down.addr, self.smtp, self.admin, envelope))
    }

    async fn put(
        &self,
        body: &str,
        if_match: Option<&str>,
        query: &str,
    ) -> support::lifecycle::HttpResponse {
        let mut headers = vec![("Content-Type", "application/yaml")];
        let quoted;
        if let Some(m) = if_match {
            quoted = format!("\"{m}\"");
            headers.push(("If-Match", quoted.as_str()));
        }
        http_with(
            self.h.admin,
            "PUT",
            &format!("/config{query}"),
            Some(TOKEN),
            &headers,
            body,
        )
        .await
    }

    async fn patch(
        &self,
        ops: serde_json::Value,
        if_match: &str,
    ) -> support::lifecycle::HttpResponse {
        http_with(
            self.h.admin,
            "PATCH",
            "/config",
            Some(TOKEN),
            &[("Content-Type", "application/json"), ("If-Match", if_match)],
            &serde_json::json!({ "ops": ops }).to_string(),
        )
        .await
    }

    async fn mail_from(&self) -> Option<String> {
        self.h.send().await;
        self.down.last().unwrap().mail_from
    }
}

#[tokio::test]
async fn every_write_endpoint_requires_the_bearer_token() {
    let w = World::start(true).await;
    for (method, path) in [
        ("PUT", "/config"),
        ("PATCH", "/config"),
        ("POST", "/config/validate"),
        ("POST", "/config/restore-previous"),
    ] {
        let r = http(w.h.admin, method, path, None, "").await;
        assert_eq!(r.status, 401, "{method} {path}");
    }
    w.h.stop().await;
}

#[tokio::test]
async fn without_config_writable_the_file_cannot_be_changed_but_can_be_validated() {
    let w = World::start(false).await;
    let before = w.file();
    let etag = w.etag();
    let r = w
        .put(&w.with_envelope("new@example.com"), Some(&etag), "")
        .await;
    assert_eq!(r.status, 405, "{r:?}");
    assert_eq!(r.json()["error"], "config_not_writable");
    let r = w.patch(serde_json::json!([]), &etag).await;
    assert_eq!(r.status, 405);
    let r = http(
        w.h.admin,
        "POST",
        "/config/restore-previous",
        Some(TOKEN),
        "",
    )
    .await;
    assert_eq!(r.status, 405);

    let r = http(w.h.admin, "POST", "/config/validate", Some(TOKEN), &before).await;
    assert_eq!(
        r.status, 200,
        "validate writes nothing, so it is always allowed"
    );
    assert_eq!(r.json()["valid"], true);
    assert_eq!(w.file(), before);
    w.h.stop().await;
}

#[tokio::test]
async fn a_write_needs_the_current_etag() {
    let w = World::start(true).await;
    let before = w.file();
    let candidate = w.with_envelope("new@example.com");

    let r = w.put(&candidate, None, "").await;
    assert_eq!(r.status, 428, "{r:?}");
    assert_eq!(r.json()["file_sha256"], w.etag());

    let r = w.put(&candidate, Some(&"0".repeat(64)), "").await;
    assert_eq!(r.status, 412, "{r:?}");
    assert_eq!(r.json()["error"], "stale");

    assert_eq!(w.file(), before, "nothing was written");
    assert!(!w.prev().exists());
    assert_eq!(w.h.control.snapshot().generation, 1);
    w.h.stop().await;
}

#[tokio::test]
async fn a_literal_secret_is_refused_and_never_echoed() {
    let w = World::start(true).await;
    let before = w.file();
    let literal = "hunter2-literal-admin-token";
    let candidate = before.replace("${SIMMER_TEST_ADMIN_TOKEN}", literal);

    let r = w.put(&candidate, Some(&w.etag()), "").await;
    assert_eq!(r.status, 400, "{r:?}");
    let j = r.json();
    assert_eq!(j["error"], "literal_secret");
    assert_eq!(
        j["literal_secret_paths"],
        serde_json::json!(["admin.auth_token"])
    );
    assert_eq!(j["written"], false);
    // A diff line would be the value itself; a refused secret is never shown back.
    assert!(!r.body.contains(literal), "{}", r.body);
    assert!(j["diff"].is_null());
    assert_eq!(j["diff_withheld"], true);

    let r = w
        .patch(
            serde_json::json!([{ "op": "set", "path": "/database/url", "value": "postgres://u:pw@h/db" }]),
            &w.etag(),
        )
        .await;
    assert_eq!(r.status, 400, "{r:?}");
    assert!(!r.body.contains("pw@h"), "{}", r.body);

    assert_eq!(w.file(), before);
    w.h.stop().await;
}

#[tokio::test]
async fn an_invalid_document_is_422_with_every_violation_and_nothing_is_written() {
    let w = World::start(true).await;
    let before = w.file();
    let candidate = before
        .replace("default_ramp: main", "default_ramp: nonesuch")
        .replace("max_connections: 1,", "max_connections: 0,");
    let r = w.put(&candidate, Some(&w.etag()), "").await;
    assert_eq!(r.status, 422, "{r:?}");
    let j = r.json();
    assert_eq!(j["error"], "invalid_config");
    assert!(
        j["violations"].as_array().unwrap().len() >= 2,
        "every violation, not the first: {j}"
    );
    assert_eq!(w.file(), before);
    assert_eq!(w.h.control.snapshot().generation, 1);
    w.h.stop().await;
}

#[tokio::test]
async fn put_writes_atomically_keeps_the_previous_version_and_restarts() {
    let w = World::start(true).await;
    assert_eq!(w.mail_from().await.as_deref(), Some("old@example.com"));
    let before = w.file();
    let candidate = w.with_envelope("new@example.com");

    let r = w.put(&candidate, Some(&w.etag()), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    let j = r.json();
    assert_eq!(j["status"], "restart initiated");
    assert_eq!(j["written"], true);
    assert_eq!(j["generation"], 2);
    assert!(
        j["diff"]
            .as_str()
            .unwrap()
            .contains("+      envelope_from: \"new@example.com\""),
        "{j}"
    );
    assert_eq!(j["comments_lost"], false);

    assert_eq!(w.file(), candidate, "the body, byte for byte");
    assert_eq!(std::fs::read_to_string(w.prev()).unwrap(), before);
    w.h.running(2).await;
    assert_eq!(w.mail_from().await.as_deref(), Some("new@example.com"));
    w.h.stop().await;
}

#[tokio::test]
async fn reload_false_writes_without_restarting() {
    let w = World::start(true).await;
    let candidate = w.with_envelope("new@example.com");
    let r = w.put(&candidate, Some(&w.etag()), "?reload=false").await;
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(r.json()["reload_required"], true);
    assert_eq!(w.file(), candidate);

    let j = http(w.h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["generation"], 1);
    assert_eq!(j["file_differs_from_running"], true);
    assert_eq!(w.mail_from().await.as_deref(), Some("old@example.com"));
    w.h.stop().await;
}

#[tokio::test]
async fn patch_by_name_changes_one_value_and_the_next_message_uses_it() {
    let w = World::start(true).await;
    let r = w
        .patch(
            serde_json::json!([{
                "op": "set",
                "path": "/ramps/main/routes/name=only/identity/envelope_from",
                "value": "patched@example.com"
            }]),
            &w.etag(),
        )
        .await;
    assert_eq!(r.status, 202, "{r:?}");
    let j = r.json();
    assert_eq!(
        j["comments_lost"], true,
        "a re-serialised document loses its comments"
    );
    assert!(
        w.file().contains("${SIMMER_TEST_ADMIN_TOKEN}"),
        "references survive a patch"
    );
    w.h.running(2).await;
    assert_eq!(w.mail_from().await.as_deref(), Some("patched@example.com"));

    let r = w
        .patch(
            serde_json::json!([{ "op": "remove", "path": "/ramps/main/routes/name=nonesuch" }]),
            &w.etag(),
        )
        .await;
    assert_eq!(r.status, 400, "{r:?}");
    assert!(r.json()["message"]
        .as_str()
        .unwrap()
        .contains("no entry has name: nonesuch"));

    // A malformed body is 400 as well — not axum's 422, which would read as an
    // invalid configuration.
    let r = http_with(
        w.h.admin,
        "PATCH",
        "/config",
        Some(TOKEN),
        &[("If-Match", &w.etag())],
        r#"{"ops": [], "unknown": 1}"#,
    )
    .await;
    assert_eq!(r.status, 400, "{r:?}");
    w.h.stop().await;
}

#[tokio::test]
async fn restore_previous_undoes_the_last_write() {
    let w = World::start(true).await;
    let r = http_with(
        w.h.admin,
        "POST",
        "/config/restore-previous",
        Some(TOKEN),
        &[("If-Match", &w.etag())],
        "",
    )
    .await;
    assert_eq!(r.status, 404, "nothing written yet: {r:?}");

    let original = w.file();
    let r = w
        .put(&w.with_envelope("new@example.com"), Some(&w.etag()), "")
        .await;
    assert_eq!(r.status, 202);
    w.h.running(2).await;

    let r = http_with(
        w.h.admin,
        "POST",
        "/config/restore-previous",
        Some(TOKEN),
        &[("If-Match", &w.etag())],
        "",
    )
    .await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(3).await;
    assert_eq!(w.file(), original);
    assert_eq!(w.mail_from().await.as_deref(), Some("old@example.com"));
    w.h.stop().await;
}

/// Whatever path changes the file — PUT with or without a restart, PATCH, or
/// restore-previous itself — the version it replaced is in `<file>.prev`
/// before the response arrives, byte for byte. So every change, including an
/// undo, can be undone.
#[tokio::test]
async fn every_write_records_the_version_it_replaces() {
    let w = World::start(true).await;
    assert!(!w.prev().exists(), "nothing replaced yet");

    // PUT without a restart.
    let v1 = w.file();
    let v2 = w.with_envelope("two@example.com");
    let r = w.put(&v2, Some(&w.etag()), "?reload=false").await;
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(w.file(), v2);
    assert_eq!(
        std::fs::read_to_string(w.prev()).unwrap(),
        v1,
        "PUT ?reload=false"
    );

    // PATCH, which re-serialises the document and restarts.
    let r = w
        .patch(
            serde_json::json!([{
                "op": "set",
                "path": "/ramps/main/routes/name=only/identity/envelope_from",
                "value": "three@example.com"
            }]),
            &w.etag(),
        )
        .await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(2).await;
    let v3 = w.file();
    assert!(v3.contains("three@example.com"));
    assert_eq!(std::fs::read_to_string(w.prev()).unwrap(), v2, "PATCH");

    // PUT with a restart.
    let v4 = w.with_envelope("four@example.com");
    let r = w.put(&v4, Some(&w.etag()), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(3).await;
    assert_eq!(w.file(), v4);
    assert_eq!(std::fs::read_to_string(w.prev()).unwrap(), v3, "PUT");

    // restore-previous puts v3 back, and keeps the v4 it replaced.
    let r = http_with(
        w.h.admin,
        "POST",
        "/config/restore-previous",
        Some(TOKEN),
        &[("If-Match", &w.etag())],
        "",
    )
    .await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(4).await;
    assert_eq!(w.file(), v3);
    assert_eq!(
        std::fs::read_to_string(w.prev()).unwrap(),
        v4,
        "restore-previous"
    );
    assert_eq!(w.mail_from().await.as_deref(), Some("three@example.com"));

    // A refused write replaces nothing, so it records nothing.
    let r = w
        .put(&w.with_envelope("five@example.com"), Some("stale"), "")
        .await;
    assert_eq!(r.status, 412, "{r:?}");
    assert_eq!(w.file(), v3);
    assert_eq!(std::fs::read_to_string(w.prev()).unwrap(), v4);
    w.h.stop().await;
}

/// D-122 — three changes, three archived versions: what each change replaced,
/// byte for byte, oldest first. A write's own reload replaces the same text the
/// write already archived, and adds nothing.
#[tokio::test]
async fn three_changes_archive_three_versions() {
    let w = World::start(true).await;
    assert!(w.archived().is_empty());

    let v1 = w.file();
    let v2 = w.with_envelope("two@example.com");
    let r = w.put(&v2, Some(&w.etag()), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    assert!(
        r.json()["archived"]
            .as_str()
            .is_some_and(|n| n.ends_with(".yaml")),
        "{r:?}"
    );
    w.h.running(2).await;

    let r = w
        .patch(
            serde_json::json!([{
                "op": "set",
                "path": "/ramps/main/routes/name=only/identity/envelope_from",
                "value": "three@example.com"
            }]),
            &w.etag(),
        )
        .await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(3).await;
    let v3 = w.file();

    let r = w
        .put(&w.with_envelope("four@example.com"), Some(&w.etag()), "")
        .await;
    assert_eq!(r.status, 202, "{r:?}");
    w.h.running(4).await;

    assert_eq!(w.archived(), vec![v1, v2, v3]);
    w.h.stop().await;
}

/// D-122 — `admin.config_archive_keep` keeps the newest N and drops the rest.
#[tokio::test]
async fn the_archive_keeps_only_as_many_versions_as_configured() {
    let w = World::start(true).await;
    let keep2 =
        |yaml: String| yaml.replace(WRITABLE, &format!("{WRITABLE}  config_archive_keep: 2\n"));
    let mut versions = vec![w.file()];
    for (i, who) in ["a@example.com", "b@example.com", "c@example.com"]
        .iter()
        .enumerate()
    {
        let next = keep2(w.with_envelope(who));
        let r = w.put(&next, Some(&w.etag()), "").await;
        assert_eq!(r.status, 202, "{r:?}");
        w.h.running(i as u64 + 2).await;
        versions.push(next);
    }
    // Four versions replaced three times; the last two replaced are kept.
    assert_eq!(w.archived(), versions[1..3].to_vec());
    w.h.stop().await;
}

/// D-122 — a version that cannot be archived is not replaced: the write is
/// refused before the file changes, and nothing restarts.
#[tokio::test]
async fn a_write_whose_backup_fails_is_refused_and_changes_nothing() {
    let w = World::start(true).await;
    w.block_archive();
    let before = w.file();

    let r = w
        .put(&w.with_envelope("new@example.com"), Some(&w.etag()), "")
        .await;
    assert_eq!(r.status, 500, "{r:?}");
    let j = r.json();
    assert_eq!(j["error"], "config_backup_failed", "{j}");
    assert_eq!(j["written"], false);

    assert_eq!(w.file(), before, "the file is byte-for-byte as it was");
    assert!(!w.prev().exists());
    let j = http(w.h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["generation"], 1, "nothing restarted");
    assert_eq!(w.mail_from().await.as_deref(), Some("old@example.com"));
    w.h.stop().await;
}

#[tokio::test]
async fn validate_reports_a_diff_and_the_warnings_and_writes_nothing() {
    let w = World::start(true).await;
    let before = w.file();
    let renamed = before
        .replace("  - name: only\n", "  - name: renamed\n")
        .replace("chain: [only]", "chain: [renamed]")
        .replace("default_chain: [only]", "default_chain: [renamed]");

    let r = http_with(
        w.h.admin,
        "POST",
        "/config/validate",
        Some(TOKEN),
        &[("Content-Type", "application/yaml")],
        &renamed,
    )
    .await;
    assert_eq!(r.status, 200, "{r:?}");
    let j = r.json();
    assert_eq!(j["valid"], true, "{j}");
    let warnings = j["warnings"].to_string();
    assert!(
        warnings.contains("route 'main/only' is removed"),
        "{warnings}"
    );
    assert!(
        warnings.contains("route 'main/renamed' is new"),
        "{warnings}"
    );
    assert!(j["diff"].as_str().unwrap().contains("-  - name: only"));

    // The same through patch operations.
    let r = http_with(
        w.h.admin,
        "POST",
        "/config/validate",
        Some(TOKEN),
        &[("Content-Type", "application/json")],
        &serde_json::json!({"ops": [{"op": "set", "path": "/logging/level", "value": "debug"}]})
            .to_string(),
    )
    .await;
    let j = r.json();
    assert_eq!(j["valid"], true, "{j}");
    assert_eq!(
        j["process_restart_required"],
        serde_json::json!(["logging"])
    );

    // And an invalid one is reported, not refused.
    let r = http(
        w.h.admin,
        "POST",
        "/config/validate",
        Some(TOKEN),
        &before.replace("default_ramp: main", "default_ramp: x"),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["valid"], false);

    assert_eq!(w.file(), before);
    assert!(!w.prev().exists());
    w.h.stop().await;
}

#[tokio::test]
async fn a_candidate_that_empties_a_chain_says_so() {
    let w = World::start(true).await;
    // A route of that name was paused in storage (§9.3) and its pause outlived
    // it; renaming this chain's only route onto it inherits the pause.
    w.h.quota.pause("retired");
    let candidate = w
        .file()
        .replace("  - name: only\n", "  - name: retired\n")
        .replace("chain: [only]", "chain: [retired]");
    let r = http(
        w.h.admin,
        "POST",
        "/config/validate",
        Some(TOKEN),
        &candidate,
    )
    .await;
    let j = r.json();
    assert_eq!(j["valid"], true, "{j}");
    let warnings = j["warnings"].to_string();
    assert!(warnings.contains("no eligible route"), "{warnings}");
    assert!(warnings.contains("451"), "{warnings}");
    w.h.stop().await;
}
