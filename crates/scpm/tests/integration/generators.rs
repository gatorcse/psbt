//! End-to-end integration tests for declarative `generators:` (`scpm.yaml`, issue #51).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::path::Path;
use std::process::{Child, ChildStdin, Command as StdCommand, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{shared_daemon, support, test_cache};

fn prerequisites() -> bool {
    let has_worker = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).is_ok()
        && scpm::worker::helper_jar(scpm::helpers::Helper::TestRunner).is_ok();
    let has_resolver = scpm::helpers::jars(scpm::helpers::Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_worker && has_resolver && has_java) {
        support::skip(
            "needs a JDK, the worker jars and the resolver (run `sbt \"package; resolver/stage\"` in worker/)",
        );
        return false;
    }
    true
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

fn scpm(dir: &Path, cache: &Path) -> Command {
    let worker_jar = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).unwrap();
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPM_WORKER_JAR", worker_jar)
        .env("SCPM_CONFIG", test_cache::empty_user_config())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("COURSIER_CREDENTIALS")
        .envs(shared_daemon::env())
        .timeout(Duration::from_secs(300));
    cmd
}

fn compile_json(dir: &Path, cache: &Path, extra: &[&str]) -> (bool, Value) {
    let out = scpm(dir, cache).args(["--json", "compile"]).args(extra).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let doc: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): stdout={stdout:?}\nstderr={stderr}"));
    (out.status.success(), doc)
}

fn task_status<'a>(doc: &'a Value, task: &str) -> &'a str {
    doc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["task"] == task)
        .and_then(|t| t["status"].as_str())
        .unwrap_or_else(|| panic!("missing task `{task}` in {doc}"))
}

fn build_tool_jar(java_src: &str, class_name: &str) -> Vec<u8> {
    let java = scpm::worker::java().expect("java");
    let bin_dir = java.path.parent().expect("jdk bin dir");
    let javac = bin_dir.join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let jar_bin = bin_dir.join(if cfg!(windows) { "jar.exe" } else { "jar" });

    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("src");
    let cls_dir = tmp.path().join("cls");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&cls_dir).unwrap();
    let src_file = src_dir.join(format!("{class_name}.java"));
    fs::write(&src_file, java_src).unwrap();

    let st = StdCommand::new(&javac).args(["--release", "17", "-d"]).arg(&cls_dir).arg(&src_file).status().unwrap();
    assert!(st.success(), "javac failed");

    let jar_path = tmp.path().join("tool.jar");
    let st = StdCommand::new(&jar_bin)
        .args(["--create", "--file"])
        .arg(&jar_path)
        .arg("-C")
        .arg(&cls_dir)
        .arg(".")
        .status()
        .unwrap();
    assert!(st.success(), "jar failed");
    fs::read(jar_path).unwrap()
}

fn maven_files(org: &str, name: &str, version: &str, jar: &[u8]) -> HashMap<String, Vec<u8>> {
    let org_path = org.replace('.', "/");
    let base = format!("/maven/{org_path}/{name}/{version}/{name}-{version}");
    let pom = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{org}</groupId>
  <artifactId>{name}</artifactId>
  <version>{version}</version>
</project>
"#
    );
    HashMap::from([(format!("{base}.pom"), pom.into_bytes()), (format!("{base}.jar"), jar.to_vec())])
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    scpm::fetch::hex(&h.finalize())
}

#[test]
fn run_generator_pure_schema_downstream_compile_noop_and_sync_prune() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("gen-count.txt");
    let script = r#"
