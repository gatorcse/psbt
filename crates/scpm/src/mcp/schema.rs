use serde_json::{Value, json};

/// Checks `args` against the subset of JSON Schema the tool schemas use: object with known
/// properties (no others), `required`, and property types string/boolean/integer/array of
/// strings.
pub(super) fn validate(schema: &Value, args: &Value) -> Result<(), String> {
    let Some(obj) = args.as_object() else { return Err("`arguments` must be an object".into()) };
    let props = schema["properties"].as_object().cloned().unwrap_or_default();
    for (key, value) in obj {
        let Some(prop) = props.get(key) else {
            let known: Vec<&String> = props.keys().collect();
            return Err(format!(
                "unknown argument `{key}`; expected one of: {}",
                known.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ")
            ));
        };
        let ok = match prop["type"].as_str() {
            Some("string") => {
                value.as_str().is_some_and(|s| prop["enum"].as_array().is_none_or(|e| e.iter().any(|v| v == s)))
            }
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.as_u64().is_some_and(|n| {
                prop["minimum"].as_u64().is_none_or(|m| n >= m) && prop["maximum"].as_u64().is_none_or(|m| n <= m)
            }),
            Some("array") => value.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
            _ => true,
        };
        if !ok {
            let expected = match prop["type"].as_str() {
                Some("array") => "an array of strings".to_string(),
                Some("string") if prop["enum"].is_array() => format!("one of {}", prop["enum"]),
                Some("integer") => match (prop["minimum"].as_u64(), prop["maximum"].as_u64()) {
                    (Some(min), Some(max)) => format!("an integer between {min} and {max}"),
                    (Some(min), None) => format!("an integer >= {min}"),
                    (None, Some(max)) => format!("an integer <= {max}"),
                    (None, None) => "an integer".to_string(),
                },
                Some(t) => format!("a {t}"),
                None => "a value".into(),
            };
            return Err(format!("`{key}` must be {expected}"));
        }
    }
    for req in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !obj.contains_key(req) {
            return Err(format!("`{req}` is required"));
        }
    }
    Ok(())
}

