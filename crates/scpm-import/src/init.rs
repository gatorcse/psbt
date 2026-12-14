//! `scpm init`: starts a project, or adds a module to the workspace around the directory.
//!
//! Outside a workspace it writes a single-module project that builds, tests and runs as it is:
//! one `scpm.yaml` and sources in `src/main/scala` and `src/test/scala`, as sbt lays out a
//! single project. With `--workspace` it writes a workspace instead: a `scpm-workspace.yaml`
//! with the Scala version and munit in the catalog, and one app module in `modules/<name>`.
//! Inside a workspace it adds a library module at the directory, which the workspace's
//! `modules:` globs must match. It never overwrites a file and needs no network: the first
//! `scpm install` (or `run`, `test`, …) resolves.
//!
//! Reload the workspace before returning. On failure, undo our changes and report conflicts
//! alongside the original error.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use scpm_fs::journal::{WriteError, Writer, ensure_gitignored};
use scpm_model::config::{MODULE_FILE, WORKSPACE_FILE};
use scpm_model::diag::{Diagnostics, rel_slash_path};
use scpm_model::graph::Graph;
use scpm_model::version::ScalaVersion;
use scpm_model::workspace;

/// The Scala version and munit version a new workspace starts with: the ones scpm is tested with.
pub(crate) const DEFAULT_SCALA: &str = "3.9.0";
pub(crate) const DEFAULT_MUNIT: &str = "1.2.1";
const MUNIT: &str = "org.scalameta::munit";
const DEFAULT_APP: &str = "app";

