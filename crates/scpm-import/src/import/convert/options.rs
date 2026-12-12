//! Compiler/JVM option normalization, release target extraction, and cross-variant option diffing.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;

use super::super::ImportWarning;

fn is_semanticdb_flag(opt: &str) -> bool {
    opt == "-Xsemanticdb"
        || opt.starts_with("-P:semanticdb:")
        || (opt.starts_with("-Xplugin:") && opt.contains("semanticdb"))
}

pub(super) fn clean_scalac_options(
    proj_id: &str,
    opts: &[String],
    warnings: &mut Vec<ImportWarning>,
) -> (Vec<String>, Option<String>, bool) {
    let mut cleaned = Vec::new();
    let mut release: Option<String> = None;
    let mut semanticdb = false;
    let mut i = 0usize;
    while i < opts.len() {
        let opt = &opts[i];
        if is_semanticdb_flag(opt) {
            semanticdb = true;
            i += 1;
            continue;
        }
        if let Some(jar) = opt.strip_prefix("-Xplugin:") {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!("dropped machine-local compiler plugin flag `-Xplugin:{jar}`"),
                help: Some("declare compiler plugins via `compilerPlugins:` in `scpm.yaml`".into()),
            });
            i += 1;
            continue;
        }
        if let Some(val) = opt.strip_prefix("-release:").or_else(|| opt.strip_prefix("-java-output-version:"))
            && let Some(norm) = normalize_release_num(val)
        {
            release = Some(norm);
            i += 1;
            continue;
        }
        if (opt == "-release" || opt == "--release" || opt == "-java-output-version")
            && let Some(next) = opts.get(i + 1)
            && let Some(norm) = normalize_release_num(next)
        {
            release = Some(norm);
            i += 2;
            continue;
        }
        cleaned.push(opt.clone());
        i += 1;
    }
    (cleaned, release, semanticdb)
}

pub(super) fn strip_semanticdb_flags(opts: &[String]) -> Vec<String> {
    opts.iter().filter(|opt| !is_semanticdb_flag(opt)).cloned().collect()
}

pub(super) fn extract_javac_release(opts: &[String]) -> (Vec<String>, Option<String>) {
    let mut cleaned = Vec::new();
    let mut release = None;
    let mut i = 0usize;
    while i < opts.len() {
        if opts[i] == "--release"
            && let Some(next) = opts.get(i + 1)
            && let Some(norm) = normalize_release_num(next)
        {
            release = Some(norm);
            i += 2;
            continue;
        }
        cleaned.push(opts[i].clone());
        i += 1;
    }
    (cleaned, release)
}

fn normalize_release_num(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(after) = trimmed.strip_prefix("1.")
        && after.parse::<u32>().is_ok()
    {
        return Some(after.to_string());
    }
    if trimmed.parse::<u32>().is_ok() {
        return Some(trimmed.to_string());
    }
    None
}

/// Groups paired compiler flags (like `["-encoding", "UTF-8"]` or `["-language", "higherKinds"]`)
/// and extracts common option groups shared across all variants into the base list.
pub fn diff_option_lists(lists: &[&[String]]) -> (Vec<String>, Vec<Vec<String>>) {
    let tokenized: Vec<Vec<Vec<String>>> = lists.iter().map(|l| group_option_tokens(l)).collect();
    let mut base_groups: Vec<Vec<String>> = Vec::new();
    let mut seen_in_base: BTreeSet<Vec<String>> = BTreeSet::new();

    if let Some(first) = tokenized.first() {
        for g in first {
            if !seen_in_base.contains(g) && tokenized.iter().all(|other| other.contains(g)) {
                seen_in_base.insert(g.clone());
                base_groups.push(g.clone());
            }
        }
    }

    let base: Vec<String> = base_groups.iter().flat_map(|g| g.iter().cloned()).collect();
    let per_variant = tokenized
        .into_iter()
        .map(|groups| groups.into_iter().filter(|g| !seen_in_base.contains(g)).flat_map(|g| g.into_iter()).collect())
        .collect();
    (base, per_variant)
}

fn group_option_tokens(opts: &[String]) -> Vec<Vec<String>> {
    const TWO_TOKEN_FLAGS: &[&str] = &[
        "-release",
        "--release",
        "-encoding",
        "-source",
        "-target",
        "-language",
        "-java-output-version",
        "-Ybackend-parallelism",
        "-Xmax-inlines",
        "-Xmax-classfile-name",
        "-Xelide-below",
    ];
    let mut groups = Vec::new();
    let mut i = 0usize;
    while i < opts.len() {
        let cur = &opts[i];
        let takes_arg = TWO_TOKEN_FLAGS.contains(&cur.as_str())
            || (cur == "-Xlint" && opts.get(i + 1).is_some_and(|n| !n.starts_with('-')));
        if takes_arg && let Some(next) = opts.get(i + 1) {
            groups.push(vec![cur.clone(), next.clone()]);
            i += 2;
        } else {
            groups.push(vec![cur.clone()]);
            i += 1;
        }
    }
    groups
}

pub(super) fn merge_compile_test_list(
    proj_name: &str,
    setting: &str,
    compile: &[String],
    test: &[String],
    warnings: &mut Vec<ImportWarning>,
) -> Vec<String> {
    if !compile.is_empty() && !test.is_empty() && compile != test {
        warnings.push(ImportWarning {
            scope: proj_name.to_string(),
            message: format!(
                "`Test / {setting}` differs from `Compile / {setting}`; merged unique options into `jvmOptions`"
            ),
            help: None,
        });
    }
    let mut out = compile.to_vec();
    for item in test {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

pub(super) fn merge_compile_test_map(
    proj_name: &str,
    setting: &str,
    compile: &BTreeMap<String, String>,
    test: &BTreeMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> IndexMap<String, String> {
    if !compile.is_empty() && !test.is_empty() && compile != test {
        warnings.push(ImportWarning {
            scope: proj_name.to_string(),
            message: format!("`Test / {setting}` differs from `Compile / {setting}`; merged into `env`"),
            help: None,
        });
    }
    let mut out = IndexMap::new();
    for (k, v) in compile {
        out.insert(k.clone(), v.clone());
    }
    for (k, v) in test {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_option_lists_preserving_paired_flags() {
        let a = vec!["-encoding".into(), "UTF-8".into(), "-Xfatal-warnings".into(), "-Wunused:all".into()];
        let b = vec!["-encoding".into(), "UTF-8".into(), "-deprecation".into(), "-Wunused:all".into()];
        let (base, per) = diff_option_lists(&[&a, &b]);
        assert_eq!(base, vec!["-encoding", "UTF-8", "-Wunused:all"]);
        assert_eq!(per[0], vec!["-Xfatal-warnings"]);
        assert_eq!(per[1], vec!["-deprecation"]);
    }
}
