//! Declarative per-module code and resource generators (`scpm.yaml` `generators:`, issue #51).
//!
//! Runs out-of-process `run:` commands or locked Maven/Coursier `tool:` JVMs (with JDK 25 Leyden
//! AOT caching), hashes inputs in pure Rust so no-op builds never boot a JVM, supports `cache: false`
//! and depfile/JSON manifests, and atomically syncs staged outputs into `.scpm/gen/`.

mod cache;
mod depfile;
mod outputs;
mod process;

use crate::report::{Event, Reporter, TaskStatus};
use crate::toolchain::{CompileError, Toolchain};
use cache::{
    GenStamp, compute_fingerprint, hash_output_tree, is_stamp_fresh, match_inputs, read_and_hash_depfile, write_stamp,
};
use outputs::sync_dir;
use process::{ExecOutcome, build_vars, expand_scalar, run_external, run_tool};
use scpm_fs::fs_util;
use scpm_model::graph::Graph;
use scpm_model::workspace::{Generator, GeneratorKind, Variant, Workspace};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
/// Uniquely identifies one generator execution in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GenKey {
    pub module: String,
    pub generator: String,
    /// `None` for module-scoped generators (`perVariant: false`); `Some(variant_id)` when
    /// `perVariant: true`.
    pub variant: Option<String>,
}

impl GenKey {
    pub fn for_variant(v: &Variant, gen_cfg: &Generator) -> Self {
        GenKey {
            module: v.module.clone(),
            generator: gen_cfg.name.clone(),
            variant: gen_cfg.per_variant.then(|| v.id.clone()),
        }
    }

    pub fn task(&self) -> String {
        match &self.variant {
            Some(v) => format!("{v}#gen:{}", self.generator),
            None => format!("{}#gen:{}", self.module, self.generator),
        }
    }

    pub(super) fn stamp_id(&self) -> String {
        let task = self.task();
        let clean: String =
            task.chars().map(|c| if c.is_ascii_alphanumeric() || "-_@.".contains(c) { c } else { '_' }).collect();
        let digest = Sha256::digest(task.as_bytes());
        format!("{clean}_{}", &fs_util::hex(&digest)[..12])
    }
}

/// Runs one generator (or skips it as `UpToDate` in pure Rust if cached inputs match).
/// Returns `Ok(true)` if up-to-date or succeeded, `Ok(false)` if the generator command failed or
/// was cancelled, and `Err` on setup/IO errors.
pub fn run_generator(
    tc: &Toolchain,
    graph: &Graph,
    key: &GenKey,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, CompileError> {
    let task = key.task();
    let started = Instant::now();
    let result = if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        Ok(ExecOutcome::Cancelled)
    } else {
        generate(tc, graph, key, reporter, cancel)
    };
    let (status, message) = match &result {
        Ok(ExecOutcome::UpToDate) => (TaskStatus::UpToDate, None),
        Ok(ExecOutcome::Ok) => (TaskStatus::Ok, None),
        Ok(ExecOutcome::Cancelled) => (TaskStatus::Cancelled, None),
        Ok(ExecOutcome::Failed(msg)) => (TaskStatus::Failed, Some(msg.clone())),
        Err(e) => (TaskStatus::Crashed, Some(e.to_string())),
    };
    reporter.emit(Event::TaskEnd {
        task,
        status,
        duration_ms: started.elapsed().as_millis() as u64,
        message,
        compiled_sources: None,
    });
    Ok(matches!(result?, ExecOutcome::UpToDate | ExecOutcome::Ok))
}

