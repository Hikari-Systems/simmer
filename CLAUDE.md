# CLAUDE.md — simmer

Guidance for AI assistants working on this codebase.

## What this is

An SMTP relay facade that applies a domain reputation warm-up ramp. It sits
between an application and real SMTP providers, selects an outbound route by
quota state, rewrites the message identity to match, forwards synchronously, and
maps the downstream reply back on the same connection.

`docs/SPEC.md` is **authoritative**. Read the relevant section before changing
anything, and **do not amend it on your own initiative** — record divergences in
`DECISIONS.md` and put the question to the spec's author.

It *has* been amended once, on 2026-08-11, when five such questions were answered:
§2.2, §2.3, §4.1, §4.2, §5.6, §6.3, §9.1 and §13 all carry the results, each with a
marker saying what it used to say. The rule that came out of it: **a divergence
becomes a spec amendment only when its question has been put to the author and
answered.** Everything else stays a `DECISIONS.md` entry. See "The spec
settlements (after phase 10)" for what changed and what was deliberately left
alone. The same rule produced the 2026-09-17 amendment for the link proxy
(§5.7, and the sections D-083 lists), after O-13 was put to the author, and the
2026-09-21 one for `header_rewrites` (§6.1 step 5a, §6.2, and the sections D-089
lists), after O-16 was, and the same day's for thread affinity (§3.2 step 2a,
§7.4's one exception to "overshoot is not acceptable", and the sections D-090
lists), after O-17 was. And the same day's for the partial ramp (§3.2 step 3c′,
§7.2, and the sections D-091 lists), which the author asked for directly. And the
2026-09-23 one for the end-of-data rule (§5.5, §9.1 and §10.3), after O-18 was —
see D-095. And the 2026-09-24 one for named ramps (§3.4 and §5.8, new, and the
sections D-099 lists), which the author asked for directly; it re-defers O-14 and
O-15 explicitly. And the 2026-10-06 one for per-group downstreams (§3.1, §3.3,
§8.3, and the sections D-112 lists), which the author asked for directly; it
raises O-20. And the 2026-10-16 one for the no-overflow ramp (§3.1, §3.2 step 4,
§4.1, §4.2 and §9.1 — D-113), which the author asked for in HIK-431. And the
2026-10-22 one for recipients in the trace export (§4.1, §4.2, §9.6 — D-114),
which the author asked for directly; §9.5 and stdout are unchanged. And the
2026-11-13 one for volume-gated advancement (§7.2's **step**, separate from the
day index — D-115) and for sticky partial ramps (the day index left the hash —
D-117), both asked for directly; and O-21, settled the same day as D-118 — an `auto`
share keeps a stored, hashed **membership** of who it mailed, a deliberate exception to
§7.3's "no record of every address mailed" that the author accepted knowingly. And
the same day's for **ramp groups** (§3.4's one exception to "ramps share nothing", and
the sections D-116 lists), asked for directly. And the 2026-12-15 one for the
**configuration API and in-process reload** (§2.2, §2.3, §4.1, §4.2, §9, §9.1, §9.3, §9.6,
§9.7 new, §10.4, §12.2, §13 — D-119, D-120, D-121), asked for directly: a reload is a
whole drain and a whole start, the admin port is off unless `admin.listen` is set, and
the container's health probe reads a heartbeat file.

## The four things that will bite you

1. **This is not an MTA.** No spool, no queue, no retry scheduler, no DSN
   generation. If you find yourself designing message persistence, stop. The only
   persistence is quota state and recipient-frequency events. The `DATA` buffer
   (§8.1) spills to tmpfs and is explicitly *not* durable.

