//! Claude Code 2.1.358 parses the two coordinates as positive safe integers.
//! Preserve the ordered Zod issues for the SDK and the shorter model diagnostic.

use super::{ops, LSP_OPERATIONS_LOCKED, LSP_TOOL_NAME, LSP_TOOL_SCHEMA};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use once_cell::sync::Lazy;
use serde_json::json;
use tool_api::native_schema::{collect_flat_issues, flat_error_358, NativeSchemaError};
use tool_api::tool_trait::generated_builtin_result;

const FIELDS: [&str; 5] = ["operation", "filePath", "line", "character", "query"];

// The shared collector owns required fields, types and exact UTF-16 extra keys.
// Check the enum and integer refinements separately, in declaration order.
static INPUT_SHAPE: Lazy<Utf16JsonProjection> = Lazy::new(|| {
    let mut shape = LSP_TOOL_SCHEMA.clone();
    for (field, kind) in [
        ("operation", "string"),
        ("line", "number"),
        ("character", "number"),
    ] {
        shape
            .replace_pointer_projection(
                &format!("/properties/{field}"),
                generated_builtin_result(&json!({ "type": kind })),
            )
            .expect("LSP schema contains the refined field");
    }
    shape
});

fn check_position(issues: &mut Vec<Utf16JsonProjection>, field: &str, number: f64) {
    if !number.is_finite() {
        return; // The shared collector reports non-finite numbers.
    }
    if number.fract() != 0.0 {
        issues.push(generated_builtin_result(&json!({
            "expected": "int", "format": "safeint", "code": "invalid_type",
            "path": [field], "message": "Invalid input: expected int, received number"
        })));
        return;
    }
    if number.abs() > ops::MAX_LSP_POSITION as f64 {
        let max = ops::MAX_LSP_POSITION as i64;
        let (code, key, limit, message) = if number.is_sign_negative() {
            (
                "too_small",
                "minimum",
                -max,
                "Too small: expected int to be >=",
            )
        } else {
            ("too_big", "maximum", max, "Too big: expected int to be <=")
        };
        issues.push(generated_builtin_result(&json!({
            "code": code, (key): limit, "note": "Integers must be within the safe integer range.",
            "origin": "int", "inclusive": true, "path": [field],
            "message": format!("{message}{limit}")
        })));
    }
    if number <= 0.0 {
        issues.push(generated_builtin_result(&json!({
            "origin": "number", "code": "too_small", "minimum": 0, "inclusive": false,
            "path": [field], "message": "Too small: expected number to be >0"
        })));
    }
}

