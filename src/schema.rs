//! Layer 1 single-source JSON Schema emission for the host `finish` tool.
//!
//! Emits draft 2020-12 schemas with `inline_subschemas = true`, strips root
//! `$schema` and empty `$defs`, applies a narrow pre-pass closing only internally
//! tagged `oneOf` enum variant objects, and runs an immutable allowlist-based
//! recursive verifier rejecting unrecognized keywords, references, typeless
//! schemas, malformed `type` fields, itemless arrays, empty unions, boolean
//! subschemas, and open object nodes.

omnicoach_arch::architecture_component!(Schema);

use std::collections::BTreeSet;

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::model::NomatonError;

const SCHEMA_KEYWORD: &str = "$schema";
const DEFS_KEYWORD: &str = "$defs";
const ADDITIONAL_PROPERTIES: &str = "additionalProperties";

const ALLOWED_KEYWORDS: &[&str] = &[
    "title",
    "description",
    "type",
    "properties",
    "required",
    ADDITIONAL_PROPERTIES,
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "oneOf",
    "anyOf",
    "const",
    "enum",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "default",
];

const PRIMITIVE_TYPES: &[&str] = &[
    "object", "array", "string", "integer", "number", "boolean", "null",
];

const OBJECT_CONSTRAINT_KEYWORDS: &[&str] = &["properties", "required"];

/// Verified ref-free, allowlist-checked, recursively strict draft 2020-12 JSON Schema for `finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct FinishSchema(Value);

impl<'de> Deserialize<'de> for FinishSchema {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        verify_strict_schema(&value).map_err(serde::de::Error::custom)?;
        Ok(Self(value))
    }
}

/// Emits a verified, ref-free, recursively strict draft 2020-12 JSON Schema for `T`.
///
/// # Errors
/// Returns [`NomatonError::SchemaInvariant`] if `schemars` emits an unsupported
/// keyword, typeless node, boolean schema, itemless array, empty union, or open
/// object schema outside internally tagged `oneOf` enum variants.
pub fn emit_finish_schema<T: JsonSchema>() -> Result<FinishSchema, NomatonError> {
    let settings = SchemaSettings::draft2020_12().with(|config| {
        config.inline_subschemas = true;
        config.meta_schema = None;
    });
    let mut value = serde_json::to_value(settings.into_generator().into_root_schema_for::<T>())?;
    if let Some(root) = value.as_object_mut() {
        root.remove(SCHEMA_KEYWORD);
        if root
            .get(DEFS_KEYWORD)
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            root.remove(DEFS_KEYWORD);
        }
    }
    close_tagged_enum_variants(&mut value);
    verify_strict_schema(&value)?;
    Ok(FinishSchema(value))
}

/// Recursively verifies that `schema` is a JSON object using only allowed
/// keywords, with explicit types/unions, typed arrays, and closed objects.
///
/// # Errors
/// Returns [`NomatonError::SchemaInvariant`] on the first violation found.
pub fn verify_strict_schema(schema: &Value) -> Result<(), NomatonError> {
    walk_schema(schema, "$")
}

fn close_tagged_enum_variants(node: &mut Value) {
    let Some(map) = node.as_object_mut() else {
        return;
    };
    if let Some(entries) = map.get_mut("properties").and_then(Value::as_object_mut) {
        for child in entries.values_mut() {
            close_tagged_enum_variants(child);
        }
    }
    if let Some(items) = map.get_mut("items") {
        close_tagged_enum_variants(items);
    }
    if let Some(branches) = map.get_mut("anyOf").and_then(Value::as_array_mut) {
        for child in branches {
            close_tagged_enum_variants(child);
        }
    }
    if let Some(branches) = map.get_mut("oneOf").and_then(Value::as_array_mut) {
        if is_internally_tagged_object_union(branches) {
            for branch in branches.iter_mut() {
                if let Some(branch_object) = branch.as_object_mut() {
                    branch_object
                        .entry(String::from(ADDITIONAL_PROPERTIES))
                        .or_insert(Value::Bool(false));
                }
            }
        }
        for child in branches {
            close_tagged_enum_variants(child);
        }
    }
}