2. **The cutover invariant (§1.1) outranks convenience.** Simmer is temporary, so
   its output must always be exactly expressible as application-side config.
   Rewrites are absolute assignments, never relative transformations, and they
   are stable under repetition. Identity fields (`envelope_from`, `From:`,
   `Sender:`, `Message-ID:`) must be stable with no override; other headers can be
   exempted only by declaring them in `unstable_headers`.

   Since phase 4 this is **enforced**, not just documented: `config::validate`
   runs the real rewrite engine against a synthetic probe at startup and refuses
   to boot on a violation. It caught one in `SPEC.md`'s own §4.1 example
   configuration, which the spec's author has since confirmed was the example's
   fault and not the rule's — the example is now corrected (D-036).

   Stability is necessary and **not sufficient** for `envelope_from`: its domain
   must additionally be a **literal** (D-069). `bounce@{{original.envelope_from.domain}}`
   is perfectly stable and still refused, because a route whose domain varies per
   message warms nothing while its quota row reads like a healthy ramp. The rule is
   about the domain only — a templated local part is §6.6's business, not this
   rule's, and widening it would ban legitimate constructions.
   Three corollaries when working in `src/rewrite/`: a header the route does not
   name keeps its **original bytes** (D-039); anything derived from the message
   gets escaped at the substitution boundary, never afterwards (D-038); and since
   phase 5 the same applies to the body, as **spans** — a `text/*` part no
   `body_rewrites` pattern matched is never decoded and re-encoded, so it keeps
   its original bytes too (D-043). Re-encoding is not the identity, so never
   widen what gets re-encoded.

3. **Never emit a reply that makes a client record permanent state.** §14.1. A
   `550` puts a deliverable recipient on suppression lists that outlive Simmer by
   years. Chain exhaustion is `451`. When adding any new failure path, apply this
   test to it — that is how the §10.1 `5xx` mapping came to be split by stage
   (`DECISIONS.md` D-008).

   It has exactly one carve-out, and §10.3 now spells out why: §5.5's end-of-data
   rule answers `554` on a smuggling-shaped payload (D-095). The test's literal
   form — "were Simmer removed, the client would never see this reply" — is true
   of it. What the rule protects is Simmer's own *transient* state escaping into
   systems that outlive it, and a malformed message is not transient. Apply that
   distinction, not the literal sentence, and if a new path seems to need the same
   carve-out, say so out loud rather than assuming it.

4. **A transaction carries exactly one recipient** (D-047). §5.6's
   `single_recipient_only` switch and §13's phase 9 splitting are gone, not
   deferred: collapsing several per-recipient outcomes into SMTP's single reply
   either drops mail silently or records one recipient's failure against the
   others. A second `RCPT TO` is `452`, unconditionally. Confirmed by the spec's
   author and **now what §5.6 itself says**; `docs/RECIPIENTS.md` is the long-form
   reasoning. O-8 and O-9 remain struck through as *dissolved* — D-047 removed the
   case each was about, so neither was ever answered.

Also: quota increments on downstream `2xx` only, via the §7.4 reserve/send/commit
protocol — and so do §7.3's recipient-frequency events, in the same transaction.
There is no failover between routes on downstream failure — falling through would
emit under the wrong identity and corrupt the ramp. §7.3 is the opposite: over
threshold makes a route ineligible so the message *steers* to the next link, and a
chain with none left is §10.3's `451`, never a drop.

And since phase 7, a fifth that is really the third applied to §9: **the control
plane must not lie and must not leak.** A read that reported the configured
schedule where the row says otherwise misleads an operator at the moment they are
diagnosing (D-026, and `admin/view.rs` reports both plus a `drift` flag). A gauge
only written by a relayed message reports yesterday under today's labels (D-056,
so `/metrics` recomputes them). A `/routes` or `/quota` response carrying a
recipient or a recipient key would undo §7.3's whole reason for hashing — there is
a test asserting no read endpoint emits so much as an `@`. And a mutation cannot
change the *class* of reply: a pause and a zero allowance both end at §10.3's
`451`, which is the point, but they can make every message on a chain get it, so
every mutation reports which chains it just emptied (D-057).

And a sixth, which is the third applied to §8.3: **a pooled connection must not
turn Simmer's optimisation into somebody's deferral — or into a duplicate.** A
downstream that reaped an idle connection gives EOF on the first command of the
reused conversation, and reporting that like any other failure manufactures a
`451` for a perfectly deliverable recipient. So `client::relay` retries **once**,
and the three conditions on it are each load-bearing (D-068): only on a *reused*
connection, only on a *protocol* error — not a timeout, not a rejection — and
**never at `FinalDot`**, which is §10.2's window where a retry sends the message
twice. If you widen any of the three, work out which of those two failures you
have just chosen. Relatedly, `max_connections` is a bound held for the whole
checkout rather than a socket cache (D-067): a cache satisfies three of §8.3's
four clauses and leaves the downstream unprotected, which is the clause worth
having.

