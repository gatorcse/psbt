//! Extracts structured sbt build metadata (projects, settings, dependencies, resolvers,
//! compiler plugins, cross-version overrides, and warnings) from parsed `.sbt` and `project/*.scala` ASTs.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::config::VersionScheme;
use crate::coord::CrossKind;
use crate::platform::Platform;
use crate::workspace::Scope;

use super::ImportWarning;
use super::parser::{Expr, MatchCase, Spanned, Stmt, StrPart};
use super::plugins::{PluginCapabilities, map_plugin};

/// Cross-project source layout from `sbt-crossproject`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossType {
    Full,
    Pure,
    Dummy,
}

/// A parsed external Maven/Scala dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDep {
    pub org: String,
    pub name: String,
    pub version: String,
    pub cross: CrossKind,
    /// `true` when declared with sbt's `%%%` (Scala + platform cross-version); `false` for `%` and `%%`.
    pub platform_cross: bool,
    pub scope: Scope,
    pub exclude: Vec<String>,
    pub classifier: Option<String>,
    pub transitive: Option<bool>,
    pub is_compiler_plugin: bool,
    pub optional_mapped: bool,
    pub line: usize,
}

impl ParsedDep {
    pub fn coord_string(&self) -> String {
        let sep = match self.cross {
            CrossKind::Java => ":",
            CrossKind::Binary => "::",
            CrossKind::Full => ":::",
        };
        format!("{}{sep}{}", self.org, self.name)
    }
}

/// A parsed Maven resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedResolver {
    /// `"central"` for Maven Central, or a custom repository id.
    pub id: String,
    /// `None` only for built-in `"central"`.
    pub url: Option<String>,
}

/// A `.dependsOn(...)` edge between sbt projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDep {
    pub target_var: String,
    pub scope: Scope,
    pub has_test_to_test: bool,
    pub line: usize,
}

/// Per-variant overrides collected from `CrossVersion.partialVersion`, `scalaBinaryVersion`,
/// or `.jvmSettings(...)` / `.jsSettings(...)` / `.nativeSettings(...)`.
#[derive(Debug, Clone, Default)]
pub struct VariantOverlay {
    pub scalac_options: Vec<String>,
    pub javac_options: Vec<String>,
    pub dependencies: Vec<ParsedDep>,
    pub compiler_plugins: Vec<ParsedDep>,
    pub jvm_options: Vec<String>,
    pub env: IndexMap<String, String>,
}

/// Settings extracted from a scope (`ThisBuild`, root `build.sbt`, or a specific project).
#[derive(Debug, Clone, Default)]
pub struct ExtractedSettings {
    pub name: Option<String>,
    pub organization: Option<String>,
    pub version: Option<String>,
    pub scala_version: Option<String>,
    pub cross_scala_versions: Vec<String>,
    pub auto_scala_library: Option<bool>,
    pub cross_paths: Option<bool>,
    pub dependencies: Vec<ParsedDep>,
    pub overrides: Vec<ParsedDep>,
    pub compiler_plugins: Vec<ParsedDep>,
    pub scalac_options: Vec<String>,
    pub javac_options: Vec<String>,
    pub main_class: Option<String>,
    pub fork: Option<bool>,
    pub jvm_options: Vec<String>,
    pub env: IndexMap<String, String>,
    pub resolvers: Vec<ParsedResolver>,
    pub version_scheme: Option<VersionScheme>,
    pub publish: Option<bool>,
    pub platforms: Vec<Platform>,
    pub variant_overrides: IndexMap<String, VariantOverlay>,
}

impl ExtractedSettings {
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.organization.is_none()
            && self.version.is_none()
            && self.scala_version.is_none()
            && self.cross_scala_versions.is_empty()
            && self.auto_scala_library.is_none()
            && self.cross_paths.is_none()
            && self.dependencies.is_empty()
            && self.overrides.is_empty()
            && self.compiler_plugins.is_empty()
            && self.scalac_options.is_empty()
            && self.javac_options.is_empty()
            && self.main_class.is_none()
            && self.fork.is_none()
            && self.jvm_options.is_empty()
            && self.env.is_empty()
            && self.resolvers.is_empty()
            && self.version_scheme.is_none()
            && self.publish.is_none()
            && self.platforms.is_empty()
            && self.variant_overrides.is_empty()
    }

    pub fn merge_from(&mut self, other: &ExtractedSettings) {
        if other.name.is_some() {
            self.name = other.name.clone();
        }
        if other.organization.is_some() {
            self.organization = other.organization.clone();
        }
        if other.version.is_some() {
            self.version = other.version.clone();
        }
        if other.scala_version.is_some() {
            self.scala_version = other.scala_version.clone();
        }
        if !other.cross_scala_versions.is_empty() {
            self.cross_scala_versions = other.cross_scala_versions.clone();
        }
        if other.auto_scala_library.is_some() {
            self.auto_scala_library = other.auto_scala_library;
        }
        if other.cross_paths.is_some() {
            self.cross_paths = other.cross_paths;
        }
        self.dependencies.extend(other.dependencies.iter().cloned());
        self.overrides.extend(other.overrides.iter().cloned());
        self.compiler_plugins.extend(other.compiler_plugins.iter().cloned());
        self.scalac_options.extend(other.scalac_options.iter().cloned());
        self.javac_options.extend(other.javac_options.iter().cloned());
        if other.main_class.is_some() {
            self.main_class = other.main_class.clone();
        }
        if other.fork.is_some() {
            self.fork = other.fork;
        }
        self.jvm_options.extend(other.jvm_options.iter().cloned());
        for (k, v) in &other.env {
            self.env.insert(k.clone(), v.clone());
        }
        for r in &other.resolvers {
            if !self.resolvers.contains(r) {
                self.resolvers.push(r.clone());
            }
        }
        if other.version_scheme.is_some() {
            self.version_scheme = other.version_scheme;
        }
        if other.publish.is_some() {
            self.publish = other.publish;
        }
        for &p in &other.platforms {
            if !self.platforms.contains(&p) {
                self.platforms.push(p);
            }
        }
        for (sel, ov) in &other.variant_overrides {
            let entry = self.variant_overrides.entry(sel.clone()).or_default();
            entry.scalac_options.extend(ov.scalac_options.iter().cloned());
            entry.javac_options.extend(ov.javac_options.iter().cloned());
            entry.dependencies.extend(ov.dependencies.iter().cloned());
            entry.compiler_plugins.extend(ov.compiler_plugins.iter().cloned());
            entry.jvm_options.extend(ov.jvm_options.iter().cloned());
            for (k, v) in &ov.env {
                entry.env.insert(k.clone(), v.clone());
            }
        }
    }
}

/// One sbt project (`lazy val core = (project in file("modules/core"))...`).
#[derive(Debug, Clone)]
pub struct SbtProject {
    pub var_name: String,
    pub dir: String,
    pub platforms: Vec<Platform>,
    pub cross_type: Option<CrossType>,
    pub depends_on: Vec<ProjectDep>,
    pub aggregates: Vec<String>,
    pub settings: ExtractedSettings,
    pub line: usize,
}

/// Complete extracted model of an sbt build.
#[derive(Debug, Clone, Default)]
pub struct SbtBuild {
    pub sbt_version: Option<String>,
    pub build_settings: ExtractedSettings,
    pub root_settings: ExtractedSettings,
    pub projects: IndexMap<String, SbtProject>,
    /// Aliases such as `lazy val coreJVM = core.jvm` mapping `"coreJVM"` -> `"core"`.
    pub project_aliases: HashMap<String, String>,
    pub plugins: PluginCapabilities,
    pub warnings: Vec<ImportWarning>,
}

#[derive(Debug)]
enum LookupResult<'a, T> {
    Found(&'a T),
    Ambiguous(Vec<String>),
    NotFound,
}

#[derive(Debug)]
struct SymbolTable<T> {
    /// Unqualified top-level `val`/`def` bindings (e.g., `val chosen = "3.3.4"` in `build.sbt`).
    locals: HashMap<String, T>,
    /// Qualified object members (e.g., `Versions.chosen`).
    qualified: HashMap<String, T>,
    /// Short member name -> sorted, deduplicated qualified keys (e.g., `"chosen"` -> `["A.chosen", "B.chosen"]`).
    by_short_name: HashMap<String, Vec<String>>,
}

impl<T> Default for SymbolTable<T> {
    fn default() -> Self {
        Self { locals: HashMap::new(), qualified: HashMap::new(), by_short_name: HashMap::new() }
    }
}

impl<T> SymbolTable<T> {
    fn insert(&mut self, prefix: Option<&str>, name: &str, val: T) {
        if let Some(p) = prefix {
            let full = format!("{p}.{name}");
            self.qualified.insert(full.clone(), val);
            let entries = self.by_short_name.entry(name.to_string()).or_default();
            if !entries.contains(&full) {
                entries.push(full);
                entries.sort();
            }
        } else {
            self.locals.insert(name.to_string(), val);
        }
    }

    fn lookup(&self, key: &str, current_prefix: Option<&str>) -> LookupResult<'_, T> {
        if key.contains('.') {
            if let Some(v) = self.qualified.get(key) {
                return LookupResult::Found(v);
            }
            // Support package-prefixed references like `mybuild.Versions.cats` matching `Versions.cats`,
            // while never collapsing a qualified name to an unrelated bare short name.
            let mut rest = key;
            while let Some((_, tail)) = rest.split_once('.') {
                if !tail.contains('.') {
                    break;
                }
                if let Some(v) = self.qualified.get(tail) {
                    return LookupResult::Found(v);
                }
                rest = tail;
            }
            return LookupResult::NotFound;
        }

        // Inside an `object Foo { ... }`, resolve members of enclosing object(s) first.
        if let Some(mut p) = current_prefix {
            loop {
                let candidate = format!("{p}.{key}");
                if let Some(v) = self.qualified.get(&candidate) {
                    return LookupResult::Found(v);
                }
                match p.rsplit_once('.') {
                    Some((parent, _)) => p = parent,
                    None => break,
                }
            }
        }

        // Build-local top-level `val` bindings always take precedence over qualified object members.
        if let Some(v) = self.locals.get(key) {
            return LookupResult::Found(v);
        }

        // Fall back to an unqualified object member only when unambiguous.
        if let Some(candidates) = self.by_short_name.get(key) {
            if candidates.len() == 1 {
                if let Some(v) = self.qualified.get(&candidates[0]) {
                    return LookupResult::Found(v);
                }
            } else if candidates.len() > 1 {
                return LookupResult::Ambiguous(candidates.clone());
            }
        }

        LookupResult::NotFound
    }
}

/// Symbol environment populated from `project/*.scala` and `val`s in `.sbt` files.
#[derive(Debug, Default)]
pub struct SymbolEnv {
    strings: SymbolTable<String>,
    string_lists: SymbolTable<Vec<String>>,
    deps: SymbolTable<Vec<ParsedDep>>,
    resolvers: SymbolTable<Vec<ParsedResolver>>,
    settings_exprs: SymbolTable<Vec<Spanned<Expr>>>,
    current_prefix: Option<String>,
    track_ambiguities: bool,
    ambiguities: RefCell<Vec<(String, Vec<String>)>>,
}

