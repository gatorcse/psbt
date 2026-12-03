//! Integration and CLI tests for `scpm import sbt`.

use std::fs;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

use scpm::config::{MODULE_FILE, ModuleFile, VersionScheme, WORKSPACE_FILE, WorkspaceFile};
use scpm::graph::Graph;
use scpm::platform::Platform;
use scpm::workspace::{self, Scope};

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let mut path = root.to_path_buf();
        for seg in rel.split('/') {
            path.push(seg);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

fn scpm(dir: &Path, tmp_dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    let config = tmp_dir.join(".scpm-empty-user-config.yaml");
    if !config.exists() {
        fs::write(&config, "").unwrap();
    }
    cmd.arg("-C").arg(dir).env("SCPM_CONFIG", config);
    cmd
}

#[test]
fn single_module_scala3_project_imports_and_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("hello-sbt");
    write_files(
        &root,
        &[
            ("project/build.properties", "sbt.version=1.10.6\n"),
            (
                "build.sbt",
                r#"
name := "hello-sbt"
organization := "com.example"
version := "0.1.0"
scalaVersion := "3.3.4"
versionScheme := Some("early-semver")

Compile / mainClass := Some("com.example.Main")
fork := true
javaOptions ++= Seq("-Xmx1g", "-Dapp.mode=dev")
envVars := Map("APP_ENV" -> "test", "LOG_LEVEL" -> "debug")

scalacOptions ++= Seq("-deprecation", "-feature", "-Werror")
javacOptions ++= Seq("-parameters")

libraryDependencies ++= Seq(
  "org.typelevel" %% "cats-core" % "2.12.0",
  "com.google.guava" % "guava" % "33.4.0-jre",
  "org.scalameta" %% "munit" % "1.0.2" % Test,
)

dependencyOverrides += "org.slf4j" % "slf4j-api" % "2.0.16"
addCompilerPlugin("org.typelevel" % "kind-projector" % "0.13.3" cross CrossVersion.full)
"#,
            ),
        ],
    );

    let output =
        scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&output).expect("single valid JSON doc");
    assert_eq!(json["kind"], "single-module");
    assert_eq!(json["sbtVersion"], "1.10.6");
    assert_eq!(json["created"], serde_json::json!(["scpm.yaml"]));
    assert!(!root.join(WORKSPACE_FILE).exists());
    assert!(root.join(MODULE_FILE).is_file());

    // Generated single-module scpm.yaml must pass `workspace::load` and `Graph::build`.
    let ws = workspace::load(&root).expect("imported single-module loads cleanly");
    Graph::build(&ws).expect("graph builds cleanly");
    assert!(ws.workspace_file.is_none());
    assert_eq!(ws.modules.len(), 1);

    let m = &ws.modules[0];
    assert_eq!(m.name, "hello-sbt");
    assert_eq!(m.variants.len(), 1);
    let v = &m.variants[0];
    assert_eq!(v.id, "hello-sbt@jvm-3");
    assert_eq!(v.scala.as_ref().unwrap().full, "3.3.4");
    assert_eq!(v.organization.as_deref(), Some("com.example"));
    assert_eq!(v.version.as_deref(), Some("0.1.0"));
    assert_eq!(v.version_scheme, Some(VersionScheme::EarlySemver));
    assert_eq!(v.main_class.as_deref(), Some("com.example.Main"));
    assert_eq!(v.scalac_options, ["-deprecation", "-feature", "-Werror"]);
    assert_eq!(v.javac_options, ["-parameters"]);
    assert_eq!(v.jvm_options, ["-Xmx1g", "-Dapp.mode=dev"]);
    assert_eq!(v.env.get("APP_ENV").map(String::as_str), Some("test"));
    assert_eq!(v.env.get("LOG_LEVEL").map(String::as_str), Some("debug"));

    let has_dep =
        |coord: &str, scope: Scope| v.dependencies.iter().any(|d| d.coord.to_string() == coord && d.scope == scope);
    assert!(has_dep("org.typelevel::cats-core", Scope::Compile));
    assert!(has_dep("com.google.guava:guava", Scope::Compile));
    assert!(has_dep("org.scalameta::munit", Scope::Test));
    assert_eq!(v.compiler_plugins.len(), 1);
    assert_eq!(v.compiler_plugins[0].coord.to_string(), "org.typelevel:::kind-projector");
    assert_eq!(ws.config.overrides.get("org.slf4j:slf4j-api").map(|v| v.as_str()), Some("2.0.16"));
}

