//! The container's health probe, as a binary subcommand.
//!
//! **Since D-120 the bare form reads a heartbeat file, not the admin port.** The
//! admin port is optional, and a heartbeat proves more than a port does: the
//! kernel completes a TCP handshake into the listen backlog even when the
//! runtime behind it is wedged, while a heartbeat stops the moment the runtime
//! stops getting things done. It is written by a process-scope task, so it keeps
//! beating through a D-119 reload, while every port is closed. The HTTP forms
//! below (`deps`, or a host and port) are unchanged.
//!
//! What follows is the HTTP probe's original description.
//!
//!
//! This is what `HEALTHCHECK CMD ["/app/server", "healthcheck"]` invokes. The
//! §12.2 runtime image is `debian:bookworm-slim` with the binary, CA
//! certificates and a non-root user — no `curl`, no `wget` — so the container's
//! own health probe has to be the binary talking to itself.
//!
//! **Lifted verbatim from `hs_utils::healthcheck` at `v0.31.2`** when that
//! dependency was removed (D-060). The behaviour is deliberately identical: the
//! same CLI surface, the same `/healthcheck` path, the same four-second
//! timeouts, the same `HTTP/1.1 200` prefix test, the same exit codes. Every
//! hikari-systems service's Dockerfile invokes this the same way, and an
//! operator who knows one should not have to learn another. The only change is
//! that the argument parsing is split out so it can be tested — `check_subcommand`
//! itself ends in `process::exit`, which a test cannot survive.
//!
//! Uses only the standard library: no reqwest, no tokio, no extra dependency.
//! That is what makes it safe to call before the async runtime starts, which is
//! where `main` calls it.
//!
//! **Liveness by default, dependencies on request.** The bare form hits
//! `/healthcheck`, which is liveness only. `deps` hits `/healthcheck?deps=true`,
//! which also checks the database. The Dockerfile deliberately uses the bare
//! form: Docker reacts to an unhealthy container by restarting it, and a
//! database outage is not something a restart fixes — making the probe
//! dependency-aware would turn a dependency blip into a restart loop on top of
//! an outage. Operators and load balancers get the full picture from `/health`
//! (§9.2).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// How long to wait for the local HTTP exchange.
///
/// Four seconds against the Dockerfile's `--timeout=5s`, so the probe answers
/// rather than being killed — a killed probe and a failed one look the same to
/// Docker but only one of them tells you anything.
const IO_TIMEOUT: Duration = Duration::from_secs(4);

/// Open a raw TCP connection to `host:port`, send a minimal HTTP/1.1 GET to
/// `/healthcheck` (or `/healthcheck?deps=true` when `deps` is set), and return
/// `true` if the response starts with `HTTP/1.1 200`.
pub fn run(host: &str, port: u16, deps: bool) -> bool {
    let Ok(mut stream) = TcpStream::connect(format!("{host}:{port}")) else {
        return false;
    };
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok();

    let path = if deps {
        "/healthcheck?deps=true"
    } else {
        "/healthcheck"
    };
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }

    let mut response = String::new();
    if stream.read_to_string(&mut response).is_err() {
        return false;
    }

    response.starts_with("HTTP/1.1 200")
}

/// What a parsed `healthcheck` invocation asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The bare form: read the heartbeat file (D-120). No network, no port.
    Heartbeat,
    /// `deps`, or an explicit host and port: ask `/healthcheck` over HTTP, as
    /// every hikari-systems service does. `port` is `None` when none was given
    /// and the configuration has no admin port.
    Http {
        host: String,
        port: Option<u16>,
        deps: bool,
    },
}

/// Parse the arguments *after* the binary name.
///
/// `None` means this is not a `healthcheck` invocation and the process should
/// carry on starting normally.
///
/// ```text
/// healthcheck                       # the heartbeat file (D-120)
/// healthcheck deps                  # localhost:<admin port>, ?deps=true
/// healthcheck myhost 3000           # myhost:3000, liveness only
/// healthcheck myhost 3000 deps      # myhost:3000, ?deps=true
/// ```
///
/// A port that does not parse falls back to the admin port rather than failing.
/// That is the inherited behaviour and it is the right one for a health probe:
/// the fallback is the port the service is actually listening on, so a typo in
/// an override still probes something real instead of reporting the container
/// unhealthy for a reason that has nothing to do with its health.
fn probe_from_args(
    args: impl Iterator<Item = String>,
    admin_port: impl FnOnce() -> Option<u16>,
) -> Option<Probe> {
    let mut args = args;
    if args.next().as_deref() != Some("healthcheck") {
        return None;
    }

    // The `deps` flag may appear anywhere after the subcommand; the remaining
    // positional args are `[host] [port]`.
    let mut deps = false;
    let mut positional: Vec<String> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "deps" | "--deps" => deps = true,
            _ => positional.push(arg),
        }
    }

    if !deps && positional.is_empty() {
        return Some(Probe::Heartbeat);
    }
    Some(Probe::Http {
        host: positional
            .first()
            .cloned()
            .unwrap_or_else(|| "localhost".to_string()),
        port: positional
            .get(1)
            .and_then(|s| s.parse::<u16>().ok())
            .or_else(admin_port),
        deps,
    })
}

