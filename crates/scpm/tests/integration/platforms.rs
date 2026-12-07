//! End-to-end integration tests for Scala.js and Scala Native platforms (issue #46).

use std::fs;
use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::Value;

use crate::{shared_daemon, support, test_cache};

fn worker_prerequisites() -> bool {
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

fn has_clang_pp() -> bool {
    let name = if cfg!(windows) { "clang++.exe" } else { "clang++" };
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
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

fn assert_unlinked_discovery(dir: &Path, cache: &Path, ids: &[&str], suite: &str, link_subdir: &str) {
    let ws = scpm::workspace::load(dir).unwrap();
    let lock = scpm::lockfile::Lockfile::read(dir).unwrap().unwrap();
    let (lock, _) = scpm::install::host_projection(&lock).unwrap();
    let tc = scpm::compile::Toolchain::with_cache(&ws, &lock, cache).unwrap();
    for &id in ids {
        let v = ws.variant(id).unwrap();
        let discovered = scpm::testing::discover_tests(&tc, v).unwrap();
        let classes: Vec<&str> = discovered.iter().flat_map(|(_, cs)| cs.iter().map(String::as_str)).collect();
        assert!(classes.contains(&suite), "missing suite for {id}: {discovered:?}");
        assert!(!dir.join(".scpm/out").join(id).join(link_subdir).exists(), "discovery must not link {id}");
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

#[test]
fn platforms_config_variants_and_generators_cross_build() {
    let tmp = tempfile::tempdir().unwrap();
    write_files(
        tmp.path(),
        &[
            (
                "scpm-workspace.yaml",
                "\
modules:
  - modules/*
toolchain:
  scala: '3.9.0'
  scalaJs: 1.23.0
  scalaNative: 0.5.13
lock:
  systems: [linux-x86_64]
",
            ),
            (
                "modules/core/scpm.yaml",
                "\
platforms: [jvm, js, native]
scala: ['3.9.0', '2.13.18']
generators:
  buildInfo:
    perVariant: true
    run: 'echo ok'
",
            ),
            (
                "modules/app/scpm.yaml",
                "\
platforms: [js, native]
scala: ['3.9.0', '2.13.18']
dependencies:
  core: workspace:*
mainClass: app.Main
",
            ),
        ],
    );

    let cache = test_cache::coursier_cache();
    let out = scpm(tmp.path(), &cache).args(["--json", "ls"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let variants: Vec<&str> = doc.as_array().unwrap().iter().filter_map(|v| v["id"].as_str()).collect();
    for expected in [
        "core@jvm-3",
        "core@jvm-2.13",
        "core@js-3",
        "core@js-2.13",
        "core@native-3",
        "core@native-2.13",
        "app@js-3",
        "app@js-2.13",
        "app@native-3",
        "app@native-2.13",
    ] {
        assert!(variants.contains(&expected), "missing {expected} in {variants:?}");
    }

    // Invalid toolchain.scalaJs / scalaNative fail cleanly with exit code 2.
    let bad = tempfile::tempdir().unwrap();
    write_files(
        bad.path(),
        &[
            (
                "scpm-workspace.yaml",
                "\
modules: [modules/*]
toolchain:
  scala: 3.9.0
  scalaJs: 1.20.0
  scalaNative: 0.4.17
",
            ),
            ("modules/a/scpm.yaml", "platforms: [js, native]\n"),
        ],
    );
    let err_out = scpm(bad.path(), &cache).args(["ls"]).output().unwrap();
    assert_eq!(err_out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&err_out.stderr);
    assert!(stderr.contains("toolchain.scalaJs"), "{stderr}");
    assert!(stderr.contains("toolchain.scalaNative"), "{stderr}");
}

#[test]
fn scala_js_cross_build_run_and_test_end_to_end() {
    if !worker_prerequisites() {
        return;
    }
    if scpm::testing::node_executable().is_err() {
        support::skip("needs `node` on PATH (or SCPM_NODE) for Scala.js tests");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    write_files(
        tmp.path(),
        &[
            (
                "scpm-workspace.yaml",
                "\
modules:
  - modules/*
toolchain:
  scala: '3.9.0'
  scalaJs: 1.23.0
lock:
  systems: [linux-x86_64]
catalog:
  org.scalameta::munit: 1.2.1
",
            ),
            (
                "modules/core/scpm.yaml",
                "\
platforms: [jvm, js]
scala: ['3.9.0', '2.13.18']
generators:
  platformTag:
    perVariant: true
    run: 'mkdir -p \"${outDir}/tag\" && printf \"package core\\nobject PlatformInfo { val tag = \\\"${platform}-${scalaBinaryVersion}\\\" }\\n\" >| \"${outDir}/tag/PlatformInfo.scala\"'
",
            ),
            (
                "modules/core/src/main/scala/core/Greeting.scala",
                "\
package core
object Greeting {
  def greet(name: String): String = s\"hello $name from ${PlatformInfo.tag} (${PlatformSpecific.kind})\"
}
",
            ),
            (
                "modules/core/src/main/scala-jvm/core/PlatformSpecific.scala",
                "\
package core
object PlatformSpecific {
  def kind: String = \"jvm-impl\"
}
",
            ),
            (
                "modules/core/src/main/scala-js/core/PlatformSpecific.scala",
                "\
package core
import scala.scalajs.js
object PlatformSpecific {
  def kind: String = js.JSON.stringify(js.Array(\"js\", \"impl\"))
}
",
            ),
            (
                "modules/app/scpm.yaml",
                "\
platforms: [jvm, js]
scala: ['3.9.0', '2.13.18']
dependencies:
  core: workspace:*
testDependencies:
  org.scalameta::munit: catalog
mainClass: app.Main
",
            ),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "\
package app
object Main {
  def main(args: Array[String]): Unit = {
    println(core.Greeting.greet(args.headOption.getOrElse(\"world\")))
  }
}
",
            ),
            (
                "modules/app/src/test/scala/app/GreetingSuite.scala",
                "\
package app
class GreetingSuite extends munit.FunSuite {
  test(\"greeting includes platform\") {
    assert(core.Greeting.greet(\"scpm\").contains(\"hello scpm from\"))
  }
}
",
            ),
        ],
    );

    let cache = test_cache::coursier_cache();

    // `scpm install` + `compile` across JVM & JS (Scala 3 & 2.13).
    let install = scpm(tmp.path(), &cache).args(["install"]).output().unwrap();
    assert!(install.status.success(), "install stderr: {}", String::from_utf8_lossy(&install.stderr));

    // Verify CommonJS package.json guard persists after linking so ancestor `"type": "module"` does not break `node`.
    fs::write(tmp.path().join("package.json"), "{\"type\":\"module\"}\n").unwrap();

    // `scpm run` on Scala 3 JS, Scala 2.13 JS, and Scala 3 JVM.
    let run_js3 = scpm(tmp.path(), &cache).args(["run", "app@js-3", "--", "alice"]).output().unwrap();
    assert!(run_js3.status.success(), "js-3 run stderr: {}", String::from_utf8_lossy(&run_js3.stderr));
    let cjs_pkg = fs::read_to_string(tmp.path().join(".scpm/out/app@js-3/js/package.json")).unwrap();
    assert!(cjs_pkg.contains("commonjs"), "unexpected package.json: {cjs_pkg}");
    let out_js3 = String::from_utf8_lossy(&run_js3.stdout);
    assert!(out_js3.contains("hello alice from js-3 ([\"js\",\"impl\"])"), "got: {out_js3}");

    // Second run uses cached linked JS artifact.
    let run_js3_cached = scpm(tmp.path(), &cache).args(["run", "app@js-3", "--", "bob"]).output().unwrap();
    assert!(run_js3_cached.status.success());
    assert!(String::from_utf8_lossy(&run_js3_cached.stdout).contains("hello bob from js-3"));

    let run_js2 = scpm(tmp.path(), &cache).args(["run", "app@js-2.13", "--", "eve"]).output().unwrap();
    assert!(run_js2.status.success(), "js-2.13 run stderr: {}", String::from_utf8_lossy(&run_js2.stderr));
    assert!(
        String::from_utf8_lossy(&run_js2.stdout).contains("hello eve from js-2.13 ([\"js\",\"impl\"])"),
        "got: {}",
        String::from_utf8_lossy(&run_js2.stdout)
    );

    let run_jvm = scpm(tmp.path(), &cache).args(["run", "app@jvm-3", "--", "jvm"]).output().unwrap();
    assert!(run_jvm.status.success());
    assert!(String::from_utf8_lossy(&run_jvm.stdout).contains("hello jvm from jvm-3 (jvm-impl)"));

    // `--debug` is rejected clearly for JS on both `run` and `test`.
    let dbg = scpm(tmp.path(), &cache).args(["run", "app@js-3", "--debug=5005"]).output().unwrap();
    assert!(!dbg.status.success());
    assert!(String::from_utf8_lossy(&dbg.stderr).contains("--debug"));
    let dbg_test = scpm(tmp.path(), &cache).args(["test", "app@js-3", "--debug=5005"]).output().unwrap();
    assert_eq!(dbg_test.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&dbg_test.stderr).contains("--debug"));

    // Test discovery after `compile --tests` works on JS targets without linking `.scpm/out/.../js-test`.
    let comp_tests = scpm(tmp.path(), &cache).args(["compile", "--tests"]).output().unwrap();
    assert!(comp_tests.status.success(), "compile --tests stderr: {}", String::from_utf8_lossy(&comp_tests.stderr));
    assert_unlinked_discovery(tmp.path(), &cache, &["app@js-3", "app@js-2.13"], "app.GreetingSuite", "js-test");

    // `scpm test` & `scpm ci` across both JS and JVM variants.
    let test = scpm(tmp.path(), &cache).args(["--json", "test"]).output().unwrap();
    assert!(test.status.success(), "test stderr: {}", String::from_utf8_lossy(&test.stderr));
    let test_doc: Value = serde_json::from_slice(&test.stdout).unwrap();
    assert_eq!(test_doc["ok"], true, "{test_doc}");
    assert!(tmp.path().join(".scpm/out/app@js-3/test-reports/junit.xml").is_file());
    assert!(tmp.path().join(".scpm/out/app@js-2.13/test-reports/junit.xml").is_file());

    // `scpm ide metals` generates mbt.json with `-scalajs` for Scala 3 JS and `scalajs-compiler` for 2.13 JS.
    let metals = scpm(tmp.path(), &cache).args(["ide", "metals"]).output().unwrap();
    assert!(metals.status.success(), "metals stderr: {}", String::from_utf8_lossy(&metals.stderr));
    let mbt: Value = serde_json::from_str(&fs::read_to_string(tmp.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let js3_opts = mbt["namespaces"]["app@js-3"]["scalacOptions"].as_array().unwrap();
    assert!(js3_opts.iter().any(|o| o == "-scalajs"), "{js3_opts:?}");
    let js2_opts = mbt["namespaces"]["app@js-2.13"]["scalacOptions"].as_array().unwrap();
    assert!(js2_opts.iter().any(|o| o.as_str().is_some_and(|s| s.contains("scalajs-compiler"))), "{js2_opts:?}");

    // `scpm classpath` & `scpm why` work on JS variants.
    let cp = scpm(tmp.path(), &cache).args(["classpath", "app@js-3"]).output().unwrap();
    assert!(cp.status.success());
    assert!(String::from_utf8_lossy(&cp.stdout).contains("scala3-library_sjs1_3"));

    let why =
        scpm(tmp.path(), &cache).args(["why", "-F", "app@js-3", "org.scala-js:scalajs-library_2.13"]).output().unwrap();
    assert!(why.status.success(), "why stderr: {}", String::from_utf8_lossy(&why.stderr));

    // `scpm ide launch app@js-3:test --print-command` preserves the run log and outputs `PlatformTestMain`.
    let launch_test = scpm(tmp.path(), &cache)
        .args(["--json", "ide", "launch", "app@js-3:test", "--print-command"])
        .output()
        .unwrap();
    assert!(launch_test.status.success(), "ide launch stderr: {}", String::from_utf8_lossy(&launch_test.stderr));
    let launch_doc: Value = serde_json::from_slice(&launch_test.stdout).unwrap();
    assert!(launch_doc["args"].as_array().is_some_and(|a| a.iter().any(|x| x == "scpm.worker.PlatformTestMain")));

    // Frozen `scpm ci` passes across JS & JVM variants.
    let ci = scpm(tmp.path(), &cache).args(["ci"]).output().unwrap();
    assert!(ci.status.success(), "ci stderr: {}", String::from_utf8_lossy(&ci.stderr));
}

#[test]
fn scala_native_cross_build_run_and_test_end_to_end() {
    if !worker_prerequisites() {
        return;
    }
    if !has_clang_pp() {
        support::skip("needs `clang++` on PATH for Scala Native tests");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    write_files(
        tmp.path(),
        &[
            (
                "scpm-workspace.yaml",
                "\
modules:
  - modules/*
toolchain:
  scala: '3.9.0'
  scalaNative: 0.5.13
lock:
  systems: [linux-x86_64]
catalog:
  org.scalameta::munit: 1.2.1
",
            ),
            (
                "modules/app/scpm.yaml",
                "\
platforms: [native]
scala: ['3.9.0', '2.13.18']
testDependencies:
  org.scalameta::munit: catalog
mainClass: app.Main
",
            ),
            (
                "modules/app/src/main/scala-native/app/Main.scala",
                "\
package app
import scala.scalanative.unsafe.{Ptr, sizeof}
object Main {
  def greeting(name: String): String = s\"native hello $name (ptr=${sizeof[Ptr[Byte]]})\"
  def main(args: Array[String]): Unit = {
    println(greeting(args.headOption.getOrElse(\"world\")))
  }
}
",
            ),
            (
                "modules/app/src/test/scala/app/NativeSuite.scala",
                "\
package app
class NativeSuite extends munit.FunSuite {
  test(\"native greeting\") {
    assert(Main.greeting(\"scpm\").startsWith(\"native hello scpm\"))
  }
}
",
            ),
        ],
    );

    let cache = test_cache::coursier_cache();
    let install = scpm(tmp.path(), &cache).args(["install"]).output().unwrap();
    assert!(install.status.success(), "install stderr: {}", String::from_utf8_lossy(&install.stderr));

    // Native test discovery works after `compile --tests` without running the Native linker.
    let comp_tests = scpm(tmp.path(), &cache).args(["compile", "--tests"]).output().unwrap();
    assert!(comp_tests.status.success(), "compile --tests stderr: {}", String::from_utf8_lossy(&comp_tests.stderr));
    assert_unlinked_discovery(
        tmp.path(),
        &cache,
        &["app@native-3", "app@native-2.13"],
        "app.NativeSuite",
        "native-test",
    );

    let run3 = scpm(tmp.path(), &cache).args(["run", "app@native-3", "--", "alice"]).output().unwrap();
    assert!(run3.status.success(), "native-3 run stderr: {}", String::from_utf8_lossy(&run3.stderr));
    let out3 = String::from_utf8_lossy(&run3.stdout);
    assert!(out3.contains("native hello alice (ptr="), "got: {out3}");

    let run2 = scpm(tmp.path(), &cache).args(["run", "app@native-2.13", "--", "bob"]).output().unwrap();
    assert!(run2.status.success(), "native-2.13 run stderr: {}", String::from_utf8_lossy(&run2.stderr));
    let out2 = String::from_utf8_lossy(&run2.stdout);
    assert!(out2.contains("native hello bob (ptr="), "got: {out2}");

    let test = scpm(tmp.path(), &cache).args(["--json", "test"]).output().unwrap();
    let test_stdout = String::from_utf8_lossy(&test.stdout);
    let test_stderr = String::from_utf8_lossy(&test.stderr);
    assert!(test.status.success(), "native test stdout: {test_stdout}\nnative test stderr: {test_stderr}");
    let test_doc: Value = serde_json::from_slice(&test.stdout).unwrap();
    assert_eq!(test_doc["ok"], true, "{test_doc}");
    assert!(tmp.path().join(".scpm/out/app@native-3/test-reports/junit.xml").is_file());
    assert!(tmp.path().join(".scpm/out/app@native-2.13/test-reports/junit.xml").is_file());

    // `scpm ide metals` includes `nscplugin` for Native variants.
    let metals = scpm(tmp.path(), &cache).args(["ide", "metals"]).output().unwrap();
    assert!(metals.status.success(), "metals stderr: {}", String::from_utf8_lossy(&metals.stderr));
    let mbt: Value = serde_json::from_str(&fs::read_to_string(tmp.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let nat3_opts = mbt["namespaces"]["app@native-3"]["scalacOptions"].as_array().unwrap();
    assert!(nat3_opts.iter().any(|o| o.as_str().is_some_and(|s| s.contains("nscplugin"))), "{nat3_opts:?}");

    // Frozen `scpm ci` passes for Native variants.
    let ci = scpm(tmp.path(), &cache).args(["ci"]).output().unwrap();
    assert!(ci.status.success(), "native ci stderr: {}", String::from_utf8_lossy(&ci.stderr));
}

#[test]
fn link_failure_on_js_does_not_abort_jvm_tests() {
    if !worker_prerequisites() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    write_files(
        tmp.path(),
        &[
            (
                "scpm-workspace.yaml",
                "\
modules:
  - modules/*
toolchain:
  scala: '3.9.0'
  scalaJs: 1.23.0
lock:
  systems: [linux-x86_64]
catalog:
  org.scalameta::munit: 1.2.1
",
            ),
            (
                "modules/app/scpm.yaml",
                "\
platforms: [jvm, js]
testDependencies:
  org.scalameta::munit: catalog
",
            ),
            ("modules/app/src/main/scala-jvm/app/Impl.scala", "package app\nobject Impl { def ok: Boolean = true }\n"),
            (
                "modules/app/src/main/scala-js/app/Impl.scala",
                "package app\nimport scala.scalajs.js.annotation.JSExportTopLevel\nobject Impl {\n  @JSExportTopLevel(\"dup\") def a(): Int = 1\n  def ok: Boolean = true\n}\nobject Dup {\n  @JSExportTopLevel(\"dup\") def b(): Int = 2\n}\n",
            ),
            (
                "modules/app/src/test/scala/app/AppSuite.scala",
                "package app\nclass AppSuite extends munit.FunSuite { test(\"ok\") { assert(Impl.ok) } }\n",
            ),
        ],
    );

    let cache = test_cache::coursier_cache();
    let install = scpm(tmp.path(), &cache).args(["install"]).output().unwrap();
    assert!(install.status.success(), "install stderr: {}", String::from_utf8_lossy(&install.stderr));

    let out = scpm(tmp.path(), &cache).args(["--json", "test"]).output().unwrap();
    assert!(!out.status.success(), "test unexpectedly succeeded");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], false, "{doc}");
    // JS link task failed without preventing JVM tests from running and reporting.
    assert!(
        doc["tasks"]
            .as_array()
            .is_some_and(|ts| ts.iter().any(|t| t["task"] == "app@js-3#link-test" && t["status"] == "failed")),
        "expected app@js-3#link-test failure in {doc}"
    );
    let jvm_junit = tmp.path().join(".scpm/out/app@jvm-3/test-reports/junit.xml");
    assert!(jvm_junit.is_file(), "JVM tests did not run when JS link failed: {doc}");
    let js_junit = tmp.path().join(".scpm/out/app@js-3/test-reports/junit.xml");
    assert!(js_junit.is_file(), "failed JS link must record an error junit.xml: {doc}");
    assert!(fs::read_to_string(&js_junit).unwrap().contains("<error "), "{js_junit:?}");
}
