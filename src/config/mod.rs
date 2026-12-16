//! Configuration: the `SPEC.md` §4.1 schema, `${ENV_VAR}` interpolation (§4), and
//! startup validation (§4.2).
//!
//! Format is YAML per §4, *not* the hikari-systems `config.json` + `/sandbox`
//! layering used by the data services. See `DECISIONS.md` D-004 for why.
//!
//! Every struct is `deny_unknown_fields`. §2.2 says there is no hot reload, so a
//! typo'd key would otherwise sit silently in the file until someone wondered why
//! a setting had no effect — and for a component whose whole job is to *not*
//! exceed a limit, "the limit you set was ignored" is the worst failure mode
//! available.

pub mod archive;
pub mod duration;
pub mod interpolate;
pub mod patch;
pub mod reload;
pub mod secrets;
pub mod validate;

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

pub use validate::{Violation, ViolationList};

// ---------------------------------------------------------------------------
// Root
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub database: Database,
    /// D-120 — absent, or with no `listen`, there is no admin port at all.
    #[serde(default)]
    pub admin: Admin,
    #[serde(default)]
    pub logging: Logging,

    /// §5.7 (D-083) — the optional HTTP forwarder for tracking and unsubscribe
    /// links. Absent means no listener and nothing started.
    #[serde(default)]
    pub link_proxy: Option<LinkProxy>,

    /// D-085 — the optional message capture sink. Absent means nothing is
    /// written and no task is started.
    ///
    /// A **debugging mode**, not a spool: see `src/capture/mod.rs` for the four
    /// properties that keep that true, and `DECISIONS.md` D-085 for what it
    /// costs against §7.3.
    #[serde(default)]
    pub capture: Option<Capture>,

    /// §9.6 (D-111) — optional OTLP export of traces, metrics and logs. Absent,
    /// `enabled: false`, or an empty `endpoint` all mean nothing is exported and
    /// no exporter is built; read it through [`Config::telemetry`], which is the
    /// one place that rule lives.
    #[serde(default)]
    pub telemetry: Option<Telemetry>,

    /// §7.3. The spec defaults this to "the `google` group's domains", which
    /// couples behaviour to a configuration-defined group name that may not
    /// exist. Made explicit instead — see `DECISIONS.md` D-010.
    ///
    /// Global, not per ramp (D-099): it is a fact about mailbox providers, not a
    /// routing policy, and two ramps disagreeing about it would make one wrong.
    #[serde(default = "default_dot_insensitive_domains")]
    pub dot_insensitive_domains: Vec<String>,

    /// §5.8 (D-099) — the ramp a message is routed in when neither its listener
    /// nor a usable `X-Simmer-Ramp` header names one. Must name an entry of
    /// `ramps` (§4.2).
    pub default_ramp: String,

    /// §3.4 (D-099) — every routing profile, in document order.
    pub ramps: Ramps,

    /// §3.4 (D-116) — shared daily ceilings across ramps, in document order.
    /// Absent is none: every ramp then shares nothing, as before D-116. Each
    /// member ramp also carries its group as [`Ramp::ramp_group`], filled in by
    /// [`from_str`], so the walk never looks it up.
    #[serde(default)]
    pub ramp_groups: RampGroups,
}

fn default_dot_insensitive_domains() -> Vec<String> {
    ["gmail.com", "googlemail.com"]
        .into_iter()
        .map(String::from)
        .collect()
}

// ---------------------------------------------------------------------------
// ramps (§3.4, D-099)
// ---------------------------------------------------------------------------

/// §3.4 — one complete, isolated routing profile: everything §3.2 consults.
///
/// These fields were top-level keys before D-099 and moved here unchanged.
/// Route and domain-group names are scoped to the ramp.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ramp {
    /// The key it was declared under in `ramps`. Filled in by [`Ramps`]'
    /// deserialiser, never read from the document.
    #[serde(skip)]
    pub name: String,

    pub domain_groups: Vec<DomainGroup>,
    pub senders: Vec<SenderRule>,

    /// §3.2 step 1. Required unless `strict_senders` is true (§4.2).
    #[serde(default)]
    pub default_chain: Option<Vec<String>>,
    #[serde(default)]
    pub strict_senders: bool,

    /// §3.1, §3.2 step 4 (D-113) — let this ramp run with no overflow route.
    /// Off by default, and then §4.2's "the default chain ends in an overflow
    /// route" holds unchanged. On, a message that finds no eligible route is
    /// answered by this ramp's no-overflow policy (a permanent `550`, or the
    /// black hole if `black_hole_allowed`) instead of `exhausted_chain_reply`.
    #[serde(default)]
    pub allow_no_overflow_route: bool,

    /// D-113 — with `allow_no_overflow_route`, answer `250` and discard a message
    /// that finds no eligible route instead of rejecting it. Off by default;
    /// refused (§4.2) unless `allow_no_overflow_route` is on and
    /// `strict_senders` is off.
    #[serde(default)]
    pub black_hole_allowed: bool,

    /// §3.2 step 2a (D-090) — walk the route that emitted a message ID this
    /// message refers to first. Off by default. When on, §4.2 requires every
    /// route in every chain to set a `Message-ID:` with a literal domain, and
    /// those domains to differ within each chain.
    #[serde(default)]
    pub thread_affinity: bool,

    /// §10.3. Not shown in the §4.1 example; a policy about the whole ramp
    /// rather than about one route.
    #[serde(default)]
    pub exhausted_chain_reply: ExhaustedChainReply,

    /// §7.2 (D-115) — how this ramp's warming routes move along their
    /// schedules, unless a route's own `warmup.advance` says otherwise. Absent
    /// is [`Advance::default`]: volume-gated at 0.9.
    #[serde(default)]
    pub warmup_advance: Option<Advance>,

    pub routes: Vec<Route>,

    /// D-116 — the ramp group this ramp belongs to, if any: a copy of the
    /// `ramp_groups` entry that lists it, filled in by [`from_str`] and never
    /// read from the document. §4.2 refuses a ramp listed by two groups.
    #[serde(skip)]
    pub ramp_group: Option<RampGroup>,
}

/// `ramps:` — a YAML mapping from name to [`Ramp`], kept in document order so
/// that validation reports, `/ramps` and anything else that lists them agree
/// with the file.
#[derive(Debug, Clone, Default)]
pub struct Ramps(pub Vec<Ramp>);

impl Ramps {
    pub fn iter(&self) -> std::slice::Iter<'_, Ramp> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&Ramp> {
        self.0.iter().find(|r| r.name == name)
    }
}

impl<'de> Deserialize<'de> for Ramps {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Ramps;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping from ramp name to its routing profile")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Ramps, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some((name, mut ramp)) = map.next_entry::<String, Ramp>()? {
                    for route in &mut ramp.routes {
                        route.ramp = name.clone();
                        // D-115: resolve the advance rule once, here, so nothing
                        // downstream has to know there were three places to look.
                        if let Some(w) = route.warmup.as_mut() {
                            w.advance_source = match (w.advance, ramp.warmup_advance) {
                                (Some(_), _) => AdvanceSource::Route,
                                (None, Some(a)) => {
                                    w.advance = Some(a);
                                    AdvanceSource::Ramp
                                }
                                (None, None) => AdvanceSource::Default,
                            };
                        }
                    }
                    ramp.name = name;
                    out.push(ramp);
                }
                Ok(Ramps(out))
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

// ---------------------------------------------------------------------------
// ramp_groups (§3.4, D-116)
// ---------------------------------------------------------------------------

/// D-116 — one shared daily ceiling over the **warming** routes of several
/// ramps. The one piece of state member ramps share: §3.4's "ramps share
/// nothing" holds for everything else.
///
/// The ceiling is a schedule of its own, walked exactly as a route's is: day
/// index from `started` by §7.2's elapsed-duration arithmetic, a step decided
/// by [`Advance`] (D-115), and the final value repeating.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RampGroup {
    /// The key it was declared under. Filled in by [`RampGroups`]' deserialiser.
    #[serde(skip)]
    pub name: String,
    /// Member ramps. A ramp is in at most one group (§4.2).
    pub ramps: Vec<String>,
    /// RFC 3339; day 0 of the group's schedule. Before it the group is not in
    /// force and caps nothing (D-116).
    pub started: chrono::DateTime<chrono::Utc>,
    /// Daily ceilings, one per step; the final value repeats. Signed so that a
    /// negative value is §4.2's to refuse, with a path, rather than serde's.
    pub schedule: Vec<i64>,
    /// D-115's rule, applied to the group's own row. Absent is the default:
    /// volume-gated at 0.9.
    #[serde(default)]
    pub advance: Option<Advance>,
}

impl RampGroup {
    /// The ONE answer to "how does this group advance".
    pub fn advance(&self) -> Advance {
        self.advance.unwrap_or_default()
    }