fn is_internally_tagged_object_union(branches: &[Value]) -> bool {
    let Some(first_object) = branches.first().and_then(Value::as_object) else {
        return false;
    };
    let candidate_keys = required_string_const_keys(first_object);
    candidate_keys.into_iter().any(|key| {
        let mut seen_tags = BTreeSet::new();
        branches.iter().all(|branch| {
            let Some(map) = branch.as_object() else {
                return false;
            };
            is_required_object_with_distinct_tag(map, &key, &mut seen_tags)
        })
    })
}

fn required_string_const_keys(map: &Map<String, Value>) -> Vec<String> {
    let Some(required) = map.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(props) = map.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    required
        .iter()
        .filter_map(Value::as_str)
        .filter(|&key| {
            props
                .get(key)
                .and_then(Value::as_object)
                .and_then(|prop| prop.get("const"))
                .is_some_and(Value::is_string)
        })
        .map(str::to_owned)
        .collect()
}

fn is_required_object_with_distinct_tag<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    seen_tags: &mut BTreeSet<&'a str>,
) -> bool {
    let is_object = map.get("type").and_then(Value::as_str) == Some("object");
    let has_sibling_union = map.contains_key("oneOf") || map.contains_key("anyOf");
    let is_required = map
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(key)));
    let tag = map
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|props| props.get(key))
        .and_then(Value::as_object)
        .and_then(|prop| prop.get("const"))
        .and_then(Value::as_str);
    is_object
        && !has_sibling_union
        && is_required
        && tag.is_some_and(|value| seen_tags.insert(value))
}

fn walk_schema(node: &Value, path: &str) -> Result<(), NomatonError> {
    let Some(map) = node.as_object() else {
        return Err(NomatonError::SchemaInvariant(format!(
            "{path}: schema node must be a JSON object"
        )));
    };

    for key in map.keys() {
        if !ALLOWED_KEYWORDS.contains(&key.as_str()) {
            return Err(NomatonError::SchemaInvariant(format!(
                "{path}: contains unsupported keyword `{key}`"
            )));
        }
    }

    let declared_types = parse_declared_types(map, path)?;
    let has_union = map.contains_key("oneOf") || map.contains_key("anyOf");
    let has_discriminator = !declared_types.is_empty()
        || map.contains_key("const")
        || map.contains_key("enum")
        || has_union;
    if !has_discriminator {
        return Err(NomatonError::SchemaInvariant(format!(
            "{path}: schema node must declare `type`, `const`, `enum`, `oneOf`, or `anyOf`"
        )));
    }

    let includes_object = declared_types.contains(&"object")
        || OBJECT_CONSTRAINT_KEYWORDS
            .iter()
            .any(|&keyword| map.contains_key(keyword));
    let includes_array = declared_types.contains(&"array");

    if includes_object {
        validate_object_closed(map, path)?;
    } else if map.contains_key(ADDITIONAL_PROPERTIES) {
        return Err(NomatonError::SchemaInvariant(format!(
            "{path}: `additionalProperties` is only permitted on closed object schemas"
        )));
    }

    if let Some(properties) = map.get("properties") {
        let Some(entries) = properties.as_object() else {
            return Err(NomatonError::SchemaInvariant(format!(
                "{path}.properties: must be a JSON object"
            )));
        };
        for (key, child) in entries {
            walk_schema(child, &format!("{path}.properties.{key}"))?;
        }
    }
    if includes_array && !map.contains_key("items") {
        return Err(NomatonError::SchemaInvariant(format!(
            "{path}: array schema must declare an `items` subschema"
        )));
    }
    if let Some(items) = map.get("items") {
        walk_schema(items, &format!("{path}.items"))?;
    }
    for branch_key in ["oneOf", "anyOf"] {
        if let Some(branches_value) = map.get(branch_key) {
            let Some(branches) = branches_value.as_array() else {
                return Err(NomatonError::SchemaInvariant(format!(
                    "{path}.{branch_key}: must be a JSON array"
                )));
            };
            if branches.is_empty() {
                return Err(NomatonError::SchemaInvariant(format!(
                    "{path}.{branch_key}: must not be empty"
                )));
            }
            for (index, child) in branches.iter().enumerate() {
                walk_schema(child, &format!("{path}.{branch_key}[{index}]"))?;
            }
        }
    }
    Ok(())
}

