//! Cross-platform support (`platforms: [jvm, js, native]`): variant expansion, source discovery,
//! dependency resolution, linking, `scpm run`, `scpm test`, and `scpm ci` (Issue #46).

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

mod support;

const SCALA_3: &str = "3.9.0";
const SCALA_213: &str = "2.13.18";
const MUNIT: &str = "1.3.6";

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

/// Collects `<link_root>/<launch_key>/<fp_prefix>` directories containing `filename`.
fn fp_dirs_with_file(link_root: &Path, filename: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for launch in fs::read_dir(link_root).unwrap().flatten() {
        if !launch.path().is_dir() {
            continue;
        }
        for fp in fs::read_dir(launch.path()).unwrap().flatten() {
            let p = fp.path();
            if p.join(filename).is_file() {
                found.push(p);
            }
        }
    }
    found
}

fn plain_scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C").arg(dir).env("SCPM_NO_DAEMON", "1").env_remove("CI").env_remove("GITHUB_ACTIONS");
    cmd
}

fn e2e_prerequisites() -> bool {
    use scpm::helpers::Helper;
    let has_worker = scpm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_runner = scpm::worker::helper_jar(Helper::TestRunner).is_ok();
    let has_resolver = scpm::helpers::jars(Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_worker && has_runner && has_resolver && has_java) {
        support::skip("needs a JDK and built worker jars (run `sbt \"package; resolver/stage\"` in worker/)");
        return false;
    }
    true
}

fn e2e_scpm(dir: &Path, daemon_dir: &Path) -> Command {
    use scpm::helpers::Helper;
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("SCPM_WORKER_JAR", scpm::worker::helper_jar(Helper::CompileWorker).unwrap())
        .env("SCPM_TEST_RUNNER_JAR", scpm::worker::helper_jar(Helper::TestRunner).unwrap())
        .env("SCPM_DAEMON_DIR", daemon_dir)
        .env("SCPM_NO_DAEMON", "1")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .timeout(std::time::Duration::from_secs(300));
    cmd
}