    /// The ceiling at `step`, the final value repeating past the end. `None`
    /// only for an empty schedule, which §4.2 refuses.
    pub fn allowance_at(&self, step: i64) -> Option<i64> {
        let last = self.schedule.len().checked_sub(1)?;
        let i = usize::try_from(step.max(0)).unwrap_or(usize::MAX).min(last);
        Some(self.schedule[i].max(0))
    }

    pub fn has_ramp(&self, ramp: &str) -> bool {
        self.ramps.iter().any(|r| r == ramp)
    }
}

/// `ramp_groups:` — a mapping from name to [`RampGroup`], in document order.
#[derive(Debug, Clone, Default)]
pub struct RampGroups(pub Vec<RampGroup>);

impl RampGroups {
    pub fn iter(&self) -> std::slice::Iter<'_, RampGroup> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&RampGroup> {
        self.0.iter().find(|g| g.name == name)
    }

    /// The first group listing `ramp`. §4.2 refuses a second.
    pub fn of_ramp(&self, ramp: &str) -> Option<&RampGroup> {
        self.0.iter().find(|g| g.has_ramp(ramp))
    }
}

impl<'de> Deserialize<'de> for RampGroups {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RampGroups;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping from ramp group name to its shared ceiling")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RampGroups, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some((name, mut group)) = map.next_entry::<String, RampGroup>()? {
                    group.name = name;
                    out.push(group);
                }
                Ok(RampGroups(out))
            }

            // `ramp_groups:` with nothing under it is YAML null: no groups.
            fn visit_unit<E: serde::de::Error>(self) -> Result<RampGroups, E> {
                Ok(RampGroups::default())
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// §10.3 — `451` by default. See §14.1: Simmer must not emit a reply that causes
/// a client to record permanent state about a recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
pub enum ExhaustedChainReply {
    #[default]
    #[serde(rename = "451")]
    Temporary,
    #[serde(rename = "550")]
    Permanent,
}

// ---------------------------------------------------------------------------
// server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// §5.1. One entry per port, each with its own TLS and AUTH policy — 25, 465
    /// and 587 have genuinely different rules and one switch cannot express them
    /// (D-070). Replaced `listen`, which `validate::removed_keys` still names.
    pub listeners: Vec<ListenerConfig>,
    /// Used in the EHLO banner and `Received:` headers (§6.1 step 8), and the
    /// name the §5.1 certificate is expected to cover.
    pub hostname: String,
    pub max_message_bytes: u64,
    /// §5.5's recipient ceiling. Vestigial since D-047: a transaction may carry
    /// exactly one recipient, so no value above 1 is reachable. Kept because
    /// §4.1 mandates the key; §4.2 warns when it is set above 1.
    pub max_recipients: usize,
    pub max_concurrent_sessions: usize,
    pub allowed_cidrs: Vec<String>,
    pub timeouts: ServerTimeouts,
    /// §5.1's certificate. Required when any listener's `tls` is not `off`.
    #[serde(default)]
    pub tls: Option<ServerTls>,
    pub auth: Auth,
}

/// One inbound listener (§5.1).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerConfig {
    /// `host:port`; validated as a `SocketAddr` in §4.2.
    pub address: String,
    /// Absent means the port's RFC default — see [`ListenerConfig::tls_mode`].
    #[serde(default)]
    pub tls: Option<IngressTls>,
    /// Absent means the port's RFC default — see [`ListenerConfig::auth_mode`].
    #[serde(default)]
    pub auth: Option<IngressAuth>,
    /// §5.1, §5.8 (D-099) — port affinity: mail arriving here is routed in this
    /// ramp. Absent: the `X-Simmer-Ramp` header, or `default_ramp`.
    #[serde(default)]
    pub ramp: Option<String>,
    /// §5.8 (D-099) — let a permitted `X-Simmer-Ramp` header override `ramp`.
    /// Default false: the affinity wins. Meaningless, and refused, without one.
    #[serde(default)]
    pub header_overrides_affinity: bool,
}

/// §5.1 inbound TLS, per listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressTls {
    /// Plaintext only; `STARTTLS` is not advertised.
    Off,
    /// `STARTTLS` advertised and accepted; a client may decline it.
    Starttls,
    /// `STARTTLS` advertised; nothing but `EHLO`, `NOOP`, `RSET`, `QUIT` and
    /// `STARTTLS` itself is served until the handshake completes (RFC 3207 §4).
    StarttlsRequired,
    /// TLS from the first byte. Never advertises `STARTTLS` (RFC 8314 §3.3).
    Implicit,
}

impl IngressTls {
    pub fn as_str(self) -> &'static str {
        match self {
            IngressTls::Off => "off",
            IngressTls::Starttls => "starttls",
            IngressTls::StarttlsRequired => "starttls_required",
            IngressTls::Implicit => "implicit",
        }
    }

    /// Whether a session on this listener can ever be encrypted.
    pub fn can_encrypt(self) -> bool {
        self != IngressTls::Off
    }
}

/// §5.3, per listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressAuth {
    /// `AUTH` is not advertised, and the command is `503`.
    Disabled,
    /// Advertised when usable; an unauthenticated session may still send.
    Optional,
    /// `MAIL FROM` before a successful `AUTH` is `530 5.7.0`.
    Required,
}

impl IngressAuth {
    pub fn as_str(self) -> &'static str {
        match self {
            IngressAuth::Disabled => "disabled",
            IngressAuth::Optional => "optional",
            IngressAuth::Required => "required",
        }
    }
}

impl ListenerConfig {
    fn port(&self) -> Option<u16> {
        self.address
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|a| a.port())
    }

    /// The effective TLS mode: the configured one, or the port's RFC default.
    ///
    /// 465 is RFC 8314 submissions, implicit TLS. 587 is RFC 6409 submission,
    /// which with a certificate available means `STARTTLS` before anything else.
    /// Everything else — 25 included — defaults to `off`, which is what Simmer
    /// did before listeners existed, so a config naming only an address keeps
    /// its old meaning.
    pub fn tls_mode(&self) -> IngressTls {
        self.tls.unwrap_or(match self.port() {
            Some(465) => IngressTls::Implicit,
            Some(587) => IngressTls::StarttlsRequired,
            _ => IngressTls::Off,
        })
    }

    /// The effective AUTH mode: the configured one, or the port's RFC default.
    /// 465 and 587 are submission ports and require it; 25 is transfer, where
    /// RFC 5321 makes it optional (D-070).
    pub fn auth_mode(&self) -> IngressAuth {
        self.auth.unwrap_or(match self.port() {
            Some(465) | Some(587) => IngressAuth::Required,
            _ => IngressAuth::Optional,
        })
    }
}

/// §5.1's certificate and key, PEM, read once at startup. No ACME, and no
/// reload: rotation is a restart (§2.2).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerTls {
    /// The chain, leaf first.
    pub certificate: String,
    pub private_key: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerTimeouts {
    #[serde(deserialize_with = "duration::deserialize")]
    pub command: Duration,
    #[serde(deserialize_with = "duration::deserialize")]
    pub data: Duration,
    #[serde(deserialize_with = "duration::deserialize")]
    pub session: Duration,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// Whether `AUTH` may be used on a session that is not encrypted. Default
    /// false: plaintext credentials are refused unless this says otherwise.
    ///
    /// Before D-070 §4.2 required this to be *true*, because there was no
    /// inbound TLS and AUTH was otherwise unusable. It now means what its name
    /// says. Whether AUTH is required at all is per listener
    /// ([`ListenerConfig::auth_mode`]); the global `required` key it replaced is
    /// named by `validate::removed_keys`.
    #[serde(default)]
    pub allow_insecure_auth: bool,
    #[serde(default = "default_mechanisms")]
    pub mechanisms: Vec<Mechanism>,
    #[serde(default)]
    pub users: Vec<User>,
}

fn default_mechanisms() -> Vec<Mechanism> {
    vec![Mechanism::Plain, Mechanism::Login]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Mechanism {
    #[serde(rename = "PLAIN")]
    Plain,
    #[serde(rename = "LOGIN")]
    Login,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub username: String,
    /// argon2id (§5.3). Never logged — see the `Debug` impl below.
    pub password_hash: String,
    /// §5.3's sender ACL (D-071). Required: a user with no grants could
    /// authenticate and then send nothing, which is a configuration mistake
    /// better caught at startup than at the first refused message.
    pub grants: Grants,
}

// A derived Debug would put a password hash into any error or trace that
// happens to render the config. §9.5 says message bodies are never logged;
// the same care is owed to credentials.
impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("username", &self.username)
            .field("password_hash", &"<redacted>")
            .field("grants", &self.grants)
            .finish()
    }
}