impl SymbolEnv {
    fn insert_string(&mut self, prefix: Option<&str>, name: &str, val: String) {
        self.strings.insert(prefix, name, val);
    }

    fn insert_string_list(&mut self, prefix: Option<&str>, name: &str, val: Vec<String>) {
        self.string_lists.insert(prefix, name, val);
    }

    fn insert_deps(&mut self, prefix: Option<&str>, name: &str, val: Vec<ParsedDep>) {
        self.deps.insert(prefix, name, val);
    }

    fn insert_resolvers(&mut self, prefix: Option<&str>, name: &str, val: Vec<ParsedResolver>) {
        self.resolvers.insert(prefix, name, val);
    }

    fn insert_settings(&mut self, prefix: Option<&str>, name: &str, val: Vec<Spanned<Expr>>) {
        self.settings_exprs.insert(prefix, name, val);
    }

    fn resolve_lookup<'a, T>(&'a self, key: &str, res: LookupResult<'a, T>) -> Option<&'a T> {
        match res {
            LookupResult::Found(v) => Some(v),
            LookupResult::Ambiguous(candidates) => {
                if self.track_ambiguities {
                    let mut list = self.ambiguities.borrow_mut();
                    if !list.iter().any(|(k, c)| k == key && c == &candidates) {
                        list.push((key.to_string(), candidates));
                    }
                }
                None
            }
            LookupResult::NotFound => None,
        }
    }

    fn flush_ambiguities(&self, file: &str, line: usize, warnings: &mut Vec<ImportWarning>) {
        let items = std::mem::take(&mut *self.ambiguities.borrow_mut());
        for (key, candidates) in items {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(line),
                kind: "ambiguous-symbol",
                message: format!(
                    "unqualified symbol `{key}` is ambiguous across multiple object members ({}); qualify it explicitly or set the value manually",
                    candidates.join(", ")
                ),
            });
        }
    }

    fn lookup_string(&self, key: &str) -> Option<&str> {
        self.resolve_lookup(key, self.strings.lookup(key, self.current_prefix.as_deref())).map(String::as_str)
    }

    fn lookup_string_list(&self, key: &str) -> Option<&[String]> {
        self.resolve_lookup(key, self.string_lists.lookup(key, self.current_prefix.as_deref())).map(Vec::as_slice)
    }

    fn lookup_deps(&self, key: &str) -> Option<&[ParsedDep]> {
        self.resolve_lookup(key, self.deps.lookup(key, self.current_prefix.as_deref())).map(Vec::as_slice)
    }

    fn lookup_resolvers(&self, key: &str) -> Option<&[ParsedResolver]> {
        self.resolve_lookup(key, self.resolvers.lookup(key, self.current_prefix.as_deref())).map(Vec::as_slice)
    }

    fn lookup_settings(&self, key: &str) -> Option<&[Spanned<Expr>]> {
        self.resolve_lookup(key, self.settings_exprs.lookup(key, self.current_prefix.as_deref())).map(Vec::as_slice)
    }
}

/// Parses `project/build.properties` for `sbt.version=...`.
pub fn parse_build_properties(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=').or_else(|| trimmed.split_once(':'))
            && k.trim() == "sbt.version"
        {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Extracts all information from parsed `project/*.scala`, `project/*.sbt`, and root `*.sbt` files.
pub fn extract_build(
    sbt_version: Option<String>,
    project_scala_files: &[(String, Vec<Spanned<Stmt>>)],
    plugin_sbt_files: &[(String, Vec<Spanned<Stmt>>)],
    root_sbt_files: &[(String, Vec<Spanned<Stmt>>)],
) -> SbtBuild {
    let mut build = SbtBuild { sbt_version, ..Default::default() };
    let mut env = SymbolEnv::default();

    // Multi-pass constant / dependency / settings-list collection from project/*.scala and *.sbt.
    for _pass in 0..4 {
        for (_, stmts) in project_scala_files {
            collect_env_stmts(stmts, None, &mut env);
        }
        for (_, stmts) in plugin_sbt_files {
            collect_env_stmts(stmts, None, &mut env);
        }
        for (_, stmts) in root_sbt_files {
            collect_env_stmts(stmts, None, &mut env);
        }
    }
    env.current_prefix = None;
    env.ambiguities.borrow_mut().clear();
    env.track_ambiguities = true;

    // Extract plugins from `project/*.sbt`.
    for (file, stmts) in plugin_sbt_files {
        for stmt in stmts {
            extract_plugin_stmt(stmt, file, &env, &mut build.plugins, &mut build.warnings);
            env.flush_ambiguities(file, stmt.line, &mut build.warnings);
        }
    }

    // Extract root `*.sbt` files.
    for (file, stmts) in root_sbt_files {
        for stmt in stmts {
            extract_root_stmt(stmt, file, &env, &mut build);
            env.flush_ambiguities(file, stmt.line, &mut build.warnings);
        }
    }

    build
}

fn collect_env_stmts(stmts: &[Spanned<Stmt>], prefix: Option<&str>, env: &mut SymbolEnv) {
    let prev_prefix = env.current_prefix.clone();
    env.current_prefix = prefix.map(str::to_string);
    for stmt in stmts {
        match &stmt.node {
            Stmt::ObjectDef { name, body } => {
                let next_prefix = match prefix {
                    Some(p) => format!("{p}.{name}"),
                    None => name.clone(),
                };
                collect_env_stmts(body, Some(&next_prefix), env);
                env.current_prefix = prefix.map(str::to_string);
            }
            Stmt::ValDef { name, value, .. } | Stmt::DefDef { name, value } => {
                // Don't treat project definitions as plain value constants
                if is_project_expr(&value.node) || is_project_alias_expr(&value.node).is_some() {
                    continue;
                }
                if let Some(s) = eval_string(&value.node, env) {
                    env.insert_string(prefix, name, s);
                } else if let Some(dep) = eval_dep(&value.node, value.line, env, Scope::Compile, false) {
                    env.insert_deps(prefix, name, vec![dep]);
                } else if let Some(deps) = eval_dep_list(&value.node, env, Scope::Compile)
                    && !deps.is_empty()
                {
                    env.insert_deps(prefix, name, deps);
                } else if let Some(list) = eval_string_list(&value.node, env)
                    && !list.is_empty()
                {
                    env.insert_string_list(prefix, name, list);
                } else if let Some(rs) = eval_resolver_list(&value.node, env)
                    && !rs.is_empty()
                {
                    env.insert_resolvers(prefix, name, rs);
                } else if let Some(items) = extract_settings_seq(&value.node) {
                    env.insert_settings(prefix, name, items);
                }
            }
            _ => {}
        }
    }
    env.current_prefix = prev_prefix;
}

fn extract_settings_seq(expr: &Expr) -> Option<Vec<Spanned<Expr>>> {
    let items = unpack_seq_expr(expr)?;
    let has_setting = items.iter().any(|item| is_setting_like_expr(&item.node));
    if has_setting { Some(items) } else { None }
}

fn is_setting_like_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Infix { op, .. } if matches!(op.as_str(), ":=" | "+=" | "++=" | "-=" | "--=" | "~=") => true,
        Expr::Apply { func, .. } => {
            matches!(expr_head_name(&func.node).as_deref(), Some("addCompilerPlugin" | "inConfig"))
        }
        _ => false,
    }
}

fn extract_plugin_stmt(
    stmt: &Spanned<Stmt>,
    file: &str,
    env: &SymbolEnv,
    caps: &mut PluginCapabilities,
    warnings: &mut Vec<ImportWarning>,
) {
    match &stmt.node {
        Stmt::Expr(expr) => {
            if let Expr::Apply { func, args } = &expr.node
                && expr_head_name(&func.node).as_deref() == Some("addSbtPlugin")
            {
                for arg in args {
                    if let Some(dep) = eval_dep(&arg.node, arg.line, env, Scope::Compile, false) {
                        map_plugin(&dep.org, &dep.name, &dep.version, file, arg.line, caps, warnings);
                    } else {
                        warnings.push(ImportWarning {
                            file: Some(file.to_string()),
                            line: Some(arg.line),
                            kind: "plugin",
                            message: "could not statically resolve `addSbtPlugin(...)` arguments; review manually"
                                .to_string(),
                        });
                    }
                }
            }
        }
        Stmt::ValDef { value, .. } => {
            check_unsupported_key_def(value, file, warnings);
        }
        _ => {}
    }
}

fn extract_root_stmt(stmt: &Spanned<Stmt>, file: &str, env: &SymbolEnv, build: &mut SbtBuild) {
    match &stmt.node {
        Stmt::Package(_) | Stmt::Import(_) | Stmt::ObjectDef { .. } => {}
        Stmt::ValDef { name, value, .. } => {
            if check_unsupported_key_def(value, file, &mut build.warnings) {
                return;
            }
            if let Some(target_var) = is_project_alias_expr(&value.node) {
                build.project_aliases.insert(name.clone(), target_var);
                return;
            }
            if is_project_expr(&value.node) {
                let project = extract_project(name, value, file, env, &mut build.warnings);
                build.projects.insert(name.clone(), project);
                return;
            }
            // Regular `val` constant (already captured in env); check if it holds unsupported `Def.task`
            check_def_task_expr(value, file, &mut build.warnings);
        }
        Stmt::DefDef { value, .. } => {
            check_def_task_expr(value, file, &mut build.warnings);
        }
        Stmt::Expr(expr) => {
            apply_top_level_expr(expr, file, env, build);
        }
    }
}

fn check_unsupported_key_def(value: &Spanned<Expr>, file: &str, warnings: &mut Vec<ImportWarning>) -> bool {
    let head = match &value.node {
        Expr::Apply { func, .. } => expr_head_name(&func.node),
        _ => None,
    };
    match head.as_deref() {
        Some(k @ ("taskKey" | "TaskKey" | "settingKey" | "SettingKey" | "inputKey" | "InputKey")) => {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(value.line),
                kind: "unsupported-construct",
                message: format!(
                    "custom sbt `{k}` definition has no direct scpm equivalent; migrate custom workflows to `mise` tasks"
                ),
            });
            true
        }
        _ => false,
    }
}

fn check_def_task_expr(expr: &Spanned<Expr>, file: &str, warnings: &mut Vec<ImportWarning>) -> bool {
    if let Some(def_kind) = find_def_construct(&expr.node) {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(expr.line),
            kind: "unsupported-construct",
            message: format!(
                "`{def_kind}` dynamic sbt expression cannot be imported declaratively; review and migrate manually"
            ),
        });
        true
    } else {
        false
    }
}

fn find_def_construct(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::Apply { func, args } => {
            if let Some(path) = dotted_path(&func.node) {
                match path.as_str() {
                    "Def.task" => return Some("Def.task"),
                    "Def.setting" => return Some("Def.setting"),
                    "Def.taskDyn" => return Some("Def.taskDyn"),
                    "Def.settingDyn" => return Some("Def.settingDyn"),
                    "Def.inputTask" => return Some("Def.inputTask"),
                    "Def.inputTaskDyn" => return Some("Def.inputTaskDyn"),
                    _ => {}
                }
            }
            if let Some(k) = find_def_construct(&func.node) {
                return Some(k);
            }
            for a in args {
                if let Some(k) = find_def_construct(&a.node) {
                    return Some(k);
                }
            }
            None
        }
        Expr::Select { target, .. } => find_def_construct(&target.node),
        Expr::Block(stmts) => {
            for s in stmts {
                if let Stmt::Expr(e) = &s.node
                    && let Some(k) = find_def_construct(&e.node)
                {
                    return Some(k);
                }
            }
            None
        }
        _ => None,
    }
}

