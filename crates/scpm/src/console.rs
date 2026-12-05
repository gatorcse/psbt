//! `scpm console`: compile a variant and launch an interactive Scala REPL on its classpath.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

use crate::compile::{self, CompileError, Toolchain};
use crate::install::{self, ClasspathKind, InstallError};
use crate::lockfile::ClasspathEntry;
use crate::platform::Platform;
use crate::worker::{self, Java};
use crate::workspace::Variant;

/// Options for launching the interactive Scala REPL (`scpm console`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConsoleOptions<'a> {
    /// Include test classes, test resources, and test dependencies on the REPL classpath.
    pub tests: bool,
    /// Extra JVM options passed after the variant's `jvmOptions`.
    pub extra_jvm_options: &'a [String],
    /// Extra arguments passed to the Scala REPL main class (after `--`).
    pub args: &'a [String],
}

/// Entry-point main class for the Scala REPL of a given Scala binary version.
pub fn repl_main_class(scala_binary: &str) -> &'static str {
    match scala_binary {
        "3" => "dotty.tools.repl.Main",
        _ => "scala.tools.nsc.MainGenericRunner",
    }
}

/// Boot classpath for the Scala REPL process itself (kept separate from the project classpath
/// via `-cp <boot> <main> -usejavacp -classpath <project>`).
pub fn repl_boot_classpath(tc: &Toolchain, scala_full: &str) -> Result<Vec<PathBuf>, CompileError> {
    let compiler = tc.boot(&format!("scala-compiler@{scala_full}"))?;
    if !install::scala3_uses_repl_artifact(scala_full) {
        return Ok(compiler);
    }
    // Scala 3.8+ splits the REPL into `scala3-repl_3`, whose POM excludes `scala3-library_3`
    // and `scala-library`; append `scala-compiler@<version>` entries after it without duplicates.
    let mut cp = tc.boot(&install::repl_boot(scala_full))?;
    let mut seen: BTreeSet<PathBuf> = cp.iter().cloned().collect();
    for jar in compiler {
        if seen.insert(jar.clone()) {
            cp.push(jar);
        }
    }
    Ok(cp)
}

/// Versionless coordinate identity of a lock artifact key (`group:artifact[:classifier][@type]`),
/// used to avoid putting both a `runtimeClasspath` and an older `compileClasspath` copy of the
/// same library onto the REPL classpath.
fn artifact_identity(key: &str) -> String {
    let (coords, ext) = match key.split_once('@') {
        Some((c, e)) => (c, Some(e)),
        None => (key, None),
    };
    let mut parts = coords.split(':');
    let base = match (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(g), Some(a), Some(_v), None, None) => format!("{g}:{a}"),
        (Some(g), Some(a), Some(_v), Some(c), None) => format!("{g}:{a}:{c}"),
        _ => coords.to_string(),
    };
    match ext {
        Some(e) => format!("{base}@{e}"),
        None => base,
    }
}