#[test]
fn variant_expansion_source_discovery_and_selectors() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
            (
                "modules/core/scpm.yaml",
                &format!(
                    r#"platforms: [jvm, js, native]
scala: ['{SCALA_3}', '{SCALA_213}']
variants:
  js:
    scalacOptions: [-Xjs-opt]
    js: {{moduleKind: commonjs, mode: full}}
  native:
    scalacOptions: [-Xnative-opt]
    native: {{mode: release-fast, gc: commix, lto: thin}}
  js-3:
    scalacOptions: [-Xjs3-only]
  native-2.13:
    scalacOptions: [-Xnative213-only]
"#
                ),
            ),
            ("modules/core/src/main/scala/Shared.scala", "object Shared\n"),
            ("modules/core/src/main/scala-jvm/Jvm.scala", "object JvmOnly\n"),
            ("modules/core/src/main/scala-js/Js.scala", "object JsOnly\n"),
            ("modules/core/src/main/scala-native/Native.scala", "object NativeOnly\n"),
            ("modules/core/src/test/scala-js/JsTest.scala", "object JsTest\n"),
            ("modules/core/src/test/scala-native/NativeTest.scala", "object NativeTest\n"),
        ],
    );

    let out = plain_scpm(dir.path()).args(["--json", "config", "core"]).output().unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let variants: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = variants.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        vec!["core@jvm-3", "core@jvm-2.13", "core@js-3", "core@js-2.13", "core@native-3", "core@native-2.13",]
    );

    let by_id = |id: &str| variants.iter().find(|v| v["id"] == id).unwrap();
    let sources = |id: &str| -> Vec<&str> {
        by_id(id)["sources"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect()
    };
    let test_sources = |id: &str| -> Vec<&str> {
        by_id(id)["testSources"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect()
    };

    assert!(sources("core@jvm-3").contains(&"modules/core/src/main/scala-jvm"));
    assert!(!sources("core@jvm-3").contains(&"modules/core/src/main/scala-js"));
    assert!(!sources("core@jvm-3").contains(&"modules/core/src/main/scala-native"));

    assert!(sources("core@js-3").contains(&"modules/core/src/main/scala-js"));
    assert!(!sources("core@js-3").contains(&"modules/core/src/main/scala-jvm"));
    assert!(test_sources("core@js-3").contains(&"modules/core/src/test/scala-js"));
    assert!(!test_sources("core@js-3").contains(&"modules/core/src/test/scala-native"));

    assert!(sources("core@native-2.13").contains(&"modules/core/src/main/scala-native"));
    assert!(test_sources("core@native-2.13").contains(&"modules/core/src/test/scala-native"));

    assert_eq!(by_id("core@js-3")["scalacOptions"], serde_json::json!(["-Xjs-opt", "-Xjs3-only"]));
    assert_eq!(by_id("core@js-2.13")["scalacOptions"], serde_json::json!(["-Xjs-opt"]));
    assert_eq!(by_id("core@js-3")["js"], serde_json::json!({"moduleKind": "commonjs", "mode": "full"}));

    assert_eq!(by_id("core@native-3")["scalacOptions"], serde_json::json!(["-Xnative-opt"]));
    assert_eq!(by_id("core@native-2.13")["scalacOptions"], serde_json::json!(["-Xnative-opt", "-Xnative213-only"]));
    assert_eq!(
        by_id("core@native-3")["native"],
        serde_json::json!({"mode": "release-fast", "gc": "commix", "lto": "thin"})
    );
}

#[test]
fn workspace_edges_match_by_platform_and_scala_binary() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
            ("modules/core/scpm.yaml", &format!("platforms: [jvm, js, native]\nscala: ['{SCALA_3}', '{SCALA_213}']\n")),
            (
                "modules/app/scpm.yaml",
                &format!(
                    "platforms: [jvm, js, native]\n\
                     scala: ['{SCALA_3}', '{SCALA_213}']\n\
                     dependencies:\n  core: 'workspace:*'\n"
                ),
            ),
        ],
    );

    let out = plain_scpm(dir.path()).args(["--json", "graph"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut edges: Vec<(&str, &str)> = doc["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["from"].as_str().unwrap(), e["to"].as_str().unwrap()))
        .collect();
    edges.sort();
    let mut expected = vec![
        ("app@jvm-3", "core@jvm-3"),
        ("app@jvm-2.13", "core@jvm-2.13"),
        ("app@js-3", "core@js-3"),
        ("app@js-2.13", "core@js-2.13"),
        ("app@native-3", "core@native-3"),
        ("app@native-2.13", "core@native-2.13"),
    ];
    expected.sort();
    assert_eq!(edges, expected);

    // Mismatched platform fails cleanly with exit code 2.
    let mismatch = tempfile::tempdir().unwrap();
    write_files(
        mismatch.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
            ("modules/core/scpm.yaml", "platforms: [jvm]\n"),
            ("modules/app/scpm.yaml", "platforms: [jvm, js]\ndependencies:\n  core: 'workspace:*'\n"),
        ],
    );
    let out = plain_scpm(mismatch.path()).args(["graph"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("app@js-3 depends on `core`, which has no matching variant"), "{err}");
}

#[test]
fn java_only_rejects_js_and_native_platforms() {
    for platforms in ["[js]", "[native]", "[jvm, js]", "[jvm, native]"] {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
                ("modules/java-mod/scpm.yaml", &format!("scala: none\nplatforms: {platforms}\n")),
            ],
        );
        let out = plain_scpm(dir.path()).args(["ls"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "platforms={platforms}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("Java-only modules (`scala: none`) can only target the jvm platform"), "{err}");
    }
}

#[test]
fn validates_toolchain_scala_js_and_scala_native_versions() {
    for (field, bad) in
        [("scalaJs", "2.0.0"), ("scalaJs", "^1.18.0"), ("scalaNative", "0.4.17"), ("scalaNative", "^0.5.0")]
    {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "scpm-workspace.yaml",
                    &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}, {field}: '{bad}'}}\n"),
                ),
                ("modules/a/scpm.yaml", "platforms: [jvm]\n"),
            ],
        );
        let out = plain_scpm(dir.path()).args(["ls"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{field}={bad}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("toolchain.{field}")), "{err}");
    }

    let ok_dir = tempfile::tempdir().unwrap();
    write_files(
        ok_dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                &format!(
                    "modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}, scalaJs: '1.22.0', scalaNative: '0.5.12'}}\n"
                ),
            ),
            ("modules/a/scpm.yaml", "platforms: [jvm, js, native]\n"),
        ],
    );
    let out = plain_scpm(ok_dir.path()).args(["ls"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn scala_js_end_to_end_compile_link_run_and_test() {
    if !e2e_prerequisites() {
        return;
    }
    if scpm::link::find_node().is_err() {
        support::skip("Node.js (`node`) is not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
            ("modules/core/scpm.yaml", "platforms: [jvm, js]\n"),
            (
                "modules/core/src/main/scala/core/Greeting.scala",
                "package core\nobject Greeting:\n  def greet(who: String): String = s\"hello $who from ${PlatformInfo.name}\"\n",
            ),
            (
                "modules/core/src/main/scala-jvm/core/PlatformInfo.scala",
                "package core\nobject PlatformInfo:\n  val name: String = \"jvm\"\n",
            ),
            (
                "modules/core/src/main/scala-js/core/PlatformInfo.scala",
                "package core\nobject PlatformInfo:\n  val name: String = \"js\"\n",
            ),
            (
                "modules/app/scpm.yaml",
                &format!(
                    "platforms: [jvm, js]\n\
                     mainClass: app.Main\n\
                     dependencies:\n  core: 'workspace:*'\n\
                     testDependencies:\n  org.scalameta::munit: '{MUNIT}'\n"
                ),
            ),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "package app\nobject Main:\n  def main(args: Array[String]): Unit =\n    val who = args.headOption.getOrElse(\"world\")\n    println(core.Greeting.greet(who))\n",
            ),
            (
                "modules/app/src/test/scala/app/GreetingSuite.scala",
                "package app\nclass GreetingSuite extends munit.FunSuite:\n  test(\"greets with platform\"):\n    assertEquals(core.Greeting.greet(\"scpm\"), s\"hello scpm from ${core.PlatformInfo.name}\")\n",
            ),
            (
                "modules/app/src/test/scala-js/app/JsOnlySuite.scala",
                "package app\nclass JsOnlySuite extends munit.FunSuite:\n  test(\"runs on js\"):\n    assertEquals(core.PlatformInfo.name, \"js\")\n",
            ),
        ],
    );

    // 1. Install and verify lockfile contents.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["install"]).output().unwrap();
    assert!(
        out.status.success(),
        "install failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock.contains("scalajs-linker@"), "lock missing scalajs-linker boot entry:\n{lock}");
    assert!(lock.contains("scala3-library_sjs1_3"), "lock missing scala3-library_sjs1_3");
    assert!(lock.contains("scalajs-library_2.13"), "lock missing scalajs-library_2.13");
    assert!(lock.contains("scalajs-test-bridge_2.13"), "lock missing scalajs-test-bridge_2.13");
    assert!(lock.contains("munit_sjs1_3"), "lock missing munit_sjs1_3");

    // 2. `scpm run app@js-3 -- scpm-js` compiles, links, and runs under Node.js.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@js-3", "--", "scpm-js"]).output().unwrap();
    assert!(
        out.status.success(),
        "run app@js-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello scpm-js from js");
    let link_root = dir.path().join(".scpm/out/app@js-3/link");
    let subdirs_1 = fp_dirs_with_file(&link_root, "main.js");
    assert_eq!(
        subdirs_1.len(),
        1,
        "expected 1 fingerprint-scoped output dir with main.js under {}",
        link_root.display()
    );

    // Running with different args uses a distinct isolated launch subdir without clobbering the first.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@js-3", "--", "other-js"]).output().unwrap();
    assert!(
        out.status.success(),
        "second run app@js-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello other-js from js");
    let subdirs_2 = fp_dirs_with_file(&link_root, "main.js");
    assert_eq!(subdirs_2.len(), 2, "expected 2 isolated launch/fingerprint subdirs under {}", link_root.display());
    assert_ne!(subdirs_2[0].parent(), subdirs_2[1].parent(), "expected distinct launch keys for different args");

    // 3. `scpm run app@jvm-3 -- scpm-jvm` verifies JVM cross-build still runs cleanly.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@jvm-3", "--", "scpm-jvm"]).output().unwrap();
    assert!(
        out.status.success(),
        "run app@jvm-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello scpm-jvm from jvm");

    // 4. `scpm test app@js-3 --json` runs both shared & JS-only munit suites via Node.js.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["--json", "test", "app@js-3"]).output().unwrap();
    assert!(
        out.status.success(),
        "test app@js-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    let passed = report["tests"]["passed"].as_u64().unwrap_or(0);
    assert_eq!(passed, 2, "expected 2 JS tests passed: {report}");
    let junit = dir.path().join(".scpm/out/app@js-3/test-reports/junit.xml");
    assert!(junit.is_file(), "missing JUnit XML at {}", junit.display());
    let junit_text = fs::read_to_string(&junit).unwrap();
    assert!(junit_text.contains("app.GreetingSuite") && junit_text.contains("app.JsOnlySuite"), "{junit_text}");

    // 5. `scpm ci -F app@js-3` runs frozen end-to-end.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["ci", "-F", "app@js-3"]).output().unwrap();
    assert!(
        out.status.success(),
        "ci -F app@js-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 6. `scpm link app@js-3` links and prints path; editing a source creates a new fingerprint dir
    // under the same launch key without clobbering the previous fingerprint's linked output.
    let parse_linked_path = |stdout: &[u8]| -> PathBuf {
        let line = String::from_utf8_lossy(stdout);
        let (_, path_str) = line.trim().split_once("  ").expect("expected `<id>  <path>` from `scpm link`");
        PathBuf::from(path_str.trim())
    };
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["link", "app@js-3"]).output().unwrap();
    assert!(out.status.success(), "link failed: {}", String::from_utf8_lossy(&out.stderr));
    let first_js = parse_linked_path(&out.stdout);
    assert!(first_js.is_file() && first_js.file_name().and_then(|n| n.to_str()) == Some("main.js"), "{first_js:?}");
    let first_fp_dir = first_js.parent().unwrap().to_path_buf();
    let launch_dir = first_fp_dir.parent().unwrap().to_path_buf();

    fs::write(
        dir.path().join("modules/app/src/main/scala/app/Main.scala"),
        "package app\nobject Main:\n  def main(args: Array[String]): Unit =\n    val who = args.headOption.getOrElse(\"world-v2\")\n    println(core.Greeting.greet(who))\n",
    )
    .unwrap();
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["link", "app@js-3"]).output().unwrap();
    assert!(out.status.success(), "re-link failed: {}", String::from_utf8_lossy(&out.stderr));
    let second_js = parse_linked_path(&out.stdout);
    assert!(second_js.is_file(), "{second_js:?}");
    let second_fp_dir = second_js.parent().unwrap().to_path_buf();
    assert_eq!(second_fp_dir.parent(), Some(launch_dir.as_path()), "expected same launch key directory");
    assert_ne!(first_fp_dir, second_fp_dir, "expected distinct fingerprint directory after source change");
    assert!(first_js.is_file(), "previous fingerprint output must not be overwritten or deleted");

    // 7. Missing Node.js reports a clear error.
    let out = e2e_scpm(dir.path(), daemon_dir.path())
        .env("SCPM_NODE", "/nonexistent/node-binary")
        .args(["run", "app@js-3"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("SCPM_NODE"), "{err}");
}

#[test]
fn scala_native_end_to_end_compile_link_run_and_test() {
    if !e2e_prerequisites() {
        return;
    }
    if scpm::link::find_clang().is_err() {
        support::skip("clang / clang++ is not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA_3}}}\n")),
            ("modules/core/scpm.yaml", "platforms: [jvm, native]\n"),
            (
                "modules/core/src/main/scala/core/Greeting.scala",
                "package core\nobject Greeting:\n  def greet(who: String): String = s\"hello $who from ${PlatformInfo.name}\"\n",
            ),
            (
                "modules/core/src/main/scala-jvm/core/PlatformInfo.scala",
                "package core\nobject PlatformInfo:\n  val name: String = \"jvm\"\n",
            ),
            (
                "modules/core/src/main/scala-native/core/PlatformInfo.scala",
                "package core\nobject PlatformInfo:\n  val name: String = \"native\"\n",
            ),
            (
                "modules/app/scpm.yaml",
                &format!(
                    "platforms: [jvm, native]\n\
                     mainClass: app.Main\n\
                     dependencies:\n  core: 'workspace:*'\n\
                     testDependencies:\n  org.scalameta::munit: '{MUNIT}'\n"
                ),
            ),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "package app\nobject Main:\n  def main(args: Array[String]): Unit =\n    val who = args.headOption.getOrElse(\"world\")\n    println(core.Greeting.greet(who))\n",
            ),
            (
                "modules/app/src/test/scala/app/GreetingSuite.scala",
                "package app\nclass GreetingSuite extends munit.FunSuite:\n  test(\"greets with native platform\"):\n    assertEquals(core.Greeting.greet(\"scpm\"), s\"hello scpm from ${core.PlatformInfo.name}\")\n",
            ),
            (
                "modules/app/src/test/scala-native/app/NativeOnlySuite.scala",
                "package app\nclass NativeOnlySuite extends munit.FunSuite:\n  test(\"runs on native\"):\n    assertEquals(core.PlatformInfo.name, \"native\")\n",
            ),
            ("modules/native/scpm.yaml", "platforms: [native]\nmainClass: nativemod.Main\n"),
            (
                "modules/native/src/main/scala/nativemod/Main.scala",
                "package nativemod\nobject Main:\n  def main(args: Array[String]): Unit = println(\"named-native-ok\")\n",
            ),
        ],
    );

    // 1. Install and verify lockfile contents.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["install"]).output().unwrap();
    assert!(
        out.status.success(),
        "install failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock.contains("scalanative-tools@"), "lock missing scalanative-tools:\n{lock}");
    assert!(lock.contains("scalanative-plugin@"), "lock missing scalanative-plugin:\n{lock}");
    assert!(lock.contains("scala3lib_native0.5_3"), "lock missing scala3lib_native0.5_3");
    assert!(lock.contains("nativelib_native0.5_3"), "lock missing nativelib_native0.5_3");
    assert!(lock.contains("test-interface_native0.5_3"), "lock missing test-interface_native0.5_3");
    assert!(lock.contains("munit_native0.5_3"), "lock missing munit_native0.5_3");

    // 2. `scpm run app@native-3 -- scpm-native` compiles, links native binary, and executes it.
    let out =
        e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@native-3", "--", "scpm-native"]).output().unwrap();
    assert!(
        out.status.success(),
        "run app@native-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello scpm-native from native");

    // 3. `scpm test app@native-3 --json` links native test binary and runs munit suites.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["--json", "test", "app@native-3"]).output().unwrap();
    assert!(
        out.status.success(),
        "test app@native-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    let passed = report["tests"]["passed"].as_u64().unwrap_or(0);
    assert_eq!(passed, 2, "expected 2 Native tests passed: {report}");
    let junit = dir.path().join(".scpm/out/app@native-3/test-reports/junit.xml");
    assert!(junit.is_file(), "missing JUnit XML at {}", junit.display());
    let junit_text = fs::read_to_string(&junit).unwrap();
    assert!(junit_text.contains("app.GreetingSuite") && junit_text.contains("app.NativeOnlySuite"), "{junit_text}");

    // 4. `scpm ci -F app@native-3` runs frozen end-to-end.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["ci", "-F", "app@native-3"]).output().unwrap();
    assert!(
        out.status.success(),
        "ci -F app@native-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 5. A module literally named `native` links and runs without colliding with Scala Native's `native/` work dir.
    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "native@native-3"]).output().unwrap();
    assert!(
        out.status.success(),
        "run native@native-3 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "named-native-ok");

    // 6. Missing clang reports a clear error.
    let out = e2e_scpm(dir.path(), daemon_dir.path())
        .env("CLANG_PATH", "/nonexistent/clang")
        .args(["link", "app@native-3"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("CLANG_PATH"), "{err}");
}

#[test]
fn scala_js_scala213_auto_compiler_plugin_compile_and_run() {
    if !e2e_prerequisites() {
        return;
    }
    if scpm::link::find_node().is_err() {
        support::skip("Node.js (`node`) is not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: '{SCALA_213}'}}\n")),
            ("modules/app/scpm.yaml", "platforms: [js]\nmainClass: app.Main\njs: {moduleKind: esmodule}\n"),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "package app\nobject Main {\n  def main(args: Array[String]): Unit = {\n    println(\"scala213-js:\" + args.mkString(\",\"))\n  }\n}\n",
            ),
        ],
    );

    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@js-2.13", "--", "a", "b"]).output().unwrap();
    assert!(
        out.status.success(),
        "run app@js-2.13 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "scala213-js:a,b");

    let lock = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock.contains(&format!("scalajs-compiler@{SCALA_213}+")), "lock missing scalajs-compiler:\n{lock}");
    let link_root = dir.path().join(".scpm/out/app@js-2.13/link");
    let has_pkg_json = !fp_dirs_with_file(&link_root, "package.json").is_empty();
    assert!(has_pkg_json, "missing package.json in isolated launch/fingerprint subdir under {}", link_root.display());
}