/// Checks if an expression is a project platform alias like `core.jvm`, `core.js`, `core.native`.
fn is_project_alias_expr(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Select { target, name } if matches!(name.as_str(), "jvm" | "js" | "native") => {
            if let Expr::Ident(base) = &target.node {
                return Some(base.clone());
            }
            None
        }
        _ => None,
    }
}

/// Checks if an expression defines an sbt `Project` or `CrossProject`.
fn is_project_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(s) => s == "project",
        Expr::Infix { lhs, op, .. } if op == "in" => is_project_expr(&lhs.node),
        Expr::Select { target, .. } => is_project_expr(&target.node),
        Expr::Apply { func, .. } => {
            if matches!(expr_head_name(&func.node).as_deref(), Some("Project" | "crossProject")) {
                return true;
            }
            is_project_expr(&func.node)
        }
        _ => false,
    }
}

fn extract_project(
    var_name: &str,
    expr: &Spanned<Expr>,
    file: &str,
    env: &SymbolEnv,
    warnings: &mut Vec<ImportWarning>,
) -> SbtProject {
    let mut project = SbtProject {
        var_name: var_name.to_string(),
        dir: var_name.to_string(),
        platforms: Vec::new(),
        cross_type: None,
        depends_on: Vec::new(),
        aggregates: Vec::new(),
        settings: ExtractedSettings::default(),
        line: expr.line,
    };

    // Unwind the fluent builder chain from root to outermost call so calls apply in order.
    let mut chain = Vec::new();
    unwind_project_chain(expr, &mut chain);

    for step in chain {
        match step {
            ProjectStep::BaseProject => {}
            ProjectStep::ProjectCtor { name, dir } => {
                if let Some(n) = name.and_then(|e| eval_string(&e.node, env)) {
                    project.settings.name = Some(n);
                }
                if let Some(d) = dir.and_then(|e| eval_file_path(&e.node, env)) {
                    project.dir = normalize_rel_dir(&d);
                }
            }
            ProjectStep::CrossProject { platforms } => {
                for p_expr in platforms {
                    if let Some(p) = eval_platform(&p_expr.node)
                        && !project.platforms.contains(&p)
                    {
                        project.platforms.push(p);
                    }
                }
                if project.cross_type.is_none() {
                    // sbt-crossproject defaults to CrossType.Full
                    project.cross_type = Some(CrossType::Full);
                }
            }
            ProjectStep::InDir(dir_expr) => {
                if let Some(d) = eval_file_path(&dir_expr.node, env) {
                    project.dir = normalize_rel_dir(&d);
                }
            }
            ProjectStep::Method { name, args, line } => match name.as_str() {
                "in" => {
                    if let Some(first) = args.first()
                        && let Some(d) = eval_file_path(&first.node, env)
                    {
                        project.dir = normalize_rel_dir(&d);
                    }
                }
                "crossType" => {
                    if let Some(first) = args.first() {
                        project.cross_type = eval_cross_type(&first.node);
                    }
                }
                "settings" => {
                    let mut visited = HashSet::new();
                    for arg in args {
                        apply_setting_item(arg, file, env, &mut project.settings, warnings, &mut visited);
                    }
                }
                "jvmSettings" | "jsSettings" | "nativeSettings" => {
                    let selector = match name.as_str() {
                        "jvmSettings" => "jvm",
                        "jsSettings" => "js",
                        _ => "native",
                    };
                    let mut sub = ExtractedSettings::default();
                    let mut visited = HashSet::new();
                    for arg in args {
                        apply_setting_item(arg, file, env, &mut sub, warnings, &mut visited);
                    }
                    merge_settings_into_variant(&mut project.settings, selector, &sub);
                }
                "dependsOn" => {
                    for arg in args {
                        if let Some(dep) = parse_project_dep(arg) {
                            project.depends_on.push(dep);
                        } else {
                            warnings.push(ImportWarning {
                                file: Some(file.to_string()),
                                line: Some(arg.line),
                                kind: "unsupported-construct",
                                message: format!(
                                    "could not parse `.dependsOn(...)` entry on project `{var_name}`; review dependencies manually"
                                ),
                            });
                        }
                    }
                }
                "aggregate" => {
                    for arg in args {
                        if let Some(target) = extract_project_ref(&arg.node) {
                            project.aggregates.push(target);
                        }
                    }
                }
                "enablePlugins" => {
                    for arg in args {
                        let plugin_name = dotted_path(&arg.node).unwrap_or_default();
                        let short = plugin_name.rsplit('.').next().unwrap_or(&plugin_name);
                        match short {
                            "ScalaJSPlugin" => {
                                if !project.platforms.contains(&Platform::Js) {
                                    project.platforms.push(Platform::Js);
                                }
                            }
                            "ScalaNativePlugin" => {
                                if !project.platforms.contains(&Platform::Native) {
                                    project.platforms.push(Platform::Native);
                                }
                            }
                            "BuildInfoPlugin" | "ProtocPlugin" | "Smithy4sCodegenPlugin" => {
                                warnings.push(ImportWarning {
                                    file: Some(file.to_string()),
                                    line: Some(line),
                                    kind: "plugin",
                                    message: format!(
                                        "project `{var_name}` enables `{short}`; configure declarative `generators:` in `scpm.yaml`"
                                    ),
                                });
                            }
                            "JavaAppPackaging" | "DockerPlugin" | "AssemblyPlugin" => {
                                warnings.push(ImportWarning {
                                    file: Some(file.to_string()),
                                    line: Some(line),
                                    kind: "plugin",
                                    message: format!(
                                        "project `{var_name}` enables packaging plugin `{short}`; handle packaging via `mise` tasks"
                                    ),
                                });
                            }
                            "NoPublishPlugin" => {
                                project.settings.publish = Some(false);
                            }
                            "" => {}
                            other => {
                                warnings.push(ImportWarning {
                                    file: Some(file.to_string()),
                                    line: Some(line),
                                    kind: "plugin",
                                    message: format!(
                                        "project `{var_name}` enables sbt plugin `{other}`; review any settings it contributes"
                                    ),
                                });
                            }
                        }
                    }
                }
                "disablePlugins" => {}
                "configure" => {
                    warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(line),
                        kind: "unsupported-construct",
                        message: format!(
                            "project `{var_name}` uses `.configure(...)`; review custom project transformations manually"
                        ),
                    });
                }
                other => {
                    warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(line),
                        kind: "unsupported-construct",
                        message: format!(
                            "unrecognized project builder call `.{other}(...)` on `{var_name}`; review manually"
                        ),
                    });
                }
            },
        }
    }

    project
}

enum ProjectStep<'a> {
    BaseProject,
    ProjectCtor { name: Option<&'a Spanned<Expr>>, dir: Option<&'a Spanned<Expr>> },
    CrossProject { platforms: &'a [Spanned<Expr>] },
    InDir(&'a Spanned<Expr>),
    Method { name: String, args: &'a [Spanned<Expr>], line: usize },
}

fn unwind_project_chain<'a>(expr: &'a Spanned<Expr>, out: &mut Vec<ProjectStep<'a>>) {
    match &expr.node {
        Expr::Ident(s) if s == "project" => {
            out.push(ProjectStep::BaseProject);
        }
        Expr::Infix { lhs, op, rhs } if op == "in" => {
            unwind_project_chain(lhs, out);
            out.push(ProjectStep::InDir(rhs));
        }
        Expr::Apply { func, args } => {
            if let Some(head) = expr_head_name(&func.node) {
                if head == "Project" && matches!(&func.node, Expr::Ident(_)) {
                    out.push(ProjectStep::ProjectCtor { name: args.first(), dir: args.get(1) });
                    return;
                }
                if head == "crossProject" && matches!(&func.node, Expr::Ident(_)) {
                    out.push(ProjectStep::CrossProject { platforms: args });
                    return;
                }
            }
            if let Expr::Select { target, name } = &func.node {
                unwind_project_chain(target, out);
                out.push(ProjectStep::Method { name: name.clone(), args, line: expr.line });
            }
        }
        Expr::Select { target, name } => {
            unwind_project_chain(target, out);
            out.push(ProjectStep::Method { name: name.clone(), args: &[], line: expr.line });
        }
        _ => {}
    }
}

fn eval_file_path(expr: &Expr, env: &SymbolEnv) -> Option<String> {
    match expr {
        Expr::Apply { func, args } if expr_head_name(&func.node).as_deref() == Some("file") => {
            args.first().and_then(|a| eval_string(&a.node, env))
        }
        Expr::Infix { lhs, op, rhs } if op == "/" => {
            let l = eval_file_path(&lhs.node, env)?;
            let r = eval_string(&rhs.node, env)?;
            if l == "." { Some(r) } else { Some(format!("{l}/{r}")) }
        }
        _ => eval_string(expr, env),
    }
}

fn normalize_rel_dir(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." { ".".to_string() } else { trimmed.replace('\\', "/") }
}

fn eval_platform(expr: &Expr) -> Option<Platform> {
    let name = dotted_path(expr)?;
    let short = name.rsplit('.').next().unwrap_or(&name);
    match short {
        "JVMPlatform" => Some(Platform::Jvm),
        "JSPlatform" => Some(Platform::Js),
        "NativePlatform" => Some(Platform::Native),
        _ => None,
    }
}

fn eval_cross_type(expr: &Expr) -> Option<CrossType> {
    let name = dotted_path(expr)?;
    let short = name.rsplit('.').next().unwrap_or(&name);
    match short {
        "Full" => Some(CrossType::Full),
        "Pure" => Some(CrossType::Pure),
        "Dummy" => Some(CrossType::Dummy),
        _ => None,
    }
}

fn parse_project_dep(expr: &Spanned<Expr>) -> Option<ProjectDep> {
    match &expr.node {
        Expr::Ident(name) => Some(ProjectDep {
            target_var: name.clone(),
            scope: Scope::Compile,
            has_test_to_test: false,
            line: expr.line,
        }),
        Expr::Select { target, name } if matches!(name.as_str(), "jvm" | "js" | "native") => {
            if let Expr::Ident(base) = &target.node {
                return Some(ProjectDep {
                    target_var: base.clone(),
                    scope: Scope::Compile,
                    has_test_to_test: false,
                    line: expr.line,
                });
            }
            None
        }
        Expr::Infix { lhs, op, rhs } if op == "%" => {
            let target_var = extract_project_ref(&lhs.node)?;
            let (scope, has_t2t) = parse_project_dep_scope(&rhs.node);
            Some(ProjectDep { target_var, scope, has_test_to_test: has_t2t, line: expr.line })
        }
        _ => None,
    }
}

fn extract_project_ref(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(s) => Some(s.clone()),
        Expr::Select { target, name } if matches!(name.as_str(), "jvm" | "js" | "native") => {
            if let Expr::Ident(base) = &target.node { Some(base.clone()) } else { None }
        }
        // `ProjectRef(...)` or `.project`
        Expr::Apply { func, .. } => extract_project_ref(&func.node),
        _ => None,
    }
}

