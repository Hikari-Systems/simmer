# Control API and simmer-mcp — implementation plan and progress

> **Restartable.** This document is the single handover for this piece of work. A
> fresh session should read it top to bottom, then go to §7, "Progress log", and
> carry on from the first unchecked item in §6. Update §6 and §7 **as work lands**,
> never in a batch at the end. If this file disagrees with docs/SPEC.md, the spec
> wins. If it disagrees with DECISIONS.md, the decision wins, and this file is
> fixed to match.

**Started:** 2026-12-15, from main at a4ca91c (after v0.14.0 and the hickory 0.26.3 bump).
**Decision record:** D-119, written in phase 4 together with the spec amendment.
**Owner of the spec:** Rick, who asked for this directly, so it becomes an amendment and not an open question (CLAUDE.md).

---

## 1. Goal

An MCP server, simmer-mcp, that lets an authorised person:
- **read Simmer's configuration and change it**;
- run the existing §9 operations: live state, pause, resume, graduate, allowance, quota reset and dry run.

On the Simmer side this needs:
1. **An in-process reload.** Simmer validates the config file, drains, tears everything down, reloads the config and rebuilds everything, without the process exiting.
2. **Config endpoints on the existing admin port**, behind the existing bearer token. They read the file, validate a candidate, rewrite the file and trigger a reload.

## 2. Settled design decisions

Each of these was asked and answered on 2026-12-15. Do not reopen them without asking.

| # | Decision |
|---|---|
| S1 | **The config file is the only source of truth.** There is no database revision store. The file is rewritten in place, by the API (when admin.config_writable is set) or by anything else. |
| S2 | **A reload is an in-process restart.** It validates first, then drains with §10.4 unchanged, then drops every component and builds a fresh one. It does **not** hot-swap anything under a live transaction. |
| S3 | **Every port closes during a reload, the admin port included.** POST /reload answers **202 "restart initiated"** after validating; the listener closes only once that response is written. |
| S4 | **The endpoints go on the existing admin port** (the /metrics one), **unprefixed**, beside /ramps and /quota. There is no new listener, no /v1, no /control. |
| S5 | **Auth is the existing bearer token** (src/admin/auth.rs, D-053/D-055): constant-time, named tokens, 401 with WWW-Authenticate. There is **no X-API-Key**. The MCP gets its own named token, for example mcp. |
| S6 | **No OpenAPI or other API description.** |
| S7 | **The reload outcome is reported by GET /config** (?format=json, and headers). There is no GET /reload. |
| S8 | **Secrets must be \${VAR} references.** The /config endpoints check likely-secret fields: writes containing a literal get **400**; GET of a file containing one gets **409** with no YAML. Reload and startup only WARN, so §4.2 is unchanged for deployments that never use the API. There is no redaction. |
| S9 | **simmer-mcp is a new repo**, built to the house MCP-server archetype (rmcp streamable HTTP, archunit gate). |
| S10 | **One Simmer per MCP server**: a single simmer.url and token in its config. Tools take no target parameter. |
| S11 | **MCP auth is OIDC.** oidc.issuer and oidc.audience; **the audience is the MCP server's canonical URL** (RFC 8707/9728). Tokens without it in aud get 401. |
| S12 | **Two email lists**, access.readWriteEmails and access.readOnlyEmails. A user on neither gets **403 on every request**. |
| S13 | **Scopes are mcp:read and mcp:write.** What a user may do is the intersection of their list and their token's scopes, and tools/list shows only that. A user on the read-write list who lacks mcp:write gets 403 insufficient_scope, so the client can step up. A read-only user gets 403 with no step-up hint. |

## 3. Simmer design (Part A)

### 3.1 Process scope and generation scope (src/lifecycle.rs)

**Process scope** is built once and survives every reload:
- the tracing subscriber and the telemetry guard;
- the metrics recorder handle (one per process);
- the signal handlers;
- the ReloadTrigger;
- the ReloadState: the current generation number, loaded_at, loaded_sha256, the last outcome, and whether a reload is in progress.

**Generation scope** is everything main.rs built after the recorder:
- db::open, migrations and the D-099 adoption;
- TLS configs and rewriters;
- frequency, preflight, the Grouper and the pools;
- the capture;
- the Engine;
- the SMTP listener, the admin listener and the link proxy;
- every sweeper and the upkeep and gauge tasks.

