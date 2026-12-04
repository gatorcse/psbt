//! The resolver sidecar (design §5.2.1) against local fixture repositories. These need its
//! jars built in this checkout (`sbt resolver/stage` in worker/) and a JDK; they are skipped with
//! a message otherwise.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

use crate::support::{Server, skip};

fn stage() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../worker/target/out/jvm/resolver-stage");
    if dir.join("classpath.txt").is_file() {
        Some(dir)
    } else {
        skip("the resolver's jars are not built (run `sbt resolver/stage` in worker/)");
        None
    }
}

/// `scpm` with the sidecar, no boot entries (the fixture repositories can't serve them), an
/// empty user config and a private cache home.
fn scpm(dir: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    let config = dir.join(".user-config.yaml");
    if !config.exists() {
        fs::write(&config, "").unwrap();
    }
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env("SCPM_CONFIG", &config)
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS")
        .env_remove("SCPM_RESOLVER_CLASSPATH");
    cmd
}

fn json_install(dir: &Path, cache: &Path) -> Value {
    let out = scpm(dir, cache).args(["--json", "install"]).assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn lock(dir: &Path) -> Value {
    serde_yaml_ng::from_str(&fs::read_to_string(dir.join("scpm-lock.yaml")).unwrap()).unwrap()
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

/// A mapped native jar the repository doesn't serve: a warning under scpm's own mapping (its
/// table follows Maven Central, so a proxy or mirror is missing it), an error under one the
/// user wrote (most likely a typo in the classifier).
#[test]
fn a_mapped_native_jar_the_repository_lacks() {
    if stage().is_none() {
        return;
    }
    // Built-in row: epoll 4.1.115 maps linux-aarch64 to `linux-aarch_64`, which isn't served.
    let server = fixture_with(&["linux-x86_64"]);
    let ws = tempfile::tempdir().unwrap();
    // The host's own system too, so the restore after the re-lock has its projection.
    workspace(ws.path(), &server, &format!("  systems: [linux-aarch64, linux-x86_64, {}]\n", scpm::system::own()));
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
        let out = scpm(ws.path(), cache.path())
            .env_remove("SCPM_JAVA")
            .env("SCPM_JAVA_HOME", &arm)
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
    let out = scpm(ws.path(), cache.path()).arg("install").assert().code(1);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        err.contains("org.fix:nat:1.0: the repository has no native jar for linux-x86_64 (`linux-x86-64`)"),
        "{err}"
    );
    assert!(!ws.path().join("scpm-lock.yaml").exists());
}

/// Java modules `a` (app, and the epoll transport) and `b` (hello only).
fn workspace(dir: &Path, server: &Server, lock_settings: &str) {
    fs::write(
        dir.join("scpm-workspace.yaml"),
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
        fs::write(dir.join("modules").join(name).join("scpm.yaml"), format!("scala: none\ndependencies:\n{deps}"))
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
    if stage().is_none() {
        return;
    }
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
    assert_eq!(a["fullContext"], true);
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
    scpm(ws.path(), empty.path())
        .env_remove("SCPM_JAVA")
        .env("SCPM_JAVA_HOME", &linux)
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
    // And it never starts the sidecar: an unusable resolver classpath doesn't matter.
    scpm(ws.path(), empty.path())
        .env_remove("SCPM_JAVA")
        .env("SCPM_JAVA_HOME", &linux)
        .env("SCPM_RESOLVER_CLASSPATH", "/nonexistent/resolver.jar")
        .args(["install", "--frozen"])
        .assert()
        .success();

    // Unchanged, the lock is fresh.
    let again = json_install(ws.path(), cache.path());
    assert_eq!(again["relocked"], serde_json::json!([]), "{again}");
    assert_eq!(again["lockfileWritten"], false);
}

#[test]
fn mapping_table_changes_relock_only_affected_variants() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, &format!("  systems: [linux-x86_64, macos-aarch64, {}]\n", scpm::system::own()));
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let path = ws.path().join("scpm-lock.yaml");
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
        ws.path().join("modules/b/scpm.yaml"),
        "scala: none\ndependencies:\n  com.example:hello: {version: '1.0', transitive: false}\n",
    )
    .unwrap();
    let out = scpm(ws.path(), cache.path()).arg("install").assert().code(1);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("native mapping table 99") && err.contains("upgrade scpm"), "{err}");
    // A frozen run only notes the difference.
    edit_header(1);
    let out = scpm(ws.path(), cache.path()).args(["install"]).assert().success();
    let _ = out;
    edit_header(7);
    let out = scpm(ws.path(), cache.path()).args(["--json", "install", "--frozen"]).assert().success();
    let summary: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert!(summary["notes"].to_string().contains("mapping table 7, this scpm has 1"), "{summary}");
}

