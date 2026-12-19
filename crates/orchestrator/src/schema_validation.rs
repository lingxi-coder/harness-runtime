//! JSON-Schema input validation for tool dispatch, adapted to source-backed
//! tool schemas and inputs. Rich schemas use an ephemeral reversible consumer
//! namespace; diagnostics are restored to UTF-16 source projections before
//! crossing this module boundary.

use boon::{Compiler, Schemas, ValidationError};
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonConsumer, Utf16JsonProjection};
use tool_api::native_schema::{
    format_issues as format_source_issues, format_raw_issues, NativeSchemaError,
};
use tool_api::Tool;

fn compiled_schema_pattern(pattern: &str) -> Result<regex::Regex, regex::Error> {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    // Bound retained text as well as entry count. Long legal expressions still
    // compile; they are simply uncached when one exceeds the entire budget.
    const MAX_CACHED: usize = 64;
    const MAX_PATTERN_BYTES: usize = 256 * 1024;
    static CACHE: std::sync::OnceLock<Mutex<VecDeque<(String, regex::Regex)>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Some((_, compiled)) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(key, _)| key == pattern)
    {
        return Ok(compiled.clone());
    }
    // Compilation and validation never hold the shared cache lock.
    let compiled = regex::Regex::new(pattern)?;
    if pattern.len() <= MAX_PATTERN_BYTES {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.iter().any(|(key, _)| key == pattern) {
            while guard.len() >= MAX_CACHED
                || guard.iter().map(|(key, _)| key.len()).sum::<usize>() + pattern.len()
                    > MAX_PATTERN_BYTES
            {
                guard.pop_front();
            }
            guard.push_back((pattern.to_owned(), compiled.clone()));
        }
    }
    Ok(compiled)
}

struct CompiledInputSchema {
    schemas: Schemas,
    index: boon::SchemaIndex,
}

fn schema_has_external_dependencies(schema: &serde_json::Value) -> bool {
    fn builtin_draft(reference: &str) -> bool {
        let reference = reference.strip_suffix('#').unwrap_or(reference);
        let Some(path) = reference
            .strip_prefix("https://")
            .or_else(|| reference.strip_prefix("http://"))
        else {
            return false;
        };
        matches!(
            path,
            "json-schema.org/schema"
                | "json-schema.org/draft/2020-12/schema"
                | "json-schema.org/draft/2019-09/schema"
                | "json-schema.org/draft-07/schema"
                | "json-schema.org/draft-06/schema"
                | "json-schema.org/draft-04/schema"
        )
    }
    let mut pending = vec![schema];
    while let Some(value) = pending.pop() {
        match value {
            serde_json::Value::Object(object) => {
                for (key, value) in object {
                    if let Some(reference) = value.as_str() {
                        match key.as_str() {
                            "$ref" | "$dynamicRef" | "$recursiveRef"
                                if !reference.is_empty() && !reference.starts_with('#') =>
                            {
                                return true
                            }
                            "$schema" if !builtin_draft(reference) => return true,
                            _ => {}
                        }
                    }
                    pending.push(value);
                }
            }
            serde_json::Value::Array(values) => pending.extend(values),
            _ => {}
        }
    }
    false
}

fn compiled_input_schema(
    schema: &serde_json::Value,
) -> Option<std::sync::Arc<CompiledInputSchema>> {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, OnceLock};
    const URL: &str = "mem://tool-input-schema";
    const MAX_CACHED: usize = 32;
    static CACHE: OnceLock<Mutex<VecDeque<(serde_json::Value, Arc<CompiledInputSchema>)>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Some((_, compiled)) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(key, _)| key == schema)
    {
        return Some(Arc::clone(compiled));
    }
    let mut schemas = Schemas::new();
    let mut compiler = Compiler::new();
    if let Err(error) = compiler.add_resource(URL, schema.clone()) {
        tracing::warn!(error = %error, "tool input_schema failed to load (treating as PASS — host schema bug)");
        return None;
    }
    let index = match compiler.compile(URL, &mut schemas) {
        Ok(index) => index,
        Err(error) => {
            tracing::warn!(error = %error, "tool input_schema failed to compile (treating as PASS — host schema bug)");
            return None;
        }
    };
    let compiled = Arc::new(CompiledInputSchema { schemas, index });
    // Only cache schemas whose dependencies are fixed by this exact root value.
    if schema_has_external_dependencies(schema) {
        return Some(compiled);
    }
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Concurrent cold misses may compile twice, but only retain one entry.
    if let Some((_, existing)) = guard.iter().find(|(key, _)| key == schema) {
        return Some(Arc::clone(existing));
    }
    if guard.len() >= MAX_CACHED {
        guard.pop_front();
    }
    guard.push_back((schema.clone(), Arc::clone(&compiled)));
    Some(compiled)
}

fn js_keys(object: &serde_json::Map<String, serde_json::Value>) -> Vec<&String> {
    fn index(key: &str) -> Option<u32> {
        let n = key.parse::<u32>().ok()?;
        (n != u32::MAX && n.to_string() == key).then_some(n)
    }
    let mut keys: Vec<_> = object.keys().collect();
    keys.sort_by_key(|key| index(key).map_or((1, 0), |n| (0, n)));
    keys
}

fn js_number(value: &serde_json::Number) -> String {
    let n = value
        .as_f64()
        .expect("JSON number has an f64 representation");
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return "null".into();
    }
    if n.abs() >= 1e21 || n.abs() < 1e-6 {
        let scientific = format!("{n:e}");
        let (mantissa, exponent) = scientific.split_once('e').expect("scientific exponent");
        let exponent: i32 = exponent.parse().expect("numeric exponent");
        format!(
            "{mantissa}e{}{exponent}",
            if exponent >= 0 { "+" } else { "" }
        )
    } else {
        n.to_string()
    }
}

/// JSON.stringify(value, null, 2), including JS Number and property ordering.
fn js_json(value: &serde_json::Value, pretty: bool) -> String {
    fn render(value: &serde_json::Value, level: usize, pretty: bool) -> String {
        use serde_json::Value;
        match value {
            Value::Number(n) => js_number(n),
            Value::Array(array) if !array.is_empty() => {
                let values: Vec<_> = array.iter().map(|v| render(v, level + 1, pretty)).collect();
                if pretty {
                    format!(
                        "[\n{}{}\n{}]",
                        "  ".repeat(level + 1),
                        values.join(&format!(",\n{}", "  ".repeat(level + 1))),
                        "  ".repeat(level)
                    )
                } else {
                    format!("[{}]", values.join(","))
                }
            }
            Value::Object(object) if !object.is_empty() => {
                let values: Vec<_> = js_keys(object)
                    .into_iter()
                    .map(|key| {
                        format!(
                            "{}:{}{}",
                            serde_json::to_string(key).unwrap(),
                            if pretty { " " } else { "" },
                            render(&object[key], level + 1, pretty)
                        )
                    })
                    .collect();
                if pretty {
                    format!(
                        "{{\n{}{}\n{}}}",
                        "  ".repeat(level + 1),
                        values.join(&format!(",\n{}", "  ".repeat(level + 1))),
                        "  ".repeat(level)
                    )
                } else {
                    format!("{{{}}}", values.join(","))
                }
            }
            _ => serde_json::to_string(value).expect("JSON value"),
        }
    }
    render(value, 0, pretty)
}

fn js_value_eq(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    if left.is_number() && right.is_number() {
        left.as_f64() == right.as_f64()
    } else {
        left == right
    }
}

#[cfg(test)]
fn issue_path(path: &[serde_json::Value]) -> String {
    let mut result = String::new();
    for (index, part) in path.iter().enumerate() {
        if let Some(key) = part.as_str() {
            if index != 0 {
                result.push('.');
            }
            result.push_str(key);
        } else {
            result.push_str(&format!("[{part}]"));
        }
    }
    result
}

