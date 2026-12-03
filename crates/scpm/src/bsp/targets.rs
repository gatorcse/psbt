use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::compile::{self, Toolchain, classes_dir};
use crate::ide::{self, file_uri};
use crate::install::{self, ClasspathKind};
use crate::lock;
use crate::lockfile::ClasspathEntry;
use crate::report::{Diagnostic, Severity};
use crate::testing::{self, test_classes_dir};

use super::model::{Model, TargetRef};
use super::protocol::{bsp_diagnostic, classpath_uri, dir_uri, internal, uri_to_path};
use super::{INVALID_PARAMS, MSG_ERROR, MSG_WARNING, Rpc, Server};

pub(super) fn scan_main_classes(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).standard_filters(false).build().flatten() {
        let p = entry.path();
        if p.extension().is_none_or(|e| e != "class")
            || p.file_name().is_some_and(|n| n.to_string_lossy().contains("-info"))
        {
            continue;
        }
        if let Some(name) = std::fs::read(p).ok().and_then(|b| class_main(&b)) {
            found.push(name);
        }
    }
    found.sort();
    found
}

/// The class's binary name if it is public and has `public static void main(String[])`.
fn class_main(b: &[u8]) -> Option<String> {
    struct Cursor<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> Cursor<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let s = self.b.get(self.i..self.i + n)?;
            self.i += n;
            Some(s)
        }
        fn u2(&mut self) -> Option<u16> {
            self.take(2).map(|s| u16::from_be_bytes([s[0], s[1]]))
        }
        fn u4(&mut self) -> Option<u32> {
            self.take(4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        }
        fn skip_attributes(&mut self) -> Option<()> {
            for _ in 0..self.u2()? {
                self.take(2)?;
                let len = self.u4()? as usize;
                self.take(len)?;
            }
            Some(())
        }
    }
    let mut c = Cursor { b, i: 0 };
    if c.u4()? != 0xCAFE_BABE {
        return None;
    }
    c.take(4)?;
    let count = c.u2()?;
    let mut utf8: HashMap<u16, &[u8]> = HashMap::new();
    let mut classes: HashMap<u16, u16> = HashMap::new();
    let mut idx = 1u16;
    while idx < count {
        let tag = c.take(1)?[0];
        match tag {
            1 => {
                let len = c.u2()? as usize;
                utf8.insert(idx, c.take(len)?);
            }
            7 => {
                let name = c.u2()?;
                classes.insert(idx, name);
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                c.take(4)?;
            }
            5 | 6 => {
                c.take(8)?;
                idx += 1;
            }
            8 | 16 | 19 | 20 => {
                c.take(2)?;
            }
            15 => {
                c.take(3)?;
            }
            _ => return None,
        }
        idx += 1;
    }
    let access = c.u2()?;
    let this = c.u2()?;
    c.take(2)?;
    let interfaces = c.u2()? as usize;
    c.take(2 * interfaces)?;
    for _ in 0..c.u2()? {
        c.take(6)?;
        c.skip_attributes()?;
    }
    let mut has_main = false;
    for _ in 0..c.u2()? {
        let flags = c.u2()?;
        let name = c.u2()?;
        let desc = c.u2()?;
        c.skip_attributes()?;
        if flags & 0x0009 == 0x0009
            && utf8.get(&name) == Some(&&b"main"[..])
            && utf8.get(&desc) == Some(&&b"([Ljava/lang/String;)V"[..])
        {
            has_main = true;
        }
    }
    if !has_main || access & 0x0001 == 0 {
        return None;
    }
    let name = utf8.get(classes.get(&this)?)?;
    Some(modified_utf8(name)?.replace('/', "."))
}

/// Decodes a class file's modified UTF-8 (JVMS §4.4.7): one to three bytes per UTF-16 unit,
/// `C0 80` for NUL, and supplementary characters as surrogate pairs of three bytes each.
pub(super) fn modified_utf8(bytes: &[u8]) -> Option<String> {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let cont = |b: Option<&u8>| b.filter(|b| *b & 0xC0 == 0x80).map(|b| u16::from(*b & 0x3F));
    while i < bytes.len() {
        let b = bytes[i];
        if b & 0x80 == 0 && b != 0 {
            units.push(u16::from(b));
            i += 1;
        } else if b & 0xE0 == 0xC0 {
            units.push((u16::from(b & 0x1F) << 6) | cont(bytes.get(i + 1))?);
            i += 2;
        } else if b & 0xF0 == 0xE0 {
            units.push((u16::from(b & 0x0F) << 12) | (cont(bytes.get(i + 1))? << 6) | cont(bytes.get(i + 2))?);
            i += 3;
        } else {
            return None;
        }
    }
    String::from_utf16(&units).ok()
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
        if self.metals.load(Ordering::SeqCst)
            && scala
            && !install::semanticdb_enabled(&model.ws)
            && !self.semanticdb_hinted.swap(true, Ordering::SeqCst)
        {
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
                "options": if scala { opts.scalac } else { opts.javac },
                "classpath": classpath.iter().map(|p| classpath_uri(p)).collect::<Vec<_>>(),
                "classDirectory": dir_uri(&out),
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
                model.ws.module(&v.module).map(|m| model.ws.root.join(&m.dir)).unwrap_or_else(|| model.ws.root.clone())
            } else {
                model.ws.root.clone()
            };
            let main_classes: Vec<Value> = if tests {
                Vec::new()
            } else {
                main_classes(&model, &r).into_iter().map(|c| json!({"className": c, "arguments": []})).collect()
            };
            items.push(json!({
                "target": {"uri": r.uri},
                "classpath": classpath.iter().map(|p| classpath_uri(p)).collect::<Vec<_>>(),
                "jvmOptions": v.jvm_options,
                "workingDirectory": file_uri(&cwd),
                "environmentVariables": v.env,
                "mainClasses": main_classes,
            }));
        }
        Ok(json!({"items": items}))
    }

    /// Test classes from the test runner's own discovery, cached per variant until its tests
    /// recompile (keyed by the test-compile fingerprint). Uncompiled tests list nothing.
    pub(super) fn scala_test_classes(&self, params: &Value) -> Rpc<Value> {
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
            let fp_file = model.ws.root.join(".scpm/out").join(&v.id).join("test-fingerprint");
            let Ok(fingerprint) = std::fs::read_to_string(&fp_file) else { continue };
            if let Some((fp, uri, cached)) = lock(&self.test_classes).get(&v.id)
                && *fp == fingerprint
                && *uri == r.uri
            {
                items.extend(cached.iter().cloned());
                continue;
            }
            match testing::discover_tests(&tc, v) {
                Ok(suites) => {
                    let found: Vec<Value> = suites
                        .into_iter()
                        .map(|(framework, classes)| json!({"target": {"uri": r.uri}, "framework": framework, "classes": classes}))
                        .collect();
                    lock(&self.test_classes).insert(v.id.clone(), (fingerprint, r.uri.clone(), found.clone()));
                    items.extend(found);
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
