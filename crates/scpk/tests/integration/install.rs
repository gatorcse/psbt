//! `scpk install` against real Maven Central (and local HTTP servers). Cache interop tests
//! need the coursier CLI (`cs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

use crate::support::{self, HELLO_JAR_PATH, Server, hello_repo_files};
use crate::test_cache;

fn cs_available() -> bool {
    let ok = StdCommand::new("cs").arg("version").output().is_ok_and(|o| o.status.success());
    if !ok {
        support::skip("coursier CLI `cs` not found");
    }
    ok
}

/// A coursier cache shared across worktrees by tests that only need resolution to be fast.
fn shared_cache() -> PathBuf {
    test_cache::coursier_cache()
}

fn copy_fixture(name: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn scpk(dir: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpk").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPK_AOT_DIR", test_cache::aot_dir())
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS");
    // Never the developer's own machine settings: an empty user config.
    cmd.env("SCPK_CONFIG", test_cache::empty_user_config());
    cmd
}

/// `scpk` for tests whose repositories can't serve scpk's own compiler and worker jars: their
/// boot entries are left out of the lock (the hidden `SCPK_TEST_SKIP_BOOT`).
fn scpk_no_boot(dir: &Path, cache: &Path) -> Command {
    let mut cmd = scpk(dir, cache);
    cmd.env("SCPK_TEST_SKIP_BOOT", "1");
    cmd
}

fn lock(dir: &Path) -> Value {
    let text = fs::read_to_string(dir.join("scpk-lock.yaml")).unwrap();
    serde_yaml_ng::from_str(&text).unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| match e {
            Value::String(s) => s.clone(),
            other => format!("module:{}", other["module"].as_str().unwrap()),
        })
        .collect()
}

#[test]
fn v2_keeps_plugins_and_boot_separate_across_partial_updates() {
    let ws = copy_fixture("deps");
    let dir = ws.path();
    let core = dir.join("modules/core/scpk.yaml");
    let original = fs::read_to_string(&core).unwrap();
    // Reuse a fixture publication as a plugin. Installation never executes it.
    fs::write(&core, format!("{original}\ncompilerPlugins:\n  io.circe::circe-core: 0.14.10\n")).unwrap();
    let cmd = || scpk(dir, &shared_cache());
    cmd().arg("install").assert().success();
    let before = lock(dir);
    cmd().args(["install", "--lock-graphs"]).assert().success();
    let migrated = lock(dir);
    assert_eq!(migrated["boot"], before["boot"]);
    assert_eq!(migrated["variants"], before["variants"]);
    let yaml = fs::read_to_string(dir.join("scpk-lock.yaml")).unwrap();
    assert!(yaml.contains("core@jvm-3:plugins"));
    assert!(yaml.contains("boot:scala-compiler@3.9.0"));
    fs::write(core, original).unwrap();
    cmd().arg("install").assert().success();
    let yaml = fs::read_to_string(dir.join("scpk-lock.yaml")).unwrap();
    assert!(!yaml.contains("core@jvm-3:plugins"));
    assert!(yaml.contains("boot:scala-compiler@3.9.0"));
    cmd().args(["install", "--frozen"]).assert().success();
}

#[test]
fn install_locks_joint_classpaths() {
    let ws = copy_fixture("deps");
    scpk(ws.path(), &shared_cache()).arg("install").assert().success();
    let l = lock(ws.path());

    let variants: Vec<&String> = l["variants"].as_object().unwrap().keys().collect();
    assert_eq!(variants, ["core@jvm-3", "util@jvm-2.13", "util@jvm-3"]);

    let core = &l["variants"]["core@jvm-3"];
    let compile = strings(&core["compileClasspath"]);
    assert_eq!(compile[0], "module:util@jvm-3", "upstream modules come first");
    assert_eq!(
        compile[1], "org.scala-lang:scala3-library_3:3.9.0",
        "the Scala library is forced to the variant's version"
    );
    assert!(
        compile.contains(&"org.typelevel:cats-core_3:2.13.0".into()),
        "joint resolution includes util's deps: {compile:?}"
    );
    assert!(compile.contains(&"io.circe:circe-core_3:0.14.10".into()), "core's direct dep is locked: {compile:?}");
    assert!(
        !compile.iter().any(|k| k.contains("jsr305") || k.contains("checker-qual")),
        "exclusions apply: {compile:?}"
    );
    assert!(!compile.iter().any(|k| k.contains("munit")), "test deps stay out of compile");
    assert!(strings(&core["testCompileClasspath"]).iter().any(|k| k.starts_with("org.scalameta:munit_3:1.2.1")));

    for (name, first) in [
        ("scala-compiler@3.9.0", "org.scala-lang:scala3-compiler_3:3.9.0"),
        ("scala-repl@3.9.0", "org.scala-lang:scala3-repl_3:3.9.0"),
        ("compiler-bridge@2.13.18+zinc-2.1.0", "org.scala-sbt:compiler-bridge_2.13:2.1.0"),
    ] {
        assert_eq!(l["boot"][name][0], first, "boot {name}");
    }
    let artifact = &l["artifacts"]["org.typelevel:cats-core_3:2.13.0"];
    assert_eq!(artifact["repo"], "central");
    assert_eq!(artifact["sha256"].as_str().unwrap().len(), 64);

    // A second install changes nothing.
    let before = fs::read_to_string(ws.path().join("scpk-lock.yaml")).unwrap();
    let out = scpk(ws.path(), &shared_cache()).arg("install").assert().success().get_output().stdout.clone();
    assert!(String::from_utf8_lossy(&out).contains("Lockfile up to date (3 variants)"));
    assert_eq!(fs::read_to_string(ws.path().join("scpk-lock.yaml")).unwrap(), before);
}