#[test]
fn multi_module_workspace_with_dependencies_scala_variants_and_resolvers_passes_load() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("acme");
    write_files(
        &root,
        &[
            ("project/build.properties", "sbt.version=1.10.7\n"),
            (
                "project/Versions.scala",
                r#"
object Versions {
  val cats = "2.12.0"
  val munit = "1.0.2"
  val logback = "1.5.12"
  val spark = "3.5.3"
}
"#,
            ),
            (
                "project/Dependencies.scala",
                r#"
import sbt._

object Dependencies {
  val catsCore = "org.typelevel" %% "cats-core" % Versions.cats
  val munit = "org.scalameta" %% "munit" % Versions.munit % Test
  val logback = "ch.qos.logback" % "logback-classic" % Versions.logback % Runtime
  val sparkSql = ("org.apache.spark" %% "spark-sql" % Versions.spark % Provided)
    .exclude("org.slf4j", "slf4j-log4j12")
    .excludeAll(ExclusionRule(organization = "log4j"))
}
"#,
            ),
            (
                "build.sbt",
                r#"
ThisBuild / organization := "com.acme"
ThisBuild / scalaVersion := "3.3.4"
ThisBuild / crossScalaVersions := Seq("2.13.16", "3.3.4")
ThisBuild / versionScheme := Some("early-semver")

resolvers ++= Resolver.sonatypeOssRepos("snapshots")
resolvers += "Acme Corp" at "https://repo.acme.example/maven2"

lazy val root = (project in file("."))
  .aggregate(core, app, javalib)
  .settings(
    name := "acme-root",
    publish / skip := true,
  )

lazy val core = (project in file("modules/core"))
  .settings(
    name := "core",
    scalacOptions ++= Seq("-deprecation", "-feature") ++ (CrossVersion.partialVersion(scalaVersion.value) match {
      case Some((2, 13)) => Seq("-Xsource:3", "-Wunused")
      case Some((3, _))  => Seq("-Wunused:all")
      case _             => Nil
    }),
    libraryDependencies ++= Seq(
      Dependencies.catsCore,
      Dependencies.sparkSql,
      Dependencies.logback,
      Dependencies.munit,
      "com.example" % "optional-lib" % "1.2.3" % Optional,
      ("com.example" % "native-helper" % "2.0.0" classifier "linux-x86_64").intransitive(),
    ),
  )

lazy val app = Project("app", file("modules/app"))
  .dependsOn(core % "compile->compile;test->test", javalib % Test)
  .settings(
    Compile / mainClass := Some("com.acme.app.Main"),
    libraryDependencies ++= Seq(
      Dependencies.catsCore,
      Dependencies.munit,
    ),
  )

lazy val javalib = project
  .in(file("modules/javalib"))
  .settings(
    autoScalaLibrary := false,
    crossPaths := false,
    libraryDependencies += "com.google.guava" % "guava" % "33.4.0-jre",
  )
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["kind"], "workspace");
    assert!(root.join(WORKSPACE_FILE).is_file());
    // Pure aggregator root must not get a root scpm.yaml.
    assert!(!root.join(MODULE_FILE).exists());
    assert!(root.join("modules/core/scpm.yaml").is_file());
    assert!(root.join("modules/app/scpm.yaml").is_file());
    assert!(root.join("modules/javalib/scpm.yaml").is_file());

    // Verify WorkspaceFile and ModuleFile deserialize cleanly.
    let ws_yaml = fs::read_to_string(root.join(WORKSPACE_FILE)).unwrap();
    let ws_file: WorkspaceFile = serde_yaml_ng::from_str(&ws_yaml).unwrap();
    assert_eq!(ws_file.modules, ["modules/*"]);
    assert_eq!(ws_file.organization.as_deref(), Some("com.acme"));
    // Shared deps (`cats-core` and `munit`) lifted into catalog.
    assert_eq!(ws_file.catalog.get("org.typelevel::cats-core").map(|v| v.as_str()), Some("2.12.0"));
    assert_eq!(ws_file.catalog.get("org.scalameta::munit").map(|v| v.as_str()), Some("1.0.2"));
    // Repositories include central + sonatype-snapshots + acme-corp.
    assert_eq!(ws_file.repositories.len(), 3);

    // Full Workspace::load + Graph::build check!
    let ws = workspace::load(&root).expect("multi-module workspace loads cleanly");
    let graph = Graph::build(&ws).expect("graph builds cleanly");

    let core = ws.module("core").expect("core module");
    let core_213 = core.variants.iter().find(|v| v.id == "core@jvm-2.13").expect("core@jvm-2.13");
    let core_3 = core.variants.iter().find(|v| v.id == "core@jvm-3").expect("core@jvm-3");
    assert_eq!(core_213.scalac_options, ["-deprecation", "-feature", "-Xsource:3", "-Wunused"]);
    assert_eq!(core_3.scalac_options, ["-deprecation", "-feature", "-Wunused:all"]);

    // Scopes, exclusions, classifier, intransitive, and Optional->Provided mapping
    let spark = core_3.dependencies.iter().find(|d| d.coord.to_string() == "org.apache.spark::spark-sql").unwrap();
    assert_eq!(spark.scope, Scope::Provided);
    assert_eq!(spark.exclude, ["org.slf4j:slf4j-log4j12", "log4j:*"]);

    let logback = core_3.dependencies.iter().find(|d| d.coord.to_string() == "ch.qos.logback:logback-classic").unwrap();
    assert_eq!(logback.scope, Scope::Runtime);

    let opt = core_3.dependencies.iter().find(|d| d.coord.to_string() == "com.example:optional-lib").unwrap();
    assert_eq!(opt.scope, Scope::Provided);

    let native_helper =
        core_3.dependencies.iter().find(|d| d.coord.to_string() == "com.example:native-helper").unwrap();
    assert_eq!(native_helper.classifier.as_deref(), Some("linux-x86_64"));
    assert!(!native_helper.transitive);

    // Java-only module
    let javalib = ws.module("javalib").expect("javalib");
    assert_eq!(javalib.variants.len(), 1);
    assert_eq!(javalib.variants[0].id, "javalib@jvm");
    assert!(javalib.variants[0].scala.is_none());

    // App dependencies on workspace modules
    let app = ws.module("app").expect("app");
    let app_3 = app.variants.iter().find(|v| v.id == "app@jvm-3").unwrap();
    assert_eq!(app_3.main_class.as_deref(), Some("com.acme.app.Main"));
    assert!(app_3.workspace_dependencies.iter().any(|d| d.module == "core" && d.scope == Scope::Compile));
    assert!(app_3.workspace_dependencies.iter().any(|d| d.module == "javalib" && d.scope == Scope::Test));
    assert!(graph.edges.iter().any(|e| e.from == "app@jvm-3" && e.to == "core@jvm-3"));

    // Warnings include Optional mapping and test->test note
    let warnings = json["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w["message"].as_str().unwrap().contains("Optional")));
    assert!(warnings.iter().any(|w| w["message"].as_str().unwrap().contains("test->test")));

    // `scpm ls` works directly on the imported workspace!
    let ls_out =
        String::from_utf8(scpm(&root, tmp.path()).args(["ls"]).assert().success().get_output().stdout.clone()).unwrap();
    assert!(ls_out.contains("core@jvm-2.13"), "{ls_out}");
    assert!(ls_out.contains("core@jvm-3"), "{ls_out}");
    assert!(ls_out.contains("javalib@jvm"), "{ls_out}");
}

#[test]
fn cross_project_and_plugins_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("xplat");
    write_files(
        &root,
        &[
            (
                "project/plugins.sbt",
                r#"
addSbtPlugin("org.scala-js" % "sbt-scalajs" % "1.16.0")
addSbtPlugin("org.scala-native" % "sbt-scala-native" % "0.5.5")
addSbtPlugin("org.portable-scala" % "sbt-scalajs-crossproject" % "1.3.2")
addSbtPlugin("org.portable-scala" % "sbt-scala-native-crossproject" % "1.3.2")
addSbtPlugin("org.scalameta" % "sbt-scalafmt" % "2.5.2")
addSbtPlugin("ch.epfl.scala" % "sbt-scalafix" % "0.13.0")
addSbtPlugin("com.eed3si9n" % "sbt-buildinfo" % "0.12.0")
addSbtPlugin("com.thesamet" % "sbt-protoc" % "1.0.7")
addSbtPlugin("com.disneystreaming.smithy4s" % "smithy4s-sbt-codegen" % "0.18.23")
"#,
            ),
            (
                "build.sbt",
                r#"
ThisBuild / scalaVersion := "3.3.4"
ThisBuild / organization := "com.xplat"

lazy val root = (project in file("."))
  .aggregate(coreJVM, coreJS, coreNative, cli)
  .settings(publish / skip := true)

lazy val core = crossProject(JVMPlatform, JSPlatform, NativePlatform)
  .crossType(CrossType.Full)
  .in(file("modules/core"))
  .settings(
    name := "core",
    libraryDependencies += "org.typelevel" %%% "cats-core" % "2.12.0",
  )
  .jvmSettings(
    libraryDependencies += "com.typesafe" % "config" % "1.4.3",
  )
  .jsSettings(
    libraryDependencies += "org.scala-js" %%% "scalajs-dom" % "2.8.0",
  )

lazy val coreJVM = core.jvm
lazy val coreJS = core.js
lazy val coreNative = core.native

lazy val cli = project
  .in(file("modules/cli"))
  .dependsOn(coreJVM)
  .settings(
    Compile / mainClass := Some("com.xplat.cli.Main"),
  )
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["kind"], "workspace");
    // Non-JVM platforms are natively supported; must not claim compilation is "planned for Phase 2".
    let warnings = json["warnings"].as_array();
    if let Some(ws_warn) = warnings {
        assert!(
            ws_warn.iter().all(|w| !w["message"].as_str().unwrap_or("").contains("planned")),
            "unexpected 'planned' warning: {ws_warn:#?}"
        );
    }

    // Verify `modules/core/scpm.yaml` deserializes cleanly into ModuleFile with platforms & source dirs!
    let core_yaml = fs::read_to_string(root.join("modules/core/scpm.yaml")).unwrap();
    let core_file: ModuleFile = serde_yaml_ng::from_str(&core_yaml).expect("core ModuleFile deserializes");
    assert_eq!(core_file.platforms, vec![Platform::Jvm, Platform::Js, Platform::Native]);
    assert!(core_file.dependencies.contains_key("org.typelevel::cats-core"));
    assert_eq!(
        core_file.sources.as_deref(),
        Some(&["shared/src/main/scala".to_string(), "shared/src/main/java".to_string()][..])
    );
    let jvm_var = core_file.variants.get("jvm").expect("jvm variant");
    assert!(jvm_var.dependencies.contains_key("com.typesafe:config"));
    assert!(jvm_var.sources.as_ref().unwrap().iter().any(|s| s == "jvm/src/main/scala"));
    let js_var = core_file.variants.get("js").expect("js variant");
    assert!(js_var.dependencies.contains_key("org.scala-js::scalajs-dom"));
    assert!(js_var.sources.as_ref().unwrap().iter().any(|s| s == "js/src/main/scala"));

    // Verify `coreJVM` alias resolved to `core: workspace:*` in `modules/cli/scpm.yaml`
    let cli_yaml = fs::read_to_string(root.join("modules/cli/scpm.yaml")).unwrap();
    let cli_file: ModuleFile = serde_yaml_ng::from_str(&cli_yaml).expect("cli ModuleFile deserializes");
    assert_eq!(cli_file.dependencies.get("core").map(|d| d.version().as_str()), Some("workspace:*"));

    // Verify plugin mappings in JSON output
    let plugins = json["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 9);
    let find_plugin =
        |name: &str| plugins.iter().find(|p| p["name"] == name).unwrap_or_else(|| panic!("{name} missing"));
    assert_eq!(find_plugin("sbt-scalajs")["status"], "mapped");
    assert_eq!(find_plugin("sbt-scala-native")["status"], "mapped");
    assert_eq!(find_plugin("sbt-scalajs-crossproject")["status"], "mapped");
    assert_eq!(find_plugin("sbt-scalafmt")["status"], "info");
    assert!(find_plugin("sbt-scalafmt")["note"].as_str().unwrap().contains("mise"));
    assert_eq!(find_plugin("sbt-scalafix")["status"], "info");
    assert_eq!(find_plugin("sbt-buildinfo")["status"], "warning");
    assert!(find_plugin("sbt-buildinfo")["note"].as_str().unwrap().contains("generators:"));
    assert_eq!(find_plugin("sbt-protoc")["status"], "warning");
    assert_eq!(find_plugin("smithy4s-sbt-codegen")["status"], "warning");
}

#[test]
fn unsupported_constructs_and_unknown_plugins_emit_structured_warnings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("custom-sbt");
    write_files(
        &root,
        &[
            (
                "project/plugins.sbt",
                r#"
addSbtPlugin("org.typelevel" % "sbt-typelevel" % "0.7.4")
addSbtPlugin("io.github.davidgregory084" % "sbt-tpolecat" % "0.4.4")
addSbtPlugin("com.eed3si9n" % "sbt-assembly" % "2.2.0")
addSbtPlugin("com.github.sbt" % "sbt-native-packager" % "1.10.4")
addSbtPlugin("com.acme.internal" % "sbt-secret-plugin" % "0.9.0")
"#,
            ),
            (
                "build.sbt",
                r#"
scalaVersion := "3.3.4"

val customTask = taskKey[Unit]("Run something custom")
val customSetting = settingKey[String]("Custom value")

customTask := Def.task {
  println("hello")
}.value

val dynTask = Def.taskDyn {
  Def.task(())
}

Compile / sourceGenerators += Def.task {
  Seq.empty[File]
}.taskValue

inConfig(Test)(Seq(fork := true))
addCommandAlias("validate", ";scalafmtCheckAll;test")
"#,
            ),
        ],
    );

    // JSON mode: single clean JSON document with structured warnings including file & line
    let json_bytes = scpm(&root, tmp.path())
        .args(["--json", "import", "sbt", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: Value = serde_json::from_slice(&json_bytes).expect("single JSON doc on stdout");
    let warnings = json["warnings"].as_array().unwrap();

    let has_warning = |needle: &str, expected_file: &str| {
        warnings.iter().any(|w| {
            w["message"].as_str().is_some_and(|m| m.contains(needle))
                && w["file"].as_str() == Some(expected_file)
                && w["line"].as_u64().is_some()
        })
    };

    assert!(has_warning("sbt-typelevel", "project/plugins.sbt"), "{warnings:#?}");
    assert!(has_warning("sbt-tpolecat", "project/plugins.sbt"), "{warnings:#?}");
    assert!(has_warning("sbt-assembly", "project/plugins.sbt"), "{warnings:#?}");
    assert!(has_warning("sbt-native-packager", "project/plugins.sbt"), "{warnings:#?}");
    assert!(has_warning("sbt-secret-plugin", "project/plugins.sbt"), "{warnings:#?}");
    assert!(has_warning("taskKey", "build.sbt"), "{warnings:#?}");
    assert!(has_warning("settingKey", "build.sbt"), "{warnings:#?}");
    assert!(has_warning("Def.task", "build.sbt"), "{warnings:#?}");
    assert!(has_warning("Def.taskDyn", "build.sbt"), "{warnings:#?}");
    assert!(has_warning("inConfig", "build.sbt"), "{warnings:#?}");
    assert!(has_warning("addCommandAlias", "build.sbt"), "{warnings:#?}");

    // Text mode: prints `file:line:` warnings cleanly
    let text_bytes =
        scpm(&root, tmp.path()).args(["import", "sbt", "--dry-run"]).assert().success().get_output().stdout.clone();
    let text = String::from_utf8(text_bytes).unwrap();
    assert!(text.contains("build.sbt:"), "{text}");
    assert!(text.contains("project/plugins.sbt:"), "{text}");
    assert!(text.contains("sbt-secret-plugin"), "{text}");
    assert!(text.contains("Dry run complete"), "{text}");
}

#[test]
fn dry_run_overwrite_protection_force_and_output_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("demo");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
name := "demo"
scalaVersion := "3.3.4"
libraryDependencies += "org.typelevel" %% "cats-core" % "2.12.0"
"#,
        )],
    );

    // 1. --dry-run does not create scpm.yaml
    let dry = String::from_utf8(
        scpm(&root, tmp.path()).args(["import", "sbt", "--dry-run"]).assert().success().get_output().stdout.clone(),
    )
    .unwrap();
    assert!(dry.contains("--- scpm.yaml ---"), "{dry}");
    assert!(dry.contains("org.typelevel::cats-core: 2.12.0"), "{dry}");
    assert!(!root.join(MODULE_FILE).exists());

    // 2. --output writes into a separate directory without modifying source
    let out_dir = tmp.path().join("exported");
    scpm(tmp.path(), tmp.path()).args(["import", "sbt", "demo", "--output", "exported"]).assert().success();
    assert!(!root.join(MODULE_FILE).exists());
    assert!(out_dir.join(MODULE_FILE).is_file());
    workspace::load(&out_dir).expect("exported output loads cleanly");

    // 3. Normal import writes scpm.yaml
    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    assert!(root.join(MODULE_FILE).is_file());

    // 4. Re-running without --force refuses to overwrite (exit code 2) and keeps existing content
    fs::write(root.join(MODULE_FILE), "# sentinel\nscala: 3.3.4\n").unwrap();
    let err_out =
        scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
    let err_json: Value = serde_json::from_slice(&err_out).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"]["kind"], "usage");
    assert!(err_json["error"]["message"].as_str().unwrap().contains("--force"));
    assert_eq!(fs::read_to_string(root.join(MODULE_FILE)).unwrap(), "# sentinel\nscala: 3.3.4\n");

    // 5. Re-running with --force overwrites cleanly
    let force_out = scpm(&root, tmp.path())
        .args(["--json", "import", "sbt", "--force"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let force_json: Value = serde_json::from_slice(&force_out).unwrap();
    assert_eq!(force_json["files"][0]["action"], "overwrite");
    let content = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
    assert!(content.contains("org.typelevel::cats-core: 2.12.0"), "{content}");
    workspace::load(&root).expect("overwritten manifest loads cleanly");

    // 6. Missing build.sbt fails cleanly with exit code 2
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let missing_out =
        scpm(&empty, tmp.path()).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
    let missing_json: Value = serde_json::from_slice(&missing_out).unwrap();
    assert_eq!(missing_json["error"]["kind"], "usage");
}

#[test]
fn non_matching_partial_version_branches_are_filtered_so_workspace_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scala3-only");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion in ThisBuild := "3.3.4"
scalacOptions ++= {
  if (scalaBinaryVersion.value == "3") Seq("-Wunused:all")
  else Seq("-Xlint")
}
"#,
        )],
    );

    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    let ws = workspace::load(&root).expect("loads without unmatched variant selector error");
    assert_eq!(ws.modules[0].variants[0].scalac_options, ["-Wunused:all"]);
}