#[cfg(test)]
fn format_issues(name: &str, issues: &[serde_json::Value]) -> String {
    let mut missing = Vec::new();
    let mut unexpected = Vec::new();
    let mut types = Vec::new();
    for issue in issues {
        let path = issue_path(issue["path"].as_array().map_or(&[][..], Vec::as_slice));
        let message = issue["message"].as_str().unwrap_or("");
        match issue["code"].as_str() {
            Some("invalid_type") if message.contains("received undefined") => {
                missing.push(format!("The required parameter `{path}` is missing"))
            }
            Some("invalid_type") => {
                let received = message
                    .split_once("received ")
                    .map(|(_, suffix)| {
                        suffix
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect::<String>()
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".into());
                let expected = issue["expected"].as_str().unwrap_or("undefined");
                types.push(format!("The parameter `{path}` type is expected as `{expected}` but provided as `{received}`"));
            }
            Some("unrecognized_keys") => {
                if let Some(keys) = issue["keys"].as_array() {
                    unexpected.extend(
                        keys.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(|key| format!("An unexpected parameter `{key}` was provided")),
                    );
                }
            }
            _ => {}
        }
    }
    let messages: Vec<_> = missing.into_iter().chain(unexpected).chain(types).collect();
    if messages.is_empty() {
        js_json(&serde_json::Value::Array(issues.to_vec()), true)
    } else {
        format!(
            "{name} failed due to the following {}:\n{}",
            if messages.len() == 1 {
                "issue"
            } else {
                "issues"
            },
            messages.join("\n")
        )
    }
}

fn value_type(value: Option<&serde_json::Value>) -> &'static str {
    use serde_json::Value;
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn quoted_options(values: &[serde_json::Value], separator: &str) -> String {
    values
        .iter()
        .map(|value| js_json(value, false))
        .collect::<Vec<_>>()
        .join(separator)
}

/// Recursively flatten a boon [`ValidationError`] into concise leaf messages.
fn flatten(err: &ValidationError, out: &mut Vec<String>) {
    if err.causes.is_empty() {
        let loc = err.instance_location.to_string();
        let loc = if loc.is_empty() {
            "(root)".to_string()
        } else {
            loc
        };
        out.push(format!("at '{loc}': {}", err.kind));
    } else {
        for cause in &err.causes {
            flatten(cause, out);
        }
    }
}

/// Validate a tool input against JSON Schema. Malformed tool schemas keep the
/// established warn-and-pass behavior because they are host schema bugs.
pub(crate) fn validate_tool_input_schema(
    schema: &serde_json::Value,
    input: &serde_json::Value,
) -> Result<(), String> {
    let Some(compiled) = compiled_input_schema(schema) else {
        return Ok(());
    };
    if let Err(error) = compiled.schemas.validate(input, compiled.index) {
        let mut messages = Vec::new();
        flatten(&error, &mut messages);
        if messages.is_empty() {
            messages.push(error.kind.to_string());
        }
        return Err(messages.join("; "));
    }
    Ok(())
}

fn source_text(text: String) -> Utf16JsonProjection {
    Utf16JsonProjection::root_string(text.clone(), text.encode_utf16().collect())
        .expect("Rust strings are valid UTF-16 projections")
}

fn source_error(message: String) -> NativeSchemaError {
    let display = source_text(message);
    NativeSchemaError {
        raw: display.clone(),
        display,
    }
}

/// Native input parsing/normalization remains authoritative where a tool has
/// opted into it. Otherwise the rich Zod-compatible collector validates the
/// reversible temporary values, then restores every issue to exact source.
pub(crate) fn validate_tool_schema_detailed(
    tool: &dyn Tool,
    input: &Utf16JsonProjection,
) -> Result<(), NativeSchemaError> {
    validate_tool_schema_projected(tool, input)
}

/// Validate a source-backed input without materializing a persistent Value
/// shadow. `Utf16JsonConsumer` is only the validator's temporary namespace.
pub(crate) fn validate_tool_schema_projected(
    tool: &dyn Tool,
    input: &Utf16JsonProjection,
) -> Result<(), NativeSchemaError> {
    validate_tool_schema_against(tool, input, tool.input_validation_schema())
}

pub(crate) fn validate_tool_schema_against(
    tool: &dyn Tool,
    input: &Utf16JsonProjection,
    schema: &Utf16JsonProjection,
) -> Result<(), NativeSchemaError> {
    let parsed = tool.parse_native_input(input);
    if let Some(Err(error)) = &parsed {
        return Err(NativeSchemaError {
            raw: error.raw.clone(),
            display: error.display.clone(),
        });
    }

    let native_issues = tool.input_validation_issues(input);
    if (has_unpaired_source_units(schema) || has_unpaired_source_units(input))
        && schema_uses_regex(schema)
    {
        return Err(source_error(
            "Exact UTF-16 schema regex validation is unavailable".into(),
        ));
    }

    let mut sources = Vec::with_capacity(2 + native_issues.len());
    sources.push(schema);
    sources.push(input);
    sources.extend(native_issues.iter());
    let consumer = Utf16JsonConsumer::new_for_json_decoded_sources(&sources)
        .map_err(|error| source_error(format!("Could not validate tool input: {error}")))?;
    let values = consumer.values();
    let schema_value = &values[0];
    let input_value = &values[1];
    let native_values = &values[2..];

    if parsed.is_some() {
        return format_native_issues(tool.name(), native_values, &consumer);
    }

    validate_tool_schema_values(
        tool.name(),
        schema_value,
        input_value,
        native_values,
        &consumer,
    )
}

fn has_unpaired_source_units(value: &Utf16JsonProjection) -> bool {
    let Some(root) = value.at_pointer("") else {
        return false;
    };
    let mut pending = vec![root];
    while let Some(current) = pending.pop() {
        if current
            .code_units()
            .is_some_and(|units| String::from_utf16(units).is_err())
        {
            return true;
        }
        if let Some(entries) = current.object_entries() {
            for entry in entries {
                if String::from_utf16(entry.code_units).is_err() {
                    return true;
                }
                pending.push(entry.value);
            }
        } else if let Some(length) = current.array_len() {
            pending.extend((0..length).filter_map(|index| current.get_index(index)));
        }
    }
    false
}

fn schema_uses_regex(schema: &Utf16JsonProjection) -> bool {
    fn local_pointer(reference: &str) -> Option<String> {
        let fragment = if reference.is_empty() {
            ""
        } else {
            reference.strip_prefix('#')?
        };
        let hex = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        };
        let mut source = fragment.bytes();
        let mut decoded = Vec::with_capacity(fragment.len());
        while let Some(byte) = source.next() {
            decoded.push(if byte == b'%' {
                hex(source.next()?)? * 16 + hex(source.next()?)?
            } else {
                byte
            });
        }
        let pointer = String::from_utf8(decoded).ok()?;
        (pointer.is_empty() || pointer.starts_with('/')).then_some(pointer)
    }

    fn target_in_resource<'a>(
        mut value: JsonValueView<'a>,
        pointer: &str,
    ) -> Option<(JsonValueView<'a>, JsonValueView<'a>)> {
        let resource = value;
        if pointer.is_empty() {
            return Some((value, resource));
        }
        let mut tokens = pointer.strip_prefix('/')?.split('/').peekable();
        while let Some(token) = tokens.next() {
            let mut escapes = token.bytes();
            while let Some(byte) = escapes.next() {
                if byte == b'~' && !matches!(escapes.next(), Some(b'0' | b'1')) {
                    return None;
                }
            }
            let token = token.replace("~1", "/").replace("~0", "~");
            value = value.get_property(&token).or_else(|| {
                let index = token.parse::<usize>().ok()?;
                (index.to_string() == token)
                    .then(|| value.get_index(index))
                    .flatten()
            })?;
            if tokens.peek().is_some()
                && value
                    .get_property("$id")
                    .and_then(|id| id.as_str())
                    .is_some()
            {
                // A pointer may cross either a real subschema resource or
                // annotation data with a lookalike $id. Do not guess its scope.
                return None;
            }
        }
        Some((value, resource))
    }

    fn contains_regex_candidate(root: JsonValueView<'_>) -> bool {
        let mut pending = vec![root];
        while let Some(value) = pending.pop() {
            if value
                .get_property("pattern")
                .and_then(|pattern| pattern.as_str())
                .is_some()
                || value
                    .get_property("patternProperties")
                    .and_then(|patterns| patterns.object_entries())
                    .is_some_and(|patterns| {
                        !patterns.is_empty()
                            && patterns.iter().all(|pattern| {
                                pattern.value.object_entries().is_some()
                                    || pattern.value.as_bool().is_some()
                            })
                    })
            {
                return true;
            }
            if let Some(entries) = value.object_entries() {
                pending.extend(entries.into_iter().map(|entry| entry.value));
            }
            pending.extend(
                (0..value.array_len().unwrap_or_default())
                    .filter_map(|index| value.get_index(index)),
            );
        }
        false
    }

    let Some(root) = schema.at_pointer("") else {
        return false;
    };
    let mut pending = vec![(root, root)];
    let mut resources = vec![root];
    let mut followed = std::collections::HashSet::from([(0usize, String::new())]);
    let mut unresolved_reference = false;
    while let Some((value, mut resource)) = pending.pop() {
        // Drafts differ on empty IDs and ID siblings of $ref. Keep tentative
        // scope traversal bounded, but never trust it to exclude a regex.
        if value.get_property("$id").is_some() || value.get_property("id").is_some() {
            unresolved_reference = true;
        }
        if value
            .get_property("$id")
            .and_then(|id| id.as_str())
            .is_some_and(|id| !id.is_empty())
        {
            resource = value;
        }
        if value.get_property("pattern").is_some()
            || value
                .get_property("patternProperties")
                .and_then(|node| node.object_entries())
                .is_some_and(|entries| !entries.is_empty())
        {
            return true;
        }
        // A local reference can promote any document location to a schema,
        // including a value normally treated only as annotation/instance data.
        for key in ["$ref", "$dynamicRef", "$recursiveRef"] {
            if let Some(reference) = value.get_property(key) {
                // This guard is not a general schema URI/anchor resolver.
                // Unknown scope uses the conservative regex-shape check below.
                let Some(pointer) = reference.as_str().and_then(local_pointer) else {
                    unresolved_reference = true;
                    continue;
                };
                let resource_id = resources
                    .iter()
                    .position(|root| root.same_node_as(resource))
                    .unwrap_or_else(|| {
                        resources.push(resource);
                        resources.len() - 1
                    });
                if followed.insert((resource_id, pointer.clone())) {
                    let Some(target) = target_in_resource(resource, &pointer) else {
                        unresolved_reference = true;
                        continue;
                    };
                    pending.push(target);
                }
            }
        }
        // Inspect schemas rather than arbitrary JSON values. In particular,
        // property names and const/enum/default data are not schema keywords.
        for key in [
            "properties",
            "$defs",
            "definitions",
            "dependentSchemas",
            "dependencies",
        ] {
            if let Some(entries) = value
                .get_property(key)
                .and_then(|node| node.object_entries())
            {
                pending.extend(entries.into_iter().map(|entry| (entry.value, resource)));
            }
        }
        for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
            if let Some(schemas) = value.get_property(key) {
                pending.extend(
                    (0..schemas.array_len().unwrap_or_default())
                        .filter_map(|index| schemas.get_index(index))
                        .map(|schema| (schema, resource)),
                );
            }
        }
        for key in [
            "additionalProperties",
            "unevaluatedProperties",
            "additionalItems",
            "unevaluatedItems",
            "contains",
            "propertyNames",
            "not",
            "if",
            "then",
            "else",
            "contentSchema",
            "items",
        ] {
            if let Some(schema) = value.get_property(key) {
                if key == "items" && schema.array_len().is_some() {
                    pending.extend(
                        (0..schema.array_len().unwrap_or_default())
                            .filter_map(|index| schema.get_index(index))
                            .map(|schema| (schema, resource)),
                    );
                } else {
                    pending.push((schema, resource));
                }
            }
        }
    }
    // With unresolved scope, any regex-shaped data may be the effective
    // referenced schema. Plain nonregex schemas still use the reversible
    // namespace; ambiguous candidates retain the exact-regex refusal.
    unresolved_reference && contains_regex_candidate(root)
}