fn parse_project_dep_scope(expr: &Expr) -> (Scope, bool) {
    match expr {
        Expr::Ident(s) => (scope_from_ident(s).unwrap_or(Scope::Compile), false),
        Expr::Str(s) => {
            let lower = s.to_ascii_lowercase();
            let has_t2t = lower.contains("test->test");
            if lower.contains("compile->compile") || lower.starts_with("compile") {
                (Scope::Compile, has_t2t)
            } else if lower.contains("test") {
                (Scope::Test, has_t2t)
            } else if lower.contains("provided") {
                (Scope::Provided, has_t2t)
            } else if lower.contains("runtime") {
                (Scope::Runtime, has_t2t)
            } else {
                (Scope::Compile, has_t2t)
            }
        }
        _ => (Scope::Compile, false),
    }
}

fn apply_top_level_expr(expr: &Spanned<Expr>, file: &str, env: &SymbolEnv, build: &mut SbtBuild) {
    // Check for top-level `enablePlugins(...)`
    if let Expr::Apply { func, args } = &expr.node
        && expr_head_name(&func.node).as_deref() == Some("enablePlugins")
    {
        for arg in args {
            let plugin_name = dotted_path(&arg.node).unwrap_or_default();
            let short = plugin_name.rsplit('.').next().unwrap_or(&plugin_name);
            match short {
                "ScalaJSPlugin" => {
                    if !build.root_settings.platforms.contains(&Platform::Js) {
                        build.root_settings.platforms.push(Platform::Js);
                    }
                }
                "ScalaNativePlugin" => {
                    if !build.root_settings.platforms.contains(&Platform::Native) {
                        build.root_settings.platforms.push(Platform::Native);
                    }
                }
                "NoPublishPlugin" => {
                    build.root_settings.publish = Some(false);
                }
                "" => {}
                other => {
                    build.warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(expr.line),
                        kind: "plugin",
                        message: format!(
                            "`enablePlugins({other})` was not mapped automatically; review any settings it contributes"
                        ),
                    });
                }
            }
        }
        return;
    }

    // Check for `addCommandAlias(...)`
    if let Expr::Apply { func, args } = &expr.node
        && expr_head_name(&func.node).as_deref() == Some("addCommandAlias")
    {
        let alias = args.first().and_then(|a| eval_string(&a.node, env)).unwrap_or_else(|| "<alias>".into());
        build.warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(expr.line),
            kind: "unsupported-construct",
            message: format!(
                "`addCommandAlias(\"{alias}\", ...)` is not imported; define repo-wide command aliases as `mise` tasks"
            ),
        });
        return;
    }

    // Check if this is a `ThisBuild / ...` or `... in ThisBuild` assignment
    if is_this_build_setting(&expr.node) {
        let mut visited = HashSet::new();
        apply_setting_item(expr, file, env, &mut build.build_settings, &mut build.warnings, &mut visited);
        return;
    }

    let mut visited = HashSet::new();
    apply_setting_item(expr, file, env, &mut build.root_settings, &mut build.warnings, &mut visited);
}

fn is_this_build_setting(expr: &Expr) -> bool {
    if let Expr::Infix { lhs, op, .. } = expr
        && matches!(op.as_str(), ":=" | "+=" | "++=" | "-=" | "--=" | "~=")
    {
        let (scopes, _) = unpack_scoped_key(&lhs.node);
        return scopes.iter().any(|s| matches!(s.as_str(), "ThisBuild" | "Global"));
    }
    false
}

fn apply_setting_item(
    expr: &Spanned<Expr>,
    file: &str,
    env: &SymbolEnv,
    out: &mut ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
    visited_refs: &mut HashSet<String>,
) {
    // Reference to a `val commonSettings = Seq(...)`
    if let Some(path) = dotted_path(&expr.node) {
        if let Some(items) = env.lookup_settings(&path) {
            if visited_refs.insert(path) {
                for item in items {
                    apply_setting_item(item, file, env, out, warnings, visited_refs);
                }
            }
            return;
        }
        env.flush_ambiguities(file, expr.line, warnings);
    }

    // `Seq(setting1, setting2)` or `List(...)` passed inside `.settings(...)`
    if let Some(items) = unpack_seq_expr(&expr.node)
        && items.iter().any(|i| is_setting_like_expr(&i.node))
    {
        for item in &items {
            apply_setting_item(item, file, env, out, warnings, visited_refs);
        }
        return;
    }

    // `addCompilerPlugin(...)` and curried `inConfig(Test)(...)`
    if let Expr::Apply { func, args } = &expr.node {
        if matches!(curried_head_name(&func.node).as_deref(), Some("inConfig")) {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(expr.line),
                kind: "unsupported-construct",
                message: "custom `inConfig(...)` settings block has no direct scpm equivalent; review manually"
                    .to_string(),
            });
            return;
        }
        if expr_head_name(&func.node).as_deref() == Some("addCompilerPlugin") {
            for arg in args {
                if let Some(mut dep) = eval_dep(&arg.node, arg.line, env, Scope::Provided, true) {
                    dep.is_compiler_plugin = true;
                    out.compiler_plugins.push(dep);
                } else {
                    warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(arg.line),
                        kind: "unsupported-construct",
                        message: "could not statically evaluate `addCompilerPlugin(...)`; review manually".to_string(),
                    });
                }
            }
            return;
        }
    }

    // `lhs := rhs` / `lhs += rhs` / `lhs ++= rhs`
    let Expr::Infix { lhs, op, rhs } = &expr.node else {
        check_def_task_expr(expr, file, warnings);
        return;
    };
    if !matches!(op.as_str(), ":=" | "+=" | "++=" | "-=" | "--=" | "~=") {
        check_def_task_expr(expr, file, warnings);
        return;
    }

    // Check for `Def.task` / `Def.setting` / `Def.taskDyn` on the RHS
    if let Some(def_kind) = find_def_construct(&rhs.node) {
        let (scopes, key) = unpack_scoped_key(&lhs.node);
        let key_desc = if scopes.is_empty() { key.clone() } else { format!("{} / {key}", scopes.join(" / ")) };
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(expr.line),
            kind: "unsupported-construct",
            message: format!(
                "`{key_desc} {op} {def_kind} ...` is a dynamic sbt task/setting and cannot be imported automatically; review manually"
            ),
        });
        return;
    }

    let (scopes, key) = unpack_scoped_key(&lhs.node);
    let scope_has = |s: &str| scopes.iter().any(|x| x.eq_ignore_ascii_case(s));

    // Ignore doc-only scalacOptions (`Compile / doc / scalacOptions`) so they don't pollute compile flags
    if scope_has("doc") || scope_has("packageDoc") || scope_has("packageSrc") {
        return;
    }

    match key.as_str() {
        "name" => {
            if let Some(s) = eval_string(&rhs.node, env) {
                out.name = Some(s);
            }
        }
        "organization" => {
            if let Some(s) = eval_string(&rhs.node, env) {
                out.organization = Some(s);
            }
        }
        "version" => {
            if let Some(s) = eval_string(&rhs.node, env) {
                out.version = Some(s);
            }
        }
        "scalaVersion" => {
            if let Some(s) = eval_string(&rhs.node, env) {
                out.scala_version = Some(s);
            } else {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not statically resolve `scalaVersion`; set `scala:` manually".to_string(),
                });
            }
        }
        "crossScalaVersions" => {
            if let Some(list) = eval_string_list(&rhs.node, env) {
                out.cross_scala_versions = list;
            } else {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not statically resolve `crossScalaVersions`; set `scala:` list manually"
                        .to_string(),
                });
            }
        }
        "autoScalaLibrary" => {
            if let Expr::Bool(b) = rhs.node {
                out.auto_scala_library = Some(b);
            }
        }
        "crossPaths" => {
            if let Expr::Bool(b) = rhs.node {
                out.cross_paths = Some(b);
            }
        }
        "libraryDependencies" => {
            let explicit_scope = if scope_has("Test") || scope_has("IntegrationTest") {
                Some(Scope::Test)
            } else if scope_has("Provided") {
                Some(Scope::Provided)
            } else if scope_has("Runtime") {
                Some(Scope::Runtime)
            } else if scope_has("Compile") {
                Some(Scope::Compile)
            } else {
                None
            };
            let default_scope = explicit_scope.unwrap_or(Scope::Compile);
            match op.as_str() {
                ":=" => {
                    clear_deps_for_scope(out, explicit_scope);
                    extract_deps_rhs(rhs, file, env, default_scope, out, warnings);
                }
                "+=" | "++=" => {
                    extract_deps_rhs(rhs, file, env, default_scope, out, warnings);
                }
                "-=" | "--=" => {
                    remove_deps_rhs(rhs, op, file, env, default_scope, out, warnings);
                }
                "~=" => {
                    warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(expr.line),
                        kind: "unsupported-setting",
                        message:
                            "`libraryDependencies ~= ...` transforms dependencies dynamically and cannot be imported automatically; review dependencies manually"
                                .to_string(),
                    });
                }
                _ => {}
            }
        }
        "dependencyOverrides" => {
            if let Some(deps) = eval_dep_or_list(&rhs.node, rhs.line, env, Scope::Compile) {
                out.overrides.extend(deps);
            } else {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not statically resolve `dependencyOverrides`; review `overrides:` manually"
                        .to_string(),
                });
            }
        }
        "scalacOptions" => {
            if scope_has("Test") || scope_has("IntegrationTest") {
                let full_key = format!("{} / scalacOptions", scopes.join(" / "));
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: format!(
                        "`{full_key} {op} ...` is test-scoped; scpm does not support separate test-only `scalacOptions`, so it was skipped"
                    ),
                });
                return;
            }
            if op == ":=" {
                out.scalac_options.clear();
            }
            if !extract_conditional_string_list(rhs, env, |sel, opts| {
                if let Some(sel) = sel {
                    out.variant_overrides.entry(sel).or_default().scalac_options.extend(opts);
                } else {
                    out.scalac_options.extend(opts);
                }
            }) {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message:
                        "could not fully evaluate dynamic `scalacOptions` expression; review `scalacOptions:` manually"
                            .to_string(),
                });
            }
        }
        "javacOptions" => {
            if op == ":=" {
                out.javac_options.clear();
            }
            if !extract_conditional_string_list(rhs, env, |sel, opts| {
                if let Some(sel) = sel {
                    out.variant_overrides.entry(sel).or_default().javac_options.extend(opts);
                } else {
                    out.javac_options.extend(opts);
                }
            }) {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not evaluate `javacOptions` expression; review `javacOptions:` manually"
                        .to_string(),
                });
            }
        }
        "mainClass" => {
            if let Some(mc) = eval_opt_string(&rhs.node, env) {
                out.main_class = mc;
            }
        }
        "fork" => {
            if let Expr::Bool(b) = rhs.node {
                out.fork = Some(b);
                if !b {
                    warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(expr.line),
                        kind: "behavior-difference",
                        message:
                            "`fork := false` has no equivalent in scpm; scpm always runs tests and `run` in forked JVMs"
                                .to_string(),
                    });
                }
            }
        }
        "javaOptions" => {
            if op == ":=" {
                out.jvm_options.clear();
            }
            if let Some(opts) = eval_string_or_list(&rhs.node, env) {
                out.jvm_options.extend(opts);
            } else {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not evaluate `javaOptions`; review `jvmOptions:` manually".to_string(),
                });
            }
        }
        "envVars" => {
            if op == ":=" {
                out.env.clear();
            }
            if let Some(entries) = eval_string_map(&rhs.node, env) {
                for (k, v) in entries {
                    out.env.insert(k, v);
                }
            } else {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(expr.line),
                    kind: "unsupported-setting",
                    message: "could not evaluate `envVars`; review `env:` manually".to_string(),
                });
            }
        }
        "resolvers" => {
            extract_resolvers_rhs(rhs, file, env, &mut out.resolvers, warnings);
        }
        "versionScheme" => {
            if let Some(Some(s)) = eval_opt_string(&rhs.node, env) {
                match parse_version_scheme(&s) {
                    Some(vs) => out.version_scheme = Some(vs),
                    None => warnings.push(ImportWarning {
                        file: Some(file.to_string()),
                        line: Some(expr.line),
                        kind: "unsupported-setting",
                        message: format!("unknown `versionScheme` value `{s}`; expected early-semver, semver-spec, pvp, strict, or always"),
                    }),
                }
            }
        }
        "skip" if scope_has("publish") || scope_has("publishLocal") => {
            if let Expr::Bool(true) = rhs.node {
                out.publish = Some(false);
            }
        }
        "publishArtifact" if !scope_has("Test") => {
            if let Expr::Bool(b) = rhs.node {
                out.publish = Some(b);
            }
        }
        "sourceGenerators" | "resourceGenerators" => {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(expr.line),
                kind: "unsupported-construct",
                message: format!(
                    "`{key}` cannot be imported automatically; consider declarative `generators:` in `scpm.yaml`"
                ),
            });
        }
        // Benign metadata keys that don't affect compilation/resolution
        "description"
        | "homepage"
        | "licenses"
        | "developers"
        | "scmInfo"
        | "startYear"
        | "organizationName"
        | "organizationHomepage"
        | "publishMavenStyle"
        | "pomIncludeRepository"
        | "pomExtra"
        | "sonatypeProfileName"
        | "sonatypeCredentialHost"
        | "publishTo"
        | "onChangedBuildSource"
        | "cancelable"
        | "testFrameworks"
        | "logBuffered"
        | "parallelExecution"
        | "scalafmtOnCompile"
        | "semanticdbEnabled"
        | "semanticdbVersion"
        | "scalaJSUseMainModuleInitializer" => {
            // Note: publishArtifact in Test is harmless too
        }
        "scalaJSLinkerConfig" | "jsEnv" | "scalaJSModuleInitializers" => {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(expr.line),
                kind: "unsupported-setting",
                message: format!(
                    "Scala.js setting `{key} {op} ...` was not imported automatically; configure `js:` in `scpm.yaml` manually"
                ),
            });
        }
        "nativeConfig" | "nativeGC" | "nativeMode" | "nativeLTO" | "nativeCompileOptions" | "nativeLinkingOptions" => {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(expr.line),
                kind: "unsupported-setting",
                message: format!(
                    "Scala Native setting `{key} {op} ...` was not imported automatically; configure `native:` in `scpm.yaml` manually"
                ),
            });
        }
        other => {
            let full_key =
                if scopes.is_empty() { other.to_string() } else { format!("{} / {other}", scopes.join(" / ")) };
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(expr.line),
                kind: "unsupported-setting",
                message: format!("sbt setting `{full_key} {op} ...` was not imported; review manually if needed"),
            });
        }
    }
    env.flush_ambiguities(file, expr.line, warnings);
}