And a seventh, from phase 11, which is §5.3 and §1.1 together: **the sender ACL
gates acceptance and never routing** (D-071). `smtp::acl` answers "may this user
present this identity?" and can only refuse; nothing it knows reaches
`routing::`. If a grant ever picked a chain, the outbound identity would depend on
who authenticated, which no application-side config can express. There is a test
that two users granted one identity produce byte-identical output — keep it
passing. **One amended exception** (D-099, §5.3): `grants.ramps` decides whether
an `X-Simmer-Ramp` header is honoured, and so which *ramp* a message is routed
in. It is not part of the ACL — it never refuses, a header it does not permit is
ignored — and within a ramp the rule above holds unchanged. Do not widen it into
anything that picks a chain or a route. Alongside it, the `STARTTLS` injection check in `session::starttls` is the
**one** place the pipelining rule above is overridden: bytes buffered behind
`STARTTLS` drop the connection rather than being answered. Do not "fix" it to keep
the session in step, and do not reset `auth_failures` in the handshake reset
(D-070).

And an eighth, from D-085, because it is exactly what a future reader will
misjudge: **the capture is not a spool, and the way it is not is structural.**
If you add an outcome field, a retry count, a "pending" state, or any read path
from `capture::` into `relay::`, you have built the thing §2.2 forbids. The
record is written *before* the relay precisely so it cannot know what happened —
which is also what lets `on_error: defer` answer `451` honestly, since nothing
has been relayed yet. Move the capture after the relay and that `451` becomes a
duplicate delivery on the client's retry (§10.2, D-068); that was the first
draft, and D-085 records why it was wrong. `server replay` delivers mail twice on
purpose; never point it at production. Two more things about it that are easy to get wrong. **The flush policy is a
bound on records, not on bytes** (D-088): ten buffered lines or 500 ms of quiet,
with the writer's one-second tick as the backstop for the trickle the idle rule
cannot bound. Widen any of the three and `tail -f` on the current bucket — the
first thing anyone does with this — stops keeping up. And
**`simmer_capture_disk_bytes` has two writers on purpose** (F17): the writer adds
what each flush pushed, so the gauge is live, and the retention sweeper *sets* it
from the directory, so eviction shows and the increments' drift is bounded by one
interval. Keep both. An increment-only gauge climbs and never comes down; a
sweeper-only gauge reads 0 for the first hour, which is what F17 was.

`docs/CAPTURE.md` is the long form.

And a ninth, from D-119, which is §1.1 and the control plane's honesty together:
**a reload is a whole drain and a whole start, and nothing in between.** A
generation (`lifecycle.rs`) is everything `main.rs` used to build, the admin port
included, and a reload is §10.4's drain of it followed by a fresh one from the
file. Do not make any piece "hot": a config swapped under a transaction in flight
breaks one-transaction-one-configuration, and a listener kept open across the gap
answers from a half-built process. The `202` is written *before* the admin
listener closes (axum graceful shutdown), so do not move the signal ahead of the
response. Validation runs before the drain, so an invalid file never interrupts
anything; a generation that fails to start rolls back to the previous good one.
`logging`, `telemetry` and `admin.metrics` are process scope and cannot reload,
nor can a `${VAR}`'s value. And **the configuration API never returns a secret
value**: likely secrets must be `${VAR}` references (`config::secrets`), `GET
/config` refuses a file holding a literal, and the diff is withheld when either
side holds one — the first draft echoed a refused password in a `+` line. Anything
new that returns configuration text goes through the same check. And **every
replaced configuration is archived before it is replaced** (D-122): a write
archives the file, a reload the running text, and an archive that cannot be
written refuses the change — never "warn and carry on", which is the one thing
asked for that `.prev` alone could not promise.

## Build and run

