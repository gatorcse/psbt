//! Comment-preserving, minimal-span YAML editing built on [`crate::yaml_blocks`].
//!
//! Every edit splices only the targeted line or flow entry, preserves comments and formatting, and
//! re-parses the resulting YAML to verify no sibling keys or values changed.

use serde_yaml_ng::{Mapping, Value};

use crate::yaml_blocks::Blocks;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EditError(pub String);

/// Formats `s` as a YAML scalar that round-trips back to the exact string `s` (quoting versions
/// like `'2.10'` or `'17'` that YAML would otherwise parse as floats or integers).
pub fn yaml_scalar(s: &str) -> String {
    if s.chars().any(char::is_control) {
        return format_double_quoted(s);
    }
    let safe_unquoted = !s.is_empty()
        && !s.starts_with([
            ' ', '\t', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`',
        ])
        && !s.ends_with([' ', '\t', ':'])
        && !s.contains(" #")
        && !s.contains(": ")
        && !s.chars().any(|c| matches!(c, ',' | '[' | ']' | '{' | '}'))
        && matches!(serde_yaml_ng::from_str::<Value>(s), Ok(Value::String(ref parsed)) if parsed == s);
    if safe_unquoted { s.to_string() } else { format!("'{}'", s.replace('\'', "''")) }
}

/// Formats a mapping key as a YAML key (`'2.13'` when numeric/ambiguous, plain otherwise).
pub fn yaml_key(k: &str) -> String {
    if k.chars().any(char::is_control) {
        return format_double_quoted(k);
    }
    let needs_quotes = k.is_empty()
        || k.starts_with([
            ' ', '\t', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`',
        ])
        || k.ends_with([' ', '\t'])
        || k.contains(": ")
        || k.contains(" #")
        || k.chars().any(|c| matches!(c, ',' | '[' | ']' | '{' | '}'))
        || !matches!(serde_yaml_ng::from_str::<Value>(k), Ok(Value::String(ref parsed)) if parsed == k);
    if needs_quotes { format!("'{}'", k.replace('\'', "''")) } else { k.to_string() }
}