fn merge_settings_into_variant(target: &mut ExtractedSettings, selector: &str, sub: &ExtractedSettings) {
    let ov = target.variant_overrides.entry(selector.to_string()).or_default();
    ov.scalac_options.extend(sub.scalac_options.iter().cloned());
    ov.javac_options.extend(sub.javac_options.iter().cloned());
    ov.dependencies.extend(sub.dependencies.iter().cloned());
    ov.compiler_plugins.extend(sub.compiler_plugins.iter().cloned());
    ov.jvm_options.extend(sub.jvm_options.iter().cloned());
    for (k, v) in &sub.env {
        ov.env.insert(k.clone(), v.clone());
    }
}

fn unpack_scoped_key(expr: &Expr) -> (Vec<String>, String) {
    match expr {
        Expr::Infix { lhs, op, rhs } if op == "/" => {
            let (mut scopes, left_key) = unpack_scoped_key(&lhs.node);
            if !left_key.is_empty() {
                scopes.push(left_key);
            }
            let (rhs_scopes, key) = unpack_scoped_key(&rhs.node);
            scopes.extend(rhs_scopes);
            (scopes, key)
        }
        // Old sbt 0.13 syntax: `scalaVersion in ThisBuild` or `mainClass in (Compile, run)`
        Expr::Infix { lhs, op, rhs } if op == "in" => {
            let (_, key) = unpack_scoped_key(&lhs.node);
            let mut scopes = Vec::new();
            match &rhs.node {
                Expr::Tuple(items) => {
                    for it in items {
                        if let Some(s) = dotted_path(&it.node) {
                            scopes.push(s);
                        }
                    }
                }
                other => {
                    if let Some(s) = dotted_path(other) {
                        scopes.push(s);
                    }
                }
            }
            (scopes, key)
        }
        Expr::Ident(s) => (Vec::new(), s.clone()),
        Expr::Select { name, .. } => (Vec::new(), name.clone()),
        _ => (Vec::new(), String::new()),
    }
}

fn clear_deps_for_scope(out: &mut ExtractedSettings, explicit_scope: Option<Scope>) {
    match explicit_scope {
        Some(sc) => {
            out.dependencies.retain(|d| d.scope != sc);
            for ov in out.variant_overrides.values_mut() {
                ov.dependencies.retain(|d| d.scope != sc);
            }
        }
        None => {
            out.dependencies.clear();
            out.compiler_plugins.clear();
            for ov in out.variant_overrides.values_mut() {
                ov.dependencies.clear();
                ov.compiler_plugins.clear();
            }
        }
    }
}

fn dep_matches_removal(existing: &ParsedDep, rem: &ParsedDep) -> bool {
    existing.org == rem.org
        && existing.name == rem.name
        && existing.cross == rem.cross
        && existing.scope == rem.scope
        && existing.is_compiler_plugin == rem.is_compiler_plugin
}

fn remove_dep_from_list(list: &mut Vec<ParsedDep>, rem: &ParsedDep) -> bool {
    let before = list.len();
    list.retain(|d| !dep_matches_removal(d, rem));
    list.len() < before
}

fn remove_dep(
    rem: &ParsedDep,
    selector: Option<&str>,
    op: &str,
    file: &str,
    out: &mut ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
) {
    if let Some(sel) = selector {
        let removed_from_variant = out.variant_overrides.get_mut(sel).is_some_and(|ov| {
            if rem.is_compiler_plugin {
                remove_dep_from_list(&mut ov.compiler_plugins, rem)
            } else {
                remove_dep_from_list(&mut ov.dependencies, rem)
            }
        });
        let present_in_base = if rem.is_compiler_plugin {
            out.compiler_plugins.iter().any(|d| dep_matches_removal(d, rem))
        } else {
            out.dependencies.iter().any(|d| dep_matches_removal(d, rem))
        };
        if present_in_base || !removed_from_variant {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(rem.line),
                kind: "unsupported-setting",
                message: format!(
                    "could not translate variant-scoped `libraryDependencies {op}` removal for `{}` (selector `{sel}`); review dependencies manually",
                    rem.coord_string()
                ),
            });
        }
        return;
    }

    let mut removed = if rem.is_compiler_plugin {
        remove_dep_from_list(&mut out.compiler_plugins, rem)
    } else {
        remove_dep_from_list(&mut out.dependencies, rem)
    };
    for ov in out.variant_overrides.values_mut() {
        let hit = if rem.is_compiler_plugin {
            remove_dep_from_list(&mut ov.compiler_plugins, rem)
        } else {
            remove_dep_from_list(&mut ov.dependencies, rem)
        };
        removed |= hit;
    }
    if !removed {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(rem.line),
            kind: "unsupported-setting",
            message: format!(
                "`libraryDependencies {op}` removal for `{}` did not match any previously extracted dependency; review manually",
                rem.coord_string()
            ),
        });
    }
}

fn remove_deps_rhs(
    rhs: &Spanned<Expr>,
    op: &str,
    file: &str,
    env: &SymbolEnv,
    default_scope: Scope,
    out: &mut ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
) {
    if let Expr::Infix { lhs, op: join_op, rhs: right } = &rhs.node
        && join_op == "++"
    {
        remove_deps_rhs(lhs, op, file, env, default_scope, out, warnings);
        remove_deps_rhs(right, op, file, env, default_scope, out, warnings);
        return;
    }

    if let Some(cond) = eval_conditional_branches(&rhs.node) {
        for (selector, branch_expr) in cond.branches {
            if let Some(deps) = eval_dep_or_list(&branch_expr.node, branch_expr.line, env, default_scope) {
                for dep in deps {
                    remove_dep(&dep, selector.as_deref(), op, file, out, warnings);
                }
            } else if !is_empty_collection(&branch_expr.node) {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(branch_expr.line),
                    kind: "unsupported-setting",
                    message: format!(
                        "could not statically evaluate conditional `libraryDependencies {op}` removal; review manually"
                    ),
                });
            }
        }
        if cond.untranslatable {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(rhs.line),
                kind: "unsupported-setting",
                message: format!(
                    "could not fully translate conditional `libraryDependencies {op}` removal; review manually"
                ),
            });
        }
        return;
    }

    if let Some(deps) = eval_dep_or_list(&rhs.node, rhs.line, env, default_scope) {
        for dep in deps {
            remove_dep(&dep, None, op, file, out, warnings);
        }
    } else if !is_empty_collection(&rhs.node) {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(rhs.line),
            kind: "unsupported-setting",
            message: format!("could not statically evaluate `libraryDependencies {op}` removal; review manually"),
        });
    }
}

