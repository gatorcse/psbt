//! Integration tests for declarative per-module code generators (`generators:`, issue #51).

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;

use assert_cmd::Command;
use serde_json::{Value, json};

mod shared_daemon;
mod support;

const SCALA3: &str = "3.9.0";
const SCALA213: &str = "2.13.18";

fn prerequisites() -> bool {
    use scpm::helpers::Helper;
    let has_worker = scpm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_resolver = scpm::helpers::jars(Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_worker && has_resolver && has_java) {
        support::skip(
            "needs a JDK, the worker jar and the resolver (run `sbt \"package; resolver/stage\"` in worker/)",
        );
        return false;
    }
    true
}

fn worker_jar() -> PathBuf {
    scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).expect("checked by prerequisites()")
}

fn cache_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("coursier-cache")
}

fn scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache_dir())
        .env("SCPM_WORKER_JAR", worker_jar())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .envs(shared_daemon::env())
        .timeout(Duration::from_secs(300));
    cmd
}

fn plain_scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C").arg(dir).env_remove("CI").env_remove("GITHUB_ACTIONS").timeout(Duration::from_secs(60));
    cmd
}

fn compile_json(dir: &Path, args: &[&str]) -> (bool, Value) {
    let out = scpm(dir).args(["--json", "compile"]).args(args).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!("stdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    });
    (out.status.success(), doc)
}

fn task_status(doc: &Value, task: &str) -> Option<String> {
    doc["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["task"].as_str() == Some(task))
        .and_then(|t| t["status"].as_str())
        .map(str::to_string)
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
    }
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map(|s| s.lines().count()).unwrap_or(0)
}

#[test]
fn legacy_task_pipeline_and_generated_sources_errors_point_to_generators_and_mise() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                r#"modules: [modules/*]
toolchain: {scala: 3.9.0}
tasks: {build: {run: echo hi}}
pipelines: {default: [compile]}
pipelineBase: origin/main
"#,
            ),
            (
                "modules/app/scpm.yaml",
                r#"tasks: {gen: {run: echo gen}}
generatedSources: [src_managed]
"#,
            ),
        ],
    );
    let out = plain_scpm(dir.path()).arg("ls").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "config errors exit 2");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("planned for Phase 3"), "legacy keys must not say planned for Phase 3:\n{err}");
    assert!(
        err.contains("`tasks` is not supported in scpm") && err.contains("generators:") && err.contains("mise"),
        "{err}"
    );
    assert!(err.contains("`pipelines` is not supported in scpm") && err.contains("mise"), "{err}");
    assert!(err.contains("`pipelineBase` is not supported in scpm") && err.contains("mise"), "{err}");
    assert!(err.contains("`generatedSources` is replaced by `generators:`") && err.contains(".scpm/gen/..."), "{err}");
}

#[test]
fn generator_config_merges_presets_variants_and_validates_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                r#"modules: [modules/*]
toolchain: {scala: 3.9.0}
presets:
  with-gen:
    generators:
      proto:
        inputs: ['proto/**/*.proto']
        env: {BASE: '1'}
"#,
            ),
            (
                "modules/a/scpm.yaml",
                r#"extends: [with-gen]
generators:
  proto:
    run: 'echo hi > ${outDir}/A.scala'
    env: {EXTRA: '2'}
variants:
  '3':
    generators:
      proto:
        args: ['--scala3']
"#,
            ),
        ],
    );
    let out = plain_scpm(dir.path()).args(["--json", "config", "a"]).output().unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let cfg: Value = serde_json::from_slice(&out.stdout).unwrap();
    let proto = &cfg[0]["generators"]["proto"];
    assert_eq!(proto["outDir"], ".scpm/gen/a/proto");
    assert_eq!(proto["inputs"], json!(["proto/**/*.proto"]));
    assert_eq!(proto["env"], json!({"BASE": "1", "EXTRA": "2"}));
    assert_eq!(proto["args"], json!(["--scala3"]));
    assert_eq!(proto["perVariant"], false);

    // Tool without run or mainClass is a clear config error.
    let bad = tempfile::tempdir().unwrap();
    write_files(
        bad.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\ntoolchain: {scala: 3.9.0}\n"),
            ("modules/a/scpm.yaml", "generators:\n  broken:\n    tool: 'com.example:gen:1.0.0'\n"),
        ],
    );
    let out = plain_scpm(bad.path()).arg("ls").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("has no `mainClass`") && err.contains("tool.mainClass"), "{err}");
}