#[test]
fn relocks_only_unmarked_variants() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    // Strip `fullContext` and `nativeMappings` to simulate a pre-sidecar lock: both re-lock.
    let path = ws.path().join("scpm-lock.yaml");
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l.as_mapping_mut().unwrap().remove("nativeMappings");
    l.as_mapping_mut().unwrap().remove("bootFullContext");
    for v in l["variants"].as_mapping_mut().unwrap().values_mut() {
        v.as_mapping_mut().unwrap().remove("fullContext");
    }
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    let summary = json_install(ws.path(), cache.path());
    assert_eq!(summary["relocked"], serde_json::json!(["a@jvm", "b@jvm"]), "{summary}");
    // Unmark `a` after both were marked: only `a` re-locks.
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l["variants"]["a@jvm"].as_mapping_mut().unwrap().remove("fullContext");
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    let summary = json_install(ws.path(), cache.path());
    assert_eq!(summary["relocked"], serde_json::json!(["a@jvm"]), "{summary}");
    assert_eq!(lock(ws.path())["variants"]["a@jvm"]["fullContext"], true);
}

/// `why` explains any system's classpath from the sidecar's `graph` (design §5.2.1): the
/// Windows-only dependency is explained on Windows and absent elsewhere.
#[test]
fn why_explains_any_system_from_the_sidecars_graph() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, FOUR);
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let why = |args: &[&str]| -> Value {
        let out = scpm(ws.path(), cache.path()).args(["--json", "why"]).args(args).assert().success();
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

/// `scpm ide metals` fetches missing sources jars through the sidecar: base publishes one, the
/// others don't, which is no error (sources are optional).
#[test]
fn sources_jars_come_through_the_sidecar() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let out = scpm(ws.path(), cache.path()).args(["ide", "metals"]).assert().success();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    // A module the repository has no sources jar for is remembered quietly, not retried.
    assert!(!err.contains("could not fetch"), "{err}");
    let no_sources = fs::read_to_string(ws.path().join(".scpm/ide/no-sources")).unwrap();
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

/// The resolver sidecar is the default, and a new lock gets the standard system set (default set
/// 2). A lock whose header came from default set 1 keeps it through the install before other
/// commands and through a frozen one, until an explicit `scpm install` moves it, once, with a
/// note (design §5.2.1, "As implemented (M2)").
#[test]
fn the_standard_set_is_the_default_and_an_explicit_install_moves_old_locks() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    // Only `b`: no system-specific entries, so any host may use a one-system lock.
    fs::remove_dir_all(ws.path().join("modules/a")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let default = || scpm(ws.path(), cache.path());
    let header = || {
        let l = lock(ws.path());
        let systems: Vec<String> =
            l["systems"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
        (systems, l["defaultSystems"].as_u64())
    };
    let standard: Vec<String> = scpm::system::DEFAULT_SYSTEMS.iter().map(|s| s.to_string()).collect();
    let install = |args: &[&str]| -> Value {
        let out = default().args(["--json", "install"]).args(args).assert().success().get_output().stdout.clone();
        serde_json::from_slice(&out).unwrap()
    };
    let summary = install(&[]);
    assert_eq!(header(), (standard.clone(), Some(2)), "{summary}");
    assert_eq!(lock(ws.path())["variants"]["b@jvm"]["fullContext"], true, "written by the sidecar");

    // A lock from default set 1, as an M1 binary wrote it.
    let path = ws.path().join("scpm-lock.yaml");
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l["systems"] = serde_yaml_ng::to_value(["linux-x86_64"]).unwrap();
    l["defaultSystems"] = 1.into();
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    let one = (vec!["linux-x86_64".to_string()], Some(1));
    // The install before another command re-locks for the header's set, and keeps it.
    default().args(["classpath", "b"]).assert().success();
    assert_eq!(header(), one);
    // So does a frozen install.
    let summary = install(&["--frozen"]);
    assert_eq!(header(), one, "{summary}");
    // An explicit install moves it to the standard set, and says so, once.
    let summary = install(&[]);
    assert_eq!(header(), (standard, Some(2)), "{summary}");
    assert_eq!(summary["relocked"], serde_json::json!(["b@jvm"]), "{summary}");
    let notes = summary["notes"].to_string();
    assert!(notes.contains("moved the lock from default system set 1 (linux-x86_64) to set 2"), "{summary}");
    let summary = install(&[]);
    assert_eq!(summary["relocked"], serde_json::json!([]), "{summary}");
    assert!(!summary["notes"].to_string().contains("moved the lock"), "{summary}");
}

/// An unmarked default-set-1 lock (written without `fullContext` by a pre-sidecar binary) is
/// re-locked whole anyway, so the first install that does it, even the one before another
/// command, also moves it to the standard set, with a warning: one re-lock, not two.
#[test]
fn an_unmarked_default_set_1_lock_moves_to_the_standard_set_in_one_relock() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    fs::remove_dir_all(ws.path().join("modules/a")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    json_install(ws.path(), cache.path());
    let path = ws.path().join("scpm-lock.yaml");
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l["systems"] = serde_yaml_ng::to_value(["linux-x86_64"]).unwrap();
    l["defaultSystems"] = 1.into();
    l.as_mapping_mut().unwrap().remove("nativeMappings");
    l.as_mapping_mut().unwrap().remove("bootFullContext");
    l["variants"]["b@jvm"].as_mapping_mut().unwrap().remove("fullContext");
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    // The install before `classpath`: one re-lock, for the standard set.
    let out = scpm(ws.path(), cache.path()).args(["classpath", "b"]).assert().success();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("warning: moved the lock from default system set 1 (linux-x86_64) to set 2"), "{err}");
    let l = lock(ws.path());
    assert_eq!(l["defaultSystems"].as_u64(), Some(2));
    assert_eq!(l["systems"].as_array().unwrap().len(), scpm::system::DEFAULT_SYSTEMS.len());
    assert_eq!(l["variants"]["b@jvm"]["fullContext"], true);
    // Nothing is left for an explicit install to do.
    let out = scpm(ws.path(), cache.path()).args(["--json", "install"]).assert().success();
    let summary: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(summary["relocked"], serde_json::json!([]), "{summary}");
}

/// The sidecar starts with a cleared environment (design §5.2.1): JVM option variables and
/// coursier's own variables never reach it, so this resolves exactly as without them.
#[test]
fn a_hostile_environment_does_not_reach_the_sidecar() {
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, &format!("  systems: [linux-x86_64, macos-aarch64, {}]\n", scpm::system::own()));
    let cache = tempfile::tempdir().unwrap();
    let mirrors = ws.path().join("mirrors.properties");
    fs::write(&mirrors, format!("m.from={}\nm.to=https://127.0.0.1:1/nowhere\n", server.url("/maven"))).unwrap();
    scpm(ws.path(), cache.path())
        .env("JAVA_TOOL_OPTIONS", "-Dcoursier.mode=offline -Dhttp.proxyHost=127.0.0.1 -Dhttp.proxyPort=1")
        .env("_JAVA_OPTIONS", "-Dcoursier.repositories=https://127.0.0.1:1/x")
        .env("JDK_JAVA_OPTIONS", "-Djava.net.useSystemProxies=true")
        .env("COURSIER_MODE", "offline")
        .env("COURSIER_REPOSITORIES", "https://127.0.0.1:1/x")
        .env("COURSIER_MIRRORS", &mirrors)
        .env("COURSIER_CACHE_SERVER", "https://127.0.0.1:1/")
        .arg("install")
        .assert()
        .success();
    assert_eq!(lock(ws.path())["artifacts"]["org.fix:app:1.0"]["repo"], "local");
}

