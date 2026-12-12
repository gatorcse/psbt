//! End-to-end integration tests for `workspace:test` (`test->test`), IDE/doctor/install notices,
//! and `scpm convert testkit`.

use std::fs;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

use crate::{shared_daemon, support, test_cache};

fn prerequisites() -> bool {
    use scpm_jvm::helpers::Helper;
    let has_worker = scpm_jvm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_runner = scpm_jvm::worker::helper_jar(Helper::TestRunner).is_ok();
    let has_java = scpm_jvm::worker::java().is_ok();
    if !(has_worker && has_runner && has_java) {
        support::skip(
            "needs a JDK, worker jar, and test-runner jar (run `scripts/ensure-helpers.sh` or `sbt package` in worker/)",
        );
        return false;
    }
    true
}

fn scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .envs(shared_daemon::env())
        .timeout(std::time::Duration::from_secs(300));
    if let Ok(jar) = scpm_jvm::worker::helper_jar(scpm_jvm::helpers::Helper::CompileWorker) {
        cmd.env("SCPM_WORKER_JAR", jar);
    }
    cmd
}

fn setup_workspace(root: &Path) {
    fs::write(root.join("scpm-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: '3.9.0'\n").unwrap();

    // `core`: main code, shared test helper trait, concrete CoreSuite (must NOT run when testing `app`),
    // a test resource, and munit in `testDependencies`.
    let core = root.join("modules/core");
    fs::create_dir_all(core.join("src/main/scala/example")).unwrap();
    fs::create_dir_all(core.join("src/test/scala/example")).unwrap();
    fs::create_dir_all(core.join("src/test/resources")).unwrap();
    fs::write(core.join("scpm.yaml"), "testDependencies:\n  org.scalameta::munit: 1.2.1\n").unwrap();
    fs::write(
        core.join("src/main/scala/example/Core.scala"),
        "package example\nobject Core { def greeting: String = \"hello\" }\n",
    )
    .unwrap();
    fs::write(
        core.join("src/test/scala/example/CoreTestHelper.scala"),
        "package example\ntrait CoreTestHelper {\n  def sharedToken: String = \"token-v1\"\n  def readFixture(): String = {\n    val s = getClass.getResourceAsStream(\"/fixture.txt\")\n    assert(s != null, \"fixture.txt missing on test classpath\")\n    try new String(s.readAllBytes(), \"UTF-8\").trim finally s.close()\n  }\n}\n",
    )
    .unwrap();
    fs::write(
        core.join("src/test/scala/example/CoreSuite.scala"),
        "package example\nclass CoreSuite extends munit.FunSuite with CoreTestHelper {\n  test(\"core helper\") {\n    assertEquals(Core.greeting, \"hello\")\n    assertEquals(sharedToken, \"token-v1\")\n  }\n}\n",
    )
    .unwrap();
    fs::write(core.join("src/test/resources/fixture.txt"), "from-core-test-resources\n").unwrap();

    // `app`: depends on `core: workspace:*` (main) and `core: workspace:test` (test->test),
    // extending `CoreTestHelper` without declaring `munit` directly.
    let app = root.join("modules/app");
    fs::create_dir_all(app.join("src/main/scala/example")).unwrap();
    fs::create_dir_all(app.join("src/test/scala/example")).unwrap();
    fs::write(app.join("scpm.yaml"), "dependencies:\n  core: workspace:*\ntestDependencies:\n  core: workspace:test\n")
        .unwrap();
    fs::write(
        app.join("src/main/scala/example/App.scala"),
        "package example\nobject App { def message: String = s\"app:${Core.greeting}\" }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/test/scala/example/AppSuite.scala"),
        "package example\nclass AppSuite extends munit.FunSuite with CoreTestHelper {\n  test(\"uses core test helper and test resource\") {\n    assertEquals(App.message, \"app:hello\")\n    assertEquals(sharedToken, \"token-v1\")\n    assertEquals(readFixture(), \"from-core-test-resources\")\n  }\n}\n",
    )
    .unwrap();
}

fn parse_json(bytes: &[u8], stderr: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(bytes),
            String::from_utf8_lossy(stderr)
        )
    })
}