pub(super) fn parse(input: &Utf16JsonProjection) -> Result<Utf16JsonProjection, NativeSchemaError> {
    let mut parsed = input.clone();
    // Native repairs only canonical JS number spellings. In particular, "1.5"
    // produces the int issue, while "1.0" remains a string type issue.
    for pointer in ["/line", "/character"] {
        let Some(text) = input.string_at(pointer) else {
            continue;
        };
        let Ok(number) = Utf16JsonProjection::parse(text) else {
            continue;
        };
        if number.number_at("").is_some_and(f64::is_finite)
            && number.to_json_string().ok().as_deref() == Some(text)
        {
            parsed
                .replace_pointer_projection(pointer, number)
                .expect("existing LSP coordinate");
        }
    }
    let mut issues = collect_flat_issues(&INPUT_SHAPE, &parsed)
        .expect("LSP base schema is a strict flat object");
    if parsed.object_entries().is_some() {
        if !parsed
            .string_at("/operation")
            .is_some_and(|op| LSP_OPERATIONS_LOCKED.contains(&op))
        {
            // A missing or non-string enum also produces invalid_value.
            issues.retain(|issue| issue.string_at("/path/0") != Some("operation"));
            let options = LSP_OPERATIONS_LOCKED
                .map(|op| format!("\"{op}\""))
                .join("|");
            issues.push(generated_builtin_result(&json!({
                "code": "invalid_value", "values": LSP_OPERATIONS_LOCKED, "path": ["operation"],
                "message": format!("Invalid option: expected one of {options}")
            })));
        }
        for field in ["line", "character"] {
            if let Some(number) = parsed.number_at(&format!("/{field}")) {
                check_position(&mut issues, field, number);
            }
        }
    }
    if !issues.is_empty() {
        issues.sort_by_key(|issue| {
            FIELDS
                .iter()
                .position(|field| Some(*field) == issue.string_at("/path/0"))
                .unwrap_or(FIELDS.len())
        });
        return Err(flat_error_358(LSP_TOOL_NAME, issues));
    }
    // Zod emits declared fields in schema order and never forwards __proto__.
    let fields = FIELDS
        .into_iter()
        .filter(|field| parsed.contains_property(field))
        .map(|field| {
            let value = parsed
                .subprojection(&format!("/{field}"))
                .expect("validated LSP field");
            (field.to_owned(), value)
        })
        .collect();
    Ok(Utf16JsonProjection::object(fields).expect("validated LSP arguments"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(json: &str) -> Utf16JsonProjection {
        Utf16JsonProjection::parse(json).unwrap()
    }

    #[test]
    fn preserves_safe_coordinates_and_source_strings_in_schema_order() {
        let accepted = parse(&source(
            r#"{"line":"9007199254740991","query":"q\ud800","character":"4294967297","filePath":"a\udfff","operation":"workspaceSymbol","__proto__":0}"#,
        )).unwrap();
        assert_eq!(
            accepted.to_json_string().unwrap(),
            r#"{"operation":"workspaceSymbol","filePath":"a\udfff","line":9007199254740991,"character":4294967297,"query":"q\ud800"}"#
        );
    }

    #[test]
    fn zero_position_falls_back_to_exact_sdk_diagnostic() {
        let error = parse(&source(
            r#"{"operation":"hover","filePath":"probe.zz","line":0,"character":18}"#,
        ))
        .unwrap_err();
        assert_eq!(error.display, error.raw);
        assert_eq!(
            error.raw.string_at(""),
            Some(
                r#"[
  {
    "origin": "number",
    "code": "too_small",
    "minimum": 0,
    "inclusive": false,
    "path": [
      "line"
    ],
    "message": "Too small: expected number to be >0"
  }
]"#
            )
        );
    }

    #[test]
    fn mixed_issues_keep_raw_order_and_group_model_errors() {
        let error = parse(&source(
            r#"{"query":3,"filePath":false,"character":"-0.4","line":0,"zz":23}"#,
        ))
        .unwrap_err();
        let raw = source(error.raw.string_at("").unwrap());
        assert_eq!(raw.string_at("/0/code"), Some("invalid_value"));
        assert_eq!(raw.string_at("/1/path/0"), Some("filePath"));
        assert_eq!(raw.string_at("/2/code"), Some("too_small"));
        assert_eq!(raw.string_at("/3/format"), Some("safeint"));
        assert_eq!(raw.string_at("/4/path/0"), Some("query"));
        assert_eq!(raw.string_at("/5/code"), Some("unrecognized_keys"));
        let options = raw.string_at("/0/message").unwrap();
        let expected = format!(
            "LSP failed due to the following issues:\n\
             An unexpected parameter `zz` was provided\n\
             The parameter `filePath` type is expected as `string` but provided as `boolean`\n\
             The parameter `character` type is expected as `int` but provided as `number`\n\
             The parameter `query` type is expected as `string` but provided as `number`\n\
             The parameter `operation` is invalid: {options}\n\
             The parameter `line` is invalid: Too small: expected number to be >0"
        );
        assert_eq!(error.display.string_at(""), Some(expected.as_str()));
    }

    #[test]
    fn range_checks_do_not_truncate_to_u32_or_accept_noncanonical_strings() {
        let error = parse(&source(
            r#"{"operation":"hover","filePath":"a","line":-9007199254740992,"character":"9007199254740992"}"#,
        )).unwrap_err();
        let raw = source(error.raw.string_at("").unwrap());
        assert_eq!(raw.number_at("/0/minimum"), Some(-9_007_199_254_740_991.0));
        assert_eq!(raw.number_at("/1/minimum"), Some(0.0));
        assert_eq!(raw.number_at("/2/maximum"), Some(9_007_199_254_740_991.0));
        let error = parse(&source(
            r#"{"operation":"hover","filePath":"a","line":"1.0","character":" 2 "}"#,
        ))
        .unwrap_err();
        let raw = source(error.raw.string_at("").unwrap());
        assert_eq!(raw.string_at("/0/expected"), Some("number"));
        assert_eq!(raw.string_at("/1/expected"), Some("number"));
    }

    #[test]
    fn unexpected_keys_escape_controls_and_limit_individual_names() {
        let error = parse(&source(
            r#"{"operation":"hover","filePath":"a","line":1,"character":1,"<x>\n\ud800":2}"#,
        ))
        .unwrap_err();
        assert_eq!(
            error.raw.string_at(""),
            Some(r#"[{"code":"unrecognized_keys","path":[],"keys":["‹x›\\u{A}\\u{D800}"]}]"#)
        );
        let input = json!({"operation":"hover","filePath":"a","line":1,"character":1,
            ("x".repeat(39) + "😀" + &"q".repeat(30)): 2});
        let error = parse(&source(&input.to_string())).unwrap_err();
        let expected = format!("{}… [+8 chars] …{}", "x".repeat(39), "q".repeat(24));
        assert_eq!(
            source(error.raw.string_at("").unwrap()).string_at("/0/keys/0"),
            Some(expected.as_str())
        );
    }

    #[test]
    fn unexpected_key_limit_leaves_room_for_mandatory_parameters() {
        let mut input = json!({"operation":"hover","query":420,"character":null});
        for index in 0..21 {
            input[format!("extra{index}")] = json!(index);
        }
        let error = parse(&source(&input.to_string())).unwrap_err();
        let model = error.display.string_at("").unwrap();
        assert!(model.contains("An unexpected parameter `extra15` was provided"));
        assert!(!model.contains("extra16"));
        assert!(model.ends_with("The parameter `query` type is expected as `string` but provided as `number`\n(5 more parameters not listed)"));
        assert!(error.raw.string_at("").unwrap().contains("extra20"));
    }
}