/// Handle the `healthcheck` CLI subcommand and exit if it is present.
///
/// `admin_port` is asked only by the HTTP forms, and only when no port was
/// given: the bare probe reads no configuration at all. Calls
/// `std::process::exit(0)` on success, `exit(1)` on failure, saying why on
/// stderr — which Docker keeps in `docker inspect`'s health log.
///
/// This function is a **no-op** when `argv[1] != "healthcheck"`, so it can be
/// called unconditionally at the top of `main`, before the async runtime and
/// before anything that could fail on a broken configuration.
pub fn check_subcommand(admin_port: impl FnOnce() -> Option<u16>) {
    let Some(probe) = probe_from_args(std::env::args().skip(1), admin_port) else {
        return;
    };

    let verdict = match probe {
        Probe::Heartbeat => {
            let path = health_file();
            judge(std::fs::read_to_string(&path).ok().as_deref(), unix_now())
                .map_err(|why| format!("{}: {why}", path.display()))
        }
        Probe::Http {
            port: None, deps, ..
        } => Err(format!(
            "{} needs the admin port, and admin.listen is not set (D-120)",
            if deps {
                "healthcheck deps"
            } else {
                "healthcheck <host>"
            }
        )),
        Probe::Http {
            host,
            port: Some(port),
            deps,
        } => {
            if run(&host, port, deps) {
                Ok(())
            } else {
                Err(format!("{host}:{port}/healthcheck did not answer 200"))
            }
        }
    };
    match verdict {
        Ok(()) => std::process::exit(0),
        Err(why) => {
            eprintln!("unhealthy: {why}");
            std::process::exit(1)
        }
    }
}

// ---------------------------------------------------------------------------
// D-120 — the heartbeat file
// ---------------------------------------------------------------------------

/// Overrides [`DEFAULT_HEALTH_FILE`]. Read by the server and the probe alike,
/// which share the container's environment, so the probe needs no
/// configuration.
pub const HEALTH_FILE_ENV: &str = "SIMMER_HEALTH_FILE";
/// On the container's `/tmp` tmpfs: writable under `read_only: true`, and
/// empty in every new container, so a dead process's file is never there to
/// pass a probe.
pub const DEFAULT_HEALTH_FILE: &str = "/tmp/simmer.health";
/// How often the server writes it.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);
/// Older than this, the process has stopped getting things done. Six beats,
/// and under the Dockerfile's 3 × 10 s, so a probe fails within one
/// healthcheck window of the last beat.
pub const STALE_AFTER: Duration = Duration::from_secs(30);
/// Starting or draining for longer than this is a reload that is not
/// finishing. The §10.4 grace period is 30 s and the database connect timeout
/// is in the configuration's hands, so this leaves room for both.
pub const STUCK_AFTER: Duration = Duration::from_secs(120);