#[test]
fn stale_lock_is_an_error_when_frozen_and_relocks_only_affected_variants() {
    let ws = copy_fixture("deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let util = ws.path().join("modules/util/scpk.yaml");
    let text = fs::read_to_string(&util).unwrap();
    fs::write(&util, format!("{text}runtimeDependencies:\n  org.slf4j:slf4j-api: 2.0.17\n")).unwrap();

    let err = scpk_no_boot(ws.path(), &shared_cache())
        .args(["install", "--frozen"])
        .assert()
        .code(1)
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8_lossy(&err);
    assert!(err.contains("scpk-lock.yaml is out of date for: core@jvm-3, util@jvm-2.13, util@jvm-3"), "{err}");

    // CI=true implies --frozen.
    scpk_no_boot(ws.path(), &shared_cache()).env("CI", "true").arg("install").assert().code(1);

    let out = scpk_no_boot(ws.path(), &shared_cache())
        .args(["--json", "install"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let summary: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(summary["relocked"], serde_json::json!(["core@jvm-3", "util@jvm-2.13", "util@jvm-3"]));
    let l = lock(ws.path());
    assert!(
        strings(&l["variants"]["core@jvm-3"]["runtimeClasspath"]).contains(&"org.slf4j:slf4j-api:2.0.17".to_string())
    );
    assert!(
        !strings(&l["variants"]["core@jvm-3"]["compileClasspath"]).contains(&"org.slf4j:slf4j-api:2.0.17".to_string())
    );
}

#[test]
fn frozen_install_restores_into_an_empty_cache_without_poms() {
    if !cs_available() {
        return;
    }
    let ws = copy_fixture("java-deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();

    let empty = tempfile::tempdir().unwrap();
    let out = scpk_no_boot(ws.path(), empty.path())
        .args(["--json", "install", "--frozen"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let summary: Value = serde_json::from_slice(&out).unwrap();
    assert!(summary["fetch"]["downloaded"].as_u64().unwrap() >= 3, "{summary}");
    let files: Vec<PathBuf> = walk(empty.path());
    assert!(files.iter().any(|f| f.ends_with("guava-33.4.0-jre.jar")));
    assert!(!files.iter().any(|f| f.extension().is_some_and(|e| e == "pom")), "no POMs: {files:?}");
    // Rustier keeps the cache-wide structure lock on a stable inode between processes.
    let structure_lock = empty.path().join(".structure.lock");
    for file in &files {
        if file != &structure_lock {
            assert!(!file.extension().is_some_and(|e| e == "part" || e == "lock"), "leftover transfer file: {file:?}");
        }
    }

    // coursier can use (and extend) a cache that scpk populated.
    let ok = StdCommand::new("cs")
        .args(["fetch", "--cache"])
        .arg(empty.path())
        .arg("com.google.guava:guava:33.4.0-jre")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok);
}

#[test]
fn tampered_checksum_is_rejected() {
    let ws = copy_fixture("java-deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let path = ws.path().join("scpk-lock.yaml");
    let text = fs::read_to_string(&path).unwrap();
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).unwrap();
    l["artifacts"]["org.slf4j:slf4j-api:2.0.17"]["sha256"] = "0".repeat(64).into();
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();

    let empty = tempfile::tempdir().unwrap();
    let err = scpk_no_boot(ws.path(), empty.path())
        .args(["install", "--frozen"])
        .assert()
        .code(1)
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8_lossy(&err).contains("checksum mismatch"), "{}", String::from_utf8_lossy(&err));
    assert!(
        !walk(empty.path()).iter().any(|f| f.ends_with("slf4j-api-2.0.17.jar")),
        "a bad download must not land in the cache"
    );
}

#[test]
fn why_and_classpath() {
    let ws = copy_fixture("deps");
    let why = scpk_no_boot(ws.path(), &shared_cache())
        .args(["why", "cats-kernel", "-F", "util@jvm-3"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(
        String::from_utf8_lossy(&why).starts_with("util@jvm-3: org.typelevel:cats-core_3:"),
        "{}",
        String::from_utf8_lossy(&why)
    );
    // Coursier explains the chains, at the locked versions, including upstream declarations.
    let out = scpk_no_boot(ws.path(), &shared_cache())
        .args(["--json", "why", "org.typelevel::cats-kernel", "-F", "core@jvm-3"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    let paths = report["paths"].as_array().unwrap();
    assert!(
        paths.iter().any(|p| p["declaredBy"] == "util@jvm-3"
            && p["chain"][0].as_str().unwrap().starts_with("org.typelevel:cats-core_3:")),
        "{report}"
    );
    assert!(
        paths.iter().any(|p| p["declaredBy"] == "core@jvm-3"
            && p["chain"][0].as_str().unwrap().starts_with("io.circe:circe-core_3:")),
        "{report}"
    );
    assert!(
        paths.iter().all(|p| p["chain"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("cats-kernel_3"))
    );
    assert_eq!(report["unexplained"], serde_json::json!([]));
    assert!(report.get("warnings").is_none(), "{report}");
    // Machine-settings warnings reach `why --json` too.
    let missing = ws.path().join("no-such-config.yaml");
    let out = scpk_no_boot(ws.path(), &shared_cache())
        .env("SCPK_CONFIG", &missing)
        .args(["--json", "why", "cats-kernel", "-F", "util@jvm-3"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    assert!(report["warnings"][0].as_str().unwrap().contains("no-such-config.yaml"), "{report}");

    let out = scpk_no_boot(ws.path(), &shared_cache())
        .args(["--json", "classpath", "core", "--kind", "test-runtime"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let files: Vec<String> = serde_json::from_slice(&out).unwrap();
    assert!(files[0].ends_with(".scpk/out/util@jvm-3/classes"), "{files:?}");
    assert!(files.iter().any(|f| f.ends_with("munit_3-1.2.1.jar")));
    assert!(files.iter().skip(1).all(|f| Path::new(f).is_file()), "every jar is in the cache");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Writes a workspace with one Java-only module `lib` (variant `lib@jvm`).
fn java_workspace(dir: &Path, workspace_extra: &str, lib: &str) {
    fs::write(dir.join("scpk-workspace.yaml"), format!("modules: ['modules/*']\n{workspace_extra}")).unwrap();
    fs::create_dir_all(dir.join("modules/lib")).unwrap();
    fs::write(dir.join("modules/lib/scpk.yaml"), format!("scala: none\n{lib}")).unwrap();
}

fn json_install(dir: &Path, cache: &Path, extra: &[&str]) -> Value {
    let out = scpk(dir, cache).args(["--json", "install"]).args(extra).assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn json_install_no_boot(dir: &Path, cache: &Path, extra: &[&str]) -> Value {
    let out =
        scpk_no_boot(dir, cache).args(["--json", "install"]).args(extra).assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn stderr_of(cmd: &mut Command) -> String {
    String::from_utf8_lossy(&cmd.assert().code(1).get_output().stderr).into_owned()
}

#[test]
fn changing_repositories_rederives_repo_ids() {
    let ws = tempfile::tempdir().unwrap();
    let lib = "dependencies:\n  org.slf4j:slf4j-api: 2.0.17\n";
    java_workspace(ws.path(), "repositories:\n  - {id: apache, url: 'https://repo.maven.apache.org/maven2'}\n", lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["org.slf4j:slf4j-api:2.0.17"]["repo"], "apache");

    java_workspace(ws.path(), "repositories: [central]\n", lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["org.slf4j:slf4j-api:2.0.17"]["repo"], "central");
    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path()).args(["install", "--frozen"]).assert().success();
    assert!(
        walk(empty.path())
            .iter()
            .any(|f| f.ends_with("repo1.maven.org/maven2/org/slf4j/slf4j-api/2.0.17/slf4j-api-2.0.17.jar"))
    );
}

#[test]
fn declared_classifiers_and_types_are_locked() {
    let ws = tempfile::tempdir().unwrap();
    java_workspace(
        ws.path(),
        "",
        "dependencies:\n  \
           org.slf4j:slf4j-api: {version: 2.0.17, classifier: sources}\n  \
           com.jakewharton.timber:timber: {version: 4.7.1, type: aar, transitive: false}\n",
    );
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let compile = strings(&lock(ws.path())["variants"]["lib@jvm"]["compileClasspath"]);
    assert!(compile.contains(&"org.slf4j:slf4j-api:2.0.17:sources".to_string()), "{compile:?}");
    assert!(compile.contains(&"com.jakewharton.timber:timber:4.7.1@aar".to_string()), "{compile:?}");

    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path()).args(["install", "--frozen"]).assert().success();
    let files = walk(empty.path());
    assert!(files.iter().any(|f| f.ends_with("slf4j-api-2.0.17-sources.jar")), "{files:?}");
    assert!(files.iter().any(|f| f.ends_with("timber-4.7.1.aar")), "{files:?}");

    // A direct dependency that yields no file is an error naming it, its variant and classpath.
    java_workspace(ws.path(), "", "dependencies:\n  org.junit:junit-bom: 5.11.4\n");
    // A plain coordinate with `<packaging>pom</packaging>` (here a BOM) is allowed to have no
    // jar of its own, as in Maven and sbt.
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    // A declared classifier that doesn't exist is an error.
    java_workspace(ws.path(), "", "dependencies:\n  org.slf4j:slf4j-api: {version: '2.0.17', classifier: nope}\n");
    let err = stderr_of(scpk_no_boot(ws.path(), &shared_cache()).arg("install"));
    assert!(err.contains("slf4j-api-2.0.17-nope.jar") && err.contains("not found"), "{err}");
    assert!(err.contains("classpath of lib@jvm"), "{err}");
}

#[test]
fn configured_credentials_work_for_resolve_and_restore() {
    if cfg!(windows) {
        return;
    }
    let server = Server::maven(hello_repo_files(b"hello jar"), Some(("alice", "s3cret-pass")));
    let ws = tempfile::tempdir().unwrap();
    let manifest = |opt_in: &str| {
        format!(
            "repositories:\n  - id: local\n    url: '{}'\n    credentials: {{user: 'env:REPO_USER', password: 'env:REPO_PASS'}}\n{opt_in}",
            server.url("/maven")
        )
    };
    java_workspace(ws.path(), &manifest(""), "dependencies:\n  com.example:hello: '1.0'\n");
    let cache = tempfile::tempdir().unwrap();
    let with_creds = |cache: &Path| {
        let mut cmd = scpk_no_boot(ws.path(), cache);
        cmd.env("REPO_USER", "alice").env("REPO_PASS", "s3cret-pass");
        cmd
    };
    // Credentials for a plain-HTTP repository are a config error without the opt-in.
    let err = stderr_of(with_creds(cache.path()).arg("install"));
    assert!(err.contains("plain HTTP") && err.contains("allowInsecureCredentials"), "{err}");
    java_workspace(
        ws.path(),
        &manifest("    allowInsecureCredentials: true\n"),
        "dependencies:\n  com.example:hello: '1.0'\n",
    );
    with_creds(cache.path()).arg("install").assert().success();

    // The Rust fetcher uses the same credentials and coursier's `user@host` cache layout.
    let empty = tempfile::tempdir().unwrap();
    with_creds(empty.path()).args(["install", "--frozen"]).assert().success();
    let jar = empty
        .path()
        .join(format!("http/alice%40127.0.0.1%3A{}/maven/com/example/hello/1.0/hello-1.0.jar", server.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");

    // Missing variables only matter when the repository is contacted: everything is cached.
    scpk_no_boot(ws.path(), empty.path()).args(["install", "--frozen"]).assert().success();
    let out = scpk_no_boot(ws.path(), empty.path()).args(["classpath", "lib", "--frozen"]).assert().success();
    assert!(String::from_utf8_lossy(&out.get_output().stdout).contains("alice%40127.0.0.1"));
    let other = tempfile::tempdir().unwrap();
    let err = stderr_of(scpk_no_boot(ws.path(), other.path()).args(["install", "--frozen"]));
    assert!(err.contains("environment variable `REPO_USER` (user) is not set"), "{err}");
    let err = stderr_of(
        scpk_no_boot(ws.path(), other.path())
            .env("REPO_USER", "alice")
            .env("REPO_PASS", "")
            .args(["install", "--frozen"]),
    );
    assert!(err.contains("`REPO_PASS` (password) is empty"), "{err}");
}

#[test]
fn coursier_credentials_are_ignored_and_reported() {
    let server = Server::maven(hello_repo_files(b"hello jar"), Some(("alice", "s3cret")));
    let ws = tempfile::tempdir().unwrap();
    let props = ws.path().join("coursier-credentials.properties");
    fs::write(&props, "local.host=127.0.0.1\nlocal.username=alice\nlocal.password=s3cret\nlocal.https-only=false\n")
        .unwrap();
    let config_dir = ws.path().join("coursier-config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::copy(&props, config_dir.join("credentials.properties")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    java_workspace(
        ws.path(),
        &format!("repositories:\n  - {{id: local, url: '{}', allowInsecureCredentials: true}}\n", server.url("/maven")),
        "dependencies:\n  com.example:hello: '1.0'\n",
    );

    // 1. COURSIER_CREDENTIALS pointing at a properties file is ignored and reported on 401.
    let err = stderr_of(
        scpk_no_boot(ws.path(), cache.path()).env("HOME", ws.path()).env("COURSIER_CREDENTIALS", &props).arg("install"),
    );
    assert!(err.contains("401") || err.contains("nauthorized"), "{err}");
    assert!(
        err.contains("note:") && err.contains("COURSIER_CREDENTIALS") && err.contains("scpk config explain"),
        "{err}"
    );
    assert!(!err.contains("s3cret") && !err.contains("alice"), "secrets are never shown: {err}");
    assert!(server.requests.lock().unwrap().iter().all(|r| r.authorization.is_none()));

    let out = scpk_no_boot(ws.path(), cache.path())
        .env("HOME", ws.path())
        .env("COURSIER_CREDENTIALS", &props)
        .args(["--json", "config", "explain"])
        .assert()
        .success();
    let explained: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert!(explained["repositories"][0]["credentials"].is_null(), "{explained}");
    let ignored = explained["ignored"].as_array().unwrap();
    assert_eq!(ignored.len(), 1, "{explained}");
    assert!(ignored[0]["file"].as_str().unwrap().contains("COURSIER_CREDENTIALS"), "{explained}");
    assert_eq!(ignored[0]["setting"], "credentials \"local\" for 127.0.0.1");
    assert_eq!(ignored[0]["repositories"], serde_json::json!(["local"]));

    // 2. Inline COURSIER_CREDENTIALS is ignored and reported without exposing secrets.
    let inline = format!("http://127.0.0.1:{} alice:s3cret", server.port);
    let err = stderr_of(
        scpk_no_boot(ws.path(), cache.path())
            .env("HOME", ws.path())
            .env("COURSIER_CREDENTIALS", &inline)
            .arg("install"),
    );
    assert!(err.contains("401") || err.contains("nauthorized"), "{err}");
    assert!(err.contains("COURSIER_CREDENTIALS") && err.contains("scpk config explain"), "{err}");
    assert!(!err.contains("s3cret") && !err.contains("alice"), "{err}");
    assert!(server.requests.lock().unwrap().iter().all(|r| r.authorization.is_none()));

    // 3. <COURSIER_CONFIG_DIR>/credentials.properties is ignored and surfaced in `config explain`.
    let out = scpk_no_boot(ws.path(), cache.path())
        .env("HOME", ws.path())
        .env("COURSIER_CONFIG_DIR", &config_dir)
        .args(["config", "explain"])
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(text.contains("credentials: none"), "{text}");
    assert!(
        text.contains("credentials.properties: credentials \"local\" for 127.0.0.1 (would apply to local)"),
        "{text}"
    );
    assert!(!text.contains("s3cret") && !text.contains("alice"), "{text}");
}

#[test]
fn user_config_credentials_work_for_resolve_and_restore() {
    if cfg!(windows) {
        return;
    }
    let server = Server::maven(hello_repo_files(b"hello jar"), Some(("alice", "s3cret-pass")));
    let ws = tempfile::tempdir().unwrap();
    let config = ws.path().join("user-config.yaml");
    fs::write(
        &config,
        format!("credentials:\n  - {{url: '{}', user: alice, password: 'env:NEXUS_PASS'}}\n", server.url("/")),
    )
    .unwrap();
    let workspace = |opt_in: &str| {
        java_workspace(
            ws.path(),
            &format!("repositories:\n  - {{id: local, url: '{}'{opt_in}}}\n", server.url("/maven")),
            "dependencies:\n  com.example:hello: '1.0'\n",
        )
    };
    let with_config = |cache: &Path| {
        let mut cmd = scpk_no_boot(ws.path(), cache);
        cmd.env("SCPK_CONFIG", &config).env("NEXUS_PASS", "s3cret-pass");
        cmd
    };
    // Over plain HTTP they need the repository's opt-in, like coursier's own.
    workspace("");
    let cache = tempfile::tempdir().unwrap();
    let err = stderr_of(with_config(cache.path()).arg("install"));
    assert!(err.contains("401") || err.contains("nauthorized"), "{err}");
    assert!(server.requests.lock().unwrap().iter().all(|r| r.authorization.is_none()));

    workspace(", allowInsecureCredentials: true");
    with_config(cache.path()).arg("install").assert().success();
    let empty = tempfile::tempdir().unwrap();
    with_config(empty.path()).args(["install", "--frozen"]).assert().success();
    let jar = empty
        .path()
        .join(format!("http/alice%40127.0.0.1%3A{}/maven/com/example/hello/1.0/hello-1.0.jar", server.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");

    // A missing variable names the user config.
    let other = tempfile::tempdir().unwrap();
    let err =
        stderr_of(scpk_no_boot(ws.path(), other.path()).env("SCPK_CONFIG", &config).args(["install", "--frozen"]));
    assert!(err.contains("`NEXUS_PASS`") && err.contains("user config"), "{err}");
    // The file is parsed strictly: an unknown key is a configuration error.
    fs::write(&config, "mirror: []\n").unwrap();
    let out = scpk_no_boot(ws.path(), other.path()).env("SCPK_CONFIG", &config).arg("install").assert().code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("user-config.yaml") && err.contains("mirrors"), "{err}");
}

/// `files` with every path's `/maven/` replaced by `/{dir}/`.
fn moved(files: std::collections::HashMap<String, Vec<u8>>, dir: &str) -> std::collections::HashMap<String, Vec<u8>> {
    files.into_iter().map(|(p, b)| (p.replace("/maven/", &format!("/{dir}/")), b)).collect()
}

#[test]
fn one_origin_shares_its_credentials_on_both_paths() {
    if cfg!(windows) {
        return;
    }
    // Only the mirror path holds the artifact, behind the same login as the private repository.
    let server = Server::maven(moved(hello_repo_files(b"hello jar"), "remote"), Some(("alice", "s3cret-pass")));
    let ws = tempfile::tempdir().unwrap();
    let private = format!(
        "  - {{id: private, url: '{}', allowInsecureCredentials: true, credentials: {{user: 'env:A_USER', password: 'env:A_PASS'}}}}\n",
        server.url("/maven")
    );
    let deps = "dependencies:\n  com.example:hello: '1.0'\n";
    let env = |cmd: &mut Command| {
        cmd.env("A_USER", "alice").env("A_PASS", "s3cret-pass").env("B_USER", "bob").env("B_PASS", "other-pass");
    };

    // Different credentials on one origin: a configuration error naming both repositories.
    let other = format!(
        "  - {{id: other, url: '{}', allowInsecureCredentials: true, credentials: {{user: 'env:B_USER', password: 'env:B_PASS'}}}}\n",
        server.url("/other")
    );
    java_workspace(ws.path(), &format!("repositories:\n{private}{other}"), deps);
    let mut cmd = scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path());
    env(&mut cmd);
    let out = cmd.arg("install").assert().code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains(&server.url("/maven/")) && err.contains(&server.url("/other/")), "{err}");
    assert!(!err.contains("pass"), "{err}");

    // An anonymous mirror on that origin gets the private repository's credentials, from the
    // resolver when re-locking and from the fetcher when restoring. Over plain HTTP that needs the
    // mirrored repository's own `allowInsecureCredentials`: the private one's covers only itself.
    java_workspace(ws.path(), &format!("repositories:\n{private}  - central\n"), deps);
    let config = ws.path().join("user-config.yaml");
    fs::write(&config, format!("mirrors:\n  - {{url: '{}', mirrorOf: [central]}}\n", server.url("/remote"))).unwrap();
    let with_config = |cache: &Path| {
        let mut cmd = scpk_no_boot(ws.path(), cache);
        env(&mut cmd);
        cmd.env("SCPK_CONFIG", &config);
        cmd
    };
    let out = with_config(tempfile::tempdir().unwrap().path()).arg("install").assert().code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("`central`") && err.contains("allowInsecureCredentials"), "{err}");
    assert!(err.contains("to the user config mirror"), "the mirror's opt-in is suggested first: {err}");
    assert!(!err.contains("pass"), "{err}");

    // The mirror's own opt-in (a machine choice) covers central reached through it: both paths.
    let opted_in = |allow: bool| {
        fs::write(
            &config,
            format!(
                "mirrors:\n  - {{url: '{}', mirrorOf: [central], allowInsecureCredentials: {allow}}}\n",
                server.url("/remote")
            ),
        )
        .unwrap();
    };
    opted_in(true);
    with_config(tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["com.example:hello:1.0"]["repo"], "central");
    let empty = tempfile::tempdir().unwrap();
    with_config(empty.path()).args(["install", "--frozen"]).assert().success();
    let jar = empty
        .path()
        .join(format!("http/alice%40127.0.0.1%3A{}/remote/com/example/hello/1.0/hello-1.0.jar", server.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");
    let explained = with_config(tempfile::tempdir().unwrap().path()).args(["config", "explain"]).assert().success();
    let explained = String::from_utf8_lossy(&explained.get_output().stdout).into_owned();
    assert!(
        explained.contains("credentials over plain HTTP: allowed  (user config, mirror http://127.0.0.1:"),
        "{explained}"
    );
    // With `false`, nothing goes over plain HTTP: the (fresh) lock restores without credentials.
    opted_in(false);
    let err = stderr_of(with_config(tempfile::tempdir().unwrap().path()).arg("install"));
    assert!(err.contains("HTTP 401") && !err.contains("pass"), "{err}");
    fs::remove_file(ws.path().join("scpk-lock.yaml")).unwrap();
    fs::write(&config, format!("mirrors:\n  - {{url: '{}', mirrorOf: [central]}}\n", server.url("/remote"))).unwrap();

    // Or central's own opt-in, written in full.
    let central =
        format!("  - {{id: central, url: '{}', allowInsecureCredentials: true}}\n", "https://repo1.maven.org/maven2/");
    java_workspace(ws.path(), &format!("repositories:\n{private}{central}"), deps);
    with_config(tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["com.example:hello:1.0"]["repo"], "central");
    let empty = tempfile::tempdir().unwrap();
    with_config(empty.path()).args(["install", "--frozen"]).assert().success();
    let jar = empty
        .path()
        .join(format!("http/alice%40127.0.0.1%3A{}/remote/com/example/hello/1.0/hello-1.0.jar", server.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");
}

#[test]
fn relocking_through_a_catch_all_mirror_keeps_repository_ids() {
    if cfg!(windows) {
        return;
    }
    let renamed = |name: &str| -> std::collections::HashMap<String, Vec<u8>> {
        hello_repo_files(format!("{name} jar").as_bytes())
            .into_iter()
            .map(|(p, b)| (p.replace("hello", name), String::from_utf8(b).unwrap().replace("hello", name).into_bytes()))
            .collect()
    };
    let main = Server::maven(Default::default(), None);
    let mut acme_files = hello_repo_files(b"hello jar");
    acme_files.extend(renamed("world"));
    let acme = Server::maven(acme_files, None);
    let mut mirrored = moved(hello_repo_files(b"hello jar"), "mirror");
    mirrored.extend(moved(renamed("world"), "mirror"));
    let mirror = Server::maven(mirrored, None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: main, url: '{}'}}\n  - {{id: acme, url: '{}'}}\n",
        main.url("/maven"),
        acme.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let cache = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), cache.path()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["com.example:hello:1.0"]["repo"], "acme");

    // Re-locked through one mirror for both repositories, without error: hello keeps acme. world
    // is new and only in acme, but which sharer served it can't be told, so the hint is the
    // first one, main.
    let deps = "dependencies:\n  com.example:hello: '1.0'\n  com.example:world: '1.0'\n";
    java_workspace(ws.path(), &repos, deps);
    let config = ws.path().join("user-config.yaml");
    fs::write(&config, format!("mirrors:\n  - {{url: '{}', mirrorOf: ['*']}}\n", mirror.url("/mirror"))).unwrap();
    scpk_no_boot(ws.path(), cache.path()).env("SCPK_CONFIG", &config).arg("install").assert().success();
    assert!(mirror.count("/mirror/com/example/world/1.0/world-1.0.pom") > 0, "re-locked through the mirror");
    let locked = lock(ws.path());
    assert_eq!(locked["artifacts"]["com.example:hello:1.0"]["repo"], "acme");
    assert_eq!(locked["artifacts"]["com.example:world:1.0"]["repo"], "main");

    // A restore without the mirror follows the wrong hint, gets a 404 and asks acme next; the
    // sha256 decides that it is the locked file.
    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path()).args(["install", "--frozen"]).assert().success();
    assert!(main.count("/maven/com/example/world/1.0/world-1.0.jar") >= 1, "the hint was asked first");
    assert!(acme.count("/maven/com/example/world/1.0/world-1.0.jar") >= 1, "then the next repository");
    let jar = empty.path().join(format!("http/127.0.0.1%3A{}/maven/com/example/world/1.0/world-1.0.jar", acme.port));
    assert_eq!(fs::read(jar).unwrap(), b"world jar");
    // The classpath names the copy that was found.
    let out = scpk_no_boot(ws.path(), empty.path()).args(["classpath", "lib", "--frozen"]).assert().success();
    let classpath = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(classpath.contains(&format!("127.0.0.1%3A{}/maven/com/example/world", acme.port)), "{classpath}");
}

#[test]
fn an_internal_name_found_in_a_public_repository_is_not_locked() {
    if cfg!(windows) {
        return;
    }
    // Dependency confusion: com.example belongs to acme, which lacks hello; public has a copy.
    let acme = Server::maven(Default::default(), None);
    let public = Server::maven(hello_repo_files(b"someone else's jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: public, url: '{}'}}\n  - {{id: acme, url: '{}', exclusiveGroups: [com.example]}}\n",
        public.url("/maven"),
        acme.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let asked = public.count("/maven/com/example/hello/1.0/hello-1.0.pom");
    let err = stderr_of(scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path()).arg("install"));
    assert!(
        err.contains("group `com.example` may only come from `acme`") && err.contains("dependency confusion"),
        "{err}"
    );
    assert_eq!(public.count("/maven/com/example/hello/1.0/hello-1.0.pom"), asked, "public was not asked");
    assert!(!ws.path().join("scpk-lock.yaml").exists(), "nothing was locked");
}

#[test]
fn a_public_name_served_by_a_grouped_repository_is_not_locked() {
    if cfg!(windows) {
        return;
    }
    // acme is for com.acme, but its URL is a combined one that also proxies public artifacts.
    let public = Server::maven(Default::default(), None);
    let acme = Server::maven(hello_repo_files(b"hello jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: public, url: '{}'}}\n  - {{id: acme, url: '{}', exclusiveGroups: [com.acme]}}\n",
        public.url("/maven"),
        acme.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let err = stderr_of(scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path()).arg("install"));
    assert!(err.contains("covered by no `exclusiveGroups` rule, so only `public` were asked"), "{err}");
    assert!(err.contains("internal-only URL") && err.contains("mirror of `central`"), "{err}");
    assert!(!ws.path().join("scpk-lock.yaml").exists(), "nothing was locked");
}

#[test]
fn groups_keep_internal_artifacts_away_from_other_repositories() {
    if cfg!(windows) {
        return;
    }
    // `public` is declared first and has nothing; `com.example` belongs to `acme` alone.
    let public = Server::maven(Default::default(), None);
    let acme = Server::maven(hello_repo_files(b"hello jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: public, url: '{}'}}\n  - {{id: acme, url: '{}', exclusiveGroups: [com.example]}}\n",
        public.url("/maven"),
        acme.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let asked_public = || public.requests.lock().unwrap().iter().filter(|r| r.path.contains("com/example")).count();

    // Re-locking: only `acme` is asked about `com.example`.
    scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["com.example:hello:1.0"]["repo"], "acme");
    assert_eq!(asked_public(), 0, "re-lock");
    // Restoring: only acme is ever a source for com.example.
    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path()).args(["install", "--frozen"]).assert().success();
    assert_eq!(asked_public(), 0, "restore");
    assert!(acme.count(HELLO_JAR_PATH) >= 2);
    // Even with a hint naming public (the lock's `repo` is only a hint), public isn't asked.
    let lock_file = ws.path().join("scpk-lock.yaml");
    let text = fs::read_to_string(&lock_file).unwrap();
    assert!(text.contains("repo: acme"), "{text}");
    fs::write(&lock_file, text.replace("repo: acme", "repo: public")).unwrap();
    scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path()).args(["install", "--frozen"]).assert().success();
    assert_eq!(asked_public(), 0, "restore with a hint for public");
}

#[test]
fn mirrors_serve_both_paths_and_never_reach_the_lock() {
    if cfg!(windows) {
        return;
    }
    let real = Server::maven(hello_repo_files(b"hello jar"), None);
    let mirrored: std::collections::HashMap<String, Vec<u8>> =
        hello_repo_files(b"hello jar").into_iter().map(|(p, b)| (p.replace("/maven/", "/mirror/"), b)).collect();
    let mirror = Server::maven(mirrored, Some(("alice", "mirror-pass")));
    let manifest =
        format!("repositories:\n  - {{id: local, url: '{}', allowInsecureCredentials: true}}\n", real.url("/maven"));
    let deps = "dependencies:\n  com.example:hello: '1.0'\n";
    let plain = tempfile::tempdir().unwrap();
    java_workspace(plain.path(), &manifest, deps);
    scpk_no_boot(plain.path(), tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    let real_requests = real.requests.lock().unwrap().len();
    assert!(real_requests > 0);

    // The same workspace through a mirror; its credentials are matched against the mirror's URL.
    let ws = tempfile::tempdir().unwrap();
    java_workspace(ws.path(), &manifest, deps);
    let config = ws.path().join("user-config.yaml");
    fs::write(
        &config,
        format!(
            "mirrors:\n  - {{url: '{m}', mirrorOf: [local]}}\ncredentials:\n  - {{url: '{m}', user: alice, password: 'env:MIRROR_PASS'}}\n",
            m = mirror.url("/mirror")
        ),
    )
    .unwrap();
    let with_mirror = |cache: &Path| {
        let mut cmd = scpk_no_boot(ws.path(), cache);
        cmd.env("SCPK_CONFIG", &config).env("MIRROR_PASS", "mirror-pass");
        cmd
    };
    with_mirror(tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    assert_eq!(
        fs::read(ws.path().join("scpk-lock.yaml")).unwrap(),
        fs::read(plain.path().join("scpk-lock.yaml")).unwrap(),
        "the lock is byte-identical with and without the mirror"
    );
    // A restore downloads from the mirror too, into the mirror's place in coursier's cache.
    let empty = tempfile::tempdir().unwrap();
    with_mirror(empty.path()).args(["install", "--frozen"]).assert().success();
    let jar = empty
        .path()
        .join(format!("http/alice%40127.0.0.1%3A{}/mirror/com/example/hello/1.0/hello-1.0.jar", mirror.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");
    assert!(mirror.count("/mirror/com/example/hello/1.0/hello-1.0.jar") >= 2, "both paths used the mirror");
    assert_eq!(real.requests.lock().unwrap().len(), real_requests, "the repository itself is never asked");
}

#[test]
fn both_paths_use_exactly_the_resolved_proxy() {
    if cfg!(windows) {
        return;
    }
    // A forward proxy for a repository whose host doesn't resolve: requests arrive in absolute form.
    let repo = "http://repo.scpk-test.invalid/maven";
    let files: std::collections::HashMap<String, Vec<u8>> = hello_repo_files(b"hello jar")
        .into_iter()
        .map(|(p, b)| (format!("http://repo.scpk-test.invalid{p}"), b))
        .collect();
    let proxy = Server::maven(files, None);
    let ws = tempfile::tempdir().unwrap();
    java_workspace(
        ws.path(),
        &format!("repositories:\n  - {{id: remote, url: '{repo}'}}\n"),
        "dependencies:\n  com.example:hello: '1.0'\n",
    );
    let config = ws.path().join("user-config.yaml");
    fs::write(&config, format!("proxy:\n  http: '127.0.0.1:{}'\n", proxy.port)).unwrap();
    let dead = "http://127.0.0.1:1";
    let jar = |cache: &Path| cache.join("http/repo.scpk-test.invalid/maven/com/example/hello/1.0/hello-1.0.jar");
    // Every other way a proxy or ambient setting could affect resolution or fetching points at
    // broken targets: Maven's settings.xml, coursier's cache server, a checksum policy only
    // SHA-512 satisfies (the repository serves no checksum files), offline mode, and zero TTL.
    let m2 = ws.path().join("hostile-m2");
    fs::create_dir_all(&m2).unwrap();
    fs::write(
        m2.join("settings.xml"),
        "<settings><proxies><proxy><active>true</active><protocol>http</protocol>\
         <host>127.0.0.1</host><port>1</port></proxy></proxies></settings>",
    )
    .unwrap();
    let hostile_env = |cmd: &mut Command| {
        cmd.env("CS_MAVEN_HOME", &m2).env("MAVEN_HOME", &m2).env("HOME", ws.path());
        cmd.env("COURSIER_CACHE_SERVER", dead).env("COURSIER_CACHE_SERVER_USER", "u");
        cmd.env("COURSIER_CACHE_SERVER_PASSWORD", "p").env("COURSIER_CHECKSUMS", "SHA-512");
        cmd.env("COURSIER_MODE", "offline").env("COURSIER_TTL", "0s");
    };

    // The user config's proxy wins over the environment's, for the resolver and for the fetcher.
    let cache = tempfile::tempdir().unwrap();
    let mut cmd = scpk_no_boot(ws.path(), cache.path());
    hostile_env(&mut cmd);
    cmd.env("SCPK_CONFIG", &config).env("HTTP_PROXY", dead).arg("install").assert().success();
    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path())
        .env("SCPK_CONFIG", &config)
        .env("http_proxy", dead)
        .args(["install", "--frozen"])
        .assert()
        .success();
    assert_eq!(fs::read(jar(empty.path())).unwrap(), b"hello jar");
    assert!(proxy.count(&format!("{repo}/com/example/hello/1.0/hello-1.0.jar")) >= 2);

    // Without a user config proxy, `HTTP_PROXY` applies to both paths.
    fs::remove_file(ws.path().join("scpk-lock.yaml")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let proxy_url = format!("http://127.0.0.1:{}", proxy.port);
    scpk_no_boot(ws.path(), cache.path()).env("HTTP_PROXY", &proxy_url).arg("install").assert().success();
    let empty = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), empty.path())
        .env("HTTP_PROXY", &proxy_url)
        .args(["install", "--frozen"])
        .assert()
        .success();
    assert_eq!(fs::read(jar(empty.path())).unwrap(), b"hello jar");

    // Proxy authentication is not supported: a clear error that never repeats the password,
    // and only when something must be downloaded.
    let with_user = format!("http://alice:s3cret@127.0.0.1:{}", proxy.port);
    let err = stderr_of(
        scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path())
            .env("HTTP_PROXY", &with_user)
            .args(["install", "--frozen"]),
    );
    assert!(err.contains("HTTP_PROXY") && err.contains("proxy authentication is not supported"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
    scpk_no_boot(ws.path(), empty.path())
        .env("HTTP_PROXY", &with_user)
        .args(["install", "--frozen"])
        .assert()
        .success();
    // A `#` in the password used to end the authority early and land the value in the error.
    let hashed = format!("http://alice:pa#ss@127.0.0.1:{}", proxy.port);
    let err = stderr_of(
        scpk_no_boot(ws.path(), tempfile::tempdir().unwrap().path())
            .env("HTTP_PROXY", &hashed)
            .args(["install", "--frozen"]),
    );
    assert!(err.contains("proxy authentication is not supported") && !err.contains("pa#ss"), "{err}");

    // An unusable proxy for a scheme no repository uses blocks nothing, on either path.
    fs::remove_file(ws.path().join("scpk-lock.yaml")).unwrap();
    let with_socks = |cache: &Path| {
        let mut cmd = scpk_no_boot(ws.path(), cache);
        cmd.env("HTTPS_PROXY", "socks5://127.0.0.1:1080").env("HTTP_PROXY", &proxy_url);
        cmd
    };
    with_socks(tempfile::tempdir().unwrap().path()).arg("install").assert().success();
    let empty = tempfile::tempdir().unwrap();
    with_socks(empty.path()).args(["install", "--frozen"]).assert().success();
    assert_eq!(fs::read(jar(empty.path())).unwrap(), b"hello jar");
}

#[test]
fn concurrent_installs_all_succeed() {
    let ws = copy_fixture("java-deps");
    let children: Vec<_> = (0..4)
        .map(|_| {
            StdCommand::new(env!("CARGO_BIN_EXE_scpk"))
                .arg("-C")
                .arg(ws.path())
                .arg("install")
                .env("COURSIER_CACHE", shared_cache())
                .env("SCPK_AOT_DIR", test_cache::aot_dir())
                .env("SCPK_TEST_SKIP_BOOT", "1")
                .env_remove("CI")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(lock(ws.path())["artifacts"]["org.slf4j:slf4j-api:2.0.17"]["sha256"].is_string());
    let leftovers: Vec<_> = fs::read_dir(ws.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(!leftovers.iter().any(|n| n.to_string_lossy().ends_with(".tmp")), "{leftovers:?}");
}

#[test]
fn concurrent_installs_with_different_edits_both_land() {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;
    use support::Reply;

    let pom = |artifact: &str| -> Vec<u8> {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>{artifact}</artifactId>
  <version>1.0</version>
</project>
"#
        )
        .into_bytes()
    };
    let files = std::collections::HashMap::from([
        ("/maven/com/example/alpha/1.0/alpha-1.0.pom".to_string(), pom("alpha")),
        ("/maven/com/example/alpha/1.0/alpha-1.0.jar".to_string(), b"alpha jar".to_vec()),
        ("/maven/com/example/beta/1.0/beta-1.0.pom".to_string(), pom("beta")),
        ("/maven/com/example/beta/1.0/beta-1.0.jar".to_string(), b"beta jar".to_vec()),
    ]);

    let paused = Arc::new(AtomicBool::new(false));
    let (in_resolve_tx, in_resolve_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let in_resolve_tx = Arc::new(Mutex::new(Some(in_resolve_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let server = Server::start({
        let paused = paused.clone();
        let in_resolve_tx = in_resolve_tx.clone();
        let release_rx = release_rx.clone();
        move |req, _| {
            if req.path == "/maven/com/example/alpha/1.0/alpha-1.0.pom" && !paused.swap(true, Ordering::SeqCst) {
                if let Some(tx) = in_resolve_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(30));
                }
            }
            match files.get(&req.path) {
                Some(body) => Reply::Ok(body.clone()),
                None => Reply::Status(404, vec![]),
            }
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let config = ws.path().join(".user-config.yaml");
    fs::write(&config, "").unwrap();
    let repos = format!("repositories:\n  - {{id: local, url: '{}'}}\n", server.url("/maven"));
    two_java_modules(ws.path(), &repos, "", "");

    // Seed an initial lock with both variants empty.
    scpk_no_boot(ws.path(), cache.path()).env("SCPK_CONFIG", &config).arg("install").assert().success();

    let spawn_install = || {
        StdCommand::new(env!("CARGO_BIN_EXE_scpk"))
            .arg("-C")
            .arg(ws.path())
            .args(["--json", "install"])
            .env("COURSIER_CACHE", cache.path())
            .env("SCPK_AOT_DIR", test_cache::aot_dir())
            .env("SCPK_CONFIG", &config)
            .env("SCPK_TEST_SKIP_BOOT", "1")
            .env_remove("CI")
            .env_remove("COURSIER_CREDENTIALS")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };

    // Edit module `a` and start the first install; pause it mid-resolve (holding the install lock).
    fs::write(ws.path().join("modules/a/scpk.yaml"), "scala: none\ndependencies:\n  com.example:alpha: '1.0'\n")
        .unwrap();
    let child1 = spawn_install();
    in_resolve_rx.recv_timeout(Duration::from_secs(30)).expect("first install never reached HTTP resolve");

    // Edit module `b` and start the second install; wait until it contends on the install lock.
    fs::write(ws.path().join("modules/b/scpk.yaml"), "scala: none\ndependencies:\n  com.example:beta: '1.0'\n")
        .unwrap();
    let mut child2 = spawn_install();
    let stderr2 = child2.stderr.take().unwrap();
    let (waiting_tx, waiting_rx) = mpsc::channel::<()>();
    let stderr2_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr2);
        let mut all = String::new();
        let mut notified = false;
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if !notified && line.contains("waiting for another scpk install") {
                notified = true;
                let _ = waiting_tx.send(());
            }
            all.push_str(&line);
            line.clear();
        }
        all
    });

    waiting_rx.recv_timeout(Duration::from_secs(30)).expect("second install did not block on the install lock");

    // Let the first install finish writing `scpk-lock.yaml`, then wait for both.
    release_tx.send(()).unwrap();
    let out1 = child1.wait_with_output().unwrap();
    let out2 = child2.wait_with_output().unwrap();
    let err2 = stderr2_handle.join().unwrap();
    assert!(out1.status.success(), "first install failed: {}", String::from_utf8_lossy(&out1.stderr));
    assert!(out2.status.success(), "second install failed: {err2}");

    let summary1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    let summary2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(summary1["relocked"], serde_json::json!(["a@jvm"]), "{summary1}");
    assert_eq!(summary2["relocked"], serde_json::json!(["b@jvm"]), "{summary2}");

    let l = lock(ws.path());
    assert!(l["artifacts"]["com.example:alpha:1.0"]["sha256"].is_string(), "{l}");
    assert!(l["artifacts"]["com.example:beta:1.0"]["sha256"].is_string(), "{l}");
    assert!(strings(&l["variants"]["a@jvm"]["compileClasspath"]).contains(&"com.example:alpha:1.0".to_string()), "{l}");
    assert!(strings(&l["variants"]["b@jvm"]["compileClasspath"]).contains(&"com.example:beta:1.0".to_string()), "{l}");
    let leftovers: Vec<_> = fs::read_dir(ws.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(!leftovers.iter().any(|n| n.to_string_lossy().ends_with(".tmp")), "{leftovers:?}");

    scpk_no_boot(ws.path(), cache.path()).env("SCPK_CONFIG", &config).args(["install", "--frozen"]).assert().success();
}

#[test]
fn upstream_test_dependencies_do_not_relock_downstream_variants() {
    let ws = copy_fixture("deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let util = ws.path().join("modules/util/scpk.yaml");
    let text = fs::read_to_string(&util).unwrap();
    fs::write(&util, format!("{text}testDependencies:\n  org.slf4j:slf4j-api: 2.0.17\n")).unwrap();
    let summary = json_install_no_boot(ws.path(), &shared_cache(), &[]);
    assert_eq!(summary["relocked"], serde_json::json!(["util@jvm-2.13", "util@jvm-3"]));
}

#[test]
fn corrupt_or_conflicted_locks() {
    let ws = copy_fixture("java-deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let path = ws.path().join("scpk-lock.yaml");
    let good = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("<<<<<<< HEAD\n{good}=======\n{good}>>>>>>> other\n")).unwrap();

    let err = stderr_of(scpk_no_boot(ws.path(), &shared_cache()).args(["install", "--frozen"]));
    assert!(err.contains("merge conflict markers"), "{err}");
    assert!(err.contains("help: resolve the merge conflict, or re-create scpk-lock.yaml locally"), "{err}");

    let out = scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success().get_output().stderr.clone();
    assert!(String::from_utf8_lossy(&out).contains("re-locking from scratch"));
    assert_eq!(fs::read_to_string(&path).unwrap(), good);

    fs::write(&path, "lockfileVersion: [1\n").unwrap();
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(fs::read_to_string(&path).unwrap(), good);
}

#[test]
fn boot_entries_follow_their_inputs() {
    let ws = copy_fixture("deps");
    scpk(ws.path(), &shared_cache()).arg("install").assert().success();
    let full = strings(&lock(ws.path())["boot"]["scala-compiler@3.9.0"]);
    assert!(full.len() > 1);
    let before = lock(ws.path())["bootInputs"].clone();
    assert!(before.as_str().unwrap().starts_with("sha256:"));

    let path = ws.path().join("scpk-lock.yaml");
    let mut l: serde_yaml_ng::Value = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    l["boot"]["scala-compiler@3.9.0"] = serde_yaml_ng::to_value(&full[..1]).unwrap();
    fs::write(&path, serde_yaml_ng::to_string(&l).unwrap()).unwrap();
    scpk(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(strings(&lock(ws.path())["boot"]["scala-compiler@3.9.0"]).len(), 1, "unchanged inputs: kept");

    // A new resolution context changes bootInputs, so every boot entry is resolved again.
    let wsfile = ws.path().join("scpk-workspace.yaml");
    let text = fs::read_to_string(&wsfile).unwrap();
    fs::write(&wsfile, format!("{text}lock:\n  jdk: 21\n")).unwrap();
    let summary = json_install(ws.path(), &shared_cache(), &[]);
    // Two compilers, two bridges, one Scala 3.8+ REPL, plus the worker and test-runner closures.
    assert_eq!(summary["bootRelocked"].as_array().unwrap().len(), 7, "{summary}");
    let l = lock(ws.path());
    assert_ne!(l["bootInputs"], before);
    assert_eq!(strings(&l["boot"]["scala-compiler@3.9.0"]), full);
}

#[test]
fn removed_variants_prune_lock_and_unused_boot() {
    let ws = copy_fixture("deps");
    let first = json_install(ws.path(), &shared_cache(), &[]);
    assert_eq!(first["relocked"].as_array().unwrap().len(), 3, "{first}");
    let again = json_install(ws.path(), &shared_cache(), &[]);
    assert!(again["relocked"].as_array().unwrap().is_empty() && again["warnings"] == serde_json::json!([]), "{again}");

    let util = ws.path().join("modules/util/scpk.yaml");
    let text = fs::read_to_string(&util).unwrap().replace("[catalog, catalog:scala213]", "[catalog]");
    fs::write(&util, text).unwrap();
    let out = scpk(ws.path(), &shared_cache()).arg("install").assert().success().get_output().stdout.clone();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("Lockfile updated (removed util@jvm-2.13)"), "{out}");
    let l = lock(ws.path());
    assert!(l["variants"].get("util@jvm-2.13").is_none());
    assert!(l["boot"].get("scala-compiler@2.13.18").is_none());
}

#[test]
fn verify_repairs_corrupted_cached_jars() {
    let ws = copy_fixture("java-deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let cache = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), cache.path()).args(["install", "--frozen"]).assert().success();
    let jar = walk(cache.path()).into_iter().find(|f| f.ends_with("slf4j-api-2.0.17.jar")).unwrap();
    let mut bytes = fs::read(&jar).unwrap();
    bytes[100] ^= 0xff;
    fs::write(&jar, &bytes).unwrap();

    let summary = json_install_no_boot(ws.path(), cache.path(), &["--frozen", "--verify"]);
    assert_eq!(summary["fetch"]["repaired"], 1, "{summary}");
    let sha = lock(ws.path())["artifacts"]["org.slf4j:slf4j-api:2.0.17"]["sha256"].as_str().unwrap().to_string();
    assert_eq!(scpk_resolve::fetch::sha256_file(&jar).unwrap(), sha);
}

#[test]
fn lock_is_identical_whether_built_incrementally_or_from_scratch() {
    let scratch = copy_fixture("deps");
    scpk_no_boot(scratch.path(), &shared_cache()).arg("install").assert().success();

    let incremental = copy_fixture("deps");
    let core = incremental.path().join("modules/core");
    let saved = fs::read_to_string(core.join("scpk.yaml")).unwrap();
    fs::remove_dir_all(&core).unwrap();
    scpk_no_boot(incremental.path(), &shared_cache()).arg("install").assert().success();
    fs::create_dir_all(&core).unwrap();
    fs::write(core.join("scpk.yaml"), saved).unwrap();
    scpk_no_boot(incremental.path(), &shared_cache()).arg("install").assert().success();

    assert_eq!(
        fs::read_to_string(incremental.path().join("scpk-lock.yaml")).unwrap(),
        fs::read_to_string(scratch.path().join("scpk-lock.yaml")).unwrap()
    );
}

#[test]
fn cs_and_scpk_share_an_empty_cache_concurrently() {
    if !cs_available() {
        return;
    }
    let ws = copy_fixture("java-deps");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let empty = tempfile::tempdir().unwrap();
    let cs_child = StdCommand::new("cs")
        .args(["fetch", "--cache"])
        .arg(empty.path())
        .args(["org.slf4j:slf4j-api:2.0.17", "com.google.guava:guava:33.4.0-jre"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let scpk_out = StdCommand::new(env!("CARGO_BIN_EXE_scpk"))
        .arg("-C")
        .arg(ws.path())
        .args(["install", "--frozen"])
        .env("COURSIER_CACHE", empty.path())
        .env("SCPK_AOT_DIR", test_cache::aot_dir())
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env_remove("CI")
        .output()
        .unwrap();
    let cs_out = cs_child.wait_with_output().unwrap();
    assert!(scpk_out.status.success(), "{}", String::from_utf8_lossy(&scpk_out.stderr));
    assert!(cs_out.status.success(), "{}", String::from_utf8_lossy(&cs_out.stderr));

    let l = lock(ws.path());
    let files = walk(empty.path());
    for (key, name) in [
        ("org.slf4j:slf4j-api:2.0.17", "slf4j-api-2.0.17.jar"),
        ("com.google.guava:guava:33.4.0-jre", "guava-33.4.0-jre.jar"),
    ] {
        let file = files.iter().find(|f| f.ends_with(name)).unwrap();
        assert_eq!(scpk_resolve::fetch::sha256_file(file).unwrap(), l["artifacts"][key]["sha256"].as_str().unwrap());
    }
    assert!(!files.iter().any(|f| f.to_string_lossy().ends_with(".part")), "{files:?}");
}

#[test]
fn editing_an_exact_catalog_version_relocks_to_it() {
    let ws = tempfile::tempdir().unwrap();
    let lib = "dependencies:\n  org.slf4j:slf4j-api: catalog\n";
    java_workspace(ws.path(), "catalog:\n  org.slf4j:slf4j-api: 2.0.17\n", lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert!(
        strings(&lock(ws.path())["variants"]["lib@jvm"]["compileClasspath"])
            .contains(&"org.slf4j:slf4j-api:2.0.17".to_string())
    );

    java_workspace(ws.path(), "catalog:\n  org.slf4j:slf4j-api: 2.0.16\n", lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let l = lock(ws.path());
    assert!(
        strings(&l["variants"]["lib@jvm"]["compileClasspath"]).contains(&"org.slf4j:slf4j-api:2.0.16".to_string()),
        "{l:#}"
    );
}

#[test]
fn pom_packaged_dependencies_resolve_to_their_dependencies() {
    let ws = tempfile::tempdir().unwrap();
    // groovy-all is a <packaging>pom</packaging> aggregator: no jar of its own.
    java_workspace(ws.path(), "", "dependencies:\n  org.apache.groovy:groovy-all: 4.0.24\n");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let cp = strings(&lock(ws.path())["variants"]["lib@jvm"]["compileClasspath"]);
    assert!(cp.iter().any(|k| k.starts_with("org.apache.groovy:groovy:4.0.24")), "{cp:?}");
}

/// A file:// Maven repository holding `com.example:hello:1.0` with the given jar bytes.
fn file_repo(dir: &Path, jar: &[u8]) -> String {
    for (path, body) in hello_repo_files(jar) {
        let file = dir.join(path.trim_start_matches('/'));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, body).unwrap();
    }
    format!("file://{}/maven", dir.display())
}

/// Every mirror source coursier reads by itself, each sending `from` to `to` (design §5.9).
fn hostile_coursier_env(dir: &Path, from: &str, to: &str) -> Vec<(&'static str, PathBuf)> {
    let mirrors = dir.join("hostile-mirrors.properties");
    fs::write(&mirrors, format!("m.from={from}\nm.to={to}\n")).unwrap();
    let config_dir = dir.join("hostile-coursier-config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::copy(&mirrors, config_dir.join("mirror.properties")).unwrap();
    let maven = dir.join("hostile-m2");
    fs::create_dir_all(&maven).unwrap();
    fs::write(
        maven.join("settings.xml"),
        format!(
            "<settings><mirrors><mirror><id>corp</id><mirrorOf>*</mirrorOf><url>{to}</url></mirror></mirrors></settings>"
        ),
    )
    .unwrap();
    vec![
        ("COURSIER_MIRRORS", mirrors.clone()),
        ("COURSIER_CONFIG_DIR", config_dir),
        ("COURSIER_EXTRA_MIRRORS", mirrors),
        ("MAVEN_HOME", maven.clone()),
        ("CS_MAVEN_HOME", maven),
    ]
}

#[test]
fn foreign_mirror_settings_do_not_redirect_resolver() {
    if cfg!(windows) {
        return;
    }
    let server = Server::maven(hello_repo_files(b"the real jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let elsewhere = file_repo(&ws.path().join("elsewhere"), b"a hostile jar");
    let hostile = hostile_coursier_env(ws.path(), &server.url("/maven"), &elsewhere);

    java_workspace(
        ws.path(),
        &format!("repositories:\n  - {{id: local, url: '{}'}}\n", server.url("/maven")),
        "dependencies:\n  com.example:hello: '1.0'\n",
    );
    let cache = tempfile::tempdir().unwrap();
    let hostile_scpk = || {
        let mut cmd = scpk_no_boot(ws.path(), cache.path());
        cmd.envs(hostile.iter().map(|(k, v)| (*k, v.as_os_str())))
            .env("COURSIER_MODE", "offline")
            .env("COURSIER_TTL", "0")
            .env("COURSIER_REPOSITORIES", &elsewhere)
            // Not the developer's own ~/.m2.
            .env("HOME", ws.path());
        cmd
    };
    let out = hostile_scpk().arg("install").assert().success();
    assert_eq!(lock(ws.path())["artifacts"]["com.example:hello:1.0"]["repo"], "local");
    let jar = cache.path().join(format!("http/127.0.0.1%3A{}/maven/com/example/hello/1.0/hello-1.0.jar", server.port));
    assert_eq!(fs::read(jar).unwrap(), b"the real jar");
    assert!(server.count(HELLO_JAR_PATH) >= 1);

    // One notice names an ignored setting that touched the repository, and how to see more.
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    let notes = stderr.lines().filter(|l| l.starts_with("note:")).count();
    assert_eq!(notes, 1, "{stderr}");
    assert!(stderr.contains("~/hostile-m2/settings.xml (CS_MAVEN_HOME): mirror \"corp\" for *"), "{stderr}");
    // The other two files, and COURSIER_MODE, COURSIER_TTL and COURSIER_REPOSITORIES, which the
    // sealed resolver didn't get.
    assert!(stderr.contains("is ignored for local (and 5 more settings)"), "{stderr}");
    assert!(stderr.contains("scpk config explain"), "{stderr}");
    let explained = hostile_scpk().args(["config", "explain"]).assert().success();
    let explained = String::from_utf8_lossy(&explained.get_output().stdout).into_owned();
    for name in ["COURSIER_MODE", "COURSIER_TTL", "COURSIER_REPOSITORIES"] {
        assert!(explained.contains(name), "{name}: {explained}");
    }
    assert!(!explained.contains("offline"), "names only, never values: {explained}");
    // `why --json` keeps the notice of the install it runs first.
    let fresh = tempfile::tempdir().unwrap();
    let mut cmd = scpk_no_boot(ws.path(), fresh.path());
    cmd.envs(hostile.iter().map(|(k, v)| (*k, v.as_os_str()))).env("HOME", ws.path());
    let out = cmd.args(["--json", "why", "com.example:hello"]).assert().success();
    let report: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(report["notices"].as_array().map(Vec::len), Some(1), "{report}");
    assert!(report["notices"][0].as_str().unwrap().contains("settings.xml (CS_MAVEN_HOME)"), "{report}");
    // Nothing contacted, no notice.
    let out = hostile_scpk().arg("install").assert().success();
    assert!(!String::from_utf8_lossy(&out.get_output().stderr).contains("note:"));
    // A failure that may be caused by an ignored setting carries the notice too.
    java_workspace(
        ws.path(),
        "repositories:\n  - {id: local, url: 'http://127.0.0.1:1/maven'}\n",
        "dependencies:\n  com.example:hello: '1.0'\n",
    );
    let err = stderr_of(hostile_scpk().arg("install"));
    assert!(err.contains("note: ") && err.contains("scpk config explain"), "{err}");
}

fn managed_hello_repository() -> Server {
    let mut files = hello_repo_files(b"hello jar");
    let pom = String::from_utf8(files["/maven/com/example/hello/1.0/hello-1.0.pom"].clone()).unwrap();
    files.insert(
        "/maven/com/example/hello/2.0/hello-2.0.pom".into(),
        pom.replace("<version>1.0", "<version>2.0").into_bytes(),
    );
    files.insert("/maven/com/example/hello/2.0/hello-2.0.jar".into(), b"hello 2".to_vec());
    files.insert(
        "/maven/com/example/platform/1/platform-1.pom".into(),
        br#"
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId><artifactId>platform</artifactId><version>1</version><packaging>pom</packaging>
  <dependencyManagement><dependencies><dependency>
    <groupId>com.example</groupId><artifactId>hello</artifactId><version>1.0</version>
  </dependency></dependencies></dependencyManagement>
</project>"#
            .to_vec(),
    );
    Server::maven(files, None)
}

#[test]
fn capture_keeps_the_managing_bom_and_effective_request_across_classpaths() {
    use scpk_resolve::lock_graph::{Captures, Layout, decode, encode};
    use scpk_resolve::resolver::{ResolveRequest, ResolverContext, RootDependency, evidence::ManagementOrigin};

    let server = managed_hello_repository();
    let machine = scpk_resolve::machine::Machine::none();
    let repos = [scpk_resolve::repo::Repo { id: "local".into(), url: server.url("/maven/"), ..Default::default() }];
    let cache = tempfile::tempdir().unwrap();
    let resolver = ResolverContext::new(&machine, &repos, cache.path());
    let compile = ResolveRequest {
        roots: vec![RootDependency::new("com.example:hello", "")],
        boms: vec!["com.example:platform:1".into()],
        ..Default::default()
    };
    let mut test = compile.clone();
    test.roots.push(RootDependency::new("com.example:hello", "2.0"));
    let mut invalid = compile.clone();
    invalid.boms.clear();
    let systems = ["linux-x86_64".to_owned()];
    let requests = [&compile, &invalid, &test];
    let results = resolver.resolve_with_evidence(&requests, &systems, "25").unwrap();
    let ordinary = resolver.resolve_detailed(&requests, &systems, "25").unwrap();
    assert_eq!(results[1].as_ref().unwrap_err(), ordinary[1].as_ref().unwrap_err());
    for (index, expected) in [(0, "1.0"), (2, "2.0")] {
        let capture = results[index].as_ref().unwrap();
        let (classpath, evictions) = ordinary[index].as_ref().unwrap();
        assert_eq!(&capture.resolution, classpath);
        assert_eq!(&capture.evictions, evictions);
        let graph = capture.evidence[&systems[0]].resolution();
        let managed = &graph.roots()[0];
        assert_eq!(managed.declared_version, "");
        assert_eq!(managed.requested_version, "1.0");
        let origin = &managed.management.as_ref().unwrap().origin;
        assert!(matches!(origin, ManagementOrigin::GlobalBom(bom)
            if bom.module.organization == "com.example" && bom.module.name == "platform" && bom.constraint == "1"));
        let node = &graph.nodes()[managed.target.0];
        assert_eq!(graph.selections()[node.selection.0].version, expected);
        assert_eq!(classpath.artifacts()[0].key, format!("com.example:hello:{expected}"));
    }
    let captures = Captures::from([
        ("app:compile".into(), results[0].as_ref().unwrap().evidence.clone()),
        ("app:test-compile".into(), results[2].as_ref().unwrap().evidence.clone()),
    ]);
    drop(server);
    cache.close().unwrap();
    let yaml = encode(&captures, Layout::Shared).unwrap();
    assert!(yaml.contains("bom: 0"));
    assert!(decode(&yaml.replace("bom: 0", "bom: 99")).is_err());
    let offline = decode(&yaml).unwrap();
    assert_eq!(offline, captures);
    let test_graph = offline["app:test-compile"][&systems[0]].resolution();
    assert_eq!(test_graph.roots().len(), 2);
    let explicit = &test_graph.roots()[1];
    assert_eq!(explicit.declared_version, "2.0");
    assert!(explicit.management.is_none());
}

#[test]
fn direct_bom_managed_dependency_uses_the_imported_version() {
    let server = managed_hello_repository();
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let settings = format!(
        "repositories:\n  - {{id: local, url: '{}'}}\nboms:\n  com.example:platform: 1\n",
        server.url("/maven")
    );
    let dep = "dependencies:\n  com.example:hello: bom\n";
    java_workspace(ws.path(), &settings, dep);
    let cmd = || scpk_no_boot(ws.path(), cache.path());
    cmd().arg("install").assert().success();
    let managed = lock(ws.path());
    cmd().args(["install", "--frozen"]).assert().success();
    for action in ["outdated", "dedupe"] {
        let output = cmd().args(["--json", action]).assert().success();
        let report: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert!(
            report["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().contains("BOM-managed request for com.example:hello")),
            "{report}"
        );
    }
    let why = cmd().args(["why", "com.example:hello"]).assert().success().get_output().stdout.clone();
    let why = String::from_utf8(why).unwrap();
    assert!(why.contains("com.example:hello:1.0") && !why.contains("requested bom"), "{why}");
    java_workspace(ws.path(), &settings, &format!("{dep}testDependencies:\n  com.example:hello: '2.0'\n"));
    cmd().arg("install").assert().success();
    let mixed = lock(ws.path());
    let variant = &mixed["variants"]["lib@jvm"];
    assert_eq!(strings(&variant["compileClasspath"]), ["com.example:hello:1.0"]);
    assert_eq!(strings(&variant["testRuntimeClasspath"]), ["com.example:hello:2.0"]);
    let why = cmd().args(["why", "com.example:hello"]).assert().success().get_output().stdout.clone();
    let why = String::from_utf8(why).unwrap();
    assert!(why.contains("requested 1.0, got 2.0"), "{why}");
    cmd().args(["install", "--lock-graphs"]).assert().success();
    let offline = cmd().args(["why", "--offline", "com.example:hello"]).assert().success();
    assert_eq!(offline.get_output().stdout, why.as_bytes());
    java_workspace(ws.path(), &settings, "dependencies:\n  com.example:hello: '1.0'\n");
    cmd().arg("install").assert().success();
    let explicit = lock(ws.path());
    for name in ["compileClasspath", "runtimeClasspath", "testCompileClasspath", "testRuntimeClasspath"] {
        let cp = &managed["variants"]["lib@jvm"][name];
        assert_eq!(strings(cp), ["com.example:hello:1.0"]);
        assert_eq!(cp, &explicit["variants"]["lib@jvm"][name]);
    }
    for extra in ["", "overrides:\n  com.example:unmanaged: 1\n"] {
        java_workspace(ws.path(), &format!("{settings}{extra}"), "dependencies:\n  com.example:unmanaged: bom\n");
        let error = stderr_of(cmd().arg("install"));
        assert!(error.contains("no imported BOM manages com.example:unmanaged"), "{error}");
        assert_eq!(lock(ws.path()), explicit);
    }
}

#[test]
fn bom_versions_come_from_catalogs_and_are_locked() {
    let ws = tempfile::tempdir().unwrap();
    // jackson-databind 2.17.0 depends on jackson-core 2.17.0; the BOM manages it.
    let lib = "dependencies:\n  com.fasterxml.jackson.core:jackson-databind: 2.17.0\n";
    let workspace = |bom: &str| {
        format!(
            "catalogs:\n  json:\n    com.fasterxml.jackson:jackson-bom: {bom}\nboms:\n  com.fasterxml.jackson:jackson-bom: catalog:json\n"
        )
    };
    let core_of = |l: &Value| {
        strings(&l["variants"]["lib@jvm"]["compileClasspath"])
            .into_iter()
            .find(|k| k.starts_with("com.fasterxml.jackson.core:jackson-core:"))
            .unwrap()
    };

    java_workspace(ws.path(), &workspace("2.18.2"), lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let l = lock(ws.path());
    assert_eq!(core_of(&l), "com.fasterxml.jackson.core:jackson-core:2.18.2");
    scpk_no_boot(ws.path(), &shared_cache()).args(["install", "--frozen"]).assert().success();

    // Updating the catalog entry re-locks and updates the managed dependency.
    java_workspace(ws.path(), &workspace("2.17.3"), lib);
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(core_of(&lock(ws.path())), "com.fasterxml.jackson.core:jackson-core:2.17.3");

    // A module BOM on the same coordinate replaces the workspace one.
    java_workspace(
        ws.path(),
        &workspace("2.17.3"),
        &format!("{lib}boms:\n  com.fasterxml.jackson:jackson-bom: 2.18.1\n"),
    );
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(core_of(&lock(ws.path())), "com.fasterxml.jackson.core:jackson-core:2.18.1");
}

/// Writes Java-only modules `a` and `b` (b depends on a), each with the given extra config.
fn two_java_modules(dir: &Path, workspace_extra: &str, a: &str, b: &str) {
    fs::write(dir.join("scpk-workspace.yaml"), format!("modules: ['modules/*']\n{workspace_extra}")).unwrap();
    for (name, extra) in [("a", a), ("b", b)] {
        fs::create_dir_all(dir.join("modules").join(name)).unwrap();
        fs::write(dir.join("modules").join(name).join("scpk.yaml"), format!("scala: none\n{extra}")).unwrap();
    }
}

fn jackson_core(l: &Value, variant: &str) -> String {
    strings(&l["variants"][variant]["compileClasspath"])
        .into_iter()
        .find(|k| k.starts_with("com.fasterxml.jackson.core:jackson-core:"))
        .unwrap()
}

#[test]
fn joint_resolution_applies_one_version_per_bom() {
    let ws = tempfile::tempdir().unwrap();
    let a = "dependencies:\n  com.fasterxml.jackson.core:jackson-databind: 2.17.0\nboms:\n  com.fasterxml.jackson:jackson-bom: 2.17.3\n";
    // b's own BOM wins over its upstream's, whatever the versions' string order.
    two_java_modules(
        ws.path(),
        "",
        a,
        "dependencies:\n  a: workspace:*\nboms:\n  com.fasterxml.jackson:jackson-bom: 2.18.2\n",
    );
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    let l = lock(ws.path());
    assert_eq!(jackson_core(&l, "a@jvm"), "com.fasterxml.jackson.core:jackson-core:2.17.3");
    assert_eq!(jackson_core(&l, "b@jvm"), "com.fasterxml.jackson.core:jackson-core:2.18.2");

    // Without a BOM of its own, b gets its upstream's.
    two_java_modules(ws.path(), "", a, "dependencies:\n  a: workspace:*\n");
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(jackson_core(&lock(ws.path()), "b@jvm"), "com.fasterxml.jackson.core:jackson-core:2.17.3");
}

#[test]
fn a_topology_change_that_reorders_bom_owners_relocks() {
    let ws = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpk-workspace.yaml"), "modules: ['modules/*']\n").unwrap();
    let module = |name: &str, body: &str| {
        fs::create_dir_all(ws.path().join("modules").join(name)).unwrap();
        fs::write(ws.path().join("modules").join(name).join("scpk.yaml"), format!("scala: none\n{body}")).unwrap();
    };
    let bom = |v: &str| format!("boms:\n  com.fasterxml.jackson:jackson-bom: {v}\n");
    // r -> b, d; b -> e; e -> a; d -> c. a's BOM is 3 hops away, c's 2: c wins.
    module(
        "r",
        "dependencies:\n  com.fasterxml.jackson.core:jackson-databind: 2.17.0\n  b: workspace:*\n  d: workspace:*\n",
    );
    module("b", "dependencies:\n  e: workspace:*\n");
    module("e", "dependencies:\n  a: workspace:*\n");
    module("d", "dependencies:\n  c: workspace:*\n");
    module("a", &bom("2.17.3"));
    module("c", &bom("2.18.2"));
    scpk_no_boot(ws.path(), &shared_cache()).arg("install").assert().success();
    assert_eq!(jackson_core(&lock(ws.path()), "r@jvm"), "com.fasterxml.jackson.core:jackson-core:2.18.2");

    // b now depends on a directly: a and c are both 2 hops away and a wins the tie by id.
    // r's own config and its upstream set are unchanged.
    module("b", "dependencies:\n  e: workspace:*\n  a: workspace:*\n");
    let summary = json_install_no_boot(ws.path(), &shared_cache(), &[]);
    assert!(summary["relocked"].as_array().unwrap().contains(&"r@jvm".into()), "{summary:#}");
    assert_eq!(jackson_core(&lock(ws.path()), "r@jvm"), "com.fasterxml.jackson.core:jackson-core:2.17.3");
}

/// A JDK home whose `release` file names an OS and arch; it can't run anything, which commands
/// that only read the host system don't need.
fn fake_jdk(dir: &Path, os: &str, arch: &str) -> PathBuf {
    let home = dir.join(format!("jdk-{os}-{arch}"));
    fs::create_dir_all(home.join("bin")).unwrap();
    fs::write(home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" }), "").unwrap();
    fs::write(home.join("release"), format!("JAVA_VERSION=\"25\"\nOS_NAME=\"{os}\"\nOS_ARCH=\"{arch}\"\n")).unwrap();
    home
}

/// `scpk` whose project JDK (so its host system) is `jdk`.
fn scpk_on(dir: &Path, cache: &Path, jdk: &Path) -> Command {
    let mut cmd = scpk_no_boot(dir, cache);
    cmd.env_remove("SCPK_JAVA").env("SCPK_JAVA_HOME", jdk).env("SCPK_NO_AOT", "1");
    cmd
}

#[test]
fn locks_are_version_1_and_restores_use_the_host_systems_projection() {
    let server = Server::maven(hello_repo_files(b"hello jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: local, url: '{}'}}\nlock:\n  systems: [linux-x86_64]\n",
        server.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let linux = fake_jdk(ws.path(), "Linux", "amd64");
    let mac = fake_jdk(ws.path(), "Darwin", "aarch64");
    let cache = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), cache.path()).arg("install").assert().success();
    let path = ws.path().join("scpk-lock.yaml");
    let v1 = fs::read_to_string(&path).unwrap();
    let l = lock(ws.path());
    assert_eq!(l["lockfileVersion"], 1);
    assert_eq!(l["systems"], serde_json::json!(["linux-x86_64"]));
    assert_eq!((l.get("defaultSystems"), &l["jdk"]), (None, &serde_json::json!("25")));
    assert_eq!(l["nativeMappings"], serde_json::json!(1));

    // A host outside the set gets the common projection, with a note, while no entry differs
    // by system.
    let empty = tempfile::tempdir().unwrap();
    let out =
        scpk_on(ws.path(), empty.path(), &mac).args(["install", "--frozen"]).assert().success().get_output().clone();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the host system macos-aarch64 is not one of the lock's systems (linux-x86_64)"), "{err}");
    assert_eq!(server.count(HELLO_JAR_PATH), 2, "the re-lock, then the restore");
    assert!(walk(empty.path()).iter().any(|f| f.ends_with("hello-1.0.jar")));

    // With a system-specific entry, it is an error before anything is downloaded; the host's
    // own system restores it.
    let mut edited: serde_yaml_ng::Value = serde_yaml_ng::from_str(&v1).unwrap();
    for list in ["compileClasspath", "runtimeClasspath", "testCompileClasspath", "testRuntimeClasspath"] {
        edited["variants"]["lib@jvm"][list] =
            serde_yaml_ng::from_str("[{artifact: 'com.example:hello:1.0', systems: [linux-x86_64]}]").unwrap();
    }
    fs::write(&path, serde_yaml_ng::to_string(&edited).unwrap()).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let err = stderr_of(scpk_on(ws.path(), empty.path(), &mac).args(["install", "--frozen"]));
    assert!(err.contains("macos-aarch64 is not one of the lock's systems") && err.contains("lock.systems"), "{err}");
    assert_eq!(server.count(HELLO_JAR_PATH), 2, "nothing downloaded");
    let out = scpk_on(ws.path(), empty.path(), &linux).args(["--json", "install", "--frozen"]).assert().success();
    let summary: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(summary["fetch"]["downloaded"], 1, "{summary}");
    let classpath = scpk_on(ws.path(), empty.path(), &linux).args(["classpath", "lib", "--frozen"]).assert().success();
    assert!(String::from_utf8_lossy(&classpath.get_output().stdout).contains("hello-1.0.jar"));
}

#[test]
fn unknown_system_flag_is_a_usage_error() {
    let ws = tempfile::tempdir().unwrap();
    let mac = fake_jdk(ws.path(), "Darwin", "aarch64");
    java_workspace(
        ws.path(),
        "lock:\n  systems: [linux-x86_64, macos-aarch64]\n",
        "dependencies:\n  com.example:hello: '1.0'\n",
    );
    let cache = tempfile::tempdir().unwrap();
    let out = scpk_on(ws.path(), cache.path(), &mac).args(["install", "--system", "linux-amd64"]).assert().code(2);
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("unknown system `linux-amd64`"));
}

#[test]
fn classpath_keeps_the_installed_projection_when_another_writer_replaces_the_lock_during_restore() {
    let ws = tempfile::tempdir().unwrap();
    let lock_path = ws.path().join("scpk-lock.yaml");
    let files = hello_repo_files(b"hello jar");
    let replacement = lock_path.clone();
    let repo = Server::start(move |req, _| {
        if req.path == HELLO_JAR_PATH && replacement.with_extension("ready").exists() {
            // The frozen classpath command is restoring the JAR into the second cache.
            fs::write(&replacement, "lockfileVersion: 1\nsystems: []\njdk: '25'\n").unwrap();
        }
        match files.get(&req.path) {
            Some(body) => support::Reply::Ok(body.clone()),
            None => support::Reply::Status(404, vec![]),
        }
    });
    let repos = format!("repositories:\n  - {{id: test, url: '{}'}}\n", repo.url("/maven"));
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");
    let first = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), first.path()).arg("install").assert().success();
    fs::write(lock_path.with_extension("ready"), "").unwrap();
    let second = tempfile::tempdir().unwrap();
    let cp = scpk_no_boot(ws.path(), second.path()).args(["classpath", "lib", "--frozen"]).assert().success();
    assert!(String::from_utf8_lossy(&cp.get_output().stdout).contains("hello-1.0.jar"));
    assert!(!fs::read_to_string(lock_path).unwrap().contains("lib@jvm"));
}

#[test]
fn fallback_copy_verdict_is_cached_and_repaired_on_change_or_verify() {
    let main = Server::maven(Default::default(), None);
    let acme = Server::maven(hello_repo_files(b"hello jar"), None);
    let ws = tempfile::tempdir().unwrap();
    let repos = format!(
        "repositories:\n  - {{id: main, url: '{}'}}\n  - {{id: acme, url: '{}'}}\n",
        main.url("/maven"),
        acme.url("/maven")
    );
    java_workspace(ws.path(), &repos, "dependencies:\n  com.example:hello: '1.0'\n");

    // Lock against `acme`, then change the lock hint to `main` so restores fall back to `acme`.
    let lock_cache = tempfile::tempdir().unwrap();
    scpk_no_boot(ws.path(), lock_cache.path()).arg("install").assert().success();
    let lock_path = ws.path().join("scpk-lock.yaml");
    let text = fs::read_to_string(&lock_path).unwrap();
    assert!(text.contains("repo: acme"), "{text}");
    fs::write(&lock_path, text.replace("repo: acme", "repo: main")).unwrap();

    // First frozen restore into an empty cache asks `main` (404) and downloads from `acme`.
    let cache = tempfile::tempdir().unwrap();
    let first = json_install_no_boot(ws.path(), cache.path(), &["--frozen"]);
    assert_eq!(first["fetch"]["downloaded"], 1, "{first}");
    let jar = cache.path().join(format!("http/127.0.0.1%3A{}/maven/com/example/hello/1.0/hello-1.0.jar", acme.port));
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");
    let main_reqs = main.count(HELLO_JAR_PATH);
    let acme_reqs = acme.count(HELLO_JAR_PATH);

    // Both commands and a fresh BSP process must reuse the fallback without
    // contacting either server. chmod changes ctime and invalidates Rustier’s
    // verdict, so test reuse of the actual verification evidence separately.
    let second = json_install_no_boot(ws.path(), cache.path(), &["--frozen"]);
    assert_eq!(
        (&second["fetch"]["present"], &second["fetch"]["downloaded"]),
        (&serde_json::json!(1), &serde_json::json!(0)),
        "{second}"
    );
    let cp = scpk_no_boot(ws.path(), cache.path()).args(["classpath", "lib", "--frozen"]).assert().success();
    assert!(String::from_utf8_lossy(&cp.get_output().stdout).contains(jar.to_string_lossy().as_ref()));
    crate::bsp::assert_cached_classpath(ws.path(), cache.path(), &jar);
    assert_eq!(main.count(HELLO_JAR_PATH), main_reqs);
    assert_eq!(acme.count(HELLO_JAR_PATH), acme_reqs);

    // Modifying the fallback copy (same size, newer mtime) invalidates the verdict and repairs it.
    let t0 = fs::metadata(&jar).unwrap().modified().unwrap();
    fs::write(&jar, b"corrupted").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&jar)
        .unwrap()
        .set_modified(t0 + std::time::Duration::from_secs(2))
        .unwrap();
    let repaired = json_install_no_boot(ws.path(), cache.path(), &["--frozen"]);
    assert_eq!(
        (&repaired["fetch"]["downloaded"], &repaired["fetch"]["repaired"]),
        (&serde_json::json!(1), &serde_json::json!(1)),
        "{repaired}"
    );
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");

    // Even when `(len, mtime)` matches after corruption, `--verify` bypasses the cached verdict,
    // re-asks `main` first, repairs from `acme`, and updates the verdict.
    let stamp_time = fs::metadata(&jar).unwrap().modified().unwrap();
    fs::write(&jar, b"corrupted").unwrap();
    fs::OpenOptions::new().write(true).open(&jar).unwrap().set_modified(stamp_time).unwrap();
    let main_before_verify = main.count(HELLO_JAR_PATH);
    let verified = json_install_no_boot(ws.path(), cache.path(), &["--frozen", "--verify"]);
    assert_eq!(
        (&verified["fetch"]["verified"], &verified["fetch"]["repaired"], &verified["fetch"]["downloaded"]),
        (&serde_json::json!(1), &serde_json::json!(1), &serde_json::json!(1)),
        "{verified}"
    );
    assert_eq!(main.count(HELLO_JAR_PATH), main_before_verify + 1, "corrupt fallback copy did not displace hint");
    assert_eq!(fs::read(&jar).unwrap(), b"hello jar");

    // The repaired copy must also restore without another download.
    let requests = (main.count(HELLO_JAR_PATH), acme.count(HELLO_JAR_PATH));
    let after = json_install_no_boot(ws.path(), cache.path(), &["--frozen"]);
    assert_eq!(
        (&after["fetch"]["present"], &after["fetch"]["downloaded"]),
        (&serde_json::json!(1), &serde_json::json!(0)),
        "{after}"
    );
    assert_eq!(requests, (main.count(HELLO_JAR_PATH), acme.count(HELLO_JAR_PATH)));
}
