//! Delegated declarations use the same edit, install and restore paths as inline ones.
use std::fs;

use serde_json::json;

use super::{Mcp, Repo, Server, call, run, scpk_cmd, scpk_process};

#[test]
fn include_routes_edits_to_each_owner_without_changing_lock_or_other_consumers() {
    let mut repo = Repo::default();
    for name in ["def", "named", "literal", "preset"] {
        repo.module(&format!("org.fix:{name}:1.0.0"), &[], None);
    }
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let manifest = root.join("scpk-workspace.yaml");
    let deps = "catalog: {org.fix:def: 1.0.0}\ncatalogs:\n  legacy: {org.fix:named: 1.0.0}\n";
    let common = "bundles:\n  base: {org.fix:literal: 1.0.0, org.fix:def: catalog, org.fix:named: catalog:legacy}\npresets:\n  strict:\n    dependencies: {org.fix:preset: 1.0.0}\n";
    let repos = format!("repositories:\n  - {{id: local, url: '{}'}}\n", server.url("/maven"));
    let header = "modules: [a, b, other]\ncatalogs: {inline: {org.fix:unused: 1.0.0}}\n";
    for name in ["a", "b", "other"] {
        fs::create_dir(root.join(name)).unwrap();
        let text = if name == "other" {
            "scala: none\n"
        } else {
            "scala: none\nextends: [strict]\ndependencies:\n  bundles: [base]\n"
        };
        fs::write(root.join(name).join("scpk.yaml"), text).unwrap();
    }
    fs::write(&manifest, format!("modules: [a, b, other]\n{deps}{common}{repos}")).unwrap();
    let config = cli(&["config"]);
    cli(&["install"]);
    let cp = cli(&["classpath", "a"]);
    let lock = root.join("scpk-lock.yaml");
    let before = fs::read(&lock).unwrap();
    let delegated = format!(
        "{header}include:\n  ./config/deps.yaml: [catalog, catalogs.legacy]\n  shared.yaml: [presets.strict, bundles.base]\n  repos.yaml: [repositories]\n"
    );
    fs::create_dir(root.join("config")).unwrap();
    let pins = root.join("config").join("deps.yaml");
    let shared = root.join("shared.yaml");
    fs::write(&manifest, &delegated).unwrap();
    fs::write(&pins, deps).unwrap();
    fs::write(&shared, common).unwrap();
    fs::write(root.join("repos.yaml"), repos).unwrap();
    assert_eq!(config, cli(&["config"]));
    cli(&["install", "--frozen"]);
    assert_eq!(cp, cli(&["classpath", "a"]));
    fs::remove_file(&lock).unwrap();
    cli(&["install"]);
    assert_eq!(fs::read(&lock).unwrap(), before);
    let explanation = run(&root.join("a"), cache.path(), &["config", "explain"]);
    assert_eq!(explanation["include"]["config/deps.yaml"], json!(["catalog", "catalogs.legacy"]));
    let rejected =
        scpk_cmd(root, cache.path()).args(["remove", "-F", "a", "org.fix:preset", "--dry-run"]).output().unwrap();
    let err = String::from_utf8(rejected.stderr).unwrap();
    assert!(!rejected.status.success() && err.contains("shared.yaml") && err.contains("presets.strict"), "{err}");
    let args = ["update", "org.fix:def:1.1.0", "org.fix:named:1.1.0", "org.fix:literal:1.1.0", "org.fix:preset:1.1.0"];
    let preview = cli(&[&args[..], &["--dry-run"]].concat());
    let mut mcp = Mcp::spawn(scpk_process(root, cache.path()));
    let response = call(&mut mcp, 1, "update", json!({"dependencies": &args[1..], "dryRun": true}));
    assert_eq!(response["structuredContent"]["changes"], preview["changes"], "{response}");
    assert!(mcp.finish().success());
    let changes = preview["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 4, "{preview}");
    for (file, count) in [("config/deps.yaml", 2), ("shared.yaml", 2)] {
        assert_eq!(changes.iter().filter(|c| c["file"] == file).count(), count, "{preview}");
    }
    // Failed installation rolls back both delegated files and preserves the lock.
    scpk_cmd(root, cache.path()).args(args).assert().failure();
    assert_eq!(fs::read_to_string(&pins).unwrap(), deps);
    assert_eq!(fs::read_to_string(&shared).unwrap(), common);
    assert_eq!(fs::read(&lock).unwrap(), before);
    let updated = cli(&[&args[..], &["--no-install"]].concat());
    assert_eq!(updated["changes"], preview["changes"]);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), delegated);
    assert_eq!(fs::read_to_string(pins).unwrap(), deps.replace("1.0.0", "1.1.0"));
    assert_eq!(fs::read_to_string(shared).unwrap(), common.replace("1.0.0", "1.1.0"));
    for v in cli(&["config"]).as_array().unwrap() {
        let ds = v["dependencies"].as_array().unwrap();
        assert_eq!(ds.len(), if v["module"] == "other" { 0 } else { 4 });
        assert!(ds.iter().all(|d| d["version"] == "1.1.0"));
    }
}

#[test]
fn include_single_module_add_and_prune_retain_empty_delegated_maps() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let module = root.join("scpk.yaml");
    fs::write(&module, "name: app\nscala: none\ninclude: {pins.yaml: [catalog], legacy.yaml: [catalogs.legacy]}\n")
        .unwrap();
    fs::write(root.join("pins.yaml"), "catalog: {}\n").unwrap();
    fs::write(root.join("legacy.yaml"), "catalogs:\n  legacy: {}\n").unwrap();
    cli(&["add", "--catalog", "org.fix:def:1.0.0", "--no-install"]);
    cli(&["add", "--catalog=legacy", "org.fix:named:2.0.0", "--no-install"]);
    assert!(fs::read_to_string(&module).unwrap().contains("catalog:legacy"));
    assert!(fs::read_to_string(root.join("legacy.yaml")).unwrap().contains("2.0.0"));
    cli(&["remove", "org.fix:def", "org.fix:named", "--no-install", "--prune-catalog"]);
    assert_eq!(cli(&["config"])[0]["dependencies"], json!([]));
    assert_eq!(fs::read_to_string(root.join("pins.yaml")).unwrap(), "catalog: {}\n");
    assert_eq!(fs::read_to_string(root.join("legacy.yaml")).unwrap(), "catalogs:\n  legacy: {}\n");
}