fn generate(
    tc: &Toolchain,
    graph: &Graph,
    key: &GenKey,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<ExecOutcome, CompileError> {
    let task = key.task();
    let (primary_variant, variants_for_key, gen_cfg) = resolve_target(tc.ws, key)?;
    let module = tc
        .ws
        .module(&key.module)
        .ok_or_else(|| CompileError::Setup(format!("unknown module `{}` for generator `{task}`", key.module)))?;
    let module_rel_dir = module.dir.as_str();
    let module_dir = if module_rel_dir == "." { tc.ws.root.clone() } else { tc.ws.root.join(module_rel_dir) };
    let output_dir = tc.ws.root.join(&gen_cfg.output_dir);
    let stamps_dir = tc.ws.root.join(".scpm/gen/.stamps");
    let stamp_path = stamps_dir.join(format!("{}.json", key.stamp_id()));

    let matched_inputs = match_inputs(&tc.ws.root, module_rel_dir, &gen_cfg.inputs).map_err(CompileError::Setup)?;
    let base_fingerprint = gen_cfg
        .cache
        .then(|| compute_fingerprint(tc, graph, &variants_for_key, gen_cfg, &matched_inputs))
        .transpose()?;

    if let Some(fp) = &base_fingerprint
        && output_dir.is_dir()
        && is_stamp_fresh(&tc.ws.root, &stamp_path, fp, &output_dir)?
    {
        return Ok(ExecOutcome::UpToDate);
    }
    reporter.emit(Event::TaskStart { task: task.clone() });
    let staging_parent = tc.ws.root.join(".scpm/gen/.staging");
    fs::create_dir_all(&staging_parent)
        .map_err(|e| CompileError::Setup(format!("cannot create {}: {e}", staging_parent.display())))?;
    let staging = tempfile::Builder::new()
        .prefix("gen-")
        .tempdir_in(&staging_parent)
        .map_err(|e| CompileError::Setup(format!("cannot create staging directory: {e}")))?;
    let staging_dir = staging.path().to_owned();
    let mut vars = build_vars(tc, graph, primary_variant, gen_cfg, &module_dir, &staging_dir, &matched_inputs)?;
    let depfile_path = gen_cfg.depfile.as_deref().map(|tmpl| {
        let p = PathBuf::from(expand_scalar(tmpl, &vars));
        if p.is_absolute() { p } else { module_dir.join(p) }
    });
    let previous_depfile = depfile_path.as_ref().and_then(|p| fs::metadata(p).ok()?.modified().ok());
    if let Some(parent) = depfile_path.as_ref().and_then(|p| p.parent()) {
        fs::create_dir_all(parent).map_err(|e| CompileError::Setup(format!("{}: {e}", parent.display())))?;
    }
    vars.depfile = depfile_path.as_deref();
    let cwd = match &gen_cfg.cwd {
        Some(rel) => module_dir.join(expand_scalar(rel, &vars)),
        None => module_dir.clone(),
    };
    let mut env_pairs: Vec<(String, String)> =
        gen_cfg.env.iter().map(|(k, v)| (k.clone(), expand_scalar(v, &vars))).collect();
    env_pairs.push(("SCPM_GEN_OUT".into(), staging_dir.display().to_string()));
    env_pairs.push(("SCPM_MODULE_DIR".into(), module_dir.display().to_string()));
    env_pairs.push(("SCPM_WORKSPACE_ROOT".into(), tc.ws.root.display().to_string()));

    let exec_result = match &gen_cfg.kind {
        GeneratorKind::Run(cmd) => run_external(cmd, &vars, &cwd, &env_pairs, &task, reporter, cancel),
        GeneratorKind::Tool(tool) => {
            run_tool(tc, tool, &gen_cfg.args, &vars, &cwd, &env_pairs, &task, reporter, cancel)
        }
    };

    let outcome = exec_result?;
    if !matches!(outcome, ExecOutcome::Ok) {
        return Ok(outcome);
    }
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Ok(ExecOutcome::Cancelled);
    }

    let depfile_deps = match &depfile_path {
        Some(df) => {
            if previous_depfile.is_some() && fs::metadata(df).ok().and_then(|m| m.modified().ok()) == previous_depfile {
                return Err(CompileError::Setup(format!("{task}: generator did not refresh {}", df.display())));
            }
            let deps = read_and_hash_depfile(&tc.ws.root, &module_dir, df)
                .map_err(|e| CompileError::Setup(format!("{task}: {e}")))?;
            // Don't leave the depfile inside the generated source/resource root.
            if df.starts_with(&staging_dir) {
                let _ = fs::remove_file(df);
            }
            deps
        }
        None => Vec::new(),
    };

    // Remove the old stamp before modifying output_dir so an interrupted sync never looks fresh.
    let _ = fs::remove_file(&stamp_path);
    if let Err(e) = sync_dir(&staging_dir, &output_dir) {
        return Err(CompileError::Setup(format!("{task}: syncing {}: {e}", output_dir.display())));
    }

    if let Some(fingerprint) = base_fingerprint {
        let outputs = hash_output_tree(&output_dir)?;
        write_stamp(&stamps_dir, &stamp_path, &GenStamp { fingerprint, depfile_deps, outputs })
            .map_err(|e| CompileError::Setup(format!("{task}: writing stamp: {e}")))?;
    }

    Ok(ExecOutcome::Ok)
}

pub(super) fn resolve_target<'a>(
    ws: &'a Workspace,
    key: &GenKey,
) -> Result<(&'a Variant, Vec<&'a Variant>, &'a Generator), CompileError> {
    match &key.variant {
        Some(vid) => {
            let v = ws.variant(vid).ok_or_else(|| CompileError::Setup(format!("unknown variant `{vid}`")))?;
            let g = v
                .generators
                .iter()
                .find(|g| g.name == key.generator)
                .ok_or_else(|| CompileError::Setup(format!("unknown generator `{}` on `{vid}`", key.generator)))?;
            Ok((v, vec![v], g))
        }
        None => {
            let m = ws
                .module(&key.module)
                .ok_or_else(|| CompileError::Setup(format!("unknown module `{}`", key.module)))?;
            let variants: Vec<&Variant> = m.variants.iter().collect();
            let primary = m.primary_variant();
            let g = primary.generators.iter().find(|g| g.name == key.generator).ok_or_else(|| {
                CompileError::Setup(format!("unknown generator `{}` on `{}`", key.generator, key.module))
            })?;
            Ok((primary, variants, g))
        }
    }
}