```sh
docker compose up -d simmer-db   # tests/quota*.rs need a real Postgres
export DATABASE_URL=postgres://simmer:simmer@127.0.0.1:5433/simmer

cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
cargo deny check
docker compose up -d --build     # the real gate; do not skip
```

**There are two builds, and CI checks both** (D-084). The default is Postgres.
The SQL Server build is `--no-default-features --features mssql` on every cargo
command, against a SQL Server named by `MSSQL_URL`:

```sh
docker compose --profile mssql up -d simmer-mssql-db
export MSSQL_URL='server=tcp:127.0.0.1,1434;user id=sa;password=Simmer-dev-1!;TrustServerCertificate=true'
cargo test --no-default-features --features mssql
cargo clippy --all-targets --no-default-features --features mssql -- -D warnings
cargo deny --no-default-features --features mssql check
```

A change behind `QuotaStore` goes into **both** stores, and into
`tests/store_conformance/` first. **Lock order** (D-116): any transaction that
touches a `ramp_group_usage` row and a `quota_usage` row takes the **group row
first** — reserve, commit, release, the sweeper. Invert it anywhere and the
conformance interleaving test reports `deadlock detected`; that is also why the
Postgres sweeper is several ordered statements and not one CTE. A race test there must warm its pools and
start behind a barrier: contenders that each open a fresh connection never
overlap, and the test then passes with the lock removed. That happened once
already (D-084).

**Anything that builds the shipped image must pass `--target runtime`.** The
Dockerfile's last stage is `acceptance` (it builds on `runtime`, so it has to come
after it), and an unpinned `docker build` produces the *last* stage — which is the
loadgen, not the server. `docker-compose.yml`'s `app` service pins it; a
deployment pipeline would have to as well.

`SIMMER_CONFIG` overrides the config path (default `simmer.yaml`).

**The test tiers can all run with the capture on**, and it is not the soak's:
`SIMMER_CAPTURE=on` makes `tests/compose/stack.rs` layer `test/compose/capture.yml`
onto whatever stack is running and point `app` at a generated config twin.
`test/config/Dockerfile` builds those twins by appending the single
`test/config/capture.block.yaml` to every tier config, so none of them is
committed and none can drift. A stack reading its config from the image rather
than the config volume — the acceptance tier — has no twin, and asking to capture
it fails saying so rather than running uncaptured.

`SIMMER_OTEL=on` does the same for D-111's export: `test/compose/otel.yml` points
both instances at the dummy collector, and the `.otel` twin appends
`test/config/telemetry.block.yaml`. The two combine (`.capture.otel.yaml`).

The T4 soak also runs against the SQL Server build with `SOAK_BACKEND=mssql`
(`test/compose/mssql.yml`, against Express). `docs/SOAK.md` §11 is what that
found.

The `server` binary has three subcommands, each a no-op unless it is `argv[1]`
and each running before the config is read: `hash-password`, `healthcheck`, and
`replay` (D-086). `replay` is the only one that needs the runtime. The bare
`healthcheck` reads D-120's heartbeat file and nothing else; the admin port is
optional and off unless `admin.listen` is set, so never make the probe need it.

The §12.3 acceptance suite runs against its own stack and is **not** in
`cargo test` — it needs Docker and a couple of minutes of container restarts:

```sh
docker compose -f docker-compose.yml -f test/compose/acceptance.yml --profile acceptance up -d --build
cargo test --test acceptance -- --ignored --test-threads=1
```

Run it after any change to `src/rewrite/`, the quota walk or the config schema.
It is the only tier that proves both arrangements of §1.1 produce byte-equal
output. `docs/ACCEPTANCE.md` is the topology; `DECISIONS.md` D-042 is what bites —
in particular, **every** compose invocation must carry `SIMMER_WARMUP_STARTED`, or
compose silently re-creates `app` at the default warm-up instant mid-test and the
suite measures the wrong day while appearing to pass.

## Key files

