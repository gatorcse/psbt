//! `scpm ide metals-v2` (`.metals/mbt.json`), `scpm ide idea` (IntelliJ project files),
//! `scpm ide bsp` (`.bsp/scpm.json`), and `--print-command` on `scpm run` / `scpm test` on the
//! fixture workspaces. They resolve with the resolver sidecar and fetch sources jars through it,
//! so they need the staged resolver and network access, and are skipped with a message without
//! the resolver.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

use crate::{fixture_lock, shared_daemon, support, test_cache};

/// The resolver sidecar and a JDK, which lock the fixtures and fetch sources jars.
fn resolver_available() -> bool {
    let has_resolver = scpm::helpers::jars(scpm::helpers::Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_resolver && has_java) {
        support::skip("needs a JDK and the resolver (run `sbt resolver/stage` in worker/)");
        return false;
    }
    true
}

fn shared_cache() -> PathBuf {
    test_cache::coursier_cache()
}

fn copy_fixture(name: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

/// Copies `name` and seeds a cached `scpm-lock.yaml` so tests that don't exercise initial
/// locking skip starting a cold resolver JVM.
fn locked_copy_fixture(name: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    fixture_lock::seed_lock(name, &src, dir.path(), &shared_cache());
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

fn scpm(dir: &Path) -> Command {
    scpm_with_cache(dir, &shared_cache())
}

fn scpm_with_cache(dir: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPM_AOT_DIR", test_cache::aot_dir())
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS");
    cmd
}

/// An isolated coursier cache seeded with binary artifacts from [`shared_cache`] (skipping
/// `*-sources.jar` and in-flight temp files), so concurrent tests fetching sources jars into the
/// shared cache cannot alter what `--no-sources` or `install` sees mid-test.
fn isolated_cache_without_sources() -> tempfile::TempDir {
    let cache = tempfile::tempdir().unwrap();
    let shared = shared_cache();
    if shared.is_dir() {
        copy_non_sources(&shared, cache.path());
    }
    cache
}

fn copy_non_sources(from: &Path, to: &Path) {
    let entries = match fs::read_dir(from) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => panic!("{}: {e}", from.display()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || name_str.ends_with(".part")
            || name_str.ends_with(".lock")
            || name_str.ends_with(".tmp")
            || name_str.contains("-sources.jar")
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let src = entry.path();
        let dst = to.join(name);
        if ft.is_dir() {
            fs::create_dir_all(&dst).unwrap();
            copy_non_sources(&src, &dst);
        } else if ft.is_file()
            && let Err(e) = fs::hard_link(&src, &dst).or_else(|_| fs::copy(&src, &dst).map(|_| ()))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            panic!("copy {} -> {}: {e}", src.display(), dst.display());
        }
    }
}

fn run_json(dir: &Path, args: &[&str]) -> Value {
    run_json_with(scpm(dir), args)
}

fn run_json_with(mut cmd: Command, args: &[&str]) -> Value {
    let out = cmd.arg("--json").args(args).assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn stderr(dir: &Path, args: &[&str]) -> String {
    stderr_with(scpm(dir), args)
}

fn stderr_with(mut cmd: Command, args: &[&str]) -> String {
    let out = cmd.args(args).assert().success().get_output().stderr.clone();
    String::from_utf8(out).unwrap()
}

fn mbt(dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join(".metals/mbt.json")).unwrap()).unwrap()
}

fn sorted(v: &Value) -> Vec<String> {
    let mut s = strings(v);
    s.sort();
    s
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(|s| s.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The shape every generated mbt.json must have (Metals v2 `MbtBuild`): each namespace has the
/// schema's required keys, references only known dependency modules and namespaces, and every
/// jar (and sources jar) is a `file:` URI of an existing file.
fn check_mbt_shape(m: &Value) {
    let modules = m["dependencyModules"].as_array().unwrap();
    let ids: BTreeSet<&str> = modules.iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), modules.len(), "dependency module ids are unique");
    for d in modules {
        for key in ["jar", "sources"] {
            if let Some(uri) = d[key].as_str() {
                let path = uri.strip_prefix("file://").unwrap_or_else(|| panic!("{key} is a file URI: {uri}"));
                assert!(Path::new(path).is_file(), "{uri} exists");
            }
        }
        assert!(d.as_object().unwrap().keys().all(|k| ["id", "jar", "sources"].contains(&k.as_str())));
    }
    let namespaces = m["namespaces"].as_object().unwrap();
    for (name, ns) in namespaces {
        for key in ["sources", "dependencyModules", "dependsOn"] {
            assert!(ns[key].is_array(), "{name}.{key} is required");
        }
        for id in strings(&ns["dependencyModules"]) {
            assert!(ids.contains(id.as_str()), "{name} references unknown module {id}");
        }
        for dep in strings(&ns["dependsOn"]) {
            assert!(namespaces.contains_key(&dep), "{name} depends on unknown namespace {dep}");
        }
        for s in strings(&ns["sources"]) {
            assert!(!s.starts_with('/') && !s.contains('\\'), "sources are workspace-relative: {s}");
        }
    }
}

