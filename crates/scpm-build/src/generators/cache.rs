//! Discover generator inputs and compare content hashes against the last successful run.
use crate::toolchain::{CompileError, Toolchain};
use globset::{GlobBuilder, GlobSetBuilder};
use scpm_fs::fs_util;
use scpm_jvm::jdk;
use scpm_model::graph::Graph;
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind};
use scpm_model::out_layout::VariantOut;
use scpm_model::workspace::{Generator, GeneratorKind, Variant};
use scpm_resolve::install;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DepfileEntry {
    path: String,
    len: Option<u64>,
    sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GenStamp {
    pub(super) fingerprint: String,
    #[serde(default)]
    pub(super) depfile_deps: Vec<DepfileEntry>,
    #[serde(default)]
    pub(super) outputs: Vec<DepfileEntry>,
}

/// Resolves a module-relative input glob pattern into a workspace-relative glob pattern.
fn to_workspace_glob(module_rel_dir: &str, pat: &str) -> String {
    let pat = pat.trim_start_matches("./").replace('\\', "/");
    if module_rel_dir == "." {
        return pat;
    }
    let parts: Vec<&str> = pat.split('/').collect();
    let first_glob = parts.iter().position(|s| s.contains(['*', '?', '[', ']', '{', '}'])).unwrap_or(parts.len());
    let mut prefix = PathBuf::from(module_rel_dir);
    for seg in &parts[..first_glob] {
        match *seg {
            "" | "." => {}
            ".." => {
                prefix.pop();
            }
            s => prefix.push(s),
        }
    }
    let mut out =
        if prefix.as_os_str().is_empty() { String::new() } else { prefix.to_string_lossy().replace('\\', "/") };
    if first_glob < parts.len() {
        let rest = parts[first_glob..].join("/");
        if out.is_empty() {
            out = rest;
        } else {
            out.push('/');
            out.push_str(&rest);
        }
    }
    out
}

fn is_literal_glob(pat: &str) -> bool {
    !pat.contains(['*', '?', '[', ']', '{', '}'])
}

fn literal_prefix(pat: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for seg in pat.split('/').filter(|s| !s.is_empty()) {
        if seg.contains(['*', '?', '[', ']', '{', '}']) {
            break;
        }
        out.push(seg);
    }
    out
}

/// Finds all workspace files matching `patterns` (relative to `module_rel_dir`), sorted and
/// deduplicated.
pub(super) fn match_inputs(root: &Path, module_rel_dir: &str, patterns: &[String]) -> Result<Vec<PathBuf>, String> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let mut include = GlobSetBuilder::new();
    let mut exclude = GlobSetBuilder::new();
    let mut walk_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut literal_files: BTreeSet<PathBuf> = BTreeSet::new();

    for raw in patterns {
        let (negated, pat) = match raw.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, raw.as_str()),
        };
        let ws_pat = to_workspace_glob(module_rel_dir, pat);
        if negated {
            let g = GlobBuilder::new(&ws_pat)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
            exclude.add(g);
            continue;
        }
        if is_literal_glob(&ws_pat) {
            let p = if ws_pat.is_empty() { root.to_path_buf() } else { root.join(&ws_pat) };
            match fs::metadata(&p) {
                Ok(m) if m.is_file() => {
                    let g = GlobBuilder::new(&ws_pat)
                        .literal_separator(true)
                        .build()
                        .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
                    include.add(g);
                    literal_files.insert(PathBuf::from(&ws_pat));
                }
                Ok(m) if m.is_dir() => {
                    let dir_glob = if ws_pat.is_empty() { "**".to_string() } else { format!("{ws_pat}/**") };
                    let g = GlobBuilder::new(&dir_glob)
                        .literal_separator(true)
                        .build()
                        .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
                    include.add(g);
                    walk_roots.insert(PathBuf::from(&ws_pat));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", p.display())),
            }
        } else {
            let g = GlobBuilder::new(&ws_pat)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
            include.add(g);
            walk_roots.insert(literal_prefix(&ws_pat));
        }
    }

    let include = include.build().map_err(|e| format!("building input globs: {e}"))?;
    let exclude = exclude.build().map_err(|e| format!("building exclude globs: {e}"))?;

    let mut matched: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in literal_files {
        if !exclude.is_match(&rel) {
            matched.insert(root.join(rel));
        }
    }

    let roots_filtered: Vec<PathBuf> = walk_roots
        .iter()
        .filter(|r| {
            !walk_roots.iter().any(|other| other != *r && (other.as_os_str().is_empty() || r.starts_with(other)))
        })
        .cloned()
        .collect();

    for wr in roots_filtered {
        let abs_wr = if wr.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&wr) };
        match fs::metadata(&abs_wr) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", abs_wr.display())),
        }
        let walker = ignore::WalkBuilder::new(&abs_wr)
            .hidden(true)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .ignore(false)
            .parents(false)
            .follow_links(false)
            .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "target" | "node_modules" | ".scpm")))
            .build();
        for entry in walker {
            let entry = entry.map_err(|e| format!("{}: {e}", abs_wr.display()))?;
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
                let rel_slash = PathBuf::from(rel.to_string_lossy().replace('\\', "/"));
                if include.is_match(&rel_slash) && !exclude.is_match(&rel_slash) {
                    matched.insert(entry.path().to_path_buf());
                }
            }
        }
    }
    Ok(matched.into_iter().collect())
}