**Generation::drain is today's shutdown sequence, moved unchanged:**
1. stop_accepting
2. the grace period, and the link proxy
3. hard_stop
4. D-106: smtp_task, then Sessions::finish
5. release_outstanding
6. pools.drain
7. join the tasks
8. drop the engine and capture, then the capture writer flush

**The loop:**

```
config = load(path)?                    // first start: a failure exits non-zero, as now
previous_good = None
loop {
  gen = match Generation::start(&process, config) {
    Ok(g) => g,
    Err(e) if previous_good.is_some() => { record failed_rolled_back(e); config = previous_good.take(); continue }
    Err(e) => return Err(e),
  }
  match gen.wait(&process).await {      // SIGTERM/SIGINT | SIGHUP | ReloadTrigger
    Stop => { gen.drain().await; break }
    Reload(candidate, who) => { gen.drain().await; previous_good = Some(config); config = candidate }
  }
}
```

Rules:
- **A candidate is validated before anything drains.** SIGHUP validates in the loop, and the HTTP handler validates before it answers. An invalid candidate is recorded as rejected, and the current generation keeps running.
- **Only one reload at a time.** A second trigger while one is in progress gets 409 over HTTP; for SIGHUP it is logged and ignored.
- **The process-scope sections cannot change on a reload.** These are logging, telemetry and admin.metrics. If they differ, the reload proceeds and lists them as process_restart_required. config::reload::process_scope_changes(old, new) compares their YAML subtrees.

### 3.2 Endpoints, added to admin::router; all need the bearer token

| Method | Path | Behaviour |
|---|---|---|
| GET | /config | The file's text, application/yaml. ETag is the file's sha256; headers X-Simmer-Generation and X-Simmer-Reload-Outcome. A file containing a literal secret gives 409 {error:"literal_secret", paths}. |
| GET | /config?format=json | {yaml, file_sha256, loaded_sha256, file_differs_from_running, file_has_literal_secrets, generation, loaded_at, state, reload:{generation, requested_by, requested_at, outcome, error, violations, drain_ms, process_restart_required}}. yaml is null when the file contains a literal secret. |
| POST | /config/validate | Takes a YAML body or {ops}. Returns {valid, violations, diff, warnings, process_restart_required}; a literal secret gives 400. It writes nothing. |
| PUT | /config | Needs admin.config_writable (405 without). If-Match is required (428 when missing, 412 when stale). Runs the secret check (400), then validation (422), then an atomic write keeping <path>.prev, then answers 202 and reloads. With ?reload=false it answers 200 and does not reload. |
| PATCH | /config | {ops:[{op:set|remove|append, path, value}]}. JSON Pointer paths; name=<x> selects a named list entry. Same pipeline as PUT. The response notes that YAML comments are lost. |
| POST | /config/restore-previous | Puts <path>.prev back through the same pipeline. |
| POST | /reload | Reloads from the file as it is now. Returns 422 with violations, 409 when a reload is already in progress, or 202. |

**The 202 body:** {status:"restart initiated", generation:n+1, file_sha256, admin_listen, process_restart_required, warnings}.

**Warnings,** which never block:
- D-026: a schedule or advance change takes effect at the next day boundary;
- D-057: chains left with no eligible route;
- removed or renamed routes, ramps and ramp groups (D-099);
- admin.listen changed;
- process-scope sections changed.

**Audit:** every write and reload is logged at INFO with the actor, which is the token's name, and with the comment, taken from the body's comment field or the X-Simmer-Comment header.

### 3.3 Secret check (src/config/secrets.rs)

**Explicit paths:**
- server.auth.users[].password_hash
- database.url
- admin.auth_token and admin.tokens[].token
- every downstream and downstream_overrides entry's auth.password
- telemetry.headers.*
- telemetry.recipient_hash_key

**A name heuristic** covers keys added later: password, passwd, secret, token, api_key/apikey, *_key and *_hash.
- Excluded: TLS certificate and private_key (both are file paths), and username.
- A test pins the heuristic against every key in the schema.

**Passing:** the whole value must be exactly \${VAR}, or empty. A partly templated value fails.

**Responses** carry paths only, never the value.

### 3.4 Config and deployment

- admin.config_writable is a bool and defaults to false. §4.2 is unchanged otherwise.
- docker-compose.yml adds a writable config **directory** volume (the atomic rename needs it), with SIMMER_CONFIG pointing into it, and keeps read_only: true for the rest.
- **Multiple instances:** each one reloads its own file. file_sha256 and loaded_sha256 make skew visible.

## 4. simmer-mcp design (Part B, a new repo)