fn format_double_quoted(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xffff {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let _ = write!(out, "\\U{code:08x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Sets `path... -> key` to `value` (as a YAML scalar formatted by [`yaml_scalar`]).
///
/// If `path... -> key` currently points to a detailed dependency mapping containing a `version`
/// field (`DepDetails`), only `version` is updated so `exclude`, `classifier`, `natives`, etc. are
/// preserved.
pub fn set_entry(text: &str, path: &[&str], key: &str, value: &str) -> Result<String, EditError> {
    let raw = parse_root_mapping(text)?;
    let existing = lookup_value(&raw, path).and_then(|v| lookup_key(v, key));
    let (target_path, target_key): (Vec<&str>, &str) = match existing {
        Some(Value::Mapping(m)) if m.contains_key("version") => {
            let mut p = path.to_vec();
            p.push(key);
            (p, "version")
        }
        _ => (path.to_vec(), key),
    };

    let eol = detect_eol(text);
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    // Ensure a trailing line without `\n` gets normalized cleanly only on edited lines.
    let len = lines.len();
    set_in_lines(&mut lines, 0, len, 0, &target_path, target_key, &yaml_scalar(value), eol)?;
    let out = lines.concat();
    verify_edit(text, &raw, &out, path.first().copied())?;
    Ok(out)
}

/// Removes `path... -> key`, returning `Ok(None)` if it was not present.
///
/// If removing `key` leaves its parent mapping (and ancestor mappings along `path`) empty, those
/// empty mapping headers are removed too so `scpm.yaml` does not end up with `dependencies:`
/// parsing as `null`. Empty `!replace` mappings and sequences must remain to suppress inherited entries.
pub fn remove_entry(text: &str, path: &[&str], key: &str) -> Result<Option<String>, EditError> {
    remove(text, path, key, false)
}

/// A delegated map must stay present even when its last pin is pruned.
pub fn remove_entry_keep_map(text: &str, path: &[&str], key: &str) -> Result<Option<String>, EditError> {
    remove(text, path, key, true)
}

fn remove(text: &str, path: &[&str], key: &str, keep_map: bool) -> Result<Option<String>, EditError> {
    let raw = parse_root_mapping(text)?;
    let Some(parent) = lookup_value(&raw, path) else { return Ok(None) };
    if lookup_key(parent, key).is_none() {
        return Ok(None);
    }
    let suppress_inherited = matches!(parent.get(key), Some(Value::Tagged(tag))
        if tag.tag == "replace" && tag.value.is_sequence());
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let len = lines.len();
    let changed = remove_with_prune(&mut lines, 0, len, path, key)?;
    if !changed {
        return Ok(None);
    }
    if keep_map
        && parent.as_mapping().is_some_and(|m| m.len() == 1)
        && let Some((last, prefix)) = path.split_last()
    {
        let len = lines.len();
        set_in_lines(&mut lines, 0, len, 0, prefix, last, "{}", detect_eol(text))?;
    }
    if suppress_inherited {
        let len = lines.len();
        set_in_lines(&mut lines, 0, len, 0, path, key, "!replace []", detect_eol(text))?;
    }
    let out = lines.concat();
    verify_edit(text, &raw, &out, path.first().copied())?;
    Ok(Some(out))
}

/// Appends `item` (formatted via [`yaml_scalar`]) to a top-level YAML sequence at `key`,
/// preserving comments and existing formatting. Creates `key:` if absent.
pub fn append_sequence_item(text: &str, key: &str, item: &str) -> Result<String, EditError> {
    let raw = parse_root_mapping(text)?;
    let eol = detect_eol(text);
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let len = lines.len();
    let entries = scan_entries(&lines, 0, len)?;
    let scalar = yaml_scalar(item);
    if let Some(entry) = entries.iter().find(|e| e.key == key) {
        let trimmed = entry.rest.trim();
        if trimmed.starts_with('[') {
            append_in_flow_seq(&mut lines[entry.start], entry.val_col, &scalar, eol)?;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            return Err(EditError(format!("`{key}` is a scalar (`{trimmed}`), expected a sequence")));
        } else {
            let item_indent = lines[entry.start + 1..entry.end]
                .iter()
                .filter_map(|l| {
                    let body = body_of(l);
                    let ind = indent_of(body);
                    let rest = &body[ind..];
                    (rest == "-" || rest.starts_with("- ") || rest.starts_with("-\t")).then_some(ind)
                })
                .next()
                .unwrap_or(entry.indent + 2);
            ensure_eol_before_insert(&mut lines, entry.end, eol);
            lines.insert(entry.end, format!("{}- {scalar}{eol}", " ".repeat(item_indent)));
        }
    } else {
        let insert_at = entries.last().map_or(len, |e| e.end);
        ensure_eol_before_insert(&mut lines, insert_at, eol);
        if !entries.is_empty() && insert_at > 0 && !lines[insert_at - 1].trim().is_empty() {
            lines.insert(insert_at, eol.to_string());
            lines.insert(insert_at + 1, format!("{}:{eol}", yaml_key(key)));
            lines.insert(insert_at + 2, format!("  - {scalar}{eol}"));
        } else {
            lines.insert(insert_at, format!("{}:{eol}", yaml_key(key)));
            lines.insert(insert_at + 1, format!("  - {scalar}{eol}"));
        }
    }
    let out = lines.concat();
    verify_edit(text, &raw, &out, Some(key))?;
    Ok(out)
}

fn append_in_flow_seq(line: &mut String, val_col: usize, scalar: &str, eol: &str) -> Result<(), EditError> {
    let line_eol = if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        eol
    };
    let body = line.trim_end_matches(['\n', '\r']);
    let rest = &body[val_col..];
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut skip_next = false;
    let mut depth = 0usize;
    let mut close_rel = None;
    for (i, ch) in rest.char_indices() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && escape {
                escape = false;
            } else if q == '"' && ch == '\\' {
                escape = true;
            } else if q == '\'' && ch == '\'' && rest[i + 1..].starts_with('\'') {
                skip_next = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_rel = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close_rel.ok_or_else(|| EditError("cannot edit multiline or unclosed flow sequence".into()))?;
    let inside = rest[1..close].trim();
    let comment_tail = &rest[close + 1..];
    let lead_sp = if rest[1..close].starts_with(' ') { " " } else { "" };
    let trail_sp = if rest[1..close].ends_with(' ') && !inside.is_empty() { " " } else { "" };
    let new_seq =
        if inside.is_empty() { format!("[{scalar}]") } else { format!("[{lead_sp}{inside}, {scalar}{trail_sp}]") };
    *line = format!("{}{new_seq}{comment_tail}{line_eol}", &body[..val_col]);
    Ok(())
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn parse_root_mapping(text: &str) -> Result<Value, EditError> {
    let raw: Value =
        serde_yaml_ng::from_str(text).map_err(|e| EditError(format!("cannot parse YAML before editing: {e}")))?;
    if raw.is_null() {
        return Ok(Value::Mapping(Mapping::new()));
    }
    if !raw.is_mapping() {
        return Err(EditError("expected a top-level YAML mapping".into()));
    }
    if Blocks::verified(text, &raw).is_none() {
        return Err(EditError(
            "cannot safely edit this YAML layout without reformatting (flow root, multi-document stream, or shared anchors)"
                .into(),
        ));
    }
    Ok(raw)
}

fn verify_edit(original: &str, orig_raw: &Value, edited: &str, changed_top_key: Option<&str>) -> Result<(), EditError> {
    let new_raw: Value = serde_yaml_ng::from_str(edited)
        .map_err(|e| EditError(format!("internal edit error: resulting YAML does not parse: {e}")))?;
    let new_map = match &new_raw {
        Value::Null => Mapping::new(),
        Value::Mapping(m) => m.clone(),
        _ => return Err(EditError("internal edit error: resulting YAML is not a mapping".into())),
    };
    if let Value::Mapping(orig_map) = orig_raw {
        for (k, v) in orig_map {
            if k.as_str() == changed_top_key {
                continue;
            }
            if new_map.get(k) != Some(v) {
                return Err(EditError(format!(
                    "internal edit error: unrelated key `{}` changed during edit",
                    k.as_str().unwrap_or("?")
                )));
            }
        }
    }
    let _ = original;
    Ok(())
}

fn lookup_value<'a>(mut val: &'a Value, path: &[&str]) -> Option<&'a Value> {
    for &seg in path {
        val = lookup_key(val, seg)?;
    }
    Some(val)
}

fn lookup_key<'a>(val: &'a Value, key: &str) -> Option<&'a Value> {
    let map = val.as_mapping()?;
    let value = map.iter().find_map(|(k, v)| match k {
        Value::String(s) if s == key => Some(v),
        Value::Number(n) if n.to_string() == key => Some(v),
        _ => None,
    })?;
    Some(match value {
        Value::Tagged(tagged) if tagged.tag == "replace" => &tagged.value,
        _ => value,
    })
}