fn portable_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => "${WS}".to_string(),
        Ok(rel) => format!("${{WS}}/{}", rel.to_string_lossy().replace('\\', "/")),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

fn hash_file_entry(h: &mut Sha256, tag: &str, root: &Path, path: &Path) -> Result<(), CompileError> {
    let meta = fs::metadata(path).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    let digest = fs_util::sha256_file(path).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    h.update(format!("{tag} {} {} {digest}\n", portable_path(root, path), meta.len()));
    Ok(())
}

fn walk_files_sorted(dir: &Path) -> Result<Vec<PathBuf>, CompileError> {
    match fs::metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
    }
    let mut files = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).standard_filters(false).hidden(false).build() {
        let entry = entry.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
        if entry.file_type().is_some_and(|ft| ft.is_file()) {
            files.push(entry.into_path());
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn compute_fingerprint(
    tc: &Toolchain,
    graph: &Graph,
    variants: &[&Variant],
    gen_cfg: &Generator,
    matched_inputs: &[PathBuf],
) -> Result<String, CompileError> {
    let mut h = Sha256::new();
    let v0 = variants[0];
    h.update("gen-v1\n");
    h.update(format!(
        "module={}\ngen={}\nperVariant={}\noutputKind={:?}\n",
        v0.module, gen_cfg.name, gen_cfg.per_variant, gen_cfg.output_kind
    ));
    h.update(format!("org={:?}\nver={:?}\n", v0.organization, v0.version));
    h.update(format!("variant={}\nplatform={}\nscala={:?}\n", v0.id, v0.platform, v0.scala.as_ref().map(|s| &s.full)));
    // Config fields (exact YAML semantics).
    let cfg_json = serde_json::json!({
        "kind": &gen_cfg.kind,
        "args": &gen_cfg.args,
        "inputs": &gen_cfg.inputs,
        "depfile": &gen_cfg.depfile,
        "env": &gen_cfg.env,
        "cwd": &gen_cfg.cwd,
    });
    h.update(serde_json::to_vec(&cfg_json).expect("gen config serializes"));
    h.update(b"\n");

    // Tool identity + locked JAR sha256s.
    if let GeneratorKind::Tool(tool) = &gen_cfg.kind {
        let java_id = jdk::java_identity()?;
        h.update(format!("java={java_id}\nboot={}\n", tool.boot_name));
        let boot_cp = tc.lock.boot(&tool.boot_name).ok_or_else(|| {
            CompileError::Setup(format!("the lockfile has no `{}` boot entry; run `scpm install`", tool.boot_name))
        })?;
        for entry in boot_cp.common() {
            if let ClasspathEntry::Artifact(key) = entry {
                let sha = tc.lock.artifact(key).map_or("", |a| a.sha256.as_str());
                h.update(format!("tooljar {key} {sha}\n"));
            }
        }
    }

    // Matched input files.
    for path in matched_inputs {
        hash_file_entry(&mut h, "in", &tc.ws.root, path)?;
    }

    // Upstream locked JARs + workspace schema/resource/generator outputs.
    let cp_kind = if gen_cfg.is_test() { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
    let hash_classes = gen_cfg.uses_compile_classpath();
    let mut upstream_ids = BTreeSet::new();
    let mut class_dirs = BTreeSet::new();
    for v in variants {
        if let Some(vlock) = tc.lock.variant(&v.id) {
            // Order matters when the generator looks up classes or resources on the classpath.
            h.update(format!("classpath {}\n", v.id));
            for entry in cp_kind.entries(vlock) {
                match entry {
                    ClasspathEntry::Artifact(k) => {
                        let sha = tc.lock.artifact(k).map_or("", |a| a.sha256.as_str());
                        h.update(format!("jar {k} {sha}\n"));
                    }
                    ClasspathEntry::Module { module, test } => h.update(format!("module {module} {test}\n")),
                }
            }
        }
        for target in install::upstream_targets(graph, &v.id, cp_kind) {
            if hash_classes {
                class_dirs.insert(VariantOut::new(&tc.ws.root, &target.variant).classes_for(target.test));
            }
            upstream_ids.insert(target.variant);
        }
        if hash_classes && gen_cfg.is_test() {
            class_dirs.insert(VariantOut::new(&tc.ws.root, &v.id).classes());
        }
    }
    let mut schema_files: BTreeSet<PathBuf> = BTreeSet::new();
    for up_id in upstream_ids {
        let Some(up) = tc.ws.variant(&up_id) else { continue };
        for res in &up.resources {
            schema_files.extend(walk_files_sorted(&tc.ws.root.join(res))?);
        }
        let up_mod_dir = tc.ws.module(&up.module).map(|m| m.dir.as_str()).unwrap_or(".");
        for up_gen in &up.generators {
            if !up_gen.is_test() {
                for p in match_inputs(&tc.ws.root, up_mod_dir, &up_gen.inputs).map_err(CompileError::Setup)? {
                    schema_files.insert(p);
                }
                schema_files.extend(walk_files_sorted(&tc.ws.root.join(&up_gen.output_dir))?);
            }
        }
    }
    for dir in class_dirs {
        schema_files.extend(walk_files_sorted(&dir)?);
    }
    for path in schema_files {
        hash_file_entry(&mut h, "up", &tc.ws.root, &path)?;
    }

    Ok(fs_util::hex(&h.finalize()))
}

pub(super) fn hash_output_tree(output_dir: &Path) -> Result<Vec<DepfileEntry>, CompileError> {
    let files = walk_files_sorted(output_dir)?;
    let mut entries = Vec::with_capacity(files.len());
    for abs in files {
        let rel = abs.strip_prefix(output_dir).unwrap_or(&abs);
        let rel_str = scpm_model::diag::slash_path(rel);
        let meta = fs::metadata(&abs).map_err(|e| CompileError::Setup(format!("{}: {e}", abs.display())))?;
        let sha = fs_util::sha256_file(&abs).map_err(|e| CompileError::Setup(format!("{}: {e}", abs.display())))?;
        entries.push(DepfileEntry { path: rel_str, len: Some(meta.len()), sha256: Some(sha) });
    }
    Ok(entries)
}

pub(super) fn is_stamp_fresh(
    root: &Path,
    stamp_path: &Path,
    expected_fp: &str,
    output_dir: &Path,
) -> Result<bool, CompileError> {
    let Ok(bytes) = fs::read(stamp_path) else {
        return Ok(false);
    };
    let Ok(stamp) = serde_json::from_slice::<GenStamp>(&bytes) else {
        return Ok(false);
    };
    if stamp.fingerprint != expected_fp {
        return Ok(false);
    }
    for entry in &stamp.depfile_deps {
        let p = if let Some(rel) = entry.path.strip_prefix("${WS}/") {
            root.join(rel)
        } else if entry.path == "${WS}" {
            root.to_path_buf()
        } else {
            PathBuf::from(&entry.path)
        };
        let (cur_len, cur_sha) = match fs::metadata(&p) {
            Ok(m) if m.is_file() => {
                let sha = fs_util::sha256_file(&p).map_err(|e| CompileError::Setup(format!("{}: {e}", p.display())))?;
                (Some(m.len()), Some(sha))
            }
            _ => (None, None),
        };
        if (cur_len, cur_sha.as_deref()) != (entry.len, entry.sha256.as_deref()) {
            return Ok(false);
        }
    }
    Ok(hash_output_tree(output_dir)? == stamp.outputs)
}

pub(super) fn write_stamp(stamps_dir: &Path, stamp_path: &Path, stamp: &GenStamp) -> io::Result<()> {
    fs::create_dir_all(stamps_dir)?;
    let mut tmp = tempfile::Builder::new().prefix(".stamp-").suffix(".tmp").tempfile_in(stamps_dir)?;
    serde_json::to_writer(&mut tmp, stamp)?;
    tmp.flush()?;
    tmp.persist(stamp_path).map_err(|e| e.error)?;
    Ok(())
}

/// Parses a Makefile `.d` depfile or JSON manifest (`["a", ...]` or `{"inputs": ["a", ...]}`)
/// and hashes each referenced dependency file.
pub(super) fn read_and_hash_depfile(root: &Path, module_dir: &Path, path: &Path) -> Result<Vec<DepfileEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading configured depfile {}: {e}", path.display()))?;
    let raw_paths =
        super::depfile::parse_depfile(&text).map_err(|e| format!("parsing depfile {}: {e}", path.display()))?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in raw_paths {
        let p = PathBuf::from(&raw);
        let resolved = if p.is_absolute() {
            p
        } else {
            let in_mod = module_dir.join(&p);
            if in_mod.exists() { in_mod } else { root.join(&p) }
        };
        let norm = portable_path(root, &resolved);
        if !seen.insert(norm.clone()) {
            continue;
        }
        let (len, sha256) = match fs::metadata(&resolved) {
            Ok(m) if m.is_file() => {
                let digest = fs_util::sha256_file(&resolved).map_err(|e| format!("{}: {e}", resolved.display()))?;
                (Some(m.len()), Some(digest))
            }
            _ => (None, None),
        };
        out.push(DepfileEntry { path: norm, len, sha256 });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn match_inputs_handles_globs_negations_and_parent_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("shared/sub")).unwrap();
        fs::create_dir_all(root.join("modules/app/proto/internal")).unwrap();
        fs::write(root.join("shared/common.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("shared/sub/extra.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/svc.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/internal/secret.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/README.md"), "ignored").unwrap();

        let matched = match_inputs(
            root,
            "modules/app",
            &["proto/**/*.proto".into(), "!proto/internal/**".into(), "../../shared/**/*.proto".into()],
        )
        .unwrap();
        let rels: Vec<String> =
            matched.iter().map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(rels, vec!["modules/app/proto/svc.proto", "shared/common.proto", "shared/sub/extra.proto",]);
    }
}
