//! `scpk convert workspace`: turns a single-module project into a workspace with that one
//! module, so more can be added.
//!
//! The module moves to `modules/<name>` (or `--module-dir`): its `scpk.yaml` and its source and
//! resource directories (`src/`, and any other directory its `sources`/`resources` name).
//! Everything else stays at the root: the lock, `.scpk/`, `.git`, READMEs. The workspace keys
//! of `scpk.yaml` (catalog, repositories, toolchain, lock, …) move into a new
//! `scpk-workspace.yaml` with their comments. The module keeps its name, so its variant ids,
//! build outputs and lock entries stay the same, and the lock stays fresh.
//!
//! Reload before returning. If validation fails, undo our changes and report any conflicts.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_yaml_ng::Value;

use scpk_fs::journal::{WriteError, Writer};
use scpk_model::config::{MODULE_FILE, WORKSPACE_FILE, WORKSPACE_IDE_KEYS, WORKSPACE_ONLY_KEYS};
use scpk_model::diag::{Diagnostic, Diagnostics};
use scpk_model::graph::Graph;
use scpk_model::workspace::{self, Workspace};
use scpk_model::yaml_blocks::{Blocks, parses_to, subset};

#[derive(Debug, Default)]
pub struct ConvertOptions {
    /// Where the module goes, relative to the root; default `modules/<name>`.
    pub module_dir: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertReport {
    /// The workspace root (the project's root, unchanged).
    #[serde(serialize_with = "scpk_model::diag::ser_path")]
    pub root: PathBuf,
    pub module: String,
    /// The module's new directory, relative to the root.
    pub module_dir: String,
    /// The `modules:` pattern the new workspace file lists: `<parent>/*`, or the directory itself
    /// when it has no parent.
    pub modules_pattern: String,
    pub variants: Vec<String>,
    /// Directories moved into the module's directory, relative to the root.
    pub moved: Vec<Move>,
    /// Files created, relative to the root.
    pub created: Vec<String>,
    /// Files removed, relative to the root (the old `scpk.yaml`).
    pub removed: Vec<String>,
    /// The top-level keys that went to `scpk-workspace.yaml`.
    pub workspace_keys: Vec<String>,
    /// The `--scala` a new module needs, since the workspace sets no default Scala version: the
    /// converted module's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_module_scala: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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
    #[error("the converted workspace does not load")]
    Invalid(Diagnostics),
}

impl ConvertError {
    /// Include incomplete rollback in the returned error so JSON clients see it too.
    pub(crate) fn rollback(mut self, writer: &mut Writer) -> Self {
        match &mut self {
            Self::Invalid(diags) | Self::Project(diags) => crate::rollback_diagnostics(writer, diags),
            Self::Io(message) | Self::Usage(message) => crate::rollback_message(writer, message),
        }
        self
    }
}

impl From<WriteError> for ConvertError {
    fn from(e: WriteError) -> Self {
        ConvertError::Io(e.0)
    }
}

/// Entries at the root that belong to the project, not to its module.
const ROOT_ONLY: &[&str] =
    &[".scpk", ".git", ".gitignore", ".bsp", ".idea", ".metals", "scpk-lock.yaml", MODULE_FILE, WORKSPACE_FILE];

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
    let pattern = modules_pattern(&module_dir);
    let (ws_text, module_text, workspace_keys) = split(&text, &module.name, &module_dir, &pattern)?;