#[test]
fn match_wildcard_and_else_if_chains_apply_only_to_unmatched_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cond-chains");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
crossScalaVersions := Seq("2.12.20", "2.13.16", "3.3.4")

scalacOptions ++= (CrossVersion.partialVersion(scalaVersion.value) match {
  case Some((3, _)) => Seq("-from-match-3")
  case _            => Seq("-from-match-fallback")
})

scalacOptions ++= {
  if (scalaBinaryVersion.value == "3") Seq("-from-if-3")
  else if (scalaBinaryVersion.value == "2.13") Seq("-from-if-213")
  else Seq("-from-if-else-212")
}
"#,
        )],
    );

    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    let ws = workspace::load(&root).expect("workspace loads cleanly");
    let m = &ws.modules[0];
    let opts = |id: &str| m.variants.iter().find(|v| v.id == id).unwrap().scalac_options.clone();

    assert_eq!(opts("cond-chains@jvm-3"), ["-from-match-3", "-from-if-3"]);
    assert_eq!(opts("cond-chains@jvm-2.13"), ["-from-match-fallback", "-from-if-213"]);
    assert_eq!(opts("cond-chains@jvm-2.12"), ["-from-match-fallback", "-from-if-else-212"]);
}

#[test]
fn test_scoped_scalac_options_warn_and_leave_module_options_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("test-scalac");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
scalacOptions ++= Seq("-deprecation", "-Werror")
Test / scalacOptions := Seq("-Wconf:any:s")
Test / scalacOptions ++= Seq("-unchecked")
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("Test / scalacOptions"))),
        "{warnings:#?}"
    );
    let ws = workspace::load(&root).unwrap();
    assert_eq!(ws.modules[0].variants[0].scalac_options, ["-deprecation", "-Werror"]);
}