#[test]
fn mbt_json_for_the_app_fixture() {
    if !resolver_available() {
        return;
    }
    let ws = copy_fixture("app");
    let summary = run_json(ws.path(), &["ide", "metals-v2"]);
    assert_eq!(summary["path"], ".metals/mbt.json");
    assert_eq!(summary["written"], true);
    let m = mbt(ws.path());
    check_mbt_shape(&m);
    let ns = &m["namespaces"];
    let names: Vec<&String> = ns.as_object().unwrap().keys().collect();
    assert_eq!(
        names,
        [
            "app@jvm-3",
            "app@jvm-3:test",
            "javalib@jvm",
            "javalib@jvm:test",
            "util@jvm-2.13",
            "util@jvm-2.13:test",
            "util@jvm-3",
            "util@jvm-3:test"
        ],
        "a namespace per variant plus a `:test` one, as Metals' Maven importer does"
    );

    let app = &ns["app@jvm-3"];
    assert_eq!(app["scalaVersion"], "3.9.0");
    assert_eq!(sorted(&app["dependsOn"]), ["javalib@jvm", "util@jvm-3"]);
    assert_eq!(strings(&app["sources"]), ["modules/app/src/main/scala", "modules/app/src/main/java"]);
    assert_eq!(app["mainClasses"], serde_json::json!([{"className": "app.Main"}]));
    assert_eq!(strings(&app["classDirectories"]), [".scpm/out/app@jvm-3/classes"]);
    assert!(app["javaHome"].as_str().is_some_and(|h| Path::new(h).join("bin").exists()), "{app}");
    let app_deps = strings(&app["dependencyModules"]);
    assert!(app_deps.contains(&"org.typelevel:cats-core_3:2.13.0".to_string()), "{app_deps:?}");
    assert!(!app_deps.iter().any(|d| d.contains("munit")), "test dependencies stay out of the main namespace");

    let app_test = &ns["app@jvm-3:test"];
    assert_eq!(strings(&app_test["dependsOn"])[0], "app@jvm-3", "a test namespace depends on its main one");
    assert_eq!(sorted(&app_test["dependsOn"]), ["app@jvm-3", "javalib@jvm", "util@jvm-3"]);
    assert!(strings(&app_test["dependencyModules"]).contains(&"org.scalameta:munit_3:1.2.1".to_string()));
    assert!(app_test.get("mainClasses").is_none());

    let util213 = &ns["util@jvm-2.13"];
    assert_eq!(util213["scalaVersion"], "2.13.18");
    assert!(strings(&util213["sources"]).contains(&"modules/util/src/main/scala-2.13".to_string()));
    assert!(strings(&util213["dependencyModules"]).contains(&"org.typelevel:cats-core_2.13:2.13.0".to_string()));
    let javalib = &ns["javalib@jvm"];
    assert!(javalib.get("scalaVersion").is_none(), "Java-only variants have no Scala version");
    assert!(javalib.get("scalacOptions").is_none());

    // Sources jars are fetched on demand and are not recorded in the lock.
    let cats =
        m["dependencyModules"].as_array().unwrap().iter().find(|d| d["id"] == "org.typelevel:cats-core_3:2.13.0");
    assert!(cats.unwrap()["sources"].as_str().unwrap().ends_with("cats-core_3-2.13.0-sources.jar"));
    assert!(!read(ws.path(), "scpm-lock.yaml").contains("sources"), "the lock has no sources jars");
}

#[test]
fn mbt_json_options_and_classpaths_for_basic_deps_and_java_deps() {
    if !resolver_available() {
        return;
    }
    let basic = locked_copy_fixture("basic");
    scpm(basic.path()).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let m = mbt(basic.path());
    check_mbt_shape(&m);
    let core213 = &m["namespaces"]["core@jvm-2.13"];
    assert_eq!(strings(&core213["scalacOptions"]), ["-deprecation", "-feature", "-Werror", "-Xsource:3"]);
    assert_eq!(strings(&core213["dependsOn"]), ["util@jvm-2.13"]);
    let javalib = &m["namespaces"]["javalib@jvm"];
    assert_eq!(strings(&javalib["javacOptions"]), ["-Xlint:all"]);
    assert!(strings(&javalib["dependencyModules"]).contains(&"org.slf4j:slf4j-api:2.0.17".to_string()));
    // Upstream variants are transitive, as on the locked classpath.
    assert_eq!(sorted(&m["namespaces"]["cli@jvm-3"]["dependsOn"]), ["core@jvm-3", "javalib@jvm", "util@jvm-3"]);

    let deps = locked_copy_fixture("deps");
    scpm(deps.path()).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let m = mbt(deps.path());
    check_mbt_shape(&m);
    let core = strings(&m["namespaces"]["core@jvm-3"]["dependencyModules"]);
    assert!(core.iter().any(|d| d.starts_with("com.google.guava:guava:33.4.0-jre")), "{core:?}");
    assert!(!core.iter().any(|d| d.starts_with("com.google.code.findbugs:jsr305")), "exclusions hold");
    // The classpath is the lock's: every locked compile artifact is there, in order.
    let lock: serde_yaml_ng::Value = serde_yaml_ng::from_str(&read(deps.path(), "scpm-lock.yaml")).unwrap();
    let locked: Vec<String> = lock["variants"]["core@jvm-3"]["compileClasspath"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(|e| e.as_str().map(str::to_string))
        .collect();
    assert_eq!(core, locked);

    let java = locked_copy_fixture("java-deps");
    scpm(java.path()).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let m = mbt(java.path());
    check_mbt_shape(&m);
    assert_eq!(strings(&m["namespaces"]["javadeps@jvm"]["sources"]), ["src/main/scala", "src/main/java"]);
}

#[test]
fn mbt_json_regeneration_is_a_noop_when_nothing_changed() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let cache = isolated_cache_without_sources();
    let lock = read(ws.path(), "scpm-lock.yaml");
    scpm_with_cache(ws.path(), cache.path()).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let path = ws.path().join(".metals/mbt.json");
    let before = fs::read_to_string(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
    }
    std::thread::sleep(std::time::Duration::from_millis(20));

    assert_eq!(
        run_json_with(scpm_with_cache(ws.path(), cache.path()), &["ide", "metals-v2", "--no-sources"])["written"],
        false
    );
    // A non-frozen install regenerates scpm's mbt.json, but skips the write when unchanged.
    let err = stderr_with(scpm_with_cache(ws.path(), cache.path()), &["install"]);
    assert!(!err.contains("mbt.json"), "{err}");
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified, "the file is not rewritten");
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    scpm_with_cache(ws.path(), cache.path()).args(["ide", "idea", "--no-sources"]).assert().success();
    scpm_with_cache(ws.path(), cache.path()).arg("install").assert().success();
    assert_eq!(read(ws.path(), "scpm-lock.yaml"), lock, "IDE generation never changes the lock");

    // A config change that doesn't re-lock anything still reaches mbt.json on install.
    let util = ws.path().join("modules/util/scpm.yaml");
    let mut text = fs::read_to_string(&util).unwrap();
    text.push_str("scalacOptions: [-deprecation]\n");
    fs::write(&util, text).unwrap();
    let err = stderr_with(scpm_with_cache(ws.path(), cache.path()), &["install"]);
    assert!(err.contains("updated .metals/mbt.json"), "{err}");
    assert_eq!(strings(&mbt(ws.path())["namespaces"]["util@jvm-3"]["scalacOptions"]), ["-deprecation"]);
    // Frozen installs never touch IDE files.
    fs::remove_file(&path).unwrap();
    fs::write(&path, "{}").unwrap();
    scpm_with_cache(ws.path(), cache.path()).args(["install", "--frozen"]).assert().success();
    assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
}