```
src/config/mod.rs        the §4.1 schema; every struct is deny_unknown_fields.
                         `Route::target(group)` is the ONE answer to "which MTA" —
                         an override replaces `downstream` WHOLE, never merged (D-112)
src/config/validate.rs   §4.2 — accumulates ALL violations, never short-circuits
src/config/interpolate.rs  ${ENV_VAR}, over the parsed tree not the raw text
src/routing/sender_match.rs  §5.4 — wildcard precedence, first match wins
src/smtp/session.rs      §5.2 state machine; PIPELINING means never drop buffered input —
                         except behind STARTTLS, where it means drop the connection (D-070)
src/smtp/mod.rs          §5.1 listeners: one per port, one shared session bound and CIDR check.
                         Sessions live in a JoinSet so §10.4 can await relays before
                         releasing (D-106); the hard stop is observed in `session.rs`
src/smtp/tls.rs          §5.1's certificate. `load` is what §4.2 AND the listener call —
                         one function, so they cannot disagree. notAfter read by hand
src/smtp/acl.rs          §5.3's grants (D-071). Refuses; never routes
src/smtp/reply.rs        EVERY reply Simmer can emit. Adding a 5xx here is a decision
src/smtp/buffer.rs       §8.1 — transient, tmpfs above 1 MiB. Not a spool
src/downstream/outcome.rs  §10.1 + D-008, as data. The §14.1 test lives in its tests
src/downstream/client.rs   the outbound conversation; §10.2's ambiguity is in `deliver`.
                         The ONE retry lives here and is bounded by three conditions
src/downstream/pool.rs   §8.3 — max_connections is a SEMAPHORE, not a cache (D-067).
                         One pool per DOWNSTREAM: (ramp, route, override group) (D-112)
src/rewrite/mod.rs       §6.1's order of operations. The order is not arbitrary
src/rewrite/template.rs  §6.3's variables, parsed. An unknown one is fatal (D-034)
src/rewrite/encode.rs    RFC 2047/5322 conformance. EVERY function is idempotent
src/rewrite/headers.rs   an untouched header keeps its ORIGINAL BYTES (D-039)
src/rewrite/mime.rs      §6.4's structure, as byte RANGES into the body (D-043)
src/rewrite/body.rs      §6.4 itself. No match means no re-encode — that is the point
src/rewrite/header_rules.rs  §6.2's header_rewrites (D-089). Matched on
                         the RFC 2047-DECODED value; a header no rule changes keeps its bytes
src/rewrite/transfer.rs  quoted-printable and base64, each with a matching encoder
src/rewrite/charset.rs   four charsets, by hand. Anything else is "unknown" (D-044)
src/rewrite/stability.rs §6.6's property; `validate.rs` runs it at startup. The
                         body half is `body::Rules::fixed_point_violation` (D-046)
src/relay.rs             decide → reserve → rewrite → relay → commit/release (§7.4).
                         The session hands over an OWNED message (D-110). Not a spool:
                         nothing stores or reads one back
src/preflight/mod.rs     §6.7 — the three checks, the registry, the interval loop.
                         A route with NO report is eligible: fail open (D-064)
src/preflight/resolver.rs  the DNS leg, behind a trait. A TXT record's strings are
                         CONCATENATED — every real DKIM key arrives split
src/frequency/mod.rs     §7.3 — normalisation, the keyed hash, the rolling window
src/frequency/sweeper.rs §7.3's eviction. Hourly; not started if nothing needs it
src/quota/postgres.rs    the §7.4 protocol. The row lock is what makes it correct
                         `commit` also records §7.3's events, in ONE transaction
src/quota/day.rs         §7.2 elapsed-duration day index; NEVER calendar arithmetic
src/quota/advance.rs     D-115 — the STEP, which indexes the schedule. NOT the day index:
                         the day keys the row, the step picks the allowance. PURE;
                         `quota::position` is the ONE entry point everything calls. The
                         basis is the PLANNED allowance, never §9.3's override.
                         D-116's ramp group reuses `decide` unchanged:
                         `quota::group_position` is ITS one entry point, called
                         once per walk. Before `started` a group caps nothing
src/routing/domain_group.rs  §3.2 step 2 — literal, then MX suffix (D-100). DNS NEVER
                         defers: a failed or slow lookup is the catch-all. One shared
                         `Grouper` (Engine::groups) so walk, early check and dry run agree
src/routing/ramp_select.rs  §5.8 (D-099) — which ramp. PURE: the session, the §5.4
                         early check and the dry run all call `select`. An unusable
                         header is IGNORED and counted, never a refusal; the header
                         is stripped (§6.5) whatever became of it
src/routing/chain.rs     §3.2 step 3 — the walk. Headroom check and reserve are ONE op.
                         ONE ordered `CHECKS` list; the real walk, dry run and early
                         check are `Mode`s of it (D-109). `now` comes from the caller.
                         A grouped WARMING route reserves on its ramp group too
                         (D-116): group checked first, `group_quota` steers.
                         Overflow never touches the group
src/routing/thread.rs    §3.2 step 2a (D-090) — thread affinity. A REORDERING plus two
                         exemptions for the pinned route only: no §7.3 threshold, and
                         an ordinary reservation first, then `over_cap` past the cap
src/routing/partial.rs   §3.2 step 3c′ (D-091, D-097) — `schedule.share`. A KEYED
                         HASH, not a dice roll, so dry run and every instance agree.
                         NO DAY in the hash (D-117): a recipient's draw is fixed for the
                         ramp, so a non-decreasing list never drops anyone it ramped.
                         A list is indexed by the D-115 STEP. Under `auto` the
                         share falls as well as rises, so D-118 keeps MEMBERS:
                         a recipient committed on the route is offered it whatever
                         the share. Membership answers the share ONLY — never the
                         cap, §7.3 or pause. Written in commit's transaction
                         (`commit_recording`), read only when the share refuses
                         Past a list's end the share is 1, NOT a cap's repeated last
                         value. `mode: auto` computes the share from the day's row
                         and the clock instead: `auto_share` is the arithmetic and
                         has no clock or config lookup in it, `share_for_group` is
                         the ONE entry point the walk, the dry run and /routes all
                         call. `fill_by` is under 1 on purpose and `tail` is what
                         makes a ramp finish — a floor cannot
src/models/ramp_group_usage.rs  D-116's group row: `quota_usage` with the route and
                         domain group taken out. Locked BEFORE the route row, always
src/routing/partial_members.rs  D-118's sweeper. A route's members go TOGETHER,
                         `member_retention_days` after its LAST commit — never per
                         row, which would drop the recipients mailed least often
src/models/partial_ramp_member.rs  D-118's rows: a 16-byte keyed hash over a
                         DOMAIN-SEPARATED input, so it never joins `recipient_event`
src/metrics.rs           §9.1 counters, the recorder, and every `# HELP` line. The
                         recorder exists only with `admin.metrics` (D-093): off, every
                         `metrics::` call is a no-op and /metrics is a 404