pub fn health_file() -> std::path::PathBuf {
    std::env::var_os(HEALTH_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map_or_else(|| DEFAULT_HEALTH_FILE.into(), Into::into)
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One heartbeat: `key=value` lines, so the probe needs nothing but `std`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beat {
    /// `starting`, `running` or `draining` (D-119's phase).
    pub state: String,
    pub generation: u64,
    /// When this beat was written, in Unix seconds.
    pub at: u64,
    /// Since when the process has been in `state`.
    pub since: u64,
    pub pid: u32,
}

impl Beat {
    pub fn render(&self) -> String {
        format!(
            "state={}\ngeneration={}\nat={}\nsince={}\npid={}\n",
            self.state, self.generation, self.at, self.since, self.pid
        )
    }

    pub fn parse(text: &str) -> Option<Beat> {
        let field = |key: &str| {
            text.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim().to_string())
        };
        Some(Beat {
            state: field("state")?,
            generation: field("generation")?.parse().ok()?,
            at: field("at")?.parse().ok()?,
            since: field("since")?.parse().ok()?,
            pid: field("pid")?.parse().ok()?,
        })
    }
}

/// The probe's verdict on a heartbeat file's contents, at `now`. Pure.
pub fn judge(contents: Option<&str>, now: u64) -> Result<(), String> {
    let text =
        contents.ok_or("no heartbeat file: the server is not running, or cannot write it")?;
    let beat = Beat::parse(text).ok_or("the heartbeat file is not readable")?;
    let age = now.saturating_sub(beat.at);
    if age > STALE_AFTER.as_secs() {
        return Err(format!(
            "the last heartbeat was {age}s ago (state {}, generation {})",
            beat.state, beat.generation
        ));
    }
    let held = now.saturating_sub(beat.since);
    if beat.state != "running" && held > STUCK_AFTER.as_secs() {
        return Err(format!(
            "{} for {held}s (generation {}): a start or reload is not finishing",
            beat.state, beat.generation
        ));
    }
    Ok(())
}

/// Write a beat atomically: a temporary file beside it, then a rename, so the
/// probe never reads half of one.
pub fn write_beat(path: &std::path::Path, beat: &Beat) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, beat.render())?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;

    fn args(list: &[&str]) -> impl Iterator<Item = String> + use<> {
        list.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    // -- argument parsing --------------------------------------------------

    fn port_8080() -> Option<u16> {
        Some(8080)
    }

    #[test]
    fn anything_that_is_not_the_subcommand_is_a_no_op() {
        // The whole reason this is safe to call unconditionally at the top of
        // `main`: an ordinary start must fall straight through it.
        assert_eq!(probe_from_args(args(&[]), port_8080), None);
        assert_eq!(probe_from_args(args(&["serve"]), port_8080), None);
        assert_eq!(probe_from_args(args(&["--help"]), port_8080), None);
        // Not a prefix match, either.
        assert_eq!(probe_from_args(args(&["healthchecks"]), port_8080), None);
    }

    #[test]
    fn the_bare_subcommand_reads_the_heartbeat_and_no_configuration() {
        // D-120: the admin port may not exist, so the bare probe never asks.
        let asked = std::cell::Cell::new(false);
        assert_eq!(
            probe_from_args(args(&["healthcheck"]), || {
                asked.set(true);
                Some(8080)
            }),
            Some(Probe::Heartbeat)
        );
        assert!(!asked.get());
    }

    #[test]
    fn deps_is_opt_in_and_may_appear_anywhere() {
        // Both spellings, and in any position — the inherited surface.
        for form in [
            vec!["healthcheck", "deps"],
            vec!["healthcheck", "--deps"],
            vec!["healthcheck", "deps", "myhost", "3000"],
            vec!["healthcheck", "myhost", "deps", "3000"],
            vec!["healthcheck", "myhost", "3000", "deps"],
        ] {
            let probe = probe_from_args(args(&form), port_8080).expect("a healthcheck invocation");
            assert!(matches!(probe, Probe::Http { deps: true, .. }), "{form:?}");
        }
    }

    #[test]
    fn host_and_port_are_positional_after_the_flag_is_removed() {
        assert_eq!(
            probe_from_args(args(&["healthcheck", "myhost", "3000", "deps"]), port_8080),
            Some(Probe::Http {
                host: "myhost".into(),
                port: Some(3000),
                deps: true,
            })
        );
        // Host alone keeps the admin port.
        assert_eq!(
            probe_from_args(args(&["healthcheck", "myhost"]), port_8080),
            Some(Probe::Http {
                host: "myhost".into(),
                port: Some(8080),
                deps: false,
            })
        );
        // And with no admin port, there is none to keep.
        assert_eq!(
            probe_from_args(args(&["healthcheck", "deps"]), || None),
            Some(Probe::Http {
                host: "localhost".into(),
                port: None,
                deps: true,
            })
        );
    }

    #[test]
    fn an_unparseable_port_falls_back_rather_than_failing() {
        // Deliberate: the fallback is the port the service actually listens on,
        // so a typo still probes something real instead of reporting the
        // container unhealthy for a reason unrelated to its health.
        let port = |a: &[&str]| match probe_from_args(args(a), port_8080) {
            Some(Probe::Http { port, .. }) => port,
            other => panic!("{other:?}"),
        };
        assert_eq!(port(&["healthcheck", "myhost", "not-a-port"]), Some(8080));
        assert_eq!(
            port(&["healthcheck", "myhost", "70000"]),
            Some(8080),
            "out of u16 range"
        );
    }

    // -- the heartbeat (D-120) ---------------------------------------------

    fn beat(state: &str, at: u64, since: u64) -> String {
        Beat {
            state: state.into(),
            generation: 3,
            at,
            since,
            pid: 1,
        }
        .render()
    }

    #[test]
    fn a_beat_round_trips() {
        let b = Beat {
            state: "draining".into(),
            generation: 7,
            at: 1_000,
            since: 990,
            pid: 42,
        };
        assert_eq!(Beat::parse(&b.render()), Some(b));
        assert_eq!(
            Beat::parse("state=running\n"),
            None,
            "a partial file is unreadable"
        );
    }

    #[test]
    fn a_fresh_beat_is_healthy_in_any_state() {
        let now = 10_000;
        for state in ["starting", "running", "draining"] {
            assert_eq!(
                judge(Some(&beat(state, now - 5, now - 10)), now),
                Ok(()),
                "{state}"
            );
        }
        // Running for a long time is the ordinary case.
        assert_eq!(judge(Some(&beat("running", now, 0)), now), Ok(()));
    }

    #[test]
    fn a_stale_beat_a_stuck_reload_or_no_file_is_unhealthy() {
        let now = 10_000;
        let stale = now - STALE_AFTER.as_secs() - 1;
        let err = judge(Some(&beat("running", stale, 0)), now).unwrap_err();
        assert!(err.contains("ago"), "{err}");

        let stuck = now - STUCK_AFTER.as_secs() - 1;
        for state in ["starting", "draining"] {
            let err = judge(Some(&beat(state, now, stuck)), now).unwrap_err();
            assert!(err.contains("not finishing"), "{state}: {err}");
        }

        assert!(judge(None, now).unwrap_err().contains("no heartbeat file"));
        assert!(judge(Some("garbage"), now)
            .unwrap_err()
            .contains("not readable"));
    }

    #[test]
    fn writing_a_beat_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("simmer.health");
        let b = Beat {
            state: "running".into(),
            generation: 1,
            at: 5,
            since: 5,
            pid: 1,
        };
        write_beat(&path, &b).unwrap();
        write_beat(&path, &b).unwrap();
        assert_eq!(
            Beat::parse(&std::fs::read_to_string(&path).unwrap()),
            Some(b)
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    // -- the probe itself --------------------------------------------------

    /// A one-shot HTTP server that answers with `status`, and records the
    /// request line it was given.
    fn serve_once(status: &'static str) -> (u16, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = std::io::BufReader::new(&stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");

            let mut stream = &stream;
            let _ = stream.write_all(
                format!("{status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
            );
            request_line
        });

        (port, handle)
    }

    #[test]
    fn a_200_is_healthy() {
        let (port, server) = serve_once("HTTP/1.1 200 OK");
        assert!(run("127.0.0.1", port, false));
        assert_eq!(server.join().unwrap(), "GET /healthcheck HTTP/1.1\r\n");
    }

    #[test]
    fn deps_changes_the_path_it_asks_for() {
        let (port, server) = serve_once("HTTP/1.1 200 OK");
        assert!(run("127.0.0.1", port, true));
        assert_eq!(
            server.join().unwrap(),
            "GET /healthcheck?deps=true HTTP/1.1\r\n"
        );
    }

    #[test]
    fn anything_that_is_not_a_200_is_unhealthy() {
        // §9.2's degraded answer is a 503, which is the case that matters: with
        // `deps`, an unreachable database has to fail the probe.
        for status in [
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 500 Internal Server Error",
            "HTTP/1.1 404 Not Found",
            "HTTP/1.1 204 No Content",
        ] {
            let (port, server) = serve_once(status);
            assert!(!run("127.0.0.1", port, false), "{status}");
            let _ = server.join();
        }
    }

    #[test]
    fn nothing_listening_is_unhealthy_rather_than_a_panic() {
        // Binding and dropping guarantees the port is free but unowned.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);

        assert!(!run("127.0.0.1", port, false));
    }

    #[test]
    fn an_unresolvable_host_is_unhealthy_rather_than_a_panic() {
        assert!(!run("no-such-host.invalid", 8080, false));
    }
}