#[test]
fn library_dependencies_assign_replaces_scope_and_minus_removes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("dep-ops");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
libraryDependencies ++= Seq(
  "io.circe" %% "circe-core" % "0.14.10",
  "org.typelevel" %% "cats-core" % "2.12.0",
  "com.google.guava" % "guava" % "33.4.0-jre",
  "org.scalameta" %% "munit" % "1.0.2" % Test,
)
// Replace Test scope only: unrelated compile dep (circe-core) must survive, munit must be replaced by scalatest.
Test / libraryDependencies := Seq(
  "org.scalatest" %% "scalatest" % "3.2.19" % Test,
)
// Remove guava via -= and cats-core via --=.
libraryDependencies -= "com.google.guava" % "guava" % "33.4.0-jre"
libraryDependencies --= Seq("org.typelevel" %% "cats-core" % "2.12.0")
// Add fresh compile dep via +=.
libraryDependencies += "dev.zio" %% "zio" % "2.1.14"
// Unresolvable removal warns instead of appending.
libraryDependencies -= unknownDep
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("libraryDependencies -="))),
        "{warnings:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let v = &ws.modules[0].variants[0];
    let deps: Vec<(String, Scope)> = v.dependencies.iter().map(|d| (d.coord.to_string(), d.scope)).collect();
    assert!(deps.contains(&("io.circe::circe-core".to_string(), Scope::Compile)), "{deps:#?}");
    assert!(deps.contains(&("dev.zio::zio".to_string(), Scope::Compile)), "{deps:#?}");
    assert!(deps.contains(&("org.scalatest::scalatest".to_string(), Scope::Test)), "{deps:#?}");
    assert!(!deps.iter().any(|(c, _)| c.contains("guava")), "{deps:#?}");
    assert!(!deps.iter().any(|(c, _)| c.contains("cats-core")), "{deps:#?}");
    assert!(!deps.iter().any(|(c, _)| c.contains("munit")), "{deps:#?}");
}