/// Split off a local replacement tag and its spacing without losing the original spelling.
fn split_replace(rest: &str) -> (&str, &str) {
    if let Some(after) = rest.strip_prefix("!replace")
        && (after.is_empty() || after.starts_with([' ', '\t']))
    {
        let payload = after.trim_start_matches([' ', '\t']);
        (&rest[..rest.len() - payload.len()], payload)
    } else {
        ("", rest)
    }
}

fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn body_of(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = body_of(line).trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// Parses `key: rest` on a mapping line (already stripped of leading spaces).
/// Returns `(key_text, value_start_offset_in_trimmed, value_and_comment_rest)`.
fn split_kv(trimmed: &str) -> Option<(String, usize, &str)> {
    let mut chars = trimmed.char_indices();
    let first = chars.next()?.1;
    let (key, colon_idx) = match first {
        q @ ('"' | '\'') => {
            let mut end = None;
            let mut escape = false;
            for (i, c) in trimmed[1..].char_indices() {
                if q == '"' && escape {
                    escape = false;
                    continue;
                }
                if q == '"' && c == '\\' {
                    return None;
                }
                if c == q {
                    end = Some(i + 1);
                    break;
                }
            }
            let close = end?;
            let key = trimmed[1..close].replace("''", "'");
            let after = &trimmed[close + 1..];
            let ws = after.len() - after.trim_start_matches([' ', '\t']).len();
            let colon_idx = close + 1 + ws;
            if !trimmed[colon_idx..].starts_with(':') {
                return None;
            }
            (key, colon_idx)
        }
        '{' | '[' | '?' | '%' | '&' | '*' | '!' | '|' | '>' | '@' | '`' | ',' | ']' | '}' | '-' | '#' => {
            return None;
        }
        _ => {
            let colon_idx = trimmed
                .match_indices(':')
                .map(|(i, _)| i)
                .find(|&i| trimmed[i + 1..].is_empty() || trimmed[i + 1..].starts_with([' ', '\t']))?;
            let raw_key = trimmed[..colon_idx].trim_end_matches([' ', '\t']);
            if raw_key.contains(" #") || raw_key.contains("\t#") {
                return None;
            }
            (raw_key.to_string(), colon_idx)
        }
    };
    let after_colon = &trimmed[colon_idx + 1..];
    if !after_colon.is_empty() && !after_colon.starts_with([' ', '\t']) {
        return None;
    }
    let val_offset = colon_idx + 1 + (after_colon.len() - after_colon.trim_start_matches([' ', '\t']).len());
    Some((key, val_offset, &trimmed[val_offset..]))
}

#[derive(Debug)]
struct EntrySpan {
    key: String,
    start: usize,
    end: usize,
    indent: usize,
    val_col: usize,
    rest: String,
}

/// Scans direct entries of a block mapping within `lines[range_start..range_end]`.
fn scan_entries(lines: &[String], range_start: usize, range_end: usize) -> Result<Vec<EntrySpan>, EditError> {
    let mut first_content = None;
    for (idx, line) in lines.iter().enumerate().take(range_end).skip(range_start) {
        let body = body_of(line);
        if is_blank_or_comment(line) || body == "---" || body.starts_with("--- ") {
            continue;
        }
        first_content = Some(idx);
        break;
    }
    let Some(first_idx) = first_content else {
        return Ok(Vec::new());
    };
    let base_line = if first_idx == 0 {
        body_of(&lines[first_idx]).trim_start_matches('\u{feff}')
    } else {
        body_of(&lines[first_idx])
    };
    if base_line.trim_start().starts_with(['-', '\t']) {
        return Err(EditError("expected a block mapping, found a sequence or tab indentation".into()));
    }
    let indent = indent_of(base_line);
    let mut entries = Vec::new();
    let mut starts = Vec::new();
    for (idx, line) in lines.iter().enumerate().take(range_end).skip(range_start) {
        let body = if idx == 0 { body_of(line).trim_start_matches('\u{feff}') } else { body_of(line) };
        if is_blank_or_comment(line) || body == "---" || body.starts_with("--- ") {
            continue;
        }
        let line_indent = indent_of(body);
        if line_indent < indent {
            return Err(EditError("unexpected dedent inside YAML block".into()));
        }
        if line_indent == indent {
            let trimmed = &body[indent..];
            if trimmed.starts_with('-') && (trimmed.len() == 1 || trimmed[1..].starts_with([' ', '\t'])) {
                return Err(EditError("expected a block mapping, found a sequence".into()));
            }
            let (key, val_offset, rest) =
                split_kv(trimmed).ok_or_else(|| EditError(format!("cannot edit complex YAML line `{}`", trimmed)))?;
            let bom_len = if idx == 0 { body_of(line).len() - body.len() } else { 0 };
            starts.push((idx, key, bom_len + indent + val_offset, rest.to_string()));
        }
    }
    for (n, (start, key, val_col, rest)) in starts.iter().enumerate() {
        let limit = if n + 1 < starts.len() { starts[n + 1].0 } else { range_end };
        // Exclude trailing blank/comment lines belonging before the next key or at the end of the block.
        let mut end = limit;
        while end > *start + 1 && is_blank_or_comment(&lines[end - 1]) {
            end -= 1;
        }
        entries.push(EntrySpan { key: key.clone(), start: *start, end, indent, val_col: *val_col, rest: rest.clone() });
    }
    Ok(entries)
}

/// Splits a scalar value from any trailing `# comment` on a single YAML line.
fn split_scalar_and_comment(rest: &str) -> Result<(&str, &str), EditError> {
    let trimmed = rest.trim_end();
    if trimmed.is_empty() || trimmed.starts_with(['|', '>', '&', '*', '!']) {
        return Err(EditError(format!("cannot edit non-scalar value `{trimmed}`")));
    }
    if let Some(q @ ('\'' | '"')) = trimmed.chars().next() {
        let mut escape = false;
        let mut skip_next = false;
        let mut close = None;
        for (i, c) in trimmed[1..].char_indices() {
            if skip_next {
                skip_next = false;
                continue;
            }
            if q == '"' && escape {
                escape = false;
                continue;
            }
            if q == '"' && c == '\\' {
                escape = true;
                continue;
            }
            if c == '\'' && q == '\'' && trimmed[i + 2..].starts_with('\'') {
                skip_next = true;
                continue;
            }
            if c == q {
                close = Some(i + 1);
                break;
            }
        }
        let close = close.ok_or_else(|| EditError(format!("unterminated quoted value `{trimmed}`")))?;
        let after = &rest[close + 1..];
        return Ok((&rest[..close + 1], after));
    }
    // Unquoted scalar: comment starts at ` #` or `\t#`.
    let comment_start = rest.match_indices('#').find_map(|(i, _)| rest[..i].ends_with([' ', '\t']).then_some(i));
    match comment_start {
        Some(idx) => {
            let val = rest[..idx].trim_end_matches([' ', '\t']);
            Ok((val, &rest[val.len()..]))
        }
        None => {
            let val = rest.trim_end_matches([' ', '\t']);
            Ok((val, &rest[val.len()..]))
        }
    }
}

/// Returns `(prefix_ws_and_brace, inner, suffix_brace_and_comment)` if `rest` is a single-line flow mapping.
fn split_flow_mapping(rest: &str) -> Option<(&str, &str, &str)> {
    let (_, trimmed) = split_replace(rest.trim_start_matches([' ', '\t']));
    if !trimmed.starts_with('{') {
        return None;
    }
    let open = rest.len() - trimmed.len();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut depth = 0usize;
    for (i, c) in rest[open..].char_indices() {
        if let Some(q) = quote {
            if q == '"' && escape {
                escape = false;
                continue;
            }
            if q == '"' && c == '\\' {
                escape = true;
                continue;
            }
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let close = open + i;
                    return Some((&rest[..open + 1], &rest[open + 1..close], &rest[close..]));
                }
            }
            _ => {}
        }
    }
    None
}

