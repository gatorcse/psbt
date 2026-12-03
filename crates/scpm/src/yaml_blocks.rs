//! The top-level keys of a block-style YAML mapping as ranges of lines, so a file can be split
//! by key and keep its comments and formatting: a single-module project's `scpm.yaml` holds
//! workspace and module keys side by side, and `scpm convert workspace` moves the workspace
//! ones into `scpm-workspace.yaml`.
//!
//! Each key's block runs from just after the previous key's last content line to its own last
//! content line, so comments and blank lines above a key travel with it. Lines after the last
//! key belong to the last block. Callers must check that the split parses back to the same
//! values ([`Blocks::verified`]): a file this reader gets wrong (anchors shared between keys,
//! an indented root mapping, multi-document files) is caught there, not here.

use serde_yaml_ng::{Mapping, Value};

#[derive(Debug)]
pub struct Blocks<'a> {
    /// Lines with their line endings.
    lines: Vec<&'a str>,
    /// Each top-level key with its block's line range.
    keys: Vec<(String, std::ops::Range<usize>)>,
}

/// Splits `text` into top-level key blocks, or `None` when it isn't a plain block mapping at
/// column 0 (flow style, a sequence, directives, explicit `?` keys, …).
pub fn blocks(text: &str) -> Option<Blocks<'_>> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    // (key, key line, last content line)
    let mut found: Vec<(String, usize, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let body = line.trim_end_matches(['\n', '\r']);
        if body.trim().is_empty() || body.starts_with('#') {
            continue;
        }
        if body == "---" || body.starts_with("--- ") {
            // A document start is only allowed before any key.
            if found.is_empty() {
                continue;
            }
            return None;
        }
        let continuation = body.starts_with([' ', '\t']) || body == "-" || body.starts_with("- ");
        if continuation {
            // Content of the current key: indented lines, or a sequence written at column 0.
            let last = found.last_mut()?;
            last.2 = i;
            continue;
        }
        // A byte order mark is not part of the first key.
        let body = if i == 0 { body.trim_start_matches('\u{feff}') } else { body };
        found.push((key_of(body)?, i, i));
    }
    let mut keys = Vec::with_capacity(found.len());
    let mut start = 0;
    for (n, (key, _, last)) in found.iter().enumerate() {
        let end = if n + 1 == found.len() { lines.len() } else { last + 1 };
        keys.push((key.clone(), start..end));
        start = end;
    }
    Some(Blocks { lines, keys })
}

/// The key of a top-level `key: value` line: plain, or single- or double-quoted without escapes.
fn key_of(line: &str) -> Option<String> {
    let (key, rest) = match line.chars().next()? {
        q @ ('"' | '\'') => {
            let close = line[1..].find(q)? + 1;
            let key = &line[1..close];
            if q == '"' && key.contains('\\') {
                return None;
            }
            (key.to_string(), line[close + 1..].trim_start())
        }
        '{' | '[' | '?' | '%' | '&' | '*' | '!' | '|' | '>' | '@' | '`' | ',' | ']' | '}' => return None,
        _ => {
            let colon = line
                .match_indices(':')
                .map(|(i, _)| i)
                .find(|&i| line[i + 1..].is_empty() || line[i + 1..].starts_with([' ', '\t']))?;
            let key = line[..colon].trim_end();
            if key.contains(" #") || key.contains("\t#") {
                return None;
            }
            (key.to_string(), &line[colon..])
        }
    };
    rest.starts_with(':').then_some(key)
}