#[test]
fn library_dependencies_unscoped_assign_replaces_prior_deps() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("dep-replace-all");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
libraryDependencies += "org.typelevel" %% "cats-core" % "2.12.0"
libraryDependencies += "org.scalameta" %% "munit" % "1.0.2" % Test
libraryDependencies := Seq(
  "dev.zio" %% "zio" % "2.1.14",
)
"#,
        )],
    );

    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    let ws = workspace::load(&root).unwrap();
    let deps: Vec<String> = ws.modules[0].variants[0].dependencies.iter().map(|d| d.coord.to_string()).collect();
    assert_eq!(deps, vec!["dev.zio::zio"]);
}

#[test]
fn double_percent_on_non_jvm_warns_while_triple_percent_and_jvm_settings_succeed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("xplat-cross");
    write_files(
        &root,
        &[
            (
                "project/plugins.sbt",
                r#"
addSbtPlugin("org.scala-js" % "sbt-scalajs" % "1.16.0")
addSbtPlugin("org.portable-scala" % "sbt-scalajs-crossproject" % "1.3.2")
"#,
            ),
            (
                "build.sbt",
                r#"
ThisBuild / scalaVersion := "3.3.4"

lazy val web = (project in file("web"))
  .enablePlugins(ScalaJSPlugin)
  .settings(
    libraryDependencies += "org.scala-js" %%% "scalajs-dom" % "2.8.0",
    libraryDependencies += "org.typelevel" %% "cats-core" % "2.12.0",
  )

lazy val shared = crossProject(JVMPlatform, JSPlatform)
  .in(file("shared"))
  .settings(
    libraryDependencies += "org.typelevel" %%% "cats-kernel" % "2.12.0",
    libraryDependencies += "org.example" %% "jvm-only-oops" % "1.0.0",
  )
  .jvmSettings(
    libraryDependencies += "org.typelevel" %% "cats-effect" % "3.5.7",
  )
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("cats-core") && m.contains("%%"))),
        "{warnings:#?}"
    );
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("jvm-only-oops") && m.contains("%%"))),
        "{warnings:#?}"
    );
    assert!(
        warnings.iter().all(|w| !w["message"].as_str().unwrap_or("").contains("cats-effect")),
        "jvmSettings %% should not warn: {warnings:#?}"
    );

    let web_yaml = fs::read_to_string(root.join("web/scpm.yaml")).unwrap();
    assert!(web_yaml.contains("org.scala-js::scalajs-dom"), "{web_yaml}");
    assert!(!web_yaml.contains("cats-core"), "%% dep must not become platform-suffixed on JS: {web_yaml}");

    let shared_yaml = fs::read_to_string(root.join("shared/scpm.yaml")).unwrap();
    assert!(shared_yaml.contains("org.typelevel::cats-kernel"), "{shared_yaml}");
    assert!(shared_yaml.contains("org.typelevel::cats-effect"), "{shared_yaml}");
    assert!(shared_yaml.contains("org.example::jvm-only-oops"), "{shared_yaml}");

    let ws = workspace::load(&root).unwrap();
    let shared = ws.module("shared").unwrap();
    let jvm_v = shared.variants.iter().find(|v| v.id == "shared@jvm-3").unwrap();
    let js_v = shared.variants.iter().find(|v| v.id == "shared@js-3").unwrap();
    assert!(jvm_v.dependencies.iter().any(|d| d.coord.to_string() == "org.example::jvm-only-oops"));
    assert!(!js_v.dependencies.iter().any(|d| d.coord.to_string() == "org.example::jvm-only-oops"));
}