/// What an authenticated user may do (D-071), shaped after Slater's
/// per-resource capability lists. Default deny: anything not granted is refused.
///
/// `deny_unknown_fields` is deliberate and is where this differs from Slater,
/// which ignores an unrecognised capability. Slater's file is reloaded at runtime
/// and a bad edit must not take it down; this one is read once at startup, and a
/// misspelt grant that silently grants nothing is D-013's worst failure mode.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grants {
    /// Sender identities this user may present, in §5.4's pattern grammar:
    /// exact domain, `*.subdomain`, or full address. Checked against the
    /// envelope sender at `MAIL FROM` and the `From:` header at the final dot.
    pub send_as: Vec<String>,
    /// §5.3, §5.8 (D-099) — the ramps this user may name in `X-Simmer-Ramp`.
    /// Default none. Never refuses anything: a header naming a ramp not listed
    /// here is ignored, and the message falls back like any other.
    #[serde(default)]
    pub ramps: Vec<String>,
}

// ---------------------------------------------------------------------------
// database / admin / logging
// ---------------------------------------------------------------------------

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// A libpq-style URL. §4.1 specifies a URL rather than the discrete fields
    /// the house `DbConfig` wants, so the pool is built directly — see
    /// `DECISIONS.md` D-005.
    pub url: String,
    #[serde(default = "default_db_max_connections")]
    pub max_connections: u32,
    #[serde(deserialize_with = "duration::deserialize")]
    pub connect_timeout: Duration,
    /// §7.5 — default true. A quota enforcer that stops enforcing under failure
    /// provides no guarantee at all.
    ///
    /// `false` does **not** send without enforcement: a store failure is then
    /// answered as an exhausted chain — the ramp's `exhausted_chain_reply`,
    /// `451 4.7.1` by default — instead of `451 4.3.0`. §7.5 does not say what
    /// `false` should do; that is O-19 (D-107).
    #[serde(default = "yes")]
    pub fail_closed: bool,
}

fn default_db_max_connections() -> u32 {
    10
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL carries the password.
        f.debug_struct("Database")
            .field("url", &"<redacted>")
            .field("max_connections", &self.max_connections)
            .field("connect_timeout", &self.connect_timeout)
            .field("fail_closed", &self.fail_closed)
            .finish()
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admin {
    /// D-120 — the admin port is **off** unless this is set: no listener, no
    /// §9 API, no `/metrics`, no `/config`. The container's health probe reads
    /// a heartbeat file, so it does not need this port.
    #[serde(default)]
    pub listen: Option<String>,
    /// §4.1's single shared token. Still the ordinary spelling, and still what
    /// the example configuration uses; it is the token named
    /// [`Admin::DEFAULT_TOKEN_NAME`].
    #[serde(default)]
    pub auth_token: Option<String>,
    /// O-11 — §9.3 logs every mutation "with the acting token's identifier",
    /// which a single scalar cannot supply. Named tokens give that line a name
    /// an operator recognises without changing anything else about the
    /// mechanism. See `DECISIONS.md` D-053.
    #[serde(default)]
    pub tokens: Vec<AdminToken>,
    /// D-093 — whether `/metrics` is served at all. Off by default: every
    /// series the exporter holds is kept only to answer a scrape, so a
    /// deployment that never scrapes should not pay for them — and with it off
    /// no recorder is installed and every `metrics::` call is a no-op.
    ///
    /// An `Option` so that "not set" is distinguishable from `false`: a
    /// configuration from before v0.7.0 says nothing here and has just lost
    /// `/metrics`, which is worth a startup warning; one that says `false`
    /// meant it. Read it through [`Admin::metrics`].
    #[serde(default)]
    pub metrics: Option<Metrics>,
    /// D-119 — whether `PUT`/`PATCH /config` and `POST /config/restore-previous`
    /// may rewrite the configuration file. Off by default: an instance whose
    /// file is baked into a read-only image can still be read and reloaded, and
    /// nothing can write to it through the API.
    #[serde(default)]
    pub config_writable: bool,
    /// D-122 — where every replaced configuration is archived before it is
    /// replaced, by an API write or a reload. Default: `<config file>.archive`
    /// beside the file. It must be writable: a version that cannot be archived
    /// is a change refused.
    #[serde(default)]
    pub config_archive_dir: Option<String>,
    /// D-122 — how many archived versions to keep, oldest pruned first.
    /// Default: no limit.
    #[serde(default)]
    pub config_archive_keep: Option<usize>,
}

/// D-093's `admin.metrics`: `true`, `false`, or
/// `{ enabled: true, idle_timeout: 6h }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metrics {
    pub enabled: bool,
    /// A counter nothing has incremented for this long is dropped from the
    /// exporter, and comes back from zero if it is incremented again — which
    /// Prometheus's `rate()` and `increase()` read as an ordinary counter reset.
    /// This is what returns F7's memory: a series per unmatched sender domain
    /// used to be held for the life of the process. Counters only; gauges are
    /// recomputed at every scrape (D-056) and histograms are few and fixed.
    ///
    /// The exporter prunes while rendering, so an enabled endpoint that nothing
    /// scrapes prunes nothing. Enabling it is the promise that something does.
    pub idle_timeout: Duration,
}

impl Metrics {
    pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_timeout: Self::DEFAULT_IDLE_TIMEOUT,
        }
    }
}

impl<'de> Deserialize<'de> for Metrics {
    /// A bare boolean, or a map. By hand rather than `#[serde(untagged)]`,
    /// whose only error is "did not match any variant" — §4.2 is worth a
    /// message that says which key was wrong.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            enabled: bool,
            #[serde(default, deserialize_with = "duration::deserialize_opt")]
            idle_timeout: Option<Duration>,
        }

        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Metrics;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("true, false, or a map with `enabled` and optionally `idle_timeout`")
            }
            fn visit_bool<E: serde::de::Error>(self, enabled: bool) -> Result<Metrics, E> {
                Ok(Metrics {
                    enabled,
                    ..Metrics::default()
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Metrics, A::Error> {
                let t = Table::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Metrics {
                    enabled: t.enabled,
                    idle_timeout: t.idle_timeout.unwrap_or(Metrics::DEFAULT_IDLE_TIMEOUT),
                })
            }
        }

        d.deserialize_any(V)
    }
}

/// One named §9.3 credential.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminToken {
    /// What the audit log calls whoever presents this token.
    pub name: String,
    pub token: String,
}

impl fmt::Debug for AdminToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminToken")
            .field("name", &self.name)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Admin {
    /// Whether there is an admin port at all (D-120).
    pub fn enabled(&self) -> bool {
        self.listen.is_some()
    }

    /// `admin.listen` parsed, when it is set and valid.
    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.listen.as_deref().and_then(|l| l.parse().ok())
    }

    /// `admin.metrics` as configured, or the default — off — when it is not set.
    pub fn metrics(&self) -> Metrics {
        self.metrics.unwrap_or_default()
    }

    /// The name `auth_token` is logged under. Chosen rather than `admin` so that
    /// an audit trail makes the difference between "the shared token" and a
    /// named one visible at a glance.
    pub const DEFAULT_TOKEN_NAME: &'static str = "default";

    /// Every configured credential as `(name, token)`, `auth_token` first.
    ///
    /// §4.2 guarantees this is non-empty, that the names are unique, and that no
    /// two entries share a secret — without that last rule the audit line would
    /// be a coin flip between two names.
    pub fn credentials(&self) -> Vec<(&str, &str)> {
        let mut out = Vec::with_capacity(self.tokens.len() + 1);
        if let Some(token) = self.auth_token.as_deref() {
            out.push((Self::DEFAULT_TOKEN_NAME, token));
        }
        out.extend(
            self.tokens
                .iter()
                .map(|t| (t.name.as_str(), t.token.as_str())),
        );
        out
    }
}

impl fmt::Debug for Admin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Admin")
            .field("listen", &self.listen)
            .field("auth_token", &"<redacted>")
            .field("tokens", &self.tokens)
            .field("metrics", &self.metrics)
            .field("config_writable", &self.config_writable)
            .field("config_archive_dir", &self.config_archive_dir)
            .field("config_archive_keep", &self.config_archive_keep)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Logging {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub format: LogFormat,
}

impl Default for Logging {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: LogFormat::default(),
        }
    }
}

fn default_log_level() -> String {
    "info".to_string()
}

/// §9.5 requires structured JSON. `text` exists for local development only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Json,
    Text,
}