#[test]
fn scala_js_1_21_uses_scala_213_boot_tools_for_run_and_test() {
    if !e2e_prerequisites() {
        return;
    }
    if scpm::link::find_node().is_err() {
        support::skip("Node.js (`node`) is not on PATH");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                &format!(
                    "modules: [modules/*]\n\
                     toolchain: {{scala: '{SCALA_213}', scalaJs: '1.21.0'}}\n\
                     overrides:\n  org.scala-js:scalajs-scalalib_2.13: '2.13.17+1.21.0'\n"
                ),
            ),
            (
                "modules/app/scpm.yaml",
                "platforms: [js]\n\
                 mainClass: app.Main\n\
                 testDependencies:\n  org.scalameta::munit: '1.1.0'\n",
            ),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "package app\nobject Main {\n  def main(args: Array[String]): Unit = println(\"sjs121:\" + args.mkString(\",\"))\n}\n",
            ),
            (
                "modules/app/src/test/scala/app/MainSuite.scala",
                "package app\nclass MainSuite extends munit.FunSuite {\n  test(\"runs under sjs 1.21\") {\n    assertEquals(1 + 1, 2)\n  }\n}\n",
            ),
        ],
    );

    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["run", "app@js-2.13", "--", "ok"]).output().unwrap();
    assert!(
        out.status.success(),
        "run app@js-2.13 with scalaJs 1.21.0 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "sjs121:ok");

    let lock = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock.contains("scalajs-linker_2.13"), "expected _2.13 linker for Scala.js 1.21.0:\n{lock}");
    assert!(lock.contains("scalajs-sbt-test-adapter_2.13"), "expected _2.13 test adapter:\n{lock}");

    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["--json", "test", "app@js-2.13"]).output().unwrap();
    assert!(
        out.status.success(),
        "test app@js-2.13 with scalaJs 1.21.0 failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["tests"]["passed"].as_u64(), Some(1), "{report}");
}

#[test]
fn scala_js_link_without_main_or_exports_fails_clearly() {
    if !e2e_prerequisites() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: '{SCALA_3}'}}\n")),
            ("modules/lib/scpm.yaml", "platforms: [js]\n"),
            ("modules/lib/src/main/scala/lib/Helper.scala", "package lib\nobject Helper:\n  val x: Int = 42\n"),
        ],
    );

    let out = e2e_scpm(dir.path(), daemon_dir.path()).args(["link", "lib@js-3"]).output().unwrap();
    assert!(
        !out.status.success(),
        "expected link without mainClass or exports to fail\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no public modules"), "{stderr}");
}