#[derive(Debug, Default)]
pub struct InitOptions {
    /// The module's name; default `app` for a new workspace, else the directory's name.
    pub name: Option<String>,
    /// A full Scala version: the workspace's (new workspace) or the module's own.
    pub scala: Option<String>,
    /// Start a workspace (`modules/<name>`) rather than a single-module project.
    pub workspace: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitReport {
    /// `single-module` (a new single-module project), `workspace` (a new workspace) or `module`
    /// (a module added to an existing workspace).
    pub kind: &'static str,
    /// The project or workspace root.
    #[serde(serialize_with = "scpm_model::diag::ser_path")]
    pub root: PathBuf,
    pub module: String,
    /// The module's variant ids, e.g. `app@jvm-3`.
    pub variants: Vec<String>,
    /// Files created, relative to `root`, in the order written.
    pub created: Vec<String>,
    /// Files changed (only `.gitignore`), relative to `root`.
    pub updated: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// Bad arguments, or a directory that can't be initialized.
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Io(String),
    /// The files were written but don't load as a workspace.
    #[error("the new files do not load as a workspace")]
    Invalid(Diagnostics),
    /// The workspace a module was to be added to does not load as it is.
    #[error("the workspace does not load, so no module was added")]
    Workspace(Diagnostics),
}

/// Initializes `dir` (created if missing).
pub fn init(dir: &Path, opts: &InitOptions) -> Result<InitReport, InitError> {
    if dir.is_file() {
        return Err(InitError::Usage(format!("{} is a file, not a directory", dir.display())));
    }
    if let Some(v) = &opts.scala {
        check_scala(v)?;
    }
    let mut w = Writer::default();
    init_in(dir, opts, &mut w).map_err(|mut error| {
        match &mut error {
            InitError::Invalid(diags) | InitError::Workspace(diags) => crate::rollback_diagnostics(&mut w, diags),
            InitError::Io(m) | InitError::Usage(m) => crate::rollback_message(&mut w, m),
        }
        error
    })
}

fn init_in(dir: &Path, opts: &InitOptions, w: &mut Writer) -> Result<InitReport, InitError> {
    w.create_dir_all(dir)?;
    let dir = dir.canonicalize().map_err(|e| io_error(dir, e))?;
    for (file, what) in [(WORKSPACE_FILE, "a workspace"), (MODULE_FILE, "a module")] {
        if dir.join(file).exists() {
            return Err(InitError::Usage(format!("{} is already {what}: it has an {file}", dir.display())));
        }
    }
    let enclosing = dir.ancestors().skip(1).find(|a| a.join(WORKSPACE_FILE).is_file()).map(Path::to_path_buf);
    if let Some(root) = enclosing.as_ref().filter(|_| opts.workspace) {
        return Err(InitError::Usage(format!(
            "{} is inside the workspace at {}; --workspace starts a new one\n  \
             help: leave out --workspace to add a module to that workspace",
            dir.display(),
            root.display()
        )));
    }
    if enclosing.is_none()
        && let Some(project) = dir.ancestors().skip(1).find(|a| a.join(MODULE_FILE).is_file())
    {
        return Err(InitError::Usage(format!(
            "{} is inside the single-module project at {}\n  \
             help: to add a module there, first turn it into a workspace: run `scpm convert workspace` in it",
            dir.display(),
            project.display()
        )));
    }
    let new_project = enclosing.is_none();
    let (kind, root, module) = match enclosing {
        None if opts.workspace => ("workspace", dir.clone(), new_workspace(&dir, opts, w)?),
        None => ("single-module", dir.clone(), new_single(&dir, opts, w)?),
        Some(root) => ("module", root.clone(), new_module(&root, &dir, opts, w)?),
    };

    let mut warnings = Vec::new();
    if new_project && let Some(message) = ensure_gitignored(&root, w)? {
        warnings.push(message.into());
    }
    let ws = workspace::load(&root).map_err(InitError::Invalid)?;
    Graph::build(&ws).map_err(InitError::Invalid)?;
    let Some(m) = ws.modules.iter().find(|m| m.name == module) else {
        let rel = rel(&root, &dir);
        return Err(InitError::Usage(format!(
            "{rel} is not one of the workspace's modules: no pattern in `modules:` of {} matches it\n  \
             help: add `{rel}` (or a glob matching it) to `modules:`, then run `scpm init` again",
            root.join(WORKSPACE_FILE).display()
        )));
    };
    // The Scala version the module ended up with, catalog references and defaults resolved: an
    // inherited `none` (Java-only) or a Scala 3 too old for munit is refused like a bad --scala.
    for v in &m.variants {
        match &v.scala {
            None => {
                return Err(InitError::Usage(format!(
                    "the workspace's default is `scala: none` (Java-only), but scpm init writes Scala sources\n  \
                     help: pass --scala <version>, e.g. --scala {DEFAULT_SCALA}"
                )));
            }
            Some(scala) => check_scala(&scala.full).map_err(|e| {
                InitError::Usage(format!("{e}\n  help: the workspace's default Scala is {}; pass --scala", scala.full))
            })?,
        }
    }
    warnings.extend(ws.warnings);
    Ok(InitReport {
        kind,
        root: root.clone(),
        module: m.name.clone(),
        variants: m.variants.iter().map(|v| v.id.clone()).collect(),
        created: w.created_files().iter().map(|p| rel(&root, p)).collect(),
        updated: w.appended().iter().map(|p| rel(&root, p)).collect(),
        warnings,
    })
}

/// A single-module project at `dir`: one `scpm.yaml` with the module and room for workspace
/// settings, and sources under `src/`. Returns the module's name.
fn new_single(dir: &Path, opts: &InitOptions, w: &mut Writer) -> Result<String, InitError> {
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A directory such as `MyApp` is fine for a project: the module gets a name derived from it.
    let name = match &opts.name {
        Some(n) => n.clone(),
        None => module_name_from(&dir_name),
    };
    check_name(&name, None)?;
    let scala = opts.scala.as_deref().unwrap_or(DEFAULT_SCALA);
    let pkg = package_name(&name);
    let mut yaml = String::new();
    if name != dir_name {
        yaml.push_str(&format!("name: '{name}'\n"));
    }
    yaml.push_str(&format!(
        "scala: {scala}\n\
         mainClass: {}.Main\n\n\
         # dependencies:\n\
         #   org.typelevel::cats-core: 2.13.0   # `::` adds the Scala suffix (cats-core_3)\n\n\
         testDependencies:\n  {MUNIT}: {DEFAULT_MUNIT}\n",
        pkg.trim_matches('`')
    ));
    w.write(&dir.join(MODULE_FILE), &yaml)?;
    write_sources(dir, &pkg, "Main", true, true, w)?;
    Ok(name)
}

/// A valid module name for a directory name: lowercased, other characters as `-`, `app` when
/// nothing is left.
fn module_name_from(dir_name: &str) -> String {
    let mut name = String::new();
    for c in dir_name.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c) { c } else { '-' };
        if !(c == '-' && name.ends_with('-')) {
            name.push(c);
        }
    }
    let name = name.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).trim_end_matches('-');
    if name.is_empty() { DEFAULT_APP.to_string() } else { name.to_string() }
}

