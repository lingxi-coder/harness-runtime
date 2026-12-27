//! Scoped conversation data requests. These never enter the owner's DataHost.
use super::{id, label, object, only, query, Principal, Value, SPEC};
use std::collections::BTreeMap;

/// Opt-in Team worker tool, independent of the pinned report offers.
pub const NAME: &str = "TeamDataset";

/// Canonical schema and description shared with the host.
pub fn spec() -> &'static Value {
    &SPEC["tools"][NAME]
}

/// Only these operations can be replayed without a durable step.
pub fn read_only(action: &str) -> bool {
    matches!(action, "list" | "describe" | "query")
}

fn field_id(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && !key.as_bytes()[0].is_ascii_digit()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !matches!(
            key,
            "__proto__"
                | "constructor"
                | "prototype"
                | "_record"
                | "_revision"
                | "_schemaVersion"
                | "_partition"
                | "_archived"
        )
}

fn valid_title(s: &str) -> bool {
    !s.trim().is_empty()
        && s.encode_utf16().count() <= 120
        && !s
            .chars()
            .any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn valid_value(v: &Value, kind: &str) -> bool {
    match kind {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "number" => v.is_number(),
        "integer" => v
            .as_i64()
            .is_some_and(|i| i.unsigned_abs() <= 9_007_199_254_740_991),
        _ => false,
    }
}

fn row(value: &Value, schema: Option<&BTreeMap<String, String>>) -> Result<(), String> {
    let values = object(value, "record value")?;
    if !(1..=32).contains(&values.len()) || value.to_string().len() > 8192 {
        return Err("Supply 1 to 32 fields in at most 8192 bytes.".into());
    }
    if schema.is_some_and(|fields| fields.len() != values.len()) {
        return Err("Supply every field of the new table in its first row.".into());
    }
    for (key, v) in values {
        let valid = match schema {
            Some(fields) => fields.get(key).is_some_and(|kind| valid_value(v, kind)),
            None => v.is_number() || v.is_boolean() || v.is_string(),
        };
        if !field_id(key) || !valid {
            return Err("Use field IDs and scalar values matching the table schema.".into());
        }
    }
    Ok(())
}

/// Validate the complete operation at both worker and broker boundaries.
/// Returns true for reads. Actual audience and actor are determined by the server.
pub fn validate(input: &Value) -> Result<bool, String> {
    let args = object(input, "arguments")?;
    if input.to_string().len() > 65_536 {
        return Err("Request too large.".into());
    }
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match action {
        "list" => {
            only(args, &["action"], &["after", "limit"])?;
            if args.contains_key("after") {
                id(args, "after")?;
            }
            if let Some(limit) = args.get("limit") {
                if !matches!(limit.as_u64(), Some(1..=20)) {
                    return Err("List limit must be an integer from 1 to 20.".into());
                }
            }
        }
        "describe" => {
            only(args, &["action", "dataset"], &[])?;
            id(args, "dataset")?;
        }
        "query" => {
            only(args, &["action", "dataset", "query"], &[])?;
            // Share the structured query grammar; this does not dispatch to an owner host.
            let mut fields = args.clone();
            fields.remove("action");
            query(&fields, &Principal::Owner)?;
            let q = &args["query"];
            if q.to_string().len() > 8192
                || ["select", "groupBy"].iter().any(|key| {
                    q.get(*key).is_some_and(|v| {
                        !v.as_array().is_some_and(|ids| {
                            ids.iter().all(|id| id.as_str().is_some_and(field_id))
                        })
                    })
                })
                || ["orderBy", "aggregates"]
                    .iter()
                    .any(|key| q.get(*key).is_some_and(|v| !v.is_array()))
            {
                return Err("Use a bounded structured query with authorized field IDs.".into());
            }
        }
        "create" => {
            only(args, &["action", "title", "fields"], &["value"])?;
            if !valid_title(&label(args, "title", 120)?) {
                return Err("A table title is required.".into());
            }
            let fields = args["fields"]
                .as_array()
                .filter(|a| (1..=32).contains(&a.len()))
                .ok_or("Supply 1 to 32 fields.")?;
            let mut schema = BTreeMap::new();
            for field in fields {
                let f = object(field, "field")?;
                only(f, &["id", "label", "type"], &[])?;
                let key = id(f, "id")?;
                let kind = label(f, "type", 7)?;
                if !field_id(&key)
                    || !valid_title(&label(f, "label", 120)?)
                    || !matches!(kind.as_str(), "string" | "number" | "integer" | "boolean")
                    || schema.insert(key, kind).is_some()
                {
                    return Err("Use a unique field ID, label and supported type.".into());
                }
            }
            if let Some(v) = args.get("value") {
                row(v, Some(&schema))?;
            }
        }
        "insert" => {
            only(args, &["action", "dataset", "value"], &[])?;
            id(args, "dataset")?;
            row(&args["value"], None)?;
        }
        "patch" => {
            only(args, &["action", "dataset", "record", "changes"], &[])?;
            id(args, "dataset")?;
            id(args, "record")?;
            row(&args["changes"], None)?;
        }
        _ => return Err("Expected list, describe, query, create, insert or patch.".into()),
    }
    Ok(read_only(action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conversation_vectors_and_report_isolation() {
        for vector in spec()["vectors"].as_array().unwrap() {
            let args = &vector["input"];
            let result = validate(args);
            assert_eq!(result.is_ok(), vector["valid"], "{vector}");
            if let Ok(read) = result {
                assert_eq!(
                    read,
                    spec()["actions"][args["action"].as_str().unwrap()]["readOnly"]
                );
            }
            for who in [Principal::Owner, Principal::Bot(vec![])] {
                assert!(super::super::parse(NAME, args, &who).is_err());
            }
        }
    }

    #[test]
    fn no_identity_or_schema_overrides() {
        let field = json!({"id":"total","type":"integer","label":"Total"});
        for bad in [
            json!({"action":"create","title":"x","fields":[field,field]}),
            json!({"action":"create","title":"x","fields":[field],"value":{"total":1.5}}),
            json!({"action":"insert","dataset":"x","value":{"_record":"y"}}),
            json!({"action":"insert","dataset":"x","value":{"x":"a".repeat(8192)}}),
            json!({"action":"patch","dataset":"x","record":"r","changes":{} }),
            json!({"action":"query","dataset":"x","query":{"actor":"user"}}),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }
    }
}