src/telemetry/mod.rs     §9.6 (D-111) — the optional OTLP/gRPC export. Off unless
                         `Config::telemetry()` says so. OBSERVES ONLY: never add trace
                         context to relayed mail or link-proxy requests (§1.1), and
                         nothing on the message path may wait on an export
src/telemetry/recipient.rs  D-114 — `telemetry.recipients`, decided in ONE place. Set on
                         the OTel span via OpenTelemetrySpanExt, NEVER as a `tracing`
                         field: stdout prints the current span's fields on every line
src/telemetry/metrics.rs the §9.1 facade bridged to OTel, fanned out beside Prometheus
                         by `metrics::install_with`. Gauges keep a cell per series
                         because the facade's increments are relative (F17)
src/alloc_stats.rs       D-092 — jemalloc's counters to a file for the soak. Behind the
                         `alloc-stats` feature, which NO published image enables
src/models/recipient_event.rs  §7.3's rows. A key is 16 bytes and never plaintext
src/models/instance_config.rs  §7.3's salt: insert-if-absent, then read (D-050)
src/db/mod.rs            the backend switch: one per build, never both (D-084)
src/db/postgres.rs       sqlx pool + migrations
src/db/mssql.rs          tiberius over bb8. A connection is `broken` for the
                         whole of every call and cleared only on success
src/quota/mssql.rs       §7.4 over SQL Server. UPDATE WITH (UPDLOCK, SERIALIZABLE)
                         + IF @@ROWCOUNT = 0 INSERT is the row lock; never MERGE