// ---------------------------------------------------------------------------
// domain groups and senders
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainGroup {
    pub name: String,
    /// Literal recipient domains. Exactly one group must contain `*` (§3.1, §4.2).
    pub domains: Vec<String>,
    /// MX host suffixes (D-100). A recipient domain no group lists literally
    /// joins the first group, in configuration order, one of whose suffixes
    /// matches its lowest-preference MX host on a label boundary —
    /// `google.com` matches `aspmx.l.google.com`, not `notgoogle.com`. Empty,
    /// the default, is §3.2 step 2 exactly as it was: no DNS at all.
    #[serde(default)]
    pub mx: Vec<String>,
}

impl DomainGroup {
    pub fn is_catchall(&self) -> bool {
        self.domains.iter().any(|d| d == "*")
    }

    /// Whether `host` (lowercase, no trailing dot) is one of this group's MX
    /// suffixes or a subdomain of one.
    pub fn matches_mx_host(&self, host: &str) -> bool {
        self.mx.iter().any(|suffix| {
            let suffix = suffix.as_str();
            host.len() >= suffix.len()
                && host[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
                && (host.len() == suffix.len()
                    || host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderRule {
    /// §5.4: exact domain, `*.subdomain` wildcard, or full address.
    #[serde(rename = "match")]
    pub pattern: String,
    pub match_on: MatchOn,
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchOn {
    Envelope,
    FromHeader,
    Either,
}

// ---------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub name: String,
    /// The ramp this route belongs to (D-099). Not configured: filled in from
    /// the key it is declared under, as `Ramp::name` is, so that anything
    /// holding a route can label what it emits `{ramp, route}` — a route name
    /// is only unique within its ramp (§3.4, §9.1).
    #[serde(skip)]
    pub ramp: String,
    /// §3.1. An overflow route carries no warm-up schedule, is never
    /// quota-limited, and must be last in any chain containing it.
    #[serde(default)]
    pub overflow: bool,
    pub downstream: Downstream,
    /// D-112 — an optional downstream per domain group, replacing `downstream`
    /// whole for a message whose recipient resolved to that group (§3.2 step 2).
    /// A group with no entry uses `downstream`. Chooses only where the message
    /// is sent: the identity, the quota row and the walk are the route's, so
    /// nothing here can reach the rewrite (§1.1). Resolve it through
    /// [`Route::target`], never by reading either field directly.
    #[serde(default)]
    pub downstream_overrides: BTreeMap<String, Downstream>,
    pub identity: Identity,
    /// §6.7. Absent means disabled — see `DECISIONS.md` D-012. When present,
    /// `enabled` defaults to true.
    #[serde(default)]
    pub preflight: Option<Preflight>,
    /// §4.2: required on a non-overflow route, forbidden on an overflow route.
    #[serde(default)]
    pub warmup: Option<Warmup>,
    #[serde(default)]
    pub recipient_frequency: Option<RecipientFrequency>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Downstream {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub tls: TlsMode,
    #[serde(default)]
    pub auth: Option<DownstreamAuth>,
    pub pool: PoolConfig,
    #[serde(default)]
    pub timeouts: Option<DownstreamTimeouts>,

    /// Does this downstream support `SMTPUTF8` (RFC 6531)?
    ///
    /// §5.2 says `EHLO` advertises `SMTPUTF8` unconditionally, but Simmer cannot
    /// honour that promise for a downstream that does not implement it, and it
    /// cannot discover which downstream it will use until after the client has
    /// committed to an address — with `match_on: from_header` the route is not
    /// known until the final dot. Declaring it here is the only way to answer at
    /// `EHLO` time. Default `false`, so the capability is never claimed by
    /// accident. See `DECISIONS.md` D-018.
    #[serde(default)]
    pub smtputf8: bool,

    /// Is this downstream 8-bit clean even though its `EHLO` does not say
    /// `8BITMIME`? (D-074, finding F13.)
    ///
    /// Postal, the production downstream, advertises no `8BITMIME` and accepts
    /// 8-bit bodies anyway. RFC 6152 lets a relay facing a server without the
    /// extension either convert to 7-bit or refuse; Simmer does neither to a
    /// body that is 7-bit already, and for a genuinely 8-bit one it needs to be
    /// *told* the server is clean, since `EHLO` says otherwise. Default `false`:
    /// an undeclared downstream keeps `451 4.3.5` and the config-error metric,
    /// which is loud, over silently sending 8-bit data to a server that may not
    /// take it.
    #[serde(default)]
    pub assume_8bitmime: bool,
}

/// §8.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    Off,
    Opportunistic,
    /// STARTTLS mandatory, certificate not validated (self-signed internal Postal).
    Required,
    #[default]
    RequiredVerify,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownstreamAuth {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for DownstreamAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownstreamAuth")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// §8.3.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolConfig {
    pub max_connections: usize,
    #[serde(deserialize_with = "duration::deserialize")]
    pub idle_ttl: Duration,
    pub max_messages_per_connection: u64,
}

/// §8.4. Per-stage; the sum should sit comfortably below the client's own
/// timeout (docs/manual/07-routes.md, "Timeouts").
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownstreamTimeouts {
    #[serde(default, deserialize_with = "duration::deserialize_opt")]
    pub connect: Option<Duration>,
    #[serde(default, deserialize_with = "duration::deserialize_opt")]
    pub command: Option<Duration>,
    #[serde(default, deserialize_with = "duration::deserialize_opt")]
    pub data: Option<Duration>,
}

// ---------------------------------------------------------------------------
// link_proxy (D-083)
// ---------------------------------------------------------------------------

/// D-083. An HTTP/1.x listener that forwards every request, unchanged, to one
/// upstream. It sits behind a TLS-terminating load balancer, which is why it
/// speaks plain HTTP and why `allowed_cidrs` has no default: the only peers it
/// should ever see are that load balancer's addresses.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkProxy {
    pub listen: String,
    /// Scheme, authority and an optional path prefix, e.g.
    /// `https://link.esp.example/tracking`. The request's path is appended to
    /// the prefix and its query kept unchanged, so `/test?abc=123` goes to
    /// `/tracking/test?abc=123`. No query.
    pub upstream: String,
    /// What the load balancer terminates. Sent as `X-Forwarded-Proto` when the
    /// load balancer did not set one, and used as the scheme of a rewritten
    /// `Location`.
    #[serde(default)]
    pub public_scheme: PublicScheme,
    pub allowed_cidrs: Vec<String>,
    #[serde(default = "default_link_proxy_max_request_bytes")]
    pub max_request_bytes: u64,
    #[serde(default = "default_link_proxy_max_connections")]
    pub max_connections: usize,
    #[serde(default)]
    pub timeouts: LinkProxyTimeouts,
}

fn default_link_proxy_max_request_bytes() -> u64 {
    // A tracking click is a GET and a one-click unsubscribe (RFC 8058) is a
    // one-line form POST; 1 MiB is generous for both.
    1024 * 1024
}

fn default_link_proxy_max_connections() -> usize {
    512
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PublicScheme {
    Http,
    #[default]
    Https,
}

impl PublicScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkProxyTimeouts {
    /// A client that has not finished sending request headers by then is
    /// disconnected.
    #[serde(
        default = "default_header_read",
        deserialize_with = "duration::deserialize"
    )]
    pub header_read: Duration,
    #[serde(
        default = "default_upstream_connect",
        deserialize_with = "duration::deserialize"
    )]
    pub upstream_connect: Duration,
    /// Until the upstream's response *headers*; `504` after. Bodies stream.
    #[serde(
        default = "default_upstream_response",
        deserialize_with = "duration::deserialize"
    )]
    pub upstream_response: Duration,
    /// Idle pooled upstream connections are closed after this.
    #[serde(default = "default_idle", deserialize_with = "duration::deserialize")]
    pub idle: Duration,
}

impl Default for LinkProxyTimeouts {
    fn default() -> Self {
        Self {
            header_read: default_header_read(),
            upstream_connect: default_upstream_connect(),
            upstream_response: default_upstream_response(),
            idle: default_idle(),
        }
    }
}

fn default_header_read() -> Duration {
    Duration::from_secs(10)
}
fn default_upstream_connect() -> Duration {
    Duration::from_secs(5)
}
fn default_upstream_response() -> Duration {
    Duration::from_secs(30)
}
fn default_idle() -> Duration {
    Duration::from_secs(60)
}

// ---------------------------------------------------------------------------
// capture (D-085)
// ---------------------------------------------------------------------------

/// D-085. Where received messages are appended, one JSON object per line, in
/// files of ten minutes each.
///
/// Presence is the opt-in, like `link_proxy` and §6.7's `preflight`. Every
/// other key has a default, because the only one an operator must think about
/// is where it goes.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    /// Absolute path to the directory holding the bucket files. Created `0700`
    /// if absent; the files inside are `0600`.
    ///
    /// The shipped container has a read-only root filesystem, so this must name
    /// a writable mount owned by UID 1000 — see `docker-compose.yml`.
    pub directory: String,