#[test]
#[cfg(unix)]
fn external_run_generator_compiles_for_downstream_skips_when_unchanged_and_cleans_stale_files() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            (
                "modules/schema/scpm.yaml",
                r#"generators:
  models:
    inputs: ['schemas/**/*.txt']
    run: |
      echo run >> "${workspaceDir}/gen.log"
      mkdir -p "${outDir}/schema"
      for f in schemas/*.txt; do
        [ -f "$f" ] || continue
        name=$(basename "$f" .txt)
        val=$(cat "$f")
        printf 'package schema\nobject %s { val value = "%s" }\n' "$name" "$val" > "${outDir}/schema/${name}.scala"
      done
  res:
    kind: resources
    inputs: ['schemas/Alpha.txt']
    run: 'printf "resource-ok" > "${outDir}/generated.txt"'
"#,
            ),
            ("modules/schema/schemas/Alpha.txt", "alpha-v1"),
            ("modules/schema/schemas/Beta.txt", "beta-v1"),
            (
                "modules/app/scpm.yaml",
                r#"mainClass: app.Main
dependencies:
  schema: 'workspace:*'
"#,
            ),
            (
                "modules/app/src/main/scala/app/Main.scala",
                r#"package app
import scala.io.Source
object Main {
  def main(args: Array[String]): Unit = {
    val res = Source.fromInputStream(getClass.getResourceAsStream("/generated.txt")).mkString
    println(s"${schema.Alpha.value}:${schema.Beta.value}:$res")
  }
}
"#,
            ),
        ],
    );

    let log_file = dir.path().join("gen.log");

    // 1. First compile runs both generators and compiles schema + downstream app.
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "schema#gen:models").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "schema#gen:res").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "app@jvm-3#compile").as_deref(), Some("ok"));
    assert_eq!(line_count(&log_file), 1);

    let alpha_scala = dir.path().join(".scpm/gen/schema/models/schema/Alpha.scala");
    let beta_scala = dir.path().join(".scpm/gen/schema/models/schema/Beta.scala");
    assert!(alpha_scala.is_file());
    assert!(beta_scala.is_file());

    // Run app to prove generated sources and generated resources work at runtime.
    let run_out = scpm(dir.path()).args(["run", "app"]).output().unwrap();
    assert!(run_out.status.success(), "stderr: {}", String::from_utf8_lossy(&run_out.stderr));
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "alpha-v1:beta-v1:resource-ok");

    // 2. Fast no-op path: nothing changed -> generator NOT re-executed!
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "schema#gen:models").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&doc, "schema@jvm-3#compile").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&doc, "app@jvm-3#compile").as_deref(), Some("upToDate"));
    assert_eq!(line_count(&log_file), 1, "unchanged generator must not re-run");

    // 3. Delete Beta.txt while keeping Alpha.txt unchanged: Beta.scala must be removed,
    //    Alpha.scala must keep its mtime untouched!
    let alpha_mtime_before = fs::metadata(&alpha_scala).unwrap().modified().unwrap();
    fs::remove_file(dir.path().join("modules/schema/schemas/Beta.txt")).unwrap();
    fs::write(
        dir.path().join("modules/app/src/main/scala/app/Main.scala"),
        "package app\nobject Main { def main(args: Array[String]): Unit = println(schema.Alpha.value) }\n",
    )
    .unwrap();

    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "schema#gen:models").as_deref(), Some("ok"));
    assert_eq!(line_count(&log_file), 2);
    assert!(!beta_scala.exists(), "stale generated file must be deleted when input is removed");
    assert!(alpha_scala.is_file());
    assert_eq!(
        fs::metadata(&alpha_scala).unwrap().modified().unwrap(),
        alpha_mtime_before,
        "byte-identical generated file must preserve its mtime"
    );

    // Ensure no temp staging directories were left behind.
    let leftover_stages: Vec<_> = fs::read_dir(dir.path().join(".scpm/gen/schema"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".stage-"))
        .collect();
    assert!(leftover_stages.is_empty(), "leftover staging dirs: {leftover_stages:?}");
}

#[test]
#[cfg(unix)]
fn cache_false_always_reruns_and_depfile_invalidates_on_dynamic_inputs() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            (
                "modules/app/scpm.yaml",
                r#"generators:
  uncached:
    cache: false
    run: |
      echo hit >> "${workspaceDir}/uncached.log"
      printf 'package app\nobject Uncached { val x = 1 }\n' > "${outDir}/Uncached.scala"
  makeDep:
    inputs: ['root.txt']
    depfile: '${outDir}/make.d'
    run: |
      echo hit >> "${workspaceDir}/makedep.log"
      inc=$(cat root.txt)
      val=$(cat "$inc")
      printf 'package app\nobject MakeDep { val v = "%s" }\n' "$val" > "${outDir}/MakeDep.scala"
      printf 'MakeDep.scala: %s\n' "$inc" > "${outDir}/make.d"
  jsonDep:
    inputs: ['root.txt']
    depfile: '${outDir}/deps.json'
    run: |
      echo hit >> "${workspaceDir}/jsondep.log"
      val=$(cat dynamic/extra.txt)
      printf 'package app\nobject JsonDep { val v = "%s" }\n' "$val" > "${outDir}/JsonDep.scala"
      printf '{"inputs": ["dynamic/extra.txt"]}\n' > "${outDir}/deps.json"
"#,
            ),
            ("modules/app/root.txt", "dynamic/included.txt"),
            ("modules/app/dynamic/included.txt", "v1"),
            ("modules/app/dynamic/extra.txt", "e1"),
            (
                "modules/app/src/main/scala/app/Use.scala",
                "package app\nobject Use { val all = (Uncached.x, MakeDep.v, JsonDep.v) }\n",
            ),
        ],
    );

    let uncached_log = dir.path().join("uncached.log");
    let make_log = dir.path().join("makedep.log");
    let json_log = dir.path().join("jsondep.log");

    // First compile: all three run.
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(line_count(&uncached_log), 1);
    assert_eq!(line_count(&make_log), 1);
    assert_eq!(line_count(&json_log), 1);

    // Second compile (nothing changed):
    // - `cache: false` re-runs (2)
    // - `makeDep` and `jsonDep` skip (1)
    // - `app@jvm-3#compile` stays upToDate because `uncached` wrote identical bytes (mtime preserved)!
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "app#gen:uncached").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "app#gen:makeDep").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&doc, "app#gen:jsonDep").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&doc, "app@jvm-3#compile").as_deref(), Some("upToDate"));
    assert_eq!(line_count(&uncached_log), 2);
    assert_eq!(line_count(&make_log), 1);
    assert_eq!(line_count(&json_log), 1);

    // Modify dynamic/included.txt (NOT in `inputs:`, only in Make `.d` depfile):
    fs::write(dir.path().join("modules/app/dynamic/included.txt"), "v2").unwrap();
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "app#gen:makeDep").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "app#gen:jsonDep").as_deref(), Some("upToDate"));
    assert_eq!(line_count(&make_log), 2);
    assert_eq!(line_count(&json_log), 1);
    assert!(
        fs::read_to_string(dir.path().join(".scpm/gen/app/makeDep/MakeDep.scala")).unwrap().contains("\"v2\""),
        "makeDep output must update after depfile input changed"
    );

    // Modify dynamic/extra.txt (only in JSON manifest depfile):
    fs::write(dir.path().join("modules/app/dynamic/extra.txt"), "e2").unwrap();
    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "app#gen:makeDep").as_deref(), Some("upToDate"));
    assert_eq!(task_status(&doc, "app#gen:jsonDep").as_deref(), Some("ok"));
    assert_eq!(line_count(&make_log), 2);
    assert_eq!(line_count(&json_log), 2);
    assert!(
        fs::read_to_string(dir.path().join(".scpm/gen/app/jsonDep/JsonDep.scala")).unwrap().contains("\"e2\""),
        "jsonDep output must update after JSON manifest input changed"
    );
}

#[test]
#[cfg(unix)]
fn per_variant_and_scala_binary_version_scope_outputs_while_shared_runs_once() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let lib_yaml = format!(
        r#"scala: ['{SCALA3}', '{SCALA213}']
generators:
  shared:
    run: |
      echo hit >> "${{workspaceDir}}/shared.log"
      printf 'package lib\nobject Shared {{ val ok = true }}\n' > "${{outDir}}/Shared.scala"
  autoPerVariant:
    run: |
      printf 'package lib\nobject ScalaBin {{ val bin = "${{scalaBinaryVersion}}" }}\n' > "${{outDir}}/ScalaBin.scala"
  explicitPerVariant:
    perVariant: true
    run: |
      printf 'package lib\nobject VariantInfo {{ val id = "${{variant}}" }}\n' > "${{outDir}}/VariantInfo.scala"
"#
    );
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\n"),
            ("modules/lib/scpm.yaml", &lib_yaml),
            (
                "modules/lib/src/main/scala/lib/Check.scala",
                "package lib\nobject Check { val info = (Shared.ok, ScalaBin.bin, VariantInfo.id) }\n",
            ),
        ],
    );

    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");

    // Module-scoped generator ran exactly ONCE across both cross-built variants.
    assert_eq!(line_count(&dir.path().join("shared.log")), 1, "shared generator must run only once per module");
    assert!(dir.path().join(".scpm/gen/lib/shared/Shared.scala").is_file());

    // Auto-detected per-variant (references ${scalaBinaryVersion}) and explicit perVariant: true
    // each wrote into variant-scoped directories.
    let s3 = fs::read_to_string(dir.path().join(".scpm/gen/lib/autoPerVariant/jvm-3/ScalaBin.scala")).unwrap();
    let s213 = fs::read_to_string(dir.path().join(".scpm/gen/lib/autoPerVariant/jvm-2.13/ScalaBin.scala")).unwrap();
    assert!(s3.contains("\"3\""), "{s3}");
    assert!(s213.contains("\"2.13\""), "{s213}");

    let v3 = fs::read_to_string(dir.path().join(".scpm/gen/lib/explicitPerVariant/jvm-3/VariantInfo.scala")).unwrap();
    let v213 =
        fs::read_to_string(dir.path().join(".scpm/gen/lib/explicitPerVariant/jvm-2.13/VariantInfo.scala")).unwrap();
    assert!(v3.contains("\"lib@jvm-3\""), "{v3}");
    assert!(v213.contains("\"lib@jvm-2.13\""), "{v213}");
}

/// Builds a tiny executable JAR containing `com.example.TinyGen` using the detected JDK's `javac` and `jar`.
fn build_tiny_gen_jar(work: &Path) -> Option<Vec<u8>> {
    let java_home = scpm::worker::java_home()?;
    let bin = java_home.join("bin");
    let javac = bin.join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let jar_tool = bin.join(if cfg!(windows) { "jar.exe" } else { "jar" });
    if !javac.is_file() || !jar_tool.is_file() {
        return None;
    }
    let src_dir = work.join("tool-src/com/example");
    let cls_dir = work.join("tool-cls");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&cls_dir).unwrap();
    let src_file = src_dir.join("TinyGen.java");
    fs::write(
        &src_file,
        r#"package com.example;
import java.nio.file.*;
public class TinyGen {
    public static void main(String[] args) throws Exception {
        Path outDir = Paths.get(args[0]);
        Path inputFile = Paths.get(args[1]);
        String msg = Files.readString(inputFile).trim();
        Path pkg = outDir.resolve("toolgen");
        Files.createDirectories(pkg);
        String code = "package toolgen\nobject Generated { val message = \"" + msg + "\" }\n";
        Files.writeString(pkg.resolve("Generated.scala"), code);
        if (args.length > 2) {
            Files.writeString(Paths.get(args[2]), "run\n",
                StandardOpenOption.CREATE, StandardOpenOption.APPEND);
        }
    }
}
"#,
    )
    .unwrap();
    let st = StdCommand::new(&javac).args(["-d"]).arg(&cls_dir).arg(&src_file).status().unwrap();
    assert!(st.success(), "javac failed");
    let jar_path = work.join("tiny-gen-1.0.0.jar");
    let st =
        StdCommand::new(&jar_tool).args(["cf"]).arg(&jar_path).args(["-C"]).arg(&cls_dir).arg(".").status().unwrap();
    assert!(st.success(), "jar failed");
    Some(fs::read(&jar_path).unwrap())
}

#[test]
fn locked_tool_dependency_resolves_in_boot_and_compiles_offline_frozen() {
    if !prerequisites() {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let Some(jar_bytes) = build_tiny_gen_jar(scratch.path()) else {
        support::skip("needs javac and jar in JAVA_HOME");
        return;
    };

    let pom = br#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>tiny-gen</artifactId>
  <version>1.0.0</version>
</project>
"#;
    let metadata = br#"<?xml version="1.0" encoding="UTF-8"?>
<metadata>
  <groupId>com.example</groupId>
  <artifactId>tiny-gen</artifactId>
  <versioning>
    <latest>1.0.0</latest>
    <release>1.0.0</release>
    <versions><version>1.0.0</version></versions>
  </versioning>
</metadata>
"#;
    let server = support::Server::maven(
        HashMap::from([
            ("/maven/com/example/tiny-gen/maven-metadata.xml".into(), metadata.to_vec()),
            ("/maven/com/example/tiny-gen/1.0.0/tiny-gen-1.0.0.pom".into(), pom.to_vec()),
            ("/maven/com/example/tiny-gen/1.0.0/tiny-gen-1.0.0.jar".into(), jar_bytes),
        ]),
        None,
    );

    let dir = tempfile::tempdir().unwrap();
    let aot_dir = tempfile::tempdir().unwrap();
    let ws_yaml = format!(
        r#"modules: [modules/*]
toolchain: {{scala: {SCALA3}}}
repositories:
  - central
  - id: tools
    url: {}
    groups: [com.example]
catalog:
  com.example:tiny-gen: ^1.0.0
"#,
        server.url("/maven")
    );
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &ws_yaml),
            (
                "modules/app/scpm.yaml",
                r#"mainClass: app.Main
generators:
  tiny:
    tool:
      coord: com.example:tiny-gen
      version: catalog
      mainClass: com.example.TinyGen
      jvmOptions: ['-Xmx128m']
    args: ['${outDir}', '${moduleDir}/message.txt', '${workspaceDir}/tool.log']
    inputs: ['message.txt']
"#,
            ),
            ("modules/app/message.txt", "hello-from-locked-tool"),
            (
                "modules/app/src/main/scala/app/Main.scala",
                "package app\nobject Main { def main(args: Array[String]): Unit = println(toolgen.Generated.message) }\n",
            ),
        ],
    );

    // 1. Install locks the generator tool in `scpm-lock.yaml` under `boot:`.
    let out = scpm(dir.path()).arg("install").output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let lock_yaml = fs::read_to_string(dir.path().join("scpm-lock.yaml")).unwrap();
    assert!(lock_yaml.contains("generator-tool@com.example:tiny-gen@1.0.0:"), "boot entry missing:\n{lock_yaml}");
    assert!(lock_yaml.contains("com.example:tiny-gen:1.0.0:"), "artifact entry missing:\n{lock_yaml}");

    // 2. Compile with `--frozen` (restores offline from cache with sha256 verification and runs the locked tool!).
    let out =
        scpm(dir.path()).env("SCPM_AOT_DIR", aot_dir.path()).args(["--json", "compile", "--frozen"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(task_status(&doc, "app#gen:tiny").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "app@jvm-3#compile").as_deref(), Some("ok"));
    assert_eq!(line_count(&dir.path().join("tool.log")), 1);

    // 3. Run app to verify generated class compiled and works.
    let run = scpm(dir.path()).args(["run", "--frozen", "app"]).output().unwrap();
    assert!(run.status.success(), "stderr: {}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "hello-from-locked-tool");

    // 4. Second frozen compile skips generator cleanly without spawning the tool JVM.
    let out =
        scpm(dir.path()).env("SCPM_AOT_DIR", aot_dir.path()).args(["--json", "compile", "--frozen"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(task_status(&doc, "app#gen:tiny").as_deref(), Some("upToDate"));
    assert_eq!(line_count(&dir.path().join("tool.log")), 1);

    // 5. Modify input -> re-runs tool (exercising trained Leyden AOT cache on JDK 25+!).
    fs::write(dir.path().join("modules/app/message.txt"), "updated-via-aot").unwrap();
    let out =
        scpm(dir.path()).env("SCPM_AOT_DIR", aot_dir.path()).args(["--json", "compile", "--frozen"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(task_status(&doc, "app#gen:tiny").as_deref(), Some("ok"));
    assert_eq!(line_count(&dir.path().join("tool.log")), 2);

    let run = scpm(dir.path()).args(["run", "--frozen", "app"]).output().unwrap();
    assert!(run.status.success(), "stderr: {}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "updated-via-aot");
}

#[test]
#[cfg(unix)]
fn generated_roots_appear_in_metals_idea_and_bsp_and_bsp_compile_runs_generators() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            (
                "modules/app/scpm.yaml",
                r#"generators:
  mainGen:
    inputs: ['spec.txt']
    run: |
      val=$(cat spec.txt)
      printf 'package app\nobject GenMain { val v = "%s" }\n' "$val" > "${outDir}/GenMain.scala"
  resGen:
    kind: resources
    run: 'printf "hi" > "${outDir}/r.txt"'
  testGen:
    scope: test
    run: 'printf "package app\nobject GenTestHelper { val ok = true }\n" > "${outDir}/GenTestHelper.scala"'
"#,
            ),
            ("modules/app/spec.txt", "bsp-ok"),
            ("modules/app/src/main/scala/app/App.scala", "package app\nobject App { val msg: String = GenMain.v }\n"),
        ],
    );

    // Lock first.
    let out = scpm(dir.path()).arg("install").output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    // 1. Metals `.metals/mbt.json`
    let out = scpm(dir.path()).args(["ide", "metals", "--no-sources"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let mbt: Value = serde_json::from_str(&fs::read_to_string(dir.path().join(".metals/mbt.json")).unwrap()).unwrap();
    let main_sources = mbt["namespaces"]["app@jvm-3"]["sources"].as_array().unwrap();
    assert!(
        main_sources.iter().any(|s| s.as_str() == Some(".scpm/gen/app/mainGen")),
        "mbt.json main sources: {main_sources:?}"
    );
    let test_sources = mbt["namespaces"]["app@jvm-3:test"]["sources"].as_array().unwrap();
    assert!(
        test_sources.iter().any(|s| s.as_str() == Some(".scpm/gen/app/testGen")),
        "mbt.json test sources: {test_sources:?}"
    );

    // 2. IntelliJ `.idea/modules/app.iml`
    let out = scpm(dir.path()).args(["idea", "--no-sources"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let iml = fs::read_to_string(dir.path().join(".idea/modules/app.iml")).unwrap();
    assert!(
        iml.contains(".scpm/gen/app/mainGen\" isTestSource=\"false\" generated=\"true\""),
        "missing main generated sourceFolder:\n{iml}"
    );
    assert!(
        iml.contains(".scpm/gen/app/testGen\" isTestSource=\"true\" generated=\"true\""),
        "missing test generated sourceFolder:\n{iml}"
    );
    assert!(
        iml.contains(".scpm/gen/app/resGen\" type=\"java-resource\" generated=\"true\""),
        "missing generated resource sourceFolder:\n{iml}"
    );

    // 3. BSP `buildTarget/sources`, `buildTarget/resources`, and `buildTarget/compile` running stale generators!
    let root = dir.path().canonicalize().unwrap();
    let mut bsp = BspSession::start(&root, &[]);

    bsp.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "build/initialize",
        "params": {
            "displayName": "test", "version": "1", "bspVersion": "2.1.0",
            "rootUri": scpm::ide::file_uri(&root),
            "capabilities": {"languageIds": ["scala", "java"]}
        }
    }));
    assert!(bsp.read_reply(1, BspSession::DEFAULT_TIMEOUT)["result"].is_object());
    bsp.send(&json!({"jsonrpc": "2.0", "method": "build/initialized"}));

    bsp.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/buildTargets"}));
    let targets = bsp.read_reply(2, BspSession::DEFAULT_TIMEOUT)["result"]["targets"].as_array().unwrap().clone();
    let main_uri = targets.iter().find(|t| t["displayName"] == "app@jvm-3").expect("app@jvm-3 target")["id"]["uri"]
        .as_str()
        .unwrap()
        .to_string();
    let test_uri = targets
        .iter()
        .find(|t| t["displayName"] == "app@jvm-3:test")
        .expect("app@jvm-3:test target should exist because of testGen")["id"]["uri"]
        .as_str()
        .unwrap()
        .to_string();

    // Check `buildTarget/sources` has `generated: true` for `.scpm/gen/app/mainGen/` and `testGen/`.
    bsp.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "buildTarget/sources", "params": {"targets": [{"uri": main_uri}, {"uri": test_uri}]}}));
    let src_reply = bsp.read_reply(3, BspSession::DEFAULT_TIMEOUT);
    let items = src_reply["result"]["items"].as_array().unwrap();
    let main_srcs = items.iter().find(|i| i["target"]["uri"] == main_uri).unwrap()["sources"].as_array().unwrap();
    assert!(
        main_srcs.iter().any(
            |s| s["uri"].as_str().is_some_and(|u| u.ends_with("/.scpm/gen/app/mainGen/")) && s["generated"] == true
        ),
        "BSP main sources: {main_srcs:?}"
    );
    let test_srcs = items.iter().find(|i| i["target"]["uri"] == test_uri).unwrap()["sources"].as_array().unwrap();
    assert!(
        test_srcs.iter().any(
            |s| s["uri"].as_str().is_some_and(|u| u.ends_with("/.scpm/gen/app/testGen/")) && s["generated"] == true
        ),
        "BSP test sources: {test_srcs:?}"
    );

    // Check `buildTarget/resources` includes `.scpm/gen/app/resGen/`.
    bsp.send(&json!({"jsonrpc": "2.0", "id": 4, "method": "buildTarget/resources", "params": {"targets": [{"uri": main_uri}]}}));
    let res_reply = bsp.read_reply(4, BspSession::DEFAULT_TIMEOUT);
    let res_uris = res_reply["result"]["items"][0]["resources"].as_array().unwrap();
    assert!(
        res_uris.iter().any(|u| u.as_str().is_some_and(|s| s.ends_with("/.scpm/gen/app/resGen/"))),
        "BSP resources: {res_uris:?}"
    );

    // Call `buildTarget/compile` (without running CLI compile first!) -> must run stale generators and compile cleanly!
    bsp.send(&json!({"jsonrpc": "2.0", "id": 5, "method": "buildTarget/compile", "params": {"targets": [{"uri": main_uri}, {"uri": test_uri}]}}));
    let compile_reply = bsp.read_reply(5, BspSession::DEFAULT_TIMEOUT);
    assert_eq!(compile_reply["result"]["statusCode"], 1, "BSP compile reply: {compile_reply:#}");
    assert!(root.join(".scpm/gen/app/mainGen/GenMain.scala").is_file());
    assert!(root.join(".scpm/gen/app/testGen/GenTestHelper.scala").is_file());
    assert!(root.join(".scpm/out/app@jvm-3/classes/app/App$.class").is_file());

    bsp.shutdown(6);
}

#[test]
#[cfg(unix)]
fn upstream_inputs_invalidates_downstream_generator() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            ("modules/proto/scpm.yaml", "{}\n"),
            ("modules/proto/schemas/api.txt", "v1"),
            (
                "modules/service/scpm.yaml",
                r#"dependencies:
  proto: 'workspace:*'
generators:
  client:
    upstreamInputs: ['schemas/**/*.txt']
    run: |
      echo hit >> "${workspaceDir}/up.log"
      val=$(cat "${workspaceDir}/modules/proto/schemas/api.txt")
      printf 'package service\nobject ApiClient { val ver = "%s" }\n' "$val" > "${outDir}/ApiClient.scala"
"#,
            ),
            (
                "modules/service/src/main/scala/service/Use.scala",
                "package service\nobject Use { val v = ApiClient.ver }\n",
            ),
        ],
    );

    let log_file = dir.path().join("up.log");
    let (ok, doc) = compile_json(dir.path(), &["service"]);
    assert!(ok, "{doc:#}");
    assert_eq!(line_count(&log_file), 1);

    // Unchanged: skipped.
    let (ok, doc) = compile_json(dir.path(), &["service"]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "service#gen:client").as_deref(), Some("upToDate"));
    assert_eq!(line_count(&log_file), 1);

    // Edit upstream schema file: downstream generator invalidates and re-runs!
    fs::write(dir.path().join("modules/proto/schemas/api.txt"), "v2").unwrap();
    let (ok, doc) = compile_json(dir.path(), &["service"]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "service#gen:client").as_deref(), Some("ok"));
    assert_eq!(line_count(&log_file), 2);
    assert!(
        fs::read_to_string(dir.path().join(".scpm/gen/service/client/ApiClient.scala")).unwrap().contains("\"v2\"")
    );
}

