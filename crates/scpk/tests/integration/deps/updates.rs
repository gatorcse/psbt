use super::*;
use serde_json::json;

fn project(repo: Repo, manifest: &str) -> (Server, tempfile::TempDir, tempfile::TempDir) {
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        format!("name: app\nrepositories:\n  - id: local\n    url: {}\n{manifest}", server.url("/maven")),
    )
    .unwrap();
    (server, ws, cache)
}

#[test]
fn mixed_pins_and_automatic_updates_are_order_independent_on_cli_and_mcp() {
    let mut repo = Repo::default();
    repo.module("org.fix:one:1.0.0", &[], None)
        .module("org.fix:one:1.1.0", &[], None)
        .module("org.fix:one:1.2.0-RC1", &[], None)
        .module("org.fix:one:2.0.0", &[], None);
    // The pinned dependency's current version is deliberately absent.
    let (server, ws, cache) = project(repo, "scala: none\ndependencies:\n  org.fix:one: 1.0.0\n  org.fix:two: 1.0.0\n");
    let file = ws.path().join("scpk.yaml");
    let before = fs::read_to_string(&file).unwrap();
    let mut mcp = Mcp::spawn(scpk_process(ws.path(), cache.path()));
    let pin = "org.fix:two:3.0.0";
    let auto = "org.fix:one";
    for (id, args) in [(1, [pin, auto]), (2, [auto, pin])] {
        let preview = run(ws.path(), cache.path(), &["update", "--dry-run", args[0], args[1], auto, pin]);
        let changes = &preview["changes"];
        assert_eq!(changes.as_array().unwrap().len(), 2, "{preview}");
        assert_eq!(changes[1]["to"], "3.0.0");
        assert_eq!(changes[1]["schemeSource"], "pin");
        assert!(changes[1]["versionScheme"].is_null());
        assert_eq!(changes[0]["to"], "1.1.0");
        assert_eq!(changes[0]["schemeSource"], "default");
        let result = call(&mut mcp, id, "update", json!({"dependencies":args,"dryRun":true}));
        assert_eq!(result["structuredContent"]["changes"], *changes, "{result}");
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }
    let applied = run(ws.path(), cache.path(), &["update", auto, pin, "--no-install"]);
    let after = before.replace("one: 1.0.0", "one: 1.1.0").replace("two: 1.0.0", "two: 3.0.0");
    assert_eq!(fs::read_to_string(&file).unwrap(), after);
    fs::write(&file, before).unwrap();
    let result = call(&mut mcp, 3, "update", json!({"dependencies":[pin,auto],"noInstall":true}));
    assert_eq!(result["structuredContent"]["changes"], applied["changes"], "{result}");
    assert_eq!(fs::read_to_string(file).unwrap(), after);
    assert_eq!(server.count("/maven/org/fix/two/1.0.0/two-1.0.0.pom"), 0);
}

#[test]
fn validate_every_argument_against_matching_declarations_before_writes() {
    let (server, ws, cache) =
        project(Repo::default(), "scala: 3.3.4\ndependencies:\n  org.fix::one: 1.0.0\n  org.fix:two: 1.0.0\n");
    let file = ws.path().join("scpk.yaml");
    let before = fs::read(&file).unwrap();
    let pin = "org.fix:one:1.1.0";
    let alias = "org.fix::one:1.1.0";
    let auto = "org.fix::one";
    let mut mcp = Mcp::spawn(scpk_process(ws.path(), cache.path()));
    for (id, args) in
        [[pin, auto], [auto, pin], [pin, "org.fix::one:1.2.0"], [pin, "org.fix:typo"], [alias, "org.fix:typo:1.0.0"]]
            .into_iter()
            .enumerate()
    {
        scpk_cmd(ws.path(), cache.path()).args(["update", "--no-install"]).args(args).assert().code(2);
        let result = call(&mut mcp, id as u64 + 1, "update", json!({"dependencies":args,"noInstall":true}));
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(!ws.path().join("scpk-lock.yaml").exists());
    }
    let preview = run(ws.path(), cache.path(), &["update", "--dry-run", pin]);
    assert_eq!(preview["changes"][0]["coord"], "org.fix::one");
    let applied = run(ws.path(), cache.path(), &["update", "--no-install", pin, alias, "org.fix:two:2.0.0"]);
    assert_eq!(applied["changes"].as_array().unwrap().len(), 2);
    assert!(fs::read_to_string(file).unwrap().contains("org.fix::one: 1.1.0"));
    assert_eq!(server.count("/maven/org/fix/one_3/maven-metadata.xml"), 0);
}