#[test]
fn compile_refreshes_ide_files_without_fetching_sources() {
    if cfg!(windows) || !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let dir = ws.path();
    scpm(dir).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    scpm(dir).args(["ide", "idea", "--no-sources"]).assert().success();
    let lock = read(dir, "scpm-lock.yaml");
    // scalacOptions don't re-lock anything, but they reach the IDE files through `compile`.
    let util = dir.join("modules/util/scpm.yaml");
    fs::write(&util, format!("{}scalacOptions: [-deprecation]\n", read(dir, "modules/util/scpm.yaml"))).unwrap();
    // Nothing is re-locked and the refresh uses only cached sources jars, so the resolver
    // sidecar never starts: an unusable sidecar classpath would show if it did.
    let out = scpm(dir)
        .env("SCPM_RESOLVER_CLASSPATH", "/nonexistent/resolver.jar")
        .envs(shared_daemon::env())
        .args(["compile", "javalib"])
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8(out).unwrap();
    assert!(err.contains("updated"), "{err}");
    assert_eq!(strings(&mbt(dir)["namespaces"]["util@jvm-3"]["scalacOptions"]), ["-deprecation"]);
    assert!(read(dir, ".idea/scala_compiler.xml").contains("<parameter value=\"-deprecation\" />"));
    assert!(!err.contains("resolver") && !err.contains("SCPM_RESOLVER_CLASSPATH"), "no sidecar: {err}");
    assert!(!dir.join(".scpm/ide/no-sources").exists(), "no sources fetch was attempted");
    assert_eq!(read(dir, "scpm-lock.yaml"), lock);
}

#[test]
fn install_leaves_an_mbt_json_it_did_not_write_alone() {
    if !resolver_available() {
        return;
    }
    let ws = copy_fixture("deps");
    let dir = ws.path();
    let append = |rel: &str, text: &str| fs::write(dir.join(rel), format!("{}{text}", read(dir, rel))).unwrap();
    scpm(dir).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    // Metals merged several importers' output into the file: it isn't scpm's any more.
    let path = dir.join(".metals/mbt.json");
    fs::write(&path, "{\"namespaces\": {\"other\": {}}}\n").unwrap();
    append("modules/util/scpm.yaml", "javacOptions: [-Xlint:all]\n");
    scpm(dir).arg("install").assert().success();
    assert_eq!(read(dir, ".metals/mbt.json"), "{\"namespaces\": {\"other\": {}}}\n");
    // The explicit command takes it back, and then install maintains it again.
    scpm(dir).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let ours = read(dir, ".metals/mbt.json");
    append("modules/util/scpm.yaml", "scalacOptions: [-deprecation]\n");
    scpm(dir).arg("install").assert().success();
    assert_ne!(read(dir, ".metals/mbt.json"), ours);

    // With a Metals importer script, Metals writes the file: install doesn't, even when enabled.
    fs::write(dir.join("scpm.mbt.sh"), "exec scpm ide metals-v2 --output \"$MBT_OUTPUT_FILE\"\n").unwrap();
    append("scpm-workspace.yaml", "ide: {metals: true}\n");
    let before = read(dir, ".metals/mbt.json");
    append("modules/core/scpm.yaml", "mainClass: x.Main\n");
    let err = stderr(dir, &["install"]);
    assert!(err.contains("Metals runs the importer `scpm.mbt.sh`"), "{err}");
    assert_eq!(read(dir, ".metals/mbt.json"), before);
}