fn extract_deps_rhs(
    rhs: &Spanned<Expr>,
    file: &str,
    env: &SymbolEnv,
    default_scope: Scope,
    out: &mut ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
) {
    // Handle `a ++ b`
    if let Expr::Infix { lhs, op, rhs: right } = &rhs.node
        && op == "++"
    {
        extract_deps_rhs(lhs, file, env, default_scope, out, warnings);
        extract_deps_rhs(right, file, env, default_scope, out, warnings);
        return;
    }

    // Handle `CrossVersion.partialVersion(...) match { ... }` or `if (scalaBinaryVersion.value == ...) ...`
    if let Some(cond) = eval_conditional_branches(&rhs.node) {
        for (selector, branch_expr) in cond.branches {
            if let Some(deps) = eval_dep_or_list(&branch_expr.node, branch_expr.line, env, default_scope) {
                for dep in deps {
                    record_dep(dep, selector.as_deref(), file, out, warnings);
                }
            } else if !is_empty_collection(&branch_expr.node) {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(branch_expr.line),
                    kind: "unsupported-setting",
                    message: "could not statically evaluate conditional `libraryDependencies` branch; review manually"
                        .to_string(),
                });
            }
        }
        if cond.untranslatable {
            warnings.push(ImportWarning {
                file: Some(file.to_string()),
                line: Some(rhs.line),
                kind: "unsupported-setting",
                message: "could not fully translate conditional `libraryDependencies` expression; review manually"
                    .to_string(),
            });
        }
        return;
    }

    if let Some(deps) = eval_dep_or_list(&rhs.node, rhs.line, env, default_scope) {
        for dep in deps {
            record_dep(dep, None, file, out, warnings);
        }
    } else if !is_empty_collection(&rhs.node) {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(rhs.line),
            kind: "unsupported-setting",
            message: "could not statically evaluate `libraryDependencies` expression; review manually".to_string(),
        });
    }
}

fn record_dep(
    dep: ParsedDep,
    selector: Option<&str>,
    file: &str,
    out: &mut ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
) {
    if dep.optional_mapped {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(dep.line),
            kind: "scope-mapping",
            message: format!("sbt `Optional` dependency `{}` mapped to `providedDependencies`", dep.coord_string()),
        });
    }
    match (selector, dep.is_compiler_plugin) {
        (Some(sel), true) => out.variant_overrides.entry(sel.to_string()).or_default().compiler_plugins.push(dep),
        (Some(sel), false) => out.variant_overrides.entry(sel.to_string()).or_default().dependencies.push(dep),
        (None, true) => out.compiler_plugins.push(dep),
        (None, false) => out.dependencies.push(dep),
    }
}

fn extract_conditional_string_list<F>(rhs: &Spanned<Expr>, env: &SymbolEnv, mut emit: F) -> bool
where
    F: FnMut(Option<String>, Vec<String>),
{
    extract_conditional_string_list_rec(rhs, env, &mut emit)
}

fn extract_conditional_string_list_rec<F>(rhs: &Spanned<Expr>, env: &SymbolEnv, emit: &mut F) -> bool
where
    F: FnMut(Option<String>, Vec<String>),
{
    if let Expr::Infix { lhs, op, rhs: right } = &rhs.node
        && matches!(op.as_str(), "++" | "+:" | ":+")
    {
        let a = extract_conditional_string_list_rec(lhs, env, emit);
        let b = extract_conditional_string_list_rec(right, env, emit);
        return a && b;
    }
    if let Expr::Block(stmts) = &rhs.node
        && stmts.len() == 1
        && let Stmt::Expr(inner) = &stmts[0].node
    {
        return extract_conditional_string_list_rec(inner, env, emit);
    }
    if let Some(cond) = eval_conditional_branches(&rhs.node) {
        let mut all_ok = !cond.untranslatable;
        for (selector, branch_expr) in cond.branches {
            if is_empty_collection(&branch_expr.node) {
                continue;
            }
            if let Some(list) = eval_string_or_list(&branch_expr.node, env) {
                if !list.is_empty() {
                    emit(selector, list);
                }
            } else {
                all_ok = false;
            }
        }
        return all_ok;
    }
    if is_empty_collection(&rhs.node) {
        return true;
    }
    if let Some(list) = eval_string_or_list(&rhs.node, env) {
        emit(None, list);
        return true;
    }
    false
}

/// Bitset of scpm-supported Scala binary version series (`2.12`, `2.13`, `3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScalaSeriesMask(u8);

impl ScalaSeriesMask {
    const S212: Self = Self(1 << 0);
    const S213: Self = Self(1 << 1);
    const S3: Self = Self(1 << 2);
    const EMPTY: Self = Self(0);
    const SCALA2: Self = Self(Self::S212.0 | Self::S213.0);
    const ALL: Self = Self(Self::S212.0 | Self::S213.0 | Self::S3.0);

    const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    const fn is_empty(self) -> bool {
        self.0 == 0
    }

    const fn is_all(self) -> bool {
        self.0 == Self::ALL.0
    }

    fn selectors(self) -> Vec<String> {
        let mut out = Vec::new();
        if (self.0 & Self::S212.0) != 0 {
            out.push("2.12".to_string());
        }
        if (self.0 & Self::S213.0) != 0 {
            out.push("2.13".to_string());
        }
        if (self.0 & Self::S3.0) != 0 {
            out.push("3".to_string());
        }
        out
    }
}

struct ConditionalBranches<'a> {
    branches: Vec<(Option<String>, &'a Spanned<Expr>)>,
    untranslatable: bool,
}

enum CaseMatch {
    Exact(ScalaSeriesMask),
    Wildcard,
    Unknown,
}

fn unwrap_single_block(expr: &Spanned<Expr>) -> &Spanned<Expr> {
    let mut cur = expr;
    while let Expr::Block(stmts) = &cur.node
        && stmts.len() == 1
        && let Stmt::Expr(inner) = &stmts[0].node
    {
        cur = inner;
    }
    cur
}

/// Evaluates `CrossVersion.partialVersion(scalaVersion.value) match { ... }` or
/// `if (scalaBinaryVersion.value == "3") ... else if (...) ... else ...` into
/// first-match-wins `(Option<selector>, branch_expr)` pairs.
fn eval_conditional_branches(expr: &Expr) -> Option<ConditionalBranches<'_>> {
    eval_conditional_branches_in(expr, ScalaSeriesMask::ALL)
}

fn eval_conditional_branches_in(expr: &Expr, allowed: ScalaSeriesMask) -> Option<ConditionalBranches<'_>> {
    match expr {
        Expr::Block(stmts) if stmts.len() == 1 => {
            if let Stmt::Expr(inner) = &stmts[0].node {
                return eval_conditional_branches_in(&inner.node, allowed);
            }
            None
        }
        Expr::Match { scrutinee, cases } => {
            let scrut = expr_summary(&scrutinee.node);
            let is_partial_ver = scrut.contains("partialVersion");
            let is_bin_ver = scrut.contains("scalaBinaryVersion") || scrut.contains("scalaVersion");
            if !is_partial_ver && !is_bin_ver {
                return None;
            }
            let mut out = Vec::new();
            let mut remaining = allowed;
            let mut prior_unknown = false;
            let mut untranslatable = false;

            for case in cases {
                match match_case_series(case, is_partial_ver) {
                    CaseMatch::Exact(mask) => {
                        if prior_unknown {
                            if !is_empty_collection(&case.body.node) {
                                untranslatable = true;
                            }
                            continue;
                        }
                        let eff = remaining.intersect(mask);
                        remaining = remaining.difference(eff);
                        if !eff.is_empty() && !is_empty_collection(&case.body.node) {
                            for sel in eff.selectors() {
                                out.push((Some(sel), &case.body));
                            }
                        }
                    }
                    CaseMatch::Wildcard => {
                        if prior_unknown {
                            if !is_empty_collection(&case.body.node) {
                                untranslatable = true;
                            }
                            remaining = ScalaSeriesMask::EMPTY;
                            continue;
                        }
                        let eff = remaining;
                        remaining = ScalaSeriesMask::EMPTY;
                        if !eff.is_empty() && !is_empty_collection(&case.body.node) {
                            if eff.is_all() && allowed.is_all() {
                                out.push((None, &case.body));
                            } else {
                                for sel in eff.selectors() {
                                    out.push((Some(sel), &case.body));
                                }
                            }
                        }
                    }
                    CaseMatch::Unknown => {
                        prior_unknown = true;
                        if !is_empty_collection(&case.body.node) {
                            untranslatable = true;
                        }
                    }
                }
            }
            Some(ConditionalBranches { branches: out, untranslatable })
        }
        Expr::If { cond, then_branch, else_branch } => {
            let cond_mask = eval_scala_version_condition_mask(&cond.node)?;
            let then_mask = allowed.intersect(cond_mask);
            let else_mask = allowed.difference(cond_mask);

            let mut out = Vec::new();
            let mut untranslatable = false;

            if !then_mask.is_empty() && !is_empty_collection(&then_branch.node) {
                for sel in then_mask.selectors() {
                    out.push((Some(sel), then_branch.as_ref()));
                }
            }

            if let Some(eb) = else_branch {
                let inner_eb = unwrap_single_block(eb);
                if matches!(inner_eb.node, Expr::If { .. } | Expr::Match { .. }) {
                    if let Some(sub) = eval_conditional_branches_in(&inner_eb.node, else_mask) {
                        out.extend(sub.branches);
                        untranslatable |= sub.untranslatable;
                    } else if !else_mask.is_empty() {
                        untranslatable = true;
                    }
                } else if !else_mask.is_empty() && !is_empty_collection(&inner_eb.node) {
                    for sel in else_mask.selectors() {
                        out.push((Some(sel), inner_eb));
                    }
                }
            }

            Some(ConditionalBranches { branches: out, untranslatable })
        }
        _ => None,
    }
}

fn match_case_series(case: &MatchCase, is_partial_ver: bool) -> CaseMatch {
    if is_partial_ver {
        if let Expr::Ident(s) = &case.pattern.node {
            if case.guard.is_some() {
                return CaseMatch::Unknown;
            }
            if s == "None" {
                return CaseMatch::Exact(ScalaSeriesMask::EMPTY);
            }
            if s == "_" || s.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
                return CaseMatch::Wildcard;
            }
            return CaseMatch::Unknown;
        }
        // `Some((2, 13))`, `Some((3, _))`, `Some((2, n)) if n >= 13`
        if let Expr::Apply { func, args } = &case.pattern.node
            && expr_head_name(&func.node).as_deref() == Some("Some")
            && let Some(first) = args.first()
            && let Expr::Tuple(pair) = &first.node
            && pair.len() == 2
        {
            let major = match &pair[0].node {
                Expr::Int(n) => Some(*n),
                _ => None,
            };
            let minor = match &pair[1].node {
                Expr::Int(n) => Some(*n),
                _ => None,
            };
            if let Some(guard) = &case.guard {
                if major == Some(2)
                    && minor.is_none()
                    && let Some(mask) = guard_to_scala2_mask(&guard.node)
                {
                    return CaseMatch::Exact(mask);
                }
                return CaseMatch::Unknown;
            }
            return match (major, minor) {
                (Some(3), None) => CaseMatch::Exact(ScalaSeriesMask::S3),
                (Some(3), Some(_)) => CaseMatch::Unknown,
                (Some(2), Some(13)) => CaseMatch::Exact(ScalaSeriesMask::S213),
                (Some(2), Some(12)) => CaseMatch::Exact(ScalaSeriesMask::S212),
                (Some(2), Some(_)) => CaseMatch::Exact(ScalaSeriesMask::EMPTY),
                (Some(2), None) => CaseMatch::Exact(ScalaSeriesMask::SCALA2),
                _ => CaseMatch::Unknown,
            };
        }
        CaseMatch::Unknown
    } else {
        if case.guard.is_some() {
            return CaseMatch::Unknown;
        }
        match &case.pattern.node {
            Expr::Ident(s) if s == "_" || s.chars().next().is_some_and(|c| c.is_ascii_lowercase()) => {
                CaseMatch::Wildcard
            }
            Expr::Str(s) => match s.as_str() {
                "3" => CaseMatch::Exact(ScalaSeriesMask::S3),
                "2.13" => CaseMatch::Exact(ScalaSeriesMask::S213),
                "2.12" => CaseMatch::Exact(ScalaSeriesMask::S212),
                "2.11" | "2.10" => CaseMatch::Exact(ScalaSeriesMask::EMPTY),
                _ => CaseMatch::Unknown,
            },
            _ => CaseMatch::Unknown,
        }
    }
}