fn parse_declared_types(
    map: &Map<String, Value>,
    path: &str,
) -> Result<Vec<&'static str>, NomatonError> {
    let Some(raw) = map.get("type") else {
        return Ok(Vec::new());
    };
    match raw {
        Value::String(name) => {
            let canonical = canonical_primitive_type(name).ok_or_else(|| {
                NomatonError::SchemaInvariant(format!("{path}.type: unknown type `{name}`"))
            })?;
            Ok(vec![canonical])
        }
        Value::Array(items) if !items.is_empty() => {
            let mut types = Vec::with_capacity(items.len());
            let mut seen = BTreeSet::new();
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(NomatonError::SchemaInvariant(format!(
                        "{path}.type: array elements must be strings"
                    )));
                };
                let canonical = canonical_primitive_type(name).ok_or_else(|| {
                    NomatonError::SchemaInvariant(format!("{path}.type: unknown type `{name}`"))
                })?;
                if !seen.insert(canonical) {
                    return Err(NomatonError::SchemaInvariant(format!(
                        "{path}.type: duplicate type `{canonical}`"
                    )));
                }
                types.push(canonical);
            }
            Ok(types)
        }
        _ => Err(NomatonError::SchemaInvariant(format!(
            "{path}.type: must be a valid JSON Schema type string or non-empty array of types"
        ))),
    }
}

fn canonical_primitive_type(name: &str) -> Option<&'static str> {
    PRIMITIVE_TYPES.iter().copied().find(|&known| known == name)
}

