//! Named settings across the public configuration and install paths.
use std::fs;

use serde_json::{Value, json};

use super::{Mcp, Repo, Server, call, run, scpk_cmd, scpk_process};
use crate::support::error_message;

#[test]
fn settings_match_inline_classpaths_locks_and_config_and_track_only_requested_keys() {
    let mut repo = Repo::default();
    repo.module("g:lib:1.0.0", &[], None);
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let manifest = root.join("scpk-workspace.yaml");
    let base = format!("modules: [a, b, other]\nrepositories:\n  - {{id: local, url: '{}'}}\n", server.url("/maven"));
    fs::write(&manifest, &base).unwrap();
    let common = "scala: none\ndependencies: {g:lib: 1.0.0}\n";
    let options = "release: 17\njavacOptions: [-Xlint]\nsources: [code]\nresources: []\ntestSources: [tests]\ntestResources: [fixtures]\ntestParallelism: 2\ntestWorkingDir: workspace\nversionScheme: strict\n";
    for name in ["a", "b", "other"] {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        let text = if name == "other" { common.to_owned() } else { format!("{common}{options}") };
        fs::write(dir.join("scpk.yaml"), text).unwrap();
    }
    let inline = cli(&["config"]);
    cli(&["install"]);
    let lock = root.join("scpk-lock.yaml");
    let original = fs::read(&lock).unwrap();
    let cp = cli(&["classpath", "a"]);
    let provider = root.join("compiler.yaml");
    let settings = format!(
        "settings:\n  base:\n{}    jvmOptions: [-Dunselected]\n",
        options.lines().map(|l| format!("    {l}\n")).collect::<String>()
    );
    fs::write(&provider, &settings).unwrap();
    let keys = "[release, javacOptions, sources, resources, testSources, testResources, testParallelism, testWorkingDir, versionScheme]";
    fs::write(
        &manifest,
        format!("{base}include: {{compiler.yaml: [settings.base]}}\nsettings:\n  shared:\n    use: {{base: {keys}}}\n"),
    )
    .unwrap();
    for name in ["a", "b"] {
        fs::write(root.join(name).join("scpk.yaml"), format!("{common}use: {{shared: {keys}}}\n")).unwrap();
    }
    let mut composed = cli(&["config"]);
    let mut mcp = Mcp::spawn(scpk_process(root, cache.path()));
    let result = call(&mut mcp, 1, "config", json!({}));
    assert_eq!(result["structuredContent"]["variants"], composed);
    assert!(mcp.finish().success());
    for v in composed.as_array_mut().unwrap() {
        let name = v["module"].as_str().unwrap();
        if name == "other" {
            assert!(v.get("settingSources").is_none());
            continue;
        }
        assert_eq!(v["sources"], json!([format!("{name}/code")]));
        assert_eq!(
            v["settingSources"]["release"],
            json!([
                {"file":format!("{name}/scpk.yaml"),"key":"use.shared[0]"},
                {"file":"scpk-workspace.yaml","key":"settings.shared.use.base[0]"},
                {"file":"compiler.yaml","key":"settings.base.release"}
            ])
        );
        v.as_object_mut().unwrap().remove("settingSources");
    }
    assert_eq!(composed, inline);
    cli(&["install", "--frozen"]);
    assert_eq!(cli(&["classpath", "a"]), cp);
    fs::remove_file(&lock).unwrap();
    cli(&["install"]);
    assert_eq!(fs::read(&lock).unwrap(), original);
    fs::write(&provider, settings.replace("-Xlint", "-g") + "    scalacOptions: [-unselected]\n").unwrap();
    let changed = cli(&["config"]);
    for (i, v) in changed.as_array().unwrap().iter().enumerate() {
        if v["module"] == "other" {
            assert_eq!(v, &inline[i]);
        } else {
            assert_eq!(v["javacOptions"], json!(["-g"]));
            assert_eq!(v["scalacOptions"], json!([]));
            assert!(v.get("jvmOptions").is_none());
        }
    }
}