#[test]
fn build_local_val_beats_object_member_and_ambiguous_object_members_warn() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("sym-scope");
    write_files(
        &root,
        &[
            (
                "project/Versions.scala",
                r#"
object Versions {
  val chosen = "2.13.16"
  val ambig = "1.0.0"
}
object OtherVersions {
  val ambig = "2.0.0"
}
"#,
            ),
            (
                "build.sbt",
                r#"
val chosen = "3.3.4"
scalaVersion := chosen
libraryDependencies += "org.example" % "qualified-ok" % Versions.chosen
libraryDependencies += "org.example" % "ambig-lib" % ambig
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["kind"] == "ambiguous-symbol"
            && w["message"].as_str().is_some_and(|m| m.contains("ambig")
                && m.contains("Versions.ambig")
                && m.contains("OtherVersions.ambig"))),
        "{warnings:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let v = &ws.modules[0].variants[0];
    // Build-local `val chosen = "3.3.4"` wins over `Versions.chosen = "2.13.16"`.
    assert_eq!(v.scala.as_ref().unwrap().full, "3.3.4");
    // Explicit qualified `Versions.chosen` still resolves to "2.13.16".
    let q = v.dependencies.iter().find(|d| d.coord.to_string() == "org.example:qualified-ok").unwrap();
    assert_eq!(q.version.to_string(), "2.13.16");
    // Ambiguous `ambig` must NOT silently pick one of the versions.
    assert!(!v.dependencies.iter().any(|d| d.coord.to_string() == "org.example:ambig-lib"));
}

#[test]
fn auto_scala_library_false_requires_positive_evidence_and_respects_scala_sources_or_library() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("auto-scala");
    write_files(
        &root,
        &[
            (
                "build.sbt",
                r#"
ThisBuild / scalaVersion := "3.3.4"

lazy val withScalaSrc = (project in file("with-scala-src")).settings(
  autoScalaLibrary := false,
  crossPaths := false,
)

lazy val withExplicitLib = (project in file("with-explicit-lib")).settings(
  autoScalaLibrary := false,
  crossPaths := false,
  libraryDependencies += "org.scala-lang" % "scala-library" % "2.13.16",
)

lazy val bareAutoFalse = (project in file("bare-auto-false")).settings(
  autoScalaLibrary := false,
)

lazy val javaWithSources = (project in file("java-with-sources")).settings(
  autoScalaLibrary := false,
)

lazy val javaWithCrossPaths = (project in file("java-with-cross-paths")).settings(
  autoScalaLibrary := false,
  crossPaths := false,
)
"#,
            ),
            ("with-scala-src/src/main/scala/App.scala", "object App\n"),
            ("java-with-sources/src/main/java/Lib.java", "public class Lib {}\n"),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let ws = workspace::load(&root).unwrap();

    // Modules with Scala sources, explicit scala-library, or no positive Java-only evidence keep Scala enabled.
    assert!(ws.module("with-scala-src").unwrap().variants[0].scala.is_some());
    assert!(ws.module("with-explicit-lib").unwrap().variants[0].scala.is_some());
    assert!(ws.module("bare-auto-false").unwrap().variants[0].scala.is_some());

    // Modules with positive Java-only evidence (Java sources or `crossPaths := false`, no Scala evidence) emit `scala: none`.
    assert!(ws.module("java-with-sources").unwrap().variants[0].scala.is_none());
    assert!(ws.module("java-with-cross-paths").unwrap().variants[0].scala.is_none());

    let warnings = json["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("with-scala-src"))));
    assert!(warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("with-explicit-lib"))));
    assert!(warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("bare-auto-false"))));
}

#[test]
fn custom_resolver_named_central_is_retained_with_distinct_id() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("custom-central");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
resolvers += "Central" at "https://corp.example/maven2"
"#,
        )],
    );

    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    let yaml = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
    assert!(yaml.contains("- central\n"), "{yaml}");
    assert!(yaml.contains("id: central-2\n"), "{yaml}");
    assert!(yaml.contains("url: https://corp.example/maven2\n"), "{yaml}");
    let ws = workspace::load(&root).unwrap();
    assert_eq!(ws.config.repositories.len(), 2);
}

#[test]
fn per_variant_version_conflict_tracking_does_not_leak_across_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("variant-versions");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
scalaVersion := "3.3.4"
crossScalaVersions := Seq("2.13.16", "3.3.4")

libraryDependencies ++= (CrossVersion.partialVersion(scalaVersion.value) match {
  case Some((2, 13)) => Seq("org.example" %% "lib" % "1.0.0")
  case Some((3, _))  => Seq("org.example" %% "lib" % "2.0.0")
  case _             => Nil
})
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        json.get("warnings")
            .and_then(Value::as_array)
            .is_none_or(|ws_w| ws_w.iter().all(|w| !w["message"].as_str().unwrap_or("").contains("conflicting"))),
        "should not emit false cross-variant conflict warning: {json:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let m = &ws.modules[0];
    let v213 = m.variants.iter().find(|v| v.id == "variant-versions@jvm-2.13").unwrap();
    let v3 = m.variants.iter().find(|v| v.id == "variant-versions@jvm-3").unwrap();
    assert_eq!(v213.dependencies[0].version.to_string(), "1.0.0");
    assert_eq!(v3.dependencies[0].version.to_string(), "2.0.0");
}

#[test]
fn catalog_ordering_is_deterministic_across_imports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("det-catalog");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
ThisBuild / scalaVersion := "3.3.4"
lazy val a = (project in file("a")).settings(
  libraryDependencies ++= Seq(
    "org.zeta" %% "z-lib" % "1.0.0",
    "com.alpha" % "a-lib" % "2.0.0",
    "dev.mid" %% "m-lib" % "3.0.0",
  ),
)
lazy val b = (project in file("b")).settings(
  libraryDependencies ++= Seq(
    "dev.mid" %% "m-lib" % "3.0.0",
    "org.zeta" %% "z-lib" % "1.0.0",
    "com.alpha" % "a-lib" % "2.0.0",
  ),
)
"#,
        )],
    );

    let out1 = tmp.path().join("out1");
    let out2 = tmp.path().join("out2");
    scpm(tmp.path(), tmp.path()).args(["import", "sbt", "det-catalog", "--output", "out1"]).assert().success();
    scpm(tmp.path(), tmp.path()).args(["import", "sbt", "det-catalog", "--output", "out2"]).assert().success();
    let ws1 = fs::read_to_string(out1.join(WORKSPACE_FILE)).unwrap();
    let ws2 = fs::read_to_string(out2.join(WORKSPACE_FILE)).unwrap();
    assert_eq!(ws1, ws2);
    let idx_a = ws1.find("com.alpha:a-lib").unwrap();
    let idx_m = ws1.find("dev.mid::m-lib").unwrap();
    let idx_z = ws1.find("org.zeta::z-lib").unwrap();
    assert!(idx_a < idx_m && idx_m < idx_z, "catalog not sorted deterministically:\n{ws1}");
}

#[test]
fn rejects_escaping_module_paths_and_symlink_redirection() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Parent traversal `..`
    let root_traversal = tmp.path().join("traversal");
    write_files(
        &root_traversal,
        &[(
            "build.sbt",
            r#"
ThisBuild / scalaVersion := "3.3.4"
lazy val evil = project in file("../escaped")
"#,
        )],
    );
    let err_out = scpm(&root_traversal, tmp.path())
        .args(["--json", "import", "sbt"])
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let err_json: Value = serde_json::from_slice(&err_out).unwrap();
    assert_eq!(err_json["error"]["kind"], "usage");
    assert!(!tmp.path().join("escaped/scpm.yaml").exists());

    // 2. Absolute path
    let root_abs = tmp.path().join("abs-path");
    let outside = tmp.path().join("outside-abs");
    fs::create_dir_all(&outside).unwrap();
    write_files(
        &root_abs,
        &[(
            "build.sbt",
            &format!(
                "ThisBuild / scalaVersion := \"3.3.4\"\nlazy val evil = project in file(\"{}\")\n",
                outside.display().to_string().replace('\\', "/")
            ),
        )],
    );
    let err_out =
        scpm(&root_abs, tmp.path()).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
    let err_json: Value = serde_json::from_slice(&err_out).unwrap();
    assert_eq!(err_json["error"]["kind"], "usage");
    assert!(!outside.join(MODULE_FILE).exists());

    // 3. Symlink redirection outside output root (Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let root_sym = tmp.path().join("sym-escape");
        let outside_sym = tmp.path().join("outside-sym");
        fs::create_dir_all(&outside_sym).unwrap();
        write_files(
            &root_sym,
            &[(
                "build.sbt",
                r#"
ThisBuild / scalaVersion := "3.3.4"
lazy val sub = project in file("modules/sub")
"#,
            )],
        );
        fs::create_dir_all(root_sym.join("modules")).unwrap();
        symlink(&outside_sym, root_sym.join("modules/sub")).unwrap();

        let err_out =
            scpm(&root_sym, tmp.path()).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
        let err_json: Value = serde_json::from_slice(&err_out).unwrap();
        assert_eq!(err_json["error"]["kind"], "usage");
        assert!(!outside_sym.join(MODULE_FILE).exists());
    }
}