#[test]
fn schemes_follow_the_declared_version_across_scopes() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], Some("strict")).module("org.fix:lib:1.1.0", &[], None).module(
        "org.fix:lib:2.0.0",
        &[],
        None,
    );
    let (_server, ws, cache) =
        project(repo, "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\ntestDependencies:\n  org.fix:lib: 1.1.0\n");
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let mut mcp = Mcp::spawn(scpk_process(ws.path(), cache.path()));
    for (id, flag, source) in [(1, false, "default"), (3, true, "flag")] {
        let mut args = vec!["outdated", "org.fix:lib"];
        let mut input = json!({"dependencies":["org.fix:lib"]});
        if flag {
            args.extend(["--scheme", "always"]);
            input["scheme"] = json!("always");
        }
        let report = cli(&args);
        let entries = &report["outdated"];
        assert_eq!(entries[0]["versionScheme"], "strict", "{report}");
        assert_eq!(entries[0]["schemeSource"], "pom");
        assert!(entries[0].get("compatible").is_none());
        assert_eq!(entries[1]["schemeSource"], source);
        assert_eq!(entries[1]["compatible"], if flag { json!("2.0.0") } else { Value::Null });
        let out = call(&mut mcp, id, "outdated", input.clone());
        assert_eq!(out["structuredContent"]["outdated"], *entries);
        args[0] = "update";
        args.push("--dry-run");
        input["dryRun"] = json!(true);
        let preview = cli(&args);
        let changes = &preview["changes"];
        assert_eq!(changes.as_array().unwrap().len(), usize::from(flag), "{preview}");
        if flag {
            assert_eq!(changes[0]["from"], "1.1.0");
            assert_eq!(changes[0]["to"], entries[1]["compatible"]);
            assert_eq!(changes[0]["schemeSource"], source);
        }
        let update = call(&mut mcp, id + 1, "update", input);
        assert_eq!(update["structuredContent"]["changes"], *changes);
        args[0] = "dedupe";
        args.push("--check");
        let output = scpk_cmd(ws.path(), cache.path()).arg("--json").args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let check: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(check["conflicts"][0]["schemeSource"], "pom", "{check}");
        assert_eq!(check["conflicts"][0]["versionScheme"], "strict");
    }
}

#[test]
fn failed_pom_lookup_never_authorizes_a_compatible_update() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.1.0", &[], None);
    let (_server, ws, cache) =
        project(repo, "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\ntestDependencies:\n  org.fix:lib: 1.1.0\n");
    let file = ws.path().join("scpk.yaml");
    let before = fs::read(&file).unwrap();
    for command in ["update", "dedupe"] {
        scpk_cmd(ws.path(), cache.path()).args([command, "--scheme", "always", "--no-install"]).assert().code(1);
        assert_eq!(fs::read(&file).unwrap(), before);
    }
    let out = run(ws.path(), cache.path(), &["outdated", "--scheme", "always"]);
    crate::support::cli_contract("outdated/v1.json").validate(&out).unwrap();
    assert_eq!(out["outdated"][0]["schemeSource"], "unavailable", "{out}");
    assert!(out["outdated"][0].get("compatible").is_none());
    assert_eq!(out["outdated"][0]["latest"], "1.1.0");
    assert!(out["warnings"].to_string().contains("org.fix:lib:1.0.0"));
    let latest = run(ws.path(), cache.path(), &["update", "--latest", "--dry-run"]);
    assert_eq!(latest["changes"][0]["schemeSource"], "unavailable");
}

