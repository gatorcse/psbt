//! End-to-end integration tests for declarative `generators:` (`scpk.yaml`, issue #51).

use crate::bsp::{Client, Daemon};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{shared_daemon, support, test_cache};

fn prerequisites() -> bool {
    let has_worker = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker).is_ok()
        && scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::TestRunner).is_ok();
    let has_java = scpk_jvm::worker::java().is_ok();
    if !(has_worker && has_java) {
        support::skip("needs a JDK and both helper jars (run `mise run worker`)");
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

fn scpk(dir: &Path, cache: &Path) -> Command {
    let worker_jar = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker).unwrap();
    let mut cmd = Command::cargo_bin("scpk").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPK_WORKER_JAR", worker_jar)
        .env("SCPK_CONFIG", test_cache::empty_user_config())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("COURSIER_CREDENTIALS")
        .envs(shared_daemon::env())
        .timeout(Duration::from_secs(300));
    cmd
}

fn compile_json(dir: &Path, cache: &Path, extra: &[&str]) -> (bool, Value) {
    let out = scpk(dir, cache).args(["--json", "compile"]).args(extra).output().unwrap();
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
    let java = scpk_jvm::worker::java().expect("java");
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
    scpk_fs::fs_util::hex(&h.finalize())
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
if [ -f "$2/fail.txt" ]; then
  echo partial > "$1/partial.java"
  exit 1
fi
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
            ("scpk-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/schema/scpk.yaml",
                &format!(
                    "scala: none\ngenerators:\n  emit:\n    inputs: ['data/*.txt']\n    env:\n      COUNT_FILE: {}\n    run: [sh, -c, {}, _, '${{outDir}}', '${{moduleDir}}/data']\n",
                    serde_json::to_string(&count_file.display().to_string()).unwrap(),
                    serde_json::to_string(script).unwrap(),
                ),
            ),
            ("modules/schema/data/a.txt", "alpha"),
            ("modules/schema/data/b.txt", "beta"),
            ("modules/app/scpk.yaml", "scala: none\nmainClass: app.Main\ndependencies:\n  schema: workspace:*\n"),
            (
                "modules/app/src/main/java/app/Main.java",
                "package app; public class Main { public static void main(String[] a) { System.out.println(pkg.Registry.all()); } }\n",
            ),
        ],
    );

    let (ok, doc) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok, "initial compile failed: {doc}");
    assert_eq!(task_status(&doc, "schema#gen:emit"), "ok");
    assert!(dir.path().join(".scpk/gen/schema/emit/pkg/Gen_a.java").exists());
    assert!(dir.path().join(".scpk/gen/schema/emit/pkg/Gen_b.java").exists());
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    let run1 = scpk(dir.path(), cache.path()).args(["run", "app"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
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
    let gen_a = dir.path().join(".scpk/gen/schema/emit/pkg/Gen_a.java");
    fs::remove_file(&gen_a).unwrap();
    let (ok_tamper, doc_tamper) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok_tamper, "compile after deleting generated output failed: {doc_tamper}");
    assert_eq!(task_status(&doc_tamper, "schema#gen:emit"), "ok");
    assert!(gen_a.exists());

    // A command failure must leave the last good tree intact, with no partial sources.
    let fail = dir.path().join("modules/schema/data/fail.txt");
    fs::write(&fail, "fail").unwrap();
    let (ok, failed) = compile_json(dir.path(), cache.path(), &[]);
    assert!(!ok);
    assert_eq!(task_status(&failed, "schema#gen:emit"), "failed");
    assert!(gen_a.exists());
    assert!(!dir.path().join(".scpk/gen/schema/emit/partial.java").exists());
    assert_eq!(fs::read_dir(dir.path().join(".scpk/gen/.staging")).unwrap().count(), 0);
    fs::remove_file(fail).unwrap();

    // Deleting an input must prune its stale generated file from .scpk/gen and recompile cleanly.
    fs::remove_file(dir.path().join("modules/schema/data/b.txt")).unwrap();
    let (ok3, doc3) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok3, "compile after delete failed: {doc3}");
    assert_eq!(task_status(&doc3, "schema#gen:emit"), "ok");
    assert!(dir.path().join(".scpk/gen/schema/emit/pkg/Gen_a.java").exists());
    assert!(
        !dir.path().join(".scpk/gen/schema/emit/pkg/Gen_b.java").exists(),
        "stale generated source must be pruned when input is deleted"
    );

    let run2 = scpk(dir.path(), cache.path()).args(["run", "app"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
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
            ("scpk-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            ("modules/upstream/scpk.yaml", "scala: none\nresources: [schemas]\n"),
            ("modules/upstream/schemas/value.txt", "first"),
            (
                "modules/downstream/scpk.yaml",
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
    let out1 = scpk(dir.path(), cache.path()).args(["run", "downstream"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "first");

    let (ok2, doc2) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok2);
    assert_eq!(task_status(&doc2, "downstream#gen:emit"), "upToDate");

    // Mutate only the upstream module's resource/schema file: downstream generator must re-run.
    fs::write(dir.path().join("modules/upstream/schemas/value.txt"), "second").unwrap();
    let (ok3, doc3) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok3, "{doc3}");
    assert_eq!(task_status(&doc3, "downstream#gen:emit"), "ok");

    let out2 = scpk(dir.path(), cache.path()).args(["run", "downstream"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "second");
}

#[test]
fn cache_false_and_depfiles_makefile_and_json() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::Builder::new().prefix("generator with spaces ").tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let uncached_log = dir.path().join("uncached.log");
    write_files(
        dir.path(),
        &[
            ("scpk-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/app/scpk.yaml",
                &format!(
                    r#"scala: none
mainClass: a.Main
generators:
  always:
    cache: false
    run: 'echo run >> "{}" && mkdir -p ${{outDir}}/a && printf "package a; public class Always {{ public static int N = 1; }}\n" > "${{outDir}}/a/Always.java"'
  makedep:
    depfile: "${{outDir}}/deps.d"
    inputs: ['root.txt']
    run: 'inc=$(cat extra/inc.txt) && mkdir -p "${{outDir}}/a" && printf "%s/a/Dep.java: extra/inc.txt\n" "${{outDir}}" > "${{depfile}}" && printf "package a; public class Dep {{ public static String V = \"%s\"; }}\n" "$inc" > "${{outDir}}/a/Dep.java"'
  jsondep:
    cwd: extra
    depfile: json.d
    inputs: ['root.txt', 'second file.txt']
    run: 'set -- "${{inputs}}" && test "$#" -eq 2 && j=$(cat j.txt) && mkdir -p "${{outDir}}/a" && (test -f ${{depfile}} || printf "{{\"inputs\":[\"j.txt\"]}}\n" > ${{depfile}}) && printf "package a; public class JsonDep {{ public static String V = \"%s\"; }}\n" "$j" > "${{outDir}}/a/JsonDep.java"'
"#,
                    uncached_log.display(),
                ),
            ),
            ("modules/app/root.txt", "root"),
            ("modules/app/second file.txt", "second"),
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
    // `${out}/deps.d` must not leak into `.scpk/gen/app/makedep/deps.d`.
    assert!(!dir.path().join(".scpk/gen/app/makedep/deps.d").exists());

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

    // The JSON manifest lists j.txt relative to cwd: extra. The command deliberately
    // leaves its existing depfile untouched when the list of dependencies is unchanged.
    fs::write(dir.path().join("modules/app/extra/j.txt"), "j2").unwrap();
    let (ok4, doc4) = compile_json(dir.path(), cache.path(), &["--no-daemon"]);
    assert!(ok4);
    assert_eq!(task_status(&doc4, "app#gen:makedep"), "upToDate");
    assert_eq!(task_status(&doc4, "app#gen:jsondep"), "ok");

    let run = scpk(dir.path(), cache.path()).args(["run", "app"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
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
            ("scpk-workspace.yaml", "modules: [modules/*]\nrepositories: []\n"),
            (
                "modules/m/scpk.yaml",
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

    let run = scpk(res_dir.path(), &shared_cache).args(["run", "m"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "main-res");

    // Verify `compile --tests` executes both test-sources and test-resources generators and compiles test classes.
    let (ok, doc) = compile_json(res_dir.path(), &shared_cache, &["--tests", "--no-daemon"]);
    assert!(ok, "{doc}");
    assert_eq!(task_status(&doc, "m#gen:testsources"), "ok");
    assert_eq!(task_status(&doc, "m#gen:testres"), "ok");
    assert!(res_dir.path().join(".scpk/out/m@jvm/test-classes/t/GenHelper.class").exists());
    assert!(res_dir.path().join(".scpk/gen/m/testres/test.txt").exists());
    assert!(res_dir.path().join(".scpk/gen/m/mainres/main.txt").exists());

    // Cross-built Scala 3 + 2.13 workspace: module-scoped vs `perVariant: true` scoping + `scpk test` over generated test-sources & test-resources.
    write_files(
        out_dir,
        &[
            ("scpk-workspace.yaml", "modules: [modules/*]\n"),
            (
                "modules/cross/scpk.yaml",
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
    let test_out = scpk(out_dir, &shared_cache).args(["test", "cross"]).env("SCPK_NO_DAEMON", "1").output().unwrap();
    assert!(
        test_out.status.success(),
        "cross test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    assert!(out_dir.join(".scpk/gen/cross/shared/gen/Shared.scala").exists());
    assert!(out_dir.join(".scpk/gen/cross/@jvm-3/scoped/gen/BinVer.scala").exists());
    assert!(out_dir.join(".scpk/gen/cross/@jvm-2.13/scoped/gen/BinVer.scala").exists());
    let v3 = fs::read_to_string(out_dir.join(".scpk/gen/cross/@jvm-3/scoped/gen/BinVer.scala")).unwrap();
    let v2 = fs::read_to_string(out_dir.join(".scpk/gen/cross/@jvm-2.13/scoped/gen/BinVer.scala")).unwrap();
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
                "scpk-workspace.yaml",
                &format!(
                    "modules: [modules/*]\n\
                     catalog:\n  com.example:gen-tool: '1.0'\n\
                     repositories:\n  - id: local\n    url: {}\n  - central\n",
                    srv.url("/maven/"),
                ),
            ),
            (
                "modules/code/scpk.yaml",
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

    scpk(dir.path(), &cache).arg("install").assert().success();

    let lock_text = fs::read_to_string(dir.path().join("scpk-lock.yaml")).unwrap();
    assert!(lock_text.contains("tool@com.example:gen-tool:1.0"), "lock boot should record tool:\n{lock_text}");
    assert!(lock_text.contains(&expected_sha), "lock must contain tool sha256:\n{lock_text}");

    // First compile trains Leyden AOT (if JDK 25+) and emits Generated.java.
    let (ok1, doc1) = {
        let out = scpk(dir.path(), &cache)
            .args(["--json", "compile", "--no-daemon"])
            .env("SCPK_AOT_DIR", aot_dir.path())
            .output()
            .unwrap();
        let s = String::from_utf8(out.stdout).unwrap();
        let d: Value = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{e}: {s}"));
        (out.status.success(), d)
    };
    assert!(ok1, "tool compile 1 failed: {doc1}");
    assert_eq!(task_status(&doc1, "code#gen:codegen"), "ok");

    if matches!(
        scpk_jvm::worker::java().as_ref().map(scpk_jvm::aot::availability),
        Ok(scpk_jvm::aot::AotAvailability::Available { .. })
    ) {
        let aots: Vec<_> = fs::read_dir(aot_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("tool-") && n.ends_with(".aot")))
            .collect();
        assert!(!aots.is_empty(), "expected Leyden AOT cache (tool-*.aot) for tool JVM");

        // Trigger a clean input change to verify reusing the trained AOT cache succeeds.
        fs::write(dir.path().join("modules/code/input.txt"), "hello-aot").unwrap();
        let out2 = scpk(dir.path(), &cache)
            .args(["--json", "compile", "--no-daemon"])
            .env("SCPK_AOT_DIR", aot_dir.path())
            .output()
            .unwrap();
        assert!(out2.status.success());
    }

    // Delete only this test server's cached gen-tool entry and run `scpk ci` to prove pure-Rust
    // restore of locked `boot:` tool JARs works under CI/frozen mode without invoking the resolver.
    let jar_url = srv.url("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar");
    if let Some(cached_jar) = scpk_fs::cache::cache_path(&cache, &jar_url, None)
        && cached_jar.exists()
    {
        fs::remove_file(&cached_jar).unwrap();
    }
    let reqs_before_ci = srv.count("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar");
    fs::remove_dir_all(dir.path().join(".scpk")).unwrap();
    let ci_out = scpk(dir.path(), &cache)
        .args(["ci", "--no-daemon"])
        .env("CI", "true")
        .env("SCPK_NO_AOT", "1")
        .output()
        .unwrap();
    assert!(
        ci_out.status.success(),
        "scpk ci failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ci_out.stdout),
        String::from_utf8_lossy(&ci_out.stderr)
    );
    assert!(
        srv.count("/maven/com/example/gen-tool/1.0/gen-tool-1.0.jar") > reqs_before_ci,
        "scpk ci should have re-downloaded the locked tool JAR in pure Rust"
    );
    let gen_src = fs::read_to_string(dir.path().join(".scpk/gen/code/codegen/pkg/Generated.java")).unwrap();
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
                "scpk-workspace.yaml",
                "modules: [modules/*]\nrepositories: []\ncatalog:\n  com.example:gen-tool: '1.0'\n  com.example:unused-lib: '2.0'\n",
            ),
            (
                "modules/m/scpk.yaml",
                "scala: none\ndependencies:\n  com.example:unused-lib: catalog\ngenerators:\n  g:\n    tool:\n      coord: com.example:gen-tool\n      version: catalog\n      mainClass: Main\n",
            ),
        ],
    );
    scpk(dir.path(), cache.path())
        .args(["remove", "-F", "m", "--prune-catalog", "--no-install", "com.example:unused-lib"])
        .assert()
        .success();
    let ws = fs::read_to_string(dir.path().join("scpk-workspace.yaml")).unwrap();
    assert!(ws.contains("com.example:gen-tool: '1.0'"), "tool catalog entry pruned:\n{ws}");
    assert!(!ws.contains("unused-lib"), "unused lib entry should be pruned:\n{ws}");
}

// --- IDE (Metals + IntelliJ) + BSP integration ---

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
                "scpk.yaml",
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

    scpk(dir.path(), &cache).arg("install").assert().success();

    // 1. Metals v2 (`.metals/mbt.json`).
    scpk(dir.path(), &cache).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let mbt: Value = serde_json::from_str(&fs::read_to_string(dir.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let roots: BTreeSet<String> = mbt["namespaces"]["rootgen@jvm"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.to_string())
        .collect();
    assert!(
        roots.iter().any(|r| r.ends_with(".scpk/gen/rootgen/srcgen")),
        "expected generated source root in .metals/mbt.json: {roots:?}"
    );

    // 2. IntelliJ (`.idea`).
    scpk(dir.path(), &cache).args(["ide", "idea", "--no-sources"]).assert().success();
    let iml = fs::read_to_string(dir.path().join(".idea/modules/rootgen.iml")).unwrap();
    assert!(
        iml.contains(r#"url="file://$MODULE_DIR$/../../.scpk/gen/rootgen/srcgen""#)
            && iml.contains(r#"generated="true""#),
        "expected generated source folder in .iml:\n{iml}"
    );
    assert!(
        iml.contains(r#"url="file://$MODULE_DIR$/../../.scpk/gen/rootgen/resgen""#)
            && iml.contains(r#"type="java-resource""#),
        "expected generated resource folder in .iml:\n{iml}"
    );
    assert!(
        !iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpk" />"#),
        "root .iml must not blanket-exclude .scpk when generators exist:\n{iml}"
    );
    assert!(iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpk/gen/.staging" />"#), "{iml}");

    // 3. BSP (`buildTarget/sources`, `buildTarget/resources`, `buildTarget/compile`, `inverseSources`).
    let _ = fs::remove_dir_all(dir.path().join(".scpk/gen"));
    let mut bsp = Client::start(dir.path(), Daemon::Shared);
    let targets = bsp.request("workspace/buildTargets", json!({}));
    let target_id = targets["result"]["targets"][0]["id"].clone();

    let sources = bsp.request("buildTarget/sources", json!({ "targets": [target_id.clone()] }));
    let src_items = sources["result"]["items"][0]["sources"].as_array().unwrap();
    let gen_item = src_items
        .iter()
        .find(|s| s["uri"].as_str().unwrap_or("").contains(".scpk/gen/rootgen/srcgen"))
        .unwrap_or_else(|| panic!("missing generated source root in {sources}"));
    assert_eq!(gen_item["generated"], true);

    let resources = bsp.request("buildTarget/resources", json!({ "targets": [target_id.clone()] }));
    let res_items = resources["result"]["items"][0]["resources"].as_array().unwrap();
    assert!(
        res_items.iter().any(|u| u.as_str().unwrap_or("").contains(".scpk/gen/rootgen/resgen")),
        "missing generated resource root in {resources}"
    );

    let compile_res = bsp.request("buildTarget/compile", json!({ "targets": [target_id.clone()] }));
    assert_eq!(compile_res["result"]["statusCode"], 1, "{compile_res}");
    assert!(dir.path().join(".scpk/gen/rootgen/srcgen/p/Gen.java").exists());
    assert!(dir.path().join(".scpk/gen/rootgen/resgen/info.txt").exists());

    let gen_uri =
        format!("file://{}", dir.path().canonicalize().unwrap().join(".scpk/gen/rootgen/srcgen/p/Gen.java").display());
    let inv = bsp.request("buildTarget/inverseSources", json!({ "textDocument": { "uri": gen_uri } }));
    assert_eq!(inv["result"]["targets"], json!([target_id]), "{inv}");
    let cleaned = bsp.ok("buildTarget/cleanCache", json!({"targets": [target_id]}));
    assert_eq!(cleaned["cleaned"], true);
    assert!(!dir.path().join(".scpk/gen/rootgen/srcgen").exists());
    assert!(!dir.path().join(".scpk/gen/rootgen/resgen").exists());
    assert_eq!(fs::read_dir(dir.path().join(".scpk/gen/.stamps")).unwrap().count(), 0);
    bsp.shutdown();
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
            &[("scpk-workspace.yaml", "modules: [modules/*]\n"), ("modules/a/scpk.yaml", mod_yaml)],
        );
        let out = Command::cargo_bin("scpk")
            .unwrap()
            .arg("-C")
            .arg(dir.path())
            .env("SCPK_CONFIG", test_cache::empty_user_config())
            .arg("ls")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "case {name} did not exit 2");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "case {name}: expected {expected:?} in:\n{stderr}");
    }
}

#[test]
fn idea_root_module_keeps_the_child_modules_generated_sources_visible() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpk-workspace.yaml", "modules: ['.', lib]\nrepositories: []\n"),
            ("scpk.yaml", "name: parent\nscala: none\n"),
            ("lib/scpk.yaml", "scala: none\ngenerators:\n  emit:\n    run: echo hi\n"),
        ],
    );
    scpk(dir.path(), cache.path()).args(["ide", "idea", "--no-sources"]).assert().success();
    let iml = fs::read_to_string(dir.path().join(".idea/modules/parent.iml")).unwrap();
    assert!(!iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpk""#), "{iml}");
    assert!(iml.contains(r#"<excludeFolder url="file://$MODULE_DIR$/../../.scpk/gen/.staging""#), "{iml}");
}
