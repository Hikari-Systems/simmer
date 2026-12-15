//! D-119 — `PATCH /config`'s operations, over the document's YAML tree.
//!
//! An operation names a place with a JSON Pointer (RFC 6901: `/`-separated,
//! `~1` for `/` and `~0` for `~`), and one extension: a segment `key=value`
//! selects the entry of a sequence whose mapping has `key: value`. Every named
//! list in the schema — routes, domain groups, users, tokens, sender rules by
//! `match` — can therefore be addressed by name rather than by a position that
//! moves when something is inserted above it:
//!
//! ```text
//! /ramps/main/routes/name=warming/warmup/schedule
//! ```
//!
//! The operations work on the **raw** document, `${VAR}` references and all,
//! and the result goes through exactly the pipeline a `PUT` does. They are
//! deliberately few: `set` (create or replace), `remove`, and `append` to a
//! sequence. Anything else is a `PUT`.

use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Op {
    pub op: Kind,
    pub path: String,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Set,
    Remove,
    Append,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("operation {index} ({path}): {message}")]
pub struct PatchError {
    pub index: usize,
    pub path: String,
    pub message: String,
}

/// Apply `ops` to the document `text`, in order, and serialise the result.
/// All or nothing: the first failing operation is the error and nothing is
/// returned.
pub fn apply_to_text(text: &str, ops: &[Op]) -> Result<String, PatchError> {
    let mut tree: Value = serde_yaml_ng::from_str(text).map_err(|e| PatchError {
        index: 0,
        path: String::new(),
        message: format!("the current file is not YAML: {e}"),
    })?;
    apply(&mut tree, ops)?;
    serde_yaml_ng::to_string(&tree).map_err(|e| PatchError {
        index: ops.len(),
        path: String::new(),
        message: format!("serialising the result: {e}"),
    })
}

pub fn apply(tree: &mut Value, ops: &[Op]) -> Result<(), PatchError> {
    for (index, op) in ops.iter().enumerate() {
        apply_one(tree, op).map_err(|message| PatchError {
            index,
            path: op.path.clone(),
            message,
        })?;
    }
    Ok(())
}

fn segments(path: &str) -> Result<Vec<String>, String> {
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| "a path starts with '/'".to_string())?;
    if rest.is_empty() {
        return Err("the whole document cannot be replaced by an operation; use PUT".into());
    }
    Ok(rest
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect())
}

/// Where a segment points within a sequence.
fn index_in(items: &[Value], seg: &str) -> Result<usize, String> {
    if let Some((key, want)) = seg.split_once('=') {
        let mut hits = items.iter().enumerate().filter(|(_, item)| {
            item.get(key)
                .is_some_and(|v| scalar_text(v).as_deref() == Some(want))
        });
        let first = hits.next().map(|(i, _)| i);
        if hits.next().is_some() {
            return Err(format!("more than one entry has {key}: {want}"));
        }
        return first.ok_or_else(|| format!("no entry has {key}: {want}"));
    }
    let i: usize = seg
        .parse()
        .map_err(|_| format!("'{seg}' is neither an index nor key=value, in a sequence"))?;
    if i < items.len() {
        Ok(i)
    } else {
        Err(format!(
            "index {i} is past the end ({} entries)",
            items.len()
        ))
    }
}

fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn step<'a>(node: &'a mut Value, seg: &str) -> Result<&'a mut Value, String> {
    match node {
        Value::Mapping(map) => map.get_mut(seg).ok_or_else(|| format!("no key '{seg}'")),
        Value::Sequence(items) => {
            let i = index_in(items, seg)?;
            Ok(&mut items[i])
        }
        _ => Err(format!("'{seg}' is below a scalar")),
    }
}

fn yaml(value: &Option<serde_json::Value>) -> Result<Value, String> {
    let v = value
        .as_ref()
        .ok_or_else(|| "this operation needs a value".to_string())?;
    serde_yaml_ng::to_value(v).map_err(|e| e.to_string())
}

