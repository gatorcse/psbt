use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use crate::compile::{self, Toolchain, classes_dir};
use crate::ide::{self, file_uri, scan_main_classes};
use crate::install::{self, ClasspathKind};
use crate::lock;
use crate::lockfile::ClasspathEntry;
use crate::report::{Diagnostic, Severity};
use crate::testing::{self, DiscoveryOutcome, test_classes_dir};

use super::model::{Model, TargetRef};
use super::protocol::{bsp_diagnostic, classpath_uri, dir_uri, internal, uri_to_path};
use super::{INVALID_PARAMS, MSG_ERROR, MSG_INFO, MSG_WARNING, REQUEST_CANCELLED, Rpc, Server};

fn display_scalac_options(model: &Model, mut options: Vec<String>) -> Vec<String> {
    if model.display_root == model.ws.root {
        return options;
    }
    let rewrite = |value: &str| model.display_path(Path::new(value)).display().to_string();
    let mut i = 0;
    while i < options.len() {
        if matches!(options[i].as_str(), "-sourceroot" | "-semanticdb-target") && i + 1 < options.len() {
            options[i + 1] = rewrite(&options[i + 1]);
            i += 2;
            continue;
        }
        for prefix in ["-P:semanticdb:sourceroot:", "-P:semanticdb:targetroot:", "-Xplugin:"] {
            if let Some(rest) = options[i].strip_prefix(prefix) {
                options[i] = format!("{prefix}{}", rewrite(rest));
                break;
            }
        }
        i += 1;
    }
    options
}

pub(super) fn main_classes(model: &Model, r: &TargetRef) -> Vec<String> {
    let v = model.variant(r);
    let mut classes: Vec<String> = if r.test { Vec::new() } else { v.main_class.iter().cloned().collect() };
    let dir = if r.test { test_classes_dir(&model.ws.root, &v.id) } else { classes_dir(&model.ws.root, &v.id) };
    for c in scan_main_classes(&dir) {
        if !classes.contains(&c) {
            classes.push(c);
        }
    }
    classes
}

impl Server {
    pub(super) fn semanticdb_hint(&self, model: &Model) {
        let scala = model.ws.variants().any(|v| v.scala.is_some());
        if !self.metals.load(Ordering::SeqCst) || !scala {
            return;
        }
        if install::semanticdb_enabled(&model.ws) {
            if self.semanticdb_hinted.swap(false, Ordering::SeqCst) {
                self.log_message(MSG_INFO, "SemanticDB is now enabled".to_string(), None);
            }
        } else if !self.semanticdb_hinted.swap(true, Ordering::SeqCst) {
            self.notify(
                "build/showMessage",
                json!({"type": MSG_WARNING, "message": format!("scpm compiles without SemanticDB, so Metals can't find references, rename, implementations or show run/test code lenses. Set `ide: {{semanticdb: true}}` in {} to enable it for scpm compile and scpm bsp alike.", model.ws.settings_file())}),
            );
        }
    }

    /// Resolves `targets` (`[{uri}]`); unknown ones are an error when `strict`, else skipped.
    pub(super) fn refs(model: &Model, targets: &Value, strict: bool) -> Rpc<Vec<TargetRef>> {
        let Some(list) = targets.as_array() else { return Err((INVALID_PARAMS, "`targets` must be an array".into())) };
        let mut out = Vec::new();
        for t in list {
            let uri = t["uri"].as_str().unwrap_or_default();
            match model.by_uri.get(uri) {
                Some(r) => out.push(r.clone()),
                None if strict => return Err((INVALID_PARAMS, format!("unknown build target `{uri}`"))),
                None => {}
            }
        }
        Ok(out)
    }

    /// `{items: [...]}` with one item per known requested target.
    pub(super) fn per_target(&self, params: &Value, item: impl Fn(&Model, &TargetRef) -> Rpc<Value>) -> Rpc<Value> {
        let model = self.model()?;
        let items: Rpc<Vec<Value>> =
            Self::refs(&model, &params["targets"], false)?.iter().map(|r| item(&model, r)).collect();
        Ok(json!({"items": items?}))
    }

    pub(super) fn inverse_sources(&self, params: &Value) -> Rpc<Value> {
        let model = self.model()?;
        let Some(file) = params.pointer("/textDocument/uri").and_then(Value::as_str).and_then(uri_to_path) else {
            return Err((INVALID_PARAMS, "`textDocument.uri` must be a file URI".into()));
        };
        let file = file.canonicalize().unwrap_or(file);
        let mut targets = Vec::new();
        for (uri, r) in model.by_uri.iter().collect::<BTreeMap<_, _>>() {
            let v = model.variant(r);
            let dirs = if r.test { &v.test_sources } else { &v.sources };
            let under = |d: &PathBuf| {
                let dir = model.ws.root.join(d);
                file.starts_with(&dir) || dir.canonicalize().is_ok_and(|c| file.starts_with(c))
            };
            if dirs.iter().any(under) {
                targets.push(json!({"uri": uri}));
            }
        }
        Ok(json!({"targets": targets}))
    }