/// The project classpath passed to the Scala REPL via `-classpath`: own compiled classes and
/// resources, upstream module classes and resources, plus locked dependencies.
///
/// With `tests == false`, includes `Runtime` (`dependencies` + `runtimeDependencies`) and adds any
/// `Compile`-only (`providedDependencies`) entries not already covered by `Runtime`.
/// With `tests == true`, includes `test-classes` (when present on disk), `testResources`, main
/// outputs, and `TestRuntime` (`dependencies` + `runtimeDependencies` + `providedDependencies` +
/// `testDependencies`).
pub fn project_classpath(tc: &Toolchain, v: &Variant, tests: bool) -> Result<Vec<PathBuf>, CompileError> {
    let ws = tc.ws;
    let resources =
        |dirs: &[PathBuf]| -> Vec<PathBuf> { dirs.iter().map(|r| ws.root.join(r)).filter(|p| p.is_dir()).collect() };
    let mut required = Vec::new();
    let mut cp = Vec::new();
    if tests {
        // `compile::compile` removes `test-classes` when a module has no test sources; include it
        // if present without requiring it so `scpm console --tests` still works on testless modules.
        let tc_dir = crate::testing::test_classes_dir(&ws.root, &v.id);
        if tc_dir.is_dir() {
            cp.push(tc_dir);
        }
        cp.extend(resources(&v.test_resources));
    }
    required.push(cp.len());
    cp.push(compile::classes_dir(&ws.root, &v.id));
    cp.extend(resources(&v.resources));

    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;

    let push_entry = |entry: &ClasspathEntry, cp: &mut Vec<PathBuf>, required: &mut Vec<usize>| {
        required.push(cp.len());
        match entry {
            ClasspathEntry::Module { module } => {
                cp.push(compile::classes_dir(&ws.root, module));
                if let Some(up) = ws.variant(module) {
                    cp.extend(resources(&up.resources));
                }
            }
            ClasspathEntry::Artifact(key) => cp.push(tc.file(key)),
        }
    };

    if tests {
        for entry in ClasspathKind::TestRuntime.entries(vlock) {
            push_entry(entry, &mut cp, &mut required);
        }
    } else {
        let mut seen_modules = BTreeSet::new();
        let mut seen_artifacts = BTreeSet::new();
        for entry in ClasspathKind::Runtime.entries(vlock) {
            match entry {
                ClasspathEntry::Module { module } => {
                    seen_modules.insert(module.clone());
                }
                ClasspathEntry::Artifact(key) => {
                    seen_artifacts.insert(artifact_identity(key));
                }
            }
            push_entry(entry, &mut cp, &mut required);
        }
        for entry in ClasspathKind::Compile.entries(vlock) {
            let fresh = match entry {
                ClasspathEntry::Module { module } => seen_modules.insert(module.clone()),
                ClasspathEntry::Artifact(key) => seen_artifacts.insert(artifact_identity(key)),
            };
            if fresh {
                push_entry(entry, &mut cp, &mut required);
            }
        }
    }

    if let Some(missing) = required.iter().map(|&i| &cp[i]).find(|p| !p.exists()) {
        return Err(CompileError::Setup(format!(
            "{} is missing; run `scpm install` / `scpm compile`",
            missing.display()
        )));
    }
    Ok(cp)
}

/// Builds the `java` command that launches the Scala REPL for `v` with inherited stdio.
pub fn console_command(tc: &Toolchain, v: &Variant, opts: &ConsoleOptions<'_>) -> Result<Command, CompileError> {
    let java = worker::java()?;
    console_command_with(tc, v, opts, &java)
}

fn console_command_with(
    tc: &Toolchain,
    v: &Variant,
    opts: &ConsoleOptions<'_>,
    java: &Java,
) -> Result<Command, CompileError> {
    if v.platform != Platform::Jvm {
        return Err(CompileError::Setup(format!(
            "`{}` targets {} (`scpm console` only supports JVM variants)",
            v.id, v.platform
        )));
    }
    let scala = v.scala.as_ref().ok_or_else(|| {
        CompileError::Setup(format!("`{}` is a Java-only variant (`scala: none`) and has no Scala REPL", v.id))
    })?;

    let boot_cp = repl_boot_classpath(tc, &scala.full)?;
    let user_cp = project_classpath(tc, v, opts.tests)?;
    let compiler_opts = compile::compiler_options(tc, v, opts.tests)?;
    // Drop scpm's injected SemanticDB flags so the interactive REPL never tries to emit
    // SemanticDB files into the build output directory.
    let scalac = &compiler_opts.scalac[..compiler_opts.scalac.len().saturating_sub(compiler_opts.semanticdb.len())];

    let mut cmd = Command::new(&java.path);
    // JLine loads a native library on JDK 24+; pass --enable-native-access unless the user
    // already configured one, suppressing JDK 25's restricted-method startup warnings.
    if java.major >= 24
        && !v.jvm_options.iter().chain(opts.extra_jvm_options).any(|o| o.starts_with("--enable-native-access"))
    {
        cmd.arg("--enable-native-access=ALL-UNNAMED");
    }
    cmd.args(&v.jvm_options).args(opts.extra_jvm_options);
    let boot_joined = std::env::join_paths(&boot_cp).map_err(|e| CompileError::Setup(e.to_string()))?;
    cmd.arg("-cp").arg(boot_joined).arg(repl_main_class(&scala.binary)).arg("-usejavacp");
    if !user_cp.is_empty() {
        let user_joined = std::env::join_paths(&user_cp).map_err(|e| CompileError::Setup(e.to_string()))?;
        cmd.arg("-classpath").arg(user_joined);
    }
    cmd.args(scalac).args(opts.args).envs(v.env.iter());
    Ok(cmd)
}