impl<'a> Blocks<'a> {
    /// The top-level keys in file order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.keys.iter().map(|(k, _)| k.as_str())
    }

    /// The file's lines with their original line endings.
    pub fn lines(&self) -> &[&'a str] {
        &self.lines
    }

    /// The line range of the top-level `key`'s block, if present.
    pub fn range(&self, key: &str) -> Option<std::ops::Range<usize>> {
        self.keys.iter().find(|(k, _)| k == key).map(|(_, r)| r.clone())
    }

    /// The blocks whose key `keep` accepts, in file order, as one text ending in a newline
    /// (empty when none is kept).
    pub fn select(&self, keep: impl Fn(&str) -> bool) -> String {
        let mut out = String::new();
        for (key, range) in &self.keys {
            if keep(key) {
                for line in &self.lines[range.clone()] {
                    out.push_str(line);
                }
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        out
    }

    /// The whole text with every line outside the kept blocks blanked, so it has the same line
    /// numbers as the original for positions in error messages.
    pub fn mask(&self, keep: impl Fn(&str) -> bool) -> String {
        let mut out = String::new();
        let mut covered = 0;
        for (key, range) in &self.keys {
            // Lines before the first block hold nothing but comments and blank lines.
            for _ in covered..range.start {
                out.push('\n');
            }
            for line in &self.lines[range.clone()] {
                if keep(key) {
                    out.push_str(line);
                } else {
                    out.push('\n');
                }
            }
            covered = range.end;
        }
        out
    }
}

/// The top-level entries of `value` (a mapping) whose string key `keep` accepts, in order.
pub fn subset(value: &Value, keep: impl Fn(&str) -> bool) -> Value {
    subset_by(value, |k| k.as_str().is_some_and(&keep))
}

/// [`subset`], plus every entry whose key is not a string (`3:`, `true:`), so a parse of the
/// result still reports them as unknown keys.
pub fn subset_or_odd(value: &Value, keep: impl Fn(&str) -> bool) -> Value {
    subset_by(value, |k| k.as_str().is_none_or(&keep))
}

fn subset_by(value: &Value, keep: impl Fn(&Value) -> bool) -> Value {
    let mut out = Mapping::new();
    if let Value::Mapping(m) = value {
        for (k, v) in m {
            if keep(k) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Mapping(out)
}

/// Whether `text` parses to exactly `expected` (an empty text counts as an empty mapping).
pub fn parses_to(text: &str, expected: &Value) -> bool {
    match serde_yaml_ng::from_str::<Value>(text) {
        Ok(Value::Null) => expected.as_mapping().is_some_and(Mapping::is_empty),
        Ok(v) => &v == expected,
        Err(_) => false,
    }
}

impl<'a> Blocks<'a> {
    /// `blocks(text)`, but only when every key of `raw` (the parsed `text`) was found and each
    /// block holds exactly its key's value; otherwise the text can't be split by lines.
    pub fn verified(text: &'a str, raw: &Value) -> Option<Blocks<'a>> {
        let b = blocks(text)?;
        let Value::Mapping(m) = raw else { return None };
        if m.len() != b.keys.len() || m.keys().any(|k| k.as_str().is_none()) {
            return None;
        }
        let last = b.keys.len().saturating_sub(1);
        for (n, (key, _)) in b.keys.iter().enumerate() {
            let one = b.select(|k| k == key);
            let expected = subset(raw, |k| k == key);
            // Also with a blank line after it: `mask` and `select` put blank lines after a block
            // (never after the last), which a keep-chomped scalar (`|+`) at its end would take in.
            if !parses_to(&one, &expected) || (n < last && !parses_to(&format!("{one}\n"), &expected)) {
                return None;
            }
        }
        Some(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Value {
        serde_yaml_ng::from_str(text).unwrap()
    }

    #[test]
    fn comments_above_a_key_travel_with_it() {
        let text = "\
# header
name: app
scala: 3.9.0

# Versions, in one place.
catalog:
  a: 1
# a comment inside the block
  b: 2

# dependencies:
#   x: 1

testDependencies:
- not-really-a-list-but-compact
trailing: 1
# the end
";
        let b = Blocks::verified(text, &parse(text)).expect("splits");
        assert_eq!(b.keys().collect::<Vec<_>>(), ["name", "scala", "catalog", "testDependencies", "trailing"]);
        assert_eq!(
            b.select(|k| k == "catalog"),
            "\n# Versions, in one place.\ncatalog:\n  a: 1\n# a comment inside the block\n  b: 2\n"
        );
        assert_eq!(
            b.select(|k| k == "testDependencies"),
            "\n# dependencies:\n#   x: 1\n\ntestDependencies:\n- not-really-a-list-but-compact\n"
        );
        assert_eq!(b.select(|k| k == "name"), "# header\nname: app\n");
        assert_eq!(b.select(|k| k == "trailing"), "trailing: 1\n# the end\n");
        let masked = b.mask(|k| k == "catalog");
        assert_eq!(masked.lines().count(), text.lines().count());
        assert_eq!(masked.lines().nth(6), Some("  a: 1"));
        assert_eq!(parse(&masked), subset(&parse(text), |k| k == "catalog"));
    }

    #[test]
    fn quoted_keys_and_values_with_colons() {
        let text = "'$schema': https://x/y.json\n\"name\": a\nmainClass: a.Main # note: here\nurl: http://h:80/p\n";
        let b = Blocks::verified(text, &parse(text)).expect("splits");
        assert_eq!(b.keys().collect::<Vec<_>>(), ["$schema", "name", "mainClass", "url"]);
    }

    #[test]
    fn the_last_line_may_lack_a_newline() {
        let text = "a: 1\nb: 2";
        let b = Blocks::verified(text, &parse(text)).expect("splits");
        assert_eq!(b.select(|k| k == "b"), "b: 2\n");
        assert_eq!(b.select(|_| true), "a: 1\nb: 2\n");
    }

    #[test]
    fn crlf_line_endings() {
        let text = "a: 1\r\nb:\r\n  c: 2\r\n";
        let b = Blocks::verified(text, &parse(text)).expect("splits");
        assert_eq!(b.select(|k| k == "b"), "b:\r\n  c: 2\r\n");
    }

    #[test]
    fn files_it_cannot_split_are_refused() {
        for text in [
            "{a: 1, b: 2}\n",
            "- a\n- b\n",
            "  a: 1\n  b: 2\n",
            "%YAML 1.2\n---\na: 1\n",
            "? a\n: 1\n",
            "a: 1\n---\nb: 2\n",
        ] {
            let raw = serde_yaml_ng::from_str::<Value>(text).unwrap_or(Value::Null);
            assert!(Blocks::verified(text, &raw).is_none(), "{text:?}");
        }
        // A keep-chomped scalar at the end of a block would take in the blank lines masking adds.
        for text in ["a: |+\n  x\nb: 1\n", "a:\n  - >+\n    x\nb: 1\n"] {
            assert!(Blocks::verified(text, &parse(text)).is_none(), "{text:?}");
        }
        // Nothing follows the last block, so a keep-chomped scalar there is safe.
        let text = "b: 1\na: |+\n  x\n";
        assert!(Blocks::verified(text, &parse(text)).is_some());
        // A byte order mark before the first key.
        let text = "\u{feff}a: 1\nb: 2\n";
        assert_eq!(blocks(text).expect("splits").keys().collect::<Vec<_>>(), ["a", "b"]);
        // An anchor used in another block: each block alone doesn't parse to its value.
        let text = "a: &x {k: 1}\nb: *x\n";
        assert!(blocks(text).is_some());
        assert!(Blocks::verified(text, &parse(text)).is_none());
        // A merge key is fine when its anchor is in the same block.
        let text = "a:\n  base: &x {k: 1}\n  more:\n    <<: *x\nb: 2\n";
        assert!(Blocks::verified(text, &parse(text)).is_some());
    }

    #[test]
    fn a_leading_document_start_is_allowed() {
        let text = "---\na: 1\nb: 2\n";
        let b = Blocks::verified(text, &parse(text)).expect("splits");
        assert_eq!(b.select(|k| k == "a"), "---\na: 1\n");
    }
}