/// The resolver's third-party Maven dependencies: restored into the Coursier cache through
/// configured repositories/mirrors/credentials, checked against their sha256, reused across
/// repository paths in the Coursier cache, repaired on `scpm install --verify`, and overridden
/// by `SCPM_RESOLVER_CLASSPATH` with its notice.
// `SCPM_TEST_HELPER_LIST` is read in debug builds only.
#[cfg(debug_assertions)]
#[test]
fn the_resolvers_jars_come_from_the_pinned_list() {
    let Some(stage) = stage() else { return };
    let names: Vec<String> = fs::read_to_string(stage.join("classpath.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let built_in = scpm::helpers::HelperList::parse(scpm::helpers::HELPER_LIST).unwrap();
    // Map each third-party staged jar (all except scpm-resolver itself) to its Maven coordinate.
    let mut files = HashMap::new();
    let mut list = String::new();
    let mut dep_paths = Vec::new();
    for dep in &built_in.deps {
        let mpath = scpm::cache::maven_path(&dep.coord).unwrap();
        let jar_name = mpath.rsplit('/').next().unwrap();
        let bytes = fs::read(stage.join(jar_name)).unwrap();
        let sha = scpm::fetch::hex(&sha2_digest(&bytes));
        list.push_str(&format!("{sha} {} {}\n", bytes.len(), dep.coord));
        files.insert(format!("/maven/{mpath}"), bytes);
        dep_paths.push(mpath);
    }
    let jars = Server::maven(files.clone(), None);
    let fixture = fixture();
    let ws = tempfile::tempdir().unwrap();
    // Workspace uses `central`, redirected via user-config `mirrors:` to our local Maven server.
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        "modules: ['modules/*']\nrepositories:\n  - central\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:app: '1.0'\n").unwrap();
    // Also mirror central for the fixture's own artifacts? No, use a second repository for the fixture
    // and mirror `central` for the resolver's third-party Maven deps!
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!(
            "modules: ['modules/*']\nrepositories:\n  - {{id: fix, url: '{}', exclusiveGroups: [org.fix]}}\n  - central\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\n",
            fixture.url("/maven")
        ),
    )
    .unwrap();
    fs::write(ws.path().join("list.txt"), &list).unwrap();
    let origin = jars.url("/");
    let user_config = |mirror: &str| {
        format!(
            "mirrors:\n  - {{url: '{mirror}', mirrorOf: [central], allowInsecureCredentials: true}}\n\
             credentials:\n  - {{url: '{origin}', user: alice, password: s3cret}}\n"
        )
    };
    fs::write(ws.path().join(".user-config.yaml"), user_config(&jars.url("/maven/"))).unwrap();

    let cache = tempfile::tempdir().unwrap();
    let run_install = |cmd: &mut Command| {
        cmd.env("SCPM_TEST_HELPER_LIST", ws.path().join("list.txt")).env("SCPM_TEST_SKIP_BOOT", "1");
    };

    // 1. Fetches all 19 third-party jars from the configured Maven mirror with credentials.
    let mut cmd = scpm(ws.path(), cache.path());
    run_install(&mut cmd);
    cmd.arg("install").assert().success();
    let reqs = jars.requests.lock().unwrap().clone();
    assert_eq!(reqs.iter().filter(|r| r.method == "GET").count(), dep_paths.len(), "{reqs:?}");
    assert!(
        reqs.iter().all(|r| r.authorization.as_deref().is_some_and(|a| a.starts_with("Basic "))),
        "configured mirror credentials apply via standard repo pipeline: {reqs:?}"
    );
    let cached_files = walk(cache.path());
    for mpath in &dep_paths {
        assert!(cached_files.iter().any(|p| p.ends_with(mpath)), "missing {mpath} in Coursier cache");
    }

    // 2. Reuses already-cached jars in the Coursier cache even when the mirror URL changes (zero HTTP hits).
    let unused_mirror = Server::maven(HashMap::new(), None);
    fs::write(ws.path().join(".user-config.yaml"), user_config(&unused_mirror.url("/other/"))).unwrap();
    fs::remove_file(ws.path().join("scpm-lock.yaml")).unwrap();
    let mut cmd = scpm(ws.path(), cache.path());
    run_install(&mut cmd);
    cmd.arg("install").assert().success();
    assert_eq!(
        unused_mirror.requests.lock().unwrap().len(),
        0,
        "pre-cached resolver deps must be reused with zero HTTP hits"
    );

    // 3. On a stale/missing lock, `scpm install --verify` repairs a corrupted resolver jar (even with
    // `(len, mtime)` preserved) BEFORE starting the resolver sidecar.
    fs::write(ws.path().join(".user-config.yaml"), user_config(&jars.url("/maven/"))).unwrap();
    let first_mpath = &dep_paths[0];
    let victim = cached_files.iter().find(|p| p.ends_with(first_mpath)).expect("cached resolver dep").clone();
    let orig_bytes = fs::read(&victim).unwrap();
    let orig_mtime = fs::metadata(&victim).unwrap().modified().unwrap();
    let mut corrupt = orig_bytes.clone();
    corrupt.reverse();
    fs::write(&victim, &corrupt).unwrap();
    fs::OpenOptions::new().write(true).open(&victim).unwrap().set_modified(orig_mtime).unwrap();
    fs::remove_file(ws.path().join("scpm-lock.yaml")).unwrap();
    let mut cmd = scpm(ws.path(), cache.path());
    run_install(&mut cmd);
    cmd.args(["install", "--verify"]).assert().success();
    assert_eq!(fs::read(&victim).unwrap(), orig_bytes, "--verify repairs corrupted resolver jar before startup");
    let reqs_after = jars.requests.lock().unwrap().clone();
    assert_eq!(
        reqs_after.iter().filter(|r| r.method == "GET").count(),
        dep_paths.len() + 1,
        "only the corrupted resolver jar should be fetched again: {reqs_after:?}"
    );

    // 3b. Primary repo 404 -> fallback repo 200 on a cold cache records the fallback's dest
    // path so the resolver sidecar starts cleanly on the first invocation.
    let missing_primary = Server::maven(HashMap::new(), None);
    let fallback_ws = tempfile::tempdir().unwrap();
    fs::write(
        fallback_ws.path().join("scpm-workspace.yaml"),
        format!(
            "modules: ['modules/*']\nrepositories:\n  - {{id: fix, url: '{}', exclusiveGroups: [org.fix]}}\n  - {{id: empty, url: '{}'}}\n  - central\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\n",
            fixture.url("/maven"),
            missing_primary.url("/maven")
        ),
    )
    .unwrap();
    fs::create_dir_all(fallback_ws.path().join("modules/b")).unwrap();
    fs::write(fallback_ws.path().join("modules/b/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:app: '1.0'\n")
        .unwrap();
    fs::write(fallback_ws.path().join(".user-config.yaml"), user_config(&jars.url("/maven/"))).unwrap();
    let fallback_cache = tempfile::tempdir().unwrap();
    let mut cmd = scpm(fallback_ws.path(), fallback_cache.path());
    run_install(&mut cmd);
    cmd.arg("install").assert().success();
    assert!(!missing_primary.requests.lock().unwrap().is_empty(), "primary repo should be tried before fallback");

    // 4. A served jar that doesn't match its pin is refused.
    let mut tampered = files;
    let (first, bytes) = tampered.iter_mut().next().unwrap();
    bytes.reverse();
    let first_suffix = first.trim_start_matches("/maven/").to_string();
    let tampered = Server::maven(tampered, None);
    fs::write(ws.path().join(".user-config.yaml"), user_config(&tampered.url("/maven/"))).unwrap();
    fs::remove_file(ws.path().join("scpm-lock.yaml")).unwrap();
    let fresh_cache = tempfile::tempdir().unwrap();
    let mut cmd = scpm(ws.path(), fresh_cache.path());
    run_install(&mut cmd);
    let out = cmd.arg("install").assert().failure();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("sha256") || err.contains("checksum"), "{err}");
    assert!(!walk(fresh_cache.path()).iter().any(|p| p.ends_with(&first_suffix)), "a mismatching jar is never kept");

    // 5. SCPM_RESOLVER_CLASSPATH replaces the pins, with a notice.
    let cp = std::env::join_paths(names.iter().map(|n| stage.join(n))).unwrap();
    let out = scpm(ws.path(), cache.path()).env("SCPM_RESOLVER_CLASSPATH", cp).arg("install").assert().success();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("SCPM_RESOLVER_CLASSPATH replaces the resolver's jars"), "{err}");
}