#[test]
fn idea_leaves_intellij_files_it_did_not_write_alone() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let cache = isolated_cache_without_sources();
    let dir = ws.path();
    fs::create_dir_all(dir.join(".idea/modules")).unwrap();
    let compiler = "<project version=\"4\">\n  <component name=\"ScalaCompilerConfiguration\">\n    <option name=\"incrementalityType\" value=\"IDEA\" />\n  </component>\n</project>\n";
    fs::write(dir.join(".idea/scala_compiler.xml"), compiler).unwrap();
    let util = "<module type=\"JAVA_MODULE\" version=\"4\" />\n";
    fs::write(dir.join(".idea/modules/util.iml"), util).unwrap();
    let out = scpm_with_cache(dir, cache.path())
        .args(["ide", "idea", "--no-sources"])
        .assert()
        .success()
        .get_output()
        .clone();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("left 2 IntelliJ files that scpm didn't generate alone"), "{err}");
    assert!(err.contains(".idea/modules/util.iml") && err.contains("--force"), "{err}");
    assert_eq!(read(dir, ".idea/scala_compiler.xml"), compiler);
    assert_eq!(read(dir, ".idea/modules/util.iml"), util);
    assert!(read(dir, ".idea/modules/app.iml").contains("Generated by scpm"));
    let manifest = read(dir, ".scpm/idea-out/generated");
    assert!(!manifest.contains("util.iml") && !manifest.contains("scala_compiler.xml"), "{manifest}");
    // The refresh after a no-op install rewrites nothing, so it doesn't repeat the warning.
    let out = scpm_with_cache(dir, cache.path()).arg("install").assert().success().get_output().clone();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!err.contains("didn't generate alone"), "{err}");

    // A file scpm wrote stays scpm's even after IntelliJ re-saves it without the comment.
    let app = dir.join(".idea/modules/app.iml");
    fs::write(&app, read(dir, ".idea/modules/app.iml").replace("Generated by scpm", "x")).unwrap();
    scpm_with_cache(dir, cache.path()).args(["ide", "idea", "--no-sources"]).assert().success();
    assert!(read(dir, ".idea/modules/app.iml").contains("Generated by scpm"));

    scpm_with_cache(dir, cache.path()).args(["ide", "idea", "--no-sources", "--force"]).assert().success();
    assert!(read(dir, ".idea/scala_compiler.xml").contains("Generated by scpm"));
    assert!(read(dir, ".idea/modules/util.iml").contains("Generated by scpm"));
}

#[test]
fn ide_metals_setting_generates_on_install() {
    if !resolver_available() {
        return;
    }
    let ws = copy_fixture("deps");
    let file = ws.path().join("scpm-workspace.yaml");
    let mut text = fs::read_to_string(&file).unwrap();
    scpm(ws.path()).arg("install").assert().success();
    assert!(!ws.path().join(".metals/mbt.json").exists(), "not generated unless asked");
    text.push_str("ide:\n  metals: true\n");
    fs::write(&file, text).unwrap();
    scpm(ws.path()).arg("install").assert().success();
    check_mbt_shape(&mbt(ws.path()));
}

#[test]
fn metals_output_flag_writes_elsewhere() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("java-deps");
    let out = ws.path().join("out/mbt-scpm.json");
    scpm(ws.path()).args(["ide", "metals-v2", "--output"]).arg(&out).assert().success();
    assert!(out.is_file());
    assert!(!ws.path().join(".metals/mbt.json").exists());
}

#[test]
fn idea_project_files_for_the_app_fixture() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let dir = ws.path();
    // Unrelated IntelliJ files and modules are left alone.
    fs::create_dir_all(dir.join(".idea")).unwrap();
    fs::write(dir.join(".idea/workspace.xml"), "<project version=\"4\" />\n").unwrap();
    run_json(dir, &["ide", "idea"]);
    // IntelliJ re-saves modules.xml with a module of its own (and without scpm's comment): the
    // file is still scpm's (it is in the manifest), and the extra module is kept.
    let saved = read(dir, ".idea/modules.xml").replace(
        "<modules>\n",
        "<modules>\n      <module fileurl=\"file://$PROJECT_DIR$/tools/tools.iml\" filepath=\"$PROJECT_DIR$/tools/tools.iml\" />\n",
    );
    fs::write(dir.join(".idea/modules.xml"), saved.replace("Generated by scpm", "")).unwrap();
    let summary = run_json(dir, &["ide", "idea"]);
    assert_eq!(
        summary["modules"],
        serde_json::json!({"app": "app@jvm-3", "javalib": "javalib@jvm", "util": "util@jvm-3"})
    );
    assert_eq!(read(dir, ".idea/workspace.xml"), "<project version=\"4\" />\n");

    let modules = read(dir, ".idea/modules.xml");
    for m in ["app", "javalib", "util"] {
        assert!(modules.contains(&format!("filepath=\"$PROJECT_DIR$/.idea/modules/{m}.iml\"")), "{modules}");
    }
    assert!(modules.contains("$PROJECT_DIR$/tools/tools.iml"), "other modules are kept: {modules}");
    assert!(modules.contains("Generated by scpm"));

    let app = read(dir, ".idea/modules/app.iml");
    assert!(app.contains("Generated by scpm"));
    assert!(app.contains("<output url=\"file://$MODULE_DIR$/../../.scpm/idea-out/app@jvm-3/classes\" />"), "{app}");
    assert!(app.contains("<output-test url=\"file://$MODULE_DIR$/../../.scpm/idea-out/app@jvm-3/test-classes\" />"));
    assert!(app.contains("<content url=\"file://$MODULE_DIR$/../../modules/app\">"));
    assert!(app.contains("url=\"file://$MODULE_DIR$/../../modules/app/src/main/scala\" isTestSource=\"false\""));
    assert!(app.contains("url=\"file://$MODULE_DIR$/../../modules/app/src/test/scala\" isTestSource=\"true\""));
    assert!(app.contains("<orderEntry type=\"library\" name=\"scpm: scala-sdk-3.9.0\" level=\"project\" />"));
    assert!(
        app.contains(
            "<orderEntry type=\"library\" name=\"scpm: org.typelevel:cats-core_3:2.13.0\" level=\"project\" />"
        )
    );
    assert!(
        app.contains("<orderEntry type=\"library\" scope=\"TEST\" name=\"scpm: org.scalameta:munit_3:1.2.1\""),
        "{app}"
    );
    assert!(app.contains("<orderEntry type=\"module\" module-name=\"util\" />"));
    assert!(app.contains("<orderEntry type=\"module\" module-name=\"javalib\" />"));

    let util = read(dir, ".idea/modules/util.iml");
    assert!(util.contains("modules/util/src/main/scala-3\""), "the primary variant (first Scala version)");
    assert!(!util.contains("scala-2.13\""));
    let javalib = read(dir, ".idea/modules/javalib.iml");
    assert!(!javalib.contains("scala-sdk"), "Java-only modules get no Scala SDK");

    let sdk = read(dir, ".idea/libraries/scpm__scala_sdk_3_9_0.xml");
    assert!(sdk.contains("<library name=\"scpm: scala-sdk-3.9.0\" type=\"Scala\">"));
    assert!(sdk.contains("<language-level>Scala_3_9</language-level>"));
    assert!(sdk.contains("<compiler-classpath>") && sdk.contains("scala3-compiler_3-3.9.0.jar\" />"), "{sdk}");
    let cats = read(dir, ".idea/libraries/scpm__org_typelevel_cats_core_3_2_13_0.xml");
    assert!(cats.contains("<library name=\"scpm: org.typelevel:cats-core_3:2.13.0\">"));
    assert!(cats.contains("cats-core_3-2.13.0.jar!/\" />") && cats.contains("cats-core_3-2.13.0-sources.jar!/\" />"));

    let misc = read(dir, ".idea/misc.xml");
    assert!(misc.contains("project-jdk-type=\"JavaSDK\"") && misc.contains("<component name=\"ProjectRootManager\""));
    assert!(read(dir, ".idea/scala_compiler.xml").contains("modules=\"app,util\""));

    // Unchanged inputs write nothing; a user's own misc.xml is never replaced.
    fs::write(dir.join(".idea/misc.xml"), "<project version=\"4\" />\n").unwrap();
    let again = run_json(dir, &["ide", "idea"]);
    assert_eq!(again["written"], serde_json::json!([]), "{again}");
    assert_eq!(read(dir, ".idea/misc.xml"), "<project version=\"4\" />\n");

    // A module that goes away loses its generated file, and install keeps the files fresh.
    fs::remove_dir_all(dir.join("modules/javalib")).unwrap();
    let app_yaml = dir.join("modules/app/scpm.yaml");
    fs::write(&app_yaml, read(dir, "modules/app/scpm.yaml").replace("  javalib: workspace:*\n", "")).unwrap();
    let err = stderr(dir, &["install"]);
    assert!(err.contains("updated"), "{err}");
    assert!(!dir.join(".idea/modules/javalib.iml").exists());
    assert!(!read(dir, ".idea/modules.xml").contains("javalib.iml"));
    assert!(read(dir, ".idea/modules.xml").contains("tools/tools.iml"));
}