fn restore_issues(
    issues: &[serde_json::Value],
    consumer: &Utf16JsonConsumer,
) -> Result<Vec<Utf16JsonProjection>, NativeSchemaError> {
    issues
        .iter()
        .map(|issue| {
            consumer.restore(issue).map_err(|error| {
                source_error(format!("Could not restore validation issue: {error}"))
            })
        })
        .collect()
}

fn format_native_issues(
    tool_name: &str,
    issues: &[serde_json::Value],
    consumer: &Utf16JsonConsumer,
) -> Result<(), NativeSchemaError> {
    if issues.is_empty() {
        return Ok(());
    }
    let restored = restore_issues(issues, consumer)?;
    Err(NativeSchemaError {
        display: format_source_issues(tool_name, &restored),
        raw: format_raw_issues(&restored),
    })
}

fn validate_tool_schema_values(
    tool_name: &str,
    schema: &serde_json::Value,
    input: &serde_json::Value,
    native_issues: &[serde_json::Value],
    consumer: &Utf16JsonConsumer,
) -> Result<(), NativeSchemaError> {
    let mut issues = Vec::new();
    let fallback = validate_tool_input_schema(schema, input).err();
    if !collect_issues(schema, Some(input), &[], &mut issues) {
        return match fallback {
            Some(display) => Err(restore_text_error(display, consumer)),
            None if native_issues.is_empty() => Ok(()),
            None => format_native_issues(tool_name, native_issues, consumer),
        };
    }

    let structural_count = issues.len();
    for native in native_issues {
        if let Some(existing) = issues[..structural_count]
            .iter_mut()
            .find(|issue| issue["code"] == native["code"] && issue["path"] == native["path"])
        {
            *existing = native.clone();
        } else {
            issues.push(native.clone());
        }
    }
    if issues.is_empty() {
        return Ok(());
    }
    issues.sort_by_key(|issue| {
        declaration_order(
            schema,
            issue["path"].as_array().map_or(&[][..], Vec::as_slice),
        )
    });
    format_native_issues(tool_name, &issues, consumer)
}

fn restore_text_error(message: String, consumer: &Utf16JsonConsumer) -> NativeSchemaError {
    let temporary = serde_json::Value::String(message.clone());
    let restored = consumer
        .restore(&temporary)
        .unwrap_or_else(|_| source_text(message));
    NativeSchemaError {
        raw: restored.clone(),
        display: restored,
    }
}

/// Display projection used by model-facing rejection paths.
pub(crate) fn validate_tool_schema(
    tool: &dyn Tool,
    input: &Utf16JsonProjection,
) -> Result<(), Utf16JsonProjection> {
    validate_tool_schema_detailed(tool, input).map_err(|error| error.display)
}

fn declaration_order(schema: &serde_json::Value, path: &[serde_json::Value]) -> Vec<usize> {
    let mut schema = schema;
    let mut order = Vec::new();
    for part in path {
        if let Some(key) = part.as_str() {
            let properties = schema
                .get("properties")
                .and_then(serde_json::Value::as_object);
            order.push(
                properties
                    .and_then(|props| js_keys(props).into_iter().position(|name| name == key))
                    .unwrap_or(usize::MAX),
            );
            schema = properties
                .and_then(|props| props.get(key))
                .unwrap_or(&serde_json::Value::Null);
        } else {
            order.push(
                part.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(usize::MAX),
            );
            schema = schema.get("items").unwrap_or(&serde_json::Value::Null);
        }
    }
    // Object refinements run after child schemas (a parent path is last).
    order.push(usize::MAX);
    order
}