    /// Above this, the envelope is recorded and the body is not
    /// (`body_omitted: true`). Default 1 MiB, which is §8.1's spill threshold:
    /// an inlined body then never exceeds what Simmer was already holding in
    /// memory for that message anyway.
    #[serde(default = "default_capture_max_body_bytes")]
    pub max_body_bytes: u64,

    /// Bucket files whose window ended longer ago than this are deleted by the
    /// sweeper. Default 24h. It must exceed one bucket, or the sweeper would
    /// delete the file being written.
    #[serde(
        default = "default_capture_retention",
        deserialize_with = "duration::deserialize"
    )]
    pub retention: Duration,

    /// What a failed capture write does to the client's reply. Default
    /// `continue` — §14.1's principle cuts both ways, and a full disk must not
    /// stop mail for a facility that exists to help diagnose it.
    ///
    /// `defer` answers `451` instead, **before anything is relayed**. That is
    /// only coherent because the capture happens before the downstream
    /// conversation: a `451` raised afterwards would defer a message the
    /// downstream had already accepted, and the client's retry would deliver it
    /// twice (§10.2, D-068).
    #[serde(default)]
    pub on_error: CaptureOnError,

    /// How many records may be queued for the writer before further ones are
    /// dropped. The queue is never awaited on the message path — a slow disk
    /// must not become backpressure on the relay — so a full queue drops and
    /// counts rather than waiting.
    #[serde(default = "default_capture_queue_depth")]
    pub queue_depth: usize,

    /// A second bound on the same queue, in bytes of serialised record.
    ///
    /// `queue_depth` alone is not a bound on memory: a 25 MiB message becomes a
    /// ~34 MiB base64 line, and a thousand of those queued is 34 GiB. Default
    /// 64 MiB.
    #[serde(default = "default_capture_queue_bytes")]
    pub max_queue_bytes: u64,
}

fn default_capture_max_body_bytes() -> u64 {
    // crate::smtp::buffer::SPILL_THRESHOLD, not imported to keep `config` free
    // of a dependency on `smtp`. The two are asserted equal in that module.
    1024 * 1024
}

fn default_capture_retention() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}

fn default_capture_queue_depth() -> usize {
    1024
}

fn default_capture_queue_bytes() -> u64 {
    64 * 1024 * 1024
}

/// D-085 — what a failed capture write does to the client's reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureOnError {
    /// Log, count, and leave the reply alone. The default.
    #[default]
    Continue,
    /// Answer `451` and relay nothing. A deferral, never a `5xx` (§14.1).
    Defer,
}

impl CaptureOnError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Defer => "defer",
        }
    }
}

// ---------------------------------------------------------------------------
// telemetry (§9.6, D-111)
// ---------------------------------------------------------------------------

/// §9.6 (D-111). OTLP/gRPC export of spans, the §9.1 metrics and log events.
///
/// Presence is the opt-in, like `capture` and `link_proxy`, and every key but
/// `endpoint` has a default. Nothing here can change what Simmer emits on the
/// wire: telemetry observes, and no trace context is propagated into relayed
/// mail (§1.1) or link-proxy requests.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telemetry {
    /// Default `true` when the block exists. `false` keeps the block in the file
    /// and exports nothing.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// The collector, `http://host:4317` or `https://host:4317`. Empty after
    /// interpolation means off — see [`Config::telemetry`].
    pub endpoint: String,

    /// gRPC metadata sent with every export, typically a vendor's API key.
    /// Redacted in `Debug`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,

    /// `service.name`. Default `simmer`.
    #[serde(default = "default_telemetry_service_name")]
    pub service_name: String,

    /// Extra resource attributes, e.g. `deployment.environment: preview`.
    #[serde(default)]
    pub resource: BTreeMap<String, String>,

    /// An `EnvFilter` directive for what is **exported** — spans and log
    /// events. Separate from `logging.level`, and `RUST_LOG` does not reach it:
    /// turning a container's stdout up to `debug` to diagnose it must not start
    /// shipping debug lines to a vendor. Default `info,sqlx=warn,tiberius=warn`,
    /// the published stdout guidance: both drivers log every transaction at
    /// INFO, and the §18 soak exported four tiberius lines a message under a
    /// bare `info` (D-111).
    #[serde(default = "default_telemetry_level")]
    pub level: String,

    /// Export spans. Default `true`.
    #[serde(default = "default_true")]
    pub traces: bool,

    /// The fraction of traces kept, by trace id. Default 1.0.
    #[serde(default = "default_telemetry_sample_ratio")]
    pub sample_ratio: f64,

    /// Export the §9.1 metrics. Default `true`. Independent of `admin.metrics`,
    /// which governs only the Prometheus `/metrics` endpoint.
    #[serde(default = "default_true")]
    pub metrics: bool,

    /// How often metrics are exported, and the scrape-time gauges recomputed
    /// for them. Default 60s.
    #[serde(
        default = "default_telemetry_metrics_interval",
        deserialize_with = "duration::deserialize"
    )]
    pub metrics_interval: Duration,

    /// How metrics are reported: `delta` (default) or `cumulative`. See
    /// [`MetricsTemporality`].
    #[serde(default)]
    pub metrics_temporality: MetricsTemporality,

    /// Export log events, correlated with the span they happened in. Default
    /// `true`.
    #[serde(default = "default_true")]
    pub logs: bool,

    /// The per-export timeout. Default 10s.
    #[serde(
        default = "default_telemetry_timeout",
        deserialize_with = "duration::deserialize"
    )]
    pub timeout: Duration,

    /// What of a message's recipient the exported **spans** carry (D-114).
    /// Default `none`, which is §9.6's original rule. Never reaches stdout, log
    /// records or metric labels, in any mode. See [`RecipientExposure`].
    #[serde(default)]
    pub recipients: RecipientExposure,

    /// The HMAC key for `recipients: hashed`, and only for it. Shared by every
    /// instance so their hashes agree; deliberately not §7.3's salt (D-114).
    /// Redacted in `Debug`.
    #[serde(default)]
    pub recipient_hash_key: Option<String>,
}

/// `telemetry.recipients` (D-114) — each mode exports what the one before it
/// does, and more.
///
/// - **`none`** — nothing. §9.6 as D-111 wrote it.
/// - **`domain`** — `simmer.recipient.domain`, and the downstream's reply text
///   with every address's local part masked, as §9.5 logs it.
/// - **`hashed`** — also `simmer.recipient.hash`, a keyed hash of the §7.3-
///   normalised address under `recipient_hash_key`.
/// - **`address`** — also `simmer.recipient.address`, and the reply text
///   unmasked. Personal data, exported to whoever runs the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecipientExposure {
    #[default]
    None,
    Domain,
    Hashed,
    Address,
}

impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Header values are credentials as often as not; their names are not.
        let headers: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        f.debug_struct("Telemetry")
            .field("enabled", &self.enabled)
            .field("endpoint", &self.endpoint)
            .field("headers", &format_args!("{headers:?} (values redacted)"))
            .field("service_name", &self.service_name)
            .field("resource", &self.resource)
            .field("level", &self.level)
            .field("traces", &self.traces)
            .field("sample_ratio", &self.sample_ratio)
            .field("metrics", &self.metrics)
            .field("metrics_interval", &self.metrics_interval)
            .field("metrics_temporality", &self.metrics_temporality)
            .field("logs", &self.logs)
            .field("timeout", &self.timeout)
            .field("recipients", &self.recipients)
            .field(
                "recipient_hash_key",
                &self.recipient_hash_key.as_ref().map(|_| "(redacted)"),
            )
            .finish()
    }
}

fn default_true() -> bool {
    true
}

/// `telemetry.metrics_temporality` (D-111).
///
/// **`delta`** is the SDK's low-memory mix: counters and histograms report what
/// happened since the last export, and their series are dropped once an export
/// passes without them — so a client-controlled label (F7's unmatched-sender
/// `domain`) costs memory only while it is live, which is what D-093's idle
/// expiry gives `/metrics`. Gauges stay cumulative, so an unchanged gauge does
/// not vanish from the export. Under `cumulative` the SDK keeps every series it
/// has ever seen, up to its 2,000-per-instrument limit (§18 measured that
/// growth). `cumulative` is for a backend that rejects delta sums — some
/// Prometheus-compatible ones do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MetricsTemporality {
    #[default]
    Delta,
    Cumulative,
}

fn default_telemetry_level() -> String {
    "info,sqlx=warn,tiberius=warn".to_string()
}

fn default_telemetry_service_name() -> String {
    "simmer".to_string()
}

fn default_telemetry_sample_ratio() -> f64 {
    1.0
}

fn default_telemetry_metrics_interval() -> Duration {
    Duration::from_secs(60)
}

fn default_telemetry_timeout() -> Duration {
    Duration::from_secs(10)
}