#[test]
fn rejects_case_insensitive_generator_name_collisions() {
    // 1. Same module file.
    let same_file = tempfile::tempdir().unwrap();
    write_files(
        same_file.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\ntoolchain: {scala: 3.9.0}\n"),
            (
                "modules/app/scpm.yaml",
                r#"generators:
  Schema:
    run: 'echo a'
  schema:
    run: 'echo b'
"#,
            ),
        ],
    );
    let out = plain_scpm(same_file.path()).arg("ls").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("collides with") && err.contains("case-insensitive"), "{err}");

    // 2. Inherited from a preset + module's own generator.
    let preset_collision = tempfile::tempdir().unwrap();
    write_files(
        preset_collision.path(),
        &[
            (
                "scpm-workspace.yaml",
                r#"modules: [modules/*]
toolchain: {scala: 3.9.0}
presets:
  base:
    generators:
      Schema:
        run: 'echo from-preset'
"#,
            ),
            (
                "modules/app/scpm.yaml",
                r#"extends: [base]
generators:
  schema:
    run: 'echo from-module'
"#,
            ),
        ],
    );
    let out = plain_scpm(preset_collision.path()).arg("ls").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("collides with") && err.contains("case-insensitive"), "{err}");

    // 3. Across variant overrides of the same module.
    let variant_collision = tempfile::tempdir().unwrap();
    write_files(
        variant_collision.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\n"),
            (
                "modules/app/scpm.yaml",
                r#"scala: ['3.9.0', '2.13.18']
variants:
  '3':
    generators:
      Schema:
        run: 'echo s3'
  '2.13':
    generators:
      schema:
        run: 'echo s213'
"#,
            ),
        ],
    );
    let out = plain_scpm(variant_collision.path()).arg("ls").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("collides with") && err.contains("case-insensitive"), "{err}");
}

