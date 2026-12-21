use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::model::{Model, TargetRef};
use super::protocol::{bsp_diagnostic, internal};
use super::{INVALID_PARAMS, MSG_ERROR, MSG_INFO, MSG_WARNING, REQUEST_CANCELLED, Rpc, Server};
use scpk_api::project::{Compiler, TestSuites};
use scpk_api::query::OutputTarget;
use scpk_api::{Diagnostic, Severity};
use scpk_fs::lock;
use scpk_fs::uri::{classpath_uri, dir_uri, file_uri, uri_to_path};

fn display_scalac_options(model: &Model, mut options: Vec<String>) -> Vec<String> {
    if model.display_root == model.project.root() {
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

impl TargetRef {
    pub(super) fn output(&self) -> OutputTarget<'_> {
        OutputTarget { variant: &self.variant, test: self.test }
    }
}

pub(super) fn main_classes(model: &Model, r: &TargetRef) -> Vec<String> {
    model.target(r).main_classes()
}

impl Server {
    pub(super) fn semanticdb_hint(&self, model: &Model) {
        let Some(enabled) = model.project.semanticdb_enabled() else { return };
        if !self.metals.load(Ordering::SeqCst) {
            return;
        }
        if enabled {
            if self.semanticdb_hinted.swap(false, Ordering::SeqCst) {
                self.log_message(MSG_INFO, "SemanticDB is now enabled".to_string(), None);
            }
        } else if !self.semanticdb_hinted.swap(true, Ordering::SeqCst) {
            self.notify(
                "build/showMessage",
                json!({"type": MSG_WARNING, "message": format!("scpk compiles without SemanticDB, so Metals can't find references, rename, implementations or show run/test code lenses. Set `ide: {{semanticdb: true}}` in {} to enable it for scpk compile and scpk bsp alike.", model.project.setting_file("ide"))}),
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
            if model.target(r).contains_source(&file) {
                targets.push(json!({"uri": uri}));
            }
        }
        Ok(json!({"targets": targets}))
    }

    pub(super) fn options(&self, params: &Value, scala: bool) -> Rpc<Value> {
        let model = self.model()?;
        let queries = model.project.queries().map_err(internal)?;
        let compiler = if scala { Compiler::Scala } else { Compiler::Java };
        let mut items = Vec::new();
        for r in Self::refs(&model, &params["targets"], false)? {
            let Some(opts) = queries.options(r.output(), compiler).map_err(internal)? else { continue };
            items.push(json!({
                "target": {"uri": r.uri},
                "options": if scala { display_scalac_options(&model, opts.options) } else { opts.options },
                "classpath": opts.classpath.iter().map(|p| classpath_uri(&model.display_path(p))).collect::<Vec<_>>(),
                "classDirectory": dir_uri(&model.display_path(&opts.class_directory)),
            }));
        }
        Ok(json!({"items": items}))
    }

    pub(super) fn dependency_sources(&self, params: &Value) -> Rpc<Value> {
        let model = self.model()?;
        let queries = model.project.queries().map_err(internal)?;
        let refs = Self::refs(&model, &params["targets"], false)?;
        let targets: Vec<_> = refs.iter().map(TargetRef::output).collect();
        let mut warnings = Vec::new();
        let sources = queries.dependency_sources(&targets, &mut warnings);
        warnings.into_iter().for_each(|w| self.log_message(MSG_WARNING, w, None));
        let items: Vec<_> = refs
            .iter()
            .zip(sources)
            .map(|(r, jars)| {
                let uris: Vec<_> = jars.iter().map(|jar| file_uri(jar)).collect();
                json!({"target": {"uri": r.uri}, "sources": uris})
            })
            .collect();
        Ok(json!({"items": items}))
    }

    pub(super) fn dependency_modules(&self, params: &Value) -> Rpc<Value> {
        let model = self.model()?;
        let queries = model.project.queries().map_err(internal)?;
        let refs = Self::refs(&model, &params["targets"], false)?;
        let targets: Vec<_> = refs.iter().map(TargetRef::output).collect();
        let mut items = Vec::new();
        for (r, dependencies) in refs.iter().zip(queries.dependencies(&targets).map_err(internal)?) {
            let mut modules = Vec::new();
            for d in dependencies {
                let mut artifacts = vec![json!({"uri": file_uri(&d.path), "classifier": d.classifier})];
                if let Some(src) = d.sources {
                    artifacts.push(json!({"uri": file_uri(&src), "classifier": "sources"}));
                }
                modules.push(json!({
                    "name": format!("{}:{}", d.organization, d.name), "version": d.version, "dataKind": "maven",
                    "data": {"organization": d.organization, "name": d.name, "version": d.version, "artifacts": artifacts},
                }));
            }
            items.push(json!({"target": {"uri": r.uri}, "modules": modules}));
        }
        Ok(json!({"items": items}))
    }

    pub(super) fn jvm_environment(&self, params: &Value, tests: bool) -> Rpc<Value> {
        let model = self.model()?;
        let queries = model.project.queries().map_err(internal)?;
        let mut items = Vec::new();
        for r in Self::refs(&model, &params["targets"], false)? {
            let env = queries.environment(r.output(), tests).map_err(internal)?;
            let main_classes: Vec<Value> =
                env.main_classes.iter().map(|c| json!({"className": c, "arguments": []})).collect();
            items.push(json!({
                "target": {"uri": r.uri},
                "classpath": env.classpath.iter().map(|p| classpath_uri(&model.display_path(p))).collect::<Vec<_>>(),
                "jvmOptions": env.jvm_options,
                "workingDirectory": file_uri(&model.display_path(&env.working_directory)),
                "environmentVariables": env.env,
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
        let queries = model.project.queries().map_err(internal)?;
        let mut items = Vec::new();
        for r in refs {
            match queries.test_suites(r.output(), flag) {
                Ok(TestSuites::Found(suites)) => {
                    for (framework, classes) in suites {
                        items.push(json!({"target": {"uri": r.uri}, "framework": framework, "classes": classes}));
                    }
                }
                Ok(TestSuites::Cancelled) => {
                    return Err((REQUEST_CANCELLED, "request cancelled".into()));
                }
                Err(e) => self.log_message(MSG_WARNING, format!("test discovery in {}: {e}", r.variant), None),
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