// ---------------------------------------------------------------------------
// identity (the rewrite spec)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// §6.2. Templated (§6.3).
    pub envelope_from: String,
    /// Order-preserving: header order is part of the byte-equivalence the §12.3
    /// acceptance test asserts, so a `BTreeMap` or `HashMap` would not do.
    #[serde(default)]
    pub set_headers: OrderedHeaders,
    /// §6.6. Headers whose instability is migration-only and acknowledged.
    /// Naming an identity field here is a fatal error (§4.2).
    #[serde(default)]
    pub unstable_headers: Vec<String>,
    /// Applied *before* `set_headers`, so a header may be replaced by naming it
    /// in both (§6.2).
    #[serde(default)]
    pub remove_headers: Vec<String>,
    /// §6.4. `text/*` parts only, applied in order.
    #[serde(default)]
    pub body_rewrites: Vec<BodyRewrite>,
    /// D-089 — a regex replacement over one named header's value, applied
    /// after `remove_headers` and before `set_headers`, in order. §6.2.
    #[serde(default)]
    pub header_rewrites: Vec<HeaderRewrite>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BodyRewrite {
    pub pattern: String,
    pub replacement: String,
}

/// One `header_rewrites` entry (D-089): `body_rewrites`' shape plus the header
/// it applies to. Every instance of the header is rewritten; a header no entry
/// names keeps its original bytes (D-039).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderRewrite {
    pub header: String,
    pub pattern: String,
    pub replacement: String,
}

/// A YAML mapping kept in document order.
///
/// `serde_yaml_ng::Mapping` would also preserve order, but carrying it around
/// means every consumer re-does the "is this a string?" dance. This gives the
/// rest of the engine `&[(String, String)]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderedHeaders(pub Vec<(String, String)>);

impl OrderedHeaders {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Case-insensitive lookup — header field names are case-insensitive per
    /// RFC 5322, and a config saying `Reply-To` must match a rule saying `reply-to`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

impl<'de> Deserialize<'de> for OrderedHeaders {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;

        impl<'de> serde::de::Visitor<'de> for V {
            type Value = OrderedHeaders;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping of header name to template string")
            }

            fn visit_map<M>(self, mut map: M) -> Result<OrderedHeaders, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut out = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((k, v)) = map.next_entry::<String, String>()? {
                    out.push((k, v));
                }
                Ok(OrderedHeaders(out))
            }
        }

        d.deserialize_map(V)
    }
}

// ---------------------------------------------------------------------------
// preflight / warmup / recipient frequency
// ---------------------------------------------------------------------------

/// §6.7.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preflight {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub spf_include: Option<String>,
    #[serde(default)]
    pub dkim_selector: Option<String>,
    #[serde(default)]
    pub require_dmarc: bool,
    /// When true a failing check makes the route ineligible, so traffic falls to
    /// the next link in the chain. Default false: a DNS blip must not become an
    /// outage.
    #[serde(default)]
    pub strict: bool,
}

/// §7.2.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Warmup {
    /// RFC 3339 instant, must be explicit. `day_index` is elapsed duration from
    /// here, *not* calendar arithmetic — immune to DST, never a 23- or 25-hour
    /// window.
    pub started: chrono::DateTime<chrono::Utc>,
    pub schedule: Schedule,
    /// §7.2 (D-115) — what moves the route from one schedule entry to the
    /// next. After loading this holds the *resolved* rule — the route's own,
    /// else its ramp's `warmup_advance` — and `None` only when neither said;
    /// read it through [`Warmup::advance`].
    #[serde(default)]
    pub advance: Option<Advance>,
    /// Where [`Warmup::advance`]'s answer came from, for the startup log.
    #[serde(skip)]
    pub advance_source: AdvanceSource,
}

impl Warmup {
    /// The ONE answer to "how does this route advance" (D-115).
    pub fn advance(&self) -> Advance {
        self.advance.unwrap_or_default()
    }
}

/// D-115 — how a warming element (a `(ramp, route, domain_group)` quota row,
/// or a ramp group's row) moves from one schedule entry to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Advance {
    /// One entry per elapsed 24h, whatever was sent: §7.2 as it was before
    /// D-115. The schedule position is the day index.
    Auto,
    /// Move on only after a day whose committed volume reached `threshold` of
    /// its planned allowance. §4.2 holds it to `(0, 1]`.
    Threshold { threshold: f64 },
}

/// D-115's default threshold when none is configured.
pub const DEFAULT_ADVANCE_THRESHOLD: f64 = 0.9;

impl Default for Advance {
    fn default() -> Self {
        Advance::Threshold {
            threshold: DEFAULT_ADVANCE_THRESHOLD,
        }
    }
}

impl Advance {
    pub fn mode(&self) -> &'static str {
        match self {
            Advance::Auto => "auto",
            Advance::Threshold { .. } => "threshold",
        }
    }

    pub fn threshold(&self) -> Option<f64> {
        match self {
            Advance::Auto => None,
            Advance::Threshold { threshold } => Some(*threshold),
        }
    }
}

/// Which configuration level supplied a route's [`Advance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdvanceSource {
    Route,
    Ramp,
    /// Neither: the built-in default. Logged at startup, because a
    /// configuration written before D-115 loads cleanly and has changed meaning.
    #[default]
    Default,
}

impl<'de> Deserialize<'de> for Advance {
    /// `auto`, `threshold`, or `{ mode: auto | threshold, threshold: 0.8 }`.
    /// By hand so that a wrong key says which, as `ShareSchedule` does.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Mode {
            Auto,
            Threshold,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Map {
            mode: Mode,
            #[serde(default)]
            threshold: Option<f64>,
        }

        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Advance;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "`auto`, `threshold`, or a map `{ mode: auto | threshold, threshold: <0..1] }`",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Advance, E> {
                match v {
                    "auto" => Ok(Advance::Auto),
                    "threshold" => Ok(Advance::default()),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Advance, A::Error> {
                let m = Map::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                match (m.mode, m.threshold) {
                    (Mode::Auto, None) => Ok(Advance::Auto),
                    (Mode::Auto, Some(_)) => Err(serde::de::Error::custom(
                        "`threshold` has no meaning with `mode: auto`",
                    )),
                    (Mode::Threshold, t) => Ok(Advance::Threshold {
                        threshold: t.unwrap_or(DEFAULT_ADVANCE_THRESHOLD),
                    }),
                }
            }
        }

        d.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// Signed on purpose. §4.2 makes "contains a negative value" a *validation*
    /// violation, and typing this `u64` would instead make it a parse error —
    /// which aborts on the first bad element and so cannot satisfy §4.2's
    /// "report all violations". Validation guarantees non-negative thereafter.
    pub default: Vec<i64>,
    /// Keyed by domain group name. §4.2 rejects a key naming a nonexistent group.
    #[serde(default)]
    pub overrides: BTreeMap<String, Vec<i64>>,
    /// D-091's partial ramp: only part of the messages that reach this route in
    /// the walk are offered to it, and the rest skip to the next link. The cap
    /// is then reached later in the day, and the route's volume is spread
    /// across it rather than spent in its first hours.
    ///
    /// A **list** is indexed like `default`, for every domain group. Past its
    /// end the share is **1** — not §7.2's "final value repeats", which would
    /// leave a list ending below 1 throttling the route forever. Empty, the
    /// default, is no partial ramp at all. Each value is in `(0, 1]`; §4.2
    /// refuses anything else.
    ///
    /// `mode: auto` computes the share instead, per domain group, from how full
    /// the day's cap is and how far through the ramp day it is (D-097). See
    /// [`AutoShare`].
    ///
    /// Which messages are offered is a keyed hash either way, not a dice roll
    /// (`routing::partial`), so every instance and §9.4's dry run agree.
    #[serde(default)]
    pub share: ShareSchedule,
}

impl Schedule {
    /// The allowance for a group on a given day index. When `day_index` exceeds
    /// the array bounds the **final value repeats indefinitely** (§7.2): routes
    /// do not auto-graduate to uncapped.
    ///
    /// Returns `None` only for an empty series, which §4.2 has already rejected.
    pub fn allowance_for(&self, group: &str, day_index: u64) -> Option<u64> {
        let series = self.overrides.get(group).unwrap_or(&self.default);
        if series.is_empty() {
            return None;
        }
        let idx = usize::try_from(day_index)
            .unwrap_or(usize::MAX)
            .min(series.len() - 1);
        series.get(idx).map(|v| u64::try_from(*v).unwrap_or(0))
    }