    let mut w = Writer::default();
    let result = convert(&root, &module_dir, &entries, &ws_text, &module_text, &mut w).and_then(|()| {
        let loaded = workspace::load(&root).map_err(ConvertError::Invalid)?;
        Graph::build(&loaded).map_err(ConvertError::Invalid)?;
        same_module(&ws, &loaded)?;
        Ok(loaded)
    });
    let loaded = result.map_err(|e| e.rollback(&mut w))?;
    let rel = |p: &Path| slash(p.strip_prefix(&root).unwrap_or(p));
    Ok(ConvertReport {
        root: root.clone(),
        module: module.name.clone(),
        module_dir: slash(&module_dir),
        modules_pattern: pattern,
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
        warnings: loaded.warnings,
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
    let shown = slash(&dir);
    if shown.contains(['*', '?', '[', ']', '{', '}', '!', '\\']) {
        return Err(ConvertError::Usage(format!(
            "--module-dir {shown}: `*?[]{{}}!\\` are glob characters in `modules:`; choose a plain directory name"
        )));
    }
    let first = first_component(&dir);
    if root_only(&first) {
        return Err(ConvertError::Usage(format!("--module-dir {shown}: {first} belongs to the project")));
    }
    if root.join(&dir).symlink_metadata().is_ok() {
        return Err(ConvertError::Usage(format!(
            "{} already exists\n  help: pass --module-dir to put the module somewhere else",
            root.join(&dir).display()
        )));
    }
    // An existing parent may be a symlink: the module must still end up inside the project.
    let existing = root.join(&dir).ancestors().find(|a| a.exists()).map(Path::to_path_buf);
    let inside = existing.and_then(|a| a.canonicalize().ok()).is_some_and(|a| a.starts_with(root));
    if !inside {
        return Err(ConvertError::Usage(format!(
            "--module-dir {shown}: a directory on the way is a link out of the project"
        )));
    }
    Ok(dir)
}

/// Whether a root entry belongs to the project rather than its module (case-insensitively,
/// as on macOS and Windows).
fn root_only(name: &str) -> bool {
    ROOT_ONLY.iter().any(|r| r.eq_ignore_ascii_case(name))
}

/// The `modules:` pattern for the module's directory.
fn modules_pattern(module_dir: &Path) -> String {
    match module_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => format!("{}/*", slash(p)),
        None => slash(module_dir),
    }
}

/// The root entries that move with the module: `src/`, and the first directory of every source
/// and resource directory its variants use.
fn module_entries(ws: &Workspace, module_dir: &Path) -> Result<Vec<PathBuf>, ConvertError> {
    let listing: Vec<String> = fs::read_dir(&ws.root)
        .map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", ws.root.display())))?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    // The entry as the directory spells it: `Src/main/scala` finds `src` on a case-insensitive
    // filesystem, so it is moved (and put back) under its real name.
    // The filesystem may also fold Unicode normalization (APFS): when no name matches but the
    // path exists, the entry is the one that is the same file.
    let real = |name: &str| -> Result<Option<String>, ConvertError> {
        if let Some(e) = listing.iter().find(|e| *e == name) {
            return Ok(Some(e.clone()));
        }
        let path = ws.root.join(name);
        if !path.exists() {
            return Ok(None);
        }
        let same = listing.iter().find(|e| e.eq_ignore_ascii_case(name) || same_file(&path, &ws.root.join(e)));
        match same {
            Some(e) => Ok(Some(e.clone())),
            None => Err(ConvertError::Usage(format!(
                "{} exists, but under a name the directory listing doesn't show; rename it to `{name}` first",
                path.display()
            ))),
        }
    };
    let mut entries = BTreeSet::new();
    entries.extend(real("src")?);
    for v in ws.variants() {
        for dir in v.sources.iter().chain(&v.resources).chain(&v.test_sources).chain(&v.test_resources) {
            let Some(first) = normalized_first(dir) else {
                return Err(ConvertError::Usage(format!(
                    "the module reads `{}`, the project root itself, so it can't move to its own directory\n  \
                     help: put those files in a directory of their own first",
                    dir.display()
                )));
            };
            entries.extend(real(&first)?);
        }
    }
    let target_first = first_component(module_dir);
    for e in &entries {
        if root_only(e) || e.eq_ignore_ascii_case(&target_first) {
            return Err(ConvertError::Usage(format!(
                "the module's sources include {e}/, which can't move into {}\n  \
                 help: point `sources`/`resources` somewhere else first, or pass --module-dir",
                module_dir.display()
            )));
        }
    }
    for e in &entries {
        relative_links_stay_inside(&ws.root, Path::new(e), &entries)?;
    }
    Ok(entries.into_iter().map(PathBuf::from).collect())
}

/// Refuses a relative symlink at or under `entry` that points outside the moved entries: it
/// would point somewhere else once moved a level or two deeper.
fn relative_links_stay_inside(root: &Path, entry: &Path, moved: &BTreeSet<String>) -> Result<(), ConvertError> {
    let path = root.join(entry);
    let meta = path.symlink_metadata().map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        let target =
            fs::read_link(&path).map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", path.display())))?;
        if target.is_relative() {
            let resolved = normalized(&entry.parent().unwrap_or(Path::new("")).join(&target));
            let stays = resolved.and_then(|r| r.first().cloned()).is_some_and(|first| moved.contains(&first));
            if !stays {
                return Err(ConvertError::Usage(format!(
                    "{} is a relative link to {}, which would point elsewhere once the module moves\n  \
                     help: make it an absolute link, or move what it points to inside the module first",
                    slash(entry),
                    target.display()
                )));
            }
        } else if let Some(first) = moved_first(root, &target, moved) {
            // An absolute link into (or through) what moves would point at where it used to be.
            return Err(ConvertError::Usage(format!(
                "{} links to {}, through {first}/, which moves with the module\n  \
                 help: make it a relative link within {first}/, or link to where the files really are",
                slash(entry),
                target.display()
            )));
        }
    } else if meta.is_dir() {
        // A directory it can't read can't hold a link it could check; the move takes it as is.
        let Ok(children) = fs::read_dir(&path) else { return Ok(()) };
        for child in children.flatten() {
            relative_links_stay_inside(root, &entry.join(child.file_name()), moved)?;
        }
    }
    Ok(())
}

