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

fn scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    let config = Path::new(env!("CARGO_TARGET_TMPDIR")).join("empty-user-config-import-sbt.yaml");
    if !fs::metadata(&config).is_ok_and(|m| m.len() == 0) {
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

    let output = scpm(&root).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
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
    libraryDependencies += "com.google.guava" % "guava" % "33.4.0-jre",
  )
"#,
            ),
        ],
    );

    let out = scpm(&root).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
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
    let ls_out = String::from_utf8(scpm(&root).args(["ls"]).assert().success().get_output().stdout.clone()).unwrap();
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

    let out = scpm(&root).args(["--json", "import", "sbt"]).assert().success().get_output().stdout.clone();
    let json: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["kind"], "workspace");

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
    let json_bytes =
        scpm(&root).args(["--json", "import", "sbt", "--dry-run"]).assert().success().get_output().stdout.clone();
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
    let text_bytes = scpm(&root).args(["import", "sbt", "--dry-run"]).assert().success().get_output().stdout.clone();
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
        scpm(&root).args(["import", "sbt", "--dry-run"]).assert().success().get_output().stdout.clone(),
    )
    .unwrap();
    assert!(dry.contains("--- scpm.yaml ---"), "{dry}");
    assert!(dry.contains("org.typelevel::cats-core: 2.12.0"), "{dry}");
    assert!(!root.join(MODULE_FILE).exists());

    // 2. --output writes into a separate directory without modifying source
    let out_dir = tmp.path().join("exported");
    scpm(tmp.path()).args(["import", "sbt", "demo", "--output", "exported"]).assert().success();
    assert!(!root.join(MODULE_FILE).exists());
    assert!(out_dir.join(MODULE_FILE).is_file());
    workspace::load(&out_dir).expect("exported output loads cleanly");

    // 3. Normal import writes scpm.yaml
    scpm(&root).args(["import", "sbt"]).assert().success();
    assert!(root.join(MODULE_FILE).is_file());

    // 4. Re-running without --force refuses to overwrite (exit code 2) and keeps existing content
    fs::write(root.join(MODULE_FILE), "# sentinel\nscala: 3.3.4\n").unwrap();
    let err_out = scpm(&root).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
    let err_json: Value = serde_json::from_slice(&err_out).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"]["kind"], "usage");
    assert!(err_json["error"]["message"].as_str().unwrap().contains("--force"));
    assert_eq!(fs::read_to_string(root.join(MODULE_FILE)).unwrap(), "# sentinel\nscala: 3.3.4\n");

    // 5. Re-running with --force overwrites cleanly
    let force_out =
        scpm(&root).args(["--json", "import", "sbt", "--force"]).assert().success().get_output().stdout.clone();
    let force_json: Value = serde_json::from_slice(&force_out).unwrap();
    assert_eq!(force_json["files"][0]["action"], "overwrite");
    let content = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
    assert!(content.contains("org.typelevel::cats-core: 2.12.0"), "{content}");
    workspace::load(&root).expect("overwritten manifest loads cleanly");

    // 6. Missing build.sbt fails cleanly with exit code 2
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let missing_out = scpm(&empty).args(["--json", "import", "sbt"]).assert().code(2).get_output().stdout.clone();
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

    scpm(&root).args(["import", "sbt"]).assert().success();
    let ws = workspace::load(&root).expect("loads without unmatched variant selector error");
    assert_eq!(ws.modules[0].variants[0].scalac_options, ["-Wunused:all"]);
}