migrations-mssql/        the same schema in T-SQL. BIN2 collation on every key
tests/store_conformance/ §11's contract, run against both backends
src/hash_password.rs     `server hash-password`. Reads stdin, never argv
src/capture/mod.rs       D-085 — the optional debugging capture. WRITE-ONLY: it
                         exposes no read method, so nothing in the delivery path
                         can consult it. Off unless `capture:` is configured
src/capture/record.rs    the JSONL schema. It carries NO outcome and no derived
                         state, and a test asserts the key set exactly
src/capture/writer.rs    one task behind a bounded queue. `try_send`, never
                         `send().await` — awaiting it would make a slow disk into
                         backpressure on the relay. D-088's flush policy and the
                         bytes each flush reports to the disk gauge (F17)
src/capture/bucket.rs    the 10-minute filename. A record's `at` is ALWAYS inside
                         the bucket its file names; that is what replay rests on
src/capture/replay.rs    `server replay` (D-086). A DUPLICATE-DELIVERY machine by
                         design (§10.2) that spends the target's quota a second
                         time (§7.4). `--confirm` is not optional
src/capture/client.rs    the replay's SMTP client. NOT `downstream/client.rs` — no
                         pool, no route, no D-068 retry — and NOT loadgen's: it
                         cannot express a misbehaviour mode, which is why it may
                         ship in the runtime image
src/link_proxy/mod.rs    §5.7 (D-083) — the optional HTTP link forwarder. The
                         forwarding is axum-reverse-proxy's; the listener, the
                         no-store rule and the query-free logging are ours
src/link_proxy/rewrite.rs  Location / Set-Cookie back to the public name, and the
                         path prefix undone. Exact upstream match only
src/admin/view.rs        §9.2's projections. The row wins over the schedule (D-026)
src/admin/auth.rs        §9.3's token. Reads need it too (D-055); named (D-053)
src/admin/mutate.rs      §9.3. Every mutation says which chains it just emptied
src/admin/dryrun.rs      §9.4 over the REAL engine. It reserves and counts nothing
src/lifecycle.rs         D-119 — the generation loop: start, drain, reload, roll back.
                         Also D-120's heartbeat task, process scope so it beats through
                         a reload
src/healthcheck.rs       the probe. Bare: the heartbeat file (D-120). deps/host: HTTP
                         PROCESS scope (subscriber, recorder, signals) is built once in
                         main.rs; EVERYTHING else, the admin port too, is a generation
src/config/reload.rs     which sections a reload cannot apply, compared on RAW text
src/config/secrets.rs    D-119's likely-secret check. A test pins it to the schema's
                         field names: a new secret-looking field fails until decided
src/config/patch.rs      PATCH's set/remove/append. JSON Pointer + `key=value` by name
src/config/archive.rs    D-122 — every replaced configuration archived FIRST: a write's file,
                         a reload's running text. A failed archive REFUSES the change.
                         Write-only: nothing reads an entry back or serves it
src/admin/config_api.rs  GET /config and POST /reload. The 202 precedes the close
src/admin/config_write.rs  validate, PUT, PATCH, restore-previous: If-Match, secrets,
                         §4.2, atomic write + .prev. NO diff over a literal secret
tests/reload.rs          D-119's loop: in-flight transactions, rollback, busy, ports
tests/control_api.rs     GET /config and POST /reload on the real admin listener
tests/control_write.rs   every write status code; a refused write changes no byte
tests/support/lifecycle.rs  the whole-process harness and a raw HTTP client
src/bin/loadgen.rs       the acceptance suite's sender; NOT in the shipped image
tests/support/mod.rs     the scripted fake downstream (§12.3)
tests/rewrite_stability.rs  §6.6 as a proptest. It found two real bugs; keep it
tests/frequency.rs       §7.3 against real Postgres, and through the relay
tests/quota_multi_instance.rs  TWO pools, one database. Why D-007's reason was
                         wrong, and what the §7.3 race actually costs (D-061)
tests/preflight.rs       §6.7 through the walk. A strict failure STEERS; a chain
                         with none left is 451 on the wire, never a 5xx