/// The moved entry an absolute link target goes through, if any: any prefix of it, as written
/// (`<root>/src/../data` goes through `src`) or resolved (a hop through another link into
/// `src`), inside a moved entry. Such a link would dangle once the entry moves.
fn moved_first(root: &Path, target: &Path, moved: &BTreeSet<String>) -> Option<String> {
    let roots = [Some(root.to_path_buf()), root.canonicalize().ok()];
    target.ancestors().find_map(|prefix| {
        [Some(prefix.to_path_buf()), prefix.canonicalize().ok()].iter().flatten().find_map(|p| {
            roots.iter().flatten().find_map(|r| match p.strip_prefix(r).ok()?.components().next()? {
                Component::Normal(first) => {
                    let first = first.to_string_lossy().into_owned();
                    moved.contains(&first).then_some(first)
                }
                _ => None,
            })
        })
    })
}

/// A root-relative path with `.` and `..` resolved, as its components; `None` if it leaves the
/// root.
fn normalized(path: &Path) -> Option<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts)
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

/// The new `scpk-workspace.yaml` and module `scpk.yaml`, split from the project's `scpk.yaml`
/// by top-level key with comments kept, and the keys that went to the workspace.
fn split(
    text: &str,
    name: &str,
    module_dir: &Path,
    pattern: &str,
) -> Result<(String, String, Vec<String>), ConvertError> {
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
    // A `!replace` tag on `ide` is looked through, and kept on both halves of a mixed one.
    let (ide_tag, ide_value) = match raw.get("ide") {
        Some(Value::Tagged(t)) if t.tag == "replace" => (Some(t.tag.clone()), Some(&t.value)),
        v => (None, v),
    };
    let ide = ide_value.and_then(Value::as_mapping);
    let ide_ws = ide.map_or(0, |m| m.keys().filter(|k| k.as_str().is_some_and(is_ws_ide)).count());
    let ide_len = ide.map_or(0, |m| m.len());
    let ide_whole_ws = ide_ws > 0 && ide_ws == ide_len;
    let ide_mixed = ide_ws > 0 && ide_ws < ide_len;
    let is_ws = |k: &str| WORKSPACE_ONLY_KEYS.contains(&k) || (k == "ide" && ide_whole_ws);
    let is_module = |k: &str| !is_ws(k) && !(k == "ide" && ide_mixed);

    let mut workspace_keys: Vec<String> = blocks.keys().filter(|k| is_ws(k)).map(str::to_string).collect();
    let mut ws_body = blocks.select(is_ws);
    let mut module_body = blocks.select(is_module);
    if !parses_to(&ws_body, &subset(&raw, is_ws)) || !parses_to(&module_body, &subset(&raw, is_module)) {
        return Err(ConvertError::Usage(format!(
            "{MODULE_FILE} can't be split line by line without changing a value; move the workspace keys by hand"
        )));
    }
    if ide_mixed {
        // An `ide` with keys of both files is split by value; comments inside it are lost.
        let ide = ide_value.expect("mixed");
        let tagged = |v: Value| match &ide_tag {
            Some(tag) => Value::Tagged(Box::new(serde_yaml_ng::value::TaggedValue { tag: tag.clone(), value: v })),
            None => v,
        };
        let mut ws_ide = serde_yaml_ng::Mapping::new();
        ws_ide.insert("ide".into(), tagged(subset(ide, is_ws_ide)));
        let mut module_ide = serde_yaml_ng::Mapping::new();
        module_ide.insert("ide".into(), tagged(subset(ide, |k| !is_ws_ide(k))));
        let yaml = |m| serde_yaml_ng::to_string(&Value::Mapping(m)).unwrap_or_default();
        // No blank line before it: a keep-chomped scalar (`|+`) ending the body would take it in.
        ws_body.push_str(&yaml(ws_ide));
        module_body.push_str(&yaml(module_ide));
        workspace_keys.push("ide".into());
    }

    let mut ws_text = format!(
        "# The workspace: settings shared by every module. Modules are the directories with an\n\
         # scpk.yaml that `modules:` matches.\n\
         modules:\n  - '{}'\n",
        pattern.replace('\'', "''")
    );
    let ws_body = without_document_start(&ws_body);
    let ws_body = ws_body.as_str();
    if !ws_body.is_empty() {
        ws_text.push('\n');
        ws_text.push_str(ws_body);
    }

    let mut module_text = String::new();
    // The module was named after the project's directory; keep that name in its new place.
    let named = raw.get("name").is_some();
    if !named && module_dir.file_name().is_none_or(|n| n.to_string_lossy() != name) {
        module_text.push_str(&format!("name: '{}'\n", name.replace('\'', "''")));
    }
    module_text.push_str(&without_document_start(&module_body));
    // Keep a CRLF file CRLF: the lines written here use `\n`.
    if text.contains("\r\n") {
        let crlf = |s: String| s.replace("\r\n", "\n").replace('\n', "\r\n");
        (ws_text, module_text) = (crlf(ws_text), crlf(module_text));
    }
    // Every key the old file had must have the same value in the file it went to.
    if !holds(&ws_text, &subset(&raw, is_ws)) || !holds(&module_text, &subset(&raw, is_module)) {
        return Err(ConvertError::Usage(format!(
            "{MODULE_FILE} can't be split line by line without changing a value; move the workspace keys by hand"
        )));
    }
    Ok((ws_text, module_text, workspace_keys))
}

