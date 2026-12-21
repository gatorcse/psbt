//! In-process `rustier` resolver tests against local fixture repositories.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

use crate::support::Server;

/// `scpk` with no boot entries (the fixture repositories can't serve them), an empty user config
/// and a private cache home.
fn scpk(dir: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpk").unwrap();
    let config = dir.join(".user-config.yaml");
    if !config.exists() {
        fs::write(&config, "").unwrap();
    }
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPK_AOT_DIR", crate::test_cache::aot_dir())
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("SCPK_CONFIG", &config)
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS");
    cmd
}

fn json_install(dir: &Path, cache: &Path) -> Value {
    let out = scpk(dir, cache).args(["--json", "install"]).assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn lock(dir: &Path) -> Value {
    serde_yaml_ng::from_str(&fs::read_to_string(dir.join("scpk-lock.yaml")).unwrap()).unwrap()
}

/// Entries as text: `key` or `key [systems]`.
fn entries(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| match e {
            Value::String(s) => s.clone(),
            other => match other.get("artifact") {
                Some(a) => format!(
                    "{} [{}]",
                    a.as_str().unwrap(),
                    other["systems"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                None => format!("module:{}", other["module"].as_str().unwrap()),
            },
        })
        .collect()
}

/// A Maven repository in memory: POMs (with dependencies and OS-family profiles) and jars.
#[derive(Default)]
struct Repo {
    files: HashMap<String, Vec<u8>>,
}

impl Repo {
    fn module(&mut self, coord: &str, deps: &[&str], windows_only: &[&str], classifiers: &[&str]) -> &mut Self {
        let [g, a, v] = coord.split(':').collect::<Vec<_>>()[..] else { panic!("{coord}") };
        let dep = |d: &&str| {
            let [g, a, v] = d.split(':').collect::<Vec<_>>()[..] else { panic!("{d}") };
            format!("<dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>{v}</version></dependency>")
        };
        let profile = if windows_only.is_empty() {
            String::new()
        } else {
            format!(
                "<profiles><profile><id>win</id><activation><os><family>windows</family></os></activation><dependencies>{}</dependencies></profile></profiles>",
                windows_only.iter().map(dep).collect::<String>()
            )
        };
        let pom = format!(
            "<?xml version=\"1.0\"?><project><modelVersion>4.0.0</modelVersion><groupId>{g}</groupId><artifactId>{a}</artifactId><version>{v}</version><dependencies>{}</dependencies>{profile}</project>",
            deps.iter().map(dep).collect::<String>()
        );
        let base = format!("/maven/{}/{a}/{v}/{a}-{v}", g.replace('.', "/"));
        self.files.insert(format!("{base}.pom"), pom.into_bytes());
        self.files.insert(format!("{base}.jar"), format!("{coord} jar").into_bytes());
        for c in classifiers {
            self.files.insert(format!("{base}-{c}.jar"), format!("{coord} {c}").into_bytes());
        }
        self
    }
}

const EPOLL: &str = "io.netty:netty-transport-native-epoll:4.1.115.Final";

/// app (Windows adds winonly) → base, nat; nat publishes per-system classifier jars; netty's
/// epoll transport, whose natives the built-in table maps.
fn fixture() -> Server {
    fixture_with(&["linux-x86_64", "linux-aarch_64"])
}

/// [`fixture`] with only these classifier jars of the epoll transport.
fn fixture_with(epoll_classifiers: &[&str]) -> Server {
    let mut r = Repo::default();
    r.module("org.fix:base:1.0", &[], &[], &["sources"])
        .module("org.fix:winonly:1.0", &[], &[], &[])
        .module("org.fix:nat:1.0", &[], &[], &["linux-x86_64", "osx-aarch_64"])
        .module("org.fix:app:1.0", &["org.fix:base:1.0", "org.fix:nat:1.0"], &["org.fix:winonly:1.0"], &[])
        .module(EPOLL, &[], &[], epoll_classifiers)
        .module("com.example:hello:1.0", &[], &[], &[]);
    Server::maven(r.files, None)
}

#[test]
fn capture_preserves_system_specific_paths_and_native_publications_before_merging() {
    use scpk_model::natives::NativeSpec;
    use scpk_resolve::lock_graph::{Captures, Layout, decode, encode};
    use scpk_resolve::resolver::{ResolveRequest, ResolverContext, RootDependency, evidence::Outcome};

    let server = fixture();
    let machine = scpk_resolve::machine::Machine::none();
    let repos = [scpk_resolve::repo::Repo { id: "local".into(), url: server.url("/maven/"), ..Default::default() }];
    let cache = tempfile::tempdir().unwrap();
    let resolver = ResolverContext::new(&machine, &repos, cache.path());
    let app = RootDependency::new("org.fix:app", "1.0");
    let request = ResolveRequest {
        roots: vec![RootDependency { exclusions: vec!["org.fix:base".into()], ..app.clone() }, app],
        natives: vec![NativeSpec {
            module: "org.fix:nat".into(),
            versions: None,
            natives: [("linux-x86_64".into(), "linux-x86_64".into()), ("windows-x86_64".into(), "missing".into())]
                .into(),
            written: false,
        }],
        jdk_version: Some("17".into()),
        ..Default::default()
    };
    let mut systems = ["windows-x86_64".to_string(), "linux-x86_64".to_string()];
    let resolve = |systems: &[String]| {
        resolver.resolve_with_evidence(&[&request], systems, "25").unwrap().pop().unwrap().unwrap()
    };
    let captured = resolve(&systems);
    systems.reverse();
    assert_eq!(captured, resolve(&systems));
    assert_eq!(captured.evidence.len(), 2);
    let captures = Captures::from([("app:compile".to_string(), captured.evidence)]);
    drop(server);
    cache.close().unwrap();
    let yaml = encode(&captures, Layout::Shared).unwrap();
    let mut offline = decode(&yaml).unwrap();
    assert_eq!(captures, offline);
    assert_eq!(encode(&offline, Layout::Shared).unwrap(), yaml);
    for (system, fetch) in offline.remove("app:compile").unwrap() {
        let windows = system == "windows-x86_64";
        let graph = fetch.resolution();
        assert_eq!(graph.environment().jdk.as_deref(), Some("17"));
        let children = |index: usize| {
            graph.nodes()[graph.roots()[index].target.0]
                .children
                .iter()
                .map(|edge| {
                    let child = &graph.nodes()[edge.target.0];
                    graph.selections()[child.selection.0].module.name.as_str()
                })
                .collect::<Vec<_>>()
        };
        assert!(!children(0).contains(&"base"));
        assert!(children(1).contains(&"base"));
        assert_eq!(children(1).contains(&"winonly"), windows);
        let sibling = fetch.publications().iter().find(|p| p.parent.is_some()).unwrap();
        assert_eq!(sibling.publication.classifier, if windows { "missing" } else { "linux-x86_64" });
        assert_eq!(sibling.outcome, if windows { Outcome::Absent } else { Outcome::Found });
        assert_eq!(fetch.publications()[sibling.parent.unwrap().0].selection, sibling.selection);
    }
}

/// A mapped native jar the repository doesn't serve: a warning under scpk's own mapping (its
/// table follows Maven Central, so a proxy or mirror is missing it), an error under one the
/// user wrote (most likely a typo in the classifier).
#[test]
fn a_mapped_native_jar_the_repository_lacks() {
    // Built-in row: epoll 4.1.115 maps linux-aarch64 to `linux-aarch_64`, which isn't served.
    let server = fixture_with(&["linux-x86_64"]);
    let ws = tempfile::tempdir().unwrap();
    // The host's own system too, so the restore after the re-lock has its projection.
    workspace(
        ws.path(),
        &server,
        &format!("  systems: [linux-aarch64, linux-x86_64, {}]\n", scpk_model::system::own()),
    );
    let cache = tempfile::tempdir().unwrap();
    let summary = json_install(ws.path(), cache.path());
    let warnings = summary["warnings"].to_string();
    assert!(
        warnings.contains("no native jar on linux-aarch64 (`linux-aarch_64`)") && warnings.contains("404 or 403"),
        "{summary}"
    );
    // On a linux-aarch64 host, every later install says so again, frozen ones too: it is read
    // from the lock, not only from the run that re-locked.
    let arm = fake_jdk(ws.path(), "Linux", "aarch64");
    for args in [&["--json", "install"][..], &["--json", "install", "--frozen"]] {
        let out = scpk(ws.path(), cache.path())
            .env_remove("SCPK_JAVA")
            .env("SCPK_JAVA_HOME", &arm)
            .env("SCPK_NO_AOT", "1")
            .args(args)
            .assert()
            .success();
        let summary: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(summary["relocked"], serde_json::json!([]), "{summary}");
        let warnings = summary["warnings"].to_string();
        assert!(
            warnings.contains("io.netty:netty-transport-native-epoll:4.1.115.Final has no native jar for linux-aarch64 (`linux-aarch_64`)"),
            "{args:?}: {summary}"
        );
    }
    // A mapping the user wrote, with a typo: an error, and no lock is written.
    let ws = tempfile::tempdir().unwrap();
    workspace(
        ws.path(),
        &server,
        "  systems: [linux-x86_64]\n  nativeClassifiers:\n    - {module: 'org.fix:nat', natives: {linux-x86_64: linux-x86-64}}\n",
    );
    let out = scpk(ws.path(), cache.path()).arg("install").assert().code(1);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        err.contains("org.fix:nat:1.0: the repository has no native jar for linux-x86_64 (`linux-x86-64`)"),
        "{err}"
    );
    assert!(!ws.path().join("scpk-lock.yaml").exists());
}

/// Java modules `a` (app, and the epoll transport) and `b` (hello only).
fn workspace(dir: &Path, server: &Server, lock_settings: &str) {
    fs::write(
        dir.join("scpk-workspace.yaml"),
        format!(
            "modules: ['modules/*']\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n{lock_settings}",
            server.url("/maven")
        ),
    )
    .unwrap();
    for (name, deps) in [
        ("a", format!("  org.fix:app: '1.0'\n  {}: '4.1.115.Final'\n", EPOLL.rsplit_once(':').unwrap().0)),
        ("b", "  com.example:hello: '1.0'\n".to_string()),
    ] {
        fs::create_dir_all(dir.join("modules").join(name)).unwrap();
        fs::write(dir.join("modules").join(name).join("scpk.yaml"), format!("scala: none\ndependencies:\n{deps}"))
            .unwrap();
    }
}

const FOUR: &str = "  systems: [windows-x86_64, linux-x86_64, linux-aarch64, macos-aarch64]\n  nativeClassifiers:\n    - {module: 'org.fix:nat', natives: {linux-x86_64: linux-x86_64, macos-aarch64: osx-aarch_64}}\n";

fn fake_jdk(dir: &Path, os: &str, arch: &str) -> PathBuf {
    let home = dir.join(format!("jdk-{os}-{arch}"));
    fs::create_dir_all(home.join("bin")).unwrap();
    fs::write(home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" }), "").unwrap();
    fs::write(home.join("release"), format!("JAVA_VERSION=\"25\"\nOS_NAME=\"{os}\"\nOS_ARCH=\"{arch}\"\n")).unwrap();
    home
}

#[test]
fn one_lock_holds_every_systems_classpath() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, FOUR);
    let cache = tempfile::tempdir().unwrap();
    let summary = json_install(ws.path(), cache.path());
    assert_eq!(summary["relocked"], serde_json::json!(["a@jvm", "b@jvm"]), "{summary}");
    let l = lock(ws.path());
    assert_eq!(l["systems"], serde_json::json!(["linux-aarch64", "linux-x86_64", "macos-aarch64", "windows-x86_64"]));
    assert_eq!(l["nativeMappings"], 1);
    assert!(l.get("defaultSystems").is_none());
    let a = &l["variants"]["a@jvm"];
    assert_eq!(
        entries(&a["runtimeClasspath"]),
        // Coursier's order (roots first), natives next to their module; a Windows profile's
        // dependency where Windows' own order puts it.
        [
            "org.fix:app:1.0",
            "io.netty:netty-transport-native-epoll:4.1.115.Final",
            "io.netty:netty-transport-native-epoll:4.1.115.Final:linux-aarch_64 [linux-aarch64]",
            "io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64 [linux-x86_64]",
            "org.fix:winonly:1.0 [windows-x86_64]",
            "org.fix:base:1.0",
            "org.fix:nat:1.0",
            "org.fix:nat:1.0:linux-x86_64 [linux-x86_64]",
            "org.fix:nat:1.0:osx-aarch_64 [macos-aarch64]",
        ]
    );
    // A jar-only classpath has no `systems` anywhere.
    assert_eq!(entries(&l["variants"]["b@jvm"]["runtimeClasspath"]), ["com.example:hello:1.0"]);
    for key in ["org.fix:nat:1.0:osx-aarch_64", "org.fix:winonly:1.0", EPOLL] {
        assert_eq!(l["artifacts"][key]["repo"], "local", "{key}");
    }

    // A frozen restore downloads only the host's files.
    let linux = fake_jdk(ws.path(), "Linux", "amd64");
    let empty = tempfile::tempdir().unwrap();
    let requests_before = server.requests.lock().unwrap().len();
    scpk(ws.path(), empty.path())
        .env_remove("SCPK_JAVA")
        .env("SCPK_JAVA_HOME", &linux)
        .env("SCPK_NO_AOT", "1")
        .args(["install", "--frozen"])
        .assert()
        .success();
    let paths: Vec<String> =
        server.requests.lock().unwrap()[requests_before..].iter().map(|r| r.path.clone()).collect();
    assert!(paths.iter().any(|p| p.ends_with("nat-1.0-linux-x86_64.jar")), "{paths:?}");
    assert!(paths.iter().any(|p| p.ends_with("epoll-4.1.115.Final-linux-x86_64.jar")), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("osx") || p.contains("winonly") || p.contains("aarch") || p.ends_with(".pom")),
        "{paths:?}"
    );
    // Frozen restore from cache doesn't hit the repositories again.
    let requests_after_first = server.requests.lock().unwrap().len();
    scpk(ws.path(), empty.path())
        .env_remove("SCPK_JAVA")
        .env("SCPK_JAVA_HOME", &linux)
        .env("SCPK_NO_AOT", "1")
        .args(["install", "--frozen"])
        .assert()
        .success();
    assert_eq!(
        server.requests.lock().unwrap().len(),
        requests_after_first,
        "warm frozen install should make zero HTTP requests"
    );

    // Unchanged, the lock is fresh.
    let again = json_install(ws.path(), cache.path());
    assert_eq!(again["relocked"], serde_json::json!([]), "{again}");
    assert_eq!(again["lockfileWritten"], false);
}

