//! `scpk convert testkit`: extract shared test helpers from a module using `workspace:test`
//! into a regular `<module>-testkit` module, rewriting `workspace:test` edges to `workspace:*`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use indexmap::IndexMap;
use serde::Serialize;

use crate::convert::{ConvertError, Move};
use crate::import::render::render_module_yaml_with_header;
use scpk_fs::journal::Writer;
use scpk_model::config::{DepSpec, MODULE_FILE, ModuleFile, WORKSPACE_FILE};
use scpk_model::diag::slash_path;
use scpk_model::graph::Graph;
use scpk_model::version::{Ver, VersionSpec};
use scpk_model::workspace::{self, Module, Scope, Workspace, valid_module_name};
use scpk_model::yaml_edit;

#[derive(Debug, Default, Clone)]
pub struct ExtractTestkitOptions {
    /// Module to extract shared test helpers from.
    pub module: String,
    /// Name for the new testkit module (default: `<module>-testkit`).
    pub name: Option<String>,
    /// Directory for the new testkit module, relative to workspace root (default: sibling `<name>`).
    pub dir: Option<String>,
    /// Explicit test files or directories to move into the testkit module.
    pub files: Vec<String>,
    /// Move every test source and test resource file into the testkit module.
    pub all: bool,
    /// Show the extraction plan without writing or moving any files.
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractTestkitReport {
    #[serde(serialize_with = "scpk_model::diag::ser_path")]
    pub root: PathBuf,
    pub dry_run: bool,
    pub source_module: String,
    pub testkit_module: String,
    pub testkit_dir: String,
    pub files_moved: Vec<Move>,
    pub files_kept: Vec<String>,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub rewritten_dependents: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Result of applying a testkit extraction before optional post-convert install / IDE refresh.
/// Call [`Self::finish`] once post-extraction steps succeed, or [`Self::rollback`] if they fail.
pub struct StagedTestkit {
    pub report: ExtractTestkitReport,
    pub workspace: Option<(Workspace, Graph)>,
    writer: Writer,
    prune_dir: Option<PathBuf>,
}

impl StagedTestkit {
    pub fn finish(self) -> ExtractTestkitReport {
        if let Some(dir) = &self.prune_dir {
            prune_empty_dirs(dir);
        }
        self.report
    }

    pub fn rollback(mut self) -> Vec<scpk_fs::journal::WriteError> {
        self.writer.undo_checked()
    }
}

const ROOT_ONLY: &[&str] = &[".scpk", ".git", ".gitignore", ".bsp", ".idea", ".metals", "scpk-lock.yaml"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum AssetKind {
    ScalaSource,
    JavaSource,
    Resource,
}

#[derive(Debug, Clone)]
struct TestAsset {
    rel_src: String,
    rel_dest: String,
    kind: AssetKind,
}

#[derive(Debug, Default)]
struct FileSummary {
    symbols: Vec<String>,
    is_concrete_suite: bool,
    text: String,
}

/// Extracts shared test helpers from a module into a dedicated testkit module, returning a
/// [`StagedTestkit`] so callers can run post-convert install/IDE refresh before finalizing or
/// rolling back on failure.
pub fn extract_testkit_staged(start: &Path, opts: &ExtractTestkitOptions) -> Result<StagedTestkit, ConvertError> {
    let (root, workspace_file) = workspace::find_root(start).map_err(ConvertError::Project)?;
    if workspace_file.is_none() {
        return Err(ConvertError::Usage(format!(
            "{} is a single-module project; `scpk convert testkit` requires a multi-module workspace\n  \
             help: run `scpk convert workspace` first if you want to split it into modules",
            root.display()
        )));
    }

    let ws = workspace::load(&root).map_err(ConvertError::Project)?;
    let _graph = Graph::build(&ws).map_err(ConvertError::Project)?;

    let source_mod = ws.module(&opts.module).ok_or_else(|| {
        let available: Vec<&str> = ws.modules.iter().map(|m| m.name.as_str()).collect();
        ConvertError::Usage(format!("unknown module `{}` (available: {})", opts.module, available.join(", ")))
    })?;

    let testkit_name = opts.name.clone().unwrap_or_else(|| format!("{}-testkit", source_mod.name));
    if !valid_module_name(&testkit_name) || testkit_name.contains(':') {
        return Err(ConvertError::Usage(format!(
            "invalid testkit module name `{testkit_name}`: use letters, digits, `-`, `_`, or `.`"
        )));
    }
    if ws.module(&testkit_name).is_some() {
        return Err(ConvertError::Usage(format!(
            "module `{testkit_name}` already exists in this workspace\n  help: pass --name <other> to choose a different name"
        )));
    }

    let testkit_dir = resolve_testkit_dir(&root, &source_mod.dir, opts.dir.as_deref(), &testkit_name)?;

    let source_manifest_rel = workspace::module_file(source_mod);
    let source_manifest_abs = root.join(&source_manifest_rel);
    let source_manifest_text = fs::read_to_string(&source_manifest_abs)
        .map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", source_manifest_abs.display())))?;
    let source_raw =
        ws.parse_module_declarations(&source_manifest_rel, &source_manifest_text).map_err(ConvertError::Project)?;

    // Reject if the source module itself depends on an upstream via `workspace:test`:
    // downstream modules transitively rely on that upstream's tests, so extract bottom-up first.
    if let Some(upstream_test_dep) = first_workspace_test_dep(&source_raw) {
        return Err(ConvertError::Usage(format!(
            "cannot extract testkit from `{}` while it depends on `{upstream_test_dep}` with `workspace:test`\n  \
             help: extract `{upstream_test_dep}` first with `scpk convert testkit {upstream_test_dep}`, then re-run this command",
            source_mod.name
        )));
    }

    // Collect downstream modules whose manifests reference `source_mod` with `workspace:test`.
    let mut dependents: Vec<(&Module, PathBuf, String, ModuleFile)> = Vec::new();
    for m in &ws.modules {
        if m.name == source_mod.name {
            continue;
        }
        let rel = workspace::module_file(m);
        let abs = root.join(&rel);
        let text =
            fs::read_to_string(&abs).map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", abs.display())))?;
        let parsed = ws.parse_module_declarations(&rel, &text).map_err(ConvertError::Project)?;
        if has_workspace_test_dep(&parsed, &source_mod.name) {
            dependents.push((m, rel, text, parsed));
        }
    }

    let mut warnings = Vec::new();
    if dependents.is_empty() {
        warnings.push(format!(
            "no modules currently depend on `{}` with `workspace:test`; creating `{testkit_name}` anyway",
            source_mod.name
        ));
    }

    let assets = collect_test_assets(&root, source_mod, &testkit_dir)?;
    let selected_indices = select_assets(&root, source_mod, &assets, &dependents, opts, &mut warnings)?;

    let mut files_moved: Vec<Move> = Vec::new();
    let mut files_kept: Vec<String> = Vec::new();
    let mut moved_src_count = 0usize;
    let total_src_count = assets.iter().filter(|a| a.kind != AssetKind::Resource).count();
    for (idx, asset) in assets.iter().enumerate() {
        if selected_indices.contains(&idx) {
            if asset.kind != AssetKind::Resource {
                moved_src_count += 1;
            }
            files_moved.push(Move { from: asset.rel_src.clone(), to: asset.rel_dest.clone() });
        } else {
            files_kept.push(asset.rel_src.clone());
        }
    }
    let kept_sources_exist = moved_src_count < total_src_count;

    // Build `<testkit_dir>/scpk.yaml`.
    let testkit_module_file = build_testkit_module_file(&ws, source_mod, &source_raw, &testkit_name, &testkit_dir)?;
    let testkit_yaml = render_module_yaml_with_header(&testkit_module_file, None);
    let testkit_manifest_rel = slash_path(&Path::new(&testkit_dir).join(MODULE_FILE));

    // Plan edits to `scpk-workspace.yaml` (append `testkit_dir` only if existing `modules:` globs don't match).
    let ws_yaml_rel = PathBuf::from(WORKSPACE_FILE);
    let ws_yaml_abs = root.join(&ws_yaml_rel);
    let ws_text = fs::read_to_string(&ws_yaml_abs)
        .map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", ws_yaml_abs.display())))?;
    let ws_edit = if matches_module_globs(&ws.config.modules, &testkit_dir) {
        None
    } else {
        Some(
            yaml_edit::append_sequence_item(&ws_text, "modules", &testkit_dir)
                .map_err(|e| ConvertError::Io(format!("cannot update {WORKSPACE_FILE}: {e}")))?,
        )
    };

    // Plan edits to `<source_mod>/scpk.yaml`.
    let source_edit = plan_source_manifest_edit(&source_manifest_text, &source_raw, &testkit_name, kept_sources_exist)
        .map_err(|e| ConvertError::Io(format!("cannot update {}: {e}", source_manifest_rel.display())))?;

    // Plan edits to every downstream dependent's `scpk.yaml`.
    let mut dependent_edits: Vec<(PathBuf, String, String)> = Vec::new();
    let mut rewritten_dependents: Vec<String> = Vec::new();
    for (dep_mod, rel, text, parsed) in &dependents {
        if testkit_name == "bundles"
            && dep_mod.variants.iter().any(|v| {
                v.workspace_dependencies.iter().any(|edge| edge.test && edge.module == source_mod.name)
                    && v.bundle_selections.contains_key(&Scope::Test)
            })
        {
            return Err(ConvertError::Usage(format!(
                "cannot replace `testDependencies.bundles` in {} with a testkit dependency. Choose a different --name",
                rel.display()
            )));
        }
        let updated = rewrite_dependent_manifest(text, parsed, &source_mod.name, &testkit_name)
            .map_err(|e| ConvertError::Io(format!("cannot update {}: {e}", rel.display())))?;
        if updated != *text {
            dependent_edits.push((rel.clone(), updated, dep_mod.name.clone()));
            rewritten_dependents.push(dep_mod.name.clone());
        }
    }

    let created = vec![testkit_manifest_rel.clone()];
    let mut updated = Vec::new();
    if ws_edit.is_some() {
        updated.push(WORKSPACE_FILE.to_string());
    }
    if source_edit != source_manifest_text {
        updated.push(slash_path(&source_manifest_rel));
    }
    for (rel, _, _) in &dependent_edits {
        updated.push(slash_path(rel));
    }

    if opts.dry_run {
        return Ok(StagedTestkit {
            report: ExtractTestkitReport {
                root,
                dry_run: true,
                source_module: source_mod.name.clone(),
                testkit_module: testkit_name,
                testkit_dir,
                files_moved,
                files_kept,
                created,
                updated,
                rewritten_dependents,
                warnings,
            },
            workspace: None,
            writer: Writer::default(),
            prune_dir: None,
        });
    }

    // Apply all file writes and moves under a rollback-capable journal.
    let mut w = Writer::default();
    let apply_res = (|| -> Result<(Workspace, Graph), ConvertError> {
        w.write(&root.join(&testkit_manifest_rel), &testkit_yaml)?;
        for mv in &files_moved {
            let from_abs = root.join(&mv.from);
            let to_abs = root.join(&mv.to);
            if let Some(parent) = to_abs.parent() {
                w.create_dir_all(parent)?;
            }
            w.rename(&from_abs, &to_abs)?;
        }
        if let Some(ref next_ws) = ws_edit {
            w.write_or_replace(&ws_yaml_abs, next_ws)?;
        }
        if source_edit != source_manifest_text {
            w.write_or_replace(&source_manifest_abs, &source_edit)?;
        }
        for (rel, next_text, _) in &dependent_edits {
            w.write_or_replace(&root.join(rel), next_text)?;
        }
        let loaded = workspace::load(&root).map_err(ConvertError::Invalid)?;
        let loaded_graph = Graph::build(&loaded).map_err(ConvertError::Invalid)?;
        Ok((loaded, loaded_graph))
    })();

    let (loaded, loaded_graph) = apply_res.map_err(|e| e.rollback(&mut w))?;

    let prune_dir = root.join(&source_mod.dir).join("src/test");

    Ok(StagedTestkit {
        report: ExtractTestkitReport {
            root,
            dry_run: false,
            source_module: source_mod.name.clone(),
            testkit_module: testkit_name,
            testkit_dir,
            files_moved,
            files_kept,
            created,
            updated,
            rewritten_dependents,
            warnings,
        },
        workspace: Some((loaded, loaded_graph)),
        writer: w,
        prune_dir: Some(prune_dir),
    })
}

fn first_workspace_test_dep(mf: &ModuleFile) -> Option<String> {
    let check_map = |map: &IndexMap<String, DepSpec>| {
        map.iter().find_map(|(k, spec)| {
            matches!(spec.version().and_then(|v| VersionSpec::parse(v.as_str()).ok()), Some(VersionSpec::Workspace { range }) if range == "test")
                .then(|| k.clone())
        })
    };
    check_map(&mf.test_dependencies).or_else(|| mf.variants.values().find_map(|v| check_map(&v.test_dependencies)))
}

fn has_workspace_test_dep(mf: &ModuleFile, target: &str) -> bool {
    let has_in = |map: &IndexMap<String, DepSpec>| {
        map.get(target).is_some_and(|spec| {
            matches!(spec.version().and_then(|v| VersionSpec::parse(v.as_str()).ok()), Some(VersionSpec::Workspace { range }) if range == "test")
        })
    };
    has_in(&mf.test_dependencies) || mf.variants.values().any(|v| has_in(&v.test_dependencies))
}

fn resolve_testkit_dir(root: &Path, source_dir: &str, given: Option<&str>, name: &str) -> Result<String, ConvertError> {
    let default_dir = if source_dir == "." {
        PathBuf::from(name)
    } else {
        match Path::new(source_dir).parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => parent.join(name),
            None => PathBuf::from(name),
        }
    };
    let dir = given.map(PathBuf::from).unwrap_or(default_dir);
    let normal = dir.components().all(|c| matches!(c, Component::Normal(_))) && dir.components().next().is_some();
    let shown = slash_path(&dir);
    if !normal {
        return Err(ConvertError::Usage(format!(
            "--module-dir {shown}: give a relative directory inside the workspace (e.g. modules/{name})"
        )));
    }
    if shown.contains(['*', '?', '[', ']', '{', '}', '!', '\\']) {
        return Err(ConvertError::Usage(format!(
            "--module-dir {shown}: `*?[]{{}}!\\` are glob characters in `modules:`; choose a plain directory name"
        )));
    }
    let first = dir.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
    if ROOT_ONLY.iter().any(|r| r.eq_ignore_ascii_case(&first)) {
        return Err(ConvertError::Usage(format!("--module-dir {shown}: `{first}` belongs to the workspace tooling")));
    }
    if root.join(&dir).symlink_metadata().is_ok() {
        return Err(ConvertError::Usage(format!(
            "{} already exists\n  help: pass --module-dir <path> to choose a different directory",
            shown
        )));
    }
    let existing = root.join(&dir).ancestors().find(|a| a.exists()).map(Path::to_path_buf);
    let inside = existing.and_then(|a| a.canonicalize().ok()).is_some_and(|a| a.starts_with(root));
    if !inside {
        return Err(ConvertError::Usage(format!("--module-dir {shown}: path resolves outside the workspace")));
    }
    Ok(shown)
}

fn matches_module_globs(patterns: &[String], dir: &str) -> bool {
    let mut include = GlobSetBuilder::new();
    let mut exclude = GlobSetBuilder::new();
    for pattern in patterns {
        let (negated, pat) = match pattern.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, pattern.as_str()),
        };
        let pat = pat.trim_start_matches("./").trim_end_matches('/');
        if let Ok(glob) = GlobBuilder::new(pat).literal_separator(true).build() {
            if negated {
                exclude.add(glob);
            } else {
                include.add(glob);
            }
        }
    }
    let (inc, exc): (GlobSet, GlobSet) = (include.build().unwrap_or_default(), exclude.build().unwrap_or_default());
    inc.is_match(dir) && !exc.is_match(dir)
}