/// A stand-in `scpm.resolver.Main` compiled from `body` (Java), on a classpath of its own.
fn fake_resolver(dir: &Path, body: &str) -> Option<PathBuf> {
    let Some(home) = scpm::worker::detected_java_home() else {
        skip("no JDK home to compile a fake resolver with");
        return None;
    };
    let src = dir.join("src/scpm/resolver/Main.java");
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::write(
        &src,
        format!(
            "package scpm.resolver;\nimport java.io.*;\npublic class Main {{ public static void main(String[] a) throws Exception {{ {body} }} }}\n"
        ),
    )
    .unwrap();
    let classes = dir.join("classes");
    let javac = home.join("bin").join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let ok = StdCommand::new(javac).arg("-d").arg(&classes).arg(&src).status().is_ok_and(|s| s.success());
    assert!(ok, "javac failed");
    Some(classes)
}

/// A sidecar that doesn't answer is stopped after its timeout, and the command fails saying
/// so: at start-up (`initialize`), and in a request (`resolve`).
#[test]
fn a_sidecar_that_does_not_answer_is_stopped() {
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    let cache = tempfile::tempdir().unwrap();
    let silent = "Thread.sleep(Long.MAX_VALUE);";
    // Answers `initialize` (id 1), then nothing.
    let init_only = "BufferedReader in = new BufferedReader(new InputStreamReader(System.in)); in.readLine(); \
        System.out.println(\"{\\\"id\\\":1,\\\"result\\\":{\\\"protocolVersion\\\":2,\\\"resolverVersion\\\":\\\"fake\\\",\\\"coursierVersion\\\":\\\"fake\\\",\\\"javaVersion\\\":\\\"25\\\",\\\"pid\\\":1}}\"); System.out.flush(); \
        Thread.sleep(Long.MAX_VALUE);";
    for (name, body, method) in [("silent", silent, "initialize"), ("init-only", init_only, "resolve")] {
        let Some(classes) = fake_resolver(&ws.path().join(name), body) else { return };
        let started = std::time::Instant::now();
        let out = scpm(ws.path(), cache.path())
            .env("SCPM_RESOLVER_CLASSPATH", &classes)
            .env("SCPM_TEST_RESOLVER_TIMEOUT_MS", "1500")
            .arg("install")
            .assert()
            .failure();
        let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(err.contains(&format!("did not answer `{method}`")), "{name}: {err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "{name}: stopped in time");
    }
    // A request bigger than the pipe's buffer, to a process that stopped reading: the write
    // itself blocks, and the deadline (which starts before it) still stops the process.
    let deps: String = (0..600).map(|i| format!("  org.many:artifact-number-{i:04}: '1.0.{i}'\n")).collect();
    fs::write(ws.path().join("modules/b/scpm.yaml"), format!("scala: none\ndependencies:\n{deps}")).unwrap();
    let Some(classes) = fake_resolver(&ws.path().join("deaf"), init_only) else { return };
    let started = std::time::Instant::now();
    let out = scpm(ws.path(), cache.path())
        .env("SCPM_RESOLVER_CLASSPATH", &classes)
        .env("SCPM_TEST_RESOLVER_TIMEOUT_MS", "1500")
        .arg("install")
        .assert()
        .failure();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("did not answer `resolve`"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "stopped in time");

    // A stale protocol-v1 helper is rejected at initialize with a restaging diagnostic.
    let stale_v1 = "BufferedReader in = new BufferedReader(new InputStreamReader(System.in)); in.readLine(); \
        System.out.println(\"{\\\"id\\\":1,\\\"error\\\":{\\\"code\\\":\\\"unsupported_protocol\\\",\\\"message\\\":\\\"the resolver speaks protocol 1, not 2\\\"}}\"); System.out.flush();";
    let Some(classes) = fake_resolver(&ws.path().join("stale-v1"), stale_v1) else { return };
    let out = scpm(ws.path(), cache.path()).env("SCPM_RESOLVER_CLASSPATH", &classes).arg("install").assert().failure();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        err.contains("expected protocol 2") && err.contains("resolver/stage"),
        "expected restaging diagnostic for stale v1 helper: {err}"
    );
}