**Archetype:** MCP server.
- rmcp over streamable HTTP; axum only in main.rs.
- hs-utils config, using [SECRET]: for the Simmer token; hs_utils::otel::init.
- Layers run tools/** → clients/simmer.rs → foundation; reqwest only in clients/.
- No database and no sessions.
- tests/architecture.rs with the mcp_server archetype plus the observability block; the Docker build is gated on it.

**Configuration:**

```json
{
  "simmer": { "url": "http://simmer:8080", "token": "[SECRET]:simmer-mcp-token" },
  "oidc":   { "issuer": "https://auth.example.com/", "audience": "https://simmer-mcp.example.com/mcp" },
  "access": { "readWriteEmails": ["..."], "readOnlyEmails": ["..."] }
}
```

**Access**, in main.rs middleware, in front of every request:
- **401** with WWW-Authenticate carrying resource_metadata, for a missing, invalid or expired token, or one without oidc.audience in aud.
- **The email** comes from the email claim, or from userinfo when it is absent. That lookup happens on every request and is not cached. email_verified must be true.
- **403** for an email on neither list.
- **Scopes:** /.well-known/oauth-protected-resource advertises scopes_supported: openid, email, mcp:read and mcp:write. The S13 intersection applies.
- **Audit:** every write sends the comment by:<email> plus the user's comment to Simmer.

**Tools,** 27 in all, each with readOnlyHint or destructiveHint:

| Scope | Tools |
|---|---|
| read | simmer_health, simmer_get_config, simmer_get_config_section, simmer_validate_config, simmer_list_ramps, simmer_get_ramp, simmer_list_routes, simmer_get_route, simmer_list_ramp_groups, simmer_get_quota, simmer_dry_run |
| write | simmer_replace_config, simmer_patch_config, simmer_restore_previous_config, simmer_set_route_schedule, simmer_set_partial_ramp, simmer_upsert_route, simmer_remove_route, simmer_upsert_sender_rule, simmer_set_chain, simmer_upsert_domain_group, simmer_set_grants, simmer_reload, simmer_pause_route, simmer_resume_route, simmer_graduate_route, simmer_set_allowance, simmer_reset_quota |

**Parameters:**
- The config writes take expected_sha256, comment and validate_only.
- reset_quota requires confirm: "reset".

**A tool that triggers a reload:**
1. It takes the 202.
2. It polls /health at admin_listen with backoff; a refused connection means the restart is still in progress.
3. It reads GET /config?format=json.
4. It returns the outcome: applied, rejected or failed_rolled_back.

**Resource:** simmer://config.

**Instructions to the model:**
- Validate, then show the user the diff and the warnings, then apply with expected_sha256, then confirm the outcome, then dry-run.
- D-057 warnings need the user's confirmation.
- Never use a literal secret.
- Never reset quota unless asked.
- Never template an envelope_from domain.
- Never reload in a loop.

## 5. How to verify (each phase)

```sh
docker compose up -d simmer-db
export DATABASE_URL=postgres://simmer:simmer@127.0.0.1:5433/simmer
cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all -- --check && cargo deny check
docker compose --profile mssql up -d simmer-mssql-db
export MSSQL_URL='server=tcp:127.0.0.1,1434;user id=sa;password=Simmer-dev-1!;TrustServerCertificate=true'
cargo test --no-default-features --features mssql
cargo clippy --all-targets --no-default-features --features mssql -- -D warnings
docker compose up -d --build
```

From phase 3 on, also run the §12.3 acceptance suite. Its invocation is in CLAUDE.md; every compose command needs SIMMER_WARMUP_STARTED.

## 6. Phases and checklist

Status values are todo, doing, done and blocked. Per CLAUDE.md, each phase starts with a short plan and Rick's confirmation.

### Phase 1 — the generation loop (in-process reload, triggered by SIGHUP and the library trigger) — **done**
Confirmed 2026-12-15. Finished the same day.
- [x] src/lifecycle.rs: Loaded, ReloadControl (request, stop, snapshot), ReloadState/ReloadOutcome, Process, Generation::start/drain, run
- [x] main.rs reduced to process setup, then lifecycle::run, then the telemetry flush
- [x] src/config/reload.rs: process_scope_changes (logging, telemetry, admin.metrics), with 6 unit tests
- [x] rollback to the previous good config when a start fails; a first start still fails hard
- [x] SIGHUP goes through ReloadControl::request, the same path phase 2's POST /reload will use
- [x] tests/reload.rs, 7 tests:
  - [x] the identity changes after a reload
  - [x] an in-flight transaction completes under the old identity
  - [x] ports refuse during the drain and accept again after
  - [x] an invalid candidate is rejected and relaying continues
  - [x] a start failure rolls back
  - [x] reservations are all resolved
  - [x] process_restart_required is reported
  - [x] a second request while one is pending is Busy
- [x] the gate on both builds; docker compose up -d --build; a manual docker kill -s HUP; docker stop

### Phase 2 — endpoints: read and reload, plus the secret check — **done**
- [x] GET /config: YAML or JSON; ETag and headers; 409 for a literal secret, and 409 config_unparseable for a file that is not YAML
- [x] POST /reload: validate, then 422 if invalid, 409 if a reload is in progress, otherwise 202 written before the listener closes
- [x] src/config/secrets.rs, not src/admin/: the check is about the document and lifecycle needs it too. It comes with a test that pins the heuristic to the schema's field names, and a test that the shipped configs are clean.
- [x] Startup and reload log a WARN for each literal secret path (in lifecycle::run, so first start, reload and rollback are all covered)
- [x] AdminState.reload: Option<ReloadControl>; each endpoint returns 503 reload_unavailable without it
- [x] tests/support/lifecycle.rs, shared by reload.rs and control_api.rs: the Harness and a raw HTTP client that reads to EOF
- [x] tests/control_api.rs, 6 tests:
  - 401s;
  - the file byte for byte with its ETag, and file_differs_from_running after an edit;
  - 409 without echoing the value;
  - 202 in full and then applied;
  - the admin port closed while draining;
  - 422 with no restart
- [—] **Dropped:** extending D-055's no-"@" test to /config. The file legitimately carries operator-written addresses (identity.envelope_from, sender rules). The rule is about **recipients**, and /config carries none.
- [—] **Not tested over HTTP:** the 409 reload_in_progress answer. The window between the 202 and the listener closing is too short to hit reliably. The state machine behind it is tested directly (reload.rs, a_second_request_while_one_is_pending_is_refused_as_busy).

### Phase 3 — endpoints: writes, warnings and deployment — **done** (awaiting commit)
- [x] admin.config_writable (default false). It needs no §4.2 rule of its own: it is a bool. The manual example goes in with phase 4's chapter.
- [x] src/config/patch.rs: set, remove and append. JSON Pointer with ~0 and ~1, plus a `key=value` segment to pick a list entry by name. It refuses an ambiguous name and returns the first failing operation, giving its index and the reason.
- [x] src/admin/config_write.rs: POST /config/validate (YAML body, or JSON {ops}), PUT /config, PATCH /config, POST /config/restore-previous
- [x] Order of checks: 405 if not writable → 428 or 412 (If-Match, quoted or weak) → 400 for a literal secret → 422 for an invalid file → 409 if a reload is in progress → atomic write (temp file, fsync, permissions copied, then rename and a directory fsync) with <file>.prev → 202. With ?reload=false the answer is 200 and reload_required.
- [x] **The diff is withheld when either side holds a literal secret** (`diff: null`, `diff_withheld: true`). The first version echoed the refused value in a `+` line, and the test caught it. The current file is checked too, so a `-` line can't return what GET /config refuses to serve. A mutation check confirmed the test detects it.
- [x] Warnings (structural_warnings, a pure function, unit-tested):
  - a route's warmup changed (D-026);
  - a ramp group's schedule, advance or started changed;
  - a ramp, route or ramp group added or removed (a rename shows as both);
  - admin.listen changed;
  - process scope changed.
  - D-057 for a candidate is checked with mutate::exhaustion_for, now parameterised over the store. Only **new** empty chains are reported, not those the running config already has.
- [x] test/compose/writable.yml overlay. config-init seeds a named volume once, from the image's simmer.yaml with config_writable added, then chowns it to 1000. SIMMER_CONFIG points into the volume. An overlay rather than the base file, because the root filesystem is read-only and the rename needs a writable *directory*.
- [x] Tests:
  - tests/control_write.rs, 11 tests: 401, 405, 428, 412, 400 without echo, 422 with every violation, 202 with the file byte for byte and .prev, reload=false, a PATCH by name reaching the wire, the restore round trip, validate (diff, warnings, process scope, invalid), and a D-057 warning for a rename onto a paused name;
  - 7 patch unit tests and 4 config_write unit tests.
- [x] The §12.3 acceptance suite: 5 passed.
- **Found, not fixed (for Rick):** PATCH re-serialises the document, so it loses every comment. On the shipped simmer.yaml the first PATCH takes it from 455 lines to 205. The response says `comments_lost: true` and the diff shows it, but the cost is real.

### Phase 4 — documentation and the spec amendment — **done**
- [ ] D-119 in DECISIONS.md
- [ ] SPEC amendments with markers: §2.2, §2.3, §4.1, §4.2, §9.7 (new), §10.4, §13. **Wording approved by Rick before committing.**
- [ ] the docs/manual/12-admin-api.md section, reference.md, an example config
- [ ] CLAUDE.md: key files, plus the new "bite" (a reload is §10.4's drain followed by a fresh generation)
- [ ] a docs/STATE.md entry

### Phase 5 — simmer-mcp (new repo, `~/git/hs/simmer-mcp`) — **built, awaiting review** (confirmed 2026-12-15)
- [x] the repo scaffold in the house archetype; config; the Dockerfile with the archunit gate
- [x] the OIDC middleware: hs-utils' resource server (JWKS, `aud` = the canonical URL, PRM), then simmer-mcp's gate: the two lists x the two scopes, 401/403/`insufficient_scope` (M-001, M-002)
- [x] clients/simmer.rs: every endpoint; `X-Simmer-Comment: by:<email>` on each call; the restart poll (M-005)
- [x] 23 tools (the plan's 27 less the routing shortcuts other than the schedule, which `simmer_patch_config` covers by name addressing, plus `simmer_whoami`); tools/list filtered by permission; the instructions. No MCP resource: `simmer_get_config` serves the same purpose.
- [x] tests: 17 unit; 29 architecture guards, each family mutation-checked; 10 e2e against the compose stack (access, and mail redirected and measured)
- [ ] a manual Claude Code session (DCR through hs-login-controller is not exercised by the tests)

- [x] **Requested 2026-12-15:** the observation stack, `docker-compose.yml` in simmer-mcp:
  - simmer, built from this repo, with its config in a writable volume;
  - Mailpit warming and Mailpit overflow;
  - an OTel collector feeding Jaeger;
  - simmer-mcp behind Caddy;
  - login through Kratos (email and password only), Hydra and hs-login-controller, with the login page served by simmer-mcp (M-003).

  The e2e suite measures redirection in the Mailpit counts and finds each reload in Jaeger by its `config.sha256`.

## 8. SPEC.md wording — approved and applied 2026-12-15

Drafted in phase 4, approved by Rick, and applied to `SPEC.md` verbatim. Kept here as the
record of what was approved. Each block says where it went and what it replaced.

**§2.2, replacing the last bullet ("No hot config reload. Configuration changes require a restart."):**

> - **No hot config reload.** A configuration change takes effect through a *reload*: §10.4's
>   drain of every listener, the admin port included, followed by a fresh start from the
>   configuration file, in the same process. Nothing is swapped under a transaction in flight,
>   so one transaction always runs under one configuration (§1.1). `logging`, `telemetry` and
>   `admin.metrics` are fixed for the life of the process, and a `${VAR}` reference resolves
>   against the process environment, which a reload keeps: changing any of these, or rotating a
>   secret, is still a restart. *(Amended 2026-12-15 — was "Configuration changes require a
>   restart." See `DECISIONS.md` D-119.)*

**§2.3, a third item under "Two operational constraints" (and "Two" becomes "Three"):**

> 3. **Each instance reloads its own file.** §9.7's reload acts on one process. Keeping several
>    instances' files the same is the job of whatever writes them; `GET /config` reports the
>    file's hash and the hash it was loaded from, so skew is visible. Item 1 applies to a reload
>    exactly as to a rolling deploy. *(Added. See `DECISIONS.md` D-119.)*

**§4.1, the example's `admin:` block becomes:**

> ```yaml
> admin:                                 # optional; no listen => no admin port (§9)
>   listen: "127.0.0.1:8080"
>   auth_token: "${SIMMER_ADMIN_TOKEN}"
>   metrics: true                        # default false; or { enabled, idle_timeout } (§9.1)
>   config_writable: false               # default false; may §9.7 rewrite this file
> ```

**§4.2, its title "Startup validation" becomes "Validation", and a paragraph is added after the list:**

> A reload (§9.7) runs the same validation on the file **before** anything drains. A file that
> fails it is refused with every violation, and the running configuration carries on
> untouched. A configuration that validates but cannot start (a port in use, the database
> unreachable) is replaced by the previous one, which is started again. A likely secret
> (§9.7) holding a literal rather than a `${VAR}` reference is a warning here, not a
> violation. *(Added. See `DECISIONS.md` D-119.)*

**§4.2, two items added to the list:**

> - `admin.listen` is set and no admin credential is configured. *(Was unconditional. See
>   `DECISIONS.md` D-120.)*
> - `admin.auth_token`, `admin.tokens`, `admin.metrics` enabled, or `admin.config_writable` is
>   set without `admin.listen`: there is no admin port for it to apply to. *(Added. See
>   `DECISIONS.md` D-120.)*

**§9.7, new, after §9.6:**

> ### 9.7 Configuration API
>
> On the admin port, behind the bearer token of §9.3, with every request logged at `INFO`
> with the acting token's identifier.
>
> - `GET /config` — the configuration file as written, `${VAR}` references unresolved. Its
>   sha256 is the `ETag`. `?format=json` adds the hash the running configuration was loaded
>   from, the reload generation, and the last reload's requester, outcome (`applied`,
>   `rejected`, `failed_rolled_back`), violations or error, and drain time.
> - `POST /reload` — validate the file (§4.2) and answer `422` with every violation, or
>   `202`, then reload: every listener, this one included, closes once the `202` has been
>   written, the process drains as §10.4 describes, and starts again from the file. `SIGHUP`
>   does the same. One reload at a time; a second is `409`.
> - `POST /config/validate` — what a candidate file, or a set of operations on the current
>   one, would do: violations, a diff, and warnings. Writes nothing.
> - `PUT /config`, `PATCH /config`, `POST /config/restore-previous` — only with
>   `admin.config_writable`. Each requires `If-Match` with the file's current hash (`428`
>   without it, `412` if stale), is refused `422` if the result would fail §4.2, writes the
>   file atomically keeping the previous version, and reloads. `PATCH` takes `set`, `remove`
>   and `append` operations addressed by JSON Pointer, with `key=value` selecting a list entry
>   by name; it re-serialises the file and does not keep its comments.
>
> **Secrets are references, and the API never returns one.** A likely secret — a password,
> token, key or hash, `database.url`, a `telemetry.headers` value — must be exactly one
> `${VAR}` reference. `GET /config` on a file holding a literal answers `409` naming the
> fields and returns no configuration; a write of one is `400`; and no diff is returned when
> either side holds one.
>
> Warnings never block a write: a schedule change that waits for the day boundary (D-026), a
> chain the change would leave with no eligible route (§10.3), a ramp, route or ramp group
> added or removed (state is kept by name, so a rename starts its ramp again), the admin port
> moving, and a section that needs a process restart. *(Added. See `DECISIONS.md` D-119.)*

**§9, a paragraph under the heading, before §9.1:**

> The control plane is served on the admin port, which exists only when `admin.listen` is set.
> Without it there is no metrics endpoint, no read or write API, no dry run and no configuration
> API, and a reload is `SIGHUP` only. *(Added. See `DECISIONS.md` D-120.)*

**§9.3, one sentence at the end:**

> The configuration itself is read and changed through §9.7. *(Added. See `DECISIONS.md`
> D-119.)*

**§10.4, title "Shutdown" becomes "Shutdown and reload", and a paragraph is added at the end:**

> A reload (§9.7) runs the same sequence, from "stop accepting" to "drain pools", on every
> listener including the admin port, and then starts again from the configuration file instead
> of exiting. While it runs, every port refuses connections: an SMTP client sees a transient
> failure and retries. *(Added. See `DECISIONS.md` D-119.)*

**§12.2, replacing "Health check hits `/health`.":**

> The container's health check reads a heartbeat file the process writes every five seconds,
> and passes while it is fresh and the process is not stuck starting or reloading. It needs no
> port, so it works without an admin port and stays healthy through a reload. It does not
> check the database: a restart does not fix a database outage. *(Amended 2026-12-15 — was
> "Health check hits `/health`", which the image had not done since phase 1: it called
> `/healthcheck`, liveness only. See `DECISIONS.md` D-120.)*

**§9.1, two metrics added to the list, and §9.6, a sentence under what is exported:**

> - `simmer_config_generation` (gauge) and `simmer_config_reloads_total{outcome,changed}`
>   (counter). *(Added. See `DECISIONS.md` D-121.)*

> Every configuration load and every reload is a log record with an `event` attribute,
> `simmer.config.loaded` or `simmer.config.reload`, naming the configuration by its file's
> sha256 and saying whether it changed. Never the configuration itself. *(Added. See
> `DECISIONS.md` D-121.)*

**§13, a new item:**

> 15. The configuration API and in-process reload (§9.7); the admin port made optional, and the
>     heartbeat health check (§12.2). *(Added. See `DECISIONS.md` D-119, D-120.)*

**Not amended, deliberately:** §9.2 (no read endpoint carries a recipient, and `/config`
carries none, though it does carry operator-written sender addresses), §9.5 (logging is
unchanged), and §12.2 (the container is still read-only; the writable volume is a deployment
choice, documented in the manual).

## 7. Progress log

Newest last. One entry per sitting: what landed, the commit, what was verified, and what is next.

- **2026-12-15** — Design settled (§2) over a long planning conversation. This document was created. Phase 1 confirmed.
- **2026-12-15** — **Phase 1 done** on branch feature/control-api; committed after the Deps commit.
  - **Code:**
    - src/lifecycle.rs (new);
    - src/config/reload.rs (new);
    - main.rs is now process setup plus lifecycle::run;
    - tests/reload.rs (new).
  - **Verified:**
    - **Postgres build:** full cargo test with no failures (771 lib tests plus every integration binary); clippy -D warnings clean; fmt clean.
    - **SQL Server build:** the full suite, with no failures, against simmer-mssql-db; clippy clean.
    - **Mutation check:** with stop_accepting.cancel() removed from drain, the in-flight test fails at the "SMTP port is closed during the drain" assertion.
    - **Compose stack:**
      - docker compose up -d --build came up healthy.
      - docker kill -s HUP produced "reload complete (D-119)" with generation 2 and drain_ms 0, and the container stayed healthy.
      - docker stop ended with "shutdown complete" and exit code 0.
  - **Not verified:**
    - the §12.3 acceptance suite (due in phase 3);
    - a reload under real load.
  - **Found, not ours:** cargo deny check failed on advisories that predate this branch. **Fixed the same day; see the next entry.**
  - **Notes for later phases:**
    - Log lines from startup and shutdown now have the target simmer::lifecycle instead of server. Only the final "shutdown complete" line is still logged under server.
    - ReloadState.addrs exists for tests that bind port 0, and is #[serde(skip)].
  - **Next:** phase 2, which starts with a short plan and Rick's confirmation.
- **2026-12-15** — **cargo deny fixed** at Rick's request, in its own "Deps:" commit, which comes before phase 1.
  - **Upgrades:**
    - serde_json 1.0.151 → 1.0.157 (RUSTSEC-2026-0649, -0650, -0659);
    - url 2.5.8 → 2.5.9, with form_urlencoded 1.2.3 (RUSTSEC-2026-0592);
    - serde, serde_core and serde_derive 1.0.229 → 1.0.230, and pin-project-lite 0.2.17 → 0.2.19, because the old versions were yanked.
  - **chrono's "unmaintained" notice (RUSTSEC-2026-0543)** is ignored in deny.toml, with a reason. No fixed version exists. chrono is the house DateTime<Utc> type and sqlx's own time dependency, so replacing it is a migration of its own.
  - **Verified:**
    - cargo deny check is clean on both feature sets;
    - Postgres: 1556 tests passed and 0 failed;
    - SQL Server: 1334 passed and 0 failed;
    - clippy is clean on both.
  - **For phase 4:** deny.toml's reason for ignoring unsafe-libyaml (RUSTSEC-2024-0449) says the config is "read once at startup". After D-119 it is also read on a reload, and in phase 3 a body arrives through the authenticated admin API. Update the wording so the reason is still true.
- **2026-12-15** — **Phase 2 done.**
  - **Verified:**
    - **Postgres:** 1568 passed, 0 failed. **SQL Server:** 1346 passed, 0 failed.
    - clippy, fmt and deny are clean on both builds.
    - **Mutation check:** with the secret check skipped, the literal-secret test fails, and its failure message shows the password that would have been served.
    - **Compose stack:**
      - GET /config without a token gives 401; with the token, 200 YAML with the ETag and generation 1.
      - POST /reload with X-Simmer-Comment gives 202 "restart initiated".
      - GET /config?format=json then shows generation 2, outcome applied, requested_by default and drain_ms 0, and the container stays healthy.
  - **Next:** phase 3, which starts with a short plan and Rick's confirmation.
- **2026-12-15** — **Phase 3 done**, not yet committed.
  - **Verified:**
    - **Postgres:** 1590 passed, 0 failed. **SQL Server:** 1368 passed, 0 failed.
    - clippy, fmt and deny are clean on both builds.
    - The §12.3 acceptance suite: 5 passed.
  - **Compose with the writable overlay:**
    - validate, then PATCH /server/hostname, gave 202 and generation 2 applied;
    - restore-previous gave 202 and generation 3 applied, with the file back to the original sha;
    - both writes logged "configuration file written (D-119)" with the actor, action, comment and from/to sha.
  - The local stack was put back to plain afterwards. The simmer_config volume is left in place; remove it with `docker volume rm simmer_config`.
  - **Dependency:** similar 3.3.0 (Apache-2.0, with no dependencies of its own), recorded in LICENSES.md §11.
- **2026-12-15** — **Phase 3 committed** as dddaed4. **Phase 4, step 1 done:**
  - D-119 in DECISIONS.md;
  - the manual: 12-admin-api.md gains "The configuration" (with how the token is checked), 14-operations.md gains "Reloading the configuration", plus reference.md and starter.yaml;
  - CLAUDE.md: the key files and a ninth bite;
  - STATE.md;
  - the deny.toml reason, the docker-compose.yml comment and the simmer.yaml header.
  - **A fix found while writing the manual:** PATCH used axum's `Json` extractor. A malformed body got 415 or 422, before the writable and If-Match checks, and 422 reads as "invalid configuration". It now parses in the handler and answers 400 in its turn, and a test covers it.
  - **Step 2:** the SPEC.md wording is drafted in §8 above and awaits Rick's approval.
- **2026-12-15** — **D-120 added in phase 4**, at Rick's request.
  - The admin port is off unless `admin.listen` is set. Settings that configure a missing port are §4.2 violations.
  - The bare `server healthcheck` reads a heartbeat file (`/tmp/simmer.health`, overridden by `SIMMER_HEALTH_FILE`). A process-scope task writes it every 5 s. It is healthy when fresh (< 30 s) and not stuck starting or draining (< 120 s). `healthcheck deps` and `healthcheck <host>` are still HTTP.
  - **Tests:** 7 heartbeat and argument unit tests; 3 validation tests; 2 lifecycle tests (no admin port, then relay and SIGHUP-style reload; the heartbeat beats `draining` through a reload and is removed at stop); a unit test for the warning when `admin.listen` is removed.
  - The §8 spec draft now covers §4.1, §4.2, the §9 preamble and §12.2. §12.2 already diverged: it said `/health` while the image called `/healthcheck`.
- **2026-12-15** — **D-121 added**, at Rick's request: `simmer.config.loaded` and `simmer.config.reload` events carrying the file's sha256, generation and `config.changed`; `simmer_config_generation` and `simmer_config_reloads_total{outcome,changed}`. Test: tests/telemetry.rs, over the in-memory exporter (startup, unchanged reload, changed reload, refused reload), with a mutation check. Draft §8 gains §9.1/§9.6 lines.
- **2026-12-15** — **Phase 4 done.**
  - Rick approved the §8 wording, and it was applied to SPEC.md verbatim.
  - The §12.2 claim was checked first: git history shows the image has called `/healthcheck` since phase 1 (9805fa1).
  - CLAUDE.md's amendment list now includes 2026-12-15.
  - Committed with D-120 and D-121.
  - **Next:** phase 5, simmer-mcp, including the requested compose stack. It starts with a plan and Rick's confirmation.
- **2026-12-15** — **Phase 5 built** in `~/git/hs/simmer-mcp` (uncommitted, not pushed).
  - **Simmer changes made for it:**
    - D-121's events are also spans (3e87345);
    - the §9.3 mutations record `X-Simmer-Comment` (370cd1e).
  - **Login stack:** Kratos (email and password only), Hydra and hs-login-controller, with the login page in simmer-mcp, as Rick suggested.
  - **E2E suite, 10 of 10 passing.** Against the compose stack it covers:
    - 401 with resource metadata;
    - outsider 403;
    - a read-only user without write tools;
    - step-up for a read token;
    - pause and resume, then allowance, each redirecting measured mail;
    - patch, reload and restore-previous, rerouting mail, with the reload span found in Jaeger;
    - an invalid patch changing nothing;
    - a literal secret refused without being echoed.
  - **Still open:**
    - a manual Claude Code session through DCR;
    - hs-login-controller's own OTel export.
  - **Next:** Rick's review, then commit the new repo.