fn guard_to_scala2_mask(guard: &Expr) -> Option<ScalaSeriesMask> {
    if let Expr::Infix { op, rhs, .. } = guard
        && let Expr::Int(n) = rhs.node
    {
        return match (op.as_str(), n) {
            (">=", 13) | (">", 12) => Some(ScalaSeriesMask::S213),
            ("<=", 12) | ("<", 13) => Some(ScalaSeriesMask::S212),
            (">=", 12) | (">", 11) => Some(ScalaSeriesMask::SCALA2),
            _ => None,
        };
    }
    None
}

fn eval_scala_version_condition_mask(cond: &Expr) -> Option<ScalaSeriesMask> {
    match cond {
        Expr::Infix { lhs, op, rhs } if op == "==" || op == "!=" => {
            let l = expr_summary(&lhs.node);
            if !(l.contains("scalaBinaryVersion") || l.contains("scalaVersion")) {
                return None;
            }
            if let Expr::Str(s) = &rhs.node {
                let matched = match s.as_str() {
                    "3" => ScalaSeriesMask::S3,
                    "2.13" => ScalaSeriesMask::S213,
                    "2.12" => ScalaSeriesMask::S212,
                    _ => return None,
                };
                if op == "==" {
                    return Some(matched);
                }
                return Some(ScalaSeriesMask::ALL.difference(matched));
            }
            None
        }
        Expr::Apply { func, args } => {
            if let Expr::Select { target, name } = &func.node
                && name == "startsWith"
                && expr_summary(&target.node).contains("scala")
                && let Some(Spanned { node: Expr::Str(prefix), .. }) = args.first()
            {
                if prefix.starts_with('3') {
                    return Some(ScalaSeriesMask::S3);
                }
                if prefix.starts_with("2.13") {
                    return Some(ScalaSeriesMask::S213);
                }
                if prefix.starts_with("2.12") {
                    return Some(ScalaSeriesMask::S212);
                }
                if prefix.starts_with('2') {
                    return Some(ScalaSeriesMask::SCALA2);
                }
            }
            None
        }
        _ => None,
    }
}

fn eval_dep_or_list(expr: &Expr, line: usize, env: &SymbolEnv, default_scope: Scope) -> Option<Vec<ParsedDep>> {
    if let Some(d) = eval_dep(expr, line, env, default_scope, false) {
        return Some(vec![d]);
    }
    eval_dep_list(expr, env, default_scope)
}

fn eval_dep_list(expr: &Expr, env: &SymbolEnv, default_scope: Scope) -> Option<Vec<ParsedDep>> {
    if is_empty_collection(expr) {
        return Some(Vec::new());
    }
    if let Some(path) = dotted_path(expr)
        && let Some(deps) = env.lookup_deps(&path)
    {
        return Some(
            deps.iter()
                .map(|d| {
                    let mut d = d.clone();
                    if default_scope != Scope::Compile && d.scope == Scope::Compile {
                        d.scope = default_scope;
                    }
                    d
                })
                .collect(),
        );
    }
    if let Expr::Infix { lhs, op, rhs } = expr
        && op == "++"
    {
        let mut a = eval_dep_list(&lhs.node, env, default_scope)?;
        let b = eval_dep_list(&rhs.node, env, default_scope)?;
        a.extend(b);
        return Some(a);
    }
    let items = unpack_seq_expr(expr)?;
    let mut out = Vec::new();
    for item in items {
        let mut list = eval_dep_or_list(&item.node, item.line, env, default_scope)?;
        out.append(&mut list);
    }
    Some(out)
}

/// Evaluates an sbt `ModuleID` expression (including modifiers `exclude`, `excludeAll`, `classifier`,
/// `intransitive`, `cross CrossVersion.full`, `% Scope`, and `compilerPlugin(...)`).
fn eval_dep(expr: &Expr, line: usize, env: &SymbolEnv, default_scope: Scope, force_plugin: bool) -> Option<ParsedDep> {
    // `compilerPlugin(dep)`
    if let Expr::Apply { func, args } = expr
        && expr_head_name(&func.node).as_deref() == Some("compilerPlugin")
        && let Some(inner) = args.first()
    {
        return eval_dep(&inner.node, inner.line, env, Scope::Provided, true);
    }

    // Lookup variable reference (`Dependencies.catsCore`)
    if let Some(path) = dotted_path(expr)
        && let Some(deps) = env.lookup_deps(&path)
        && deps.len() == 1
    {
        let mut d = deps[0].clone();
        if default_scope != Scope::Compile && d.scope == Scope::Compile {
            d.scope = default_scope;
        }
        if force_plugin {
            d.is_compiler_plugin = true;
        }
        return Some(d);
    }

    // Postfix / method modifiers on a ModuleID: `.exclude(...)`, `.excludeAll(...)`, `.classifier(...)`,
    // `.intransitive()`, `.cross(CrossVersion.full)`, `.withSources()`, `.withJavadoc()`
    if let Expr::Apply { func, args } = expr
        && let Expr::Select { target, name } = &func.node
        && let Some(mut dep) = eval_dep(&target.node, target.line, env, default_scope, force_plugin)
    {
        match name.as_str() {
            "exclude" => {
                if args.len() == 2
                    && let (Some(o), Some(n)) = (eval_string(&args[0].node, env), eval_string(&args[1].node, env))
                {
                    dep.exclude.push(format!("{o}:{n}"));
                }
                return Some(dep);
            }
            "excludeAll" => {
                for arg in args {
                    if let Some(pat) = eval_exclusion_rule(&arg.node, env) {
                        dep.exclude.push(pat);
                    }
                }
                return Some(dep);
            }
            "classifier" => {
                if let Some(c) = args.first().and_then(|a| eval_string(&a.node, env)) {
                    dep.classifier = Some(c);
                }
                return Some(dep);
            }
            "intransitive" => {
                dep.transitive = Some(false);
                return Some(dep);
            }
            "cross" => {
                if let Some(first) = args.first() {
                    let cv = dotted_path(&first.node).unwrap_or_default();
                    if cv.ends_with("full") || cv == "CrossVersion.Full" {
                        dep.cross = CrossKind::Full;
                        dep.platform_cross = false;
                    } else if cv.ends_with("binary") {
                        dep.cross = CrossKind::Binary;
                    }
                }
                return Some(dep);
            }
            "withSources" | "withJavadoc" => return Some(dep),
            _ => {}
        }
    }

    // Zero-arg select modifier: `dep.intransitive`, `dep.withSources`
    if let Expr::Select { target, name } = expr
        && matches!(name.as_str(), "intransitive" | "withSources" | "withJavadoc")
        && let Some(mut dep) = eval_dep(&target.node, target.line, env, default_scope, force_plugin)
    {
        if name == "intransitive" {
            dep.transitive = Some(false);
        }
        return Some(dep);
    }

    // `org %/%%/%%% name % version [% scope]`
    if let Expr::Infix { lhs, op, rhs } = expr
        && op == "%"
    {
        // Case 1: `(org %/%%/%%% name % version) % scope`
        if let Some(mut dep) = eval_dep(&lhs.node, lhs.line, env, default_scope, force_plugin)
            && let Some((scope, is_optional)) = eval_dep_scope(&rhs.node, env)
        {
            dep.scope = scope;
            if is_optional {
                dep.optional_mapped = true;
            }
            return Some(dep);
        }
        // Case 2: `(org %/%%/%%% name) % version`
        if let Expr::Infix { lhs: org_expr, op: cross_op, rhs: name_expr } = &lhs.node
            && matches!(cross_op.as_str(), "%" | "%%" | "%%%")
        {
            let org = eval_string(&org_expr.node, env)?;
            let name = eval_string(&name_expr.node, env)?;
            let version = eval_string(&rhs.node, env)?;
            let (cross, platform_cross) = match cross_op.as_str() {
                "%" => (CrossKind::Java, false),
                "%%" => (CrossKind::Binary, false),
                "%%%" => (CrossKind::Binary, true),
                _ => (CrossKind::Java, false),
            };
            return Some(ParsedDep {
                org,
                name,
                version,
                cross,
                platform_cross,
                scope: default_scope,
                exclude: Vec::new(),
                classifier: None,
                transitive: None,
                is_compiler_plugin: force_plugin,
                optional_mapped: false,
                line,
            });
        }
    }

    None
}

fn eval_exclusion_rule(expr: &Expr, env: &SymbolEnv) -> Option<String> {
    if let Expr::Apply { func, args } = expr
        && matches!(expr_head_name(&func.node).as_deref(), Some("ExclusionRule" | "InclExclRule"))
    {
        let mut org: Option<String> = None;
        let mut name: Option<String> = None;
        let mut positional = Vec::new();
        for arg in args {
            match &arg.node {
                Expr::NamedArg { name: k, value } => {
                    if let Some(v) = eval_string(&value.node, env) {
                        match k.as_str() {
                            "organization" => org = Some(v),
                            "name" => name = Some(v),
                            _ => {}
                        }
                    }
                }
                other => {
                    if let Some(v) = eval_string(other, env) {
                        positional.push(v);
                    }
                }
            }
        }
        if org.is_none() && !positional.is_empty() {
            org = Some(positional[0].clone());
        }
        if name.is_none() && positional.len() >= 2 {
            name = Some(positional[1].clone());
        }
        let o = org.unwrap_or_else(|| "*".to_string());
        let n = name.unwrap_or_else(|| "*".to_string());
        return Some(format!("{o}:{n}"));
    }
    None
}

fn eval_dep_scope(expr: &Expr, env: &SymbolEnv) -> Option<(Scope, bool)> {
    match expr {
        Expr::Ident(s) => {
            if s.eq_ignore_ascii_case("Optional") {
                Some((Scope::Provided, true))
            } else {
                scope_from_ident(s).map(|sc| (sc, false))
            }
        }
        _ => {
            let s = eval_string(expr, env)?;
            let lower = s.to_ascii_lowercase();
            if lower == "optional" || lower.contains("optional") {
                return Some((Scope::Provided, true));
            }
            if lower.contains("compile") && !lower.starts_with("test->") {
                return Some((Scope::Compile, false));
            }
            if lower.contains("provided") {
                return Some((Scope::Provided, false));
            }
            if lower.contains("runtime") {
                return Some((Scope::Runtime, false));
            }
            if lower.contains("test") || lower == "it" || lower.contains("it,") || lower.contains(",it") {
                return Some((Scope::Test, false));
            }
            None
        }
    }
}

fn scope_from_ident(s: &str) -> Option<Scope> {
    match s {
        "Compile" => Some(Scope::Compile),
        "Test" | "IntegrationTest" => Some(Scope::Test),
        "Provided" => Some(Scope::Provided),
        "Runtime" => Some(Scope::Runtime),
        _ => None,
    }
}