/// A new workspace at `root` with one app module; returns the module's name.
fn new_workspace(root: &Path, opts: &InitOptions, w: &mut Writer) -> Result<String, InitError> {
    let name = opts.name.clone().unwrap_or_else(|| DEFAULT_APP.to_string());
    check_name(&name, None)?;
    let scala = opts.scala.as_deref().unwrap_or(DEFAULT_SCALA);
    let module_dir = root.join("modules").join(&name);
    // Checked up front so nothing is written when the module's files are in the way.
    for file in [WORKSPACE_FILE, MODULE_FILE] {
        let path = if file == MODULE_FILE { module_dir.join(file) } else { root.join(file) };
        refuse_existing(&path)?;
    }
    w.write(
        &root.join(WORKSPACE_FILE),
        &format!(
            "# The workspace: settings shared by every module. Modules are the directories with an\n\
             # scpm.yaml that `modules:` matches.\n\
             modules:\n  - modules/*\n\n\
             toolchain:\n  scala: catalog          # every module's Scala version, from the catalog\n\n\
             # Versions, kept in one place. A module refers to one as `catalog`.\n\
             catalog:\n  scala: {scala}\n  {MUNIT}: {DEFAULT_MUNIT}\n"
        ),
    )?;
    let pkg = package_name(&name);
    w.write(
        &module_dir.join(MODULE_FILE),
        &format!(
            "mainClass: {}.Main\n\n\
             # dependencies:\n\
             #   org.typelevel::cats-core: 2.13.0   # `::` adds the Scala suffix (cats-core_3)\n\
             #   util: workspace:*                  # another module of this workspace\n\n\
             testDependencies:\n  {MUNIT}: catalog\n",
            pkg.trim_matches('`')
        ),
    )?;
    write_sources(&module_dir, &pkg, "Main", true, true, w)?;
    Ok(name)
}

