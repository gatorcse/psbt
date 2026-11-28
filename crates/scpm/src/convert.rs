//! `scpm convert workspace`: turns a single-module project into a workspace with that one
//! module, so more can be added.
//!
//! The module moves to `modules/<name>` (or `--module-dir`): its `scpm.yaml` and its source and
//! resource directories (`src/`, and any other directory its `sources`/`resources` name).
//! Everything else stays at the root: the lock, `.scpm/`, `.git`, READMEs. The workspace keys
//! of `scpm.yaml` (catalog, repositories, toolchain, lock, …) move into a new
//! `scpm-workspace.yaml` with their comments. The module keeps its name, so its variant ids,
//! build outputs and lock entries stay the same, and the lock stays fresh.
//!
//! The result is loaded back before the command returns; if it doesn't load, every change is
//! taken back.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::config::{MODULE_FILE, WORKSPACE_FILE, WORKSPACE_IDE_KEYS, WORKSPACE_ONLY_KEYS};
use crate::diag::{Diagnostic, Diagnostics};
use crate::graph::Graph;
use crate::journal::{WriteError, Writer};
use crate::workspace::{self, Workspace};
use crate::yaml_blocks::{Blocks, subset};

#[derive(Debug, Default)]
pub struct ConvertOptions {
    /// Where the module goes, relative to the root; default `modules/<name>`.
    pub module_dir: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertReport {
    /// The workspace root (the project's root, unchanged).
    #[serde(serialize_with = "crate::diag::ser_path")]
    pub root: PathBuf,
    pub module: String,
    /// The module's new directory, relative to the root.
    pub module_dir: String,
    pub variants: Vec<String>,
    /// Directories moved into the module's directory, relative to the root.
    pub moved: Vec<Move>,
    /// Files created, relative to the root.
    pub created: Vec<String>,
    /// Files removed, relative to the root (the old `scpm.yaml`).
    pub removed: Vec<String>,
    /// The top-level keys that went to `scpm-workspace.yaml`.
    pub workspace_keys: Vec<String>,
    /// The `--scala` a new module needs, since the workspace sets no default Scala version: the
    /// converted module's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_module_scala: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Move {
    pub from: String,
    pub to: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Io(String),
    #[error("the project does not load, so nothing was changed")]
    Project(Diagnostics),
    #[error("the converted workspace does not load, so the project was restored")]
    Invalid(Diagnostics),
}

impl From<WriteError> for ConvertError {
    fn from(e: WriteError) -> Self {
        ConvertError::Io(e.0)
    }
}

/// Entries at the root that belong to the project, not to its module.
const ROOT_ONLY: &[&str] =
    &[".scpm", ".git", ".gitignore", ".bsp", ".idea", ".metals", "scpm-lock.yaml", MODULE_FILE, WORKSPACE_FILE];

/// Converts the single-module project around `start` into a workspace.
pub fn to_workspace(start: &Path, opts: &ConvertOptions) -> Result<ConvertReport, ConvertError> {
    let (root, workspace_file) = workspace::find_root(start).map_err(ConvertError::Project)?;
    if workspace_file.is_some() {
        return Err(ConvertError::Usage(format!(
            "{} is already a workspace: it has an {WORKSPACE_FILE}",
            root.display()
        )));
    }
    let ws = workspace::load(&root).map_err(ConvertError::Project)?;
    Graph::build(&ws).map_err(ConvertError::Project)?;
    let [module] = &ws.modules[..] else {
        return Err(ConvertError::Usage(format!("{} has no module to convert", root.display())));
    };
    let module_dir = target_dir(&root, opts.module_dir.as_deref(), &module.name)?;
    let entries = module_entries(&ws, &module_dir)?;

    let path = root.join(MODULE_FILE);
    let text =
        fs::read_to_string(&path).map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", path.display())))?;
    let (ws_text, module_text, workspace_keys) = split(&text, &module.name, &module_dir)?;

    let mut w = Writer::default();
    let result = convert(&root, &module_dir, &entries, &ws_text, &module_text, &mut w).and_then(|()| {
        let loaded = workspace::load(&root).map_err(ConvertError::Invalid)?;
        Graph::build(&loaded).map_err(ConvertError::Invalid)?;
        same_module(&ws, &loaded)?;
        Ok(loaded)
    });
    let loaded = match result {
        Ok(loaded) => loaded,
        Err(e) => {
            w.undo();
            return Err(e);
        }
    };
    let rel = |p: &Path| slash(p.strip_prefix(&root).unwrap_or(p));
    Ok(ConvertReport {
        root: root.clone(),
        module: module.name.clone(),
        module_dir: slash(&module_dir),
        variants: module.variants.iter().map(|v| v.id.clone()).collect(),
        moved: entries.iter().map(|e| Move { from: slash(e), to: slash(&module_dir.join(e)) }).collect(),
        created: w.created_files().iter().map(|p| rel(p)).collect(),
        removed: vec![MODULE_FILE.to_string()],
        workspace_keys,
        new_module_scala: loaded
            .config
            .toolchain
            .scala
            .is_none()
            .then(|| module.variants.iter().find_map(|v| v.scala.as_ref().map(|s| s.full.clone())))
            .flatten(),
    })
}

/// The module's new directory, relative to the root: checked to be inside it and free.
fn target_dir(root: &Path, given: Option<&str>, name: &str) -> Result<PathBuf, ConvertError> {
    let dir = PathBuf::from(given.map(str::to_string).unwrap_or_else(|| format!("modules/{name}")));
    let normal = dir.components().all(|c| matches!(c, Component::Normal(_))) && dir.components().next().is_some();
    if !normal {
        return Err(ConvertError::Usage(format!(
            "--module-dir {}: give a directory inside the project, relative to its root, e.g. modules/{name}",
            dir.display()
        )));
    }
    let first = first_component(&dir);
    if ROOT_ONLY.contains(&first.as_str()) {
        return Err(ConvertError::Usage(format!("--module-dir {}: {first} belongs to the project", dir.display())));
    }
    if root.join(&dir).symlink_metadata().is_ok() {
        return Err(ConvertError::Usage(format!(
            "{} already exists\n  help: pass --module-dir to put the module somewhere else",
            root.join(&dir).display()
        )));
    }
    Ok(dir)
}

/// The root entries that move with the module: `src/`, and the first directory of every source
/// and resource directory its variants use.
fn module_entries(ws: &Workspace, module_dir: &Path) -> Result<Vec<PathBuf>, ConvertError> {
    let mut entries = BTreeSet::new();
    if ws.root.join("src").exists() {
        entries.insert("src".to_string());
    }
    for v in ws.variants() {
        for dir in v.sources.iter().chain(&v.resources).chain(&v.test_sources).chain(&v.test_resources) {
            let Some(first) = normalized_first(dir) else {
                return Err(ConvertError::Usage(format!(
                    "the module reads `{}`, the project root itself, so it can't move to its own directory\n  \
                     help: put those files in a directory of their own first",
                    dir.display()
                )));
            };
            if ws.root.join(&first).exists() {
                entries.insert(first);
            }
        }
    }
    let target_first = first_component(module_dir);
    for e in &entries {
        if ROOT_ONLY.contains(&e.as_str()) || *e == target_first {
            return Err(ConvertError::Usage(format!(
                "the module's sources include {e}/, which can't move into {}\n  \
                 help: point `sources`/`resources` somewhere else first, or pass --module-dir",
                module_dir.display()
            )));
        }
    }
    Ok(entries.into_iter().map(PathBuf::from).collect())
}

/// The first directory of a root-relative path once `.` and `..` are resolved; `None` for the
/// root itself.
fn normalized_first(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts.into_iter().next()
}

fn first_component(path: &Path) -> String {
    path.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default()
}

/// The new `scpm-workspace.yaml` and module `scpm.yaml`, split from the project's `scpm.yaml`
/// by top-level key with comments kept, and the keys that went to the workspace.
fn split(text: &str, name: &str, module_dir: &Path) -> Result<(String, String, Vec<String>), ConvertError> {
    let raw: Value = serde_yaml_ng::from_str(text).map_err(|e| ConvertError::Io(format!("{MODULE_FILE}: {e}")))?;
    let Some(blocks) = Blocks::verified(text, &raw) else {
        return Err(ConvertError::Usage(format!(
            "{MODULE_FILE} can't be split line by line (an anchor used across keys, flow style or several \
             documents), so its comments can't be kept\n  \
             help: move the workspace keys ({}) into a new {WORKSPACE_FILE} by hand, with `modules: [{}]`, \
             and the rest into {}/{MODULE_FILE}",
            WORKSPACE_ONLY_KEYS.iter().filter(|k| **k != "modules").copied().collect::<Vec<_>>().join(", "),
            slash(module_dir),
            slash(module_dir),
        )));
    };
    let is_ws_ide = |k: &str| WORKSPACE_IDE_KEYS.contains(&k);
    let ide = raw.get("ide").and_then(Value::as_mapping);
    let ide_ws = ide.map_or(0, |m| m.keys().filter(|k| k.as_str().is_some_and(is_ws_ide)).count());
    let ide_len = ide.map_or(0, |m| m.len());
    let ide_whole_ws = ide_ws > 0 && ide_ws == ide_len;
    let ide_mixed = ide_ws > 0 && ide_ws < ide_len;
    let is_ws = |k: &str| WORKSPACE_ONLY_KEYS.contains(&k) || (k == "ide" && ide_whole_ws);
    let is_module = |k: &str| !is_ws(k) && !(k == "ide" && ide_mixed);

    let mut workspace_keys: Vec<String> = blocks.keys().filter(|k| is_ws(k)).map(str::to_string).collect();
    let mut ws_body = blocks.select(is_ws);
    let mut module_body = blocks.select(is_module);
    if ide_mixed {
        // An `ide` with keys of both files is split by value; comments inside it are lost.
        let ide = &raw["ide"];
        let mut ws_ide = serde_yaml_ng::Mapping::new();
        ws_ide.insert("ide".into(), subset(ide, is_ws_ide));
        let mut module_ide = serde_yaml_ng::Mapping::new();
        module_ide.insert("ide".into(), subset(ide, |k| !is_ws_ide(k)));
        let yaml = |m| serde_yaml_ng::to_string(&Value::Mapping(m)).unwrap_or_default();
        ws_body.push_str(&format!("\n{}", yaml(ws_ide)));
        module_body.push_str(&format!("\n{}", yaml(module_ide)));
        workspace_keys.push("ide".into());
    }

    let parent = module_dir.parent().filter(|p| !p.as_os_str().is_empty());
    let glob = match parent {
        Some(p) => format!("{}/*", slash(p)),
        None => slash(module_dir),
    };
    let mut ws_text = format!(
        "# The workspace: settings shared by every module. Modules are the directories with an\n\
         # scpm.yaml that `modules:` matches.\n\
         modules:\n  - '{glob}'\n"
    );
    let ws_body = ws_body.trim_start_matches(['\n', '\r']);
    if !ws_body.is_empty() {
        ws_text.push('\n');
        ws_text.push_str(ws_body);
    }

    let mut module_text = String::new();
    // The module was named after the project's directory; keep that name in its new place.
    let named = raw.get("name").is_some();
    if !named && module_dir.file_name().is_none_or(|n| n.to_string_lossy() != name) {
        module_text.push_str(&format!("name: '{name}'\n"));
    }
    module_text.push_str(module_body.trim_start_matches(['\n', '\r']));
    Ok((ws_text, module_text, workspace_keys))
}

fn convert(
    root: &Path,
    module_dir: &Path,
    entries: &[PathBuf],
    ws_text: &str,
    module_text: &str,
    w: &mut Writer,
) -> Result<(), ConvertError> {
    let target = root.join(module_dir);
    w.create_dir_all(&target)?;
    for e in entries {
        w.rename(&root.join(e), &target.join(e))?;
    }
    w.write(&target.join(MODULE_FILE), module_text)?;
    w.remove_file(&root.join(MODULE_FILE))?;
    w.write(&root.join(WORKSPACE_FILE), ws_text)?;
    Ok(())
}

/// The converted workspace has the project's module, under the same name and variant ids.
fn same_module(before: &Workspace, after: &Workspace) -> Result<(), ConvertError> {
    let ids = |ws: &Workspace| ws.variants().map(|v| v.id.clone()).collect::<Vec<_>>();
    if after.modules.len() != 1 || after.modules[0].name != before.modules[0].name || ids(after) != ids(before) {
        return Err(ConvertError::Invalid(
            Diagnostic::new(format!(
                "the converted workspace has variants {:?} instead of {:?}",
                ids(after),
                ids(before)
            ))
            .into(),
        ));
    }
    Ok(())
}

fn slash(p: &Path) -> String {
    crate::diag::slash_path(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{InitOptions, init};

    /// A single-module project `proj` made by `scpm init`, with `extra` appended to its scpm.yaml.
    fn project(extra: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        init(&root, &InitOptions::default()).unwrap();
        let yaml = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
        fs::write(root.join(MODULE_FILE), yaml + extra).unwrap();
        (tmp, root)
    }

    #[test]
    fn the_module_moves_and_the_workspace_keys_keep_their_comments() {
        let (_tmp, root) = project(
            "\n# Versions, in one place.\ncatalog:\n  org.typelevel::cats-core: 2.13.0   # cats\n\n\
             repositories:\n- central\n\nide: {metals: true, primary: '3'}\n",
        );
        fs::write(root.join("README.md"), "# proj\n").unwrap();
        let report = to_workspace(&root, &ConvertOptions::default()).unwrap();
        assert_eq!((report.module.as_str(), report.module_dir.as_str()), ("proj", "modules/proj"));
        assert_eq!(report.variants, ["proj@jvm-3"]);
        assert_eq!(
            report.moved.iter().map(|m| (m.from.as_str(), m.to.as_str())).collect::<Vec<_>>(),
            [("src", "modules/proj/src")]
        );
        assert_eq!(report.created, ["modules/proj/scpm.yaml", WORKSPACE_FILE]);
        assert_eq!(report.workspace_keys, ["catalog", "repositories", "ide"]);
        assert_eq!(report.new_module_scala.as_deref(), Some("3.9.0"));

        let ws = fs::read_to_string(root.join(WORKSPACE_FILE)).unwrap();
        assert!(ws.contains("modules:\n  - 'modules/*'\n"), "{ws}");
        assert!(
            ws.contains("\n# Versions, in one place.\ncatalog:\n  org.typelevel::cats-core: 2.13.0   # cats\n"),
            "{ws}"
        );
        assert!(ws.contains("repositories:\n- central\n") && ws.contains("ide:\n  metals: true\n"), "{ws}");
        let module = fs::read_to_string(root.join("modules/proj").join(MODULE_FILE)).unwrap();
        assert!(module.starts_with("scala: 3.9.0\nmainClass: proj.Main\n"), "{module}");
        assert!(module.contains("# dependencies:\n") && module.contains("ide:\n  primary: '3'\n"), "{module}");
        assert!(!module.contains("catalog") && !module.contains("name:"), "{module}");

        assert!(!root.join(MODULE_FILE).exists() && !root.join("src").exists());
        assert!(root.join("modules/proj/src/main/scala/proj/Main.scala").is_file());
        assert!(root.join("README.md").is_file() && root.join(".gitignore").is_file(), "the project's files stay");
        let loaded = workspace::load(&root).unwrap();
        assert_eq!(loaded.modules[0].dir, "modules/proj");
        assert_eq!(loaded.config.ide.and_then(|i| i.metals), Some(true));
    }

    #[test]
    fn a_module_dir_without_a_parent_keeps_the_name() {
        let (_tmp, root) = project("sources: [app/scala]\n");
        fs::create_dir_all(root.join("app/scala")).unwrap();
        let opts = ConvertOptions { module_dir: Some("core".into()) };
        let report = to_workspace(&root.join("src"), &opts).unwrap();
        assert_eq!(report.moved.iter().map(|m| m.from.as_str()).collect::<Vec<_>>(), ["app", "src"]);
        let ws = fs::read_to_string(root.join(WORKSPACE_FILE)).unwrap();
        assert!(ws.contains("modules:\n  - 'core'\n"), "{ws}");
        let module = fs::read_to_string(root.join("core").join(MODULE_FILE)).unwrap();
        assert!(module.starts_with("name: 'proj'\n"), "{module}");
        assert_eq!(workspace::load(&root).unwrap().modules[0].name, "proj");
        assert!(root.join("core/app/scala").is_dir());
    }

    #[test]
    fn refusals_change_nothing() {
        let (_tmp, root) = project("");
        let before = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
        let refuse = |opts: &ConvertOptions| to_workspace(&root, opts).unwrap_err().to_string();
        for (dir, expect) in [
            ("../x", "inside the project"),
            ("/abs", "inside the project"),
            ("modules/../x", "inside the project"),
            (".scpm/x", "belongs to the project"),
            ("src/app", "can't move into"),
        ] {
            let err = refuse(&ConvertOptions { module_dir: Some(dir.into()) });
            assert!(err.contains(expect), "{dir}: {err}");
        }
        fs::create_dir_all(root.join("modules/proj")).unwrap();
        assert!(refuse(&ConvertOptions::default()).contains("already exists"));
        fs::remove_dir_all(root.join("modules")).unwrap();
        assert_eq!(fs::read_to_string(root.join(MODULE_FILE)).unwrap(), before);
        assert!(root.join("src").is_dir() && !root.join(WORKSPACE_FILE).exists());

        // The project root itself as a source directory can't move.
        let (_tmp, root) = project("resources: ['.']\n");
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("the project root itself"), "{err}");

        // An anchor shared between a workspace key and a module key: no line split.
        let (_tmp, root) =
            project("catalog: {org.typelevel::cats-core: &v 2.13.0}\ndependencies:\n  org.typelevel::cats-core: *v\n");
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("can't be split line by line"), "{err}");
        assert!(root.join("src").is_dir() && !root.join(WORKSPACE_FILE).exists());

        // Already a workspace.
        let (_tmp, root) = project("");
        to_workspace(&root, &ConvertOptions::default()).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("is already a workspace"), "{err}");
    }

    #[test]
    fn a_project_that_does_not_load_is_not_touched() {
        let (_tmp, root) = project("mainClass: [1]\n");
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err();
        assert!(matches!(err, ConvertError::Project(_)), "{err}");
        assert!(root.join("src").is_dir() && !root.join(WORKSPACE_FILE).exists());
    }
}