    /// D-091: the share of traffic a **list** offers on `day_index`, or `None`
    /// for all of it — before the ramp starts, past the end of the list, or at a
    /// share of 1.
    ///
    /// `auto` is also `None` here, and deliberately so: its value is not a
    /// function of the day alone. `routing::partial::share_for_group` is the one
    /// place that resolves either kind, which is what stops the walk, the dry run
    /// and `/routes` from disagreeing.
    pub fn share_for(&self, day_index: i64) -> Option<f64> {
        let ShareSchedule::Days(days) = &self.share else {
            return None;
        };
        let idx = usize::try_from(day_index).ok()?;
        days.get(idx).copied().filter(|s| *s < 1.0)
    }

    /// Is a partial ramp configured at all? §4.2's chain-position rule turns on
    /// this, and an empty list is no ramp.
    pub fn has_partial_ramp(&self) -> bool {
        self.share.is_configured()
    }
}

/// D-091's `schedule.share`: a list indexed by day, or D-097's `auto`.
#[derive(Debug, Clone)]
pub enum ShareSchedule {
    /// One value per day index, for every domain group. Empty is no ramp.
    Days(Vec<f64>),
    /// Computed per `(route, domain_group)` from the day's cap and the clock.
    Auto(AutoShare),
}

impl Default for ShareSchedule {
    fn default() -> Self {
        Self::Days(Vec::new())
    }
}

impl ShareSchedule {
    pub fn is_configured(&self) -> bool {
        match self {
            Self::Days(days) => !days.is_empty(),
            Self::Auto(_) => true,
        }
    }

    pub fn auto(&self) -> Option<&AutoShare> {
        match self {
            Self::Auto(a) => Some(a),
            Self::Days(_) => None,
        }
    }
}

impl<'de> Deserialize<'de> for ShareSchedule {
    /// A list of fractions, or a map with `mode: auto`. By hand rather than
    /// `#[serde(untagged)]`, whose only error is "did not match any variant" —
    /// §4.2 is worth a message that says which key was wrong.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = ShareSchedule;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of shares, one per day, or a map with `mode: auto`")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<ShareSchedule, A::Error> {
                let days =
                    Vec::<f64>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
                Ok(ShareSchedule::Days(days))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<ShareSchedule, A::Error> {
                let auto =
                    AutoShare::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ShareSchedule::Auto(auto))
            }
        }

        d.deserialize_any(V)
    }
}

/// D-097's `share: {mode: auto}` — the partial ramp computed rather than listed.
///
/// The share is `(c / t') ^ gain`, clamped to `[floor, ceiling]`, where `c` is
/// the fraction of the day's cap still to fill and `t'` the fraction of the
/// **fill window** still to run. `fill_by` makes that window shorter than the
/// day, which overstates the share throughout and pins it at `ceiling` once the
/// window closes: the cap is met early rather than exactly, because simmer
/// cannot delay a message and so cannot rely on later traffic existing.
///
/// `tail` closes the last of the cap. A floor alone does not finish a ramp — at
/// 0.05, the last 40 messages of an 800 cap need some 800 offered messages to
/// arrive — so under `tail.below` of the cap the throttle is released.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoShare {
    /// Never offer less than this, until `tail` releases it.
    pub floor: f64,
    /// Never offer more than this. The only hard promise about the peak the
    /// receiving provider sees, and the one clamp every other arm resolves to.
    pub ceiling: f64,
    /// How sharply the share reacts to being ahead of pace. 1 is proportional;
    /// higher tracks the pace line more tightly and throttles harder.
    pub gain: f64,
    /// Meet the cap this far through the ramp day. Past it the share is
    /// `ceiling`.
    pub fill_by: f64,
    pub tail: Tail,
    /// D-118 — how long a route's recipient membership outlives the route's
    /// last commit. Every recipient a message was committed to on an auto
    /// route stays offered it, whatever the share (O-21); the rows that record
    /// that are dropped, all of a route's at once, once the route has
    /// committed nothing for this many days.
    pub member_retention_days: u32,
}

/// D-097's tail release: what happens when the cap is nearly met.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tail {
    /// Release the throttle once the remaining cap is at or under this fraction
    /// of it. `0` disables the release.
    #[serde(default = "Tail::default_below")]
    pub below: f64,
    /// What the release opens to. Its own value rather than `AutoShare::ceiling`
    /// so that a route held well under the ceiling all day can still close out.
    #[serde(default = "Tail::default_ceiling")]
    pub ceiling: f64,
}

impl Tail {
    pub const DEFAULT_BELOW: f64 = 0.1;
    pub const DEFAULT_CEILING: f64 = 1.0;

    fn default_below() -> f64 {
        Self::DEFAULT_BELOW
    }

    fn default_ceiling() -> f64 {
        Self::DEFAULT_CEILING
    }
}

impl Default for Tail {
    fn default() -> Self {
        Self {
            below: Self::DEFAULT_BELOW,
            ceiling: Self::DEFAULT_CEILING,
        }
    }
}

impl AutoShare {
    pub const DEFAULT_FLOOR: f64 = 0.05;
    pub const DEFAULT_CEILING: f64 = 1.0;
    pub const DEFAULT_GAIN: f64 = 4.0;
    pub const DEFAULT_FILL_BY: f64 = 0.6;
    pub const DEFAULT_MEMBER_RETENTION_DAYS: u32 = 30;
}

impl Default for AutoShare {
    fn default() -> Self {
        Self {
            floor: Self::DEFAULT_FLOOR,
            ceiling: Self::DEFAULT_CEILING,
            gain: Self::DEFAULT_GAIN,
            fill_by: Self::DEFAULT_FILL_BY,
            tail: Tail::default(),
            member_retention_days: Self::DEFAULT_MEMBER_RETENTION_DAYS,
        }
    }
}

impl<'de> Deserialize<'de> for AutoShare {
    /// `mode` is required and every parameter optional, so that the shortest
    /// form — `share: {mode: auto}` — is the whole feature at its defaults.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Mode {
            Auto,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            #[allow(dead_code)]
            mode: Mode,
            floor: Option<f64>,
            ceiling: Option<f64>,
            gain: Option<f64>,
            fill_by: Option<f64>,
            tail: Option<Tail>,
            member_retention_days: Option<u32>,
        }

        let t = Table::deserialize(d)?;
        let d = AutoShare::default();
        Ok(AutoShare {
            floor: t.floor.unwrap_or(d.floor),
            ceiling: t.ceiling.unwrap_or(d.ceiling),
            gain: t.gain.unwrap_or(d.gain),
            fill_by: t.fill_by.unwrap_or(d.fill_by),
            tail: t.tail.unwrap_or(d.tail),
            member_retention_days: t.member_retention_days.unwrap_or(d.member_retention_days),
        })
    }
}

/// §7.3.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipientFrequency {
    pub mode: FrequencyMode,
    pub window: Window,
    pub threshold: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrequencyMode {
    ToAddress,
    ToDomain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub unit: WindowUnit,
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowUnit {
    Hourly,
    Daily,
    Weekly,
}

impl Window {
    pub fn as_duration(&self) -> Duration {
        let unit = match self.unit {
            WindowUnit::Hourly => 3_600,
            WindowUnit::Daily => 86_400,
            WindowUnit::Weekly => 604_800,
        };
        Duration::from_secs(unit * u64::from(self.count))
    }
}

fn yes() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("reading config '{path}': {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("parsing config '{path}': {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_yaml_ng::Error,
    },

    /// §4: "an unresolvable reference is a fatal startup error". Reported as a
    /// group, per §4.2's "report all violations".
    #[error("{}", render_unresolved(.0))]
    Unresolved(Vec<interpolate::Unresolved>),

    #[error("{0}")]
    Invalid(ViolationList),
}

fn render_unresolved(missing: &[interpolate::Unresolved]) -> String {
    use fmt::Write as _;
    let mut s = format!(
        "{} unresolved ${{ENV_VAR}} reference{} in config:",
        missing.len(),
        if missing.len() == 1 { "" } else { "s" }
    );
    for m in missing {
        let _ = write!(
            s,
            "\n  - {} references ${{{}}}, which is not set",
            m.path, m.var
        );
    }
    s
}

/// Read, interpolate, parse and validate. This is the only entry point; there is
/// deliberately no way to obtain an unvalidated `Config`, so §4.2's "the process
/// refuses to start on any violation" cannot be bypassed by a future caller.
pub fn load(path: impl AsRef<Path>) -> Result<Config, LoadError> {
    let path = path.as_ref();
    let display = path.display().to_string();

    let text = std::fs::read_to_string(path).map_err(|source| LoadError::Read {
        path: display.clone(),
        source,
    })?;

    from_str(&text, &display)
}

/// As [`load`], for an already-read document. Split out so tests do not need a
/// temporary file.
pub fn from_str(text: &str, origin: &str) -> Result<Config, LoadError> {
    let mut tree: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(text).map_err(|source| LoadError::Parse {
            path: origin.to_string(),
            source,
        })?;

    // Before anything else: a key this version has removed would otherwise fail
    // as a bare `unknown field`, which says nothing about what replaced it.
    let removed = validate::removed_keys(&tree);
    if !removed.is_empty() {
        return Err(LoadError::Invalid(removed));
    }

    // Interpolate before deserialising: ${VAR} may appear in a field typed as
    // something other than String (a port, say), and substituting into the
    // parsed tree keeps a secret's contents from altering document structure.
    let missing = interpolate::interpolate_from_env(&mut tree);
    if !missing.is_empty() {
        return Err(LoadError::Unresolved(missing));
    }

    let config: Config = serde_yaml_ng::from_value(tree).map_err(|source| LoadError::Parse {
        path: origin.to_string(),
        source,
    })?;

    let mut config = config;
    config.link_ramp_groups();

    let violations = validate::validate(&config);
    if !violations.is_empty() {
        return Err(LoadError::Invalid(violations));
    }

    Ok(config)
}

/// One chain, with a path naming where in the document it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedChain<'a> {
    pub path: String,
    pub routes: &'a [String],
}