fn collect_issues(
    schema: &serde_json::Value,
    input: Option<&serde_json::Value>,
    path: &[serde_json::Value],
    issues: &mut Vec<serde_json::Value>,
) -> bool {
    use serde_json::{json, Value};
    let Some(object) = schema.as_object() else {
        return schema == &json!(true);
    };
    // Unexported Zod metadata comes from Tool::input_validation_issues. Never
    // manufacture errors for unknown JSON Schema vocabulary.
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "type"
                | "properties"
                | "required"
                | "additionalProperties"
                | "items"
                | "title"
                | "description"
                | "$schema"
                | "default"
                | "enum"
                | "const"
                | "anyOf"
                | "oneOf"
                | "pattern"
                | "format"
                | "minLength"
                | "maxLength"
                | "minItems"
                | "maxItems"
                | "minimum"
                | "maximum"
                | "exclusiveMinimum"
                | "exclusiveMaximum"
        )
    }) {
        return false;
    }
    // This collector models Zod unions/enums for diagnostics, not every
    // JSON-Schema applicator. In particular oneOf requires exactly one match,
    // and validation siblings still apply after a union/enum matches. Let the
    // full validator decide these schemas instead of accepting an empty set
    // of reduced diagnostic issues. Native parsers have already returned above.
    let annotations_only = |allowed: &[&str]| {
        object.keys().all(|key| {
            allowed.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "title" | "description" | "$schema" | "default"
                )
        })
    };
    if object.contains_key("oneOf")
        || (object.contains_key("anyOf") && !annotations_only(&["anyOf"]))
        || ((object.contains_key("enum") || object.contains_key("const"))
            && !annotations_only(&["type", "enum", "const"]))
        || (object.contains_key("enum") && object.contains_key("const"))
    {
        return false;
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        let mut errors = Vec::new();
        let mut dirty = None;
        for branch in branches {
            let mut branch_issues = Vec::new();
            if !collect_issues(branch, input, &[], &mut branch_issues) {
                return false;
            }
            if branch_issues.is_empty() {
                return true;
            }
            if dirty.is_none()
                && branch_issues.iter().all(|issue| {
                    !matches!(
                        issue["code"].as_str(),
                        Some("invalid_type" | "invalid_value" | "invalid_union")
                    )
                })
            {
                dirty = Some(branch_issues.clone());
            }
            errors.push(json!(branch_issues));
        }
        if let Some(mut dirty) = dirty {
            for issue in &mut dirty {
                let mut full = path.to_vec();
                full.extend(issue["path"].as_array().into_iter().flatten().cloned());
                issue["path"] = json!(full);
            }
            issues.extend(dirty);
        } else {
            issues.push(json!({"code":"invalid_union","errors":errors,"path":path,"message":"Invalid input"}));
        }
        return true;
    }
    let values = schema
        .get("enum")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| schema.get("const").map(|value| vec![value.clone()]));
    if let Some(values) = values {
        let matches = values
            .iter()
            .any(|value| input.is_some_and(|input| js_value_eq(input, value)));
        if !matches {
            let message = if values.len() == 1 {
                format!("Invalid input: expected {}", js_json(&values[0], false))
            } else {
                format!(
                    "Invalid option: expected one of {}",
                    quoted_options(&values, "|")
                )
            };
            issues.push(
                json!({"code":"invalid_value","values":values,"path":path,"message":message}),
            );
        } else if let Some(expected) = schema.get("type") {
            return collect_issues(&json!({"type":expected}), input, path, issues);
        }
        return true;
    }
    let received = value_type(input);
    let expected = schema.get("type").and_then(Value::as_str);
    if schema.get("type").is_some() && expected.is_none() {
        return false;
    }
    if let Some(expected) = expected {
        if !matches!(
            expected,
            "object" | "array" | "string" | "number" | "integer" | "boolean" | "null"
        ) {
            return false;
        }
        let matches = expected == received
            || (expected == "integer"
                && input.is_some_and(|v| v.as_f64().is_some_and(|n| n.fract() == 0.0)));
        if !matches {
            if expected == "integer" && received == "number" {
                issues.push(json!({"expected":"int","format":"safeint","code":"invalid_type","path":path,"message":"Invalid input: expected int, received number"}));
            } else {
                issues.push(json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {received}")}));
            }
            return true;
        }
    }

    let Some(input) = input else {
        return false;
    };
    if let Some(input) = input.as_object() {
        let properties = schema.get("properties").and_then(Value::as_object);
        let required = schema.get("required").and_then(Value::as_array);
        if required.is_some_and(|keys| {
            keys.iter().any(|key| {
                !properties
                    .is_some_and(|props| key.as_str().is_some_and(|key| props.contains_key(key)))
            })
        }) {
            return false;
        }
        if let Some(properties) = properties {
            for key in js_keys(properties) {
                let child = &properties[key];
                let value = input.get(key);
                if value.is_none()
                    && !required.is_some_and(|keys| keys.iter().any(|v| v.as_str() == Some(key)))
                {
                    continue;
                }
                let mut child_path = path.to_vec();
                child_path.push(json!(key));
                if !collect_issues(child, value, &child_path, issues) {
                    return false;
                }
            }
        }
        if schema.get("additionalProperties") == Some(&json!(false)) {
            let keys: Vec<_> = js_keys(input)
                .into_iter()
                // Native Zod intentionally ignores __proto__ while walking
                // object keys, even for strict objects.
                .filter(|key| {
                    key.as_str() != "__proto__" && !properties.is_some_and(|p| p.contains_key(*key))
                })
                .cloned()
                .collect();
            if !keys.is_empty() {
                issues.push(json!({"code":"unrecognized_keys","keys":keys,"path":path,"message":format!("Unrecognized key{}: {}", if keys.len() == 1 { "" } else { "s" }, keys.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(", "))}));
            }
        } else if let Some(extra_schema) =
            schema.get("additionalProperties").filter(|v| v.is_object())
        {
            for (key, value) in input {
                if properties.is_some_and(|props| props.contains_key(key)) {
                    continue;
                }
                let mut child_path = path.to_vec();
                child_path.push(json!(key));
                if !collect_issues(extra_schema, Some(value), &child_path, issues) {
                    return false;
                }
            }
        }
    }
    if let (Some(value), Some(pattern)) = (
        input.as_str(),
        schema.get("pattern").and_then(Value::as_str),
    ) {
        let Ok(regex) = compiled_schema_pattern(pattern) else {
            return false;
        };
        if !regex.is_match(value) {
            issues.push(json!({"origin":"string","code":"invalid_format","format":"regex","pattern":format!("/{pattern}/"),"path":path,"message":format!("Invalid string: must match pattern /{pattern}/")}));
        }
    }
    if let Some(format) = schema.get("format").and_then(Value::as_str) {
        if format != "uri" {
            return false;
        }
        if input
            .as_str()
            .is_some_and(|value| url::Url::parse(value).is_err())
        {
            issues.push(
                json!({"code":"invalid_format","format":"url","path":path,"message":"Invalid URL"}),
            );
        }
    }
    if let (Some(array), Some(items)) = (input.as_array(), schema.get("items")) {
        for (index, value) in array.iter().enumerate() {
            let mut child_path = path.to_vec();
            child_path.push(json!(index));
            if !collect_issues(items, Some(value), &child_path, issues) {
                return false;
            }
        }
    }
    // Zod's string length checks count UTF-16 code units, as JavaScript does.
    let measure = input
        .as_str()
        .map(|s| ("string", s.encode_utf16().count() as f64))
        .or_else(|| input.as_array().map(|v| ("array", v.len() as f64)))
        .or_else(|| input.as_f64().map(|n| ("number", n)));
    if let Some((kind, value)) = measure {
        for (key, small, inclusive) in [
            ("minLength", true, true),
            ("maxLength", false, true),
            ("minItems", true, true),
            ("maxItems", false, true),
            ("minimum", true, true),
            ("maximum", false, true),
            ("exclusiveMinimum", true, false),
            ("exclusiveMaximum", false, false),
        ] {
            if !matches!(
                (kind, key),
                ("string", "minLength" | "maxLength")
                    | ("array", "minItems" | "maxItems")
                    | (
                        "number",
                        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                    )
            ) {
                continue;
            }
            let Some(limit) = schema.get(key) else {
                continue;
            };
            let Some(bound) = limit.as_f64() else {
                return false;
            };
            let fails = if small {
                value < bound || (!inclusive && value == bound)
            } else {
                value > bound || (!inclusive && value == bound)
            };
            if !fails {
                continue;
            }
            let display_limit = limit
                .as_number()
                .map_or_else(|| limit.to_string(), js_number);
            let relation = if small {
                if inclusive {
                    ">="
                } else {
                    ">"
                }
            } else if inclusive {
                "<="
            } else {
                "<"
            };
            let size = if small { "small" } else { "big" };
            let message = match kind {
                "string" => {
                    format!(
                        "Too {size}: expected string to have {relation}{display_limit} characters"
                    )
                }
                "array" => {
                    format!("Too {size}: expected array to have {relation}{display_limit} items")
                }
                _ => format!("Too {size}: expected number to be {relation}{display_limit}"),
            };
            let mut issue = serde_json::Map::new();
            issue.insert("origin".into(), json!(kind));
            issue.insert(
                "code".into(),
                json!(if small { "too_small" } else { "too_big" }),
            );
            issue.insert(
                if small { "minimum" } else { "maximum" }.into(),
                limit.clone(),
            );
            issue.insert("inclusive".into(), json!(inclusive));
            issue.insert("path".into(), json!(path));
            issue.insert("message".into(), json!(message));
            issues.push(Value::Object(issue));
        }
    }

    true
}

/// Validate a `PostToolUse`-hook `updatedToolOutput` replacement against the
/// tool's declared output JSON Schema (claude-code's `outputSchema.safeParse`,
/// BIN off 202169384: `e.outputSchema?.safeParse(D.updatedToolOutput)
/// ?.success!==!1`). Returns the concise error detail on a schema MISMATCH so
/// the caller can surface the `... does not match <tool>'s output shape ...`
/// meta message (BIN off 202465455) and keep the original output.
///
/// Identical compile/validate logic to [`validate_tool_input_schema`]: a
/// schema that fails to COMPILE is treated as PASS (a `LingXi` schema bug must
/// not discard a hook's valid replacement), matching the `?.` short-circuit in
/// the binary (`success!==!1` is also satisfied when `safeParse` is `undefined`
/// because `outputSchema` is absent — handled by the caller's `None` branch).
#[cfg(test)]
pub(crate) fn validate_tool_output_schema(
    schema: &serde_json::Value,
    output: &serde_json::Value,
) -> Result<(), String> {
    tool_api::output_schema::validate(schema, output)
}

#[cfg(test)]
mod tests {
    use super::{
        compiled_input_schema, compiled_schema_pattern, validate_tool_input_schema,
        validate_tool_output_schema, validate_tool_schema_detailed,
    };
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use serde_json::{json, Value};
    use tool_api::context::ToolUseContext;
    use tool_api::progress::ToolProgressSender;
    use tool_api::tool_trait::{
        DescriptionOptions, PromptOptions, ToolCallResult, ToolError, ToolInputRepairMetadata,
        ToolInputRepairSchema, ToolInputSchemaProvenance, ToolStaticContext,
    };

