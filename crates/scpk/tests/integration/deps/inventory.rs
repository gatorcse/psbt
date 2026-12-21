use super::*;
use crate::support::cli_contract;
use serde_json::json;

fn reject(root: &Path, cache: &Path, args: &[&str], code: i32) -> String {
    let output = scpk_cmd(root, cache).arg("--json").args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    cli_contract("error/v1.json").validate(&value).unwrap();
    assert_eq!(value["ok"], false);
    if code == 2 {
        assert_eq!(value["error"]["kind"], "usage");
    }
    value["error"]["message"].as_str().unwrap().to_owned()
}

#[test]
fn offline_inventory_groups_cross_builds_and_distinguishes_managed_members() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = root.join("absent-cache");
    fs::write(
        root.join("scpk-workspace.yaml"),
        "modules: [api, util]\ninclude: {pins.yaml: [catalog]}\nboms: {org.fix:bom: 4.0.0}\n",
    )
    .unwrap();
    fs::write(root.join("pins.yaml"), "catalog: {org.fix::lib: 1.0.0}\n").unwrap();
    for name in ["api", "util"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("util").join("scpk.yaml"), "scala: [2.13.16, 3.3.4]\n").unwrap();
    fs::write(root.join("api").join("scpk.yaml"), "scala: [2.13.16, 3.3.4]\ndependencies:\n  util: workspace:*\n  org.fix::lib: catalog\n  org.fix:member: bom\ncompilerPlugins: {org.fix:::plugin: 1.0.0}\n").unwrap();
    let read = || {
        scpk_cmd(root, &cache)
            .env("SCPK_JAVA", root.join("missing-java"))
            .env("PATH", "")
            .args(["deps", "--json"])
            .output()
            .unwrap()
    };
    let out = read();
    let report = json_out(&out);
    cli_contract("deps/v1.json").validate(&report).unwrap();
    assert_eq!(out.stdout, read().stdout);
    assert_eq!(report["schemaVersion"], 1);
    assert_eq!(report["resolution"], json!({"status":"missing"}));
    assert_eq!(report["workspaceDependencies"]["api@jvm-3"][0]["module"], "util");
    let deps = report["dependencies"].as_array().unwrap();
    let find = |name: &str| deps.iter().find(|d| d["coord"] == name).unwrap();
    let lib = find("org.fix::lib");
    assert_eq!(lib["file"], "pins.yaml");
    assert_eq!(lib["path"], json!(["catalog"]));
    assert_eq!(lib["current"], "1.0.0");
    let consumers = lib["consumers"].as_array().unwrap();
    assert_eq!(consumers.len(), 2);
    for suffix in ["2.13", "3"] {
        let c = consumers.iter().find(|c| c["variant"] == format!("api@jvm-{suffix}")).unwrap();
        assert_eq!(c["mavenModule"], format!("org.fix:lib_{suffix}"));
        assert_eq!(c["source"][0]["declared"], "catalog");
        assert_eq!(c["file"], "api/scpk.yaml");
    }
    let member = find("org.fix:member");
    assert_eq!(member["id"], Value::Null);
    assert_eq!(member["current"], Value::Null);
    assert_eq!(member["consumers"][0]["source"][0]["declared"], "bom");
    assert!(find("org.fix:bom")["id"].is_string());
    assert_eq!(find("org.fix:::plugin")["consumers"][0]["scope"], "compilerPlugins");
    assert!(reject(root, &cache, &["deps", "--locked"], 1).contains("missing"));
    assert!(!cache.exists() && !root.join("scpk-lock.yaml").exists() && !root.join(".scpk").exists());
    let pin = ["update", "--id", lib["id"].as_str().unwrap(), "--from", "1.0.0", "--to", "1.1.0", "--no-install"];
    let mut filtered = pin.to_vec();
    filtered.extend(["-F", "api"]);
    assert!(reject(root, &cache, &filtered, 2).contains("workspace"));
    let applied = run(root, &cache, &pin);
    cli_contract("update/v1.json").validate(&applied).unwrap();
    assert_eq!(applied["changes"][0]["variants"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(root.join("pins.yaml")).unwrap(), "catalog: {org.fix::lib: 1.1.0}\n");
}