/// A library module at `dir` in the workspace at `root`; returns the module's name.
fn new_module(root: &Path, dir: &Path, opts: &InitOptions, w: &mut Writer) -> Result<String, InitError> {
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = opts.name.clone().unwrap_or_else(|| dir_name.clone());
    check_name(&name, opts.name.is_none().then_some(dir))?;
    let ws = workspace::load(root).map_err(InitError::Workspace)?;
    // A workspace that is already broken is reported as such, not as a fault of the new files.
    Graph::build(&ws).map_err(InitError::Workspace)?;
    if opts.scala.is_none() && ws.config.toolchain.scala.is_none() {
        return Err(InitError::Usage(format!(
            "the workspace sets no default Scala version (`toolchain.scala` in {}), so the module needs its own\n  \
             help: pass --scala <version>, e.g. --scala {DEFAULT_SCALA}",
            root.join(WORKSPACE_FILE).display()
        )));
    }
    if let Some(m) = ws.modules.iter().find(|m| m.name == name) {
        return Err(InitError::Usage(format!(
            "the workspace already has a module named `{name}`, in {}\n  help: pass --name to choose another name",
            m.dir
        )));
    }
    let has_munit = ws.config.catalog.contains_key(MUNIT);
    let mut yaml = String::new();
    if name != dir_name {
        // Quoted: `2024`, `1.0` and `null` are valid module names but not YAML strings.
        yaml.push_str(&format!("name: '{name}'\n"));
    }
    if let Some(v) = &opts.scala {
        yaml.push_str(&format!("scala: {v}\n"));
    }
    if !yaml.is_empty() {
        yaml.push('\n');
    }
    yaml.push_str(
        "# dependencies:\n\
         #   org.typelevel::cats-core: 2.13.0   # `::` adds the Scala suffix (cats-core_3)\n\
         #   util: workspace:*                  # another module of this workspace\n",
    );
    if has_munit {
        yaml.push_str(&format!("\ntestDependencies:\n  {MUNIT}: catalog\n"));
    }
    w.write(&dir.join(MODULE_FILE), &yaml)?;
    let pkg = package_name(&name);
    write_sources(dir, &pkg, &object_name(&name), false, has_munit, w)?;
    Ok(name)
}

/// One object (an app's `Main`, or a library's object) and, with munit, a suite for it. The
/// code is valid Scala 2.13 and Scala 3.
fn write_sources(
    module_dir: &Path,
    pkg: &str,
    object: &str,
    app: bool,
    test: bool,
    w: &mut Writer,
) -> Result<(), InitError> {
    let pkg_dir = pkg.trim_matches('`');
    let main = module_dir.join("src/main/scala").join(pkg_dir).join(format!("{object}.scala"));
    let suite = module_dir.join("src/test/scala").join(pkg_dir).join(format!("{object}Suite.scala"));
    refuse_existing(&main)?;
    if test {
        refuse_existing(&suite)?;
    }
    let body = if app {
        "  def greeting(name: String): String = s\"Hello, $name!\"\n\n  \
         def main(args: Array[String]): Unit =\n    println(greeting(args.headOption.getOrElse(\"world\")))\n"
    } else {
        "  def greeting(name: String): String = s\"Hello, $name!\"\n"
    };
    w.write(&main, &format!("package {pkg}\n\nobject {object} {{\n{body}}}\n"))?;
    if test {
        w.write(
            &suite,
            &format!(
                "package {pkg}\n\nclass {object}Suite extends munit.FunSuite {{\n  \
                 test(\"greets by name\") {{\n    assertEquals({object}.greeting(\"scpm\"), \"Hello, scpm!\")\n  }}\n}}\n"
            ),
        )?;
    }
    Ok(())
}

fn check_scala(v: &str) -> Result<(), InitError> {
    let parsed = ScalaVersion::parse(v).map_err(|e| InitError::Usage(format!("--scala: {e}")))?;
    if parsed.binary == "2.12" {
        return Err(InitError::Usage(format!("Scala {v}: scpm compiles Scala 2.13 and 3, not 2.12")));
    }
    let minor: u32 = v.split('.').nth(1).and_then(|m| m.parse().ok()).unwrap_or(0);
    if parsed.binary == "3" && minor < 3 {
        return Err(InitError::Usage(format!(
            "Scala {v}: the tests scpm init writes use munit {DEFAULT_MUNIT}, which needs Scala 3.3 or later"
        )));
    }
    Ok(())
}

fn check_name(name: &str, from_dir: Option<&Path>) -> Result<(), InitError> {
    if workspace::valid_module_name(name) {
        return Ok(());
    }
    let rules = "module names use lowercase letters, digits, `-`, `_` and `.`, starting with a letter or digit";
    Err(InitError::Usage(match from_dir {
        Some(dir) => format!(
            "`{name}` (the name of {}) is not a valid module name\n  help: {rules}; pass --name to choose one",
            dir.display()
        ),
        None => format!("`{name}` is not a valid module name\n  help: {rules}"),
    }))
}