tests/pool.rs            §8.3 counted from the DOWNSTREAM's side — accepted
                         connections and command lines, never the pool's own view
tests/downstream_overrides.rs  D-112 against TWO fake downstreams: the override
                         picks the MTA, never the identity, and never falls back
tests/ingress_tls.rs     §5.1/§5.3 end to end. Every handshake VERIFIES against a
                         per-test CA (support::TestPki); an unverified one proves little
tests/partial_ramp.rs    D-091 through the real walk; dry run agrees per recipient
tests/ramp_groups.rs     D-116 through the real walk: the shared cap steers, the route
                         cap is still `quota`, a pinned reply passes both, two pools race
tests/admin_api.rs       §9. Pins dry run against the REAL walk, step for step
tests/metrics_endpoint.rs  §9.1. Its own binary — one global recorder per process
tests/metrics_idle.rs    D-093's counter expiry. Its own binary, for the same reason
tests/link_proxy.rs      D-083 on the wire: raw client, recording upstream
tests/telemetry.rs       D-111 over in-memory exporters: the span tree, and that NO
                         recipient address is exported. Its own binary (global subscriber)
tests/telemetry_recipients.rs  D-114 per mode, AND that stdout never sees the address.
                         Its own binary: its spans carry recipients on purpose
tests/telemetry_compose.rs  D-111 against the acceptance stack's dummy collector
tests/acceptance.rs      §12.3 against real mail servers; behind --ignored
simmer.acceptance.yaml   the acceptance stack's config (D-042)
docs/manual/             the user manual. README.md and DOCKERHUB.md are short and link
                         here, so a behaviour change belongs in the manual chapter too
tests/manual_examples.rs every docs/manual/examples/*.yaml must load, and the recipient
                         hash vectors must match what D-114 exports
docs/DEVELOPMENT.md      building, testing, CI and releasing (moved out of the README)
```

## House pattern

Storage follows the hikari-systems Rust data-service pattern: runtime `sqlx`
queries (never `query_as!`, which needs a live `DATABASE_URL` at compile time and
breaks the Docker build), `models/<entity>.rs` free functions over `&PgPool`
returning `anyhow::Result`, plain-SQL migrations applied by `sqlx::migrate!` at
startup, idempotent baselines, `TIMESTAMPTZ` + `DateTime<Utc>`.

It deliberately diverges elsewhere — YAML config rather than the `config.json`
layering, axum rather than actix, JSON logging rather than the house `logging::init`,
the pool built from a URL rather than a `DbConfig`. Each divergence is a numbered
entry in `DECISIONS.md` with its reason. See the `hs-rust-data-service` skill for
the unmodified pattern.

**No `unsafe` in this crate** (D-094): `[lints.rust] unsafe_code = "forbid"` in
`Cargo.toml` covers the library, every binary and every test. If something seems
to need `unsafe`, it belongs in a dependency or not at all — ask first.

**`hs-utils` is not a dependency** (D-060). It was one, for a single stdlib-only
function, which now lives in `src/healthcheck.rs` (behaving identically until
D-120, which made the bare probe read a heartbeat file). So the
pattern above is followed by *convention*, not by shared code: there are **no git
dependencies at all**, `deny.toml` has no `allow-git` entry, and adding either is
a decision rather than a Cargo.toml line. Do not reintroduce `hs-utils` to reach
for a helper — copy what is needed and say so in `DECISIONS.md`.

## Working agreement

Build in the phases of `SPEC.md` §13. **Write a short plan at the start of each
phase and wait for confirmation before writing code.** Summarise at the end of
each phase: what changed, what is tested, what is not, and anything the spec did
not cover. Open questions live at the bottom of `DECISIONS.md`; settle the
relevant ones at the start of the phase that needs them rather than guessing.

Test-first for the logic-heavy parts — sender matching and wildcard precedence,
day-index arithmetic, the reservation protocol, template rendering, the reply
mapping table, rewrite stability. That is where the bugs will be and they are all
cheaply testable in isolation.

Raise rather than assume: an ambiguous spec, a constraint that appears to
conflict with another, anything that would need a message persisted beyond its
client connection, or a restrictive dependency licence.