#[test]
fn scoped_pins_check_the_whole_batch_before_writing() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = root.join("absent-cache");
    let manifest = root.join("scpk.yaml");
    let original =
        "name: app\nscala: none\ndependencies:\n  g:a: 1.0.0 # production\ntestDependencies:\n  g:a: 2.0.0\n";
    fs::write(&manifest, original).unwrap();
    let cli = |args: &[&str]| run(root, &cache, args);
    let report = cli(&["deps"]);
    let deps = &report["dependencies"];
    let first = deps[0]["id"].as_str().unwrap();
    let second = deps[1]["id"].as_str().unwrap();
    assert_ne!(first, second);
    let pin = ["update", "--id", second, "--from", "2.0.0", "--to", "2.1.0", "--no-install"];
    assert_eq!(cli(&pin)["changes"][0]["id"], second);
    let current = original.replace("2.0.0", "2.1.0");
    assert_eq!(fs::read_to_string(&manifest).unwrap(), current);
    assert_eq!(cli(&["deps"])["dependencies"][1]["id"], second);
    assert!(reject(root, &cache, &pin, 2).contains("stale"));
    let one = json!({"id":first,"from":"1.0.0","to":"1.1.0"});
    let two = json!({"id":second,"from":"2.1.0","to":"2.2.0"});
    let batch = root.join("batch.json");
    let args = ["update", "--batch", "batch.json", "--no-install"];
    assert!(reject(root, &cache, &args, 2).contains("batch.json"));
    for invalid in ["..", "bad/version", "two words", "catalog", "1.+"] {
        reject(root, &cache, &["update", "--no-install", &format!("g:a@{invalid}")], 2);
        reject(root, &cache, &["update", "--no-install", "--id", first, "--from", "1.0.0", "--to", invalid], 2);
    }
    let batch_schema = cli_contract("update-batch/v1.json");
    for invalid in [
        json!([]),
        json!({"pins":[one]}),
        json!([{"id":first,"from":"1.0.0"}]),
        json!([{"id":first,"from":"1.0.0","to":2}]),
        json!([{"id":first,"from":"1.0.0","to":"1.1.0","extra":true}]),
    ] {
        assert!(!batch_schema.is_valid(&invalid));
        fs::write(&batch, invalid.to_string()).unwrap();
        reject(root, &cache, &args, 2);
        assert_eq!(fs::read_to_string(&manifest).unwrap(), current);
    }
    // Structurally valid pins can still fail workspace validation.
    for invalid in [
        json!([one,{"id":second,"from":"2.0.0","to":"2.2.0"}]),
        json!([one,{"id":first,"from":"1.0.0","to":"1.3.0"}]),
        json!([one,{"id":"missing","from":"1.0.0","to":"2.0.0"}]),
        json!([one,{"id":second,"from":"2.1.0","to":"latest.release"}]),
    ] {
        batch_schema.validate(&invalid).unwrap();
        fs::write(&batch, invalid.to_string()).unwrap();
        reject(root, &cache, &args, 2);
        assert_eq!(fs::read_to_string(&manifest).unwrap(), current);
    }
    fs::write(&batch, json!([two, one, one]).to_string()).unwrap();
    let preview = cli(&["update", "--batch", "batch.json", "--dry-run"]);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), current);
    assert_eq!(cli(&args)["changes"], preview["changes"]);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), current.replace("2.1.0", "2.2.0").replace("1.0.0", "1.1.0"));
    assert!(!cache.exists());
}