/// Launches the Scala REPL with inherited stdio. On Unix, replaces the current `scpm` process
/// via `exec` so terminal control, signals, and exit codes go directly to the REPL JVM.
pub fn exec_console(tc: &Toolchain, v: &Variant, opts: &ConsoleOptions<'_>) -> Result<i32, CompileError> {
    let java = worker::java()?;
    let mut cmd = console_command_with(tc, v, opts, &java)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(CompileError::Setup(format!("cannot start {}: {err}", java.path.display())))
    }
    #[cfg(not(unix))]
    {
        let status =
            cmd.status().map_err(|e| CompileError::Setup(format!("cannot start {}: {e}", java.path.display())))?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::lockfile::{ArtifactLock, Classpath, Lockfile, VariantLock};

    fn dummy_java(major: u32) -> Java {
        Java { path: PathBuf::from("/usr/bin/java"), source: "test".into(), version: format!("{major}.0.0"), major }
    }

    fn setup_workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, crate::workspace::Workspace) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let ws = crate::workspace::load(dir.path()).unwrap();
        (dir, ws)
    }

    fn artifact_entry() -> ArtifactLock {
        ArtifactLock { repo: "central".into(), sha256: "0".repeat(64), size: 0 }
    }

    fn seed_toolchain<'a>(ws: &'a crate::workspace::Workspace, lock: &'a Lockfile, cache: &Path) -> Toolchain<'a> {
        let tc = Toolchain::with_cache(ws, lock, cache).unwrap();
        for key in lock.referenced_artifacts() {
            let path = tc.file(key);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
        tc
    }

    #[test]
    fn repl_main_classes_match_scala_binary() {
        assert_eq!(repl_main_class("3"), "dotty.tools.repl.Main");
        assert_eq!(repl_main_class("2.13"), "scala.tools.nsc.MainGenericRunner");
        assert_eq!(repl_main_class("2.12"), "scala.tools.nsc.MainGenericRunner");
    }

    #[test]
    fn artifact_identity_strips_version_and_keeps_classifier_and_type() {
        assert_eq!(artifact_identity("org.typelevel:cats-core_3:2.13.0"), "org.typelevel:cats-core_3");
        assert_eq!(
            artifact_identity("io.netty:netty-transport:4.1.115.Final:linux-x86_64"),
            "io.netty:netty-transport:linux-x86_64"
        );
        assert_eq!(artifact_identity("com.acme:tool:1.0.0@exe"), "com.acme:tool@exe");
        assert_eq!(artifact_identity("com.acme:tool:1.0.0:osx@bin"), "com.acme:tool:osx@bin");
    }

    #[test]
    fn project_classpath_merges_runtime_and_provided_and_supports_tests() {
        let (_dir, ws) = setup_workspace(&[
            ("scpm-workspace.yaml", "modules:\n  - modules/*\n"),
            (
                "modules/app/scpm.yaml",
                "scala: '3.9.0'\n\
                 dependencies:\n  lib: workspace:*\n\
                 providedDependencies:\n  prov: workspace:*\n\
                 runtimeDependencies:\n  rt: workspace:*\n",
            ),
            ("modules/lib/scpm.yaml", "scala: '3.9.0'\n"),
            ("modules/prov/scpm.yaml", "scala: '3.9.0'\n"),
            ("modules/rt/scpm.yaml", "scala: '3.9.0'\n"),
        ]);
        let root = &ws.root;
        fs::create_dir_all(root.join("modules/app/src/main/resources")).unwrap();
        fs::create_dir_all(root.join("modules/app/src/test/resources")).unwrap();
        fs::create_dir_all(root.join("modules/lib/src/main/resources")).unwrap();
        for id in ["app@jvm-3", "lib@jvm-3", "prov@jvm-3", "rt@jvm-3"] {
            fs::create_dir_all(compile::classes_dir(root, id)).unwrap();
        }

        let mut lock = Lockfile::default();
        for key in [
            "org.scala-lang:scala3-library_3:3.9.0",
            "com.example:shared_3:2.0.0",
            "com.example:shared_3:1.0.0",
            "com.example:prov-only_3:1.0.0",
            "com.example:test-only_3:1.0.0",
        ] {
            lock.artifacts.insert(key.into(), artifact_entry());
        }
        lock.variants.insert(
            "app@jvm-3".into(),
            VariantLock {
                compile_classpath: Classpath::plain([
                    ClasspathEntry::Module { module: "lib@jvm-3".into() },
                    ClasspathEntry::Module { module: "prov@jvm-3".into() },
                    ClasspathEntry::Artifact("org.scala-lang:scala3-library_3:3.9.0".into()),
                    ClasspathEntry::Artifact("com.example:shared_3:1.0.0".into()),
                    ClasspathEntry::Artifact("com.example:prov-only_3:1.0.0".into()),
                ]),
                runtime_classpath: Classpath::plain([
                    ClasspathEntry::Module { module: "lib@jvm-3".into() },
                    ClasspathEntry::Module { module: "rt@jvm-3".into() },
                    ClasspathEntry::Artifact("org.scala-lang:scala3-library_3:3.9.0".into()),
                    ClasspathEntry::Artifact("com.example:shared_3:2.0.0".into()),
                ]),
                test_runtime_classpath: Classpath::plain([
                    ClasspathEntry::Module { module: "lib@jvm-3".into() },
                    ClasspathEntry::Module { module: "rt@jvm-3".into() },
                    ClasspathEntry::Module { module: "prov@jvm-3".into() },
                    ClasspathEntry::Artifact("org.scala-lang:scala3-library_3:3.9.0".into()),
                    ClasspathEntry::Artifact("com.example:shared_3:2.0.0".into()),
                    ClasspathEntry::Artifact("com.example:prov-only_3:1.0.0".into()),
                    ClasspathEntry::Artifact("com.example:test-only_3:1.0.0".into()),
                ]),
                ..Default::default()
            },
        );

        let cache = tempfile::tempdir().unwrap();
        let tc = seed_toolchain(&ws, &lock, cache.path());
        let app = ws.variant("app@jvm-3").unwrap();

        let main_cp = project_classpath(&tc, app, false).unwrap();
        assert!(main_cp.contains(&compile::classes_dir(root, "app@jvm-3")));
        assert!(main_cp.contains(&root.join("modules/app/src/main/resources")));
        assert!(main_cp.contains(&compile::classes_dir(root, "lib@jvm-3")));
        assert!(main_cp.contains(&root.join("modules/lib/src/main/resources")));
        assert!(main_cp.contains(&compile::classes_dir(root, "rt@jvm-3")));
        assert!(main_cp.contains(&compile::classes_dir(root, "prov@jvm-3")));
        assert!(main_cp.contains(&tc.file("com.example:prov-only_3:1.0.0")));
        assert!(main_cp.contains(&tc.file("com.example:shared_3:2.0.0")));
        assert!(
            !main_cp.contains(&tc.file("com.example:shared_3:1.0.0")),
            "runtime version of shared_3 wins over compile-only version"
        );
        assert_eq!(
            main_cp.iter().filter(|p| **p == compile::classes_dir(root, "lib@jvm-3")).count(),
            1,
            "workspace module present in both runtime and compile is not duplicated"
        );
        assert!(!main_cp.contains(&tc.file("com.example:test-only_3:1.0.0")));

        // `--tests` works even when `test-classes` does not exist on disk (no test sources).
        let test_cp_no_classes = project_classpath(&tc, app, true).unwrap();
        assert!(test_cp_no_classes.contains(&root.join("modules/app/src/test/resources")));
        assert!(test_cp_no_classes.contains(&tc.file("com.example:test-only_3:1.0.0")));
        assert!(!test_cp_no_classes.contains(&crate::testing::test_classes_dir(root, "app@jvm-3")));

        // When `test-classes` exists on disk, it comes first.
        let tc_dir = crate::testing::test_classes_dir(root, "app@jvm-3");
        fs::create_dir_all(&tc_dir).unwrap();
        let test_cp_with_classes = project_classpath(&tc, app, true).unwrap();
        assert_eq!(test_cp_with_classes[0], tc_dir);
    }

    #[test]
    fn console_command_strips_semanticdb_deduplicates_boot_and_passes_options() {
        let (_dir, ws) = setup_workspace(&[
            ("scpm-workspace.yaml", "modules:\n  - modules/*\nide:\n  semanticdb: true\n"),
            (
                "modules/app/scpm.yaml",
                "scala: '3.9.0'\n\
                 scalacOptions: [-deprecation]\n\
                 release: '21'\n\
                 jvmOptions: [-Xmx1g]\n\
                 env:\n  FOO: bar\n",
            ),
            ("modules/j/scpm.yaml", "scala: none\n"),
        ]);
        let root = &ws.root;
        fs::create_dir_all(compile::classes_dir(root, "app@jvm-3")).unwrap();

        let mut lock = Lockfile::default();
        for key in [
            "org.scala-lang:scala3-repl_3:3.9.0",
            "org.scala-lang:scala3-compiler_3:3.9.0",
            "org.scala-lang:scala3-library_3:3.9.0",
            "com.example:plugin_3:1.0.0",
        ] {
            lock.artifacts.insert(key.into(), artifact_entry());
        }
        lock.boot.insert(
            "scala-repl@3.9.0".into(),
            Classpath::plain([
                ClasspathEntry::Artifact("org.scala-lang:scala3-repl_3:3.9.0".into()),
                ClasspathEntry::Artifact("org.scala-lang:scala3-compiler_3:3.9.0".into()),
            ]),
        );
        lock.boot.insert(
            "scala-compiler@3.9.0".into(),
            Classpath::plain([
                ClasspathEntry::Artifact("org.scala-lang:scala3-compiler_3:3.9.0".into()),
                ClasspathEntry::Artifact("org.scala-lang:scala3-library_3:3.9.0".into()),
            ]),
        );
        lock.variants.insert(
            "app@jvm-3".into(),
            VariantLock {
                compile_classpath: Classpath::plain([ClasspathEntry::Artifact(
                    "org.scala-lang:scala3-library_3:3.9.0".into(),
                )]),
                runtime_classpath: Classpath::plain([ClasspathEntry::Artifact(
                    "org.scala-lang:scala3-library_3:3.9.0".into(),
                )]),
                compiler_plugins: Classpath::plain([ClasspathEntry::Artifact("com.example:plugin_3:1.0.0".into())]),
                ..Default::default()
            },
        );

        let cache = tempfile::tempdir().unwrap();
        let tc = seed_toolchain(&ws, &lock, cache.path());
        let app = ws.variant("app@jvm-3").unwrap();
        let boot_cp = repl_boot_classpath(&tc, "3.9.0").unwrap();
        assert_eq!(
            boot_cp,
            vec![
                tc.file("org.scala-lang:scala3-repl_3:3.9.0"),
                tc.file("org.scala-lang:scala3-compiler_3:3.9.0"),
                tc.file("org.scala-lang:scala3-library_3:3.9.0"),
            ],
            "repl_boot_classpath appends missing compiler jars without duplicating shared ones"
        );

        let extra_jvm = vec!["-Xms64m".to_string()];
        let repl_args = vec!["-color:never".to_string()];
        let cmd = console_command_with(
            &tc,
            app,
            &ConsoleOptions { tests: false, extra_jvm_options: &extra_jvm, args: &repl_args },
            &dummy_java(25),
        )
        .unwrap();
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[0], "--enable-native-access=ALL-UNNAMED");
        assert_eq!(args[1], "-Xmx1g");
        assert_eq!(args[2], "-Xms64m");
        assert_eq!(args[3], "-cp");
        let main_idx = args.iter().position(|a| a == "dotty.tools.repl.Main").unwrap();
        assert_eq!(args[main_idx + 1], "-usejavacp");
        assert_eq!(args[main_idx + 2], "-classpath");
        let tail = &args[main_idx + 4..];
        assert_eq!(
            tail,
            [
                "-deprecation",
                &format!("-Xplugin:{}", tc.file("com.example:plugin_3:1.0.0").display()),
                "-java-output-version",
                "21",
                "-color:never",
            ]
        );
        assert!(!args.iter().any(|a| a == "-Xsemanticdb" || a == "-semanticdb-target"));
        let envs: std::collections::BTreeMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("FOO").map(String::as_str), Some("bar"));

        // Older JDK (21) does not receive --enable-native-access.
        let cmd21 = console_command_with(&tc, app, &ConsoleOptions::default(), &dummy_java(21)).unwrap();
        assert!(!cmd21.get_args().any(|a| a == "--enable-native-access=ALL-UNNAMED"));

        // Java-only variant is rejected.
        let j = ws.variant("j@jvm").unwrap();
        let err = console_command_with(&tc, j, &ConsoleOptions::default(), &dummy_java(25)).unwrap_err();
        assert!(err.to_string().contains("scala: none"), "{err}");
    }
}