struct FlowEntry {
    raw_key: String,
    key: String,
    value: String,
    /// Byte offset relative to the inside of the braces.
    value_start: usize,
}

fn parse_flow_entries(inner: &str) -> Result<Vec<FlowEntry>, EditError> {
    let mut parts = Vec::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in inner.char_indices() {
        if let Some(q) = quote {
            if q == '"' && escape {
                escape = false;
                continue;
            }
            if q == '"' && c == '\\' {
                escape = true;
                continue;
            }
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let item = inner[start..i].trim_end();
                if !item.is_empty() {
                    parts.push((start + item.len(), item.trim_start()));
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim_end();
    if !tail.is_empty() {
        parts.push((start + tail.len(), tail.trim_start()));
    }
    let mut out = Vec::with_capacity(parts.len());
    for (end, part) in parts {
        let (decoded, _, rest) = split_kv(part).ok_or_else(|| EditError(format!("cannot edit flow entry `{part}`")))?;
        let colon = part.len() - rest.len();
        let raw_key = part[..colon].trim_end().to_string();
        out.push(FlowEntry { raw_key, key: decoded, value: rest.to_owned(), value_start: end - rest.len() });
    }
    Ok(out)
}

fn set_in_flow(
    line: &mut String,
    rest_start: usize,
    path: &[&str],
    key: &str,
    new_scalar: &str,
) -> Result<(), EditError> {
    let Some((prefix, inner, _)) = split_flow_mapping(&line[rest_start..]) else {
        return Err(EditError("cannot edit multi-line flow mapping".into()));
    };
    let items = parse_flow_entries(inner)?;
    let head = path.first().copied().unwrap_or(key);
    if let Some(item) = items.iter().find(|item| item.key == head) {
        // Splice only the existing scalar, including inside nested detail
        // mappings. Rebuilding the whole mapping would normalize sibling bytes.
        let start = rest_start + prefix.len() + item.value_start;
        if path.is_empty() {
            let (tag, _) = split_replace(&item.value);
            line.replace_range(start + tag.len()..start + item.value.len(), new_scalar);
        } else {
            set_in_flow(line, start, &path[1..], key, new_scalar)?;
        }
        return Ok(());
    }
    let mut leaf = format!("{}: {}", yaml_key(key), new_scalar);
    for &seg in path.iter().rev() {
        leaf = format!("{}: {{{leaf}}}", yaml_key(seg));
    }
    let existing = inner.trim_end();
    let sep = if existing.is_empty() {
        ""
    } else if existing.ends_with(',') {
        " "
    } else {
        ", "
    };
    line.insert_str(rest_start + prefix.len() + existing.len(), &format!("{sep}{leaf}"));
    Ok(())
}

fn remove_in_flow(line: &mut String, rest_start: usize, path: &[&str], key: &str) -> Result<(bool, bool), EditError> {
    let line_eol = if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let body = &line[..line.len() - line_eol.len()];
    let rest = &body[rest_start..];
    let Some((prefix, inner, suffix)) = split_flow_mapping(rest) else {
        return Err(EditError("cannot edit multi-line flow mapping".into()));
    };
    let mut items = parse_flow_entries(inner)?;
    let changed;
    if path.is_empty() {
        let before = items.len();
        items.retain(|entry| entry.key != key);
        changed = items.len() != before;
    } else {
        let sub = path[0];
        let Some(pos) = items.iter().position(|entry| entry.key == sub) else {
            return Ok((false, false));
        };
        let mut sub_line = items[pos].value.clone();
        let (sub_changed, sub_empty) = remove_in_flow(&mut sub_line, 0, &path[1..], key)?;
        changed = sub_changed;
        if sub_empty {
            items.remove(pos);
        } else if sub_changed {
            items[pos].value = sub_line;
        }
    }
    if !changed {
        return Ok((false, false));
    }
    if items.is_empty() {
        if !split_replace(rest).0.is_empty() {
            *line = format!("{}{prefix}{suffix}{line_eol}", &body[..rest_start]);
            return Ok((true, false));
        }
        return Ok((true, true));
    }
    let lead_sp = if inner.starts_with(' ') { " " } else { "" };
    let trail_sp = if inner.ends_with(' ') { " " } else { "" };
    let rendered = items.iter().map(|item| format!("{} {}", item.raw_key, item.value)).collect::<Vec<_>>().join(", ");
    let new_body = format!("{}{}{lead_sp}{rendered}{trail_sp}{suffix}", &body[..rest_start], prefix);
    *line = format!("{new_body}{line_eol}");
    Ok((true, false))
}

#[allow(clippy::too_many_arguments)]
fn set_in_lines(
    lines: &mut Vec<String>,
    range_start: usize,
    range_end: usize,
    parent_indent: usize,
    path: &[&str],
    key: &str,
    new_scalar: &str,
    eol: &str,
) -> Result<(), EditError> {
    let entries = scan_entries(lines, range_start, range_end)?;
    let child_indent = entries
        .first()
        .map_or(if range_start == 0 && range_end == lines.len() { 0 } else { parent_indent + 2 }, |e| e.indent);
    if path.is_empty() {
        if let Some(entry) = entries.iter().find(|e| e.key == key) {
            let (tag, rest) = split_replace(&entry.rest);
            if rest.is_empty() || rest.starts_with('#') {
                return Err(EditError(format!("`{key}` is a block value, expected a scalar")));
            }
            let line = &mut lines[entry.start];
            let line_eol = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let body = &line[..line.len() - line_eol.len()];
            let (_, comment_suffix) = split_scalar_and_comment(rest)?;
            let new_body = format!("{}{tag}{new_scalar}{comment_suffix}", &body[..entry.val_col]);
            *line = format!("{new_body}{line_eol}");
            return Ok(());
        }
        // Append new entry at the end of this mapping.
        let insert_at = entries.last().map_or(range_end, |e| e.end);
        let pad = " ".repeat(child_indent);
        let new_line = format!("{pad}{}: {new_scalar}{eol}", yaml_key(key));
        ensure_eol_before_insert(lines, insert_at, eol);
        if range_start == 0
            && range_end == lines.len()
            && entries.is_empty()
            && lines.iter().any(|l| !l.trim().is_empty())
        {
            // File has comments only; append cleanly.
        }
        lines.insert(insert_at, new_line);
        return Ok(());
    }

    let head = path[0];
    if let Some(entry) = entries.iter().find(|e| e.key == head) {
        let (_, trimmed_rest) = split_replace(entry.rest.trim());
        if trimmed_rest.starts_with('{') {
            return set_in_flow(&mut lines[entry.start], entry.val_col, &path[1..], key, new_scalar);
        }
        if !trimmed_rest.is_empty() && !trimmed_rest.starts_with('#') {
            return Err(EditError(format!("`{head}` is a scalar (`{trimmed_rest}`), expected a mapping")));
        }
        return set_in_lines(lines, entry.start + 1, entry.end, entry.indent, &path[1..], key, new_scalar, eol);
    }

    // `head` is absent: append a new block for `path... -> key: new_scalar`.
    let insert_at = entries.last().map_or(range_end, |e| e.end);
    ensure_eol_before_insert(lines, insert_at, eol);
    let mut added = Vec::new();
    if range_start == 0 && range_end == lines.len() && !entries.is_empty() && !lines[insert_at - 1].trim().is_empty() {
        added.push(eol.to_string());
    }
    let mut cur_indent = child_indent;
    for &seg in path {
        added.push(format!("{}{}:{eol}", " ".repeat(cur_indent), yaml_key(seg)));
        cur_indent += 2;
    }
    added.push(format!("{}{}: {new_scalar}{eol}", " ".repeat(cur_indent), yaml_key(key)));
    for (offset, l) in added.into_iter().enumerate() {
        lines.insert(insert_at + offset, l);
    }
    Ok(())
}

/// Removes `key` at `path`, pruning any parent mappings along `path` that become empty.
fn remove_with_prune(
    lines: &mut Vec<String>,
    range_start: usize,
    range_end: usize,
    path: &[&str],
    key: &str,
) -> Result<bool, EditError> {
    let entries = scan_entries(lines, range_start, range_end)?;
    if path.is_empty() {
        let Some(entry) = entries.iter().find(|e| e.key == key) else {
            return Ok(false);
        };
        lines.drain(entry.start..entry.end);
        return Ok(true);
    }
    let head = path[0];
    let Some(entry) = entries.iter().find(|e| e.key == head) else {
        return Ok(false);
    };
    let entry_start = entry.start;
    let entry_end = entry.end;
    let val_col = entry.val_col;
    let (tag, trimmed_rest) = split_replace(entry.rest.trim());
    if trimmed_rest.starts_with('{') {
        let (changed, empty) = remove_in_flow(&mut lines[entry_start], val_col, &path[1..], key)?;
        if empty {
            lines.drain(entry_start..entry_end);
        }
        return Ok(changed);
    }
    if !trimmed_rest.is_empty() && !trimmed_rest.starts_with('#') {
        return Err(EditError(format!("`{head}` is a scalar, expected a mapping")));
    }
    let before_len = lines.len();
    let changed = remove_with_prune(lines, entry_start + 1, entry_end, &path[1..], key)?;
    if !changed {
        return Ok(false);
    }
    let delta = before_len - lines.len();
    let new_end = entry_end - delta;
    // Keep a replacement even when empty. Deleting it would re-enable inherited entries.
    let remaining = scan_entries(lines, entry_start + 1, new_end)?;
    if remaining.is_empty() {
        if tag.is_empty() {
            lines.drain(entry_start..new_end);
        } else {
            lines[entry_start].insert_str(val_col + tag.trim_end().len(), " {}");
        }
    }
    Ok(true)
}

fn ensure_eol_before_insert(lines: &mut [String], insert_at: usize, eol: &str) {
    if insert_at > 0
        && let Some(prev) = lines.get_mut(insert_at - 1)
        && !prev.ends_with('\n')
    {
        prev.push_str(eol);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_comments_and_quotes_yaml_floats() {
        let src = "\
# workspace app
name: app
scala: 3.9.0

# main deps
dependencies:
  org.typelevel::cats-core: 2.12.0 # keep this comment
  com.google.guava:guava:
    version: 33.4.0-jre
    exclude: ['org.checkerframework:*']
";
        let updated = set_entry(src, &["dependencies"], "org.typelevel::cats-core", "2.13.0").unwrap();
        assert!(updated.contains("org.typelevel::cats-core: 2.13.0 # keep this comment"), "{updated}");
        assert!(updated.contains("# workspace app"), "{updated}");
        assert!(updated.contains("# main deps"), "{updated}");

        let updated2 = set_entry(&updated, &["dependencies"], "com.google.guava:guava", "33.5.0-jre").unwrap();
        assert!(updated2.contains("version: 33.5.0-jre"), "{updated2}");
        assert!(updated2.contains("exclude: ['org.checkerframework:*']"), "{updated2}");

        // Version `2.10` must be single-quoted so YAML never reads it as float `2.1`.
        let added = set_entry(&updated2, &["dependencies"], "org.example::foo", "2.10").unwrap();
        assert!(added.contains("org.example::foo: '2.10'"), "{added}");
        let parsed: Value = serde_yaml_ng::from_str(&added).unwrap();
        assert_eq!(parsed["dependencies"]["org.example::foo"], Value::String("2.10".into()));
    }

    #[test]
    fn adds_missing_section_and_removes_empty_section() {
        let src = "name: app\nscala: 3.9.0\n";
        let added = set_entry(src, &["testDependencies"], "org.scalameta::munit", "1.2.1").unwrap();
        assert!(added.contains("testDependencies:\n  org.scalameta::munit: 1.2.1\n"), "{added}");

        // Removing the only entry prunes the empty `testDependencies:` header too.
        let removed = remove_entry(&added, &["testDependencies"], "org.scalameta::munit").unwrap().unwrap();
        assert_eq!(removed.trim(), "name: app\nscala: 3.9.0");
    }

    #[test]
    fn edits_flow_mappings_and_nested_variants() {
        let src = "\
name: core
variants:
  '2.13':
    dependencies: { org.typelevel::cats-core: 2.12.0, io.circe::circe-core: 0.14.10 }
";
        let updated =
            set_entry(src, &["variants", "2.13", "dependencies"], "org.typelevel::cats-core", "2.13.0").unwrap();
        assert!(updated.contains("org.typelevel::cats-core: 2.13.0, io.circe::circe-core: 0.14.10"), "{updated}");

        let added =
            set_entry(&updated, &["variants", "2.13", "testDependencies"], "org.scalameta::munit", "1.2.1").unwrap();
        let parsed: Value = serde_yaml_ng::from_str(&added).unwrap();
        assert_eq!(
            parsed["variants"]["2.13"]["testDependencies"]["org.scalameta::munit"],
            Value::String("1.2.1".into())
        );
    }

    #[test]
    fn rejects_tagged_blocks_without_a_version_as_non_scalar() {
        for header in ["!replace", "!replace # keep"] {
            let src = format!("dependencies:\n  g:a: {header}\n    classifier: tests\n");
            let err = set_entry(&src, &["dependencies"], "g:a", "2.0.0").unwrap_err();
            assert_eq!(err.0, "`g:a` is a block value, expected a scalar");
        }
    }

    #[test]
    fn adding_to_a_flow_map_preserves_the_original_line_ending() {
        for eol in ["", "\n", "\r\n"] {
            let src = format!("dependencies: {{g:a: 1.0.0  }} # keep{eol}");
            let updated = set_entry(&src, &["dependencies"], "g:b", "2.0.0").unwrap();
            assert_eq!(updated, format!("dependencies: {{g:a: 1.0.0, g:b: 2.0.0  }} # keep{eol}"));
        }
    }

    #[test]
    fn replacing_existing_values_keeps_sibling_bytes_and_final_newline_state() {
        for src in [
            "dependencies: {  g:a:  {version:  catalog,   exclude: [g:x]},g:b: 2.0.0, } # test",
            "dependencies:\r\n  g:a: catalog\t# first # second",
        ] {
            assert_eq!(set_entry(src, &["dependencies"], "g:a", "1.2.3").unwrap(), src.replace("catalog", "1.2.3"));
        }
    }

    #[test]
    fn preserves_nested_replacement_tags_and_dependency_details() {
        let path = &["variants", "3", "dependencies"];
        for src in [
            "variants: !replace # targets\n  3:\n    dependencies: !replace\n      g:a: !replace\n        version: !replace 1.0.0 # pin\n        classifier: tests\n",
            "variants: !replace { 3: { dependencies: !replace { g:a: !replace { version: !replace 1.0.0, classifier: tests } } } } # targets\n",
        ] {
            let updated = set_entry(src, path, "g:a", "2.0.0").unwrap();
            assert_eq!(updated, src.replace("1.0.0", "2.0.0"));
            let removed = remove_entry(&updated, path, "g:a").unwrap().unwrap();
            assert!(removed.contains("dependencies: !replace {}"), "{removed}");
            assert!(removed.contains("# targets"), "{removed}");
            let added = set_entry(&removed, path, "g:b", "1.0.0").unwrap();
            assert!(added.contains("dependencies: !replace {g:b: 1.0.0}"), "{added}");
        }
    }

    #[test]
    fn removing_a_replacement_sequence_still_suppresses_inherited_members() {
        for text in [
            "testDependencies:\n  bundles: !replace [local]\n",
            "testDependencies:\n  bundles: !replace\n    - local\n",
            "testDependencies: {bundles: !replace [local]}\n",
        ] {
            let out = remove_entry(text, &["testDependencies"], "bundles").unwrap().unwrap();
            assert!(out.contains("bundles: !replace []"), "{out}");
        }
    }

    #[test]
    fn retains_empty_replacement_when_pruning_ancestor_variants() {
        let path = &["variants", "3", "dependencies"];
        for src in [
            "variants: !replace  # targets\r\n  3:\r\n    dependencies:\r\n      g:a: 1.0.0\r\n",
            "variants: !replace { 3: { dependencies: { g:a: 1.0.0 } } }  # targets\r\n",
        ] {
            let removed = remove_entry(src, path, "g:a").unwrap().unwrap();
            assert_eq!(removed, "variants: !replace {}  # targets\r\n");
        }
    }

    #[test]
    fn refuses_shared_anchors_without_reformatting() {
        let src = "a: &x {k: 1}\ndependencies: *x\n";
        assert!(set_entry(src, &["dependencies"], "g:a", "1.0").is_err());
    }

    #[test]
    fn quotes_flow_indicators_controls_and_preserves_escaped_single_quote_comments() {
        let flow = "dependencies: { g:a: 1.0 }\n";
        let with_comma = set_entry(flow, &["dependencies"], "g:a", "1.2,3.4").unwrap();
        assert!(with_comma.contains("'1.2,3.4'"), "{with_comma}");

        let multiline = set_entry(flow, &["dependencies"], "g:a", "a\nb").unwrap();
        let parsed: Value = serde_yaml_ng::from_str(&multiline).unwrap();
        assert_eq!(parsed["dependencies"]["g:a"], Value::String("a\nb".into()));

        let escaped = "dependencies:\n  g:a: 'a''b' # keep comment\n";
        let updated = set_entry(escaped, &["dependencies"], "g:a", "2.0.0").unwrap();
        assert_eq!(updated, "dependencies:\n  g:a: 2.0.0 # keep comment\n");
    }

    #[test]
    fn appends_sequence_items_in_block_and_flow_layouts() {
        let block = "# header comment\nmodules:\n  - core # keep\n  - app\n";
        let added = append_sequence_item(block, "modules", "core-testkit").unwrap();
        assert!(added.contains("# header comment"), "{added}");
        assert!(added.contains("- core # keep"), "{added}");
        let parsed: Value = serde_yaml_ng::from_str(&added).unwrap();
        assert_eq!(parsed["modules"], serde_yaml_ng::from_str::<Value>("[core, app, core-testkit]").unwrap());

        let flow = "modules: ['core', 'app'] # comment\n";
        let added_flow = append_sequence_item(flow, "modules", "core-testkit").unwrap();
        assert!(added_flow.contains("# comment"), "{added_flow}");
        let parsed_flow: Value = serde_yaml_ng::from_str(&added_flow).unwrap();
        assert_eq!(parsed_flow["modules"], serde_yaml_ng::from_str::<Value>("[core, app, core-testkit]").unwrap());
    }
}