#[test]
fn inventory_checks_lock_inputs_offline_and_batch_failure_rolls_back() {
    let mut repo = Repo::default();
    repo.module("g:a:1.0.0", &["g:b:1.0.0"], None).module("g:b:1.0.0", &[], None).module("g:a:1.1.0", &[], None);
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let file = root.join("scpk.yaml");
    let original = format!(
        "name: app\nscala: none\nrepositories: [{{id: local, url: '{}'}}]\ndependencies: {{g:a: 1.0.0}}\n",
        server.url("/maven")
    );
    fs::write(&file, &original).unwrap();
    let cache = tempfile::tempdir().unwrap();
    run(root, cache.path(), &["install"]);
    let lock = root.join("scpk-lock.yaml");
    let before = fs::read(&lock).unwrap();
    let empty = root.join("empty");
    let report = run(root, &empty, &["deps", "--locked"]);
    let contract = cli_contract("deps/v1.json");
    contract.validate(&report).unwrap();
    assert_eq!(report["resolution"]["status"], "current");
    assert_eq!(report["resolution"]["variants"]["app@jvm"]["runtimeClasspath"], json!(["g:a:1.0.0", "g:b:1.0.0"]));
    assert_eq!(
        report["resolution"]["artifacts"]["g:b:1.0.0"],
        json!({"group":"g","artifact":"b","version":"1.0.0","extension":"jar"})
    );
    assert!(!empty.exists());
    let id = &report["dependencies"][0]["id"];
    assert_eq!(run(root, cache.path(), &["outdated"])["outdated"][0]["id"], *id);
    fs::write(root.join("pins.json"), json!([{"id":id,"from":"1.0.0","to":"9.9.9"}]).to_string()).unwrap();
    reject(root, cache.path(), &["update", "--batch", "pins.json"], 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    assert_eq!(fs::read(&lock).unwrap(), before);
    fs::write(&file, original.replace("1.0.0", "1.1.0")).unwrap();
    let stale = run(root, &empty, &["deps"]);
    contract.validate(&stale).unwrap();
    assert_eq!(stale["resolution"], json!({"status":"stale"}));
    assert!(reject(root, &empty, &["deps", "--locked"], 1).contains("stale"));
    assert_eq!(fs::read(&lock).unwrap(), before);
}

#[test]
fn inventory_v1_keeps_identity_across_formatting_and_checkout_paths() {
    let expected = json!({
        "ok": true, "schemaVersion": 1,
        "dependencies": [{
            "id": "dep1-da0ee78f5d17745600976ee093c30a05f657263897083aa12d6582e72ea0a0fa",
            "coord": "g:a", "file": "scpk.yaml", "path": ["dependencies"], "source": "app", "current": "1.0.0",
            "consumers": [{
                "variant":"app@jvm", "scope":"dependencies", "mavenModule":"g:a", "file":"scpk.yaml",
                "path":["dependencies"], "source":[{"kind":"inline","declared":"1.0.0"}]
            }]
        }],
        "workspaceDependencies": {}, "resolution": {"status":"missing"}
    });
    for deps in ["dependencies: {g:a: 1.0.0}", "dependencies:\n  g:a: '1.0.0' # comment"] {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        fs::write(root.join("scpk.yaml"), format!("name: app\nscala: none\n{deps}\n")).unwrap();
        assert_eq!(run(root, &root.join("cache"), &["deps"]), expected);
    }
}

#[test]
fn batch_relocks_both_pins_together() {
    let mut repo = Repo::default();
    for artifact in ["a", "b"] {
        for version in ["1.0.0", "1.1.0"] {
            repo.module(&format!("g:{artifact}:{version}"), &[], None);
        }
    }
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    fs::write(root.join("scpk.yaml"),format!(
        "name: app\nscala: none\nrepositories: [{{id: local, url: '{}'}}]\ndependencies: {{g:a: 1.0.0, g:b: 1.0.0}}\n",
        server.url("/maven"))).unwrap();
    cli(&["install"]);
    let inventory = cli(&["deps", "--locked"]);
    let updates = cli(&["outdated"]);
    cli_contract("outdated/v1.json").validate(&updates).unwrap();
    for item in updates["outdated"].as_array().unwrap() {
        assert!(
            inventory["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["id"] == item["id"] && d["current"] == item["current"])
        );
    }
    let pins: Vec<_> = updates["outdated"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| json!({"id":r["id"], "from":r["current"], "to":r["compatible"]}))
        .collect();
    assert_eq!(pins.len(), 2);
    cli_contract("update-batch/v1.json").validate(&json!(pins)).unwrap();
    fs::write(root.join("batch.json"), serde_json::to_vec(&pins).unwrap()).unwrap();
    for bad in [
        vec!["update", "--batch", "batch.json", "--latest"],
        vec!["update", "--batch", "batch.json", "g:a"],
        vec!["update", "--batch", "batch.json", "--id", "x"],
        vec!["update", "--from", "1.0.0"],
    ] {
        reject(root, cache.path(), &bad, 2);
    }
    let update = cli_contract("update/v1.json");
    let preview = cli(&["update", "--batch", "batch.json", "--dry-run"]);
    update.validate(&preview).unwrap();
    assert_eq!(preview["dryRun"], true);
    assert!(preview.get("install").is_none());
    let updated = cli(&["update", "--batch", "batch.json"]);
    update.validate(&updated).unwrap();
    assert_eq!(updated["dryRun"], false);
    assert_eq!(updated["install"]["lockfileWritten"], true);
    assert_eq!(updated["changes"], preview["changes"]);
    assert_eq!(updated["changes"].as_array().unwrap().len(), 2);
    let current = cli(&["deps", "--locked"]);
    assert_eq!(current["resolution"]["variants"]["app@jvm"]["compileClasspath"], json!(["g:a:1.1.0", "g:b:1.1.0"]));
}

#[test]
fn locked_inventory_honors_the_same_native_mapping_version_as_frozen_install() {
    let mut repo = Repo::default();
    repo.module("org.lwjgl:lwjgl:3.3.0", &[], None);
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    fs::write(root.join("scpk.yaml"), format!(
        "name: app\nscala: none\nrepositories: [{{id: local, url: '{}'}}]\ndependencies:\n  org.lwjgl:lwjgl: {{version: 3.3.0, natives: {{}}}}\n",
        server.url("/maven")
    )).unwrap();
    run(root, cache.path(), &["install"]);
    let file = root.join("scpk-lock.yaml");
    let mut lock: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    lock["nativeMappings"] = 0.into();
    let older = serde_yaml_ng::to_string(&lock).unwrap();
    fs::write(&file, &older).unwrap();
    run(root, cache.path(), &["install", "--frozen"]);
    let report = run(root, &root.join("empty-cache"), &["deps", "--locked"]);
    assert_eq!(report["resolution"]["status"], "current");
    assert_eq!(fs::read_to_string(file).unwrap(), older);
}

#[test]
fn inventory_contract_accepts_extensions_but_rejects_invalid_selections() {
    let schema = cli_contract("deps/v1.json");
    let mut doc = json!({
        "ok": true, "schemaVersion": 1, "futureField": true,
        "dependencies": [], "workspaceDependencies": {},
        "resolution": {
            "status": "current", "systems": ["linux-x64", "windows-x64"],
            "artifacts": {"g:a:1": {"group":"g", "artifact":"a", "version":"1", "extension":"jar"}},
            "variants": {"app@jvm": {
                "inputsHash": "hash", "futureVariantField": {},
                "compileClasspath": [{"artifact":"g:a:1", "systems":["linux-x64"]}],
                "runtimeClasspath": {"bySystem": {"linux-x64":["g:a:1", {"module":"lib@jvm"}], "windows-x64":[]}},
                "testCompileClasspath": [], "testRuntimeClasspath": []
            }}
        }
    });
    schema.validate(&doc).unwrap();
    for (pointer, invalid) in [
        ("/ok", json!(false)),
        ("/schemaVersion", json!(2)),
        ("/resolution/status", json!("future")),
        ("/resolution/variants/app@jvm/compileClasspath/0", json!({"artifact":"g:a:1"})),
        ("/resolution/artifacts/g:a:1/version", json!(1)),
    ] {
        let mut changed = doc.clone();
        *changed.pointer_mut(pointer).unwrap() = invalid;
        assert!(!schema.is_valid(&changed), "{pointer}");
    }
    doc["resolution"].as_object_mut().unwrap().remove("variants");
    assert!(!schema.is_valid(&doc));
}