#[test]
fn repeated_settings_ref_expands_again_while_cycles_terminate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("settings-reexpand");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
val baseDeps = Seq(
  libraryDependencies += "org.example" %% "reapplied" % "1.0.0",
)
val cycA = Seq(cycB)
val cycB = Seq(cycA)

lazy val app = (project in file("app")).settings(
  scalaVersion := "3.3.4",
  baseDeps,
  libraryDependencies := Nil,
  baseDeps,
  cycA,
)
"#,
        )],
    );

    scpm(&root, tmp.path()).args(["import", "sbt"]).assert().success();
    let ws = workspace::load(&root).unwrap();
    let app = ws.module("app").unwrap();
    let deps: Vec<String> = app.variants[0].dependencies.iter().map(|d| d.coord.to_string()).collect();
    assert_eq!(deps, vec!["org.example::reapplied"]);
}

#[test]
fn dep_removal_matches_full_module_id_and_differs_between_minus_and_minus_minus() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("dep-removal-exact");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
ThisBuild / scalaVersion := "3.3.4"

lazy val exact = (project in file("exact")).settings(
  libraryDependencies ++= Seq(
    "org.example" %% "ver-lib" % "1.0.0",
    ("org.example" % "clf-lib" % "1.0.0").classifier("linux"),
    ("org.example" % "exc-lib" % "1.0.0").exclude("org.slf4j", "slf4j-api"),
    ("org.example" % "intrans-lib" % "1.0.0").intransitive(),
  ),
  // Mismatched version/classifier/exclusions/intransitive must NOT remove existing deps:
  libraryDependencies -= "org.example" %% "ver-lib" % "2.0.0",
  libraryDependencies -= "org.example" % "clf-lib" % "1.0.0",
  libraryDependencies -= "org.example" % "exc-lib" % "1.0.0",
  libraryDependencies -= "org.example" % "intrans-lib" % "1.0.0",
  // Exact match DOES remove:
  libraryDependencies -= ("org.example" % "clf-lib" % "1.0.0").classifier("linux"),
)

lazy val dupDiff = (project in file("dup-diff")).settings(
  libraryDependencies += "org.example" %% "dup-one" % "1.0.0",
  libraryDependencies += "org.example" %% "dup-one" % "1.0.0",
  libraryDependencies += "org.example" %% "dup-all" % "1.0.0",
  libraryDependencies += "org.example" %% "dup-all" % "1.0.0",
  // `--=` removes at most ONE matching occurrence per operand (one `dup-one` survives).
  libraryDependencies --= Seq("org.example" %% "dup-one" % "1.0.0"),
  // `-=` removes ALL matching occurrences (`dup-all` is completely gone).
  libraryDependencies -= "org.example" %% "dup-all" % "1.0.0",
)
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| m.contains("ver-lib"))),
        "mismatched version removal should warn: {warnings:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let exact_deps: Vec<String> =
        ws.module("exact").unwrap().variants[0].dependencies.iter().map(|d| d.coord.to_string()).collect();
    assert!(exact_deps.contains(&"org.example::ver-lib".to_string()), "{exact_deps:#?}");
    assert!(!exact_deps.contains(&"org.example:clf-lib".to_string()), "{exact_deps:#?}");
    assert!(exact_deps.contains(&"org.example:exc-lib".to_string()), "{exact_deps:#?}");
    assert!(exact_deps.contains(&"org.example:intrans-lib".to_string()), "{exact_deps:#?}");

    let dup_deps: Vec<String> =
        ws.module("dup-diff").unwrap().variants[0].dependencies.iter().map(|d| d.coord.to_string()).collect();
    assert!(dup_deps.contains(&"org.example::dup-one".to_string()), "one copy should remain: {dup_deps:#?}");
    assert!(!dup_deps.contains(&"org.example::dup-all".to_string()), "all copies should be removed: {dup_deps:#?}");
}