#[test]
fn leyden_aot_trains_reuses_and_recovers_from_corrupt_cache() {
    if stage().is_none() {
        return;
    }
    let Ok(java) = scpm::worker::java() else {
        skip("no JDK available");
        return;
    };
    if java.major < scpm::aot::MIN_JAVA {
        skip(&format!("JDK {} < {}", java.major, scpm::aot::MIN_JAVA));
        return;
    }

    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    workspace(ws.path(), &server, "  jdk: 25\n");
    let cache = tempfile::tempdir().unwrap();
    let aot_dir = tempfile::tempdir().unwrap();
    let aot_files = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "aot"))
            .collect()
    };

    // Run 1: trains resolver-<key>.aot cleanly with silent stderr/stdout.
    let out = scpm(ws.path(), cache.path())
        .env("SCPM_AOT_DIR", aot_dir.path())
        .env_remove("SCPM_NO_AOT")
        .args(["--json", "install"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(out.stderr.is_empty(), "unexpected stderr during AOT train: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["relocked"], serde_json::json!(["a@jvm", "b@jvm"]));

    let files = aot_files(aot_dir.path());
    assert_eq!(files.len(), 1, "expected one resolver .aot cache: {files:?}");
    let aot_file = files[0].clone();
    assert!(aot_file.file_name().unwrap().to_string_lossy().starts_with("resolver-"));
    assert!(fs::metadata(&aot_file).unwrap().len() > 0);
    let mtime1 = fs::metadata(&aot_file).unwrap().modified().unwrap();

    // Run 2: reuses the existing .aot cache cleanly (same file, unchanged mtime).
    let out = scpm(ws.path(), cache.path())
        .env("SCPM_AOT_DIR", aot_dir.path())
        .env_remove("SCPM_NO_AOT")
        .args(["--json", "why", "org.fix:base"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(out.stderr.is_empty(), "unexpected stderr on warm AOT run: {}", String::from_utf8_lossy(&out.stderr));
    let why: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!why["paths"].as_array().unwrap().is_empty(), "{why:#}");
    assert_eq!(fs::metadata(&aot_file).unwrap().modified().unwrap(), mtime1);

    // Run 3: corrupt .aot cache triggers removal + clean fallback without AOT.
    fs::write(&aot_file, b"corrupt-aot-cache").unwrap();
    let out = scpm(ws.path(), cache.path())
        .env("SCPM_AOT_DIR", aot_dir.path())
        .env_remove("SCPM_NO_AOT")
        .args(["--json", "why", "org.fix:base"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr on corrupt AOT fallback: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let why: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!why["paths"].as_array().unwrap().is_empty(), "{why:#}");
    assert!(!aot_file.exists(), "corrupt AOT cache should have been removed");

    // Run 4: SCPM_NO_AOT=1 skips creating any AOT cache.
    let disabled_dir = tempfile::tempdir().unwrap();
    scpm(ws.path(), cache.path())
        .env("SCPM_AOT_DIR", disabled_dir.path())
        .env("SCPM_NO_AOT", "1")
        .args(["--json", "why", "org.fix:base"])
        .assert()
        .success();
    assert!(aot_files(disabled_dir.path()).is_empty());
}

#[cfg(debug_assertions)]
fn sha2_digest(bytes: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).to_vec()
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
    if stage().is_none() {
        return;
    }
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
    let out = scpm(ws.path(), cache.path())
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
    if stage().is_none() {
        return;
    }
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
        ws.path().join("scpm.yaml"),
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
        scpm(ws.path(), cache.path())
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
        &scpm(ws.path(), cache.path())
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
        scpm(ws.path(), cache.path())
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
        &scpm(ws.path(), cache.path())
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
    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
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
        ws.path().join("scpm.yaml"),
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
        bad.path().join("scpm.yaml"),
        "name: app\nscala: none\nrepositories:\n  - {id: acme, url: 'https://acme.example/maven', groups: [com.acme]}\n",
    )
    .unwrap();
    let out = scpm(bad.path(), tempfile::tempdir().unwrap().path())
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

    if stage().is_none() {
        return;
    }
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
        ws.path().join("scpm-workspace.yaml"),
        format!(
            "modules: ['modules/*']\nrepositories:\n  - {{id: public, url: '{}'}}\n  - {{id: vendor, url: '{}', exclusiveGroups: [io.confluent], alsoServes: [org.apache.kafka]}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\n",
            public.url("/maven"),
            vendor.url("/maven"),
        ),
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/confluent")).unwrap();
    fs::write(
        ws.path().join("modules/confluent/scpm.yaml"),
        "scala: none\ndependencies:\n  io.confluent:kafka-avro: 7.7.0\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/apache")).unwrap();
    fs::write(
        ws.path().join("modules/apache/scpm.yaml"),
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
    scpm(ws.path(), fresh_cache.path()).args(["install", "--frozen", "--system", "linux-x86_64"]).assert().success();
    let pub_reqs: Vec<String> = public.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    let vendor_reqs: Vec<String> = vendor.requests.lock().unwrap().iter().map(|r| r.path.clone()).collect();
    assert!(!pub_reqs.iter().any(|p| p.contains("io/confluent")), "restore leaked io.confluent: {pub_reqs:?}");
    assert!(!vendor_reqs.iter().any(|p| p.contains("org/fix")), "restore leaked org.fix: {vendor_reqs:?}");
}

/// Issue #61: `scpm mcp` starts its resolver sidecar lazily, reuses one PID across installs,
/// recovers if the sidecar crashes, and stops it when stdin closes.
#[cfg(debug_assertions)]
#[test]
fn mcp_reuses_persistent_resolver_sidecar_and_recovers_from_crash() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    #[cfg(unix)]
    use std::time::Duration;

    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let manifest = |dep: &str| {
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\ndependencies:\n  {dep}\n",
            server.url("/maven")
        )
    };
    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:base: '1.0'")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let pid_log = ws.path().join("resolver-pids.log");
    let config = ws.path().join(".user-config.yaml");
    fs::write(&config, "").unwrap();

    // Default idle timeout (10 minutes) so reuse/crash checks never race with idle expiry on slow CI.
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin!("scpm"))
        .args(["-C", ws.path().to_str().unwrap(), "mcp"])
        .env("COURSIER_CACHE", cache.path())
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env("SCPM_CONFIG", &config)
        .env("SCPM_TEST_RESOLVER_PID_LOG", &pid_log)
        .env_remove("SCPM_TEST_RESOLVER_IDLE_MS")
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS")
        .env_remove("SCPM_RESOLVER_CLASSPATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send_and_recv = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    // Initialize MCP; sidecar must NOT be started eagerly (lazy start).
    let init = send_and_recv(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
    }));
    assert!(init.get("result").is_some(), "{init}");
    assert!(!pid_log.exists(), "sidecar must start lazily");

    // 1st install starts the sidecar.
    let r1 = send_and_recv(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "install", "arguments": {}}
    }));
    assert_eq!(r1["result"]["isError"], false, "{r1}");

    // Edit manifest and run 2nd install -> must reuse the SAME sidecar PID.
    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:app: '1.0'")).unwrap();
    let r2 = send_and_recv(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "install", "arguments": {}}
    }));
    assert_eq!(r2["result"]["isError"], false, "{r2}");

    let events =
        || -> Vec<String> { fs::read_to_string(&pid_log).unwrap_or_default().lines().map(String::from).collect() };
    let ev_after_two = events();
    let starts: Vec<&str> = ev_after_two.iter().filter_map(|l| l.strip_prefix("start ")).collect();
    let reuses: Vec<&str> = ev_after_two.iter().filter_map(|l| l.strip_prefix("reuse ")).collect();
    assert_eq!(starts.len(), 1, "expected exactly 1 sidecar start across two installs: {ev_after_two:?}");
    assert!(
        !reuses.is_empty() && reuses.iter().all(|p| *p == starts[0]),
        "expected reuse of {}: {ev_after_two:?}",
        starts[0]
    );
    #[cfg(unix)]
    let mut live_pid = starts[0].to_string();
    #[cfg(not(unix))]
    let live_pid = starts[0].to_string();

    // Crash recovery: killing the sidecar externally causes the next install to restart it.
    #[cfg(unix)]
    {
        let _ = StdCommand::new("kill").args(["-9", &live_pid]).status();
        std::thread::sleep(Duration::from_millis(100));
        fs::write(ws.path().join("scpm.yaml"), manifest("com.example:hello: '1.0'")).unwrap();
        let r3 = send_and_recv(serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "install", "arguments": {}}
        }));
        assert_eq!(r3["result"]["isError"], false, "expected crash recovery: {r3}");
        let ev_after_crash = events();
        let starts2: Vec<&str> = ev_after_crash.iter().filter_map(|l| l.strip_prefix("start ")).collect();
        assert_eq!(starts2.len(), 2, "expected restart after crash: {ev_after_crash:?}");
        assert_ne!(starts2[1], live_pid, "restarted sidecar should have a new PID: {ev_after_crash:?}");
        live_pid = starts2[1].to_string();
    }

    // Closing stdin stops the running sidecar cleanly before MCP exits.
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp server exited with {status}");
    let ev_final = events();
    assert!(
        ev_final.iter().any(|l| l == &format!("stop {live_pid}")),
        "sidecar {live_pid} should be stopped on server exit: {ev_final:?}"
    );
}

