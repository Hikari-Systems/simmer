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

### Phase 4 — documentation and the spec amendment — todo
- [ ] D-119 in DECISIONS.md
- [ ] SPEC amendments with markers: §2.2, §2.3, §4.1, §4.2, §9.7 (new), §10.4, §13. **Wording approved by Rick before committing.**
- [ ] the docs/manual/12-admin-api.md section, reference.md, an example config
- [ ] CLAUDE.md: key files, plus the new "bite" (a reload is §10.4's drain followed by a fresh generation)
- [ ] a docs/STATE.md entry

### Phase 5 — simmer-mcp (new repo) — todo
- [ ] the repo scaffold in the house archetype; config; the Dockerfile with the archunit gate
- [ ] the OIDC middleware: the audience URL, the email claim or userinfo, the two lists, scopes, 401/403 semantics, protected-resource metadata
- [ ] clients/simmer.rs: one call per endpoint; the reload-and-poll helper
- [ ] the 27 tools, tools/list filtered by permission, the resource, the instructions
- [ ] tests: architecture plus a mutation run; scope and access against a test issuer; tool integration against the compose stack
- [ ] a manual Claude Code session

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