/// Whether `text` parses to a mapping that has every entry of `expected` with the same value.
fn holds(text: &str, expected: &Value) -> bool {
    let Ok(parsed) = serde_yaml_ng::from_str::<Value>(text) else { return false };
    let empty = serde_yaml_ng::Mapping::new();
    let parsed = parsed.as_mapping().unwrap_or(&empty);
    expected.as_mapping().is_some_and(|m| m.iter().all(|(k, v)| parsed.get(k) == Some(v)))
}

/// `body` without leading blank lines and a leading `---` (the original file's document start
/// travels with its first key, which may land after other lines in the new file).
fn without_document_start(body: &str) -> String {
    let body = body.trim_start_matches(['\n', '\r']);
    let mut out = String::new();
    let mut before_content = true;
    for line in body.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        // `--- ` may carry a comment; nothing else can follow it in a block mapping. Comments
        // above it stay.
        if before_content && (text == "---" || text.starts_with("--- ")) {
            before_content = false;
            continue;
        }
        if !(text.trim().is_empty() || text.starts_with('#')) {
            before_content = false;
        }
        out.push_str(line);
    }
    out.trim_start_matches(['\n', '\r']).to_string()
}

/// Whether two paths are the same directory entry (same device and inode on Unix), without
/// following symlinks: a link to a directory is not that directory.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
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
    // Both new files exist before the old one goes, so a process that dies part way never
    // leaves the workspace keys nowhere.
    w.write(&target.join(MODULE_FILE), module_text)?;
    w.write(&root.join(WORKSPACE_FILE), ws_text)?;
    w.remove_file(&root.join(MODULE_FILE))?;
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
    scpk_model::diag::slash_path(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{InitOptions, init};

    /// A single-module project `proj` made by `scpk init`, with `extra` appended to its scpk.yaml.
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
        assert_eq!(report.created, ["modules/proj/scpk.yaml", WORKSPACE_FILE]);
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
            (".scpk/x", "belongs to the project"),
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
    fn crlf_a_document_start_and_quotes_in_the_module_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        fs::create_dir_all(root.join("src/main/scala")).unwrap();
        fs::write(root.join(MODULE_FILE), "---\r\ncatalog:\r\n  a:b: '1.0'\r\nscala: 3.9.0\r\n").unwrap();
        let opts = ConvertOptions { module_dir: Some("it's/p".into()) };
        let report = to_workspace(&root, &opts).unwrap();
        assert_eq!(report.modules_pattern, "it's/*");
        let ws = fs::read_to_string(root.join(WORKSPACE_FILE)).unwrap();
        assert!(ws.contains("modules:\r\n  - 'it''s/*'\r\n\r\ncatalog:\r\n"), "{ws:?}");
        assert!(!ws.contains("---") && !ws.replace("\r\n", "").contains('\n'), "{ws:?}");
        let module = fs::read_to_string(root.join("it's/p").join(MODULE_FILE)).unwrap();
        assert_eq!(module, "scala: 3.9.0\r\n");
        assert_eq!(workspace::load(&root).unwrap().modules[0].dir, "it's/p");
    }

    #[test]
    fn a_kept_scalar_at_the_end_keeps_its_value_next_to_a_split_ide() {
        let (_tmp, root) = project("ide: {metals: true, primary: '3'}\nenv:\n  TEXT: |+\n    hello\n");
        to_workspace(&root, &ConvertOptions::default()).unwrap();
        let loaded = workspace::load(&root).unwrap();
        assert_eq!(loaded.modules[0].variants[0].env["TEXT"], "hello\n");
        assert_eq!(loaded.config.ide.and_then(|i| i.metals), Some(true));
    }

    #[test]
    fn glob_characters_and_reserved_names_in_any_case_are_refused() {
        let (_tmp, root) = project("");
        for dir in ["m[1]/x", "a*/x", ".GIT/x", ".Scpk/x"] {
            let err = to_workspace(&root, &ConvertOptions { module_dir: Some(dir.into()) }).unwrap_err().to_string();
            assert!(err.contains("glob characters") || err.contains("belongs to the project"), "{dir}: {err}");
        }
        assert!(root.join(MODULE_FILE).is_file() && !root.join(WORKSPACE_FILE).exists());
    }

    #[test]
    fn a_differently_cased_source_dir_moves_under_its_real_name() {
        let (_tmp, root) = project("sources: [Src/main/scala]\n");
        if !root.join("SRC").exists() {
            return; // a case-sensitive filesystem: `Src` is another directory, and missing
        }
        let report = to_workspace(&root, &ConvertOptions::default()).unwrap();
        assert_eq!(report.moved.iter().map(|m| m.from.as_str()).collect::<Vec<_>>(), ["src"]);
        let names: Vec<String> = fs::read_dir(root.join("modules/proj"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"src".to_string()), "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn relative_links_out_of_the_module_are_refused() {
        use std::os::unix::fs::symlink;
        let (_tmp, root) = project("");
        fs::create_dir_all(root.join("data")).unwrap();
        symlink("../../../data", root.join("src/main/resources")).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("src/main/resources is a relative link"), "{err}");
        assert!(root.join(MODULE_FILE).is_file() && root.join("src").is_dir());

        // Links that stay inside what moves, and absolute links, are fine.
        fs::remove_file(root.join("src/main/resources")).unwrap();
        symlink("scala", root.join("src/main/also-scala")).unwrap();
        symlink(root.join("data"), root.join("src/main/abs")).unwrap();
        to_workspace(&root, &ConvertOptions::default()).unwrap();
        assert!(root.join("modules/proj/src/main/also-scala/proj/Main.scala").is_file());

        // An absolute link into what moves.
        let (_tmp, root) = project("");
        symlink(root.join("src/main/scala"), root.join("src/main/alias")).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("src/main/alias links to") && err.contains("through src/"), "{err}");
        assert!(root.join(MODULE_FILE).is_file());
        // One that only passes through what moves, or reaches it through another link.
        fs::remove_file(root.join("src/main/alias")).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        symlink(root.join("src/../data"), root.join("src/main/resources")).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("src/main/resources links to"), "{err}");
        fs::remove_file(root.join("src/main/resources")).unwrap();
        symlink(root.join("src"), root.join("hop")).unwrap();
        symlink(root.join("hop/../data"), root.join("src/main/resources")).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("src/main/resources links to"), "{err}");
        // A link straight to what stays is fine.
        fs::remove_file(root.join("src/main/resources")).unwrap();
        fs::remove_file(root.join("hop")).unwrap();
        symlink(root.join("data"), root.join("src/main/resources")).unwrap();
        to_workspace(&root, &ConvertOptions::default()).unwrap();

        // A module dir under a link that leaves the project.
        let (tmp, root) = project("");
        fs::create_dir(tmp.path().join("elsewhere")).unwrap();
        symlink(tmp.path().join("elsewhere"), root.join("modules")).unwrap();
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err().to_string();
        assert!(err.contains("a link out of the project"), "{err}");
    }

    #[test]
    fn a_comment_above_the_document_start_stays_and_the_marker_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(MODULE_FILE), "# header\n---\nrepositories:\n  - central\nscala: 3.9.0\n").unwrap();
        to_workspace(&root, &ConvertOptions::default()).unwrap();
        let ws = fs::read_to_string(root.join(WORKSPACE_FILE)).unwrap();
        assert!(ws.contains("\n# header\nrepositories:\n") && !ws.contains("---"), "{ws}");
    }

    #[test]
    fn a_source_dir_spelt_in_another_unicode_form_moves_under_its_own_name() {
        let (_tmp, root) = project("sources: [src/main/scala, \"caf\u{e9}/scala\"]\n");
        let nfd = "cafe\u{301}";
        fs::create_dir_all(root.join(nfd).join("scala")).unwrap();
        let report = to_workspace(&root, &ConvertOptions::default());
        if !root.join("caf\u{e9}").exists() && !root.join("modules/proj/caf\u{e9}").exists() {
            // A filesystem that keeps the two forms apart: the configured directory is missing,
            // and the other one isn't the module's.
            assert!(report.is_ok() && root.join(nfd).exists());
            return;
        }
        let report = report.unwrap();
        assert_eq!(report.moved.iter().map(|m| m.from.as_str()).collect::<Vec<_>>(), [nfd, "src"]);
        assert!(root.join("modules/proj").join(nfd).join("scala").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_source_dir_is_not_taken_for_it() {
        let (_tmp, root) = project("sources: [src/main/scala, \"caf\u{e9}/scala\"]\n");
        let nfd = "cafe\u{301}";
        fs::create_dir_all(root.join(nfd).join("scala")).unwrap();
        std::os::unix::fs::symlink(root.join(nfd), root.join("aaa")).unwrap();
        if !root.join("caf\u{e9}").exists() {
            return; // the two forms are different names here
        }
        let report = to_workspace(&root, &ConvertOptions::default()).unwrap();
        assert_eq!(report.moved.iter().map(|m| m.from.as_str()).collect::<Vec<_>>(), [nfd, "src"]);
        assert!(root.join("aaa").symlink_metadata().is_ok(), "the link stays at the root");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_moves_with_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores mode 000 permissions.
        if unsafe { libc::geteuid() == 0 } {
            return;
        }
        struct Restore(Vec<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for p in &self.0 {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
                }
            }
        }
        let (_tmp, root) = project("");
        let private = root.join("src/private");
        let moved = root.join("modules/proj/src/private");
        fs::create_dir(&private).unwrap();
        let _guard = Restore(vec![private.clone(), moved.clone()]);
        fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&private).is_ok() {
            return;
        }
        let report = to_workspace(&root, &ConvertOptions::default()).unwrap();
        assert!(moved.is_dir(), "moved unreadable directory");
        assert!(report.warnings.iter().any(|w| w.contains("modules/proj/src/private")), "{:?}", report.warnings);
    }

    #[test]
    fn a_project_that_does_not_load_is_not_touched() {
        let (_tmp, root) = project("mainClass: [1]\n");
        let err = to_workspace(&root, &ConvertOptions::default()).unwrap_err();
        assert!(matches!(err, ConvertError::Project(_)), "{err}");
        assert!(root.join("src").is_dir() && !root.join(WORKSPACE_FILE).exists());
    }
}