fn task_status(doc: &Value, name: &str) -> Option<String> {
    doc["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["task"].as_str() == Some(name))
        .and_then(|t| t["status"].as_str())
        .map(str::to_string)
}

#[test]
fn workspace_test_end_to_end_test_invalidation_ides_doctor_and_convert_testkit() {
    if !prerequisites() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup_workspace(root);

    // 1. `scpm doctor --json` warns about `workspace:test` and names `scpm convert testkit core`.
    let doc_out = scpm(root).args(["--json", "doctor"]).output().unwrap();
    assert!(doc_out.status.success(), "{}", String::from_utf8_lossy(&doc_out.stderr));
    let doc_json = parse_json(&doc_out.stdout, &doc_out.stderr);
    let test_check = doc_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some("workspace.test-to-test"))
        .expect("doctor must emit workspace.test-to-test check");
    assert_eq!(test_check["status"], "warn");
    assert!(test_check["help"].as_str().unwrap_or("").contains("scpm convert testkit core"));

    // 2. `scpm install --json` locks cleanly, keeps stdout single-document JSON, and includes notice in `notes`.
    let inst_out = scpm(root).args(["--json", "install"]).output().unwrap();
    if !inst_out.status.success() {
        let stderr = String::from_utf8_lossy(&inst_out.stderr);
        if stderr.contains("download") || stderr.contains("network") || stderr.contains("429") {
            support::skip("requires cached or reachable Maven Central artifacts");
            return;
        }
        panic!("scpm install failed: {stderr}");
    }
    let inst_json = parse_json(&inst_out.stdout, &inst_out.stderr);
    let notes_text = serde_json::to_string(&inst_json["notes"]).unwrap();
    assert!(notes_text.contains("scpm convert testkit core"), "{notes_text}");

    // 3. `scpm test --json app` compiles core & core#test & app & app#test and runs ONLY AppSuite (not CoreSuite).
    let test_out = scpm(root).args(["--json", "test", "app"]).output().unwrap();
    assert!(
        test_out.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&test_out.stderr),
        String::from_utf8_lossy(&test_out.stdout)
    );
    let test_json = parse_json(&test_out.stdout, &test_out.stderr);
    assert_eq!(test_json["ok"], true);
    assert_eq!(test_json["tests"]["passed"], 1, "{test_json}");
    assert_eq!(test_json["tests"]["failed"], 0, "{test_json}");
    assert_eq!(task_status(&test_json, "app@jvm-3#test").as_deref(), Some("ok"));
    assert_eq!(task_status(&test_json, "core@jvm-3#test"), None);
    let app_junit = fs::read_to_string(root.join(".scpm/out/app@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(app_junit.contains("example.AppSuite"), "{app_junit}");
    assert!(!root.join(".scpm/out/core@jvm-3/test-reports/junit.xml").exists());

    // 4. Editing `CoreTestHelper.scala` invalidates both `core@jvm-3#test-compile` and `app@jvm-3#test-compile`.
    fs::write(
        root.join("modules/core/src/test/scala/example/CoreTestHelper.scala"),
        "package example\ntrait CoreTestHelper {\n  def sharedToken: String = \"token-v2\"\n  def readFixture(): String = {\n    val s = getClass.getResourceAsStream(\"/fixture.txt\")\n    assert(s != null, \"fixture.txt missing on test classpath\")\n    try new String(s.readAllBytes(), \"UTF-8\").trim finally s.close()\n  }\n}\n",
    )
    .unwrap();
    let comp_out = scpm(root).args(["--json", "compile", "--tests", "app"]).output().unwrap();
    assert!(comp_out.status.success(), "{}", String::from_utf8_lossy(&comp_out.stderr));
    let comp_json = parse_json(&comp_out.stdout, &comp_out.stderr);
    assert_eq!(task_status(&comp_json, "core@jvm-3#test-compile").as_deref(), Some("ok"));
    assert_eq!(task_status(&comp_json, "app@jvm-3#test-compile").as_deref(), Some("ok"));
    assert_eq!(task_status(&comp_json, "core@jvm-3#compile").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&comp_json, "app@jvm-3#compile").as_deref(), Some("upToDate"));

    // 5. IDE generators link `app@jvm-3:test` -> `core@jvm-3:test` without duplicating IDEA module entries.
    scpm(root).args(["ide", "metals-v2", "--no-sources"]).assert().success();
    let mbt: Value = serde_json::from_str(&fs::read_to_string(root.join(".metals/mbt.json")).unwrap()).unwrap();
    let app_test_deps = mbt["namespaces"]["app@jvm-3:test"]["dependsOn"].as_array().unwrap();
    assert!(
        app_test_deps.iter().any(|v| v.as_str() == Some("core@jvm-3:test")),
        "expected core@jvm-3:test in dependsOn: {app_test_deps:?}"
    );

    scpm(root).args(["ide", "idea", "--no-sources"]).assert().success();
    let app_iml = fs::read_to_string(root.join(".idea/modules/app.iml")).unwrap();
    assert_eq!(
        app_iml.matches("module-name=\"core\"").count(),
        1,
        "expected exactly one core module orderEntry in app.iml:\n{app_iml}"
    );

    // 6. `scpm convert testkit core --dry-run --json` previews without mutating disk.
    let dry_out = scpm(root).args(["--json", "convert", "testkit", "core", "--dry-run"]).output().unwrap();
    assert!(dry_out.status.success(), "{}", String::from_utf8_lossy(&dry_out.stderr));
    let dry_json = parse_json(&dry_out.stdout, &dry_out.stderr);
    assert_eq!(dry_json["dryRun"], true);
    assert_eq!(dry_json["testkitModule"], "core-testkit");
    assert!(!root.join("modules/core-testkit").exists());

    // 7. Run real `scpm convert testkit core --file src/test/resources/fixture.txt ...` OR `--all` / default + resource:
    // Verify default extraction (using --file for helper + resource cleanly keeps CoreSuite in `core`).
    let conv_out = scpm(root)
        .args([
            "--json",
            "convert",
            "testkit",
            "core",
            "--file",
            "src/test/scala/example/CoreTestHelper.scala",
            "--file",
            "src/test/resources/fixture.txt",
        ])
        .output()
        .unwrap();
    assert!(conv_out.status.success(), "{}", String::from_utf8_lossy(&conv_out.stderr));
    let conv_json = parse_json(&conv_out.stdout, &conv_out.stderr);
    assert_eq!(conv_json["testkitModule"], "core-testkit");
    assert_eq!(conv_json["rewrittenDependents"], serde_json::json!(["app"]));

    // Doctor must now have zero `workspace.test-to-test` warning.
    let doc2_out = scpm(root).args(["--json", "doctor"]).output().unwrap();
    assert!(doc2_out.status.success());
    let doc2_json = parse_json(&doc2_out.stdout, &doc2_out.stderr);
    assert!(
        !doc2_json["checks"].as_array().unwrap().iter().any(|c| c["id"].as_str() == Some("workspace.test-to-test")),
        "workspace.test-to-test should vanish after testkit extraction: {doc2_json}"
    );

    // Both `core` and `app` tests must pass after extraction!
    // (Update token check to v2 first so CoreSuite and AppSuite pass against edited helper.)
    for p in
        ["modules/core/src/test/scala/example/CoreSuite.scala", "modules/app/src/test/scala/example/AppSuite.scala"]
    {
        let content = fs::read_to_string(root.join(p)).unwrap().replace("token-v1", "token-v2");
        fs::write(root.join(p), content).unwrap();
    }
    let final_test = scpm(root).args(["--json", "test"]).output().unwrap();
    assert!(
        final_test.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&final_test.stderr),
        String::from_utf8_lossy(&final_test.stdout)
    );
    let final_json = parse_json(&final_test.stdout, &final_test.stderr);
    assert_eq!(final_json["ok"], true);
    assert_eq!(final_json["tests"]["passed"], 2, "expected both CoreSuite and AppSuite to pass: {final_json}");
    assert_eq!(final_json["tests"]["failed"], 0, "{final_json}");
    assert_eq!(task_status(&final_json, "core@jvm-3#test").as_deref(), Some("ok"));
    assert_eq!(task_status(&final_json, "app@jvm-3#test").as_deref(), Some("ok"));
}
