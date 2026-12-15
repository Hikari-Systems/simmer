//! What an in-process reload (D-119) can and cannot change.
//!
//! A reload drains the running generation and builds a fresh one from the new
//! file: listeners, pools, engine, sweepers, everything. Three parts of the
//! configuration are not owned by a generation, because what they configure is
//! global to the process and is installed exactly once:
//!
//! - `logging` — the tracing subscriber is a process-global;
//! - `telemetry` — its exporters feed that subscriber and the metrics facade;
//! - `admin.metrics` — the Prometheus recorder; `metrics` allows one per process.
//!
//! A reload whose file changes any of them still goes ahead — everything else in
//! it is applied — but these keep the values the process started with, and the
//! reload reports them as needing a process restart. Saying so is the point: a
//! reload that silently kept the old log level would be the control plane lying
//! (CLAUDE.md, the fifth thing that will bite you).
//!
//! The comparison is over the documents' YAML trees, **before** `${VAR}`
//! interpolation. A reload runs in the same process, so the environment cannot
//! have changed between the two, and comparing the raw trees keeps resolved
//! secrets (an OTLP header, say) out of this code entirely.

use serde_yaml_ng::Value;

/// The sections a reload cannot apply, as dotted paths in document order.
pub const PROCESS_SCOPE: [&str; 3] = ["logging", "telemetry", "admin.metrics"];

/// Which of [`PROCESS_SCOPE`] differ between two documents.
///
/// Both are expected to be valid YAML — they have each been through
/// [`super::from_str`] by the time anything asks — but a document that does not
/// parse is treated as differing in every section rather than panicking, since
/// "restart to be sure" is the safe answer to a question this cannot settle.
pub fn process_scope_changes(old: &str, new: &str) -> Vec<String> {
    let (Ok(old), Ok(new)) = (
        serde_yaml_ng::from_str::<Value>(old),
        serde_yaml_ng::from_str::<Value>(new),
    ) else {
        return PROCESS_SCOPE.iter().map(|s| s.to_string()).collect();
    };

    PROCESS_SCOPE
        .iter()
        .filter(|path| lookup(&old, path) != lookup(&new, path))
        .map(|s| s.to_string())
        .collect()
}

/// A dotted path into a mapping tree. An absent key is `Null`, so "unset" and
/// "explicitly null" compare equal — both mean the default.
fn lookup<'a>(tree: &'a Value, path: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    path.split('.')
        .try_fold(tree, |node, key| node.get(key))
        .unwrap_or(&NULL)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "
logging: { level: info, format: json }
admin:
  listen: 127.0.0.1:8080
  auth_token: \"${T}\"
  metrics: true
ramps: { main: { routes: [] } }
";

    #[test]
    fn an_identical_document_changes_nothing() {
        assert!(process_scope_changes(BASE, BASE).is_empty());
    }

    #[test]
    fn routing_and_other_admin_keys_are_not_process_scope() {
        let new = BASE
            .replace("ramps: { main: { routes: [] } }", "ramps: { other: {} }")
            .replace("127.0.0.1:8080", "127.0.0.1:9090");
        assert!(process_scope_changes(BASE, &new).is_empty());
    }

    #[test]
    fn each_process_scope_section_is_reported() {
        let new = BASE
            .replace("level: info", "level: debug")
            .replace("metrics: true", "metrics: false");
        assert_eq!(
            process_scope_changes(BASE, &new),
            vec!["logging".to_string(), "admin.metrics".to_string()]
        );

        let with_telemetry = format!("{BASE}telemetry: {{ endpoint: \"${{E}}\" }}\n");
        assert_eq!(
            process_scope_changes(BASE, &with_telemetry),
            vec!["telemetry".to_string()]
        );
    }

    #[test]
    fn absent_and_null_are_the_same_default() {
        let explicit = format!("{BASE}telemetry: null\n");
        assert!(process_scope_changes(BASE, &explicit).is_empty());
    }

    #[test]
    fn the_comparison_is_before_interpolation() {
        // The reference, not its value: a changed variable NAME is a change.
        let renamed = format!("{BASE}telemetry: {{ endpoint: \"${{OTHER}}\" }}\n");
        let original = format!("{BASE}telemetry: {{ endpoint: \"${{E}}\" }}\n");
        assert_eq!(
            process_scope_changes(&original, &renamed),
            vec!["telemetry".to_string()]
        );
    }

    #[test]
    fn an_unparseable_document_is_every_section() {
        assert_eq!(
            process_scope_changes(BASE, ": : :").len(),
            PROCESS_SCOPE.len()
        );
    }
}