fn apply_one(tree: &mut Value, op: &Op) -> Result<(), String> {
    let segs = segments(&op.path)?;
    let (last, parents) = segs.split_last().expect("segments is never empty");
    let mut node = tree;
    for seg in parents {
        node = step(node, seg)?;
    }

    match op.op {
        Kind::Set => {
            let value = yaml(&op.value)?;
            match node {
                Value::Mapping(map) => {
                    map.insert(Value::String(last.clone()), value);
                }
                Value::Sequence(items) => {
                    let i = index_in(items, last)?;
                    items[i] = value;
                }
                Value::Null => {
                    let mut map = Mapping::new();
                    map.insert(Value::String(last.clone()), value);
                    *node = Value::Mapping(map);
                }
                _ => return Err(format!("'{last}' is below a scalar")),
            }
        }
        Kind::Remove => {
            if op.value.is_some() {
                return Err("remove takes no value".into());
            }
            match node {
                Value::Mapping(map) => {
                    map.remove(last.as_str())
                        .ok_or_else(|| format!("no key '{last}'"))?;
                }
                Value::Sequence(items) => {
                    let i = index_in(items, last)?;
                    items.remove(i);
                }
                _ => return Err(format!("'{last}' is below a scalar")),
            }
        }
        Kind::Append => {
            let value = yaml(&op.value)?;
            let target = step(node, last)?;
            match target {
                Value::Sequence(items) => items.push(value),
                Value::Null => *target = Value::Sequence(vec![value]),
                _ => return Err(format!("'{last}' is not a sequence")),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOC: &str = "
admin: { auth_token: \"${T}\" }
ramps:
  main:
    routes:
      - name: warming
        warmup: { schedule: [10, 20] }
      - name: overflow
        overflow: true
";

    fn op(kind: Kind, path: &str, value: Option<serde_json::Value>) -> Op {
        Op {
            op: kind,
            path: path.into(),
            value,
        }
    }

    fn tree(text: &str) -> Value {
        serde_yaml_ng::from_str(text).unwrap()
    }

    #[test]
    fn set_by_name_replaces_a_nested_value_and_keeps_references() {
        let out = apply_to_text(
            DOC,
            &[op(
                Kind::Set,
                "/ramps/main/routes/name=warming/warmup/schedule",
                Some(json!([5, 50, 500])),
            )],
        )
        .unwrap();
        let t = tree(&out);
        assert_eq!(
            t["ramps"]["main"]["routes"][0]["warmup"]["schedule"],
            tree("[5, 50, 500]")
        );
        assert_eq!(t["admin"]["auth_token"], Value::String("${T}".into()));
    }

    #[test]
    fn set_creates_a_missing_key_and_index_addresses_work() {
        let mut t = tree(DOC);
        apply(
            &mut t,
            &[op(
                Kind::Set,
                "/ramps/main/routes/1/overflow",
                Some(json!(false)),
            )],
        )
        .unwrap();
        apply(
            &mut t,
            &[op(
                Kind::Set,
                "/ramps/main/strict_senders",
                Some(json!(true)),
            )],
        )
        .unwrap();
        assert_eq!(
            t["ramps"]["main"]["routes"][1]["overflow"],
            Value::Bool(false)
        );
        assert_eq!(t["ramps"]["main"]["strict_senders"], Value::Bool(true));
    }

    #[test]
    fn remove_and_append() {
        let mut t = tree(DOC);
        apply(
            &mut t,
            &[
                op(Kind::Remove, "/ramps/main/routes/name=overflow", None),
                op(
                    Kind::Append,
                    "/ramps/main/routes",
                    Some(json!({"name": "new"})),
                ),
            ],
        )
        .unwrap();
        let names: Vec<_> = t["ramps"]["main"]["routes"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["warming", "new"]);
    }

    #[test]
    fn pointer_escapes_are_decoded() {
        let mut t = tree("telemetry: { headers: {} }\n");
        apply(
            &mut t,
            &[op(
                Kind::Set,
                "/telemetry/headers/a~1b~0c",
                Some(json!("${H}")),
            )],
        )
        .unwrap();
        assert_eq!(
            t["telemetry"]["headers"]["a/b~c"],
            Value::String("${H}".into())
        );
    }

    #[test]
    fn every_failure_says_which_operation_and_why() {
        let cases = [
            (
                op(
                    Kind::Set,
                    "/ramps/main/routes/name=nonesuch/x",
                    Some(json!(1)),
                ),
                "no entry has name: nonesuch",
            ),
            (op(Kind::Remove, "/ramps/nope", None), "no key 'nope'"),
            (op(Kind::Set, "/", Some(json!(1))), "use PUT"),
            (op(Kind::Set, "ramps", Some(json!(1))), "starts with '/'"),
            (
                op(Kind::Set, "/ramps/main/routes/7", Some(json!(1))),
                "past the end",
            ),
            (
                op(Kind::Append, "/admin/auth_token", Some(json!(1))),
                "not a sequence",
            ),
            (op(Kind::Set, "/admin/x", None), "needs a value"),
            (
                op(Kind::Remove, "/admin/auth_token", Some(json!(1))),
                "takes no value",
            ),
        ];
        for (o, want) in cases {
            let e = apply(
                &mut tree(DOC),
                &[op(Kind::Set, "/ok", Some(json!(1))), o.clone()],
            )
            .unwrap_err();
            assert_eq!(e.index, 1, "{o:?}");
            assert!(e.message.contains(want), "{o:?}: {}", e.message);
        }
    }

    #[test]
    fn an_ambiguous_name_is_refused_not_guessed() {
        let doc = "l: [{name: a}, {name: a}]\n";
        let e = apply(&mut tree(doc), &[op(Kind::Remove, "/l/name=a", None)]).unwrap_err();
        assert!(e.message.contains("more than one"), "{}", e.message);
    }

    #[test]
    fn an_operation_body_with_an_unknown_field_is_refused() {
        let r: Result<Op, _> =
            serde_json::from_value(json!({"op": "set", "path": "/a", "value": 1, "from": "/b"}));
        assert!(r.is_err());
    }
}