#[test]
fn same_artifact_in_two_variants_keeps_independent_pom_schemes() {
    let mut repo = Repo::default();
    for (version, scheme) in [("1.0.0", "strict"), ("1.1.0", "early-semver"), ("1.2.0", "always")] {
        repo.module(&format!("org.fix:lib:{version}"), &[], Some(scheme));
    }
    let (_server, ws, cache) = project(
        repo,
        "scala: [3.3.4, 2.13.16]\nvariants:\n  3:\n    dependencies:\n      org.fix:lib: 1.0.0\n  '2.13':\n    dependencies:\n      org.fix:lib: 1.1.0\n",
    );
    let out = run(ws.path(), cache.path(), &["update", "org.fix:lib", "--no-install", "--scheme", "always"]);
    assert_eq!(out["changes"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["changes"][0]["variants"], json!(["app@jvm-2.13"]));
    assert_eq!(out["changes"][0]["versionScheme"], "early-semver");
    assert_eq!(out["changes"][0]["schemeSource"], "pom");
    let after = fs::read_to_string(ws.path().join("scpk.yaml")).unwrap();
    assert!(after.contains("lib: 1.0.0") && after.contains("lib: 1.2.0"));
}

#[test]
fn dedupe_uses_the_fallback_only_when_the_old_pom_omits_the_scheme() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None).module("org.fix:lib:1.1.0", &[], Some("strict"));
    let (_server, ws, cache) =
        project(repo, "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\ntestDependencies:\n  org.fix:lib: 1.1.0\n");
    let preview = run(ws.path(), cache.path(), &["dedupe", "--dry-run"]);
    assert_eq!(preview["changes"][0]["schemeSource"], "default", "{preview}");
    scpk_cmd(ws.path(), cache.path()).args(["dedupe", "--scheme", "strict", "--no-install"]).assert().code(1);
    let applied = run(ws.path(), cache.path(), &["dedupe", "--scheme", "always", "--no-install"]);
    assert_eq!(applied["changes"][0]["schemeSource"], "flag", "{applied}");
    assert_eq!(applied["changes"][0]["versionScheme"], "always");
    assert!(!fs::read_to_string(ws.path().join("scpk.yaml")).unwrap().contains("lib: 1.0.0"));
}

#[test]
fn filtered_dedupe_checks_protected_versions_before_editing_other_scopes() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], Some("strict")).module("org.fix:lib:1.1.0", &[], None).module(
        "org.fix:lib:1.2.0",
        &[],
        None,
    );
    let (_server, ws, cache) = project(
        repo,
        "scala: none\ncatalog:\n  org.fix:lib: 1.0.0\ndependencies:\n  org.fix:lib: catalog\nruntimeDependencies:\n  org.fix:lib: 1.1.0\ntestDependencies:\n  org.fix:lib: 1.2.0\n",
    );
    let file = ws.path().join("scpk.yaml");
    let before = fs::read_to_string(&file).unwrap();
    let dedupe = || {
        let mut cmd = scpk_cmd(ws.path(), cache.path());
        cmd.args(["dedupe", "-F", "app"]);
        cmd
    };
    let output = dedupe().args(["--check", "--json"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["changes"], json!([]), "{report}");
    assert_eq!(report["conflicts"][0]["versionScheme"], "strict", "{report}");
    assert_eq!(report["conflicts"][0]["schemeSource"], "pom");
    dedupe().arg("--no-install").assert().code(1);
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    dedupe().args(["--force", "--no-install"]).assert().success();
    assert_eq!(fs::read_to_string(file).unwrap(), before.replace("1.1.0", "1.2.0"));
}

#[test]
fn filtered_dedupe_skips_a_protected_declaration_with_an_unavailable_pom() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.1.0", &[], None);
    let (_server, ws, cache) = project(
        repo,
        "scala: none\ncatalog:\n  org.fix:lib: 1.0.0\ndependencies:\n  org.fix:lib: catalog\ntestDependencies:\n  org.fix:lib: 1.1.0\n",
    );
    let file = ws.path().join("scpk.yaml");
    let before = fs::read(&file).unwrap();
    let out = run(ws.path(), cache.path(), &["dedupe", "-F", "app", "--no-install"]);
    assert_eq!(out["changes"], json!([]), "{out}");
    assert!(out["warnings"].to_string().contains("skipping"), "{out}");
    scpk_cmd(ws.path(), cache.path()).args(["dedupe", "-F", "app", "org.fix:lib", "--no-install"]).assert().code(2);
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn unsupported_published_schemes_are_not_missing_declarations() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], Some("custom")).module("org.fix:lib:1.1.0", &[], None);
    let (_server, ws, cache) = project(repo, "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\n");
    let mut mcp = Mcp::spawn(scpk_process(ws.path(), cache.path()));
    let out = call(&mut mcp, 1, "outdated", json!({"scheme":"always"}));
    assert_eq!(out["structuredContent"]["outdated"][0]["schemeSource"], "unavailable", "{out}");
    let result = call(&mut mcp, 2, "update", json!({"scheme":"always","noInstall":true}));
    assert_eq!(result["isError"], true, "{result}");
    assert!(result.to_string().contains("unsupported info.versionScheme"), "{result}");
    assert!(fs::read_to_string(ws.path().join("scpk.yaml")).unwrap().contains("lib: 1.0.0"));
}

#[test]
fn published_default_means_pvp_even_with_a_flag() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], Some("default")).module("org.fix:lib:1.0.1", &[], None).module(
        "org.fix:lib:1.1.0",
        &[],
        None,
    );
    let (_server, ws, cache) = project(repo, "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\n");
    let out = run(ws.path(), cache.path(), &["update", "--scheme", "always", "--dry-run"]);
    let change = &out["changes"][0];
    assert_eq!(change["schemeSource"], "pom", "{out}");
    assert_eq!(change["versionScheme"], "pvp");
    assert_eq!(change["to"], "1.0.1");
}