#[test]
fn idea_primary_variant_and_scopes() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let dir = ws.path();
    let util = dir.join("modules/util/scpm.yaml");
    fs::write(&util, format!("{}ide:\n  primary: '2.13'\n", read(dir, "modules/util/scpm.yaml"))).unwrap();
    let javalib = dir.join("modules/javalib/scpm.yaml");
    fs::write(
        &javalib,
        "scala: none\nprovidedDependencies:\n  org.slf4j:slf4j-api: 2.0.17\nruntimeDependencies:\n  com.google.code.findbugs:jsr305: 3.0.2\n",
    )
    .unwrap();
    let out = scpm(dir).args(["ide", "idea"]).assert().success().get_output().clone();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("util@jvm-3 is not the IntelliJ module of `util`"), "{err}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("util: util@jvm-2.13"), "{stdout}");

    let util_iml = read(dir, ".idea/modules/util.iml");
    assert!(util_iml.contains("modules/util/src/main/scala-2.13\""));
    assert!(util_iml.contains("name=\"scpm: scala-sdk-2.13.18\""));
    let sdk = read(dir, ".idea/libraries/scpm__scala_sdk_2_13_18.xml");
    assert!(sdk.contains("<language-level>Scala_2_13</language-level>") && sdk.contains("scala-compiler-2.13.18.jar"));

    // app@jvm-3 needs util@jvm-3, which isn't an IntelliJ module: scpm's output stands in.
    let app = read(dir, ".idea/modules/app.iml");
    assert!(!app.contains("module-name=\"util\""), "{app}");
    assert!(app.contains("<orderEntry type=\"module-library\">"));
    assert!(app.contains("$MODULE_DIR$/../../.scpm/out/util@jvm-3/classes"));
    // Its resources are a separate root, as on scpm's runtime classpath.
    assert!(
        app.contains(
            "<root url=\"file://$MODULE_DIR$/../../.scpm/out/util@jvm-3/classes\" />\n          <root url=\"file://$MODULE_DIR$/../../modules/util/src/main/resources\" />"
        ),
        "{app}"
    );

    let j = read(dir, ".idea/modules/javalib.iml");
    assert!(j.contains("scope=\"PROVIDED\" name=\"scpm: org.slf4j:slf4j-api:2.0.17\""), "{j}");
    assert!(j.contains("scope=\"RUNTIME\" name=\"scpm: com.google.code.findbugs:jsr305:3.0.2\""), "{j}");
}