#[test]
fn mapping_table_changes_relock_only_affected_variants() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(
        ws.path(),
        &server,
        &format!("  systems: [linux-x86_64, macos-aarch64, {}]\n", scpk_model::system::own()),
    );
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let path = ws.path().join("scpk-lock.yaml");
    let edit_header = |n: u32| {
        let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        l["nativeMappings"] = n.into();
        fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    };
    // M > N: only `a` holds a module whose mapping changed since table 0; the header becomes M.
    edit_header(0);
    let summary = json_install(ws.path(), cache.path());
    assert_eq!(summary["relocked"], serde_json::json!(["a@jvm"]), "{summary}");
    assert_eq!(lock(ws.path())["nativeMappings"], 1);
    // The same with the header edited as text: the re-lock gives the lock it had, and the
    // header is raised anyway, so the next run re-locks nothing.
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("\nnativeMappings: 1\n"), "{text}");
    fs::write(&path, text.replace("\nnativeMappings: 1\n", "\nnativeMappings: 0\n")).unwrap();
    assert_eq!(json_install(ws.path(), cache.path())["relocked"], serde_json::json!(["a@jvm"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), text, "header raised; nothing else changed");
    assert_eq!(json_install(ws.path(), cache.path())["relocked"], serde_json::json!([]));
    // M < N: nothing to re-lock only restores; anything to re-lock stops.
    edit_header(99);
    let summary = json_install(ws.path(), cache.path());
    assert_eq!(summary["relocked"], serde_json::json!([]));
    assert_eq!(lock(ws.path())["nativeMappings"], 99, "never downgraded");
    fs::write(
        ws.path().join("modules/b/scpk.yaml"),
        "scala: none\ndependencies:\n  com.example:hello: {version: '1.0', transitive: false}\n",
    )
    .unwrap();
    let out = scpk(ws.path(), cache.path()).arg("install").assert().code(1);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("native mapping table 99") && err.contains("upgrade scpk"), "{err}");
    // A frozen run only notes the difference.
    edit_header(1);
    let out = scpk(ws.path(), cache.path()).args(["install"]).assert().success();
    let _ = out;
    edit_header(7);
    let out = scpk(ws.path(), cache.path()).args(["--json", "install", "--frozen"]).assert().success();
    let summary: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert!(summary["notes"].to_string().contains("mapping table 7, this scpk has 1"), "{summary}");
}

