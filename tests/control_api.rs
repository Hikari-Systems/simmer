//! D-119 — `GET /config` and `POST /reload` on the real admin listener of a
//! real generation, through [`simmer::lifecycle::run`].
//!
//! Requests are raw HTTP/1.1 with `Connection: close`, read to EOF, so a
//! response that arrives whole is one the server finished writing — which is
//! the property `POST /reload`'s `202` rests on: it is written before the
//! port it arrived on closes.

mod support;

use simmer::lifecycle::Phase;
use support::lifecycle::{config, free_port, http, refuses, Harness, TOKEN};
use support::{FakeDownstream, Script};

async fn harness() -> (FakeDownstream, Harness, u16, u16) {
    let down = FakeDownstream::start(Script::default()).await;
    let (smtp, admin) = (free_port(), free_port());
    let h = Harness::start(&config(down.addr, smtp, admin, "old@example.com")).await;
    (down, h, smtp, admin)
}

#[tokio::test]
async fn both_endpoints_require_the_bearer_token() {
    let (_down, h, _, _) = harness().await;
    for (method, path) in [
        ("GET", "/config"),
        ("GET", "/config?format=json"),
        ("POST", "/reload"),
    ] {
        let r = http(h.admin, method, path, None, "").await;
        assert_eq!(r.status, 401, "{method} {path}");
        assert!(r.header("www-authenticate").is_some());
        let r = http(h.admin, method, path, Some("wrong-token"), "").await;
        assert_eq!(r.status, 401, "{method} {path} with a wrong token");
    }
    assert_eq!(h.control.snapshot().generation, 1, "nothing reloaded");
    h.stop().await;
}

#[tokio::test]
async fn get_config_serves_the_file_as_written_with_its_hash() {
    let (_down, h, _, _) = harness().await;
    let on_disk = std::fs::read_to_string(&h.path).unwrap();
    let sha = simmer::lifecycle::sha256_hex(on_disk.as_bytes());

    let r = http(h.admin, "GET", "/config", Some(TOKEN), "").await;
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(r.header("content-type"), Some("application/yaml"));
    assert_eq!(
        r.body, on_disk,
        "the file, byte for byte, references and all"
    );
    assert!(r.body.contains("${SIMMER_TEST_ADMIN_TOKEN}"));
    assert!(
        !r.body.contains(TOKEN),
        "a reference is never resolved for output"
    );
    assert_eq!(r.header("etag"), Some(format!("\"{sha}\"").as_str()));
    assert_eq!(r.header("x-simmer-generation"), Some("1"));
    assert_eq!(r.header("x-simmer-reload-outcome"), None, "no reload yet");

    let j = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["file_sha256"], sha);
    assert_eq!(j["loaded_sha256"], sha);
    assert_eq!(j["file_differs_from_running"], false);
    assert_eq!(j["file_has_literal_secrets"], false);
    assert_eq!(j["generation"], 1);
    assert_eq!(j["state"], "running");
    assert!(j["reload"].is_null());

    // Edited on disk, not yet reloaded: the honest answer is that they differ.
    h.rewrite(&format!("{on_disk}\n# edited\n"));
    let j = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["file_differs_from_running"], true);
    assert_eq!(j["loaded_sha256"], sha);

    let r = http(h.admin, "GET", "/config?format=toml", Some(TOKEN), "").await;
    assert_eq!(r.status, 400);
    h.stop().await;
}

#[tokio::test]
async fn a_file_with_a_literal_secret_is_never_served() {
    let (_down, h, _, _) = harness().await;
    let literal = "a-literal-downstream-password-9f3e";
    let on_disk = std::fs::read_to_string(&h.path).unwrap();
    h.rewrite(&on_disk.replace(
        "      tls: off\n",
        &format!("      tls: off\n      auth: {{ username: apikey, password: \"{literal}\" }}\n"),
    ));

    let r = http(h.admin, "GET", "/config", Some(TOKEN), "").await;
    assert_eq!(r.status, 409, "{r:?}");
    let j = r.json();
    assert_eq!(j["error"], "literal_secret");
    assert_eq!(
        j["paths"],
        serde_json::json!(["ramps.main.routes[0].downstream.auth.password"])
    );
    assert!(
        !r.body.contains(literal),
        "the value is never echoed: {}",
        r.body
    );

    let r = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "").await;
    assert_eq!(r.status, 200);
    assert!(!r.body.contains(literal), "{}", r.body);
    let j = r.json();
    assert!(j["yaml"].is_null());
    assert_eq!(j["file_has_literal_secrets"], true);
    h.stop().await;
}