fn refuse_existing(path: &Path) -> Result<(), InitError> {
    if path.exists() {
        return Err(InitError::Usage(format!("{} already exists; scpm init never overwrites a file", path.display())));
    }
    Ok(())
}

/// The Scala package for a module: its name with `-` and `.` as `_`, back-quoted if that is a
/// keyword, `_`-prefixed if it starts with a digit, and `java_` for `java`.
fn package_name(module: &str) -> String {
    let mut pkg: String = module.chars().map(|c| if c == '-' || c == '.' { '_' } else { c }).collect();
    if pkg.starts_with(|c: char| c.is_ascii_digit()) {
        pkg.insert(0, '_');
    }
    // The JVM refuses to define classes in `java.*`.
    if pkg == "java" {
        pkg.push('_');
    }
    if KEYWORDS.contains(&pkg.as_str()) { format!("`{pkg}`") } else { pkg }
}

/// The object a library module starts with: its name in PascalCase (`json-codec` → `JsonCodec`).
fn object_name(module: &str) -> String {
    let name: String = module
        .split(['-', '_', '.'])
        .map(|part| {
            let mut c = part.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_alphabetic()) { name } else { format!("Lib{name}") }
}

const KEYWORDS: &[&str] = &[
    "abstract",
    "case",
    "catch",
    "class",
    "def",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "final",
    "finally",
    "for",
    "forSome",
    "given",
    "if",
    "implicit",
    "import",
    "lazy",
    "macro",
    "match",
    "new",
    "null",
    "object",
    "override",
    "package",
    "private",
    "protected",
    "return",
    "sealed",
    "super",
    "then",
    "this",
    "throw",
    "trait",
    "true",
    "try",
    "type",
    "val",
    "var",
    "while",
    "with",
    "yield",
];

fn rel(root: &Path, path: &Path) -> String {
    let s = rel_slash_path(root, path);
    if s.is_empty() { ".".to_string() } else { s }
}

fn io_error(path: &Path, e: io::Error) -> InitError {
    InitError::Io(format!("cannot write {}: {e}", path.display()))
}

impl From<WriteError> for InitError {
    fn from(e: WriteError) -> Self {
        InitError::Io(e.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn ws() -> InitOptions {
        InitOptions { workspace: true, ..Default::default() }
    }

    fn named(name: &str) -> InitOptions {
        InitOptions { name: Some(name.into()), ..Default::default() }
    }

    fn with_scala(v: &str) -> InitOptions {
        InitOptions { scala: Some(v.into()), ..Default::default() }
    }

    #[test]
    fn a_new_project_is_a_single_module_that_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let report = init(&tmp.path().join("hello"), &InitOptions::default()).unwrap();
        assert_eq!((report.kind, report.module.as_str()), ("single-module", "hello"));
        assert_eq!(report.variants, ["hello@jvm-3"]);
        assert_eq!(
            report.created,
            ["scpm.yaml", "src/main/scala/hello/Main.scala", "src/test/scala/hello/MainSuite.scala", ".gitignore"]
        );
        let yaml = fs::read_to_string(report.root.join(MODULE_FILE)).unwrap();
        assert!(yaml.starts_with("scala: 3.9.0\nmainClass: hello.Main\n"), "{yaml}");
        assert!(yaml.contains("org.scalameta::munit: 1.2.1"), "{yaml}");
        let loaded = workspace::load(&report.root).unwrap();
        assert_eq!((loaded.workspace_file.as_ref(), loaded.modules[0].dir.as_str()), (None, "."));
    }

    #[test]
    fn a_project_directory_that_is_not_a_module_name_names_it_anyway() {
        for (dir, name) in [("My App!", "my-app"), ("MyApp", "myapp"), ("--", "app"), ("_x", "x")] {
            let tmp = tempfile::tempdir().unwrap();
            let report = init(&tmp.path().join(dir), &InitOptions::default()).unwrap();
            assert_eq!(report.module, name, "{dir}");
            let yaml = fs::read_to_string(report.root.join(MODULE_FILE)).unwrap();
            assert!(yaml.starts_with(&format!("name: '{name}'\n")), "{yaml}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let err = init(&tmp.path().join("x"), &named("Bad")).unwrap_err().to_string();
        assert!(err.contains("not a valid module name"), "an explicit --name is not changed: {err}");
    }

    #[test]
    fn nothing_starts_inside_a_single_module_project_and_no_workspace_inside_a_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &InitOptions::default()).unwrap();
        let err = init(&tmp.path().join("modules/lib"), &InitOptions::default()).unwrap_err().to_string();
        assert!(err.contains("inside the single-module project") && err.contains("scpm convert workspace"), "{err}");
        assert!(!tmp.path().join("modules").exists());

        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &ws()).unwrap();
        let err = init(&tmp.path().join("modules/lib"), &ws()).unwrap_err().to_string();
        assert!(err.contains("--workspace starts a new one"), "{err}");
    }

    #[test]
    fn package_and_object_names() {
        assert_eq!(package_name("app"), "app");
        assert_eq!(package_name("json-codec"), "json_codec");
        assert_eq!(package_name("my.lib"), "my_lib");
        assert_eq!(package_name("2d"), "_2d");
        assert_eq!(package_name("type"), "`type`");
        assert_eq!(package_name("java"), "java_");
        assert_eq!(package_name("java-util"), "java_util");
        assert_eq!(object_name("json-codec"), "JsonCodec");
        assert_eq!(object_name("core"), "Core");
        assert_eq!(object_name("2d"), "Lib2d");
    }

    #[test]
    fn a_new_workspace_loads_and_has_one_app_module() {
        let tmp = tempfile::tempdir().unwrap();
        let report = init(&tmp.path().join("hello"), &ws()).unwrap();
        assert_eq!(report.kind, "workspace");
        assert_eq!(report.variants, ["app@jvm-3"]);
        assert_eq!(
            report.created,
            [
                "scpm-workspace.yaml",
                "modules/app/scpm.yaml",
                "modules/app/src/main/scala/app/Main.scala",
                "modules/app/src/test/scala/app/MainSuite.scala",
                ".gitignore"
            ]
        );
        assert_eq!(fs::read_to_string(report.root.join(".gitignore")).unwrap(), ".scpm/\n");
    }

    #[test]
    fn scala_213_and_a_name() {
        let tmp = tempfile::tempdir().unwrap();
        let opts = InitOptions { name: Some("tool".into()), scala: Some("2.13.18".into()), workspace: true };
        let report = init(tmp.path(), &opts).unwrap();
        assert_eq!(report.variants, ["tool@jvm-2.13"]);
        let main = fs::read_to_string(report.root.join("modules/tool/src/main/scala/tool/Main.scala")).unwrap();
        assert!(main.starts_with("package tool\n"), "{main}");
    }

    #[test]
    fn an_existing_gitignore_is_appended_to_once() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".gitignore"), "target").unwrap();
        let report = init(tmp.path(), &InitOptions::default()).unwrap();
        assert_eq!(report.updated, [".gitignore"]);
        assert_eq!(fs::read_to_string(tmp.path().join(".gitignore")).unwrap(), "target\n.scpm/\n");

        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join(".gitignore"), "/.scpm/\n").unwrap();
        assert!(init(other.path(), &InitOptions::default()).unwrap().updated.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_init_skips_linked_gitignores_and_warns() {
        for workspace in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let shared = tmp.path().join("shared");
            let link = tmp.path().join(".gitignore");
            if !workspace {
                fs::write(&shared, "target\n").unwrap();
            }
            std::os::unix::fs::symlink(&shared, &link).unwrap();
            let report = init(tmp.path(), &InitOptions { workspace, ..Default::default() }).unwrap();
            assert!(report.updated.is_empty());
            assert!(!report.created.iter().any(|s| s == ".gitignore"));
            assert!(report.warnings.iter().any(|s| s.contains(".gitignore") && s.contains("symbolic link")));
            assert_eq!(fs::read_link(link).unwrap(), shared);
            if workspace {
                assert!(!shared.exists());
            } else {
                assert_eq!(fs::read_to_string(shared).unwrap(), "target\n");
            }
        }
    }

    #[test]
    fn a_module_inside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &ws()).unwrap();
        let report = init(&tmp.path().join("modules/json-codec"), &InitOptions::default()).unwrap();
        assert_eq!(report.kind, "module");
        assert_eq!(report.module, "json-codec");
        assert_eq!(report.variants, ["json-codec@jvm-3"]);
        assert_eq!(
            report.created,
            [
                "modules/json-codec/scpm.yaml",
                "modules/json-codec/src/main/scala/json_codec/JsonCodec.scala",
                "modules/json-codec/src/test/scala/json_codec/JsonCodecSuite.scala"
            ]
        );
        let yaml = fs::read_to_string(tmp.path().join("modules/json-codec/scpm.yaml")).unwrap();
        assert!(!yaml.contains("name:") && yaml.contains("org.scalameta::munit: catalog"), "{yaml}");
    }

    #[test]
    fn a_module_outside_the_globs_is_refused_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &ws()).unwrap();
        let err = init(&tmp.path().join("tools/gen"), &InitOptions::default()).unwrap_err().to_string();
        assert!(err.contains("tools/gen is not one of the workspace's modules"), "{err}");
        assert!(!tmp.path().join("tools").exists(), "created directories are removed again");
    }

    #[test]
    fn refusals() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &ws()).unwrap();
        let again = init(tmp.path(), &InitOptions::default()).unwrap_err().to_string();
        assert!(again.contains("is already a workspace"), "{again}");
        let module = init(&tmp.path().join("modules/app"), &InitOptions::default()).unwrap_err().to_string();
        assert!(module.contains("is already a module"), "{module}");
        let taken = init(&tmp.path().join("modules/other"), &named("app")).unwrap_err().to_string();
        assert!(taken.contains("already has a module named `app`"), "{taken}");
        assert!(!tmp.path().join("modules/other").exists());

        let bad = tempfile::tempdir().unwrap();
        let name = init(&bad.path().join("Bad"), &named("Bad"));
        assert!(name.unwrap_err().to_string().contains("not a valid module name"));
        assert!(!bad.path().join("Bad").exists(), "the directory it made is removed again");
        let scala = init(bad.path(), &with_scala("2.12.20"));
        assert!(scala.unwrap_err().to_string().contains("not 2.12"));
        let partial = init(bad.path(), &with_scala("3"));
        assert!(partial.unwrap_err().to_string().contains("not a full Scala version"));

        let blocked = tempfile::tempdir().unwrap();
        fs::create_dir_all(blocked.path().join("modules/app/src/main/scala/app")).unwrap();
        fs::write(blocked.path().join("modules/app/src/main/scala/app/Main.scala"), "// mine").unwrap();
        let err = init(blocked.path(), &ws()).unwrap_err().to_string();
        assert!(err.contains("never overwrites"), "{err}");
        assert!(!blocked.path().join(WORKSPACE_FILE).exists(), "nothing is left behind");
        assert_eq!(
            fs::read_to_string(blocked.path().join("modules/app/src/main/scala/app/Main.scala")).unwrap(),
            "// mine"
        );
    }

    #[test]
    fn a_keyword_app_name_gets_a_plain_main_class() {
        let tmp = tempfile::tempdir().unwrap();
        let report =
            init(tmp.path(), &InitOptions { name: Some("type".into()), workspace: true, ..Default::default() })
                .unwrap();
        let yaml = fs::read_to_string(report.root.join("modules/type/scpm.yaml")).unwrap();
        assert!(yaml.starts_with("mainClass: type.Main\n"), "{yaml}");
        let main = fs::read_to_string(report.root.join("modules/type/src/main/scala/type/Main.scala")).unwrap();
        assert!(main.starts_with("package `type`\n"), "{main}");
    }

    #[test]
    fn names_that_are_not_yaml_strings_are_quoted() {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path(), &ws()).unwrap();
        for (i, name) in ["2024", "1.0", "null", "true"].into_iter().enumerate() {
            let dir = tmp.path().join(format!("modules/m{i}"));
            let report = init(&dir, &named(name)).unwrap();
            assert_eq!(report.module, name);
        }
    }

    #[test]
    fn a_failed_load_restores_the_gitignore_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let original = b"target\n\xff\xfe not utf-8".to_vec();
        fs::write(tmp.path().join(".gitignore"), &original).unwrap();
        fs::create_dir_all(tmp.path().join("modules/bad")).unwrap();
        fs::write(tmp.path().join("modules/bad/scpm.yaml"), "dependencies: [not, a, map]\n").unwrap();
        let err = init(tmp.path(), &ws()).unwrap_err();
        assert!(matches!(err, InitError::Invalid(_)), "{err}");
        assert_eq!(fs::read(tmp.path().join(".gitignore")).unwrap(), original);
        assert!(!tmp.path().join(WORKSPACE_FILE).exists() && !tmp.path().join("modules/app").exists());
        assert!(tmp.path().join("modules/bad/scpm.yaml").is_file(), "the user's files stay");
    }

    #[test]
    fn a_module_needs_a_scala_version_and_a_workspace_that_loads() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(WORKSPACE_FILE), "modules: ['modules/*']\n").unwrap();
        let err = init(&tmp.path().join("modules/a"), &InitOptions::default()).unwrap_err().to_string();
        assert!(err.contains("pass --scala"), "{err}");
        let ok = init(&tmp.path().join("modules/a"), &with_scala("3.9.0"));
        assert_eq!(ok.unwrap().variants, ["a@jvm-3"]);

        // Already broken (a dependency cycle): reported as the workspace's fault, nothing written.
        fs::write(tmp.path().join("modules/a/scpm.yaml"), "scala: 3.9.0\ndependencies:\n  b: workspace:*\n").unwrap();
        fs::create_dir_all(tmp.path().join("modules/b")).unwrap();
        fs::write(tmp.path().join("modules/b/scpm.yaml"), "scala: 3.9.0\ndependencies:\n  a: workspace:*\n").unwrap();
        let err = init(&tmp.path().join("modules/c"), &with_scala("3.9.0"));
        assert!(matches!(err, Err(InitError::Workspace(_))), "{err:?}");
        assert!(!tmp.path().join("modules/c").exists());
    }

    #[test]
    fn scala_3_before_3_3_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let err = init(tmp.path(), &with_scala("3.2.2")).unwrap_err().to_string();
        assert!(err.contains("needs Scala 3.3 or later"), "{err}");
        assert!(init(tmp.path(), &with_scala("3.3.6")).is_ok());
    }

    #[test]
    fn an_inherited_scala_is_checked_like_an_explicit_one() {
        for (default, expect) in [("none", "`scala: none`"), ("3.2.2", "needs Scala 3.3 or later")] {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(
                tmp.path().join(WORKSPACE_FILE),
                format!("modules: ['modules/*']\ntoolchain:\n  scala: {default}\n"),
            )
            .unwrap();
            let err = init(&tmp.path().join("modules/a"), &InitOptions::default()).unwrap_err().to_string();
            assert!(err.contains(expect), "{default}: {err}");
            assert!(!tmp.path().join("modules").exists(), "{default}: rolled back");
            let ok = init(&tmp.path().join("modules/a"), &with_scala("3.9.0"));
            assert_eq!(ok.unwrap().variants, ["a@jvm-3"], "{default}: an explicit --scala wins");
        }
    }
}