#[test]
fn idea_writes_updates_and_removes_compiler_xml_for_javac_options() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let cache = isolated_cache_without_sources();
    let dir = ws.path();
    let scpm_cached = |d: &Path| scpm_with_cache(d, cache.path());

    // Initially no custom javacOptions or non-host release: compiler.xml is not created.
    scpm_cached(dir).args(["ide", "idea", "--no-sources"]).assert().success();
    assert!(!dir.join(".idea/compiler.xml").exists());

    // Add javacOptions (including a space-containing option) and custom release to javalib.
    let javalib = dir.join("modules/javalib/scpm.yaml");
    let orig = fs::read_to_string(&javalib).unwrap();
    fs::write(
        &javalib,
        format!("{orig}javacOptions: [-parameters, \"-Xlint:all\", \"-Amsg=hello world\"]\nrelease: '17'\n"),
    )
    .unwrap();
    scpm_cached(dir).args(["ide", "idea", "--no-sources"]).assert().success();
    let xml = read(dir, ".idea/compiler.xml");
    assert!(xml.contains("Generated by scpm"), "{xml}");
    assert!(
        xml.contains("<module name=\"javalib\" options=\"-parameters -Xlint:all &quot;-Amsg=hello world&quot;\" />"),
        "{xml}"
    );
    assert!(xml.contains("<module name=\"javalib\" target=\"17\" />"), "{xml}");
    assert!(read(dir, ".scpm/idea-out/generated").contains(".idea/compiler.xml"));

    // Removing javacOptions and custom release removes .idea/compiler.xml cleanly.
    fs::write(&javalib, orig).unwrap();
    let summary = run_json_with(scpm_cached(dir), &["ide", "idea", "--no-sources"]);
    assert!(!dir.join(".idea/compiler.xml").exists());
    assert!(summary["removed"].as_array().unwrap().iter().any(|v| v == ".idea/compiler.xml"), "{summary}");
}