fn validate_object_closed(map: &Map<String, Value>, path: &str) -> Result<(), NomatonError> {
    match map.get(ADDITIONAL_PROPERTIES) {
        Some(Value::Bool(false)) => Ok(()),
        None => Err(NomatonError::SchemaInvariant(format!(
            "{path}: object schema missing `additionalProperties: false` (add #[serde(deny_unknown_fields)])"
        ))),
        Some(other) => Err(NomatonError::SchemaInvariant(format!(
            "{path}: expected `additionalProperties: false`, found {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;
    use crate::model::{
        AtomicFinding, CodeStepOutcome, EscalationRequest, NonCodeStepOutcome, ReviewVerdict,
    };

    fn wrap_result_schema(inner: &Value) -> Value {
        json!({
            "type": "object",
            "properties": { "result": inner },
            "required": ["result"],
            "additionalProperties": false
        })
    }

    #[derive(JsonSchema)]
    struct OpenStruct {
        #[expect(dead_code, reason = "test fixture verifying open-struct rejection")]
        field: String,
    }

    #[test]
    fn emit_finish_schema_rejects_struct_without_deny_unknown_fields() {
        assert!(emit_finish_schema::<OpenStruct>().is_err());
    }

    #[test]
    fn canonical_wire_schemas_are_strict_and_snapshot_stable() {
        let non_code =
            serde_json::to_value(emit_finish_schema::<NonCodeStepOutcome>().unwrap()).unwrap();
        let code = serde_json::to_value(emit_finish_schema::<CodeStepOutcome>().unwrap()).unwrap();
        let escalation =
            serde_json::to_value(emit_finish_schema::<EscalationRequest>().unwrap()).unwrap();
        let verdict = serde_json::to_value(emit_finish_schema::<ReviewVerdict>().unwrap()).unwrap();
        let finding = serde_json::to_value(emit_finish_schema::<AtomicFinding>().unwrap()).unwrap();
        assert!(verify_strict_schema(&wrap_result_schema(&finding)).is_ok());
        insta::with_settings!({
            snapshot_path => "../tests/snapshots",
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_json_snapshot!("non_code_outcome", non_code);
            insta::assert_json_snapshot!("code_outcome", code);
            insta::assert_json_snapshot!("escalation_request", escalation);
            insta::assert_json_snapshot!("review_verdict", verdict);
        });
    }

    #[test]
    fn emitted_finish_types_reject_unknown_fields_on_deserialize() {
        let bad_code = serde_json::from_value::<CodeStepOutcome>(json!({
            "kind": "WorkspaceFilesProduced",
            "modified_paths": ["src/lib.rs"],
            "summary": "ok",
            "extra": true
        }));
        let bad_non_code = serde_json::from_value::<NonCodeStepOutcome>(json!({
            "kind": "InlineArtifactProduced",
            "artifact_key": "doc",
            "content": "hi",
            "summary": "ok",
            "extra": true
        }));
        let bad_escalation = serde_json::from_value::<EscalationRequest>(json!({
            "question": "q?",
            "context": null,
            "options": ["a"],
            "extra": true
        }));
        let bad_verdict = serde_json::from_value::<ReviewVerdict>(json!({
            "status": "completed",
            "critic_lens": "holistic",
            "artifact_digest": "a".repeat(64),
            "findings": [],
            "silent_escalation_flags": [],
            "extra": true
        }));
        assert!(bad_code.is_err());
        assert!(bad_non_code.is_err());
        assert!(bad_escalation.is_err());
        assert!(bad_verdict.is_err());
    }

    #[test]
    fn close_tagged_enum_does_not_close_any_of_or_optional_const_branch() {
        let mut any_of = json!({
            "anyOf": [{
                "type": "object",
                "properties": { "tag": { "const": "a" } },
                "required": ["tag"]
            }]
        });
        let mut optional_const = json!({
            "oneOf": [{
                "type": "object",
                "properties": { "tag": { "const": "a" } }
            }]
        });
        close_tagged_enum_variants(&mut any_of);
        close_tagged_enum_variants(&mut optional_const);
        assert!(verify_strict_schema(&any_of).is_err());
        assert!(verify_strict_schema(&optional_const).is_err());
    }

    #[rstest]
    #[case(json!({ "type": "object", "properties": { "x": { "$ref": "#/$defs/Foo" } }, "additionalProperties": false }))]
    #[case(json!({ "$defs": {}, "type": "object", "additionalProperties": false }))]
    #[case(json!({ "definitions": {}, "type": "string" }))]
    #[case(json!({ "dependencies": {}, "type": "string" }))]
    #[case(json!({ "$recursiveRef": "#", "type": "string" }))]
    #[case(json!({ "$id": "https://example.com/s", "type": "string" }))]
    #[case(json!({ "contentSchema": { "type": "object" }, "type": "string" }))]
    #[case(json!({ "x-unknown": true, "type": "string" }))]
    #[case(json!({ "allOf": [] }))]
    #[case(json!({ "$dynamicRef": "#x" }))]
    #[case(json!({ "unevaluatedProperties": false, "type": "object", "additionalProperties": false }))]
    #[case(json!({ "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "string" }))]
    #[case(json!({ "not": { "type": "null" } }))]
    #[case(json!({ "type": "object", "properties": { "x": true }, "additionalProperties": false }))]
    #[case(json!({}))]
    #[case(json!({ "description": "untyped" }))]
    #[case(json!({ "type": 123 }))]
    #[case(json!({ "type": [] }))]
    #[case(json!({ "type": "bogus" }))]
    #[case(json!({ "type": ["string", "string"] }))]
    #[case(json!({ "type": "array" }))]
    #[case(json!({ "oneOf": [] }))]
    #[case(json!({ "anyOf": [] }))]
    #[case(json!({ "required": ["x"] }))]
    #[case(json!({ "type": "array", "items": { "type": "object", "additionalProperties": true } }))]
    #[case(json!(true))]
    fn verify_strict_schema_rejects_invalid_schemas(#[case] schema: Value) {
        assert!(verify_strict_schema(&schema).is_err());
    }
}