/// `why` explains any system's classpath from the resolver's `graph` (design §5.2.1): the
/// Windows-only dependency is explained on Windows and absent elsewhere.
#[test]
fn why_explains_any_system_from_the_resolvers_graph() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, FOUR);
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let why = |args: &[&str]| -> Value {
        let out = scpk(ws.path(), cache.path()).args(["--json", "why"]).args(args).assert().success();
        serde_json::from_slice(&out.get_output().stdout).unwrap()
    };
    let windows = why(&["winonly", "--system", "windows-x86_64"]);
    assert_eq!(
        windows["paths"],
        serde_json::json!([{"variant": "a@jvm", "declaredBy": "a@jvm", "chain": ["org.fix:app:1.0", "org.fix:winonly:1.0"]}]),
        "{windows}"
    );
    let linux = why(&["winonly", "--system", "linux-x86_64"]);
    assert_eq!((linux["paths"].as_array().unwrap().len(), linux["unexplained"].as_array().unwrap().len()), (0, 0));
    // On Linux, from Linux's graph: the native jar's module is explained like any other.
    let nat = why(&["org.fix:nat", "--system", "linux-x86_64"]);
    assert_eq!(nat["paths"][0]["chain"], serde_json::json!(["org.fix:app:1.0", "org.fix:nat:1.0"]), "{nat}");
    // A transitive dependency of a root, on the default (host) system.
    let base = why(&["org.fix:base"]);
    assert_eq!(base["paths"][0]["chain"], serde_json::json!(["org.fix:app:1.0", "org.fix:base:1.0"]), "{base}");
}