#[test]
fn settings_support_disjoint_variants_and_legacy_presets_and_report_both_sides_of_collisions() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let path = root.join("scpk.yaml");
    fs::write(root.join("legacy.yaml"), "presets:\n  old:\n    javacOptions: [-Xlint]\n").unwrap();
    let input = "name: app\nscala: [2.13.18, 3.9.0]\ninclude: {legacy.yaml: [presets.old]}\nextends: [old]\nsettings:\n  java: {javacOptions: []}\n  two: {scalacOptions: [-Xfatal-warnings]}\n  three: {scalacOptions: [-Werror], release: 17}\nvariants:\n  '2.13':\n    use: {two: [scalacOptions]}\n  '3':\n    use: {three: [scalacOptions, release]}\n";
    fs::write(&path, input).unwrap();
    let config = run(root, cache.path(), &["config"]);
    for (i, flag) in ["-Xfatal-warnings", "-Werror"].iter().enumerate() {
        assert_eq!(config[i]["scalacOptions"], json!([flag]));
        assert_eq!(config[i]["javacOptions"], json!(["-Xlint"]));
    }
    assert_eq!(config[1]["settingSources"]["scalacOptions"][0]["key"], "variants.3.use.three[0]");
    // A plain null follows the legacy inheritance rule. An explicit clear is a conflicting edit.
    fs::write(&path, format!("{input}    release: null\n")).unwrap();
    assert_eq!(run(root, cache.path(), &["config"]), config);
    for (extra, sites) in [
        ("    release: !replace null", ["variants.3.release", "variants.3.use.three"]),
        ("use: {java: [javacOptions]}", ["legacy.yaml (presets.old.javacOptions)", "use.java"]),
        ("  jvm:\n    use: {two: [scalacOptions]}", ["variants.jvm.use.two", "variants.3.use.three"]),
        ("    scalacOptions: []", ["variants.3.scalacOptions", "variants.3.use.three"]),
        ("use: {three: [scalacOptions]}", ["use.three", "variants.2.13.use.two"]),
    ] {
        fs::write(&path, format!("{input}{extra}\n")).unwrap();
        let output = scpk_cmd(root, cache.path()).args(["--json", "config"]).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let err = error_message(&result, "config");
        assert!(sites.iter().all(|s| err.contains(s)), "{result}");
    }
}

#[test]
fn settings_report_independent_errors_without_repeating_failed_imports() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    fs::write(
        root.join("scpk.yaml"),
        "name: app
scala: none
settings:
  cycle: {use: {cycle: [release]}}
  other: {testParallelism: 0}
  derived: {use: {cycle: [release]}}
  bad.name: {release: 17}
use: {derived: [release], bad.name: [release], missing: [javacOptions]}
",
    )
    .unwrap();
    let output = scpk_cmd(root, cache.path()).args(["--json", "config"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let diagnostics = result["error"]["diagnostics"].as_array().unwrap();
    let keys: Vec<_> = diagnostics.iter().map(|d| d["key"].as_str().unwrap()).collect();
    assert_eq!(
        keys,
        ["settings.cycle.use.cycle", "settings.other.testParallelism", "settings.bad.name", "use.missing"]
    );
}

#[test]
fn settings_reject_invalid_graphs_even_when_unused() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    for (body, expected) in [
        ("use: {absent: [release]}", "unknown settings"),
        ("settings: {a: {use: {b: [release]}}, b: {use: {a: [release]}}}", "a → b → a"),
        ("settings: {base: {}, f: {use: {base: [release]}}}", "do not provide"),
        ("settings: {a: {release: 17}, b: {release: 17, use: {a: [release]}}}", "multiple providers"),
        ("settings: {a: {release: 17}}\nuse: {a: [release, release]}", "listed twice"),
        ("settings: {a: {release: 17}, b: {release: 17}}\nuse: {a: [release], b: [release]}", "multiple providers"),
        ("settings: {a: {}}\nuse: {a: []}", "at least one"),
        ("settings: {a: {}}\nuse: {a: ['*']}", "not a shareable"),
        ("use: {'./config.yaml': [release]}", "expected a settings name"),
        ("settings: {a: {mainClass: example.Main}}", "unknown key"),
        ("settings: {a: {variants: {}}}", "unknown key"),
        ("settings: {a: {testParallelism: 0}}", "testParallelism"),
        ("settings: {a: {sources: ['/absolute']}}", "absolute path"),
        ("settings: {a: {sources: ['../escape']}}\nuse: {a: [sources]}", "outside the workspace"),
        ("presets: {legacy: {use: {a: [release]}}}", "presets cannot select"),
    ] {
        fs::write(root.join("scpk.yaml"), format!("name: app\nscala: none\n{body}\n")).unwrap();
        let output = scpk_cmd(root, cache.path()).args(["--json", "config"]).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{body}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(error_message(&result, "config").contains(expected), "{body}: {result}");
    }
}
