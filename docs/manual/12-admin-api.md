# The admin API

The admin API is an HTTP API on its own port. It answers health checks, shows
each route's live state, lets you pause routes and adjust allowances without a
restart, runs the dry run, and reads, reloads and changes the configuration.

**It is off unless `admin.listen` is set.** Without it there is no admin port
at all — no API, no `/metrics`, no health endpoints — and a reload is
`docker kill -s HUP` only. The container's health check does not need the
port; see [Operations](14-operations.md#health-checks).

```yaml
admin:
  listen: "0.0.0.0:8080"
  auth_token: "${SIMMER_ADMIN_TOKEN}"
  tokens:                                    # optional, named tokens
    - { name: oncall,    token: "${SIMMER_TOKEN_ONCALL}" }
    - { name: deploybot, token: "${SIMMER_TOKEN_DEPLOY}" }
  metrics: true                              # serve /metrics; default off
  config_writable: false                     # may the API change the file; default off
```

| Key | Default | Meaning |
|---|---|---|
| `listen` | none: no admin port | Where the API listens. Every other key here needs it, and setting one without it is refused |
| `auth_token` | none | A bearer token, recorded as `default` in the audit log |
| `tokens` | none | Named tokens, recorded under their names |
| `metrics` | off | Serve `/metrics`; see [Logs, metrics and OpenTelemetry](11-observability.md#prometheus-metrics) |
| `config_writable` | off | Let the API change the configuration file; see [The configuration](#the-configuration) |

When `listen` is set, at least one token is required, from `auth_token` or `tokens`. No two may share a
name or a secret. Use at least 16 random characters; Simmer warns about shorter
ones. Every token can do everything: there are no read-only tokens.

**Keep the port private.** The API can pause routes, and its read endpoints show
every provider's hostname and the whole routing setup. Publish it on a host only
on loopback (`-p 127.0.0.1:8080:8080`), or keep it on an internal network.

## Endpoints

| Request | Token | Answers |
|---|---|---|
| `GET /health` | no | `200` when Simmer is up and can reach its database, `503` when it cannot |
| `GET /healthcheck` | no | `200` when Simmer is up, without checking the database (`?deps=true` checks it). `server healthcheck deps` uses this; the container's own `HEALTHCHECK` reads a heartbeat file instead |
| `GET /metrics` | no | Prometheus metrics, when `admin.metrics` is on; `404` otherwise |
| `GET /ramps`, `GET /ramps/{ramp}` | yes | Each ramp: its name, whether it is the default, the listeners routing to it, its routes |
| `GET /ramps/{ramp}/routes`, `GET /ramps/{ramp}/routes/{name}` | yes | Each route's configuration and live state |
| `GET /ramp-groups`, `GET /ramp-groups/{name}` | yes | Each [ramp group](08-warmup.md#sharing-a-ceiling-between-ramps): its ramps and schedule, today's step, ceiling, delivered, in flight and headroom, and the day the step was decided from. `GET /ramps/{ramp}` names the ramp's group |
| `GET /quota?ramp=&route=&group=` | yes | Today's counters, filtered. `ramp` is required when there is more than one ramp |
| `POST /ramps/{ramp}/routes/{name}/pause`, `…/resume` | yes | Take a route out of use, or put it back |
| `POST /ramps/{ramp}/routes/{name}/graduate` | yes | Give the route the last value of its schedule from now on |
| `POST /ramps/{ramp}/routes/{name}/allowance` | yes | Override one domain group's cap for the rest of the route's day |
| `POST /quota/reset` | yes | Clear one route and group's counters for today |
| `POST /dryrun` | yes | What would happen to a message, without sending it |
| `GET /config`, `POST /reload` | yes | The configuration file, and reloading it; see [The configuration](#the-configuration) |
| `PUT /config`, `PATCH /config`, `POST /config/validate`, `POST /config/restore-previous` | yes | Changing it |

Send the token as `Authorization: Bearer <token>`. The old paths from before named
ramps (`/routes` and everything under it) answer `410 Gone` with the path that
replaced them, rather than guessing which ramp was meant.

## Reading a route's state

```sh
TOKEN=...
curl -s -H "Authorization: Bearer $TOKEN" localhost:8080/ramps/main/routes/warming | jq
```

The main fields:

| Field | Meaning |
|---|---|
| `status` | `active`, `paused` (by an operator), or `not_started` (`warmup.started` is in the future) |
| `day_index`, `day_started_at`, `day_ends_at` | Which day of the schedule the route is on, and when it started and ends |
| `graduated` | Whether the route has been graduated |
| `advance` | How the route moves along its schedule: `mode` (`threshold` or `auto`), `threshold`, and `source` (`route`, `ramp` or `default`) |
| `groups[]` | One entry per domain group, below |
| `preflight` | The last DNS preflight result, check by check. `null` means nothing has been checked, which is not the same as passing |
| `pool` | Connections: `max_connections`, the current `idle` and `active`, and lifetime `opened`, `reused`, `retired` and `discarded` |
| `downstream_overrides[]` | Each per-group provider, with its own pool |

For each domain group:

| Field | Meaning |
|---|---|
| `scheduled` | What the configuration's schedule says for today |
| `allowance` | The cap actually being enforced today |
| `override` | An allowance override, if one is set |
| `committed` | Messages delivered today |
| `reserved` | Messages being sent right now |
| `headroom` | What is left: `allowance` minus `committed` and `reserved`. `null` means unlimited |
| `drift` | `true` when `allowance` and `scheduled` differ. Normal for the rest of the day after a schedule change, and the first thing to check when the route is not doing what the configuration says |
| `partial_ramp_share` | The share currently offered, or `null` for all |
| `row_exists` | `false` means nothing has been sent on this route and group today, so the numbers are what the first message will start from |
| `step` | The schedule entry `scheduled` comes from. Equal to `day_index` under `advance: auto` |
| `held_days` | How many days this group is behind the calendar because a day fell short |
| `next_allowance_if_met` | Tomorrow's allowance if today delivers enough |
| `previous` | The day today's step was decided from: its `committed`, planned `allowance`, the `required` count, `attainment` and whether it was `met`. `null` under `auto` and on a group's first day |

Reading the pool: `reused` far below `opened` means connections are not lasting
between messages, and a growing `discarded` means the provider is closing them
from its side; lower `idle_ttl`.

## Changing things without a restart

Every change is persisted in the database, so it applies to every instance and
survives a restart. Each is logged at `INFO` with the acting token's name, what
it changed, and the value it replaced, plus the request's `X-Simmer-Comment`
header when it has one. A client acting for a person behind a shared token,
such as simmer-mcp, names the person there. Each response also lists any chains the
change has just left with no eligible route, because a pause can mean every
message on a chain gets `451`.

```sh
H=(-H "Authorization: Bearer $TOKEN" -H 'content-type: application/json')

# Take a route out of use. Its mail goes to the next route in each chain.
curl -s -X POST "${H[@]}" localhost:8080/ramps/main/routes/warming/pause
curl -s -X POST "${H[@]}" localhost:8080/ramps/main/routes/warming/resume

# Let it send 500 to Google today. Lasts until the route's next day begins.
curl -s -X POST "${H[@]}" -d '{"domain_group":"google","allowance":500}' \
  localhost:8080/ramps/main/routes/warming/allowance
# Remove the override:
curl -s -X POST "${H[@]}" -d '{"domain_group":"google","allowance":null}' \
  localhost:8080/ramps/main/routes/warming/allowance

# Jump to the end of the schedule from now on; and back again.
curl -s -X POST "${H[@]}" localhost:8080/ramps/main/routes/warming/graduate
curl -s -X POST "${H[@]}" -d '{"graduated":false}' localhost:8080/ramps/main/routes/warming/graduate

# Clear today's counters for one route and group. Destructive.
curl -s -X POST "${H[@]}" \
  -d '{"ramp":"main","route":"warming","domain_group":"google","confirm":"reset"}' \
  localhost:8080/quota/reset
```

- **Pause** is the tool for "reputation is dropping, stop now". A paused route is
  skipped until resumed.
- **Allowance** sets a cap for today only. An allowance of 0 stops one group
  for the day. It is a temporary adjustment; change the schedule for anything
  lasting.
- **Graduate** pins a warming route to the last value of its schedule, whatever
  day it is on. It does not make it uncapped.
- **Reset** clears today's counters, letting the route send its whole cap again
  today. It needs `"confirm": "reset"` exactly.

## The dry run

The dry run is how to check a configuration before it carries mail. It runs the
real sender matching, chain walk and rewrite on a message you describe, and sends
nothing, reserves nothing and records nothing.

```sh
curl -s -X POST "${H[@]}" localhost:8080/dryrun -d '{
  "envelope_from": "jane@oldbrand.com",
  "from_header": "Jane <jane@oldbrand.com>",
  "recipients": ["bob@gmail.com"],
  "subject": "Your order",
  "body": "Track it at https://oldbrand.com/orders/123"
}' | jq
```

Request fields, all optional except `recipients`:

| Field | Meaning |
|---|---|
| `envelope_from` | The envelope sender. Absent or `null` is the empty sender, `<>` |
| `from_header` | The `From:` value: an address, or `Display Name <address>` |
| `recipients` | The recipient, in a list |
| `subject`, `body` | A subject and plain-text body for the sample message |
| `message` | A complete message, headers and all, instead of the fields above. The only way to test a MIME structure |
| `in_reply_to`, `references` | Header values, to see where a reply would go with [thread affinity](09-thread-affinity.md) |
| `include_message` | `true` to return the whole rewritten message |
| `ramp` | The ramp to use. Or give `listener` (an address from `server.listeners`), `auth_user` and `ramp_header`, and the dry run chooses the ramp the way a real session would |

The answer gives the ramp and how it was chosen, the sender rule matched, the
chain, and for the recipient:

- `domain_group`, and `domain_group_basis`: `literal`, `mx:<host>`, `fallback` or
  `fallback:mx-unavailable`;
- `evaluation`: every route in the chain, and why it was or was not chosen;
- `selected`, and which provider (`downstream`) it would go to;
- `would_reply`: the reply the application would get;
- `outbound`: the rewritten envelope sender and headers, and each
  `body_rewrites` and `header_rewrites` pattern with how many times it matched,
  **including the ones that matched nothing**. That is usually the answer to
  "why is my rewrite not working".

The walk it shows is the same code the real relay runs, checked by the test
suite step for step.

## The configuration

Simmer's configuration is a file, and the file is the only place it lives. The
admin API can read it back and reload it whenever the admin port is on, and
change it if you also allow that. A
*reload* is a restart without the process exiting: Simmer checks the file,
drains exactly as it does on `docker stop`, then starts again from the file.

```yaml
admin:
  listen: "0.0.0.0:8080"
  auth_token: "${SIMMER_ADMIN_TOKEN}"
  config_writable: true                      # allow PUT/PATCH; default false
  config_archive_dir: /var/lib/simmer/archive  # default: <config file>.archive
  config_archive_keep: 100                   # default: keep every version
```

| Request | Answers |
|---|---|
| `GET /config` | The file as written, `${VAR}` references and all. `?format=json` adds what is running |
| `POST /reload` | Reload the file as it is now: `202`, or `422` with every problem |
| `POST /config/validate` | What a candidate would do, without writing anything |
| `PUT /config` | Replace the file and reload. Needs `config_writable` |
| `PATCH /config` | Change parts of the file and reload. Needs `config_writable` |
| `POST /config/restore-previous` | Put back the version before the last write, and reload. Needs `config_writable` |

All of them need the token, like every other endpoint except the health checks.

### How the token is checked

The token comes from `Authorization: Bearer <token>` (the word `Bearer` in any
case). It is compared against every token in `auth_token` and `tokens`, in
constant time and without stopping at the first match, so the time taken says
nothing about which token came close. No token, or a wrong one, is `401` with
`WWW-Authenticate: Bearer realm="simmer"`, logged at `WARN` with the path, and
counted in `simmer_admin_auth_failures_total`. A token that matches is known by
its name — `default` for `auth_token` — and that name is what the audit log
records for every reload and write.

### Secrets must be references

Every likely secret in the file — passwords, tokens, `database.url`,
`telemetry.headers`, anything named `*_key` or `*_hash` — must be exactly one
`${VAR}` reference. That is what lets the API return the file at all:

- `GET /config` on a file holding a literal secret answers `409 literal_secret`
  with the paths and no YAML.
- A write holding one is `400 literal_secret`, and nothing is written.
- A diff is never shown when either side holds one.
- Startup and `POST /reload` only warn, so a file edited by hand still runs.

A reload keeps the process's environment, so **a reload cannot change a secret's
value**. Rotating one is still a container restart.

### Reading it

```sh
curl -s -i -H "Authorization: Bearer $TOKEN" localhost:8080/config
```

The `ETag` is the file's sha256, which a write must send back. The
`X-Simmer-Generation` header counts reloads from 1, and
`X-Simmer-Reload-Outcome` gives the last one's result. With `?format=json`:

| Field | Meaning |
|---|---|
| `yaml` | The file, or `null` if it holds a literal secret |
| `file_sha256`, `loaded_sha256` | The file now, and the file the running configuration came from |
| `file_differs_from_running` | The file has been changed since it was loaded |
| `file_has_literal_secrets`, `literal_secret_paths` | See above |
| `generation`, `loaded_at`, `state` | `state` is `starting`, `running` or `draining` |
| `reload` | The last reload: `requested_by`, `requested_at`, `outcome`, `error`, `violations`, `drain_ms`, `process_restart_required` |

### Reloading

```sh
curl -s -X POST -H "Authorization: Bearer $TOKEN" -H 'X-Simmer-Comment: new schedule' \
  localhost:8080/reload
```

Simmer checks the whole file first. If it is invalid the answer is `422
invalid_config` with every problem, and nothing restarts. If it is valid the
answer is `202`:

```json
{"status": "restart initiated", "generation": 2, "file_sha256": "…",
 "admin_listen": "0.0.0.0:8080", "process_restart_required": []}
```

and then **every port closes**, this one included, while Simmer drains and starts
again. Poll `GET /healthcheck` at `admin_listen` (it may have moved) until it
answers, then read `GET /config?format=json` for the `outcome`:

| Outcome | Meaning |
|---|---|
| `applied` | The new configuration is running |
| `rejected` | The file was invalid; the old one never stopped |
| `failed_rolled_back` | The new configuration could not start (a port in use, the database unreachable); the previous one is running again, and `error` says why |

`SIGHUP` (`docker kill -s HUP`) does the same, logging the result. A second
reload while one is under way is `409 reload_in_progress`. `logging`,
`telemetry` and `admin.metrics` cannot change without a process restart: a
reload that changes them goes ahead and lists them in `process_restart_required`.

### Changing it

Writes need `admin.config_writable: true`, and a writable *directory* for the
file — Simmer writes a temporary file beside it and renames it into place. In a
read-only container that means a volume; [Operations](14-operations.md#changing-the-configuration-through-the-api)
has the Compose setup.

Every write sends `If-Match` with the `ETag` it read, so it cannot overwrite a
change it has not seen:

```sh
ETAG=$(curl -s -o /dev/null -D - -H "Authorization: Bearer $TOKEN" localhost:8080/config \
  | awk 'tolower($1)=="etag:" {print $2}' | tr -d '\r')

# Replace the whole file.
curl -s -X PUT "${H[@]}" -H "If-Match: $ETAG" -H 'content-type: application/yaml' \
  --data-binary @simmer.yaml localhost:8080/config

# Change one value. List entries can be picked by name.
curl -s -X PATCH "${H[@]}" -H "If-Match: $ETAG" localhost:8080/config -d '{
  "ops": [{"op": "set", "path": "/ramps/main/routes/name=warming/warmup/schedule/default",
           "value": [50, 100, 200, 400]}],
  "comment": "slower start"
}'
```

A PATCH operation is `set` (create or replace), `remove`, or `append` (to a
list). Paths are JSON Pointers — `/` between keys, `~1` for a `/` inside one —
and a segment `key=value` picks the one list entry with that key, so
`routes/name=warming` does not depend on the route's position. A name that
matches nothing, or more than one entry, is refused.

**PATCH loses the file's comments**, because it rewrites the file from its parsed
form; the answer says `comments_lost: true`. To keep them, edit the text and
`PUT` it.

The checks run in this order, and the first to fail answers:

| Answer | Meaning |
|---|---|
| `405 config_not_writable` | `admin.config_writable` is off |
| `428 if_match_required` | No `If-Match`; the answer carries the current `file_sha256` |
| `412 stale` | The file has changed since that `ETag`; read it again |
| `400` | A PATCH operation failed (the message names it), or the body is not `{"ops": […]}` |
| `400 literal_secret` | A likely secret is not a `${VAR}` reference |
| `422 invalid_config` | The configuration is invalid; every problem is listed |
| `409 reload_in_progress` | A reload is under way; nothing was written |
| `500 config_backup_failed` | The version being replaced could not be archived; nothing was written |
| `202` | Written and reloading, as for `POST /reload` |
| `200` | Written, not reloaded, with `?reload=false`; `POST /reload` when ready |

Every answer from the secret check onwards carries what the change would do:
`diff` (unified, against the file), `warnings`, `process_restart_required`,
`violations` and `written`. `POST /config/validate` returns the same, given a
YAML body or a `{"ops": […]}` body, and writes nothing — so try a change there
first. The warnings never block anything:

- a route's or ramp group's warm-up changed: a domain group that has already sent
  today keeps today's allowance, and the change applies from its next day;
- a ramp, route or ramp group was added or removed. Simmer keeps state by name,
  so **a rename starts the warm-up again** from day 0;
- `admin.listen` moves, so the API comes back somewhere else;
- a section that needs a process restart changed;
- a chain would be left with no route able to carry mail, so every message on it
  would be answered `451`.

### The archive

Every configuration that is replaced is archived first — by a write, the file it
replaces; by a reload, the running configuration it replaces, so a file edited by
hand still has its previous version kept. Each version is one file in
`admin.config_archive_dir` (default `<config file>.archive`, beside the file),
named `<UTC timestamp>-<sha256 prefix>.yaml`, so `ls` lists them oldest first.
`admin.config_archive_keep` keeps the newest N; without it, every version is
kept. A write's answer names its entry in `archived`.

**A change whose predecessor cannot be archived is refused**: `500
config_backup_failed` from a write or `POST /reload` (SIGHUP logs it), with the
file and the running configuration untouched. Simmer warns at startup when the
directory cannot be written. In the shipped image, whose root filesystem is
read-only, point `config_archive_dir` at a writable volume if the configuration
file itself is not on one — otherwise every reload is refused.

The archive is never served by the API: an outgoing file can hold a literal
secret. Read it on the host.

The previous version is also kept as `<file>.prev`. `POST /config/restore-previous`
(with `If-Match`) puts it back through the same checks and reloads; `404
no_previous` if nothing has been written yet. Every write is logged at `INFO`
with the token's name, the comment (`X-Simmer-Comment`, or `comment` in a PATCH
body) and the sha256 before and after.

## Examples

```sh
# Why is mail to Google deferring?
curl -s -H "Authorization: Bearer $TOKEN" 'localhost:8080/quota?ramp=main&group=google' | jq

# Which day is each route on, and how much is left?
curl -s -H "Authorization: Bearer $TOKEN" localhost:8080/ramps/main/routes \
  | jq '.routes[] | {name, status, day_index, groups: [.groups[] | {domain_group, allowance, committed, headroom}]}'
```
