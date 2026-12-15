//! D-119 — secrets in the configuration file must be `${VAR}` references.
//!
//! §4 says secrets are supplied by `${ENV_VAR}` interpolation, and every shipped
//! configuration does it, but nothing in §4.2 refuses a literal. Once the admin
//! API can hand the file back out (`GET /config`) and take one in (`PUT`,
//! `PATCH`), a literal password becomes a password in an HTTP response, in an MCP
//! transcript, in a model's context. So the control plane checks, and refuses:
//!
//! - a write whose document carries a literal secret is `400`;
//! - a read of a file that carries one is `409`, with no YAML;
//! - startup and reload only **warn** — §4.2 is unchanged for a deployment that
//!   never uses the API.
//!
//! The check runs over the **raw** document, before interpolation, so it never
//! sees a resolved value and can never report one. It reports paths only.
//!
//! "Likely secret" is two rules: a short list of known paths, and a name
//! heuristic for anything added later. The heuristic is pinned against every
//! field name in `config/mod.rs` by a test, so a new key that trips it — or
//! should — is noticed in review rather than in production.

use serde_yaml_ng::Value;

/// Paths that are secrets whatever their key is called, by mapping keys from
/// the root with sequence indices ignored. `*` matches any one key.
const EXPLICIT: &[&[&str]] = &[&["database", "url"], &["telemetry", "headers", "*"]];

/// Keys that look secret by name but hold a file path, an identifier, or
/// nothing sensitive.
const NOT_SECRET: &[&str] = &["private_key", "certificate", "username"];

/// Whether a key's **name** marks its value as a secret.
pub fn is_secret_name(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if NOT_SECRET.contains(&k.as_str()) {
        return false;
    }
    k.contains("password")
        || k.contains("passwd")
        || k.contains("secret")
        || k.contains("token")
        || k == "api_key"
        || k == "apikey"
        || k.ends_with("_key")
        || k.ends_with("_hash")
}

/// Whether `s` is exactly one `${VAR}` reference — the only form a secret may
/// take. Partly templated values (`postgres://u:pw@${HOST}/db`) still carry a
/// literal, and are refused.
pub fn is_env_reference(s: &str) -> bool {
    s.strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|name| !name.is_empty() && !name.contains(['{', '}', '$']))
}

/// Every path in the document where a likely-secret field holds a literal,
/// in document order. `Err` when the text is not YAML at all, which the
/// caller must treat as "cannot tell" rather than "none".
pub fn literal_secrets(text: &str) -> Result<Vec<String>, String> {
    let tree: Value = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    let mut found = Vec::new();
    walk(
        &tree,
        &mut Vec::new(),
        &mut String::new(),
        false,
        &mut found,
    );
    Ok(found)
}

fn explicit(keys: &[String]) -> bool {
    EXPLICIT.iter().any(|pattern| {
        pattern.len() == keys.len()
            && pattern
                .iter()
                .zip(keys)
                .all(|(p, k)| *p == "*" || *p == k.as_str())
    })
}

fn walk(
    value: &Value,
    keys: &mut Vec<String>,
    path: &mut String,
    secret: bool,
    found: &mut Vec<String>,
) {
    match value {
        Value::Mapping(map) => {
            for (k, v) in map {
                let name = k.as_str().unwrap_or("<non-string key>").to_string();
                let mark = path.len();
                if path.is_empty() {
                    path.push_str(&name);
                } else {
                    path.push('.');
                    path.push_str(&name);
                }
                keys.push(name.clone());
                let is_secret = is_secret_name(&name) || explicit(keys);
                walk(v, keys, path, is_secret, found);
                keys.pop();
                path.truncate(mark);
            }
        }
        Value::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                let mark = path.len();
                path.push_str(&format!("[{i}]"));
                // A list under a secret-named key (`tokens:`) is a container, not
                // a value: its entries are judged by their own keys.
                walk(item, keys, path, false, found);
                path.truncate(mark);
            }
        }
        Value::Null => {}
        Value::String(s) if !secret || s.is_empty() || is_env_reference(s) => {}
        _ if !secret => {}
        // A literal string, or a number or boolean where a secret belongs.
        _ => found.push(path.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_reference_passes() {
        assert!(is_env_reference("${DATABASE_URL}"));
        assert!(!is_env_reference("hunter2"));
        assert!(!is_env_reference("postgres://u:pw@${HOST}/db"));
        assert!(!is_env_reference("${A}${B}"));
        assert!(!is_env_reference("${}"));
        assert!(!is_env_reference(" ${A}"));
    }

    #[test]
    fn literal_secrets_are_found_by_path_and_references_pass() {
        let doc = r#"
server:
  tls: { certificate: /etc/c.pem, private_key: /etc/k.pem }
  auth:
    users:
      - { name: app, password_hash: "$argon2id$v=19$...", grants: {} }
      - { name: ok, password_hash: "${HASH}" }
database: { url: "postgres://simmer:pw@db/simmer" }
admin:
  auth_token: "${T}"
  tokens:
    - { name: oncall, token: "literal-token-value" }
telemetry:
  headers: { x-honeycomb-team: "abc123", x-ok: "${HC}" }
  recipient_hash_key: 1234567890123456
ramps:
  main:
    routes:
      - name: r
        downstream:
          auth: { username: apikey, password: "SG.secret" }
"#;
        assert_eq!(
            literal_secrets(doc).unwrap(),
            vec![
                "server.auth.users[0].password_hash",
                "database.url",
                "admin.tokens[0].token",
                "telemetry.headers.x-honeycomb-team",
                "telemetry.recipient_hash_key",
                "ramps.main.routes[0].downstream.auth.password",
            ]
        );
    }

    #[test]
    fn empty_and_null_count_as_unset() {
        let doc =
            "admin: { auth_token: \"\", tokens: [] }\ntelemetry: { recipient_hash_key: null }\n";
        assert!(literal_secrets(doc).unwrap().is_empty());
    }

    #[test]
    fn the_shipped_configurations_carry_no_literal_secret() {
        for (name, text) in [
            ("simmer.yaml", include_str!("../../simmer.yaml")),
            (
                "simmer.acceptance.yaml",
                include_str!("../../simmer.acceptance.yaml"),
            ),
        ] {
            assert_eq!(
                literal_secrets(text).unwrap(),
                Vec::<String>::new(),
                "{name}"
            );
        }
    }

    #[test]
    fn not_yaml_is_an_error_not_a_clean_bill() {
        assert!(literal_secrets(": : :").is_err());
    }

    /// The heuristic, pinned against every field name the schema declares. A
    /// new field that changes this set is a decision: either it is a secret and
    /// belongs here, or it is not and belongs in `NOT_SECRET`.
    #[test]
    fn the_heuristic_flags_exactly_these_schema_fields() {
        let schema = include_str!("mod.rs");
        let mut flagged: Vec<&str> = schema
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub "))
            .filter_map(|l| l.split_once(':').map(|(name, _)| name.trim()))
            .filter(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .filter(|name| is_secret_name(name))
            .collect();
        flagged.sort_unstable();
        flagged.dedup();
        assert_eq!(
            flagged,
            vec![
                "auth_token",
                "password",
                "password_hash",
                "recipient_hash_key",
                "token",
                "tokens"
            ]
        );
    }
}