#[test]
fn platform_scoped_library_dependencies_replace_clears_platform_deps_and_warns_on_shared() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plat-clear");
    write_files(
        &root,
        &[
            (
                "project/plugins.sbt",
                r#"
addSbtPlugin("org.scala-js" % "sbt-scalajs" % "1.16.0")
addSbtPlugin("org.portable-scala" % "sbt-scalajs-crossproject" % "1.3.2")
"#,
            ),
            (
                "build.sbt",
                r#"
ThisBuild / scalaVersion := "3.3.4"

lazy val shared = crossProject(JVMPlatform, JSPlatform)
  .in(file("shared"))
  .settings(
    libraryDependencies += "org.typelevel" %%% "cats-core" % "2.12.0",
  )
  .jvmSettings(
    libraryDependencies += "org.example" %% "jvm-old" % "1.0.0",
  )
  .jvmSettings(
    libraryDependencies := Seq("org.example" %% "jvm-new" % "2.0.0"),
  )
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["message"].as_str().is_some_and(|m| {
            m.contains("jvm") && m.contains("org.typelevel::cats-core") && m.contains("cannot drop shared")
        })),
        "expected warning for shared dep on jvmSettings := : {warnings:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let shared = ws.module("shared").unwrap();
    let jvm_v = shared.variants.iter().find(|v| v.id == "shared@jvm-3").unwrap();
    let jvm_coords: Vec<String> = jvm_v.dependencies.iter().map(|d| d.coord.to_string()).collect();
    assert!(!jvm_coords.contains(&"org.example::jvm-old".to_string()), "{jvm_coords:#?}");
    assert!(jvm_coords.contains(&"org.example::jvm-new".to_string()), "{jvm_coords:#?}");
}

#[test]
fn scala_version_guards_and_subseries_conditions_evaluate_precisely_or_warn() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cond-precise");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
ThisBuild / crossScalaVersions := Seq("2.12.20", "2.13.16", "3.3.4")
ThisBuild / scalaVersion := "3.3.4"

lazy val good = (project in file("good")).settings(
  scalacOptions ++= (CrossVersion.partialVersion(scalaVersion.value) match {
    case Some((2, n)) if n >= 13 => Seq("-Xsource:3")
    case Some((2, n)) if 12 >= n => Seq("-Xlint:unused")
    case _                       => Nil
  }),
  // Sub-series check on configured 3.3.4 must evaluate to false for 3.5, NOT emit under all of 3!
  scalacOptions ++= (if (scalaVersion.value.startsWith("3.5")) Seq("-Wwrong-for-33") else Seq("-Wright-for-33")),
)

lazy val s35 = (project in file("s35")).settings(
  scalaVersion := "3.5.2",
  scalacOptions ++= (if (scalaVersion.value.startsWith("3.5")) Seq("-Wfor-35") else Nil),
)

lazy val unreduced = (project in file("unreduced")).settings(
  scalacOptions ++= (CrossVersion.partialVersion(scalaVersion.value) match {
    case Some((2, n)) if unrelatedVar >= 13 => Seq("-Xbad-guard")
    case _                                  => Nil
  }),
  // Non-scalaVersion key must not match as scalaVersion
  scalacOptions ++= (if (scalaJSVersion.startsWith("1")) Seq("-Xbad-js") else Nil),
  // Unsupported comparison operator on scalaVersion must warn
  scalacOptions ++= (if (scalaVersion.value >= "3.5") Seq("-Xbad-cmp") else Nil),
)

lazy val splitSeries = (project in file("split-series")).settings(
  crossScalaVersions := Seq("3.5.2", "3.9.0"),
  scalaVersion := "3.5.2",
  // Varies within Scala 3 (true for 3.5.2, false for 3.9.0) -> must warn rather than emit broad `3` selector!
  scalacOptions ++= (if (scalaVersion.value.startsWith("3.5")) Seq("-Wambig-35") else Nil),
)
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings.len() >= 4,
        "expected warnings for unreduced guard, non-scala key, bad op, and split series: {warnings:#?}"
    );

    let ws = workspace::load(&root).unwrap();
    let opts = |mod_name: &str, vid: &str| {
        ws.module(mod_name).unwrap().variants.iter().find(|v| v.id == vid).unwrap().scalac_options.clone()
    };

    assert_eq!(opts("good", "good@jvm-2.13"), ["-Xsource:3", "-Wright-for-33"]);
    assert_eq!(opts("good", "good@jvm-2.12"), ["-Xlint:unused", "-Wright-for-33"]);
    assert_eq!(opts("good", "good@jvm-3"), ["-Wright-for-33"]);
    assert_eq!(opts("s35", "s35@jvm-3"), ["-Wfor-35"]);
    assert!(opts("unreduced", "unreduced@jvm-2.13").is_empty());
    assert!(opts("unreduced", "unreduced@jvm-3").is_empty());
    assert!(opts("split-series", "split-series@jvm-3").is_empty());
}

#[test]
fn single_module_java_only_with_this_build_scala_version_emits_scala_none() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("java-single");
    write_files(
        &root,
        &[(
            "build.sbt",
            r#"
ThisBuild / scalaVersion := "3.3.4"
autoScalaLibrary := false
crossPaths := false
libraryDependencies += "com.google.guava" % "guava" % "33.4.0-jre"
"#,
        )],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        json.get("warnings")
            .and_then(Value::as_array)
            .is_none_or(|ws_w| ws_w.iter().all(|w| !w["message"].as_str().unwrap_or("").contains("autoScalaLibrary"))),
        "ThisBuild / scalaVersion must not defeat autoScalaLibrary := false: {json:#?}"
    );
    let ws = workspace::load(&root).unwrap();
    assert!(ws.modules[0].variants[0].scala.is_none(), "expected scala: none");
}

#[test]
fn overlapping_variant_selectors_detect_conflicts_and_double_percent_redirects_to_jvm_scala() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("overlap-and-jvm-redirect");
    write_files(
        &root,
        &[
            (
                "project/plugins.sbt",
                r#"
addSbtPlugin("org.scala-js" % "sbt-scalajs" % "1.16.0")
addSbtPlugin("org.portable-scala" % "sbt-scalajs-crossproject" % "1.3.2")
"#,
            ),
            (
                "build.sbt",
                r#"
ThisBuild / crossScalaVersions := Seq("2.13.16", "3.3.4")
ThisBuild / scalaVersion := "3.3.4"

lazy val shared = crossProject(JVMPlatform, JSPlatform)
  .in(file("shared"))
  .settings(
    // Scala-2.13-only `%%` dep on a crossProject should land in `variants.jvm-2.13` with warning for `js`.
    libraryDependencies ++= (CrossVersion.partialVersion(scalaVersion.value) match {
      case Some((2, 13)) => Seq("org.example" %% "s213-jvm-only" % "1.0.0")
      case Some((3, _))  => Seq("org.example" % "overlap-lib" % "2.0.0" % Test)
      case _             => Nil
    }),
  )
  .jvmSettings(
    // Overlaps with the `3` selector above on concrete variant `(jvm, 3)` with a conflicting version!
    libraryDependencies += "org.example" % "overlap-lib" % "1.0.0",
  )
"#,
            ),
        ],
    );

    let out = scpm(&root, tmp.path()).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["message"].as_str().is_some_and(|m| m.contains("s213-jvm-only") && m.contains("jvm-2.13"))),
        "{warnings:#?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w["message"].as_str().is_some_and(|m| m.contains("overlap-lib") && m.contains("conflicting"))),
        "overlapping selectors `jvm` and `3` must detect conflict on `jvm-3`: {warnings:#?}"
    );

    // Must load cleanly with zero load-time version conflicts!
    let ws = workspace::load(&root).unwrap();
    let shared = ws.module("shared").unwrap();
    let has_dep = |vid: &str, coord: &str| {
        shared.variants.iter().find(|v| v.id == vid).unwrap().dependencies.iter().any(|d| d.coord.to_string() == coord)
    };
    assert!(has_dep("shared@jvm-2.13", "org.example::s213-jvm-only"));
    assert!(!has_dep("shared@jvm-3", "org.example::s213-jvm-only"));
    assert!(!has_dep("shared@js-2.13", "org.example::s213-jvm-only"));
    assert!(!has_dep("shared@js-3", "org.example::s213-jvm-only"));
}