#[test]
fn v2_migration_and_offline_why_respect_locked_systems() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let dir = ws.path();
    workspace(dir, &server, FOUR);
    let file = dir.join("scpk-lock.yaml");
    let cmd = || scpk(dir, cache.path());
    json_install(dir, cache.path());
    let v1 = fs::read(&file).unwrap();
    let inventory = || {
        let out = cmd().args(["deps", "--locked", "--json", "-F", "a"]).assert().success();
        let value: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        crate::support::cli_contract("deps/v1.json").validate(&value).unwrap();
        value
    };
    assert!(inventory()["resolution"].get("graphs").is_none());
    let windows = ["--json", "why", "winonly", "--system", "windows-x86_64"];
    let live = cmd().args(windows).assert().success();
    cmd().args(windows).arg("--offline").assert().failure();
    cmd().args(["install", "--lock-graphs", "--frozen"]).assert().failure();
    cmd().env("CI", "true").args(["install", "--lock-graphs"]).assert().failure();
    assert_eq!(fs::read(&file).unwrap(), v1);

    let before = lock(dir);
    cmd().args(["install", "--lock-graphs"]).assert().success();
    let after = lock(dir);
    assert_eq!(after["lockfileVersion"], 2);
    assert_eq!(after["graphs"]["format"], 1);
    for field in ["artifacts", "variants", "systems"] {
        assert_eq!(before[field], after[field]);
    }
    let v2 = fs::read(&file).unwrap();
    cmd().args(["install", "--frozen", "--lock-graphs"]).assert().success();
    let result = inventory();
    assert_eq!(result, inventory());
    let mut covered = std::collections::BTreeSet::new();
    for graph in result["resolution"]["graphs"].as_array().unwrap() {
        let nodes = graph["nodes"].as_array().unwrap();
        let app = graph["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| &nodes[i.as_u64().unwrap() as usize])
            .find(|n| n["artifact"] == "org.fix:app:1.0")
            .unwrap();
        let children: Vec<_> = app["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| &nodes[i.as_u64().unwrap() as usize]["artifact"])
            .collect();
        assert!(children.iter().any(|k| **k == "org.fix:base:1.0"));
        assert!(!children.iter().any(|k| k.as_str().is_some_and(|s| s.contains("osx-aarch"))));
        for c in graph["contexts"].as_array().unwrap() {
            assert_eq!(c["variant"], "a@jvm");
            for system in c["systems"].as_array().unwrap() {
                assert!(covered.insert((c["classpath"].as_str().unwrap(), system.as_str().unwrap())));
                assert_eq!(children.iter().any(|k| **k == "org.fix:winonly:1.0"), system == "windows-x86_64");
            }
        }
    }
    assert_eq!(covered.len(), 16);
    assert_eq!(json_install(dir, cache.path())["relocked"], serde_json::json!([]));

    drop(server);
    let empty = tempfile::tempdir().unwrap();
    let cold = || scpk(dir, empty.path());
    for flag in [vec![], vec!["--offline"]] {
        let result = cold().args(windows).args(flag).assert().success();
        assert_eq!(result.get_output().stdout, live.get_output().stdout);
    }
    let linux = cold().args(["--json", "why", "winonly", "--system", "linux-x86_64", "--offline"]).assert().success();
    let report: Value = serde_json::from_slice(&linux.get_output().stdout).unwrap();
    assert_eq!(report["paths"], serde_json::json!([]));
    cold().args(["why", "base", "--system", "macos-x86_64", "--offline"]).assert().failure();
    fs::write(dir.join("modules/b/scpk.yaml"), "scala: none\n").unwrap();
    cold().args(windows).arg("--offline").assert().failure();
    assert_eq!(fs::read(file).unwrap(), v2);
}

#[test]
fn v2_why_can_query_a_projectable_unlocked_system_only_in_live_mode() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let dir = ws.path();
    fs::write(dir.join("scpk.yaml"), format!(
        "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\ndependencies:\n  org.fix:app: '1.0'\n",
        server.url("/maven")
    )).unwrap();
    let cmd = || scpk(dir, cache.path());
    let args = ["--json", "why", "base", "--system", "macos-x86_64"];
    cmd().arg("install").assert().success();
    let live = cmd().args(args).assert().success();
    cmd().args(["install", "--lock-graphs"]).assert().success();
    let outside = cmd().args(args).assert().success();
    assert_eq!(outside.get_output().stdout, live.get_output().stdout);
    cmd().args(args).arg("--offline").assert().failure();
}

#[test]
fn v2_partial_refresh_matches_clean_install_and_prunes_removed_contexts() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let dir = ws.path();
    workspace(dir, &server, FOUR);
    let file = dir.join("scpk-lock.yaml");
    let fresh = || scpk(dir, cache.path()).args(["install", "--lock-graphs"]).assert().success();
    fresh();
    fs::write(dir.join("modules/b/scpk.yaml"), "scala: none\ndependencies:\n  org.fix:base: '1.0'\n").unwrap();
    assert_eq!(json_install(dir, cache.path())["relocked"], serde_json::json!(["b@jvm"]));
    let incremental = fs::read_to_string(&file).unwrap();
    fs::remove_file(&file).unwrap();
    fresh();
    assert_eq!(incremental, fs::read_to_string(&file).unwrap());
    fs::remove_dir_all(dir.join("modules/b")).unwrap();
    json_install(dir, cache.path());
    let pruned = fs::read_to_string(&file).unwrap();
    assert!(!pruned.contains("b@jvm"));
    fs::remove_file(&file).unwrap();
    fresh();
    assert_eq!(pruned, fs::read_to_string(&file).unwrap());
}

#[test]
fn v2_invalid_evidence_is_never_silently_rebuilt_or_downgraded() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let dir = ws.path();
    workspace(dir, &server, FOUR);
    let file = dir.join("scpk-lock.yaml");
    let cmd = || scpk(dir, cache.path());
    cmd().args(["install", "--lock-graphs"]).assert().success();
    let good = fs::read_to_string(&file).unwrap();
    for bad in [
        good.replacen("  format: 1", "  format: 99", 1),
        good.replacen("  base: ", "  base: bad", 1),
        good.replacen("a@jvm:compile", "x@jvm:compile", 1),
        format!("{good}broken: ["),
        format!("{good}<<<<<<< ours\n=======\n>>>>>>> theirs\n"),
    ] {
        assert_ne!(bad, good);
        fs::write(&file, &bad).unwrap();
        cmd().arg("install").assert().failure();
        cmd().args(["install", "--frozen"]).assert().failure();
        cmd().args(["deps", "--locked"]).assert().failure();
        assert_eq!(fs::read_to_string(&file).unwrap(), bad);
    }
}

#[test]
fn why_preserves_exclusions_on_each_path_to_a_shared_module() {
    let mut repo = Repo::default();
    repo.module("org.fix:left:1.0", &["org.fix:bridge:1.0"], &[], &[])
        .module("org.fix:right:1.0", &["org.fix:bridge:1.0"], &[], &[])
        .module("org.fix:bridge:1.0", &["org.fix:leaf:1.0"], &[], &[])
        .module("org.fix:leaf:1.0", &[], &[], &[]);
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpk.yaml"), format!(
        "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\ndependencies:\n  org.fix:left: {{version: '1.0', exclude: [org.fix:leaf, org.fix:other]}}\n  org.fix:right: '1.0'\n",
        server.url("/maven")
    )).unwrap();
    json_install(ws.path(), cache.path());
    let out = scpk(ws.path(), cache.path()).args(["--json", "why", "org.fix:leaf"]).assert().success();
    let report: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(
        report["paths"],
        serde_json::json!([{
            "variant":"app@jvm", "declaredBy":"app@jvm",
            "chain":["org.fix:right:1.0","org.fix:bridge:1.0","org.fix:leaf:1.0"]
        }]),
        "{report}"
    );
    scpk(ws.path(), cache.path()).args(["install", "--lock-graphs"]).assert().success();
    let out_graph = scpk(ws.path(), cache.path()).args(["deps", "--locked", "--json"]).assert().success();
    let inventory: Value = serde_json::from_slice(&out_graph.get_output().stdout).unwrap();
    for graph in inventory["resolution"]["graphs"].as_array().unwrap() {
        let mut counts: Vec<_> = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["artifact"] == "org.fix:bridge:1.0")
            .map(|n| n["children"].as_array().unwrap().len())
            .collect();
        counts.sort();
        assert_eq!(counts, [0, 1]);
    }
    let offline = scpk(ws.path(), cache.path()).args(["--json", "why", "--offline", "org.fix:leaf"]).assert().success();
    assert_eq!(offline.get_output().stdout, out.get_output().stdout);
}