#[test]
fn metals_v2_discovered_classes_opt_in_importer_and_launch() {
    if !resolver_available() {
        return;
    }
    let has_worker = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).is_ok()
        && scpm::worker::helper_jar(scpm::helpers::Helper::TestRunner).is_ok();
    if !has_worker {
        support::skip("needs worker jars (run `sbt package` in worker/)");
        return;
    }
    let ws = locked_copy_fixture("app");
    let dir = ws.path();
    let scpm_cached = |d: &Path| {
        let mut cmd = scpm(d);
        cmd.envs(shared_daemon::env());
        cmd
    };

    // Default `scpm ide metals-v2` does NOT generate `scpm.mbt.sh`.
    let summary = run_json_with(scpm_cached(dir), &["ide", "metals-v2", "--no-sources"]);
    assert!(!dir.join("scpm.mbt.sh").exists(), "default must not create scpm.mbt.sh");
    assert!(summary.get("importer").is_none());

    // Compile and cache test discovery, then regenerate mbt.json to pick up mainClasses & testClasses.
    scpm_cached(dir).args(["compile", "--tests"]).assert().success();
    let loaded_ws = scpm::workspace::load(dir).unwrap();
    let lock = scpm::lockfile::Lockfile::read(dir).unwrap().unwrap();
    let (lock, _) = scpm::install::host_projection(&lock).unwrap();
    let tc = scpm::compile::Toolchain::with_cache(&loaded_ws, &lock, &shared_cache()).unwrap();
    for v in loaded_ws.variants() {
        if !v.test_sources.is_empty() {
            let _ = scpm::testing::discover_tests_cached(&tc, v, None).unwrap();
        }
    }
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let m = mbt(dir);
    check_mbt_shape(&m);
    let app_ns = &m["namespaces"]["app@jvm-3"];
    assert!(app_ns["mainClasses"].as_array().unwrap().iter().any(|c| c["className"] == "app.Main"), "{app_ns}");
    let app_test_ns = &m["namespaces"]["app@jvm-3:test"];
    assert!(app_test_ns.get("mainClasses").is_none(), "{app_test_ns}");
    assert!(
        app_test_ns["testClasses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["framework"] == "munit" && g["classes"].as_array().unwrap().iter().any(|c| c == "app.MainSuite")),
        "cached test discovery populates testClasses: {app_test_ns}"
    );

    // `scpm run --print-command` and `scpm test --print-command` (JSON and human output), plus `-F` filter check.
    let print_doc = run_json_with(
        scpm_cached(dir),
        &["run", "app@jvm-3", "--print-command", "--debug=0", "--jvm-opt=-Xmx128m", "--frozen", "--", "arg1"],
    );
    assert_eq!(print_doc["ok"], true, "{print_doc:#}");
    assert_eq!(print_doc["namespace"], "app@jvm-3", "{print_doc:#}");
    assert_eq!(print_doc["kind"], "main", "{print_doc:#}");
    assert!(print_doc.get("stdin").is_none(), "{print_doc:#}");
    let args: Vec<&str> = print_doc["args"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(args.contains(&"-Xmx128m") && args.iter().any(|a| a.contains("address=127.0.0.1:0")), "{args:?}");
    assert_eq!(args.last().copied(), Some("arg1"));

    let test_print_doc = run_json_with(
        scpm_cached(dir),
        &[
            "test",
            "app@jvm-3",
            "--print-command",
            "--suite",
            "*MainSuite",
            "-t",
            "greets*",
            "--timeout",
            "30",
            "--jvm-opt=-Xmx128m",
            "--debug=0",
            "--frozen",
        ],
    );
    assert_eq!(test_print_doc["ok"], true, "{test_print_doc:#}");
    assert_eq!(test_print_doc["namespace"], "app@jvm-3:test", "{test_print_doc:#}");
    assert_eq!(test_print_doc["kind"], "test", "{test_print_doc:#}");
    assert_eq!(test_print_doc["keepStdinOpen"], true, "{test_print_doc:#}");
    assert!(
        test_print_doc["cwd"].as_str().unwrap().ends_with("modules/app"),
        "test cwd should be module dir: {test_print_doc:#}"
    );
    let test_args: Vec<&str> = test_print_doc["args"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(
        test_args.contains(&"-Xmx128m") && test_args.iter().any(|a| a.contains("address=127.0.0.1:0")),
        "{test_args:?}"
    );
    let stdin_text = test_print_doc["stdin"].as_str().expect("test stdin request");
    assert!(stdin_text.ends_with('\n'), "test stdin request must include trailing newline: {test_print_doc:#}");
    let stdin_req: serde_json::Value = serde_json::from_str(stdin_text).unwrap();
    assert_eq!(stdin_req["method"], "run");
    assert_eq!(stdin_req["params"]["filters"], serde_json::json!(["*MainSuite"]));
    assert_eq!(stdin_req["params"]["testNames"], serde_json::json!(["greets*"]));

    #[cfg(unix)]
    {
        let main_text = String::from_utf8(
            scpm_cached(dir)
                .args(["run", "app@jvm-3", "--print-command", "--", "printedArg"])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone(),
        )
        .unwrap();
        assert!(main_text.trim_start().starts_with("(cd "), "{main_text}");
        let main_out = std::process::Command::new("sh")
            .current_dir(dir.join("modules"))
            .arg("-c")
            .arg(main_text.trim())
            .output()
            .unwrap();
        assert!(main_out.status.success(), "{main_out:?}");

        let test_text = String::from_utf8(
            scpm_cached(dir)
                .args(["test", "app@jvm-3", "--print-command", "--suite", "*MainSuite"])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone(),
        )
        .unwrap();
        // Run from another directory to prove the printed wrapper restores module_dir and feeds stdin cleanly.
        let runner_out = std::process::Command::new("sh")
            .current_dir(dir.join("modules"))
            .arg("-c")
            .arg(test_text.trim())
            .output()
            .unwrap();
        let runner_stdout = String::from_utf8_lossy(&runner_out.stdout);
        assert!(
            runner_out.status.success() && runner_stdout.contains("\"status\":\"ok\""),
            "printed test wrapper failed: status={:?} stdout={runner_stdout} stderr={}",
            runner_out.status,
            String::from_utf8_lossy(&runner_out.stderr)
        );
    }

    let run_out = scpm_cached(dir).args(["run", "app@jvm-3"]).assert().success().get_output().stdout.clone();
    assert!(!run_out.is_empty());
    scpm_cached(dir).args(["test", "app@jvm-3"]).assert().success();

    let excluded = scpm_cached(dir).args(["-F", "javalib", "run", "app@jvm-3"]).assert().code(2).get_output().clone();
    assert!(String::from_utf8_lossy(&excluded.stderr).contains("excluded by --filter"));

    // Opt-in `--write-importer` creates an executable `scpm.mbt.sh` and refuses clobbering user edits without --force.
    let imp_summary = run_json_with(scpm_cached(dir), &["ide", "metals-v2", "--no-sources", "--write-importer"]);
    assert_eq!(imp_summary["importer"], "scpm.mbt.sh");
    let script = dir.join("scpm.mbt.sh");
    assert!(script.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0o111);
        let out_file = dir.join("out/via-importer.json");
        let bin = assert_cmd::cargo::cargo_bin("scpm");
        let status = std::process::Command::new(&script)
            .current_dir(dir)
            .env("SCPM", &bin)
            .env("MBT_OUTPUT_FILE", &out_file)
            .env("COURSIER_CACHE", shared_cache())
            .env("SCPM_AOT_DIR", test_cache::aot_dir())
            .env_remove("CI")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(out_file.is_file());
    }
    fs::write(&script, "#!/bin/sh\necho custom\n").unwrap();
    fs::write(dir.join(".metals/mbt.json"), "{\"sentinel\":true}\n").unwrap();
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources", "--write-importer"]).assert().failure();
    assert_eq!(fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho custom\n");
    assert_eq!(
        fs::read_to_string(dir.join(".metals/mbt.json")).unwrap(),
        "{\"sentinel\":true}\n",
        "refused --write-importer must leave .metals/mbt.json untouched"
    );
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources", "--write-importer", "--force"]).assert().success();
    let generated_script = fs::read_to_string(&script).unwrap();
    assert!(generated_script.contains("Generated by scpm"));
    assert!(fs::read_to_string(dir.join(".metals/mbt.json")).unwrap().contains("\"namespaces\""));

    // Local edits to a generated script (even preserving the marker) must still require `--force`.
    let edited_script = format!("{generated_script}# local tweak\n");
    fs::write(&script, &edited_script).unwrap();
    fs::write(dir.join(".metals/mbt.json"), "{\"sentinel2\":true}\n").unwrap();
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources", "--write-importer"]).assert().failure();
    assert_eq!(fs::read_to_string(&script).unwrap(), edited_script);
    assert_eq!(fs::read_to_string(dir.join(".metals/mbt.json")).unwrap(), "{\"sentinel2\":true}\n");
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources", "--write-importer", "--force"]).assert().success();
    assert_eq!(fs::read_to_string(&script).unwrap(), generated_script);
}

#[test]
fn multi_variant_test_debug_streams_jdwp_port_and_honors_explicit_timeout() {
    if !resolver_available() {
        return;
    }
    let has_worker = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).is_ok()
        && scpm::worker::helper_jar(scpm::helpers::Helper::TestRunner).is_ok();
    if !has_worker {
        support::skip("needs worker jars (run `sbt package` in worker/)");
        return;
    }
    let ws = locked_copy_fixture("app");
    let dir = ws.path();
    // Add a second Scala 3 test module so `scpm test --debug=0 --timeout 2 app app2` runs two test
    // variants with the already-cached MUnit jars, exercising >1 variant debug log streaming.
    let app2 = dir.join("modules/app2");
    fs::create_dir_all(app2.join("src/test/scala/app2")).unwrap();
    fs::write(app2.join("scpm.yaml"), "testDependencies:\n  org.scalameta::munit: catalog\n").unwrap();
    fs::write(
        app2.join("src/test/scala/app2/App2Suite.scala"),
        "package app2\n\nclass App2Suite extends munit.FunSuite:\n  test(\"ok\") { assertEquals(1, 1) }\n",
    )
    .unwrap();
    let mut cmd = scpm(dir);
    cmd.envs(shared_daemon::env()).args(["test", "--debug=0", "--timeout", "2", "app", "app2"]);
    let out = cmd.output().unwrap();
    assert!(!out.status.success(), "suspended debug JVM should time out after 2s");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("Listening for transport dt_socket at address:"),
        "expected streamed JDWP banner on stderr:\n{err}"
    );
}