fn collect_test_assets(root: &Path, source_mod: &Module, testkit_dir: &str) -> Result<Vec<TestAsset>, ConvertError> {
    let mut src_roots = BTreeSet::new();
    let mut res_roots = BTreeSet::new();
    for v in &source_mod.variants {
        for d in &v.test_sources {
            src_roots.insert(d.clone());
        }
        for d in &v.test_resources {
            res_roots.insert(d.clone());
        }
    }

    let mod_rel = Path::new(&source_mod.dir);
    let mut assets: BTreeMap<String, TestAsset> = BTreeMap::new();

    for src_root in &src_roots {
        let abs_root = root.join(src_root);
        if !abs_root.is_dir() {
            continue;
        }
        for entry in ignore::WalkBuilder::new(&abs_root).standard_filters(false).hidden(true).build().flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p.extension().and_then(|e| e.to_str());
            let kind = match ext {
                Some("scala") => AssetKind::ScalaSource,
                Some("java") => AssetKind::JavaSource,
                _ => continue,
            };
            let rel_ws = slash_path(p.strip_prefix(root).unwrap_or(p));
            let rel_dest = dest_path_for(root, mod_rel, src_root, p, &kind, testkit_dir);
            assets.entry(rel_ws.clone()).or_insert(TestAsset { rel_src: rel_ws, rel_dest, kind });
        }
    }

    for res_root in &res_roots {
        let abs_root = root.join(res_root);
        if !abs_root.is_dir() {
            continue;
        }
        for entry in ignore::WalkBuilder::new(&abs_root).standard_filters(false).hidden(true).build().flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let rel_ws = slash_path(p.strip_prefix(root).unwrap_or(p));
            let rel_dest = dest_path_for(root, mod_rel, res_root, p, &AssetKind::Resource, testkit_dir);
            assets.entry(rel_ws.clone()).or_insert(TestAsset { rel_src: rel_ws, rel_dest, kind: AssetKind::Resource });
        }
    }

    Ok(assets.into_values().collect())
}

