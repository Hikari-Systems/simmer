//! D-119 — the whole process loop, [`simmer::lifecycle::run`], against a
//! configuration *file*, a fake downstream and [`GrantAllQuota`]. Shared by
//! `tests/reload.rs` and `tests/control_api.rs`.
//!
//! The listeners get fixed ports (reserved, then released) rather than port 0,
//! because what a reload must preserve is *the address*.
//!
//! The configuration's secrets are `${VAR}` references, as D-119's secret
//! check requires of any file `GET /config` will serve: the admin token is read
//! from [`TOKEN_VAR`], which [`Harness::start`] sets.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use simmer::lifecycle::{self, Phase, Process, ReloadControl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{config_for, Client, GrantAllQuota};

pub const BODY: &str = "From: jane@oldbrand.com\r\nSubject: hi\r\n\r\nhello\r\n";

/// The admin token every harness configuration names, and its variable.
pub const TOKEN: &str = "0123456789abcdef-reload-token";
pub const TOKEN_VAR: &str = "SIMMER_TEST_ADMIN_TOKEN";
pub const DB_VAR: &str = "SIMMER_TEST_DATABASE_URL";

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
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("reserve a port")
        .local_addr()
        .expect("addr")
        .port()
}

/// [`config_for`] with fixed SMTP and admin ports, a given envelope, and its
/// secrets as references.
pub fn config(down: SocketAddr, smtp: u16, admin: u16, envelope: &str) -> String {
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
            "  auth_token: \"t\"\n",
            &format!("  auth_token: \"${{{TOKEN_VAR}}}\"\n"),
        )
        .replace(
            "  url: \"postgres://u:p@localhost/simmer\"\n",
            &format!("  url: \"${{{DB_VAR}}}\"\n"),
        )
        .replace(
            "envelope_from: \"b@example.com\"",
            &format!("envelope_from: \"{envelope}\""),
        )
}

pub struct Harness {
    pub control: ReloadControl,
    pub path: PathBuf,
    pub smtp: SocketAddr,
    pub admin: SocketAddr,
    pub quota: Arc<GrantAllQuota>,
    /// D-120's heartbeat file, in the harness's own directory.
    pub health: PathBuf,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

impl Harness {
    pub async fn start(yaml: &str) -> Harness {
        // Edition 2021: safe. The same value every time, from every test.
        std::env::set_var(TOKEN_VAR, TOKEN);
        std::env::set_var(DB_VAR, "postgres://unused.invalid/simmer");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("simmer.yaml");
        std::fs::write(&path, yaml).expect("write config");

        let first = lifecycle::Loaded::from_file(&path).unwrap_or_else(|e| panic!("{e}"));
        let smtp: SocketAddr = first.config.server.listeners[0].address.parse().unwrap();
        // A configuration without an admin port (D-120) leaves this unspecified;
        // a test of one has nothing to send it.
        let admin: SocketAddr = first
            .config
            .admin
            .listen_addr()
            .unwrap_or_else(|| "0.0.0.0:0".parse().unwrap());
        let health = dir.path().join("simmer.health");

        let quota = Arc::new(GrantAllQuota::new());
        let store: Arc<dyn simmer::quota::QuotaStore> = quota.clone();
        let (control, requests) = ReloadControl::new(&path);
        let process = Process {
            health_file: Some(health.clone()),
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
            health,
            task,
            _dir: dir,
        };
        h.running(1).await;
        h
    }

    /// Wait until generation `n` is running.
    pub async fn running(&self, n: u64) {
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

    pub fn rewrite(&self, yaml: &str) {
        std::fs::write(&self.path, yaml).expect("rewrite config");
    }

    pub async fn send(&self) {
        let mut c = Client::connect(self.smtp).await;
        c.hello().await;
        let r = c.deliver("jane@oldbrand.com", "r@example.net", BODY).await;
        assert_eq!(r.code, 250, "final dot: {r:?}");
        c.command("QUIT").await;
    }

    pub async fn stop(self) {
        self.control.stop().await;
        self.task
            .await
            .expect("the loop task")
            .expect("the loop ends cleanly");
    }
}

pub async fn refuses(addr: SocketAddr) -> bool {
    tokio::net::TcpStream::connect(addr).await.is_err()
}

/// An HTTP/1.1 response, read to EOF.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

/// One request on its own connection (`Connection: close`), read to EOF — so a
/// response that arrives in full is one the server finished writing before it
/// closed, which is what D-119's 202 depends on.
pub async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> HttpResponse {
    http_with(addr, method, path, token, &[], body).await
}

/// [`http`] with extra request headers.
pub async fn http_with(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResponse {
    let mut s = tokio::net::TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("connect {addr}: {e}"));
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: simmer\r\n{auth}{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.expect("write request");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
        .await
        .expect("response within 10s")
        .expect("read response");
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("no status line: {text}"));
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_string()
    };
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&rest[..n.min(rest.len())]);
        s = rest.get(n + 2..).unwrap_or("");
    }
    out
}