/// Issue #61: `scpm mcp`'s persistent resolver sidecar stops after the configured idle timeout
/// and starts a fresh process on the next install.
#[cfg(debug_assertions)]
#[test]
fn mcp_persistent_resolver_sidecar_stops_on_idle_timeout() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    if stage().is_none() {
        return;
    }
    let server = fixture();
    let ws = tempfile::tempdir().unwrap();
    let manifest = |dep: &str| {
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\ndependencies:\n  {dep}\n",
            server.url("/maven")
        )
    };
    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:base: '1.0'")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let pid_log = ws.path().join("idle-pids.log");
    let config = ws.path().join(".user-config.yaml");
    fs::write(&config, "").unwrap();

    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin!("scpm"))
        .args(["-C", ws.path().to_str().unwrap(), "mcp"])
        .env("COURSIER_CACHE", cache.path())
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env("SCPM_CONFIG", &config)
        .env("SCPM_TEST_RESOLVER_IDLE_MS", "500")
        .env("SCPM_TEST_RESOLVER_PID_LOG", &pid_log)
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS")
        .env_remove("SCPM_RESOLVER_CLASSPATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send_and_recv = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let r1 = send_and_recv(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "install", "arguments": {}}
    }));
    assert_eq!(r1["result"]["isError"], false, "{r1}");

    let events =
        || -> Vec<String> { fs::read_to_string(&pid_log).unwrap_or_default().lines().map(String::from).collect() };
    let ev1 = events();
    let pid1 = ev1.iter().filter_map(|l| l.strip_prefix("start ")).next().expect("sidecar start").to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !events().iter().any(|l| l == &format!("idle-stop {pid1}")) {
        assert!(Instant::now() < deadline, "sidecar {pid1} did not stop on idle timeout: {:?}", events());
        std::thread::sleep(Duration::from_millis(50));
    }

    // Install after idle stop starts a fresh sidecar (different PID).
    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:app: '1.0'")).unwrap();
    let r2 = send_and_recv(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "install", "arguments": {}}
    }));
    assert_eq!(r2["result"]["isError"], false, "{r2}");
    let ev2 = events();
    let starts: Vec<&str> = ev2.iter().filter_map(|l| l.strip_prefix("start ")).collect();
    assert_eq!(starts.len(), 2, "expected a new sidecar after idle stop: {ev2:?}");
    assert_ne!(starts[0], starts[1], "expected a fresh PID after idle stop: {ev2:?}");
    let pid2 = starts[1].to_string();

    drop(stdin);
    assert!(child.wait().unwrap().success());
    let ev_final = events();
    assert!(
        ev_final.iter().any(|l| l == &format!("stop {pid2}") || l == &format!("idle-stop {pid2}")),
        "sidecar {pid2} should be stopped on exit or idle: {ev_final:?}"
    );
}