fn dest_path_for(
    root: &Path,
    mod_rel: &Path,
    configured_root: &Path,
    abs_file: &Path,
    kind: &AssetKind,
    testkit_dir: &str,
) -> String {
    let rel_from_ws = abs_file.strip_prefix(root).unwrap_or(abs_file);
    let rel_from_mod =
        if mod_rel == Path::new(".") { rel_from_ws } else { rel_from_ws.strip_prefix(mod_rel).unwrap_or(rel_from_ws) };
    if let Ok(under_test) = rel_from_mod.strip_prefix("src/test") {
        return slash_path(&Path::new(testkit_dir).join("src/main").join(under_test));
    }
    let rel_inside = abs_file.strip_prefix(root.join(configured_root)).unwrap_or(rel_from_mod);
    let sub = match kind {
        AssetKind::ScalaSource => "src/main/scala",
        AssetKind::JavaSource => "src/main/java",
        AssetKind::Resource => "src/main/resources",
    };
    slash_path(&Path::new(testkit_dir).join(sub).join(rel_inside))
}

fn select_assets(
    root: &Path,
    source_mod: &Module,
    assets: &[TestAsset],
    dependents: &[(&Module, PathBuf, String, ModuleFile)],
    opts: &ExtractTestkitOptions,
    warnings: &mut Vec<String>,
) -> Result<BTreeSet<usize>, ConvertError> {
    if opts.all {
        return Ok((0..assets.len()).collect());
    }
    if !opts.files.is_empty() {
        let mut selected = BTreeSet::new();
        for raw in &opts.files {
            let norm = raw.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
            let from_mod = if source_mod.dir == "." {
                norm.clone()
            } else {
                format!("{}/{}", source_mod.dir.trim_end_matches('/'), norm)
            };
            let mut matched = false;
            for (idx, a) in assets.iter().enumerate() {
                if a.rel_src == norm
                    || a.rel_src == from_mod
                    || a.rel_src.starts_with(&format!("{norm}/"))
                    || a.rel_src.starts_with(&format!("{from_mod}/"))
                {
                    selected.insert(idx);
                    matched = true;
                }
            }
            if !matched {
                return Err(ConvertError::Usage(format!(
                    "--file `{raw}` does not match any test source or test resource in `{}`",
                    source_mod.name
                )));
            }
        }
        return Ok(selected);
    }

    let source_indices: Vec<usize> =
        assets.iter().enumerate().filter(|(_, a)| a.kind != AssetKind::Resource).map(|(i, _)| i).collect();
    if source_indices.is_empty() {
        // Only test resources or nothing at all.
        return Ok((0..assets.len()).collect());
    }

    let mut summaries: BTreeMap<usize, FileSummary> = BTreeMap::new();
    for &idx in &source_indices {
        let text = fs::read_to_string(root.join(&assets[idx].rel_src))
            .map_err(|e| ConvertError::Io(format!("cannot read {}: {e}", assets[idx].rel_src)))?;
        let summary = analyze_source(&assets[idx].rel_src, &assets[idx].kind, text);
        summaries.insert(idx, summary);
    }

    // Collect stripped source texts from downstream dependent test directories so matches inside
    // comments or string literals don't trigger false positives.
    let mut downstream_texts: Vec<(String, String)> = Vec::new();
    for (dep_mod, _, _, _) in dependents {
        for v in &dep_mod.variants {
            for dir in &v.test_sources {
                let abs = root.join(dir);
                if !abs.is_dir() {
                    continue;
                }
                for entry in ignore::WalkBuilder::new(&abs).standard_filters(false).hidden(true).build().flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension().is_some_and(|e| e == "scala" || e == "java")
                        && let Ok(t) = fs::read_to_string(p)
                    {
                        downstream_texts.push((dep_mod.name.clone(), strip_comments_and_strings(&t)));
                    }
                }
            }
        }
    }

    let mut selected = BTreeSet::new();
    for (&idx, summary) in &summaries {
        let referring_dep = if summary.symbols.is_empty() {
            None
        } else {
            downstream_texts
                .iter()
                .find(|(_, code)| summary.symbols.iter().any(|sym| contains_ident(code, sym)))
                .map(|(name, _)| name.as_str())
        };
        if !summary.is_concrete_suite {
            selected.insert(idx);
        } else if let Some(dep_name) = referring_dep {
            warnings.push(format!(
                "kept `{}` in `{}` because it looks like a concrete test suite (even though `{dep_name}` \
                 references `{}`); pass --file {} if downstream tests intentionally extend or import it",
                assets[idx].rel_src,
                source_mod.name,
                summary.symbols.join("/"),
                assets[idx].rel_src
            ));
        }
    }

    // Fixed-point closure: if a selected helper file references symbols defined in another non-suite
    // file of `source_mod`, include that helper file too so `testkit` stays self-contained.
    let stripped_self: BTreeMap<usize, String> =
        summaries.iter().map(|(&i, s)| (i, strip_comments_and_strings(&s.text))).collect();
    loop {
        let mut added = false;
        let current: Vec<usize> = selected.iter().copied().collect();
        for &other_idx in &source_indices {
            if selected.contains(&other_idx) || summaries[&other_idx].is_concrete_suite {
                continue;
            }
            let syms = &summaries[&other_idx].symbols;
            if syms.is_empty() {
                continue;
            }
            let needed = current.iter().any(|&sel| syms.iter().any(|sym| contains_ident(&stripped_self[&sel], sym)));
            if needed {
                selected.insert(other_idx);
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    if selected.is_empty() {
        let list: Vec<&str> = source_indices.iter().map(|&i| assets[i].rel_src.as_str()).collect();
        return Err(ConvertError::Usage(format!(
            "all test files in `{}` look like standalone test suites ({}); none were automatically classified as shared helpers\n  \
             help: pass --file <path> to pick specific files or --all to move all test files",
            source_mod.name,
            list.join(", ")
        )));
    }

    let resource_indices: Vec<usize> =
        assets.iter().enumerate().filter(|(_, a)| a.kind == AssetKind::Resource).map(|(i, _)| i).collect();
    if !resource_indices.is_empty() {
        if selected.len() == source_indices.len() {
            selected.extend(resource_indices);
        } else {
            warnings.push(format!(
                "kept {} test resource file(s) in `{}` because some test suites stay in `{}`; pass --file to move shared resources too",
                resource_indices.len(),
                source_mod.name,
                source_mod.name
            ));
        }
    }

    Ok(selected)
}

fn analyze_source(path: &str, kind: &AssetKind, text: String) -> FileSummary {
    let mut symbols = Vec::new();
    let mut has_concrete_suite_decl = false;
    let mut has_suite_marker = false;
    let base_name = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let suite_filename = base_name.ends_with("Suite")
        || base_name.ends_with("Spec")
        || base_name.ends_with("Test")
        || base_name.ends_with("Tests")
        || base_name.ends_with("Properties")
        || base_name.ends_with("Check");

    const SUITE_BASES: &[&str] = &[
        "FunSuite",
        "CatsEffectSuite",
        "DisciplineSuite",
        "AnyFlatSpec",
        "AnyFunSpec",
        "AnyWordSpec",
        "AnyFreeSpec",
        "AnyFunSuite",
        "AnyPropSpec",
        "AnyFeatureSpec",
        "Specification",
        "ZIOSpecDefault",
        "ZIOSpec",
        "TestSuite",
        "Properties",
        "SimpleIOSuite",
        "FunSpec",
        "FlatSpec",
        "WordSpec",
        "BaseSuite",
    ];

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        if trimmed.contains("@Test") {
            has_suite_marker = true;
            if *kind == AssetKind::JavaSource {
                has_concrete_suite_decl = true;
            }
        }
        if SUITE_BASES.iter().any(|b| contains_ident(trimmed, b)) {
            has_suite_marker = true;
        }
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let mut is_abstract = false;
        let mut is_sealed = false;
        let mut decl_idx = None;
        for (i, w) in words.iter().enumerate() {
            match *w {
                "abstract" => is_abstract = true,
                "sealed" => is_sealed = true,
                "class" | "trait" | "object" | "enum" | "interface" => {
                    decl_idx = Some((i, *w));
                    break;
                }
                "case" | "package" | "type" => {
                    if *w == "type" {
                        decl_idx = Some((i, *w));
                        break;
                    }
                    if *w == "package" && words.get(i + 1) == Some(&"object") {
                        decl_idx = Some((i + 1, "object"));
                        break;
                    }
                }
                "public" | "private" | "protected" | "final" | "implicit" | "open" | "opaque" | "lazy" => {}
                _ => break,
            }
        }
        if let Some((i, kw)) = decl_idx
            && let Some(raw_name) = words.get(i + 1)
        {
            let name: String =
                raw_name.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').collect();
            if !name.is_empty() && !symbols.contains(&name) {
                symbols.push(name.clone());
            }
            if matches!(kw, "class" | "object")
                && !is_abstract
                && !is_sealed
                && (name.ends_with("Suite")
                    || name.ends_with("Spec")
                    || name.ends_with("Test")
                    || name.ends_with("Tests")
                    || name.ends_with("Properties")
                    || name.ends_with("Check"))
            {
                has_concrete_suite_decl = true;
            }
        }
    }

    let is_concrete_suite = has_concrete_suite_decl && (suite_filename || has_suite_marker);
    FileSummary { symbols, is_concrete_suite, text }
}

fn strip_comments_and_strings(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let b = src.as_bytes();
    let mut i = 0;
    let mut block_depth = 0usize;
    while i < b.len() {
        if block_depth > 0 {
            if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < b.len() && b[i] == b'*' && b[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                out.push(' ');
            } else {
                if b[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 2 < b.len() && b[i] == b'"' && b[i + 1] == b'"' && b[i + 2] == b'"' {
            i += 3;
            while i < b.len() {
                if i + 2 < b.len() && b[i] == b'"' && b[i + 1] == b'"' && b[i + 2] == b'"' {
                    i += 3;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b[i] == b'"' || b[i] == b'\'' {
            let quote = b[i];
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 2;
                } else if b[i] == quote {
                    i += 1;
                    break;
                } else {
                    if b[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        let ch = src[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    let mut start = 0usize;
    let bytes = haystack.as_bytes();
    while let Some(pos) = haystack[start..].find(ident) {
        let abs = start + pos;
        let end = abs + ident.len();
        let before_ok = abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn promote_dependencies(out: &mut IndexMap<String, DepSpec>, layer: &ModuleFile) {
    for (test, entries) in [(false, &layer.provided_dependencies), (true, &layer.test_dependencies)] {
        for (key, spec) in entries {
            if !matches!(spec, DepSpec::Bundles(_)) && (test || !out.contains_key(key)) {
                out.insert(key.clone(), spec.clone());
            }
        }
    }
}

/// Promote effective selections, since the raw typed layers have already
/// discarded `!replace`. Keep cross-built modules' different lists separate.
fn promote_bundles(
    source: &Module,
    dependencies: &mut IndexMap<String, DepSpec>,
    variants: &mut IndexMap<String, ModuleFile>,
) -> Result<(), ConvertError> {
    for v in &source.variants {
        let names: Vec<_> = [Scope::Provided, Scope::Test]
            .into_iter()
            .filter_map(|scope| v.bundle_selections.get(&scope))
            .flatten()
            .cloned()
            .collect();
        if names.is_empty() {
            continue;
        }
        if source.name == "bundles"
            || v.workspace_dependencies.iter().any(|edge| {
                edge.module == "bundles" && matches!(edge.scope, Scope::Compile | Scope::Provided | Scope::Test)
            })
        {
            return Err(ConvertError::Usage(
                "cannot combine a sibling named `bundles` and a bundle selection in testkit dependencies".into(),
            ));
        }
        let target = if source.variants.len() == 1 {
            &mut *dependencies
        } else {
            let (_, selector) = v.id.split_once('@').expect("variant id has a module prefix");
            &mut variants.entry(selector.into()).or_default().dependencies
        };
        target.insert("bundles".into(), DepSpec::Bundles(names));
    }
    Ok(())
}

// Preserve selections for the compiler settings copied by testkit extraction.
// Layout and test-only options still belong to the original module.
fn compiler_uses(module: &ModuleFile) -> scpk_model::config::SettingsUse {
    let mut uses = module.uses.clone();
    uses.retain(|_, keys| {
        keys.retain(|k| matches!(k.as_str(), "release" | "scalacOptions" | "javacOptions"));
        !keys.is_empty()
    });
    uses
}

fn build_testkit_module_file(
    ws: &Workspace,
    source_mod: &Module,
    source_raw: &ModuleFile,
    testkit_name: &str,
    testkit_dir: &str,
) -> Result<ModuleFile, ConvertError> {
    let dir_name = Path::new(testkit_dir).file_name().and_then(|n| n.to_str()).unwrap_or(testkit_name);
    let mut dependencies = IndexMap::new();
    dependencies.insert(source_mod.name.clone(), DepSpec::Version(Ver("workspace:*".into())));
    for preset_name in &source_raw.extends {
        if let Some(preset) = ws.config.presets.get(preset_name) {
            promote_dependencies(&mut dependencies, preset);
        }
    }
    promote_dependencies(&mut dependencies, source_raw);

    let mut variants = IndexMap::new();
    let mut preset_variant_keys: BTreeSet<String> = BTreeSet::new();
    for preset_name in &source_raw.extends {
        if let Some(preset) = ws.config.presets.get(preset_name) {
            preset_variant_keys.extend(preset.variants.keys().cloned());
        }
    }
    let all_sel: BTreeSet<String> = source_raw.variants.keys().cloned().chain(preset_variant_keys).collect();
    for sel in all_sel {
        let mut out_ov = ModuleFile::default();
        for preset_name in &source_raw.extends {
            if let Some(preset_ov) = ws.config.presets.get(preset_name).and_then(|p| p.variants.get(&sel)) {
                promote_dependencies(&mut out_ov.dependencies, preset_ov);
            }
        }
        if let Some(overlay) = source_raw.variants.get(&sel) {
            out_ov.uses = compiler_uses(overlay);
            out_ov.release = overlay.release.clone();
            out_ov.boms = overlay.boms.clone();
            out_ov.scalac_options = overlay.scalac_options.clone();
            out_ov.javac_options = overlay.javac_options.clone();
            out_ov.compiler_plugins = overlay.compiler_plugins.clone();
            promote_dependencies(&mut out_ov.dependencies, overlay);
        }
        if !(out_ov.uses.is_empty()
            && out_ov.release.is_none()
            && out_ov.boms.is_empty()
            && out_ov.dependencies.is_empty()
            && out_ov.scalac_options.is_empty()
            && out_ov.javac_options.is_empty()
            && out_ov.compiler_plugins.is_empty())
        {
            variants.insert(sel, out_ov);
        }
    }

    promote_bundles(source_mod, &mut dependencies, &mut variants)?;
    Ok(ModuleFile {
        name: (dir_name != testkit_name).then(|| testkit_name.to_string()),
        organization: source_raw.organization.clone(),
        extends: source_raw.extends.clone(),
        uses: compiler_uses(source_raw),
        platforms: source_raw.platforms.clone(),
        scala: source_raw.scala.clone(),
        dependencies,
        compiler_plugins: source_raw.compiler_plugins.clone(),
        boms: source_raw.boms.clone(),
        scalac_options: source_raw.scalac_options.clone(),
        javac_options: source_raw.javac_options.clone(),
        release: source_raw.release.clone(),
        publish: Some(false),
        variants,
        ..Default::default()
    })
}

fn plan_source_manifest_edit(
    original: &str,
    source_raw: &ModuleFile,
    testkit_name: &str,
    kept_sources_exist: bool,
) -> Result<String, yaml_edit::EditError> {
    let mut text = original.to_string();
    for key in source_raw.test_dependencies.keys() {
        if let Some(next) = yaml_edit::remove_entry(&text, &["testDependencies"], key)? {
            text = next;
        }
    }
    for (sel, overlay) in &source_raw.variants {
        for key in overlay.test_dependencies.keys() {
            if let Some(next) = yaml_edit::remove_entry(&text, &["variants", sel, "testDependencies"], key)? {
                text = next;
            }
        }
    }
    if kept_sources_exist {
        text = yaml_edit::set_entry(&text, &["testDependencies"], testkit_name, "workspace:*")?;
    }
    Ok(text)
}

fn rewrite_dependent_manifest(
    original: &str,
    parsed: &ModuleFile,
    source_name: &str,
    testkit_name: &str,
) -> Result<String, yaml_edit::EditError> {
    let mut text = original.to_string();
    let is_test_ref = |spec: &DepSpec| matches!(spec.version().and_then(|v| VersionSpec::parse(v.as_str()).ok()), Some(VersionSpec::Workspace { range }) if range == "test");
    if parsed.test_dependencies.get(source_name).is_some_and(is_test_ref) {
        if let Some(next) = yaml_edit::remove_entry(&text, &["testDependencies"], source_name)? {
            text = next;
        }
        text = yaml_edit::set_entry(&text, &["testDependencies"], testkit_name, "workspace:*")?;
    }
    for (sel, overlay) in &parsed.variants {
        if overlay.test_dependencies.get(source_name).is_some_and(is_test_ref) {
            if let Some(next) = yaml_edit::remove_entry(&text, &["variants", sel, "testDependencies"], source_name)? {
                text = next;
            }
            text = yaml_edit::set_entry(&text, &["variants", sel, "testDependencies"], testkit_name, "workspace:*")?;
        }
    }
    Ok(text)
}

fn prune_empty_dirs(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                prune_empty_dirs(&p);
            }
        }
    }
    let _ = fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_testkit(start: &Path, opts: &ExtractTestkitOptions) -> Result<ExtractTestkitReport, ConvertError> {
        extract_testkit_staged(start, opts).map(StagedTestkit::finish)
    }

    #[test]
    fn testkit_carries_only_compiler_settings_into_the_matching_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let manifest = root.join("scpk-workspace.yaml");
        let config = "modules: [core]\nsettings: {java: {release: 17, testParallelism: 2}, strict: {scalacOptions: [-Werror]}}\n";
        fs::write(&manifest, config).unwrap();
        fs::create_dir(root.join("core")).unwrap();
        let text = "scala: [3.9.0, 2.13.18]\nuse: {java: [release, testParallelism]}\nvariants:\n  '3':\n    use: {strict: [scalacOptions]}\n";
        fs::write(root.join("core/scpk.yaml"), text).unwrap();
        let ws = workspace::load(root).unwrap();
        let source = ws.module("core").unwrap();
        let raw = ws.parse_module_declarations(Path::new("core/scpk.yaml"), text).unwrap();
        let testkit = build_testkit_module_file(&ws, source, &raw, "testkit", "testkit").unwrap();
        let rendered = render_module_yaml_with_header(&testkit, None);
        let reparsed: ModuleFile = serde_yaml_ng::from_str(&rendered).unwrap();
        assert_eq!(reparsed.uses["java"], ["release"]);
        assert_eq!(reparsed.variants["3"].uses["strict"], ["scalacOptions"]);
        fs::create_dir(root.join("testkit")).unwrap();
        fs::write(root.join("testkit/scpk.yaml"), rendered).unwrap();
        fs::write(&manifest, config.replace("[core]", "[core, testkit]")).unwrap();
        let after = workspace::load(root).unwrap();
        let variants = &after.module("testkit").unwrap().variants;
        assert_eq!(variants.len(), 2);
        for v in variants {
            assert_eq!(v.release.as_deref(), Some("17"));
            assert!(!v.setting_sources.contains_key("testParallelism"));
            assert_eq!(v.scalac_options.contains(&"-Werror".to_owned()), v.id.ends_with("jvm-3"));
        }
    }

    #[test]
    fn testkit_promotion_uses_effective_bundle_lists_in_each_variant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(
            root.join("scpk-workspace.yaml"),
            "modules: [core]
bundles:
  inherited:
    g:old: 1
  provided:
    g:p: 1
  test:
    g:t: 1
  other:
    g:x: 1
presets:
  base:
    testDependencies:
      bundles: [inherited]
",
        )
        .unwrap();
        fs::create_dir(root.join("core")).unwrap();
        let text = "scala: [3.9.0, 2.13.18]
extends: [base]
providedDependencies:
  bundles: [provided]
testDependencies:
  bundles: !replace [test]
variants:
  3:
    testDependencies:
      bundles: !replace [other]
";
        fs::write(root.join("core/scpk.yaml"), text).unwrap();
        let ws = workspace::load(root).unwrap();
        let source = ws.module("core").unwrap();
        let raw = ws.parse_module_declarations(Path::new("core/scpk.yaml"), text).unwrap();
        let testkit = build_testkit_module_file(&ws, source, &raw, "testkit", "testkit").unwrap();
        let rendered = render_module_yaml_with_header(&testkit, None);
        let reparsed: ModuleFile = serde_yaml_ng::from_str(&rendered).unwrap();
        assert!(!reparsed.dependencies.contains_key("bundles"));
        let edited = plan_source_manifest_edit(text, &raw, "testkit", true).unwrap();
        fs::write(root.join("core/scpk.yaml"), &edited).unwrap();
        fs::create_dir(root.join("testkit")).unwrap();
        fs::write(root.join("testkit/scpk.yaml"), rendered).unwrap();
        let settings = root.join("scpk-workspace.yaml");
        fs::write(&settings, fs::read_to_string(&settings).unwrap().replace("[core]", "[core, testkit]")).unwrap();
        let after = workspace::load(root).unwrap();
        for v in &after.module("core").unwrap().variants {
            assert!(!v.dependencies.iter().any(|d| d.bundle() == Some("inherited")), "{edited}");
        }
        for (selector, name) in [("jvm-3", "other"), ("jvm-2.13", "test")] {
            assert_eq!(
                reparsed.variants[selector].dependencies["bundles"],
                DepSpec::Bundles(vec!["provided".into(), name.into()])
            );
        }
    }

    #[test]
    fn analyzes_helpers_vs_concrete_suites() {
        let helper = analyze_source(
            "modules/core/src/test/scala/BaseSuite.scala",
            &AssetKind::ScalaSource,
            "package example\nabstract class BaseSuite extends munit.FunSuite\n".to_string(),
        );
        assert!(!helper.is_concrete_suite);
        assert_eq!(helper.symbols, vec!["BaseSuite"]);

        let suite = analyze_source(
            "modules/core/src/test/scala/CoreSuite.scala",
            &AssetKind::ScalaSource,
            "package example\nclass CoreSuite extends munit.FunSuite { test(\"ok\") {} }\n".to_string(),
        );
        assert!(suite.is_concrete_suite);
        assert_eq!(suite.symbols, vec!["CoreSuite"]);
    }

    #[test]
    fn matches_globs_and_exclusions() {
        let patterns = vec!["modules/*".into(), "!modules/ignored".into()];
        assert!(matches_module_globs(&patterns, "modules/core-testkit"));
        assert!(!matches_module_globs(&patterns, "modules/ignored"));
        assert!(!matches_module_globs(&patterns, "other/core-testkit"));
    }

    #[test]
    fn testkit_named_bundles_cannot_replace_a_dependents_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(
            root.join("scpk-workspace.yaml"),
            "modules: [core, app]\ntoolchain:\n  scala: 3.9.0\nbundles:\n  tests:\n    org.example:test: 1.0.0\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("core/src/test/scala")).unwrap();
        fs::write(root.join("core/scpk.yaml"), "name: core\n").unwrap();
        fs::write(root.join("core/src/test/scala/Helper.scala"), "object Helper\n").unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        let manifest = "testDependencies:\n  core: workspace:test\n  bundles: [tests]\n";
        fs::write(root.join("app/scpk.yaml"), manifest).unwrap();
        let opts = ExtractTestkitOptions {
            module: "core".into(),
            name: Some("bundles".into()),
            all: true,
            ..Default::default()
        };
        let error = extract_testkit(root, &opts).unwrap_err();
        assert!(error.to_string().contains("testDependencies.bundles"), "{error}");
        assert_eq!(fs::read_to_string(root.join("app/scpk.yaml")).unwrap(), manifest);
        assert!(!root.join("bundles").exists());

        fs::write(root.join("app/scpk.yaml"), "scala: [3.9.0, 2.13.18]\nvariants:\n  3:\n    testDependencies:\n      core: workspace:test\n  '2.13':\n    testDependencies:\n      bundles: [tests]\n").unwrap();
        extract_testkit(root, &opts).unwrap();
        let app = fs::read_to_string(root.join("app/scpk.yaml")).unwrap();
        assert!(app.contains("bundles: workspace:*") && app.contains("bundles: [tests]"), "{app}");
    }

    #[test]
    fn dry_run_and_extract_preserves_suites_and_moves_helpers_and_rewrites_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("scpk-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n").unwrap();
        fs::create_dir_all(root.join("modules/core/src/main/scala")).unwrap();
        fs::create_dir_all(root.join("modules/core/src/test/scala/ex")).unwrap();
        fs::write(root.join("modules/core/scpk.yaml"), "testDependencies:\n  org.scalameta::munit: 1.2.1\n").unwrap();
        fs::write(root.join("modules/core/src/main/scala/Core.scala"), "package ex\nobject Core\n").unwrap();
        fs::write(
            root.join("modules/core/src/test/scala/ex/TestHelper.scala"),
            "package ex\ntrait TestHelper { def value: Int = 42 }\n",
        )
        .unwrap();
        fs::write(
            root.join("modules/core/src/test/scala/ex/TransitiveUtil.scala"),
            "package ex\nobject TransitiveUtil { val n = 1 }\n",
        )
        .unwrap();
        fs::write(
            root.join("modules/core/src/test/scala/ex/HelperUsingUtil.scala"),
            "package ex\nabstract class HelperUsingUtil extends munit.FunSuite { val u = TransitiveUtil.n }\n",
        )
        .unwrap();
        fs::write(
            root.join("modules/core/src/test/scala/ex/CoreSuite.scala"),
            "package ex\nclass CoreSuite extends HelperUsingUtil with TestHelper\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("modules/app/src/test/scala/ex")).unwrap();
        fs::write(
            root.join("modules/app/scpk.yaml"),
            "dependencies:\n  core: workspace:*\ntestDependencies:\n  core: workspace:test\n",
        )
        .unwrap();
        fs::write(
            root.join("modules/app/src/test/scala/ex/AppSuite.scala"),
            "package ex\nclass AppSuite extends munit.FunSuite with TestHelper\n",
        )
        .unwrap();

        // Dry run must leave disk completely unchanged.
        let dry = extract_testkit(
            root,
            &ExtractTestkitOptions { module: "core".into(), dry_run: true, ..Default::default() },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.testkit_module, "core-testkit");
        assert!(!root.join("modules/core-testkit").exists());

        // Real extract moves helpers, keeps CoreSuite, and rewrites manifests.
        let report =
            extract_testkit(root, &ExtractTestkitOptions { module: "core".into(), ..Default::default() }).unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.rewritten_dependents, vec!["app"]);
        assert!(root.join("modules/core-testkit/scpk.yaml").is_file());
        assert!(root.join("modules/core-testkit/src/main/scala/ex/TestHelper.scala").is_file());
        assert!(root.join("modules/core-testkit/src/main/scala/ex/HelperUsingUtil.scala").is_file());
        assert!(root.join("modules/core-testkit/src/main/scala/ex/TransitiveUtil.scala").is_file());
        assert!(root.join("modules/core/src/test/scala/ex/CoreSuite.scala").is_file());
        assert!(!root.join("modules/core/src/test/scala/ex/TestHelper.scala").exists());

        let core_yaml = fs::read_to_string(root.join("modules/core/scpk.yaml")).unwrap();
        assert!(core_yaml.contains("core-testkit: workspace:*"), "{core_yaml}");
        assert!(!core_yaml.contains("org.scalameta::munit"), "{core_yaml}");

        let app_yaml = fs::read_to_string(root.join("modules/app/scpk.yaml")).unwrap();
        assert!(app_yaml.contains("core-testkit: workspace:*"), "{app_yaml}");
        assert!(!app_yaml.contains("workspace:test"), "{app_yaml}");

        let ws = workspace::load(root).unwrap();
        assert!(workspace::test_to_test_edges(&ws).is_empty());
        assert!(ws.module("core-testkit").is_some());
    }

    #[test]
    fn rollback_testkit_validation_reports_conflicts_in_config_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("scpk.yaml");
        fs::write(&manifest, "name: app\nscala: none\n").unwrap();
        let mut writer = Writer::default();
        writer.write_or_replace(&manifest, "name: edited\nscala: none\n").unwrap();
        // Model a save between staging and the workspace validation pass.
        let saved = "name: [invalid\n";
        fs::write(&manifest, saved).unwrap();
        let original = workspace::load(tmp.path()).unwrap_err();
        let error = ConvertError::Invalid(original.clone()).rollback(&mut writer);
        assert!(!error.to_string().contains("restored"));
        let ConvertError::Invalid(diags) = error else { panic!("lost configuration error") };
        assert!(diags.0.starts_with(&original.0));
        let json = serde_json::to_value(&diags).unwrap();
        let message = json[original.0.len()]["message"].as_str().unwrap();
        assert!(message.contains("incomplete rollback") && message.contains("scpk.yaml"), "{json}");
        assert_eq!(fs::read_to_string(manifest).unwrap(), saved);
    }

    #[test]
    fn rollback_testkit_preserves_a_saved_manifest_and_reverts_other_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let manifest = root.join("core/scpk.yaml");
        let helper = root.join("core/src/test/scala/Helper.scala");
        let workspace = root.join("scpk-workspace.yaml");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        fs::write(&workspace, "modules: [core]\n").unwrap();
        fs::write(&manifest, "scala: 3.9.0\ntestDependencies:\n  org.scalameta::munit: 1.2.1\n").unwrap();
        fs::write(&helper, "object Helper\n").unwrap();

        let staged = extract_testkit_staged(
            root,
            &ExtractTestkitOptions { module: "core".into(), all: true, ..Default::default() },
        )
        .unwrap();
        assert!(!helper.exists());
        let saved = "scala: 3.9.0\n# concurrent save\n";
        fs::write(&manifest, saved).unwrap();
        let failures = staged.rollback();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].0.contains("scpk.yaml"));
        assert_eq!(fs::read_to_string(manifest).unwrap(), saved);
        assert_eq!(fs::read_to_string(workspace).unwrap(), "modules: [core]\n");
        assert_eq!(fs::read_to_string(helper).unwrap(), "object Helper\n");
        assert!(!root.join("core-testkit").exists());
    }

    #[test]
    fn refuses_extraction_when_source_itself_has_workspace_test() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("scpk-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n").unwrap();
        for (m, cfg) in [
            ("a", ""),
            ("b", "testDependencies:\n  a: workspace:test\n"),
            ("c", "testDependencies:\n  b: workspace:test\n"),
        ] {
            fs::create_dir_all(root.join("modules").join(m).join("src/test/scala")).unwrap();
            fs::write(root.join("modules").join(m).join("scpk.yaml"), cfg).unwrap();
        }
        let err = extract_testkit(root, &ExtractTestkitOptions { module: "b".into(), ..Default::default() })
            .unwrap_err()
            .to_string();
        assert!(err.contains("extract `a` first"), "{err}");
    }

    #[test]
    fn preserves_extends_presets_and_keeps_concrete_suites_even_if_mentioned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(
            root.join("scpk-workspace.yaml"),
            "modules: ['modules/*']\npresets:\n  base:\n    platforms: [jvm]\n    scala: ['2.13.18', '3.9.0']\n    testDependencies:\n      org.scalameta::munit: 1.2.1\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("modules/core/src/test/scala")).unwrap();
        fs::write(root.join("modules/core/scpk.yaml"), "extends: [base]\n").unwrap();
        fs::write(root.join("modules/core/src/test/scala/Helper.scala"), "object Helper\n").unwrap();
        fs::write(
            root.join("modules/core/src/test/scala/CoreSuite.scala"),
            "class CoreSuite extends munit.FunSuite { test(\"x\") {} }\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("modules/app/src/test/scala")).unwrap();
        fs::write(root.join("modules/app/scpk.yaml"), "extends: [base]\ntestDependencies:\n  core: workspace:test\n")
            .unwrap();
        // Downstream mentions CoreSuite only in a comment and actually uses Helper.
        fs::write(
            root.join("modules/app/src/test/scala/AppSuite.scala"),
            "// similar to CoreSuite\nclass AppSuite extends munit.FunSuite { val h = Helper }\n",
        )
        .unwrap();

        let report =
            extract_testkit(root, &ExtractTestkitOptions { module: "core".into(), ..Default::default() }).unwrap();
        assert!(root.join("modules/core/src/test/scala/CoreSuite.scala").is_file());
        assert!(root.join("modules/core-testkit/src/main/scala/Helper.scala").is_file());
        let tk_yaml = fs::read_to_string(root.join("modules/core-testkit/scpk.yaml")).unwrap();
        assert!(tk_yaml.contains("extends: [base]") || tk_yaml.contains("extends:\n  - base"), "{tk_yaml}");
        assert!(tk_yaml.contains("org.scalameta::munit: 1.2.1"), "{tk_yaml}");
        assert!(!tk_yaml.contains("3.9.0"), "scala comes cleanly from preset `base` without duplication: {tk_yaml}");
        assert!(report.warnings.is_empty(), "comment mention should not even warn: {:?}", report.warnings);
    }
}