impl Config {
    /// D-116 — copy each ramp's group onto it, so the walk reads
    /// [`Ramp::ramp_group`] and never searches. Called by [`from_str`]; a test
    /// that edits `ramp_groups` in place calls it again.
    pub fn link_ramp_groups(&mut self) {
        for ramp in &mut self.ramps.0 {
            ramp.ramp_group = self.ramp_groups.of_ramp(&ramp.name).cloned();
        }
    }

    /// The ramp named `name`, if there is one.
    pub fn ramp(&self, name: &str) -> Option<&Ramp> {
        self.ramps.get(name)
    }

    /// §9.6 (D-111) — the telemetry block, if it asks for anything to be
    /// exported. `None` when the block is absent, says `enabled: false`, or its
    /// `endpoint` is empty — the last so that `endpoint: "${SIMMER_OTEL_ENDPOINT}"`
    /// can be switched off per environment by leaving the variable empty.
    pub fn telemetry(&self) -> Option<&Telemetry> {
        self.telemetry
            .as_ref()
            .filter(|t| t.enabled && !t.endpoint.trim().is_empty())
    }

    /// The ramp named by `default_ramp`.
    ///
    /// # Panics
    ///
    /// If `default_ramp` names no ramp — which §4.2 refuses at startup, so a
    /// `Config` that came through [`load`] or [`from_str`] never does.
    pub fn default_ramp(&self) -> &Ramp {
        self.ramp(&self.default_ramp)
            .expect("§4.2 guarantees default_ramp names a ramp")
    }

    /// [`default_ramp`](Self::default_ramp), mutably — for tests that adjust a
    /// loaded configuration in place.
    ///
    /// # Panics
    ///
    /// As [`default_ramp`](Self::default_ramp).
    pub fn default_ramp_mut(&mut self) -> &mut Ramp {
        let name = self.default_ramp.clone();
        self.ramps
            .0
            .iter_mut()
            .find(|r| r.name == name)
            .expect("§4.2 guarantees default_ramp names a ramp")
    }

    /// Every route in every ramp, in document order.
    ///
    /// Route names are unique only **within** a ramp (§3.4), so anything that
    /// keys by name alone must not be built from this once more than one ramp
    /// can exist.
    pub fn all_routes(&self) -> impl Iterator<Item = &Route> {
        self.ramps.iter().flat_map(|r| r.routes.iter())
    }

    /// Whether `EHLO` may advertise `SMTPUTF8` (§5.2, D-018): only when every
    /// route reachable in **every** ramp can carry it, since which ramp a
    /// message lands in is not knowable at `EHLO` either. See
    /// [`Ramp::advertise_smtputf8`].
    pub fn advertise_smtputf8(&self) -> bool {
        !self.ramps.is_empty() && self.ramps.iter().all(Ramp::advertise_smtputf8)
    }
}

impl Ramp {
    pub fn route(&self, name: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.name == name)
    }

    pub fn domain_group(&self, name: &str) -> Option<&DomainGroup> {
        self.domain_groups.iter().find(|g| g.name == name)
    }

    pub fn catchall_group(&self) -> Option<&DomainGroup> {
        self.domain_groups.iter().find(|g| g.is_catchall())
    }

    /// Every chain in the ramp: one per sender rule, plus the default.
    ///
    /// §4.2 uses it to check each chain's shape; §9.3 uses it to work out which
    /// chains a mutation has just left with nothing eligible, which is the
    /// difference between an operator pausing a route and an operator answering
    /// every message `451` without meaning to.
    pub fn chains(&self) -> Vec<NamedChain<'_>> {
        let mut out: Vec<NamedChain<'_>> = self
            .senders
            .iter()
            .enumerate()
            .map(|(i, rule)| NamedChain {
                path: format!("senders[{i}] (match '{}').chain", rule.pattern),
                routes: &rule.chain,
            })
            .collect();

        if let Some(default) = self.default_chain.as_deref() {
            out.push(NamedChain {
                path: "default_chain".to_string(),
                routes: default,
            });
        }

        out
    }

    /// Every route a message could actually be sent through in this ramp: the
    /// union of all sender-rule chains and `default_chain`.
    ///
    /// A route defined in `routes` but named by no chain is dead configuration
    /// (there is no hot reload, §2.2, so nothing can bring it to life), and it
    /// must not get a vote in [`advertise_smtputf8`](Self::advertise_smtputf8).
    pub fn reachable_routes(&self) -> impl Iterator<Item = &Route> {
        let names: std::collections::BTreeSet<&str> = self
            .senders
            .iter()
            .flat_map(|s| s.chain.iter())
            .chain(self.default_chain.iter().flatten())
            .map(String::as_str)
            .collect();
        self.routes
            .iter()
            .filter(move |r| names.contains(r.name.as_str()))
    }

    /// Whether `EHLO` may advertise `SMTPUTF8` (§5.2, D-018).
    ///
    /// Only when **every** reachable route can carry it. Anything less would let
    /// the quota ramp steer a UTF-8 message onto a route that cannot deliver it,
    /// which is the mid-relay discovery O-10 exists to prevent — and which route
    /// a message takes is not knowable at `EHLO` time.
    pub fn advertise_smtputf8(&self) -> bool {
        let mut any = false;
        for route in self.reachable_routes() {
            any = true;
            // D-112: the group is no more knowable at EHLO than the route is.
            if !route.targets().all(|t| t.downstream.smtputf8) {
                return false;
            }
        }
        any
    }
}

impl Route {
    /// Whether §6.7 preflight should run for this route. Absent block means
    /// disabled (`DECISIONS.md` D-012).
    pub fn preflight_enabled(&self) -> bool {
        self.preflight.as_ref().is_some_and(|p| p.enabled)
    }

    /// D-112 — the downstream this route uses for a recipient in `group`: that
    /// group's `downstream_overrides` entry if it has one, else `downstream`.
    /// The ONE resolver: the relay, the pool, the reservation expiry and the dry
    /// run all call it, so they cannot disagree about which MTA a message meets.
    pub fn target(&self, group: &str) -> Target<'_> {
        match self.downstream_overrides.get_key_value(group) {
            Some((g, d)) => Target {
                route: self,
                group: Some(g),
                downstream: d,
            },
            None => self.default_target(),
        }
    }

    /// The route's own `downstream`, as a [`Target`].
    pub fn default_target(&self) -> Target<'_> {
        Target {
            route: self,
            group: None,
            downstream: &self.downstream,
        }
    }

    /// Every downstream this route can send to: its own first, then each
    /// override in group order. What anything sized "per downstream" iterates —
    /// the pools, `SMTPUTF8` advertising, the §10.4 drain bound.
    pub fn targets(&self) -> impl Iterator<Item = Target<'_>> {
        std::iter::once(self.default_target()).chain(self.downstream_overrides.iter().map(
            move |(g, d)| Target {
                route: self,
                group: Some(g),
                downstream: d,
            },
        ))
    }
}

/// D-112 — a route and the one downstream it uses for this message.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub route: &'a Route,
    /// The group whose `downstream_overrides` entry applies; `None` for the
    /// route's own `downstream`. Not the message's domain group — a message in a
    /// group with no override is `None` here.
    pub group: Option<&'a str>,
    pub downstream: &'a Downstream,
}

impl<'a> Target<'a> {
    /// The `downstream` metric label (§9.1): `default`, or the override's group.
    /// Config-defined, so bounded — unlike F7's client-controlled `domain`.
    pub fn label(&self) -> &'a str {
        self.group.unwrap_or(DEFAULT_DOWNSTREAM_LABEL)
    }
}

/// See [`Target::label`].
pub const DEFAULT_DOWNSTREAM_LABEL: &str = "default";