    struct NativeCronSchema {
        name: String,
        schema: Utf16JsonProjection,
        refinement_issue: Option<Utf16JsonProjection>,
        native_input_validation: bool,
    }

    #[async_trait::async_trait]
    impl tool_api::Tool for NativeCronSchema {
        fn name(&self) -> &str {
            &self.name
        }

        fn input_schema(&self) -> &Utf16JsonProjection {
            &self.schema
        }

        fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
            ToolInputRepairMetadata::Known {
                schema: ToolInputRepairSchema::Advertised,
                schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
                exempt_top_level_keys: None,
            }
        }

        fn native_input_validation(&self) -> bool {
            self.native_input_validation
        }

        fn input_validation_issues(&self, _: &Utf16JsonProjection) -> Vec<Utf16JsonProjection> {
            self.refinement_issue.iter().cloned().collect()
        }

        fn is_enabled(&self, _: &ToolStaticContext) -> bool {
            true
        }

        fn max_result_size_chars(&self) -> usize {
            1000
        }

        fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
            true
        }

        fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
            false
        }

        async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
            unreachable!("fixture tool is never executed")
        }

        async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
            unreachable!("fixture tool is never prompted")
        }

        async fn check_permissions(
            &self,
            _: &Utf16JsonProjection,
            _: &ToolUseContext,
        ) -> permission::PermissionResult {
            unreachable!("fixture tool is never permission-checked")
        }

        async fn call(
            &self,
            _: Utf16JsonProjection,
            _: ToolUseContext,
            _: ToolProgressSender,
        ) -> Result<ToolCallResult, ToolError> {
            unreachable!("fixture tool is never executed")
        }
    }

    fn source(value: &Value) -> Utf16JsonProjection {
        Utf16JsonProjection::from_serde_value(value).expect("UTF-8 fixture is valid JSON")
    }

    fn validate_rich_input_schema(name: &str, schema: &Value, input: &Value) -> Result<(), String> {
        let tool = NativeCronSchema {
            name: name.into(),
            schema: source(schema),
            refinement_issue: None,
            native_input_validation: false,
        };
        validate_tool_schema_detailed(&tool, &source(input)).map_err(|error| {
            error
                .display
                .string_at("")
                .expect("schema validation display is a string")
                .to_owned()
        })
    }

    #[test]
    fn compiled_schema_cache_reuses_schema_but_revalidates_changed_inputs() {
        let schema =
            json!({"type": "object", "properties": {"x": {"const": 7}}, "required": ["x"]});
        let first = compiled_input_schema(&schema).unwrap();
        let second = compiled_input_schema(&schema.clone()).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(validate_tool_input_schema(&schema, &json!({"x": 7})).is_ok());
        assert!(validate_tool_input_schema(&schema, &json!({"x": 8})).is_err());
        let changed =
            json!({"type": "object", "properties": {"x": {"const": 8}}, "required": ["x"]});
        assert!(validate_tool_input_schema(&changed, &json!({"x": 8})).is_ok());
        assert!(validate_tool_input_schema(&changed, &json!({"x": 7})).is_err());
    }

    #[test]
    fn external_schema_references_observe_file_updates() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("referenced.json");
        let reference = url::Url::from_file_path(&file).unwrap().to_string();
        for (keyword, draft) in [
            ("$ref", "https://json-schema.org/draft/2020-12/schema"),
            (
                "$dynamicRef",
                "https://json-schema.org/draft/2020-12/schema",
            ),
            (
                "$recursiveRef",
                "https://json-schema.org/draft/2019-09/schema",
            ),
        ] {
            let mut schema = json!({"$schema": draft});
            schema[keyword] = reference.clone().into();
            std::fs::write(&file, r#"{"type":"string","enum":["old"]}"#).unwrap();
            assert!(validate_rich_input_schema("External", &schema, &json!("old")).is_ok());
            assert!(validate_rich_input_schema("External", &schema, &json!("new")).is_err());
            std::fs::write(&file, r#"{"type":"string","enum":["new"]}"#).unwrap();
            assert!(validate_rich_input_schema("External", &schema, &json!("old")).is_err());
            assert!(validate_rich_input_schema("External", &schema, &json!("new")).is_ok());
        }
    }

    #[test]
    fn nested_relative_references_and_custom_metaschemas_are_not_cached() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("referenced.json");
        let base = url::Url::from_file_path(directory.path().join("root.json")).unwrap();
        let schema = json!({"$id": base.as_str(), "type":"object", "properties":{
            "value":{"$ref":"referenced.json"}
        }});
        std::fs::write(&file, r#"{"const":"old"}"#).unwrap();
        assert!(validate_rich_input_schema("External", &schema, &json!({"value":"old"})).is_ok());
        std::fs::write(&file, r#"{"const":"new"}"#).unwrap();
        assert!(validate_rich_input_schema("External", &schema, &json!({"value":"old"})).is_err());
        assert!(validate_rich_input_schema("External", &schema, &json!({"value":"new"})).is_ok());

        let meta = directory.path().join("meta.json");
        let schema = json!({"$schema":url::Url::from_file_path(&meta).unwrap().as_str(),
            "$ref":"#/definitions/value", "definitions":{"value":{"type":"string"}},
            "const":"new"
        });
        std::fs::write(
            &meta,
            r#"{"$schema":"http://json-schema.org/draft-04/schema#"}"#,
        )
        .unwrap();
        assert!(validate_tool_input_schema(&schema, &json!("old")).is_ok());
        std::fs::write(
            &meta,
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema"}"#,
        )
        .unwrap();
        assert!(validate_tool_input_schema(&schema, &json!("old")).is_err());
        assert!(validate_tool_input_schema(&schema, &json!("new")).is_ok());
    }

    #[test]
    fn local_references_and_builtin_metaschemas_still_reuse_compiled_schemas() {
        let schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema#",
            "$ref":"#/$defs/local", "$defs":{"local":{
                "$id":"file:///virtual/local.json", "$ref":"#/$defs/value",
                "$defs":{"value":{"type":"string","const":"inside"}}
            }}
        });
        let first = compiled_input_schema(&schema).unwrap();
        let second = compiled_input_schema(&schema).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(validate_tool_input_schema(&schema, &json!("inside")).is_ok());
        assert!(validate_tool_input_schema(&schema, &json!("outside")).is_err());
    }

    #[test]
    fn long_legal_patterns_remain_supported() {
        let pattern = format!("^(?:{})$", "a".repeat(5000));
        let regex = compiled_schema_pattern(&pattern).unwrap();
        assert!(regex.is_match(&"a".repeat(5000)));
        assert!(!compiled_schema_pattern(&pattern).unwrap().is_match("a"));
        assert!(compiled_schema_pattern("[").is_err());
    }

    #[test]
    fn projected_schema_matches_exact_keys_required_enums_and_utf16_lengths() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection as Projection;
        let projection = Projection::parse(r#"{"type":"object","properties":{"\ud800":{"type":"string","enum":["\ud801"],"minLength":1,"maxLength":1},"\ue000":{"type":"string"}},"required":["\ud800"],"additionalProperties":false}"#).unwrap();
        let tool = NativeCronSchema {
            name: "Exact".into(),
            schema: projection,
            refinement_issue: None,
            native_input_validation: true,
        };
        for raw in [
            r#"{"\ud800":"\ud801"}"#,
            r#"{"\ue000":"plain","\ud800":"\ud801"}"#,
        ] {
            assert!(
                super::validate_tool_schema_projected(&tool, &Projection::parse(raw).unwrap())
                    .is_ok(),
                "{raw}"
            );
        }
        for raw in [
            r#"{"\ud801":"\ud801"}"#,
            r#"{"\ud800":"\ud800"}"#,
            r#"{"\ue000":"\ud801"}"#,
            r#"{"\ud800":"\ud801","\ud802":"extra"}"#,
        ] {
            assert!(
                super::validate_tool_schema_projected(&tool, &Projection::parse(raw).unwrap())
                    .is_err(),
                "{raw}"
            );
        }
        let projection = Projection::parse(
            r#"{"type":"object","properties":{"value":{"type":"string","pattern":"\\uE000"}}}"#,
        )
        .unwrap();
        let tool = NativeCronSchema {
            name: "Exact".into(),
            schema: projection,
            refinement_issue: None,
            native_input_validation: true,
        };
        let error = super::validate_tool_schema_projected(
            &tool,
            &Projection::parse(r#"{"value":"\ud800"}"#).unwrap(),
        )
        .unwrap_err();
        assert!(error
            .display
            .string_at("")
            .is_some_and(|message| message.contains("regex validation is unavailable")));
    }

    #[test]
    fn source_rich_schema_validation_keeps_nested_union_and_surrogate_diagnostics() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection as Projection;

        let schema = Projection::parse(
            r#"{"type":"object","properties":{"\ud800":{"type":"string","enum":["\ud801"]}},"required":["\ud800"],"additionalProperties":false}"#,
        )
        .unwrap();
        let tool = NativeCronSchema {
            name: "Exact".into(),
            schema,
            refinement_issue: None,
            native_input_validation: true,
        };
        let input = Projection::parse(r#"{"\ud800":"\ud802"}"#).unwrap();
        let error = super::validate_tool_schema_projected(&tool, &input).unwrap_err();
        let raw_text = error.raw.string_at("").expect("raw diagnostic string");
        let restored = Projection::parse(raw_text).expect("diagnostic JSON remains valid");
        assert_eq!(restored.string_units("/0/path/0"), Some(vec![0xd800]));
        assert_eq!(restored.string_units("/0/values/0"), Some(vec![0xd801]));

        let union_tool = NativeCronSchema {
            name: "Union".into(),
            schema: Projection::parse(
                r#"{"anyOf":[{"type":"string","minLength":5},{"type":"number"}]}"#,
            )
            .unwrap(),
            refinement_issue: None,
            native_input_validation: true,
        };
        assert!(super::validate_tool_schema_projected(
            &union_tool,
            &Projection::parse(r#""a""#).unwrap()
        )
        .is_err());

        let nested_schema = Projection::parse(
            r#"{"type":"object","properties":{"nested":{"type":"object","properties":{"name":{"type":"string","minLength":3}},"required":["name"]}}}"#,
        )
        .unwrap();
        let nested_tool = NativeCronSchema {
            name: "Nested".into(),
            schema: nested_schema,
            refinement_issue: None,
            native_input_validation: true,
        };
        assert!(super::validate_tool_schema_projected(
            &nested_tool,
            &Projection::parse(r#"{"nested":{"name":"ab"}}"#).unwrap()
        )
        .is_err());
    }

    #[test]
    fn source_native_gate_preserves_lone_surrogate_input_values() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection as Projection;

        let tool = NativeCronSchema {
            name: "Read".into(),
            schema: Projection::parse(
                r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}"#,
            )
            .unwrap(),
            refinement_issue: None,
            native_input_validation: true,
        };
        let input = Projection::parse(r#"{"path":"/tmp/\ud800.txt"}"#).unwrap();
        assert!(validate_tool_schema_detailed(&tool, &input).is_ok());
        assert_eq!(
            input.string_units("/path"),
            Some(vec![47, 116, 109, 112, 47, 0xd800, 46, 116, 120, 116])
        );
    }

    #[test]
    fn native_refinement_issue_survives_source_consumer_roundtrip() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection as Projection;

        let tool = NativeCronSchema {
            name: "Fixture".into(),
            schema: Projection::parse(r#"{"type":"object"}"#).unwrap(),
            refinement_issue: Some(
                Projection::parse(
                    r#"{"code":"custom","path":["field"],"message":"bad \ud800 value"}"#,
                )
                .unwrap(),
            ),
            native_input_validation: true,
        };
        let error =
            validate_tool_schema_detailed(&tool, &Projection::parse("{}").unwrap()).unwrap_err();
        let raw_text = error.raw.string_at("").expect("raw diagnostic string");
        let restored = Projection::parse(raw_text).expect("diagnostic JSON remains valid");
        assert_eq!(
            restored.string_units("/0/message"),
            Some(
                "bad "
                    .encode_utf16()
                    .chain([0xd800])
                    .chain(" value".encode_utf16())
                    .collect()
            )
        );
    }

    #[test]
    fn cron_outer_diagnostics_match_executed_native_2_1_270_zod() {
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../tools/cron/tests/fixtures/malformed_input_2_1_270.json"
        ))
        .unwrap();
        for (index, case) in oracle["cases"].as_array().unwrap().iter().enumerate() {
            let name = case["tool"].as_str().unwrap();
            let tool = NativeCronSchema {
                name: name.into(),
                schema: source(&oracle["schemas"][name]),
                refinement_issue: None,
                native_input_validation: true,
            };
            // The companion tool-cron test locks the real Tool::coerce_input
            // output to these actual native preprocessors before this gate.
            let result = validate_tool_schema_detailed(&tool, &source(&case["coerced"]));
            if case["success"] == true {
                assert!(result.is_ok(), "case {index}: {case}: {result:?}");
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.display.string_at(""),
                    case["display"].as_str(),
                    "display case {index}"
                );
                assert_eq!(
                    error.raw.string_at(""),
                    case["raw"].as_str(),
                    "raw case {index}"
                );
            }
        }
    }

    #[tokio::test]
    async fn cron_main_dispatch_keeps_native_raw_and_model_diagnostics_distinct() {
        use crate::test_support::{
            noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
            StaticMemoryProvider,
        };
        use std::sync::Arc;
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../tools/cron/tests/fixtures/malformed_input_2_1_270.json"
        ))
        .unwrap();
        let mut registry = tool_api::registry::ToolRegistry::new();
        for name in ["ScheduleWakeup", "CronCreate", "CronDelete", "CronList"] {
            registry.register_builtin(Arc::new(NativeCronSchema {
                name: name.into(),
                schema: source(&oracle["schemas"][name]),
                refinement_issue: None,
                native_input_validation: true,
            }));
        }
        let orch = crate::conversation::ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(registry),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::path::PathBuf::from("/tmp"),
        );
        for (index, case) in oracle["cases"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, case)| case["success"] == false)
        {
            let id = lingxi_core::types::ToolUseId::new();
            let uses = vec![(
                id.clone(),
                case["tool"].as_str().unwrap().into(),
                source(&case["coerced"]),
                None,
            )];
            let (blocks, _, _, _) =
                crate::turn_loop::dispatch_tool_uses_tracked(&orch, &uses, None)
                    .await
                    .unwrap();
            let lingxi_core::types::ContentBlock::ToolResult {
                content, is_error, ..
            } = &blocks[0]
            else {
                panic!("expected tool result")
            };
            assert!(is_error.unwrap_or(false));
            assert_eq!(
                content.string_at(""),
                Some(
                    format!(
                        "<tool_use_error>InputValidationError: {}</tool_use_error>",
                        case["display"].as_str().unwrap()
                    )
                    .as_str()
                ),
                "model {index}"
            );
            let persisted_results = orch.transcript.tool_use_results.lock().await;
            let persisted = persisted_results
                .get(&id.to_string())
                .and_then(|value| value.string_at(""));
            let expected = format!("InputValidationError: {}", case["raw"].as_str().unwrap());
            assert_eq!(persisted, Some(expected.as_str()), "persisted {index}");
        }
    }

    #[tokio::test]
    async fn monitor_main_dispatch_matches_native_270_schema_corpus() {
        use crate::test_support::{
            noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
            StaticMemoryProvider,
        };
        use std::sync::Arc;
        telemetry::test_set_flag("tengu_amber_sentinel", true);
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../tools/task/tests/fixtures/monitor_schema_2_1_270.json"
        ))
        .unwrap();
        let context = tool_api::test_support::shell_test_ctx(mobile_linux_api::ProcessOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            timed_out: false,
        });

        let tool: Arc<dyn tool_api::Tool> = Arc::new(tool_task::monitor::MonitorTool::new(context));
        let mut registry = tool_api::ToolRegistry::new();
        registry.register_builtin(tool.clone());
        let orch = crate::conversation::ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(registry),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::path::PathBuf::from("/tmp"),
        );
        for (index, case) in oracle["cases"].as_array().unwrap().iter().enumerate() {
            telemetry::test_set_flag("tengu_breezy_crescent", case["mode"] == "bounded");
            if case["success"] == true {
                assert_eq!(
                    tool.parse_native_input(&source(&case["input"]))
                        .unwrap()
                        .unwrap(),
                    source(&case["normalized"]),
                    "parsed {index}"
                );
                assert!(
                    validate_tool_schema_detailed(tool.as_ref(), &source(&case["input"])).is_ok()
                );
                continue;
            }
            let id = lingxi_core::types::ToolUseId::new();
            let uses = vec![(id.clone(), "Monitor".into(), source(&case["input"]), None)];
            let (blocks, _, _, _) =
                crate::turn_loop::dispatch_tool_uses_tracked(&orch, &uses, None)
                    .await
                    .unwrap();
            let lingxi_core::types::ContentBlock::ToolResult {
                content, is_error, ..
            } = &blocks[0]
            else {
                panic!("expected tool result")
            };
            assert!(is_error.unwrap_or(false));
            assert_eq!(
                content.string_at(""),
                Some(
                    format!(
                        "<tool_use_error>InputValidationError: {}</tool_use_error>",
                        case["display"].as_str().unwrap()
                    )
                    .as_str()
                ),
                "model {index}"
            );
            assert_eq!(
                orch.transcript
                    .tool_use_results
                    .lock()
                    .await
                    .get(&id.to_string())
                    .and_then(|value| value.string_at("")),
                Some(format!("InputValidationError: {}", case["raw"].as_str().unwrap()).as_str()),
                "raw {index}"
            );
        }
        telemetry::test_clear_flag("tengu_amber_sentinel");
        telemetry::test_clear_flag("tengu_breezy_crescent");
    }

    #[test]
    fn issue_json_uses_javascript_numbers_and_integer_key_order() {
        assert_eq!(
            super::js_json(&json!([1.0, -0.0, 1e-7, 1e-6, 1e20, 1e21]), false),
            "[1,0,1e-7,0.000001,100000000000000000000,1e+21]"
        );
        assert_eq!(validate_rich_input_schema("Tool", &json!({"type":"object","properties":{},"additionalProperties":false}), &json!({"10":1,"2":1,"01":1})).unwrap_err(), "Tool failed due to the following issues:\nAn unexpected parameter `2` was provided\nAn unexpected parameter `10` was provided\nAn unexpected parameter `01` was provided");
        assert!(validate_rich_input_schema("Tool", &json!({"const":1}), &json!(1.0)).is_ok());
    }

    #[test]
    fn diagnostics_match_executed_2_1_263_zod_4_4_3_oracle() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/schema-validation-2.1.263.json"))
                .unwrap();
        for case in fixtures["cases"].as_array().unwrap() {
            let actual = validate_rich_input_schema("Tool", &case["schema"], &case["input"]);
            let expected = case["expected"]
                .as_str()
                .map_or(Ok(()), |s| Err(s.to_owned()));
            assert_eq!(actual, expected, "oracle case {}", case["name"]);
        }
    }

    #[test]
    fn named_error_matches_oracle_grouping_and_bytes() {
        let schema = json!({"type":"object", "properties": {
            "a": {"type":"number"}, "path": {"type":"string"}
        }, "required":["path"], "additionalProperties":false});
        assert_eq!(
            validate_rich_input_schema("Read", &schema, &json!({"a":true,"extra":1}))
                .unwrap_err(),
            "Read failed due to the following issues:\nThe required parameter `path` is missing\nAn unexpected parameter `extra` was provided\nThe parameter `a` type is expected as `number` but provided as `boolean`"
        );
    }

    #[test]
    fn named_error_uses_zod_array_path_and_singular_prefix() {
        let schema = json!({"type":"object", "properties":{"rows":{"type":"array", "items":{"type":"object", "properties":{"name":{"type":"string"}}, "required":["name"]}}}});
        assert_eq!(
            validate_rich_input_schema("Tool", &schema, &json!({"rows":[{}]})).unwrap_err(),
            "Tool failed due to the following issue:\nThe required parameter `rows[0].name` is missing"
        );
    }

    #[test]
    fn enum_error_preserves_zod_issue_bytes() {
        let schema = json!({"type":"string", "enum":["a","b"]});
        let expected = json!([{"code":"invalid_value","values":["a","b"],"path":[],"message":"Invalid option: expected one of \"a\"|\"b\""}]);
        assert_eq!(
            validate_rich_input_schema("Tool", &schema, &json!("c")).unwrap_err(),
            serde_json::to_string_pretty(&expected).unwrap()
        );
    }

    #[test]
    fn string_constraints_count_utf16_code_units() {
        assert!(validate_rich_input_schema(
            "Tool",
            &json!({"type":"string","minLength":2}),
            &json!("😀")
        )
        .is_ok());
        let error = validate_rich_input_schema(
            "Tool",
            &json!({"type":"string","maxLength":1}),
            &json!("😀"),
        )
        .unwrap_err();
        let issues: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(issues[0]["code"], "too_big");
    }

    #[test]
    fn projected_gate_does_not_treat_property_names_or_instance_data_as_regexes() {
        let input = Utf16JsonProjection::parse(
            r#"{"pattern":"ok","patternProperties":"ok","text":"\ud800"}"#,
        )
        .unwrap();
        let schema = Utf16JsonProjection::parse(r#"{"$id":"mem://no-regex","type":"object","properties":{"pattern":{"type":"string"},"patternProperties":{"type":"string"},"text":{"type":"string"}},"patternProperties":{}}"#).unwrap();
        for native_input_validation in [false, true] {
            let tool = NativeCronSchema {
                name: "Exact".into(),
                schema: schema.clone(),
                refinement_issue: None,
                native_input_validation,
            };
            assert!(super::validate_tool_schema_projected(&tool, &input).is_ok());
        }
        let tool = NativeCronSchema {
            name: "Exact".into(),
            schema: Utf16JsonProjection::parse(r#"{"const":{"pattern":"ok","patternProperties":"ok","text":"\ud800"},"default":{"pattern":"annotation"}}"#).unwrap(),
            refinement_issue: None, native_input_validation: false,
        };
        assert!(super::validate_tool_schema_projected(&tool, &input).is_ok());

        for schema in [
            r#"{"type":"object","properties":{"text":{"type":"string","pattern":"^x"}}}"#,
            r#"{"patternProperties":{"^text$":{"type":"string"}}}"#,
            r#"{"allOf":[{"properties":{"text":{"pattern":"^x"}}}]}"#,
            r##"{"$ref":"#/$defs/check","$defs":{"check":{"properties":{"text":{"pattern":"^x"}}}}}"##,
        ] {
            let tool = NativeCronSchema {
                name: "Exact".into(),
                schema: Utf16JsonProjection::parse(schema).unwrap(),
                refinement_issue: None,
                native_input_validation: false,
            };
            let error = super::validate_tool_schema_projected(&tool, &input).unwrap_err();
            assert_eq!(
                error.display.string_at(""),
                Some("Exact UTF-16 schema regex validation is unavailable")
            );
        }
    }

    #[test]
    fn projected_regex_guard_follows_local_schema_references_into_annotation_values() {
        let input = Utf16JsonProjection::parse(r#""\ud800""#).unwrap();
        for schema in [
            r##"{"$ref":"#/default","default":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}"##,
            r##"{"$ref":"#%2Fdefault","default":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}"##,
            r##"{"$ref":"#/default/a~1b","default":{"a/b":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}}"##,
            r##"{"$ref":"#/const/0","const":[{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}]}"##,
            r##"{"$ref":"#/$defs/inner","$defs":{"inner":{"$id":"mem://inner","$ref":"#/default","default":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}}}"##,
            r##"{"$ref":"#/$defs/inner/default/check","$defs":{"inner":{"$id":"mem://inner","default":{"check":{"$ref":"#/default/regex"},"regex":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}}}}"##,
            r##"{"$ref":"mem://inner#/default","$defs":{"inner":{"$id":"mem://inner","default":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}}}"##,
            r##"{"$ref":"#/default/path","default":{"$id":"mem://decoy","path":{"$ref":"#/regex"},"regex":{"type":"string"}},"regex":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}"##,
            r##"{"$ref":"#/default","default":{"$id":"","$ref":"#/regex","regex":{"type":"string"}},"regex":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}"##,
            r##"{"$schema":"http://json-schema.org/draft-07/schema#","$ref":"#/default","default":{"$id":"mem://ignored-id","$ref":"#/regex","regex":{"type":"string"}},"regex":{"type":"string","pattern":"^[\\uE000-\\uF8FF]$"}}"##,
        ] {
            for native_input_validation in [false, true] {
                let tool = NativeCronSchema {
                    name: "Exact".into(),
                    schema: Utf16JsonProjection::parse(schema).unwrap(),
                    refinement_issue: None,
                    native_input_validation,
                };
                let error = super::validate_tool_schema_projected(&tool, &input).unwrap_err();
                assert_eq!(
                    error.display.string_at(""),
                    Some("Exact UTF-16 schema regex validation is unavailable")
                );
            }
        }
        // Without a reference the same private-use-looking data is annotation
        // only and must not reject the reversible source namespace.
        let tool = NativeCronSchema {
            name: "Exact".into(),
            schema: Utf16JsonProjection::parse(
                r#"{"type":"string","default":{"pattern":"^[\\uE000-\\uF8FF]$"}}"#,
            )
            .unwrap(),
            refinement_issue: None,
            native_input_validation: false,
        };
        assert!(super::validate_tool_schema_projected(&tool, &input).is_ok());
        for schema in [
            r##"{"$ref":"#/default","default":{"type":"string"}}"##,
            r##"{"$ref":"#/$defs/inner","$defs":{"inner":{"$id":"mem://inner","$ref":"#/default","default":{"type":"string"}}}}"##,
            r##"{"$ref":"#plain","$defs":{"s":{"$anchor":"plain","type":"string"}}}"##,
            r##"{"$ref":"mem://inner","$defs":{"inner":{"$id":"mem://inner","type":"string"}}}"##,
        ] {
            let tool = NativeCronSchema {
                name: "Exact".into(),
                schema: Utf16JsonProjection::parse(schema).unwrap(),
                refinement_issue: None,
                native_input_validation: false,
            };
            assert!(super::validate_tool_schema_projected(&tool, &input).is_ok());
        }
    }

    #[test]
    fn regex_schema_reference_walk_terminates_on_local_cycles() {
        for schema in [
            r##"{"$ref":"#","type":"string"}"##,
            r##"{"$ref":"#/default/a","default":{"a":{"$ref":"#/default/b"},"b":{"$ref":"#/default/a"}}}"##,
        ] {
            assert!(!super::schema_uses_regex(
                &Utf16JsonProjection::parse(schema).unwrap()
            ));
        }
        let schema = Utf16JsonProjection::parse(r##"{"$ref":"#/default/a","default":{"a":{"$ref":"#/default/b"},"b":{"$ref":"#/default/a","pattern":"x"}}}"##).unwrap();
        assert!(super::schema_uses_regex(&schema));
    }

    #[test]
    fn rich_gate_applies_size_and_numeric_bounds_only_to_matching_instance_types() {
        for (schema, input) in [
            (
                json!({"type":"number","minLength":3,"minItems":3}),
                json!(1),
            ),
            (
                json!({"type":"number","maxLength":1,"maxItems":1}),
                json!(7),
            ),
            (
                json!({"type":"string","minimum":100,"exclusiveMinimum":100}),
                json!("x"),
            ),
            (
                json!({"type":"string","maximum":0,"exclusiveMaximum":0}),
                json!("x"),
            ),
            (json!({"type":"array","minLength":3,"minimum":3}), json!([])),
            (
                json!({"type":"array","maxLength":0,"maximum":0}),
                json!([1, 2]),
            ),
        ] {
            assert!(validate_tool_input_schema(&schema, &input).is_ok());
            assert!(
                validate_rich_input_schema("Custom", &schema, &input).is_ok(),
                "inapplicable constraints must not reject {input} against {schema}"
            );
        }
        for (schema, input) in [
            (json!({"type":"number","minimum":3}), json!(1)),
            (json!({"type":"string","minLength":3}), json!("x")),
            (json!({"type":"array","minItems":3}), json!([])),
            (json!({"type":"number","exclusiveMaximum":1}), json!(1)),
            (json!({"type":"string","maxLength":1}), json!("xx")),
            (json!({"type":"array","maxItems":1}), json!([1, 2])),
        ] {
            assert!(
                validate_rich_input_schema("Custom", &schema, &input).is_err(),
                "applicable constraints must still reject {input} against {schema}"
            );
        }
    }

    #[test]
    fn full_schema_gate_enforces_one_of_and_union_enum_siblings() {
        let one_of = json!({"type":"object", "oneOf":[
            {"required":["path"]}, {"required":["url"]}
        ]});
        assert!(validate_rich_input_schema("Custom", &one_of, &json!({"path":"a"})).is_ok());
        assert!(
            validate_rich_input_schema("Custom", &one_of, &json!({"path":"a", "url":"b"})).is_err(),
            "matching both branches must fail oneOf exclusivity"
        );
        for (schema, input) in [
            (
                json!({"type":"object", "required":["token"],
                "anyOf":[{"required":["path"]},{"required":["url"]}]}),
                json!({"path":"a"}),
            ),
            (
                json!({"anyOf":[{"type":"string"}],"minLength":3}),
                json!("a"),
            ),
            (json!({"enum":["a"],"minLength":3}), json!("a")),
            (json!({"const":"a","pattern":"^b"}), json!("a")),
            (json!({"type":"string","enum":[1]}), json!(1)),
            (json!({"enum":[1,2],"const":1}), json!(2)),
        ] {
            assert!(
                validate_rich_input_schema("Custom", &schema, &input).is_err(),
                "a matching branch/value must not bypass siblings: {schema}"
            );
        }
    }

    #[test]
    fn structural_errors_win_over_enum_issues_and_keep_declaration_order() {
        let schema = json!({"type":"object", "properties": {
            "z": {"type":"string"}, "a":{"type":"string"}, "mode":{"type":"string", "enum":["a"]}
        }, "required":["z","a","mode"]});
        assert_eq!(validate_rich_input_schema("Tool", &schema, &json!({"mode":"bad"})).unwrap_err(),
            "Tool failed due to the following issues:\nThe required parameter `z` is missing\nThe required parameter `a` is missing");
    }

    #[test]
    fn union_returns_nested_zod_errors_and_prefers_dirty_branch() {
        let schema = json!({"anyOf":[{"type":"string","minLength":5},{"type":"number"}]});
        let error = validate_rich_input_schema("Tool", &schema, &json!("a")).unwrap_err();
        let issues: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(issues[0]["code"], "too_small");
        let error = validate_rich_input_schema("Tool", &schema, &json!(true)).unwrap_err();
        let issues: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(issues[0]["code"], "invalid_union");
        assert_eq!(issues[0]["errors"][0][0]["code"], "invalid_type");
    }

    #[test]
    fn native_custom_issues_and_type_message_overrides_follow_zue() {
        let issue = json!({"code":"custom","path":[],"message":"Duplicate questions"});
        assert_eq!(
            super::format_issues("Tool", std::slice::from_ref(&issue)),
            serde_json::to_string_pretty(&vec![issue]).unwrap()
        );
        let issue = json!({"code":"invalid_type","expected":"string","received":"number","path":["field"],"message":"custom message"});
        assert_eq!(super::format_issues("Tool", &[issue]), "Tool failed due to the following issue:\nThe parameter `field` type is expected as `string` but provided as `unknown`");
    }

    #[test]
    fn missing_required_field_fails() {
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        });
        let err = validate_tool_input_schema(&schema, &json!({})).unwrap_err();
        assert!(err.contains("path"), "message should name the field: {err}");
    }

    #[test]
    fn type_mismatch_fails() {
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        });
        let err = validate_tool_input_schema(&schema, &json!({ "path": 123 })).unwrap_err();
        assert!(
            err.contains("/path"),
            "message should locate the field: {err}"
        );
    }

    #[test]
    fn valid_input_passes() {
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        });
        assert!(validate_tool_input_schema(&schema, &json!({ "path": "/x" })).is_ok());
    }

    #[test]
    fn malformed_schema_passes_through() {
        // A JSON scalar is not a valid Draft-07 schema (a schema must be an
        // object or boolean), so boon fails to compile it and we take the
        // warn-and-PASS branch. A schema bug must never block the model's call.
        let schema = json!("not a schema object at all");
        assert!(validate_tool_input_schema(&schema, &json!({ "anything": true })).is_ok());
    }

    #[test]
    fn invalid_type_keyword_schema_passes_through() {
        // `type` must be a string or array of strings; `123` makes the schema
        // itself invalid, forcing boon's compile-error branch → warn + PASS.
        let schema = json!({ "type": 123 });
        assert!(validate_tool_input_schema(&schema, &json!({ "x": 1 })).is_ok());
    }

    #[test]
    fn empty_object_schema_accepts_anything() {
        let schema = json!({ "type": "object" });
        assert!(validate_tool_input_schema(&schema, &json!({ "a": 1, "b": [2] })).is_ok());
    }

    #[test]
    fn output_schema_mismatch_returns_detail() {
        // #38: a hook `updatedToolOutput` that does not match the tool's output
        // schema must FAIL so the caller keeps the original output and emits the
        // `... does not match <tool>'s output shape ...` meta message.
        let schema = json!({
            "type": "object",
            "properties": { "result": { "type": "string" } },
            "required": ["result"],
        });
        let err = validate_tool_output_schema(&schema, &json!({})).unwrap_err();
        assert!(
            err.contains("result"),
            "message should name the field: {err}"
        );
    }

    #[test]
    fn output_schema_match_passes() {
        let schema = json!({
            "type": "object",
            "properties": { "result": { "type": "string" } },
            "required": ["result"],
        });
        assert!(validate_tool_output_schema(&schema, &json!({ "result": "ok" })).is_ok());
    }

    #[test]
    fn output_schema_malformed_passes_through() {
        // A schema bug must not discard a hook's valid replacement.
        let schema = json!("not a schema");
        assert!(validate_tool_output_schema(&schema, &json!({ "x": 1 })).is_ok());
    }
}