    pub(super) fn options(&self, params: &Value, scala: bool) -> Rpc<Value> {
        let model = self.model()?;
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let mut items = Vec::new();
        for r in Self::refs(&model, &params["targets"], false)? {
            let v = model.variant(&r);
            if scala && v.scala.is_none() {
                continue;
            }
            let opts = compile::compiler_options(&tc, v, r.test).map_err(internal)?;
            // Exactly the classpath `scpm compile` compiles against.
            let kind = if r.test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
            let mut classpath: Vec<PathBuf> =
                tc.classpath(&v.id, kind).map_err(internal)?.into_iter().map(|(_, p)| p).collect();
            let out = if r.test {
                classpath.insert(0, classes_dir(&model.ws.root, &v.id));
                test_classes_dir(&model.ws.root, &v.id)
            } else {
                classes_dir(&model.ws.root, &v.id)
            };
            items.push(json!({
                "target": {"uri": r.uri},
                "options": if scala { display_scalac_options(&model, opts.scalac) } else { opts.javac },
                "classpath": classpath.iter().map(|p| classpath_uri(&model.display_path(p))).collect::<Vec<_>>(),
                "classDirectory": dir_uri(&model.display_path(&out)),
            }));
        }
        Ok(json!({"items": items}))
    }

    /// Artifact keys on a target's classpaths: compile for a main target; test compile plus test
    /// runtime for a test target (as for Metals v2's mbt.json).
    fn artifact_keys(model: &Model, r: &TargetRef) -> Vec<String> {
        let Some(vlock) = model.lock.variants.get(&r.variant) else { return Vec::new() };
        let kinds: &[ClasspathKind] =
            if r.test { &[ClasspathKind::TestCompile, ClasspathKind::TestRuntime] } else { &[ClasspathKind::Compile] };
        let mut keys = Vec::new();
        for kind in kinds {
            for e in kind.entries(vlock) {
                if let ClasspathEntry::Artifact(k) = e
                    && ide::is_jar(k)
                    && !keys.contains(k)
                {
                    keys.push(k.clone());
                }
            }
        }
        keys
    }

    pub(super) fn dependency_sources(&self, params: &Value) -> Rpc<Value> {
        let model = self.model()?;
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let refs = Self::refs(&model, &params["targets"], false)?;
        let all: BTreeSet<String> = refs.iter().flat_map(|r| Self::artifact_keys(&model, r)).collect();
        // Cached sources jars, plus one resolver call for missing ones (as `scpm ide …`).
        let mut warnings = Vec::new();
        let (sources, _) = ide::sources_jars_with_resolver(
            &tc,
            &all,
            ide::SourcesOptions { fetch: true, refresh: false },
            Some(&self.resolver),
            &mut warnings,
        );
        warnings.into_iter().for_each(|w| self.log_message(MSG_WARNING, w, None));
        let items: Vec<Value> = refs
            .iter()
            .map(|r| {
                let mut jars: Vec<String> = Vec::new();
                for key in Self::artifact_keys(&model, r) {
                    if let Some(jar) = ide::sources_module(&key).and_then(|m| sources.get(&m)) {
                        let uri = file_uri(jar);
                        if !jars.contains(&uri) {
                            jars.push(uri);
                        }
                    }
                }
                json!({"target": {"uri": r.uri}, "sources": jars})
            })
            .collect();
        Ok(json!({"items": items}))
    }

    pub(super) fn dependency_modules(&self, params: &Value) -> Rpc<Value> {
        let model = self.model()?;
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let refs = Self::refs(&model, &params["targets"], false)?;
        let all: BTreeSet<String> = refs.iter().flat_map(|r| Self::artifact_keys(&model, r)).collect();
        let (sources, _) = ide::sources_jars(&tc, &all, ide::SourcesOptions::default(), &mut Vec::new());
        let items: Vec<Value> = refs
            .iter()
            .map(|r| {
                let modules: Vec<Value> = Self::artifact_keys(&model, r)
                    .iter()
                    .filter_map(|key| {
                        let parts: Vec<&str> = key.split(':').collect();
                        let (org, name, version, classifier) = match parts.as_slice() {
                            [g, a, v] => (*g, *a, *v, None),
                            [g, a, v, c] => (*g, *a, *v, Some(*c)),
                            _ => return None,
                        };
                        let mut artifacts = vec![json!({"uri": file_uri(&tc.file(key)), "classifier": classifier})];
                        if let Some(src) = ide::sources_module(key).and_then(|m| sources.get(&m)) {
                            artifacts.push(json!({"uri": file_uri(src), "classifier": "sources"}));
                        }
                        Some(json!({
                            "name": format!("{org}:{name}"), "version": version, "dataKind": "maven",
                            "data": {"organization": org, "name": name, "version": version, "artifacts": artifacts},
                        }))
                    })
                    .collect();
                json!({"target": {"uri": r.uri}, "modules": modules})
            })
            .collect();
        Ok(json!({"items": items}))
    }