pub(super) fn tools() -> Value {
    let targets = json!({
        "type": "array", "items": {"type": "string"},
        "description": "Module names, variant ids (core@jvm-3) or pnpm-style selectors; default: everything",
    });
    let mut edit_targets = targets.clone();
    edit_targets["description"] = json!(
        "Module or variant selectors. Defaults to the current or only module. Select whole modules unless specifying a variant block."
    );
    let edit_variant = json!({
        "type": "string",
        "description": "Edit `variants.<selector>`. Each target module must have a match, and targets must include every match."
    });
    let scheme = json!({
        "type": "string", "enum": ["early-semver", "semver-spec", "pvp", "strict", "always"],
        "description": "Fallback when the current POM omits info.versionScheme. Defaults to early-semver. A failed lookup leaves compatibility unknown."
    });
    let max = json!({"type": "integer", "minimum": 1, "description": "Cap on listed items (default 30)"});
    let read_only = json!({"readOnlyHint": true, "idempotentHint": true, "openWorldHint": false});
    let build =
        json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false});
    let write_destructive =
        json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false});
    let schema = |props: Value, required: Value| json!({"type": "object", "properties": props, "required": required, "additionalProperties": false});
    json!([
        {"name": "compile", "description": "Compile modules (and their dependencies). Unchanged modules are skipped. Returns problems only.",
         "inputSchema": schema(json!({"targets": targets, "tests": {"type": "boolean", "description": "Also compile test sources"}, "maxItems": max}), json!([])),
         "annotations": build},
        {"name": "test", "description": "Compile and run tests. Returns counts and failures with file:line.",
         "inputSchema": schema(json!({"targets": targets, "suites": {"type": "array", "items": {"type": "string"}, "description": "Suite name globs"}, "tests": {"type": "array", "items": {"type": "string"}, "description": "Test case names"}, "frameworkArgs": {"type": "array", "items": {"type": "string"}, "description": "Extra arguments passed to the test framework (e.g. [\"-o\", \"*pattern*\"])"}, "suiteParallelism": {"type": "integer", "minimum": 1, "maximum": 2147483647, "description": "Max concurrent suites inside each test JVM (overrides testParallelism)"}, "timeoutSeconds": {"type": "integer", "description": "Per-module test timeout; 0 = none (default 1800)"}, "maxItems": max}), json!([])),
         "annotations": build},
        {"name": "diagnostics", "description": "Current compiler diagnostics of every compiled module, errors first, without rebuilding.",
         "inputSchema": schema(json!({"file": {"type": "string", "description": "Only this file (path or trailing path segments)"}, "offset": {"type": "integer", "description": "Skip this many (paging)"}, "withActions": {"type": "boolean", "description": "Include compiler quick-fix edits"}, "maxItems": max}), json!([])),
         "annotations": read_only},
        {"name": "ls", "description": "List modules and their variants.",
         "inputSchema": schema(json!({"targets": targets}), json!([])), "annotations": read_only},
        {"name": "graph", "description": "Module dependency graph in build order.",
         "inputSchema": schema(json!({"targets": targets}), json!([])), "annotations": read_only},
        {"name": "config", "description": "Fully resolved configuration of modules or variants (name targets to keep it short).",
         "inputSchema": schema(json!({"targets": targets}), json!([])), "annotations": read_only},
        {"name": "install", "description": "Restore dependencies, update the lockfile and refresh managed IDE files. \
            An unmet toolchain.jdk requirement produces a warning. Frozen mode (also enabled by CI=true) fails on \
            an unmet JDK requirement or a missing or stale lockfile and skips lockfile and IDE updates.",
         "inputSchema": schema(json!({"frozen": {"type": "boolean"}}), json!([])), "annotations": build},
        {"name": "why", "description": "Explain why an artifact (org::name, org:name_3 or name) is on the classpath.",
         "inputSchema": schema(json!({"artifact": {"type": "string"}, "targets": targets}), json!(["artifact"])), "annotations": build},
        {"name": "classpath", "description": "Classpath of one variant as absolute paths.",
         "inputSchema": schema(json!({"target": {"type": "string"}, "kind": {"type": "string", "enum": ["compile", "runtime", "test-compile", "test-runtime"]}}), json!(["target"])),
         "annotations": build},
        {"name": "add_dependency", "description": "Add dependencies to module manifests (and optionally a workspace catalog) and update the lockfile.",
         "inputSchema": schema(json!({
             "dependencies": {"type": "array", "items": {"type": "string"}, "description": "Dependencies (`org::name:version`, `org::name`, `org::name:catalog`, `org::name@bom`, or workspace module name)"},
             "targets": edit_targets,
             "scope": {"type": "string", "enum": ["compile", "provided", "runtime", "test", "plugin"], "description": "Target dependency scope (default: compile)"},
             "catalog": {"type": "string", "description": "Add exact version to this catalog (`default` or named) and reference it from the module"},
             "variant": edit_variant,
             "noInstall": {"type": "boolean", "description": "Edit manifests without re-locking"},
             "dryRun": {"type": "boolean", "description": "Preview edits without modifying files"}
         }), json!(["dependencies"])),
         "annotations": write_destructive},
        {"name": "remove_dependency", "description": "Remove dependencies from module manifests and update the lockfile.",
         "inputSchema": schema(json!({
             "dependencies": {"type": "array", "items": {"type": "string"}, "description": "Coordinates (`org::name`, `org:name`) or workspace module names to remove"},
             "targets": edit_targets,
             "scope": {"type": "string", "enum": ["compile", "provided", "runtime", "test", "plugin"], "description": "Restrict removal to one scope"},
             "variant": edit_variant,
             "pruneCatalog": {"type": "boolean", "description": "Also remove unused workspace catalog entries"},
             "noInstall": {"type": "boolean", "description": "Edit manifests without re-locking"},
             "dryRun": {"type": "boolean", "description": "Preview edits without modifying files"}
         }), json!(["dependencies"])),
         "annotations": write_destructive},
        {"name": "eject", "description": "Replace direct catalog references with exact module-local pins. Select targets explicitly in multi-module workspaces.",
         "inputSchema": schema(json!({
             "dependencies": {"type": "array", "items": {"type": "string"}, "description": "Coordinates as declared, optionally followed by @VERSION"},
             "targets": {"type": "array", "items": {"type": "string"}, "description": "Module or variant selectors. Required in multi-module workspaces."},
             "scope": {"type": "string", "enum": ["compile", "provided", "runtime", "test", "plugin"], "description": "Required for coordinates used in multiple scopes"},
             "noInstall": {"type": "boolean", "description": "Edit manifests without re-locking"},
             "dryRun": {"type": "boolean", "description": "Preview ownership changes without writing files"}
         }), json!(["dependencies"])),
         "annotations": write_destructive},
        {"name": "update", "description": "Update exact dependency versions within versionScheme compatibility bounds and re-lock.",
         "inputSchema": schema(json!({
             "dependencies": {"type": "array", "items": {"type": "string"}, "description": "Mix automatic updates (`org::name`) and exact pins (`org::name:version`) for different dependencies. Omit to update all."},
             "targets": targets,
             "latest": {"type": "boolean", "description": "Allow breaking/major updates beyond versionScheme bounds"},
             "pre": {"type": "boolean", "description": "Include pre-release candidate versions"},
             "scheme": scheme,
             "noInstall": {"type": "boolean", "description": "Edit manifests without re-locking"},
             "dryRun": {"type": "boolean", "description": "Preview updates without modifying files"}
         }), json!([])),
         "annotations": write_destructive},
        {"name": "outdated", "description": "Check dependencies for newer compatible and latest versions.",
         "inputSchema": schema(json!({
             "dependencies": {"type": "array", "items": {"type": "string"}, "description": "Coordinates to check; default: all"},
             "targets": targets,
             "pre": {"type": "boolean", "description": "Include pre-release candidate versions"},
             "scheme": scheme
         }), json!([])),
         "annotations": read_only},
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    // Compare the public tools/list schema directly, without a workspace, worker or network.
    #[test]
    fn mcp_reference_matches_published_tools_and_inputs() {
        let reference = include_str!("../../../../docs/ide/mcp.md").replace("\r\n", "\n");
        let table = reference.split_once("## Tools\n").unwrap().1.split("\n##").next().unwrap();
        let mut rows = std::collections::BTreeMap::new();
        for line in table.lines().filter(|line| line.starts_with("| `")) {
            // Enum alternatives contain escaped pipes. Only spaced pipes separate cells.
            let mut cells = line.strip_prefix("| ").unwrap().split(" | ");
            let name = cells.next().unwrap().trim_matches('`');
            let mut inputs = cells.next().unwrap().split(", ").collect::<Vec<_>>();
            inputs.sort_unstable();
            assert!(rows.insert(name, inputs).is_none(), "duplicate MCP tool {name}");
        }
        for tool in tools().as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let actual = rows.remove(name).unwrap_or_else(|| panic!("document {name} in docs/ide/mcp.md"));
            let schema = &tool["inputSchema"];
            let mut expected = Vec::new();
            for (key, prop) in schema["properties"].as_object().unwrap() {
                let required = schema["required"].as_array().unwrap().iter().any(|v| v == key);
                let ty = if let Some(values) = prop["enum"].as_array() {
                    values.iter().map(|v| v.as_str().unwrap()).collect::<Vec<_>>().join("\\|")
                } else if prop["type"] == "array" {
                    format!("{}[]", prop["items"]["type"].as_str().unwrap())
                } else {
                    prop["type"].as_str().unwrap().to_owned()
                };
                let optional = if required { "" } else { "?" };
                let mut input = format!("`{key}{optional}: {ty}`");
                if required {
                    input.push_str(" (required)");
                }
                if let (Some(min), Some(max)) = (prop["minimum"].as_i64(), prop["maximum"].as_i64()) {
                    input.push_str(&format!(" ({min}–{max})"));
                }
                expected.push(input);
            }
            expected.sort_unstable();
            assert_eq!(actual, expected, "update {name} inputs in docs/ide/mcp.md");
        }
        assert!(rows.is_empty(), "obsolete MCP tools in docs/ide/mcp.md: {rows:?}");
    }

    #[test]
    fn test_tool_schema_bounds_suite_parallelism() {
        let all = tools();
        let test_schema = &all.as_array().unwrap().iter().find(|t| t["name"] == "test").unwrap()["inputSchema"];
        assert!(validate(test_schema, &json!({"suiteParallelism": 1})).is_ok());
        assert!(validate(test_schema, &json!({"suiteParallelism": 2_147_483_647})).is_ok());

        let zero_err = validate(test_schema, &json!({"suiteParallelism": 0})).unwrap_err();
        assert!(zero_err.contains("between 1 and 2147483647"), "{zero_err}");

        let high_err = validate(test_schema, &json!({"suiteParallelism": 2_147_483_648_u64})).unwrap_err();
        assert!(high_err.contains("between 1 and 2147483647"), "{high_err}");
    }
}