#[test]
fn print_command_skips_ide_refresh_handles_multi_variant_and_json_errors() {
    if !resolver_available() {
        return;
    }
    let has_worker = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).is_ok()
        && scpm::worker::helper_jar(scpm::helpers::Helper::TestRunner).is_ok();
    if !has_worker {
        support::skip("needs worker jars (run `sbt package` in worker/)");
        return;
    }
    let ws = locked_copy_fixture("app");
    let cache = isolated_cache_without_sources();
    let dir = ws.path();
    let scpm_cached = |d: &Path| {
        let mut cmd = scpm_with_cache(d, cache.path());
        cmd.envs(shared_daemon::env());
        cmd
    };

    // Enable `ide.metals: true` and generate `.metals/mbt.json`, then edit `scalacOptions` on
    // `util` so an `ide::refresh` would rewrite `.metals/mbt.json`.
    let ws_yaml = dir.join("scpm-workspace.yaml");
    fs::write(&ws_yaml, format!("{}\nide:\n  metals: true\n", read(dir, "scpm-workspace.yaml"))).unwrap();
    scpm_cached(dir).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let mbt_path = dir.join(".metals/mbt.json");
    let mbt_before = fs::read_to_string(&mbt_path).unwrap();
    let util_yaml = dir.join("modules/util/scpm.yaml");
    let util_orig = read(dir, "modules/util/scpm.yaml");
    fs::write(&util_yaml, format!("{util_orig}scalacOptions: [-deprecation]\n")).unwrap();

    // `scpm run --print-command` and `scpm test --print-command` use `install_quietly` and must NOT refresh `.metals/mbt.json`.
    let run_doc = run_json_with(scpm_cached(dir), &["run", "app@jvm-3", "--print-command", "--main", "app.Main"]);
    assert_eq!(run_doc["ok"], true, "{run_doc:#}");
    assert_eq!(fs::read_to_string(&mbt_path).unwrap(), mbt_before, "run --print-command must not mutate mbt.json");

    let test_doc = run_json_with(scpm_cached(dir), &["test", "--print-command"]);
    assert_eq!(test_doc["ok"], true, "{test_doc:#}");
    assert_eq!(test_doc["namespace"], "app@jvm-3:test", "{test_doc:#}");
    assert_eq!(fs::read_to_string(&mbt_path).unwrap(), mbt_before, "test --print-command must not mutate mbt.json");

    // Add a second test module so `scpm test --print-command` matches 2 test variants and rejects with usage error (exit 2).
    let app2 = dir.join("modules/app2");
    fs::create_dir_all(app2.join("src/test/scala/app2")).unwrap();
    fs::write(app2.join("scpm.yaml"), "testDependencies:\n  org.scalameta::munit: catalog\n").unwrap();
    fs::write(
        app2.join("src/test/scala/app2/App2Suite.scala"),
        "package app2\n\nclass App2Suite extends munit.FunSuite:\n  test(\"ok\") { assertEquals(1, 1) }\n",
    )
    .unwrap();
    let multi = scpm_cached(dir).args(["--json", "test", "--print-command"]).assert().code(2).get_output().clone();
    let multi_doc: Value = serde_json::from_slice(&multi.stdout).unwrap();
    assert_eq!(multi_doc["ok"], false, "{multi_doc:#}");
    assert_eq!(multi_doc["error"]["kind"], "usage", "{multi_doc:#}");
    let msg = multi_doc["error"]["message"].as_str().unwrap();
    assert!(msg.contains("app@jvm-3") && msg.contains("app2@jvm-3"), "{msg}");

    // Narrowing to one test variant works cleanly.
    let single = run_json_with(scpm_cached(dir), &["test", "app2", "--print-command"]);
    assert_eq!(single["namespace"], "app2@jvm-3:test", "{single:#}");

    // Normal `scpm run --json` (without `--print-command`) still hands stdout to the JVM.
    let normal_run = scpm_cached(dir).args(["--json", "run", "app@jvm-3", "--", "plainOut"]).assert().success();
    let normal_stdout = String::from_utf8_lossy(&normal_run.get_output().stdout);
    assert!(!normal_stdout.trim_start().starts_with('{'), "normal run stdout belongs to JVM: {normal_stdout}");

    // Compile failure under `--print-command --json` emits a valid JSON error envelope.
    fs::write(app2.join("src/test/scala/app2/App2Suite.scala"), "package app2\nclass Broken extends {\n").unwrap();
    let bad =
        scpm_cached(dir).args(["--json", "test", "app2", "--print-command"]).assert().code(1).get_output().clone();
    let bad_doc: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(bad_doc["ok"], false, "{bad_doc:#}");
    assert!(bad_doc["errors"].as_u64().unwrap() > 0, "{bad_doc:#}");
}

#[test]
fn dropped_cli_aliases_are_rejected_and_ide_bsp_warns_about_idea() {
    if !resolver_available() {
        return;
    }
    let ws = locked_copy_fixture("app");
    let cache = isolated_cache_without_sources();
    let dir = ws.path();
    let scpm_cached = |d: &Path| scpm_with_cache(d, cache.path());

    for dropped in [vec!["idea"], vec!["ide", "metals"], vec!["ide", "launch", "app@jvm-3"], vec!["bsp", "--setup"]] {
        scpm_cached(dir).args(&dropped).assert().code(2);
    }

    scpm_cached(dir).args(["ide", "idea", "--no-sources"]).assert().success();
    let out = scpm_cached(dir).args(["ide", "bsp"]).assert().success().get_output().clone();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("scpm ide idea"), "expected warning naming `scpm ide idea`: {err}");
}