fn extract_resolvers_rhs(
    rhs: &Spanned<Expr>,
    file: &str,
    env: &SymbolEnv,
    out: &mut Vec<ParsedResolver>,
    warnings: &mut Vec<ImportWarning>,
) {
    if let Some(list) = eval_resolver_list(&rhs.node, env) {
        for r in list {
            if r.id == "__maven_local__" {
                warnings.push(ImportWarning {
                    file: Some(file.to_string()),
                    line: Some(rhs.line),
                    kind: "resolver",
                    message: "`Resolver.mavenLocal` is not a remote repository in scpm; remove it or use published repositories"
                        .to_string(),
                });
            } else if !out.contains(&r) {
                out.push(r);
            }
        }
    } else if !is_empty_collection(&rhs.node) {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(rhs.line),
            kind: "resolver",
            message: "could not statically evaluate `resolvers` entry; configure custom `repositories:` manually"
                .to_string(),
        });
    }
}

fn eval_resolver_list(expr: &Expr, env: &SymbolEnv) -> Option<Vec<ParsedResolver>> {
    if is_empty_collection(expr) {
        return Some(Vec::new());
    }
    if let Some(path) = dotted_path(expr)
        && let Some(rs) = env.lookup_resolvers(&path)
    {
        return Some(rs.to_vec());
    }
    if let Expr::Infix { lhs, op, rhs } = expr
        && op == "++"
    {
        let mut a = eval_resolver_list(&lhs.node, env)?;
        let b = eval_resolver_list(&rhs.node, env)?;
        a.extend(b);
        return Some(a);
    }
    if let Some(items) = unpack_seq_expr(expr) {
        let mut out = Vec::new();
        for item in items {
            out.extend(eval_resolver_list(&item.node, env)?);
        }
        return Some(out);
    }
    eval_single_resolver(expr, env).map(|r| vec![r])
}

fn eval_single_resolver(expr: &Expr, env: &SymbolEnv) -> Option<ParsedResolver> {
    match expr {
        // `"My Repo" at "https://..."`
        Expr::Infix { lhs, op, rhs } if op == "at" => {
            let name = eval_string(&lhs.node, env)?;
            let url = eval_string(&rhs.node, env)?;
            if url.trim_end_matches('/') == "https://repo1.maven.org/maven2" {
                return Some(ParsedResolver { id: "central".into(), url: None });
            }
            Some(ParsedResolver { id: slugify_id(&name), url: Some(url) })
        }
        // `MavenRepository("name", "https://...")`
        Expr::Apply { func, args } if expr_head_name(&func.node).as_deref() == Some("MavenRepository") => {
            if args.len() >= 2 {
                let name = eval_string(&args[0].node, env)?;
                let url = eval_string(&args[1].node, env)?;
                if url.trim_end_matches('/') == "https://repo1.maven.org/maven2" {
                    return Some(ParsedResolver { id: "central".into(), url: None });
                }
                return Some(ParsedResolver { id: slugify_id(&name), url: Some(url) });
            }
            None
        }
        // `Resolver.sonatypeOssRepos("snapshots" | "releases" | "public" | "staging")`
        Expr::Apply { func, args } => {
            let path = dotted_path(&func.node)?;
            if path.ends_with("sonatypeOssRepos") || path.ends_with("sonatypeRepo") {
                let kind = args.first().and_then(|a| eval_string(&a.node, env))?;
                return match kind.as_str() {
                    "snapshots" => Some(ParsedResolver {
                        id: "sonatype-snapshots".into(),
                        url: Some("https://oss.sonatype.org/content/repositories/snapshots/".into()),
                    }),
                    "releases" => Some(ParsedResolver {
                        id: "sonatype-releases".into(),
                        url: Some("https://oss.sonatype.org/content/repositories/releases/".into()),
                    }),
                    "public" => Some(ParsedResolver {
                        id: "sonatype-public".into(),
                        url: Some("https://oss.sonatype.org/content/repositories/public/".into()),
                    }),
                    "staging" => Some(ParsedResolver {
                        id: "sonatype-staging".into(),
                        url: Some("https://oss.sonatype.org/content/repositories/staging/".into()),
                    }),
                    _ => None,
                };
            }
            if path.ends_with("typesafeRepo") {
                let kind = args.first().and_then(|a| eval_string(&a.node, env))?;
                return Some(ParsedResolver {
                    id: format!("typesafe-{kind}"),
                    url: Some(format!("https://repo.typesafe.com/typesafe/{kind}/")),
                });
            }
            None
        }
        _ => {
            let path = dotted_path(expr)?;
            match path.as_str() {
                "Resolver.mavenCentral" | "DefaultMavenRepository" => {
                    Some(ParsedResolver { id: "central".into(), url: None })
                }
                "Resolver.sonatypeCentralSnapshots" => Some(ParsedResolver {
                    id: "sonatype-central-snapshots".into(),
                    url: Some("https://central.sonatype.com/repository/maven-snapshots/".into()),
                }),
                "Opts.resolver.sonatypeSnapshots" => Some(ParsedResolver {
                    id: "sonatype-snapshots".into(),
                    url: Some("https://oss.sonatype.org/content/repositories/snapshots/".into()),
                }),
                "Opts.resolver.sonatypeReleases" => Some(ParsedResolver {
                    id: "sonatype-releases".into(),
                    url: Some("https://oss.sonatype.org/content/repositories/releases/".into()),
                }),
                "Resolver.mavenLocal" | "Resolver.defaultLocal" => {
                    Some(ParsedResolver { id: "__maven_local__".into(), url: None })
                }
                _ => None,
            }
        }
    }
}

fn slugify_id(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() { "custom".to_string() } else { trimmed.to_string() }
}

fn parse_version_scheme(s: &str) -> Option<VersionScheme> {
    match s.trim() {
        "early-semver" => Some(VersionScheme::EarlySemver),
        "semver-spec" => Some(VersionScheme::SemverSpec),
        "pvp" => Some(VersionScheme::Pvp),
        "strict" => Some(VersionScheme::Strict),
        "always" => Some(VersionScheme::Always),
        _ => None,
    }
}

fn eval_string(expr: &Expr, env: &SymbolEnv) -> Option<String> {
    match expr {
        Expr::Str(s) => Some(s.clone()),
        Expr::InterpStr(parts) => {
            let mut out = String::new();
            for p in parts {
                match p {
                    StrPart::Literal(l) => out.push_str(l),
                    StrPart::Var(v) => out.push_str(env.lookup_string(v)?),
                }
            }
            Some(out)
        }
        Expr::Infix { lhs, op, rhs } if op == "+" => {
            Some(format!("{}{}", eval_string(&lhs.node, env)?, eval_string(&rhs.node, env)?))
        }
        _ => {
            let path = dotted_path(expr)?;
            env.lookup_string(&path).map(str::to_string)
        }
    }
}

fn eval_opt_string(expr: &Expr, env: &SymbolEnv) -> Option<Option<String>> {
    match expr {
        Expr::Ident(s) if s == "None" => Some(None),
        Expr::Apply { func, args } if expr_head_name(&func.node).as_deref() == Some("Some") => {
            args.first().and_then(|a| eval_string(&a.node, env)).map(Some)
        }
        other => eval_string(other, env).map(Some),
    }
}

fn eval_string_or_list(expr: &Expr, env: &SymbolEnv) -> Option<Vec<String>> {
    if let Some(s) = eval_string(expr, env) {
        return Some(vec![s]);
    }
    eval_string_list(expr, env)
}

fn eval_string_list(expr: &Expr, env: &SymbolEnv) -> Option<Vec<String>> {
    if is_empty_collection(expr) {
        return Some(Vec::new());
    }
    if let Some(path) = dotted_path(expr)
        && let Some(list) = env.lookup_string_list(&path)
    {
        return Some(list.to_vec());
    }
    if let Expr::Infix { lhs, op, rhs } = expr
        && op == "++"
    {
        let mut a = eval_string_list(&lhs.node, env)?;
        let b = eval_string_list(&rhs.node, env)?;
        a.extend(b);
        return Some(a);
    }
    let items = unpack_seq_expr(expr)?;
    let mut out = Vec::new();
    for item in items {
        out.extend(eval_string_or_list(&item.node, env)?);
    }
    Some(out)
}

fn eval_string_map(expr: &Expr, env: &SymbolEnv) -> Option<Vec<(String, String)>> {
    if let Expr::Infix { lhs, op, rhs } = expr
        && op == "->"
    {
        return Some(vec![(eval_string(&lhs.node, env)?, eval_string(&rhs.node, env)?)]);
    }
    if let Expr::Tuple(items) = expr
        && items.len() == 2
    {
        return Some(vec![(eval_string(&items[0].node, env)?, eval_string(&items[1].node, env)?)]);
    }
    if let Expr::Apply { func, args } = expr
        && matches!(expr_head_name(&func.node).as_deref(), Some("Map" | "Seq" | "List"))
    {
        let mut out = Vec::new();
        for arg in args {
            out.extend(eval_string_map(&arg.node, env)?);
        }
        return Some(out);
    }
    None
}

fn unpack_seq_expr(expr: &Expr) -> Option<Vec<Spanned<Expr>>> {
    match expr {
        Expr::Apply { func, args }
            if matches!(expr_head_name(&func.node).as_deref(), Some("Seq" | "List" | "Vector" | "Set" | "Array")) =>
        {
            Some(args.clone())
        }
        // `a :: b :: Nil`
        Expr::Infix { lhs, op, rhs } if op == "::" => {
            let mut items = vec![(**lhs).clone()];
            if !is_empty_collection(&rhs.node) {
                if let Some(rest) = unpack_seq_expr(&rhs.node) {
                    items.extend(rest);
                } else {
                    items.push((**rhs).clone());
                }
            }
            Some(items)
        }
        _ => None,
    }
}

fn is_empty_collection(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(s) => s == "Nil",
        Expr::Select { name, .. } => name == "empty",
        Expr::Apply { func, args } => {
            args.is_empty()
                && matches!(
                    expr_head_name(&func.node).as_deref(),
                    Some("Seq" | "List" | "Vector" | "Set" | "Map" | "empty")
                )
        }
        _ => false,
    }
}

fn expr_head_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(s) => Some(s.clone()),
        Expr::Select { name, .. } => Some(name.clone()),
        _ => None,
    }
}

fn curried_head_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(s) => Some(s.clone()),
        Expr::Select { name, .. } => Some(name.clone()),
        Expr::Apply { func, .. } => curried_head_name(&func.node),
        _ => None,
    }
}

fn dotted_path(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(s) => Some(s.clone()),
        Expr::Select { target, name } => Some(format!("{}.{name}", dotted_path(&target.node)?)),
        _ => None,
    }
}

fn expr_summary(expr: &Expr) -> String {
    match expr {
        Expr::Ident(s) => s.clone(),
        Expr::Select { target, name } => format!("{}.{name}", expr_summary(&target.node)),
        Expr::Apply { func, args } => {
            let a: Vec<String> = args.iter().map(|x| expr_summary(&x.node)).collect();
            format!("{}({})", expr_summary(&func.node), a.join(", "))
        }
        _ => String::new(),
    }
}