echo x >> "$COUNT_FILE"
mkdir -p "$1/pkg"
for f in "$2"/*.txt; do
  n=$(basename "$f" .txt)
  val=$(cat "$f")
  echo "package pkg; public class Gen_${n} { public static String msg() { return \"${val}\"; } }" > "$1/pkg/Gen_${n}.java"
done
classes=""
first=1
for f in "$2"/*.txt; do
  n=$(basename "$f" .txt)
  if [ "$first" = 1 ]; then classes="pkg.Gen_${n}.msg()"; first=0; else classes="$classes + \",\" + pkg.Gen_${n}.msg()"; fi
done
echo "package pkg; public class Registry { public static String all() { return ${classes}; } }" > "$1/pkg/Registry.java"
"#;
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/schema/scpm.yaml",
                &format!(
                    "scala: none\ngenerators:\n  emit:\n    inputs: ['data/*.txt']\n    env:\n      COUNT_FILE: {}\n    run: [sh, -c, {}, _, '${{outDir}}', '${{moduleDir}}/data']\n",
                    serde_json::to_string(&count_file.display().to_string()).unwrap(),
                    serde_json::to_string(script).unwrap(),
                ),
            ),
            ("modules/schema/data/a.txt", "alpha"),
            ("modules/schema/data/b.txt", "beta"),
            ("modules/app/scpm.yaml", "scala: none\nmainClass: app.Main\ndependencies:\n  schema: workspace:*\n"),
            (
                "modules/app/src/main/java/app/Main.java",
                "package app; public class Main { public static void main(String[] a) { System.out.println(pkg.Registry.all()); } }\n",
            ),
        ],
    );

    let (ok, doc) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok, "initial compile failed: {doc}");
    assert_eq!(task_status(&doc, "schema#gen:emit"), "ok");
    assert!(dir.path().join(".scpm/gen/schema/emit/pkg/Gen_a.java").exists());
    assert!(dir.path().join(".scpm/gen/schema/emit/pkg/Gen_b.java").exists());
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    let run1 = scpm(dir.path(), cache.path()).args(["run", "app"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert!(run1.status.success(), "{}", String::from_utf8_lossy(&run1.stderr));
    assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "alpha,beta");

    // Second compile must be pure-Rust UpToDate without running the generator command.
    let (ok2, doc2) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok2);
    assert_eq!(task_status(&doc2, "schema#gen:emit"), "upToDate");
    assert_eq!(task_status(&doc2, "schema@jvm#compile"), "upToDate");
    assert_eq!(task_status(&doc2, "app@jvm#compile"), "upToDate");
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Deleting a generated output directly must invalidate the stamp and restore it.
    let gen_a = dir.path().join(".scpm/gen/schema/emit/pkg/Gen_a.java");
    fs::remove_file(&gen_a).unwrap();
    let (ok_tamper, doc_tamper) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok_tamper, "compile after deleting generated output failed: {doc_tamper}");
    assert_eq!(task_status(&doc_tamper, "schema#gen:emit"), "ok");
    assert!(gen_a.exists());

    // Deleting an input must prune its stale generated file from .scpm/gen and recompile cleanly.
    fs::remove_file(dir.path().join("modules/schema/data/b.txt")).unwrap();
    let (ok3, doc3) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok3, "compile after delete failed: {doc3}");
    assert_eq!(task_status(&doc3, "schema#gen:emit"), "ok");
    assert!(dir.path().join(".scpm/gen/schema/emit/pkg/Gen_a.java").exists());
    assert!(
        !dir.path().join(".scpm/gen/schema/emit/pkg/Gen_b.java").exists(),
        "stale generated source must be pruned when input is deleted"
    );

    let run2 = scpm(dir.path(), cache.path()).args(["run", "app"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert!(run2.status.success());
    assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "alpha");
}

#[test]
fn upstream_resource_change_invalidates_downstream_generator() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            ("modules/upstream/scpm.yaml", "scala: none\nresources: [schemas]\n"),
            ("modules/upstream/schemas/value.txt", "first"),
            (
                "modules/downstream/scpm.yaml",
                r#"scala: none
mainClass: p.Main
dependencies:
  upstream: workspace:*
generators:
  emit:
    run: 'mkdir -p "${outDir}/p" && v=$(cat ../upstream/schemas/value.txt) && printf "package p; public class Val { public static String get() { return \"%s\"; } }\n" "$v" > "${outDir}/p/Val.java"'
"#,
            ),
            (
                "modules/downstream/src/main/java/p/Main.java",
                "package p; public class Main { public static void main(String[] a) { System.out.println(Val.get()); } }\n",
            ),
        ],
    );

    let (ok, _) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok);
    let out1 = scpm(dir.path(), cache.path()).args(["run", "downstream"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "first");

    let (ok2, doc2) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok2);
    assert_eq!(task_status(&doc2, "downstream#gen:emit"), "upToDate");

    // Mutate only the upstream module's resource/schema file: downstream generator must re-run.
    fs::write(dir.path().join("modules/upstream/schemas/value.txt"), "second").unwrap();
    let (ok3, doc3) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok3, "{doc3}");
    assert_eq!(task_status(&doc3, "downstream#gen:emit"), "ok");

    let out2 = scpm(dir.path(), cache.path()).args(["run", "downstream"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "second");
}

#[test]
fn cache_false_and_depfiles_makefile_and_json() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let uncached_log = dir.path().join("uncached.log");
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/app/scpm.yaml",
                &format!(
                    r#"scala: none
mainClass: a.Main
generators:
  always:
    cache: false
    run: 'echo run >> {} && mkdir -p "${{outDir}}/a" && printf "package a; public class Always {{ public static int N = 1; }}\n" > "${{outDir}}/a/Always.java"'
  makedep:
    depfile: "${{outDir}}/deps.d"
    inputs: ['root.txt']
    run: 'inc=$(cat extra/inc.txt) && mkdir -p "${{outDir}}/a" && printf "%s/a/Dep.java: extra/inc.txt\n" "${{outDir}}" > "${{depfile}}" && printf "package a; public class Dep {{ public static String V = \"%s\"; }}\n" "$inc" > "${{outDir}}/a/Dep.java"'
  jsondep:
    depfile: json.d
    inputs: ['root.txt']
    run: 'j=$(cat extra/j.txt) && mkdir -p "${{outDir}}/a" && printf "{{\"inputs\":[\"extra/j.txt\"]}}\n" > "${{depfile}}" && printf "package a; public class JsonDep {{ public static String V = \"%s\"; }}\n" "$j" > "${{outDir}}/a/JsonDep.java"'
"#,
                    uncached_log.display(),
                ),
            ),
            ("modules/app/root.txt", "root"),
            ("modules/app/extra/inc.txt", "d1"),
            ("modules/app/extra/j.txt", "j1"),
            (
                "modules/app/src/main/java/a/Main.java",
                "package a; public class Main { public static void main(String[] args) { System.out.println(Always.N + \":\" + Dep.V + \":\" + JsonDep.V); } }\n",
            ),
        ],
    );

    let (ok1, doc1) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok1, "{doc1}");
    assert_eq!(fs::read_to_string(&uncached_log).unwrap().lines().count(), 1);
    // `${out}/deps.d` must not leak into `.scpm/gen/app/makedep/deps.d`.
    assert!(!dir.path().join(".scpm/gen/app/makedep/deps.d").exists());

    // 2nd build: cache:false runs again; depfile-tracked cached generators stay upToDate.
    let (ok2, doc2) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok2);
    assert_eq!(task_status(&doc2, "app#gen:always"), "ok");
    assert_eq!(task_status(&doc2, "app#gen:makedep"), "upToDate");
    assert_eq!(task_status(&doc2, "app#gen:jsondep"), "upToDate");
    assert_eq!(fs::read_to_string(&uncached_log).unwrap().lines().count(), 2);

    // Modifying the file discovered via Makefile .d invalidates makedep only.
    fs::write(dir.path().join("modules/app/extra/inc.txt"), "d2").unwrap();
    let (ok3, doc3) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok3);
    assert_eq!(task_status(&doc3, "app#gen:makedep"), "ok");
    assert_eq!(task_status(&doc3, "app#gen:jsondep"), "upToDate");

    // Modifying the file discovered via JSON manifest invalidates jsondep only.
    fs::write(dir.path().join("modules/app/extra/j.txt"), "j2").unwrap();
    let (ok4, doc4) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok4);
    assert_eq!(task_status(&doc4, "app#gen:makedep"), "upToDate");
    assert_eq!(task_status(&doc4, "app#gen:jsondep"), "ok");

    let run = scpm(dir.path(), cache.path()).args(["run", "app"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "1:d2:j2");
}

#[test]
fn output_kinds_resources_test_sources_test_resources_and_cross_variants() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let shared_cache = test_cache::coursier_cache();
    let res_dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path();

    // Standalone Java test-kind & resource-kind wiring check (fully offline).
    write_files(
        res_dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/m/scpm.yaml",
                r#"scala: none
mainClass: m.Probe
generators:
  mainres:
    outputKind: resources
    run: 'printf "main-res" > "${outDir}/main.txt"'
  testsources:
    outputKind: test-sources
    run: 'mkdir -p "${outDir}/t" && printf "package t; public class GenHelper { public static String read(String name) throws Exception { return new String(GenHelper.class.getResourceAsStream(name).readAllBytes()); } }\n" > "${outDir}/t/GenHelper.java"'
  testres:
    outputKind: test-resources
    run: 'printf "test-res" > "${outDir}/test.txt"'
"#,
            ),
            (
                "modules/m/src/main/java/m/Probe.java",
                "package m; public class Probe { public static String readMain() throws Exception { return new String(Probe.class.getResourceAsStream(\"/main.txt\").readAllBytes()); } public static void main(String[] a) throws Exception { System.out.println(readMain()); } }\n",
            ),
        ],
    );

    let run = scpm(res_dir.path(), &shared_cache).args(["run", "m"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "main-res");

    // Verify `compile --tests` executes both test-sources and test-resources generators and compiles test classes.
    let (ok, doc) = compile_json(res_dir.path(), &shared_cache, &["--tests", "--no-daemon"]);
    assert!(ok, "{doc}");
    assert_eq!(task_status(&doc, "m#gen:testsources"), "ok");
    assert_eq!(task_status(&doc, "m#gen:testres"), "ok");
    assert!(res_dir.path().join(".scpm/out/m@jvm/test-classes/t/GenHelper.class").exists());
    assert!(res_dir.path().join(".scpm/gen/m/testres/test.txt").exists());
    assert!(res_dir.path().join(".scpm/gen/m/mainres/main.txt").exists());

    // Cross-built Scala 3 + 2.13 workspace: module-scoped vs `perVariant: true` scoping + `scpm test` over generated test-sources & test-resources.
    write_files(
        out_dir,
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\n"),
            (
                "modules/cross/scpm.yaml",
                r#"scala: ['3.9.0', '2.13.18']
testDependencies:
  org.scalameta::munit: '1.2.1'
generators:
  shared:
    run: 'mkdir -p "${outDir}/gen" && printf "package gen\nobject Shared { val tag = \"shared\" }\n" > "${outDir}/gen/Shared.scala"'
  scoped:
    perVariant: true
    run: 'mkdir -p "${outDir}/gen" && printf "package gen\nobject BinVer { val value = \"%s\" }\n" "${scalaBinaryVersion}" > "${outDir}/gen/BinVer.scala"'
  testres:
    outputKind: test-resources
    run: 'printf "gen-test-res" > "${outDir}/gen-res.txt"'
  testsources:
    outputKind: test-sources
    perVariant: true
    run: 'mkdir -p "${outDir}/demo" && printf "package demo\nclass GenSuite extends munit.FunSuite {\n  test(\"generated\") {\n    val r = new String(getClass.getResourceAsStream(\"/gen-res.txt\").readAllBytes())\n    assertEquals(App.info, \"shared:%s\")\n    assertEquals(r, \"gen-test-res\")\n  }\n}\n" "${scalaBinaryVersion}" > "${outDir}/demo/GenSuite.scala"'
"#,
            ),
            (
                "modules/cross/src/main/scala/demo/App.scala",
                "package demo\nobject App { def info: String = gen.Shared.tag + \":\" + gen.BinVer.value }\n",
            ),
        ],
    );
    let test_out = scpm(out_dir, &shared_cache).args(["test", "cross"]).env("SCPM_NO_DAEMON", "1").output().unwrap();
    assert!(
        test_out.status.success(),
        "cross test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    assert!(out_dir.join(".scpm/gen/cross/shared/gen/Shared.scala").exists());
    assert!(out_dir.join(".scpm/gen/cross/@jvm-3/scoped/gen/BinVer.scala").exists());
    assert!(out_dir.join(".scpm/gen/cross/@jvm-2.13/scoped/gen/BinVer.scala").exists());
    let v3 = fs::read_to_string(out_dir.join(".scpm/gen/cross/@jvm-3/scoped/gen/BinVer.scala")).unwrap();
    let v2 = fs::read_to_string(out_dir.join(".scpm/gen/cross/@jvm-2.13/scoped/gen/BinVer.scala")).unwrap();
    assert!(v3.contains("\"3\""), "{v3}");
    assert!(v2.contains("\"2.13\""), "{v2}");
}

#[test]
fn tool_generator_locks_boot_restores_offline_in_ci_and_trains_leyden_aot() {
    if !prerequisites() {
        return;
    }
    let tool_src = r#"
import java.nio.file.*;
public class GenTool {
  public static void main(String[] args) throws Exception {
    Path out = Path.of(args[0]);
    String msg = Files.readString(Path.of(args[1])).trim();
    Files.createDirectories(out.resolve("pkg"));
    Files.writeString(out.resolve("pkg/Generated.java"),
      "package pkg; public class Generated { public static String value() { return \"" + msg + "\"; } }\n");
  }
}
"#;
    let jar_bytes = build_tool_jar(tool_src, "GenTool");
    let expected_sha = sha256_hex(&jar_bytes);
    let srv = support::Server::maven(maven_files("com.example", "gen-tool", "1.0", &jar_bytes), None);

    let dir = tempfile::tempdir().unwrap();
    let cache = test_cache::coursier_cache();
    let aot_dir = tempfile::tempdir().unwrap();

    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                &format!(
                    "modules: [modules/*]\n\
                     catalog:\n  com.example:gen-tool: '1.0'\n\
                     repositories:\n  - id: local\n    url: {}\n  - central\n",
                    srv.url("/maven/"),
                ),
            ),
            (
                "modules/code/scpm.yaml",
                r#"scala: none
generators:
  codegen:
    inputs: ['input.txt']
    tool:
      coord: com.example:gen-tool
      version: catalog
      mainClass: GenTool
    args: ['${outDir}', '${inputs}']
"#,
            ),
            ("modules/code/input.txt", "hello-tool"),
            (
                "modules/code/src/main/java/pkg/Main.java",
                "package pkg; public class Main { public static void main(String[] a) { System.out.println(Generated.value()); } }\n",
            ),
        ],
    );

    scpm(dir.path(), &cache).arg("install").assert().success();

    let lock_text = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock_text.contains("tool@com.example:gen-tool:1.0"), "lock boot should record tool:\n{lock_text}");
    assert!(lock_text.contains(&expected_sha), "lock must contain tool sha256:\n{lock_text}");

    // First compile trains Leyden AOT (if JDK 25+) and emits Generated.java.
    let (ok1, doc1) = {
        let out = scpm(dir.path(), &cache)
            .args(["--json", "compile", "--no-daemon"])
            .env("SCPM_AOT_DIR", aot_dir.path())
            .output()
            .unwrap();
        let s = String::from_utf8(out.stdout).unwrap();
        let d: Value = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{e}: {s}"));
        (out.status.success(), d)
    };
    assert!(ok1, "tool compile 1 failed: {doc1}");
    assert_eq!(task_status(&doc1, "code#gen:codegen"), "ok");

    if matches!(
        scpm::worker::java().as_ref().map(scpm::aot::availability),
        Ok(scpm::aot::AotAvailability::Available { .. })
    ) {
        let aots: Vec<_> = fs::read_dir(aot_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("tool-") && n.ends_with(".aot")))
            .collect();
        assert!(!aots.is_empty(), "expected Leyden AOT cache (tool-*.aot) for tool JVM");

        // Trigger a clean input change to verify reusing the trained AOT cache succeeds.
        fs::write(dir.path().join("modules/code/input.txt"), "hello-aot").unwrap();
        let out2 = scpm(dir.path(), &cache)
            .args(["--json", "compile", "--no-daemon"])
            .env("SCPM_AOT_DIR", aot_dir.path())
            .output()
            .unwrap();
        assert!(out2.status.success());
    }

    // Delete only this test server's cached gen-tool entry and run `scpm ci` to prove pure-Rust
    // restore of locked `boot:` tool JARs works under CI/frozen mode without invoking the resolver.
    let jar_url = srv.url("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar");
    if let Some(cached_jar) = scpm::cache::cache_path(&cache, &jar_url, None)
        && cached_jar.exists()
    {
        fs::remove_file(&cached_jar).unwrap();
    }
    let reqs_before_ci = srv.count("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar");
    fs::remove_dir_all(dir.path().join(".scpm")).unwrap();
    let ci_out = scpm(dir.path(), &cache)
        .args(["ci", "--no-daemon"])
        .env("CI", "true")
        .env(scpm::aot::NO_AOT_ENV, "1")
        .output()
        .unwrap();
    assert!(
        ci_out.status.success(),
        "scpm ci failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ci_out.stdout),
        String::from_utf8_lossy(&ci_out.stderr)
    );
    assert!(
        srv.count("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar") > reqs_before_ci,
        "scpm ci should have re-downloaded the locked tool JAR in pure Rust"
    );
    let gen_src = fs::read_to_string(dir.path().join(".scpm/gen/code/codegen/pkg/Generated.java")).unwrap();
    assert!(gen_src.contains("hello-aot") || gen_src.contains("hello-tool"), "{gen_src}");
}

#[test]
fn remove_prune_catalog_keeps_tool_catalog_entry() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                "modules: [modules/*]\nrepositories: []\ncatalog:\n  com.example:gen-tool: '1.0'\n  com.example:unused-lib: '2.0'\n",
            ),
            (
                "modules/m/scpm.yaml",
                "scala: none\ndependencies:\n  com.example:unused-lib: catalog\ngenerators:\n  g:\n    tool:\n      coord: com.example:gen-tool\n      version: catalog\n      mainClass: Main\n",
            ),
        ],
    );
    scpm(dir.path(), cache.path())
        .args(["remove", "-F", "m", "--prune-catalog", "--no-install", "com.example:unused-lib"])
        .assert()
        .success();
    let ws = fs::read_to_string(dir.path().join("scpm-workspace.yaml")).unwrap();
    assert!(ws.contains("com.example:gen-tool: '1.0'"), "tool catalog entry pruned:\n{ws}");
    assert!(!ws.contains("unused-lib"), "unused lib entry should be pruned:\n{ws}");
}

// --- IDE (Metals + IntelliJ) + BSP integration ---

fn write_frame(w: &mut impl Write, msg: &Value) {
    let body = serde_json::to_vec(msg).unwrap();
    write!(w, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    w.write_all(&body).unwrap();
    w.flush().unwrap();
}

fn read_frame(r: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.expect("Content-Length")];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

struct BspClient {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next_id: u64,
}

impl BspClient {
    fn start(ws: &Path, cache: &Path) -> Self {
        let worker_jar = scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).unwrap();
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpm"));
        cmd.arg("bsp")
            .current_dir(ws)
            .env("COURSIER_CACHE", cache)
            .env("SCPM_WORKER_JAR", worker_jar)
            .env("SCPM_CONFIG", test_cache::empty_user_config())
            .env("SCPM_NO_DAEMON", "1")
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            while let Some(msg) = read_frame(&mut stdout) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let mut c = Self { child, stdin, rx, next_id: 1 };
        let root_uri = format!("file://{}", ws.canonicalize().unwrap().display());
        let init = c.request(
            "build/initialize",
            json!({
                "displayName": "scpm-gen-test",
                "version": "1.0",
                "bspVersion": "2.1.0",
                "rootUri": root_uri,
                "capabilities": { "languageIds": ["scala", "java"] }
            }),
        );
        assert!(init.get("result").is_some(), "{init}");
        c.notify("build/initialized", json!({}));
        c
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(
            self.stdin.as_mut().unwrap(),
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(msg) if msg.get("id").and_then(Value::as_u64) == Some(id) => return msg,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => panic!("timeout waiting for {method}"),
                Err(RecvTimeoutError::Disconnected) => panic!("bsp server exited during {method}"),
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        write_frame(self.stdin.as_mut().unwrap(), &json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }
}

impl Drop for BspClient {
    fn drop(&mut self) {
        let _ = self.request("build/shutdown", json!(null));
        self.notify("build/exit", json!(null));
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
fn ide_metals_idea_and_bsp_register_generated_roots_and_compile_stale_generators() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = test_cache::coursier_cache();
    write_files(
        dir.path(),
        &[
            (
                "scpm.yaml",
                r#"name: rootgen
scala: none
repositories: [central]
generators:
  srcgen:
    run: 'mkdir -p "${outDir}/p" && printf "package p; public class Gen { public static int X = 42; }\n" > "${outDir}/p/Gen.java"'
  resgen:
    outputKind: resources
    run: 'printf "ok" > "${outDir}/info.txt"'
"#,
            ),
            ("src/main/java/p/Main.java", "package p; public class Main { public static int v() { return Gen.X; } }\n"),
        ],
    );

    scpm(dir.path(), &cache).arg("install").assert().success();

    // 1. Metals v2 (`.metals/mbt.json`).
    scpm(dir.path(), &cache).args(["ide", "metals", "--no-sources"]).assert().success();
    let mbt: Value = serde_json::from_str(&fs::read_to_string(dir.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let roots: BTreeSet<String> = mbt["namespaces"]["rootgen@jvm"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.to_string())
        .collect();
    assert!(
        roots.iter().any(|r| r.ends_with(".scpm/gen/rootgen/srcgen")),
        "expected generated source root in .metals/mbt.json: {roots:?}"
    );

    // 2. IntelliJ (`.idea`).
    scpm(dir.path(), &cache).args(["idea", "--no-sources"]).assert().success();
    let iml = fs::read_to_string(dir.path().join(".idea/modules/rootgen.iml")).unwrap();
    assert!(
        iml.contains(r#"url="file://$MODULE_DIR$/../../.scpm/gen/rootgen/srcgen""#)
            && iml.contains(r#"generated="true""#),
        "expected generated source folder in .iml:\n{iml}"
    );
    assert!(
        iml.contains(r#"url="file://$MODULE_DIR$/../../.scpm/gen/rootgen/resgen""#)
            && iml.contains(r#"type="java-resource""#),
        "expected generated resource folder in .iml:\n{iml}"
    );
    assert!(
        !iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpm" />"#),
        "root .iml must not blanket-exclude .scpm when generators exist:\n{iml}"
    );
    assert!(iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpm/gen/.staging" />"#), "{iml}");

    // 3. BSP (`buildTarget/sources`, `buildTarget/resources`, `buildTarget/compile`, `inverseSources`).
    let _ = fs::remove_dir_all(dir.path().join(".scpm/gen"));
    let mut bsp = BspClient::start(dir.path(), &cache);
    let targets = bsp.request("workspace/buildTargets", json!({}));
    let target_id = targets["result"]["targets"][0]["id"].clone();

    let sources = bsp.request("buildTarget/sources", json!({ "targets": [target_id.clone()] }));
    let src_items = sources["result"]["items"][0]["sources"].as_array().unwrap();
    let gen_item = src_items
        .iter()
        .find(|s| s["uri"].as_str().unwrap_or("").contains(".scpm/gen/rootgen/srcgen"))
        .unwrap_or_else(|| panic!("missing generated source root in {sources}"));
    assert_eq!(gen_item["generated"], true);

    let resources = bsp.request("buildTarget/resources", json!({ "targets": [target_id.clone()] }));
    let res_items = resources["result"]["items"][0]["resources"].as_array().unwrap();
    assert!(
        res_items.iter().any(|u| u.as_str().unwrap_or("").contains(".scpm/gen/rootgen/resgen")),
        "missing generated resource root in {resources}"
    );

    let compile_res = bsp.request("buildTarget/compile", json!({ "targets": [target_id.clone()] }));
    assert_eq!(compile_res["result"]["statusCode"], 1, "{compile_res}");
    assert!(dir.path().join(".scpm/gen/rootgen/srcgen/p/Gen.java").exists());
    assert!(dir.path().join(".scpm/gen/rootgen/resgen/info.txt").exists());

    let gen_uri =
        format!("file://{}", dir.path().canonicalize().unwrap().join(".scpm/gen/rootgen/srcgen/p/Gen.java").display());
    let inv = bsp.request("buildTarget/inverseSources", json!({ "textDocument": { "uri": gen_uri } }));
    assert_eq!(inv["result"]["targets"], json!([target_id]), "{inv}");
    let _ = Shutdown::Both;
}

#[test]
fn generator_config_validation_diagnostics() {
    let cases: &[(&str, &str, &str)] = &[
        ("missing_run_and_tool", "scala: none\ngenerators:\n  g: {}\n", "must specify either `run` or `tool`"),
        (
            "both_run_and_tool",
            "scala: none\ngenerators:\n  g:\n    run: echo hi\n    tool: { coord: 'a:b:1.0', mainClass: M }\n",
            "cannot set both `run` and `tool`",
        ),
        (
            "args_with_run",
            "scala: none\ngenerators:\n  g:\n    run: echo hi\n    args: [a]\n",
            "`args` applies only to `tool` generators",
        ),
        (
            "scala_version_on_java_only",
            "scala: none\ngenerators:\n  g:\n    run: 'echo ${scalaVersion}'\n",
            "cannot be used in a Java-only module",
        ),
        (
            "depfile_placeholder_without_depfile",
            "scala: none\ngenerators:\n  g:\n    run: 'echo ${depfile}'\n",
            "`depfile:` is not set",
        ),
        (
            "escaping_input_glob",
            "scala: none\ngenerators:\n  g:\n    inputs: ['../../../outside/*.txt']\n    run: echo hi\n",
            "must stay inside the workspace root",
        ),
        (
            "module_scoped_variant_divergence",
            "scala: ['3.9.0', '2.13.18']\ngenerators:\n  g:\n    run: 'echo ${scalaBinaryVersion}'\n",
            "perVariant: true",
        ),
        (
            "tool_jvm_options_variant_divergence",
            "scala: ['3.9.0', '2.13.18']\ngenerators:\n  g:\n    tool: { coord: 'a:b:1.0', mainClass: M, jvmOptions: ['-Dscala=${scalaVersion}'] }\n",
            "perVariant: true",
        ),
        (
            "module_scoped_org_divergence",
            "scala: ['3.9.0', '2.13.18']\norganization: com.example\nvariants:\n  '2.13': { organization: com.other }\ngenerators:\n  g:\n    run: 'echo ${organization}'\n",
            "perVariant: true",
        ),
        (
            "depfile_bare_outdir",
            "scala: none\ngenerators:\n  g:\n    depfile: '${outDir}'\n    run: echo hi\n",
            "must name a file",
        ),
        (
            "depfile_missing_slash_after_placeholder",
            "scala: none\ngenerators:\n  g:\n    depfile: '${workspaceRoot}../../victim'\n    run: echo hi\n",
            "must put `/` after `${workspaceRoot}`",
        ),
        (
            "cwd_escaping_workspace_root",
            "scala: none\ngenerators:\n  g:\n    cwd: '${workspaceRoot}/../outside'\n    run: echo hi\n",
            "outside `${workspaceRoot}`",
        ),
        (
            "tool_classifier_comma_rejected",
            "scala: none\ngenerators:\n  g:\n    tool: { coord: 'a:b:1.0', classifier: 'a,b', mainClass: M }\n",
            "invalid classifier",
        ),
    ];

    for (name, mod_yaml, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("scpm-workspace.yaml", "modules: [modules/*]\n"), ("modules/a/scpm.yaml", mod_yaml)],
        );
        let out = Command::cargo_bin("scpm")
            .unwrap()
            .arg("-C")
            .arg(dir.path())
            .env("SCPM_CONFIG", test_cache::empty_user_config())
            .arg("ls")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "case {name} did not exit 2");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "case {name}: expected {expected:?} in:\n{stderr}");
    }
}