/// `scpk ide metals-v2` fetches missing sources jars through the resolver: base publishes one,
/// the others don't, which is no error (sources are optional).
#[test]
fn sources_jars_are_fetched_by_the_resolver() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let out = scpk(ws.path(), cache.path()).args(["ide", "metals-v2"]).assert().success();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    // A module the repository has no sources jar for is remembered quietly, not retried.
    assert!(!err.contains("could not fetch"), "{err}");
    let no_sources = fs::read_to_string(ws.path().join(".scpk/ide/no-sources")).unwrap();
    assert!(no_sources.lines().any(|l| l == "org.fix:app:1.0"), "{no_sources}");
    assert!(!no_sources.contains("org.fix:base"), "{no_sources}");
    let mbt: Value = serde_json::from_str(&fs::read_to_string(ws.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let module = |suffix: &str| -> Value {
        mbt["dependencyModules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["jar"].as_str().is_some_and(|j| j.ends_with(suffix)))
            .cloned()
            .unwrap_or_else(|| panic!("no module with a jar ending {suffix}: {mbt:#}"))
    };
    let sources = module("base-1.0.jar")["sources"].as_str().unwrap_or_default().to_string();
    assert!(sources.ends_with("base-1.0-sources.jar"), "{mbt:#}");
    assert!(module("app-1.0.jar").get("sources").is_none(), "app publishes none: {mbt:#}");
    let paths: Vec<String> = server.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    assert!(paths.iter().any(|p| p.ends_with("base-1.0-sources.jar")), "{paths:?}");
}

/// A new lock gets the standard system set (default set 1). A lock whose header came from an older
/// default set (version 0) keeps it through the install before other commands and through a frozen
/// one, until an explicit `scpk install` moves it, once, with a note (design §5.2.1).
#[test]
fn the_standard_set_is_the_default_and_an_explicit_install_moves_old_locks() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    // Only `b`: no system-specific entries, so any host may use a one-system lock.
    fs::remove_dir_all(ws.path().join("modules/a")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let default = || scpk(ws.path(), cache.path());
    let header = || {
        let l = lock(ws.path());
        let systems: Vec<String> =
            l["systems"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
        (systems, l["defaultSystems"].as_u64())
    };
    let standard: Vec<String> = scpk_model::system::DEFAULT_SYSTEMS.iter().map(|s| s.to_string()).collect();
    let install = |args: &[&str]| -> Value {
        let out = default().args(["--json", "install"]).args(args).assert().success().get_output().stdout.clone();
        serde_json::from_slice(&out).unwrap()
    };
    let summary = install(&[]);
    assert_eq!(header(), (standard.clone(), Some(1)), "{summary}");

    // A lock from an older default system set (version 0).
    let path = ws.path().join("scpk-lock.yaml");
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l["systems"] = serde_yaml_ng::to_value(["linux-x86_64"]).unwrap();
    l["defaultSystems"] = 0.into();
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    let zero = (vec!["linux-x86_64".to_string()], Some(0));
    // The install before another command re-locks for the header's set, and keeps it.
    default().args(["classpath", "b"]).assert().success();
    assert_eq!(header(), zero);
    // So does a frozen install.
    let summary = install(&["--frozen"]);
    assert_eq!(header(), zero, "{summary}");
    // An explicit install moves it to the standard set, and says so, once.
    let summary = install(&[]);
    assert_eq!(header(), (standard, Some(1)), "{summary}");
    assert_eq!(summary["relocked"], serde_json::json!(["b@jvm"]), "{summary}");
    let notes = summary["notes"].to_string();
    assert!(notes.contains("moved the lock from default system set 0 (linux-x86_64) to set 1"), "{summary}");
    let summary = install(&[]);
    assert_eq!(summary["relocked"], serde_json::json!([]), "{summary}");
    assert!(!summary["notes"].to_string().contains("moved the lock"), "{summary}");
}

/// The in-process resolver and fetcher ignore ambient `rustier` / Coursier / proxy environment
/// variables when explicit settings (`proxy: {}`, workspace repositories) are in effect.
#[test]
fn a_hostile_environment_does_not_reach_the_resolver() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(
        ws.path(),
        &server,
        &format!("  systems: [linux-x86_64, macos-aarch64, {}]\n", scpk_model::system::own()),
    );
    let cache = tempfile::tempdir().unwrap();
    let mirrors = ws.path().join("mirrors.properties");
    fs::write(&mirrors, format!("m.from={}\nm.to=https://127.0.0.1:1/nowhere\n", server.url("/maven"))).unwrap();
    let config_dir = ws.path().join("coursier-cfg");
    fs::create_dir_all(&config_dir).unwrap();
    fs::copy(&mirrors, config_dir.join("mirror.properties")).unwrap();
    fs::write(config_dir.join("credentials.properties"), "127.0.0.1.user=bad\n127.0.0.1.password=pass\n").unwrap();
    // Explicit empty proxy overrides HTTP_PROXY/HTTPS_PROXY so ambient dead proxies cannot interfere.
    fs::write(ws.path().join(".user-config.yaml"), "proxy: {}\n").unwrap();
    scpk(ws.path(), cache.path())
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("NO_PROXY", "")
        .env("COURSIER_MODE", "offline")
        .env("COURSIER_REPOSITORIES", "https://127.0.0.1:1/x")
        .env("COURSIER_MIRRORS", &mirrors)
        .env("COURSIER_EXTRA_MIRRORS", &mirrors)
        .env("COURSIER_CONFIG_DIR", &config_dir)
        .env("COURSIER_CREDENTIALS", "127.0.0.1 bad:pass")
        .env("COURSIER_TTL", "0s")
        .env("COURSIER_CHECKSUMS", "SHA-512")
        .env("COURSIER_CACHE_SERVER", "https://127.0.0.1:1/")
        .env("COURSIER_JDK_VERSION", "8")
        .env("JAVA_VERSION", "8")
        .arg("install")
        .assert()
        .success();
    assert_eq!(lock(ws.path())["artifacts"]["org.fix:app:1.0"]["repo"], "local");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Issue #65: `why --system S` restores no JARs, so offline graph queries work when only POMs
/// are cached and S's JARs are absent.
#[test]
fn why_system_works_offline_without_cached_jars() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, FOUR);
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    // Delete every `.jar` from the cache (keeping only cached POMs) and shut down the server.
    let mut removed_jars = 0usize;
    for file in walk(cache.path()) {
        if file.extension().is_some_and(|e| e == "jar") {
            fs::remove_file(&file).unwrap();
            removed_jars += 1;
        }
    }
    assert!(removed_jars > 0, "expected locked jars in cache before deletion");
    drop(server);

    // Offline `why --system windows-x86_64` succeeds without restoring any JARs.
    let out = scpk(ws.path(), cache.path())
        .args(["--json", "why", "winonly", "--system", "windows-x86_64"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        doc["paths"],
        serde_json::json!([{"variant": "a@jvm", "declaredBy": "a@jvm", "chain": ["org.fix:app:1.0", "org.fix:winonly:1.0"]}]),
        "{doc}"
    );
    let remaining_jars: Vec<PathBuf> =
        walk(cache.path()).into_iter().filter(|p| p.extension().is_some_and(|e| e == "jar")).collect();
    assert!(remaining_jars.is_empty(), "why must not restore JARs: {remaining_jars:?}");
}

/// Issue #65: `why` prints evictions (`requested <req>, got <got>`) and reports truncated chains
/// past `MAX_CHAINS` in both text and `--json`.
#[test]
fn why_shows_evictions_and_truncated_chains() {
    let mut r = Repo::default();
    r.module("org.fix:base:0.1", &[], &[], &[])
        .module("org.fix:base:1.0", &[], &[], &[])
        .module("org.fix:old:1.0", &["org.fix:base:0.1"], &[], &[])
        .module("org.fix:new:1.0", &["org.fix:base:1.0"], &[], &[])
        .module("org.fix:shared:1.0", &[], &[], &[]);
    let mut wide_deps = String::new();
    for i in 0..55 {
        let coord = format!("org.fix:r{i:02}:1.0");
        r.module(&coord, &["org.fix:shared:1.0"], &[], &[]);
        wide_deps.push_str(&format!("  org.fix:r{i:02}: '1.0'\n"));
    }
    let server = Server::maven(r.files, None);
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\ndependencies:\n  org.fix:base: '0.1'\n  org.fix:old: '1.0'\n  org.fix:new: '1.0'\n{wide_deps}",
            server.url("/maven")
        ),
    )
    .unwrap();
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());

    // Evictions (direct root + transitive): text and JSON.
    let text = String::from_utf8(
        scpk(ws.path(), cache.path())
            .args(["why", "org.fix:base", "--system", "linux-x86_64"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(
        text.contains("app@jvm: org.fix:base:1.0 (requested 0.1, got 1.0)\n"),
        "expected direct-root eviction in text output:\n{text}"
    );
    assert!(
        text.contains("org.fix:old:1.0 → org.fix:base:1.0 (requested 0.1, got 1.0)"),
        "expected transitive eviction in text output:\n{text}"
    );
    assert!(text.contains("org.fix:new:1.0 → org.fix:base:1.0\n"), "non-evicted edge must stay plain:\n{text}");
    let json_ev: Value = serde_json::from_slice(
        &scpk(ws.path(), cache.path())
            .args(["--json", "why", "org.fix:base", "--system", "linux-x86_64"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    let paths = json_ev["paths"].as_array().unwrap();
    let direct_path = paths.iter().find(|p| p["chain"] == serde_json::json!(["org.fix:base:1.0"])).unwrap();
    assert_eq!(
        direct_path["evictions"],
        serde_json::json!([{"from": "app@jvm", "to": "org.fix:base", "requested": "0.1", "resolved": "1.0"}]),
        "{direct_path}"
    );
    let old_path = paths.iter().find(|p| p["chain"][0] == "org.fix:old:1.0").unwrap();
    assert_eq!(
        old_path["evictions"],
        serde_json::json!([{"from": "org.fix:old", "to": "org.fix:base", "requested": "0.1", "resolved": "1.0"}]),
        "{old_path}"
    );
    let new_path = paths.iter().find(|p| p["chain"][0] == "org.fix:new:1.0").unwrap();
    assert!(new_path.get("evictions").is_none(), "{new_path}");

    // Truncated chains: 55 roots -> 50 shown, 5 omitted.
    let trunc_text = String::from_utf8(
        scpk(ws.path(), cache.path())
            .args(["why", "org.fix:shared", "--system", "linux-x86_64"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(trunc_text.contains("5 more chains to org.fix:shared omitted"), "{trunc_text}");
    let trunc_json: Value = serde_json::from_slice(
        &scpk(ws.path(), cache.path())
            .args(["--json", "why", "org.fix:shared", "--system", "linux-x86_64"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(trunc_json["paths"].as_array().unwrap().len(), 50);
    assert_eq!(
        trunc_json["truncated"],
        serde_json::json!([{"variant": "app@jvm", "module": "org.fix:shared", "omitted": 5}]),
        "{trunc_json}"
    );
}

/// Issue #63: re-locking a workspace that declares `netty-transport-native-epoll` with
/// `classifier: linux-x86_64` by hand emits a note naming the dependency and its built-in mapping.
#[test]
fn hand_declared_native_classifier_emits_note_on_relock() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  jdk: 25\nruntimeDependencies:\n  io.netty:netty-transport-native-epoll:\n    version: 4.1.115.Final\n    classifier: linux-x86_64\n",
            server.url("/maven")
        ),
    )
    .unwrap();
    let cache = tempfile::tempdir().unwrap();
    let summary = json_install(ws.path(), cache.path());
    let notes: Vec<&str> = summary["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    assert!(
        notes.iter().any(|n| n.contains("io.netty:netty-transport-native-epoll")
            && n.contains("linux-x86_64")
            && n.contains("linux-aarch64: linux-aarch_64")
            && n.contains("built-in native mapping")),
        "expected hand-declared native classifier hint in notes: {notes:#?}"
    );

    // Removing the hand-declared classifier clears the hint.
    fs::write(
        ws.path().join("scpk.yaml"),
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  jdk: 25\nruntimeDependencies:\n  io.netty:netty-transport-native-epoll: 4.1.115.Final\n",
            server.url("/maven")
        ),
    )
    .unwrap();
    let clean = json_install(ws.path(), cache.path());
    let clean_notes: Vec<&str> = clean["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    assert!(
        !clean_notes.iter().any(|n| n.contains("hand-declared")),
        "unexpected hint after removing classifier: {clean_notes:#?}"
    );
}

/// Issue #62: `groups:` fails at load time with a clear rename error pointing to
/// `exclusiveGroups:` / `alsoServes:`, and `alsoServes:` routes non-exclusively in both
/// directions (Confluent-style vendor repo alongside public).
#[test]
fn groups_rename_error_and_also_serves_routing() {
    // 1. Old `groups:` key is a load-time config error (exit code 2) directing to the new keys.
    let bad = tempfile::tempdir().unwrap();
    fs::write(
        bad.path().join("scpk.yaml"),
        "name: app\nscala: none\nrepositories:\n  - {id: acme, url: 'https://acme.example/maven', groups: [com.acme]}\n",
    )
    .unwrap();
    let out = scpk(bad.path(), tempfile::tempdir().unwrap().path())
        .args(["--json", "ls"])
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["error"]["kind"], "config", "{doc}");
    let msg = doc["error"]["diagnostics"][0]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("exclusiveGroups") && msg.contains("alsoServes"),
        "rename error should name both new keys: {doc}"
    );

    // 2. Confluent-style `alsoServes:` alongside `exclusiveGroups:` and unrestricted `public`.
    let mut pub_repo = Repo::default();
    pub_repo.module("org.fix:base:1.0", &[], &[], &[]).module("org.apache.kafka:kafka-clients:3.7.0", &[], &[], &[]);
    let public = Server::maven(pub_repo.files, None);

    let mut vendor_repo = Repo::default();
    vendor_repo.module("org.apache.kafka:kafka-clients:3.7.0-ccs", &[], &[], &[]).module(
        "io.confluent:kafka-avro:7.7.0",
        &["org.apache.kafka:kafka-clients:3.7.0-ccs", "org.fix:base:1.0"],
        &[],
        &[],
    );
    let vendor = Server::maven(vendor_repo.files, None);

    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk-workspace.yaml"),
        format!(
            "modules: ['modules/*']\nrepositories:\n  - {{id: public, url: '{}'}}\n  - {{id: vendor, url: '{}', exclusiveGroups: [io.confluent], alsoServes: [org.apache.kafka]}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\n",
            public.url("/maven"),
            vendor.url("/maven"),
        ),
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/confluent")).unwrap();
    fs::write(
        ws.path().join("modules/confluent/scpk.yaml"),
        "scala: none\ndependencies:\n  io.confluent:kafka-avro: 7.7.0\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/apache")).unwrap();
    fs::write(
        ws.path().join("modules/apache/scpk.yaml"),
        "scala: none\ndependencies:\n  org.apache.kafka:kafka-clients: 3.7.0\n",
    )
    .unwrap();

    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let l = lock(ws.path());
    assert_eq!(l["artifacts"]["io.confluent:kafka-avro:7.7.0"]["repo"], "vendor");
    assert_eq!(l["artifacts"]["org.apache.kafka:kafka-clients:3.7.0-ccs"]["repo"], "vendor");
    assert_eq!(l["artifacts"]["org.apache.kafka:kafka-clients:3.7.0"]["repo"], "public");
    assert_eq!(l["artifacts"]["org.fix:base:1.0"]["repo"], "public");

    // Both routing directions verified on the HTTP servers:
    let pub_reqs: Vec<String> = public.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    let vendor_reqs: Vec<String> = vendor.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    assert!(!pub_reqs.iter().any(|p| p.contains("io/confluent")), "public saw exclusive io.confluent: {pub_reqs:?}");
    assert!(!vendor_reqs.iter().any(|p| p.contains("org/fix")), "vendor saw unrelated org.fix: {vendor_reqs:?}");

    // Frozen restore into a clean cache works for both repos without leaking groups either way.
    let fresh_cache = tempfile::tempdir().unwrap();
    scpk(ws.path(), fresh_cache.path()).args(["install", "--frozen", "--system", "linux-x86_64"]).assert().success();
    let pub_reqs: Vec<String> = public.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    let vendor_reqs: Vec<String> = vendor.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    assert!(!pub_reqs.iter().any(|p| p.contains("io/confluent")), "restore leaked io.confluent: {pub_reqs:?}");
    assert!(!vendor_reqs.iter().any(|p| p.contains("org/fix")), "restore leaked org.fix: {vendor_reqs:?}");
}

fn resolution_keys(res: &scpk_resolve::resolver::Resolution) -> Vec<String> {
    match res {
        scpk_resolve::resolver::Resolution::Merged(list) => list.iter().map(|(a, _)| a.key.clone()).collect(),
        scpk_resolve::resolver::Resolution::BySystem(m) => m.values().flatten().map(|a| a.key.clone()).collect(),
    }
}

/// Ported from `ServiceSuite`: mapped native JARs answered with 403 are omitted without error,
/// while 401 fails clearly.
#[test]
fn mapped_native_jar_403_omits_while_401_fails() {
    use scpk_model::natives::NativeSpec;
    use scpk_resolve::machine::Machine;
    use scpk_resolve::repo::Repo as ScpkRepo;
    use scpk_resolve::resolver::{ResolveRequest, ResolverContext, RootDependency};
    use std::collections::BTreeMap;

    let mut r = Repo::default();
    r.module("org.fix:nat:1.0", &[], &[], &[]);
    let files = r.files;
    let code = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(403));
    let code_bg = code.clone();
    let server = Server::start(move |req, _| {
        if req.path.ends_with("-linux-x86_64.jar") {
            let status = code_bg.load(std::sync::atomic::Ordering::SeqCst);
            let headers =
                if status == 401 { vec![("WWW-Authenticate".into(), "Basic realm=\"r\"".into())] } else { vec![] };
            return crate::support::Reply::Status(status, headers);
        }
        match files.get(&req.path) {
            Some(body) => crate::support::Reply::Ok(body.clone()),
            None => crate::support::Reply::Status(404, vec![]),
        }
    });

    let repos = [ScpkRepo { id: "local".into(), url: server.url("/maven"), ..ScpkRepo::central() }];
    let machine = Machine::none();
    let req = ResolveRequest {
        roots: vec![RootDependency::new("org.fix:nat", "1.0")],
        natives: vec![NativeSpec {
            module: "org.fix:nat".into(),
            versions: None,
            natives: BTreeMap::from([("linux-x86_64".into(), "linux-x86_64".into())]),
            written: false,
        }],
        ..Default::default()
    };

    // 403 on the mapped native classifier omits it cleanly.
    let cache1 = tempfile::tempdir().unwrap();
    let res =
        ResolverContext::new(&machine, &repos, cache1.path()).resolve(&[&req], &["linux-x86_64".into()], "25").unwrap();
    let arts = resolution_keys(&res.into_iter().next().unwrap().unwrap());
    assert_eq!(arts, ["org.fix:nat:1.0"]);

    // 401 on the mapped native classifier fails the resolution.
    code.store(401, std::sync::atomic::Ordering::SeqCst);
    let cache2 = tempfile::tempdir().unwrap();
    let res401 =
        ResolverContext::new(&machine, &repos, cache2.path()).resolve(&[&req], &["linux-x86_64".into()], "25").unwrap();
    let err = res401.into_iter().next().unwrap().unwrap_err();
    assert!(err.contains("unauthorized") || err.contains("401"), "{err}");
}

/// Ported from `ServiceSuite`: multiple `NativeSpec` rows for one module pick the first row whose
/// version interval matches the resolved version.
#[test]
fn multiple_native_rows_pick_first_matching_interval() {
    use scpk_model::natives::NativeSpec;
    use scpk_resolve::machine::Machine;
    use scpk_resolve::repo::Repo as ScpkRepo;
    use scpk_resolve::resolver::{ResolveRequest, ResolverContext, RootDependency};
    use std::collections::BTreeMap;

    let mut r = Repo::default();
    r.module("org.fix:nat:2.0", &[], &[], &["v1", "v2"]);
    let server = Server::maven(r.files, None);
    let repos = [ScpkRepo { id: "local".into(), url: server.url("/maven"), ..ScpkRepo::central() }];
    let machine = Machine::none();
    let req = ResolveRequest {
        roots: vec![RootDependency::new("org.fix:nat", "2.0")],
        natives: vec![
            NativeSpec {
                module: "org.fix:nat".into(),
                versions: Some("[1.0,2.0)".into()),
                natives: BTreeMap::from([("linux-x86_64".into(), "v1".into())]),
                written: false,
            },
            NativeSpec {
                module: "org.fix:nat".into(),
                versions: Some("[2.0,)".into()),
                natives: BTreeMap::from([("linux-x86_64".into(), "v2".into())]),
                written: false,
            },
        ],
        ..Default::default()
    };
    let cache = tempfile::tempdir().unwrap();
    let res =
        ResolverContext::new(&machine, &repos, cache.path()).resolve(&[&req], &["linux-x86_64".into()], "25").unwrap();
    let arts = resolution_keys(&res.into_iter().next().unwrap().unwrap());
    assert_eq!(arts, ["org.fix:nat:2.0", "org.fix:nat:2.0:v2"]);
}

/// Ported from `ServiceSuite`: `list_versions` returns empty on 404, fails on 401/403, re-fetches
/// changed metadata with `refresh = true`, and routes `exclusiveGroups` both ways.
#[test]
fn list_versions_handles_404_401_403_refresh_and_group_routing() {
    use scpk_resolve::machine::Machine;
    use scpk_resolve::repo::Repo as ScpkRepo;
    use scpk_resolve::resolver::ResolverContext;
    use std::sync::{Arc, Mutex};

    let meta_xml = |versions: &[&str]| -> Vec<u8> {
        let vs: String = versions.iter().map(|v| format!("<version>{v}</version>")).collect();
        format!(
            "<?xml version=\"1.0\"?><metadata><groupId>org.fix</groupId><artifactId>lib</artifactId><versioning><versions>{vs}</versions></versioning></metadata>"
        )
        .into_bytes()
    };

    let body = Arc::new(Mutex::new(meta_xml(&["1.0.0"])));
    let body_bg = body.clone();
    let auth_status = Arc::new(std::sync::atomic::AtomicU16::new(200));
    let auth_bg = auth_status.clone();
    let main_server = Server::start(move |req, _| {
        if req.path == "/maven/org/fix/lib/maven-metadata.xml" {
            let st = auth_bg.load(std::sync::atomic::Ordering::SeqCst);
            if st == 200 {
                return crate::support::Reply::Ok(body_bg.lock().unwrap().clone());
            }
            return crate::support::Reply::Status(st, vec![]);
        }
        crate::support::Reply::Status(404, vec![])
    });
    let blocked_server = Server::start(|_, _| crate::support::Reply::Status(500, vec![]));

    let repos = [
        ScpkRepo {
            id: "main".into(),
            url: main_server.url("/maven"),
            exclusive_groups: vec!["org.fix".into()],
            ..ScpkRepo::central()
        },
        ScpkRepo {
            id: "other".into(),
            url: blocked_server.url("/maven"),
            exclusive_groups: vec!["org.other".into()],
            ..ScpkRepo::central()
        },
    ];
    let machine = Machine::none();
    let cache = tempfile::tempdir().unwrap();

    let resolver = ResolverContext::new(&machine, &repos, cache.path());
    // Missing module (404) -> Ok(empty), and `other` is never asked for `org.fix`.
    assert!(resolver.list_versions("org.fix:missing").unwrap().is_empty());
    assert!(blocked_server.requests.lock().unwrap().is_empty());

    // Refresh updates versions even immediately after reading.
    assert_eq!(resolver.list_versions("org.fix:lib").unwrap(), ["1.0.0"]);
    *body.lock().unwrap() = meta_xml(&["1.1.0", "1.0.0", "1.1.0"]);
    assert_eq!(resolver.list_versions_with_refresh("org.fix:lib", true).unwrap(), ["1.0.0", "1.1.0"]);

    // 401 and 403 on metadata fail clearly.
    for st in [401, 403] {
        auth_status.store(st, std::sync::atomic::Ordering::SeqCst);
        let err = resolver.list_versions_with_refresh("org.fix:lib", true).unwrap_err().to_string();
        assert!(err.contains(&format!("HTTP {st}")), "{st}: {err}");
    }
}

/// Ported from `ServiceSuite`: concurrent requests in one batch resolve identically to isolated calls.
#[test]
fn concurrent_requests_match_isolated_results() {
    use scpk_model::natives::NativeSpec;
    use scpk_resolve::machine::Machine;
    use scpk_resolve::repo::Repo as ScpkRepo;
    use scpk_resolve::resolver::{ResolveRequest, ResolverContext, RootDependency};
    use std::collections::BTreeMap;

    let server = fixture();
    let repos = [ScpkRepo { id: "local".into(), url: server.url("/maven"), ..ScpkRepo::central() }];
    let machine = Machine::none();
    let nat_spec = NativeSpec {
        module: "org.fix:nat".into(),
        versions: None,
        natives: BTreeMap::from([
            ("linux-x86_64".into(), "linux-x86_64".into()),
            ("macos-aarch64".into(), "osx-aarch_64".into()),
        ]),
        written: false,
    };
    let req_app = ResolveRequest {
        roots: vec![RootDependency::new("org.fix:app", "1.0")],
        natives: vec![nat_spec],
        ..Default::default()
    };
    let req_hello =
        ResolveRequest { roots: vec![RootDependency::new("com.example:hello", "1.0")], ..Default::default() };
    let systems = vec!["linux-x86_64".into(), "macos-aarch64".into(), "windows-x86_64".into()];

    let cache_batch = tempfile::tempdir().unwrap();
    let batch = ResolverContext::new(&machine, &repos, cache_batch.path())
        .resolve(&[&req_app, &req_hello], &systems, "25")
        .unwrap();

    let cache_solo = tempfile::tempdir().unwrap();
    let solo_app =
        ResolverContext::new(&machine, &repos, cache_solo.path()).resolve(&[&req_app], &systems, "25").unwrap();
    let solo_hello =
        ResolverContext::new(&machine, &repos, cache_solo.path()).resolve(&[&req_hello], &systems, "25").unwrap();

    assert_eq!(resolution_keys(batch[0].as_ref().unwrap()), resolution_keys(solo_app[0].as_ref().unwrap()));
    assert_eq!(resolution_keys(batch[1].as_ref().unwrap()), resolution_keys(solo_hello[0].as_ref().unwrap()));
}