#[test]
#[cfg(unix)]
fn differing_variant_generator_definitions_promote_to_per_variant() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let lib_yaml = format!(
        r#"scala: ['{SCALA3}', '{SCALA213}']
generators:
  shared:
    run: |
      echo hit >> "${{workspaceDir}}/shared.log"
      printf 'package lib\nobject Shared {{ val ok = true }}\n' > "${{outDir}}/Shared.scala"
  varied:
    run: 'printf "package lib\nobject Varied {{ val tag = \"%s\" }}\n" "$1" > "${{outDir}}/Varied.scala"'
    args: ['default']
variants:
  '3':
    generators:
      varied:
        args: !replace ['scala3-only']
"#
    );
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", "modules: [modules/*]\n"),
            ("modules/lib/scpm.yaml", &lib_yaml),
            (
                "modules/lib/src/main/scala/lib/Use.scala",
                "package lib\nobject Use { val pair = (Shared.ok, Varied.tag) }\n",
            ),
        ],
    );

    // Config reports `varied` promoted to perVariant with distinct output dirs, while `shared` stays shared.
    let cfg_out = plain_scpm(dir.path()).args(["--json", "config", "lib"]).output().unwrap();
    assert!(cfg_out.status.success(), "stderr: {}", String::from_utf8_lossy(&cfg_out.stderr));
    let cfg: Value = serde_json::from_slice(&cfg_out.stdout).unwrap();
    let arr = cfg.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    for v in arr {
        assert_eq!(v["generators"]["shared"]["perVariant"], false);
        assert_eq!(v["generators"]["shared"]["outDir"], ".scpm/gen/lib/shared");
        assert_eq!(v["generators"]["varied"]["perVariant"], true);
    }

    let (ok, doc) = compile_json(dir.path(), &[]);
    assert!(ok, "{doc:#}");
    assert_eq!(line_count(&dir.path().join("shared.log")), 1, "identical generator stays deduplicated");
    let v3 = fs::read_to_string(dir.path().join(".scpm/gen/lib/varied/jvm-3/Varied.scala")).unwrap();
    let v213 = fs::read_to_string(dir.path().join(".scpm/gen/lib/varied/jvm-2.13/Varied.scala")).unwrap();
    assert!(v3.contains("\"scala3-only\""), "{v3}");
    assert!(v213.contains("\"default\""), "{v213}");
}

#[test]
fn scala_cross_generator_tool_resolves_for_jvm_on_js_and_native_variants() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                r#"modules: [modules/*]
toolchain: {scala: 3.9.0}
catalog:
  com.example::my-tool: ^1.0.0
"#,
            ),
            (
                "modules/web/scpm.yaml",
                r#"platforms: [jvm, js, native]
generators:
  gen:
    tool:
      coord: com.example::my-tool
      version: catalog
      mainClass: com.example.Gen
"#,
            ),
        ],
    );

    let ws = scpm::workspace::load(dir.path()).unwrap();
    for v in ws.variants() {
        let generator = v.generators.get("gen").expect("gen present");
        let tool = generator.tool.as_ref().expect("tool present");
        assert_eq!(tool.dependency.coord.to_string(), "com.example:my-tool_3", "variant {}", v.id);
        assert_eq!(
            scpm::install::generator_tool_boot_name(v, &tool.dependency, "1.2.3"),
            "generator-tool@com.example:my-tool_3@1.2.3",
            "variant {}",
            v.id
        );
        // Also verify un-normalized Scala-cross coordinates resolve with Platform::Jvm.
        let mut cross_dep = tool.dependency.clone();
        cross_dep.coord = scpm::coord::Coord::parse("com.example::my-tool").unwrap();
        assert_eq!(
            scpm::install::generator_tool_boot_name(v, &cross_dep, "1.2.3"),
            "generator-tool@com.example:my-tool_3@1.2.3",
            "un-normalized cross coord on variant {}",
            v.id
        );
        // Because all three platforms resolve the exact same JVM tool artifact, the generator
        // stays shared across `jvm-3`, `js-3`, and `native-3`!
        assert!(!generator.per_variant, "variant {} should share generator output", v.id);
    }
}

#[test]
#[cfg(unix)]
fn compiles_target_with_generator_on_transitive_provided_upstream() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            (
                "modules/base/scpm.yaml",
                r#"generators:
  gen:
    run: 'printf "package base\nobject GenBase { val value = 42 }\n" > "${outDir}/GenBase.scala"'
"#,
            ),
            (
                "modules/mid/scpm.yaml",
                r#"providedDependencies:
  base: 'workspace:*'
"#,
            ),
            (
                "modules/mid/src/main/scala/mid/Mid.scala",
                "package mid\nobject Mid { val n: Int = base.GenBase.value }\n",
            ),
            (
                "modules/app/scpm.yaml",
                r#"dependencies:
  mid: 'workspace:*'
"#,
            ),
            ("modules/app/src/main/scala/app/App.scala", "package app\nobject App { val n: Int = mid.Mid.n }\n"),
        ],
    );

    // Compiling only `app` must run `base`'s generator because the scheduler compiles `mid` -> `base`.
    let (ok, doc) = compile_json(dir.path(), &["app"]);
    assert!(ok, "{doc:#}");
    assert_eq!(task_status(&doc, "base#gen:gen").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "base@jvm-3#compile").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "mid@jvm-3#compile").as_deref(), Some("ok"));
    assert_eq!(task_status(&doc, "app@jvm-3#compile").as_deref(), Some("ok"));
}

#[cfg(unix)]
struct BspSession {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: std::sync::mpsc::Receiver<Value>,
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
    notifications: Vec<Value>,
}

#[cfg(unix)]
impl BspSession {
    const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

    fn start(root: &Path, extra_envs: &[(&str, &Path)]) -> Self {
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpm"));
        cmd.arg("bsp")
            .current_dir(root)
            .env("COURSIER_CACHE", cache_dir())
            .env("SCPM_WORKER_JAR", worker_jar())
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .envs(shared_daemon::env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let stderr_buf = std::sync::Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut bytes);
            if let Ok(mut guard) = stderr_buf.lock() {
                *guard = String::from_utf8_lossy(&bytes).into_owned();
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            loop {
                let mut len: Option<usize> = None;
                loop {
                    let mut line = String::new();
                    if stdout.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().ok();
                    }
                }
                let Some(n) = len else { return };
                let mut buf = vec![0u8; n];
                if stdout.read_exact(&mut buf).is_err() {
                    return;
                }
                let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { return };
                if tx.send(msg).is_err() {
                    return;
                }
            }
        });
        Self { child, stdin, rx, stderr, notifications: Vec::new() }
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn kill_and_reap(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn send(&mut self, msg: &Value) {
        let body = msg.to_string();
        let stdin = self.stdin.as_mut().expect("BSP stdin open");
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        stdin.flush().unwrap();
    }

    fn read_reply(&mut self, id: u64, timeout: Duration) -> Value {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(msg) if msg.get("id").and_then(Value::as_u64) == Some(id) && msg.get("method").is_none() => {
                    return msg;
                }
                Ok(msg) if msg.get("method").is_some() => self.notifications.push(msg),
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    self.kill_and_reap();
                    panic!("timed out after {timeout:?} waiting for BSP reply {id}\nstderr:\n{}", self.stderr_text());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.kill_and_reap();
                    panic!("unexpected BSP EOF waiting for reply {id}\nstderr:\n{}", self.stderr_text());
                }
            }
        }
    }

    fn shutdown(mut self, shutdown_id: u64) {
        self.send(&json!({"jsonrpc": "2.0", "id": shutdown_id, "method": "build/shutdown"}));
        let _ = self.read_reply(shutdown_id, Duration::from_secs(15));
        self.send(&json!({"jsonrpc": "2.0", "method": "build/exit"}));
        self.stdin.take();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let status = loop {
            match self.child.try_wait().unwrap() {
                Some(st) => break st,
                None if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                None => {
                    self.kill_and_reap();
                    panic!("BSP server did not exit in time\nstderr:\n{}", self.stderr_text());
                }
            }
        };
        assert!(status.success(), "BSP server exited with {status}\nstderr:\n{}", self.stderr_text());
    }
}

#[cfg(unix)]
impl Drop for BspSession {
    fn drop(&mut self) {
        self.stdin.take();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
#[cfg(unix)]
fn bsp_cancel_request_stops_running_generator_without_publishing() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("scpm-workspace.yaml", &format!("modules: [modules/*]\ntoolchain: {{scala: {SCALA3}}}\n")),
            (
                "modules/app/scpm.yaml",
                r#"generators:
  slow:
    run: |
      printf 'package app\nobject Partial { val x = 1 }\n' > "${outDir}/Partial.scala"
      printf 'started\n' > "${workspaceDir}/started.flag"
      sleep 30
"#,
            ),
            ("modules/app/src/main/scala/app/App.scala", "package app\nobject App\n"),
        ],
    );

    let out = scpm(dir.path()).arg("install").output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let root = dir.path().canonicalize().unwrap();
    let mut bsp = BspSession::start(&root, &[]);

    bsp.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "build/initialize",
        "params": {
            "displayName": "test", "version": "1", "bspVersion": "2.1.0",
            "rootUri": scpm::ide::file_uri(&root),
            "capabilities": {"languageIds": ["scala", "java"]}
        }
    }));
    assert!(bsp.read_reply(1, BspSession::DEFAULT_TIMEOUT)["result"].is_object());
    bsp.send(&json!({"jsonrpc": "2.0", "method": "build/initialized"}));

    bsp.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/buildTargets"}));
    let targets = bsp.read_reply(2, BspSession::DEFAULT_TIMEOUT)["result"]["targets"].as_array().unwrap().clone();
    let main_uri =
        targets.iter().find(|t| t["displayName"] == "app@jvm-3").unwrap()["id"]["uri"].as_str().unwrap().to_string();

    bsp.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "buildTarget/compile", "params": {"targets": [{"uri": main_uri}]}}));

    // Wait for `Partial.scala` to be written and `started.flag` to appear, then cancel.
    let flag = root.join("started.flag");
    let wait_start = std::time::Instant::now();
    while !flag.is_file() && wait_start.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(flag.is_file(), "generator never started\nstderr:\n{}", bsp.stderr_text());

    let cancel_started = std::time::Instant::now();
    bsp.send(&json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 3}}));
    let reply = bsp.read_reply(3, Duration::from_secs(15));
    assert_eq!(reply["error"]["code"], -32800, "expected REQUEST_CANCELLED: {reply:#}");
    assert!(
        cancel_started.elapsed() < Duration::from_secs(10),
        "cancelling generator took too long: {:?}",
        cancel_started.elapsed()
    );
    assert!(
        !root.join(".scpm/gen/app/slow/Partial.scala").exists(),
        "cancelled generator must not publish staged output"
    );

    bsp.shutdown(4);
}

#[test]
#[cfg(unix)]
fn bsp_test_runs_newly_generated_test_sources() {
    use scpm::helpers::Helper;
    if !prerequisites() || scpm::worker::helper_jar(Helper::TestRunner).is_err() {
        support::skip("needs test-runner jar in addition to compile-worker and resolver");
        return;
    }
    let test_runner_jar = scpm::worker::helper_jar(Helper::TestRunner).unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "scpm-workspace.yaml",
                &format!(
                    r#"modules: [modules/*]
toolchain: {{scala: {SCALA3}}}
"#
                ),
            ),
            (
                "modules/app/scpm.yaml",
                r#"testDependencies:
  org.scalameta::munit: 1.2.1
generators:
  genTests:
    scope: test
    run: |
      cat > "${outDir}/GenSuite.scala" <<'EOF'
      package app
      class GenSuite extends munit.FunSuite:
        test("generated test passes"):
          assertEquals(1 + 1, 2)
      EOF
"#,
            ),
            ("modules/app/src/main/scala/app/App.scala", "package app\nobject App\n"),
        ],
    );

    let out = scpm(dir.path()).arg("install").output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let root = dir.path().canonicalize().unwrap();
    let mut bsp = BspSession::start(&root, &[("SCPM_TEST_RUNNER_JAR", &test_runner_jar)]);

    bsp.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "build/initialize",
        "params": {
            "displayName": "test", "version": "1", "bspVersion": "2.1.0",
            "rootUri": scpm::ide::file_uri(&root),
            "capabilities": {"languageIds": ["scala", "java"]}
        }
    }));
    assert!(bsp.read_reply(1, BspSession::DEFAULT_TIMEOUT)["result"].is_object());
    bsp.send(&json!({"jsonrpc": "2.0", "method": "build/initialized"}));

    bsp.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/buildTargets"}));
    let targets = bsp.read_reply(2, BspSession::DEFAULT_TIMEOUT)["result"]["targets"].as_array().unwrap().clone();
    let test_uri = targets.iter().find(|t| t["displayName"] == "app@jvm-3:test").unwrap()["id"]["uri"]
        .as_str()
        .unwrap()
        .to_string();

    bsp.send(
        &json!({"jsonrpc": "2.0", "id": 3, "method": "buildTarget/test", "params": {"targets": [{"uri": test_uri}]}}),
    );
    let reply = bsp.read_reply(3, BspSession::DEFAULT_TIMEOUT);
    assert_eq!(reply["result"]["statusCode"], 1, "BSP test with generated suite failed: {reply:#}");
    assert!(root.join(".scpm/gen/app/genTests/GenSuite.scala").is_file());

    // Verify `GenSuite` actually executed and passed via both BSP `test-finish` / `test-report`
    // notifications and the JUnit XML report (not just an empty `statusCode == 1`).
    let saw_gen_suite_pass = bsp.notifications.iter().any(|n| {
        n["method"] == "build/taskFinish"
            && n["params"]["dataKind"] == "test-finish"
            && n["params"]["data"]["displayName"]
                .as_str()
                .is_some_and(|s| s.contains("GenSuite") && s.contains("generated test passes"))
            && n["params"]["data"]["status"] == 1
    });
    assert!(
        saw_gen_suite_pass,
        "expected BSP test-finish notification for passing app.GenSuite, got notifications:\n{:#?}",
        bsp.notifications
    );
    let saw_test_report = bsp.notifications.iter().any(|n| {
        n["method"] == "build/taskFinish"
            && n["params"]["dataKind"] == "test-report"
            && n["params"]["data"]["passed"] == 1
            && n["params"]["data"]["failed"] == 0
    });
    assert!(saw_test_report, "expected BSP test-report with passed == 1");
    let junit = fs::read_to_string(root.join(".scpm/out/app@jvm-3/test-reports/junit.xml"))
        .expect("JUnit XML report should be written for generated test suite");
    assert!(junit.contains("GenSuite") && junit.contains("generated test passes"), "unexpected JUnit XML:\n{junit}");

    bsp.shutdown(4);
}