/// Issue #61: `ResolverSlot` restarts the sidecar when a jar on its helper classpath changes.
#[cfg(debug_assertions)]
#[test]
fn resolver_slot_restarts_when_helper_classpath_changes() {
    let Some(stage_dir) = stage() else {
        return;
    };
    let server = fixture();
    let cache = tempfile::tempdir().unwrap();
    // Copy the staged classpath into a private temp directory so we can safely touch a jar's mtime.
    let cp_dir = tempfile::tempdir().unwrap();
    let cp_text = fs::read_to_string(stage_dir.join("classpath.txt")).unwrap();
    let mut copied_jars = Vec::new();
    for entry in cp_text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let src = stage_dir.join(entry);
        let dst = cp_dir.path().join(src.file_name().unwrap());
        fs::copy(&src, &dst).unwrap();
        copied_jars.push(dst);
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp_env = copied_jars.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join(sep);

    let ws = tempfile::tempdir().unwrap();
    let manifest = |dep: &str| {
        format!(
            "name: app\nscala: none\nrepositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\n  jdk: 25\ndependencies:\n  {dep}\n",
            server.url("/maven")
        )
    };
    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:base: '1.0'")).unwrap();
    let pid_log = ws.path().join("cp-pids.log");
    let config = ws.path().join(".user-config.yaml");
    fs::write(&config, "").unwrap();

    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin!("scpm"))
        .args(["-C", ws.path().to_str().unwrap(), "mcp"])
        .env("COURSIER_CACHE", cache.path())
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env("SCPM_CONFIG", &config)
        .env("SCPM_RESOLVER_CLASSPATH", &cp_env)
        .env("SCPM_TEST_RESOLVER_PID_LOG", &pid_log)
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u64, msg: Value| -> Value {
        let mut req = msg;
        req["id"] = id.into();
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let r1 = call(
        1,
        serde_json::json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "install", "arguments": {}}}),
    );
    assert_eq!(r1["result"]["isError"], false, "{r1}");

    // Touch the first jar's mtime (+5s) to simulate a rebuilt helper jar.
    let first_jar = &copied_jars[0];
    let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    fs::OpenOptions::new().write(true).open(first_jar).unwrap().set_modified(bumped).unwrap();

    fs::write(ws.path().join("scpm.yaml"), manifest("org.fix:app: '1.0'")).unwrap();
    let r2 = call(
        2,
        serde_json::json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "install", "arguments": {}}}),
    );
    assert_eq!(r2["result"]["isError"], false, "{r2}");

    drop(stdin);
    assert!(child.wait().unwrap().success());
    #[cfg(debug_assertions)]
    {
        let ev: Vec<String> = fs::read_to_string(&pid_log).unwrap_or_default().lines().map(String::from).collect();
        let starts: Vec<&str> = ev.iter().filter_map(|l| l.strip_prefix("start ")).collect();
        assert_eq!(starts.len(), 2, "changed helper classpath must restart sidecar: {ev:?}");
        assert_ne!(starts[0], starts[1], "{ev:?}");
    }
}