#[tokio::test]
async fn post_reload_answers_202_in_full_then_restarts_everything() {
    let (_down, h, _, _) = harness().await;
    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    let j = r.json();
    assert_eq!(j["status"], "restart initiated");
    assert_eq!(j["generation"], 2);
    assert_eq!(j["admin_listen"], format!("127.0.0.1:{}", h.admin.port()));
    assert_eq!(j["process_restart_required"], serde_json::json!([]));

    h.running(2).await;
    let j = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["generation"], 2);
    assert_eq!(j["reload"]["outcome"], "applied");
    assert_eq!(j["reload"]["generation"], 2);
    assert_eq!(
        j["reload"]["requested_by"], "default",
        "audited as the token's name"
    );
    h.send().await;
    h.stop().await;
}

#[tokio::test]
async fn post_reload_closes_the_admin_port_while_it_drains() {
    let (_down, h, _, _) = harness().await;
    // Hold the drain open with an SMTP session.
    let mut c = support::Client::connect(h.smtp).await;
    c.hello().await;
    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 202);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while h.control.snapshot().state != Phase::Draining {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        refuses(h.admin).await,
        "the admin port closed after its 202"
    );

    c.command("QUIT").await;
    h.running(2).await;
    assert!(!refuses(h.admin).await);
    h.stop().await;
}

fn archived(h: &Harness) -> Vec<String> {
    simmer::config::archive::Archive::new(simmer::config::archive::default_dir(&h.path), None)
        .entries()
        .unwrap()
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
}

/// D-122 — a file edited outside Simmer has already overwritten its previous
/// version on disk; the reload archives the running configuration it replaces,
/// which only the process still holds. Twice edited, twice reloaded: both
/// outgoing versions are archived.
#[tokio::test]
async fn post_reload_archives_the_running_configuration_it_replaces() {
    let (down, h, smtp, admin) = harness().await;
    let v1 = std::fs::read_to_string(&h.path).unwrap();
    let v2 = config(down.addr, smtp, admin, "two@example.com");
    let v3 = config(down.addr, smtp, admin, "three@example.com");

    h.rewrite(&v2);
    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    h.running(2).await;
    assert_eq!(archived(&h), vec![v1.clone()]);

    h.rewrite(&v3);
    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 202, "{r:?}");
    h.running(3).await;
    assert_eq!(archived(&h), vec![v1, v2]);
    h.stop().await;
}

/// D-122 — and when the running configuration cannot be archived, the reload
/// is refused: the old generation keeps running.
#[tokio::test]
async fn post_reload_whose_backup_fails_is_refused_and_nothing_restarts() {
    let (down, h, smtp, admin) = harness().await;
    let archive = simmer::config::archive::default_dir(&h.path);
    let _ = std::fs::remove_dir_all(&archive);
    std::fs::write(&archive, "in the way").unwrap();
    h.rewrite(&config(down.addr, smtp, admin, "new@example.com"));

    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 500, "{r:?}");
    assert_eq!(r.json()["error"], "config_backup_failed");

    let j = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["generation"], 1, "nothing restarted");
    assert_eq!(j["reload"]["outcome"], "rejected");
    assert!(
        j["reload"]["error"]
            .as_str()
            .unwrap()
            .contains("could not be archived"),
        "{j}"
    );
    h.send().await;
    h.stop().await;
}

#[tokio::test]
async fn post_reload_of_an_invalid_file_is_422_and_nothing_restarts() {
    let (_down, h, _, _) = harness().await;
    let on_disk = std::fs::read_to_string(&h.path).unwrap();
    h.rewrite(&on_disk.replace("default_ramp: main", "default_ramp: nonesuch"));

    let r = http(h.admin, "POST", "/reload", Some(TOKEN), "").await;
    assert_eq!(r.status, 422, "{r:?}");
    let j = r.json();
    assert_eq!(j["error"], "invalid_config");
    assert!(!j["violations"].as_array().unwrap().is_empty());

    let j = http(h.admin, "GET", "/config?format=json", Some(TOKEN), "")
        .await
        .json();
    assert_eq!(j["generation"], 1);
    assert_eq!(j["reload"]["outcome"], "rejected");
    assert!(j["reload"]["generation"].is_null());
    h.send().await;
    h.stop().await;
}