#[test]
fn candidates_apply_all_consumer_rules_and_support_guarded_fallback() {
    let mut repo = Repo::default();
    for suffix in ["2.13", "3"] {
        for v in ["1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0-RC1", "2.0.0"] {
            repo.module(
                &format!("org.fix:lib_{suffix}:{v}"),
                &[],
                Some(if suffix == "3" { "early-semver" } else { "always" }),
            );
        }
    }
    repo.module("org.fix:lib_3:1.7.0", &[], None);
    let (server, ws, cache) = project(
        repo,
        "scala: [2.13.16, 3.3.4]\ndependencies:\n  org.fix::lib: 1.2.0\ntestDependencies:\n  org.fix::lib: 2.0.0\n",
    );
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let inv = cli(&["deps"]);
    let ids = inv["dependencies"].as_array().unwrap();
    let owner = |pin: &str| ids.iter().find(|d| d["current"] == pin).unwrap()["id"].as_str().unwrap();
    let id = owner("1.2.0");
    let report = cli(&["candidates", id]);
    crate::support::cli_contract("candidates/v1.json").validate(&report).unwrap();
    assert_eq!(report["modules"]["org.fix:lib_3"]["versionScheme"], "early-semver");
    assert_eq!(report["modules"]["org.fix:lib_2.13"]["versionScheme"], "always");
    assert_eq!(
        report["candidates"],
        json!([
            {"version":"1.5.0","releasedAt":null},
            {"version":"1.4.0","releasedAt":null},
            {"version":"1.3.0","releasedAt":null}
        ])
    );
    assert_eq!(server.count("/maven/org/fix/lib_3/1.5.0/lib_3-1.5.0.pom"), 0);
    assert_eq!(cli(&["candidates", id, "--pre"])["candidates"][0]["version"], "1.6.0-RC1");
    assert_eq!(cli(&["candidates", owner("2.0.0")])["candidates"], json!([]));
    for args in [vec!["candidates", "missing"], vec!["candidates", id, "-F", "app"]] {
        scpk_cmd(ws.path(), cache.path()).args(args).assert().code(2);
    }
    // The adapter has independent age evidence (in days) for each artifact.
    // The Scala 3 release is still cooling down and the next version is ignored.
    let eligible = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|c| {
            let v = c["version"].as_str().unwrap();
            let age = if v == "1.5.0" { [10, 1] } else { [30, 28] };
            (v != "1.4.0" && age.into_iter().all(|days| days >= 7)).then_some(v)
        })
        .unwrap();
    assert_eq!(eligible, "1.3.0");
    let args = ["update", "--id", id, "--from", "1.2.0", "--to", eligible, "--no-install"];
    let updated = cli(&args);
    assert_eq!(updated["changes"][0]["to"], eligible);
    assert_eq!(
        cli(&["deps"])["dependencies"].as_array().unwrap().iter().filter(|d| d["current"] == "2.0.0").count(),
        1
    );
    scpk_cmd(ws.path(), cache.path()).args(args).assert().failure();
}

#[test]
fn candidates_fail_closed_when_compatibility_or_metadata_is_unavailable() {
    for unsupported in [false, true] {
        let mut repo = Repo::default();
        repo.module("org.fix:lib:1.0.0", &[], Some("unknown-scheme")).module("org.fix:lib:2.0.0", &[], None);
        if !unsupported {
            repo.files.insert("/maven/org/fix/lib/maven-metadata.xml".to_owned(), b"<broken".to_vec());
        }
        let (_server, ws, cache) = project(repo, "scala: none\ndependencies: {org.fix:lib: 1.0.0}\n");
        let deps = run(ws.path(), cache.path(), &["deps"]);
        let id = deps["dependencies"][0]["id"].as_str().unwrap();
        let out = scpk_cmd(ws.path(), cache.path()).args(["--json", "candidates", id]).assert().code(1);
        let body: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        crate::support::cli_contract("error/v1.json").validate(&body).unwrap();
        assert!(
            body["error"]["message"].as_str().unwrap().contains(if unsupported { "compatibility" } else { "metadata" }),
            "{body}"
        );
        assert!(body["error"]["message"].as_str().unwrap().contains("org.fix:lib"));
        assert!(!body.to_string().contains("127.0.0.1"));
        assert!(!ws.path().join("scpk-lock.yaml").exists());
    }
}