    /// The environment IntelliJ's and Metals' own runners start JVMs with: the runtime
    /// classpath scpm runs with (test runtime for tests, or for a test target), the variant's
    /// `jvmOptions` and `env`, and the working directory `scpm test` uses (the module
    /// directory) or, to run programs, the workspace root.
    pub(super) fn jvm_environment(&self, params: &Value, tests: bool) -> Rpc<Value> {
        let model = self.model()?;
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let mut items = Vec::new();
        for r in Self::refs(&model, &params["targets"], false)? {
            let v = model.variant(&r);
            let test = tests || r.test;
            let classpath = testing::runtime_classpath_unchecked(&tc, v, test).map_err(internal)?;
            let cwd = if tests {
                model
                    .ws
                    .module(&v.module)
                    .map(|m| model.display_root.join(&m.dir))
                    .unwrap_or_else(|| model.display_root.clone())
            } else {
                model.display_root.clone()
            };
            let main_classes: Vec<Value> = if tests {
                Vec::new()
            } else {
                main_classes(&model, &r).into_iter().map(|c| json!({"className": c, "arguments": []})).collect()
            };
            items.push(json!({
                "target": {"uri": r.uri},
                "classpath": classpath.iter().map(|p| classpath_uri(&model.display_path(p))).collect::<Vec<_>>(),
                "jvmOptions": v.jvm_options,
                "workingDirectory": file_uri(&cwd),
                "environmentVariables": v.env,
                "mainClasses": main_classes,
            }));
        }
        Ok(json!({"items": items}))
    }

    /// Test classes from the test runner's own discovery, cached on disk under the workspace
    /// build lock per variant until its tests recompile (keyed by `test-fingerprint`). Uncompiled
    /// tests list nothing.
    pub(super) fn scala_test_classes(&self, params: &Value, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let model = self.model()?;
        let refs: Vec<TargetRef> =
            Self::refs(&model, &params["targets"], false)?.into_iter().filter(|r| r.test).collect();
        if refs.is_empty() {
            return Ok(json!({"items": []}));
        }
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let mut items = Vec::new();
        for r in refs {
            let v = model.variant(&r);
            match testing::discover_tests_cached(&tc, v, Some(flag)) {
                Ok(DiscoveryOutcome::Suites(_, suites)) => {
                    for (framework, classes) in suites {
                        items.push(json!({"target": {"uri": r.uri}, "framework": framework, "classes": classes}));
                    }
                }
                Ok(DiscoveryOutcome::Uncompiled) => {}
                Ok(DiscoveryOutcome::Cancelled) => {
                    return Err((REQUEST_CANCELLED, "request cancelled".into()));
                }
                Err(e) => self.log_message(MSG_WARNING, format!("test discovery in {}: {e}", v.id), None),
            }
        }
        Ok(json!({"items": items}))
    }

    /// Publishes a target's current diagnostics, one `build/publishDiagnostics` per file with
    /// `reset: true`, and an empty reset for files that had diagnostics and have none now.
    pub(super) fn publish(&self, root: &Path, target: &str, origin: &Value, diags: &[Diagnostic]) {
        let mut by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for d in diags {
            match &d.file {
                Some(f) => by_file.entry(file_uri(&root.join(f))).or_default().push(bsp_diagnostic(d)),
                None => self.log_message(
                    if d.severity == Severity::Error { MSG_ERROR } else { MSG_WARNING },
                    d.message.clone(),
                    Some(origin),
                ),
            }
        }
        let mut published = lock(&self.published);
        let previous = published.remove(target).unwrap_or_default();
        let send = |uri: &str, list: &[Value]| {
            self.notify(
                "build/publishDiagnostics",
                json!({"textDocument": {"uri": uri}, "buildTarget": {"uri": target}, "originId": origin,
                       "diagnostics": list, "reset": true}),
            );
        };
        for (uri, list) in &by_file {
            send(uri, list);
        }
        for uri in previous.iter().filter(|u| !by_file.contains_key(*u)) {
            send(uri, &[]);
        }
        published.insert(target.to_string(), by_file.into_keys().collect());
    }
}
