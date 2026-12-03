//! Comment-preserving YAML edits for `scpm.yaml` and `scpm-workspace.yaml`.
//!
//! Uses [`crate::yaml_blocks::Blocks::verified`] to ensure only plain block-style YAML files are
//! edited, preserves comments, blank lines, key order, and line endings, and verifies every edit
//! by re-parsing with `serde_yaml_ng` before returning.

use std::ops::Range;

use serde_yaml_ng::Value;

use crate::version::Ver;
use crate::yaml_blocks::Blocks;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EditError(pub String);

/// Formats a YAML version/spec value so `serde_yaml_ng` parses it back to the exact `Ver` string
/// (quoting floats like `'2.10'`, range operators like `'^1.2.3'`, etc.).
pub fn format_yaml_version(value: &str) -> String {
    let safe_plain = !value.is_empty()
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | ':'))
        && !value.starts_with(':')
        && !value.ends_with(':')
        && !value.contains(": ")
        && serde_yaml_ng::from_str::<Ver>(value).ok().is_some_and(|v| v.0 == value);
    if safe_plain { value.to_string() } else { format!("'{}'", value.replace('\'', "''")) }
}

/// Formats a YAML mapping key safely, emitting a plain unquoted key only when parsing it back as
/// YAML yields `Value::String` equal to `key` (both standalone and in mapping-key position).
fn format_yaml_key(key: &str) -> String {
    let safe_plain = !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
        && !key.starts_with(':')
        && !key.ends_with(':')
        && !key.contains(": ")
        && matches!(serde_yaml_ng::from_str::<Value>(key), Ok(Value::String(ref s)) if s == key)
        && serde_yaml_ng::from_str::<Value>(&format!("{key}: 1"))
            .ok()
            .and_then(|v| v.as_mapping()?.keys().next().cloned())
            == Some(Value::String(key.to_string()));
    if safe_plain {
        key.to_string()
    } else if key.chars().any(char::is_control) {
        serde_json::to_string(key).unwrap_or_else(|_| format!("'{}'", key.replace('\'', "''")))
    } else {
        format!("'{}'", key.replace('\'', "''"))
    }
}

/// Detects the dominant line ending in `text`.
fn line_ending(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Leading ASCII spaces on a line.
fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

/// Strips trailing `\r\n` or `\n`.
fn trim_eol(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

/// Parses a `key: rest` line (with leading indentation already stripped). Returns `(key, rest_after_colon)`.
///
/// For quoted keys (`"..."` or `'...'`), YAML 1.2 allows the value to immediately follow `:` without
/// whitespace (e.g. JSON-style `"version":"1.2.3"` in flow mappings).
fn parse_key_line(trimmed: &str) -> Option<(String, &str)> {
    match trimmed.chars().next()? {
        '\'' => {
            let bytes = trimmed.as_bytes();
            let mut i = 1usize;
            let mut key = String::new();
            let mut closed = None;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        key.push('\'');
                        i += 2;
                        continue;
                    }
                    closed = Some(i);
                    break;
                }
                let ch = trimmed[i..].chars().next()?;
                key.push(ch);
                i += ch.len_utf8();
            }
            let close = closed?;
            let after_quote = trimmed[close + 1..].trim_start();
            let rest = after_quote.strip_prefix(':')?;
            Some((key, rest))
        }
        '"' => {
            let close = trimmed[1..].find('"')? + 1;
            let key = &trimmed[1..close];
            if key.contains('\\') {
                return None;
            }
            let after_quote = trimmed[close + 1..].trim_start();
            let rest = after_quote.strip_prefix(':')?;
            Some((key.to_string(), rest))
        }
        '#' | '-' | '{' | '[' | '?' | '%' | '&' | '*' | '!' | '|' | '>' | '@' | '`' | ',' | ']' | '}' => None,
        _ => {
            let colon = trimmed
                .match_indices(':')
                .map(|(i, _)| i)
                .find(|&i| trimmed[i + 1..].is_empty() || trimmed[i + 1..].starts_with([' ', '\t']))?;
            let key = trimmed[..colon].trim_end();
            if key.is_empty() || key.contains(" #") || key.contains("\t#") {
                return None;
            }
            Some((key.to_string(), &trimmed[colon + 1..]))
        }
    }
}

/// Splits a YAML scalar value portion (after `:`) into `(leading_ws, value_part, trailing_ws_and_comment)`.
fn split_value_and_comment(after_colon: &str) -> (&str, &str, &str) {
    let ws_len = after_colon.len() - after_colon.trim_start_matches([' ', '\t']).len();
    let leading = &after_colon[..ws_len];
    let rest = &after_colon[ws_len..];
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws = true;
    for (i, c) in rest.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        if in_double && c == '\\' {
            escaped = true;
            prev_ws = false;
            continue;
        }
        if !in_double && c == '\'' {
            in_single = !in_single;
            prev_ws = false;
            continue;
        }
        if !in_single && c == '"' {
            in_double = !in_double;
            prev_ws = false;
            continue;
        }
        if !in_single && !in_double && c == '#' && prev_ws {
            let val_end = rest[..i].trim_end_matches([' ', '\t']).len();
            return (leading, &rest[..val_end], &rest[val_end..]);
        }
        prev_ws = c == ' ' || c == '\t';
    }
    let val_end = rest.trim_end_matches([' ', '\t']).len();
    (leading, &rest[..val_end], &rest[val_end..])
}

/// Replaces the scalar value on a `key: old_value # comment` line, keeping indentation, key text,
/// and inline comment intact.
fn replace_scalar_on_line(line: &str, new_val: &str) -> Option<String> {
    let (body, eol) = trim_eol(line);
    let indent = indent_of(body);
    let trimmed = &body[indent..];
    let (_, after_colon) = parse_key_line(trimmed)?;
    let colon_offset = body.len() - after_colon.len();
    let (leading, val_part, comment_part) = split_value_and_comment(after_colon);
    if val_part.is_empty() {
        return None;
    }
    let sep = if leading.is_empty() { " " } else { leading };
    Some(format!("{}{sep}{}{comment_part}{eol}", &body[..colon_offset], format_yaml_version(new_val)))
}

/// Finds the matching closing `}` for the `{` at `open_idx`, respecting single/double quotes and
/// nested `{}` / `[]`.
fn find_matching_brace(s: &str, open_idx: usize) -> Option<usize> {
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'{' => brace_depth += 1,
            b'}' => {
                brace_depth = brace_depth.checked_sub(1)?;
                if brace_depth == 0 && bracket_depth == 0 {
                    return Some(i);
                }
            }
            b'[' => bracket_depth += 1,
            b']' => {
                bracket_depth = bracket_depth.checked_sub(1)?;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits the interior of a flow mapping (`a: 1, b: "x, y"`) into top-level `(start, end)` byte
/// ranges, ignoring commas inside single/double quotes or nested `{}` / `[]`.
fn split_flow_entries(inside: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut entry_start = 0usize;
    let bytes = inside.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b',' if brace_depth == 0 && bracket_depth == 0 => {
                ranges.push((entry_start, i));
                entry_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    ranges.push((entry_start, inside.len()));
    ranges
}

/// Replaces `version: <old>` inside an inline flow mapping such as `{version: 1.0, exclude: [...]}`.
fn replace_flow_version(line: &str, new_val: &str) -> Option<String> {
    let (body, eol) = trim_eol(line);
    let indent = indent_of(body);
    let (_, after_outer_colon) = parse_key_line(&body[indent..])?;
    let outer_offset = body.len() - after_outer_colon.len();
    let (outer_leading, outer_val, _) = split_value_and_comment(after_outer_colon);
    if !outer_val.starts_with('{') {
        return None;
    }
    let brace_open = outer_offset + outer_leading.len();
    let brace_close = find_matching_brace(body, brace_open)?;
    if brace_close <= brace_open {
        return None;
    }
    let inside = &body[brace_open + 1..brace_close];
    for (start, end) in split_flow_entries(inside) {
        let entry = &inside[start..end];
        let trim_start = entry.len() - entry.trim_start_matches([' ', '\t']).len();
        let trimmed = &entry[trim_start..];
        let Some((key, after_colon)) = parse_key_line(trimmed) else {
            continue;
        };
        if key != "version" {
            continue;
        }
        let colon_rel = trimmed.len() - after_colon.len();
        let ws_len = after_colon.len() - after_colon.trim_start_matches([' ', '\t']).len();
        let val_slice = &after_colon[ws_len..];
        let val_trimmed = val_slice.trim_end_matches([' ', '\t']);
        if val_trimmed.is_empty() {
            return None;
        }
        let colon_abs = brace_open + 1 + start + trim_start + colon_rel;
        let val_end_abs = colon_abs + ws_len + val_trimmed.len();
        let sep = if ws_len == 0 { " " } else { &after_colon[..ws_len] };
        return Some(format!(
            "{}{sep}{}{}{eol}",
            &body[..colon_abs],
            format_yaml_version(new_val),
            &body[val_end_abs..]
        ));
    }
    None
}

/// Parses `text` and checks if it's an empty document (or `{}`), returning `Ok(None)` when empty
/// or `Ok(Some((raw, blocks)))` when a verified block mapping.
fn verified_blocks<'a>(text: &'a str) -> Result<Option<(Value, Blocks<'a>)>, EditError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(None);
    }
    let raw: Value = serde_yaml_ng::from_str(text).map_err(|e| EditError(format!("cannot parse YAML: {e}")))?;
    if matches!(raw, Value::Null) {
        return Ok(None);
    }
    let blocks = Blocks::verified(text, &raw).ok_or_else(|| {
        EditError(
            "this YAML file uses flow style, anchors, or constructs that cannot be edited automatically without \
             losing formatting; edit it by hand"
                .to_string(),
        )
    })?;
    Ok(Some((raw, blocks)))
}

/// Finds the line index of the header line for `section` within `range` (at `expected_indent`).
fn find_header_line(lines: &[&str], range: Range<usize>, section: &str, expected_indent: usize) -> Option<usize> {
    for i in range {
        let (body, _) = trim_eol(lines[i]);
        let body = if i == 0 { body.trim_start_matches('\u{feff}') } else { body };
        if body.trim().is_empty() || body.trim_start().starts_with('#') {
            continue;
        }
        if indent_of(body) == expected_indent
            && let Some((k, _)) = parse_key_line(&body[expected_indent..])
            && k == section
        {
            return Some(i);
        }
    }
    None
}

/// Child entries of a mapping starting at `header_idx` (with indentation `parent_indent`) up to `block_end`.
struct ChildEntry {
    key: String,
    start: usize,
    /// Exclusive line index of this entry's content (excludes comments/blanks belonging to the next entry).
    content_end: usize,
}

struct ScannedChildren {
    child_indent: usize,
    entries: Vec<ChildEntry>,
    /// True if any non-comment/blank child line at or below child indentation could not be parsed
    /// by `parse_key_line` (e.g. escaped double-quoted key or complex `?` key).
    has_unparsed: bool,
}

fn scan_children(lines: &[&str], header_idx: usize, block_end: usize, parent_indent: usize) -> ScannedChildren {
    let mut child_indent: Option<usize> = None;
    let mut entries: Vec<ChildEntry> = Vec::new();
    let mut has_unparsed = false;
    let mut in_unparsed = false;
    for (i, line) in lines.iter().enumerate().take(block_end).skip(header_idx + 1) {
        let (body, _) = trim_eol(line);
        if body.trim().is_empty() || body.trim_start().starts_with('#') {
            continue;
        }
        let ind = indent_of(body);
        if ind <= parent_indent {
            break;
        }
        let ci = *child_indent.get_or_insert(ind);
        if ind == ci {
            if let Some((k, _)) = parse_key_line(&body[ind..]) {
                entries.push(ChildEntry { key: k, start: i, content_end: i + 1 });
                in_unparsed = false;
            } else {
                has_unparsed = true;
                in_unparsed = true;
            }
        } else if ind > ci {
            if !in_unparsed && let Some(last) = entries.last_mut() {
                last.content_end = i + 1;
            }
        } else {
            has_unparsed = true;
            in_unparsed = true;
        }
    }
    ScannedChildren { child_indent: child_indent.unwrap_or(parent_indent + 2), entries, has_unparsed }
}

/// Inserts or updates `key: value` inside top-level mapping `section` in `text`, preserving
/// comments, formatting, and all other keys.
pub fn upsert_map_entry(text: &str, section: &str, key: &str, value: &str) -> Result<String, EditError> {
    let eol = line_ending(text);
    let Some((raw_before, blocks)) = verified_blocks(text)? else {
        // Empty or `{}` file: create the section cleanly.
        let prefix = if text.trim() == "{}" {
            String::new()
        } else if text.is_empty() || text.ends_with('\n') {
            text.to_string()
        } else {
            format!("{text}{eol}")
        };
        let out = format!(
            "{prefix}{}:{eol}  {}: {}{eol}",
            format_yaml_key(section),
            format_yaml_key(key),
            format_yaml_version(value)
        );
        verify_upsert(&out, &Value::Mapping(Default::default()), section, key, value)?;
        return Ok(out);
    };

    let mut owned: Vec<String> = blocks.lines().iter().map(|s| (*s).to_string()).collect();
    if let Some(range) = blocks.range(section) {
        let header_idx = find_header_line(blocks.lines(), range.clone(), section, 0)
            .ok_or_else(|| EditError(format!("cannot locate `{section}:` header line")))?;
        let scanned = scan_children(blocks.lines(), header_idx, range.end, 0);
        let child_indent = scanned.child_indent;
        let children = scanned.entries;

        if let Some(entry) = children.iter().find(|e| e.key == key) {
            // Update existing entry in place.
            let line = &owned[entry.start];
            let (body, _) = trim_eol(line);
            let (_, after_colon) = parse_key_line(&body[indent_of(body)..])
                .ok_or_else(|| EditError(format!("cannot parse entry `{key}` in `{section}`")))?;
            let (_, val_part, _) = split_value_and_comment(after_colon);
            if val_part.starts_with('{') {
                owned[entry.start] = replace_flow_version(line, value).ok_or_else(|| {
                    EditError(format!("cannot update flow mapping for `{key}` in `{section}`; edit it by hand"))
                })?;
            } else if !val_part.is_empty() {
                owned[entry.start] = replace_scalar_on_line(line, value)
                    .ok_or_else(|| EditError(format!("cannot update `{key}` in `{section}`")))?;
            } else {
                // Detailed block mapping (`DepDetails`): update its `version:` field.
                let sub_children = scan_children(blocks.lines(), entry.start, entry.content_end, child_indent).entries;
                let ver_entry = sub_children
                    .iter()
                    .find(|e| e.key == "version")
                    .ok_or_else(|| EditError(format!("cannot find `version:` under `{section}.{key}`")))?;
                owned[ver_entry.start] = replace_scalar_on_line(&owned[ver_entry.start], value)
                    .ok_or_else(|| EditError(format!("cannot update `version:` under `{section}.{key}`")))?;
            }
        } else {
            // Insert a new entry at the end of the section's content.
            let spaces = " ".repeat(child_indent);
            let new_line = format!("{spaces}{}: {}{eol}", format_yaml_key(key), format_yaml_version(value));
            let (header_body, header_eol) = trim_eol(&owned[header_idx]);
            let (_, after_colon) =
                parse_key_line(header_body).ok_or_else(|| EditError(format!("cannot parse `{section}:` header")))?;
            let (_, val_part, comment_part) = split_value_and_comment(after_colon);
            if val_part == "{}" {
                let colon_offset = header_body.len() - after_colon.len();
                let used_eol = if header_eol.is_empty() { eol } else { header_eol };
                owned[header_idx] = format!("{}{comment_part}{used_eol}", &header_body[..colon_offset]);
                owned.insert(header_idx + 1, new_line);
            } else if !val_part.is_empty() {
                return Err(EditError(format!(
                    "`{section}` uses inline flow syntax; convert it to a block mapping to edit it automatically"
                )));
            } else {
                let insert_at = children.last().map_or(header_idx + 1, |e| e.content_end);
                // Ensure the preceding line ends with a newline.
                if insert_at > 0 && !owned[insert_at - 1].ends_with('\n') {
                    owned[insert_at - 1].push_str(eol);
                }
                owned.insert(insert_at, new_line);
            }
        }
    } else {
        // Section doesn't exist yet: append it to the end of the file.
        if let Some(last) = owned.last_mut()
            && !last.ends_with('\n')
        {
            last.push_str(eol);
        }
        let needs_blank = owned.last().is_some_and(|l| !l.trim().is_empty());
        if needs_blank {
            owned.push(eol.to_string());
        }
        owned.push(format!("{}:{eol}", format_yaml_key(section)));
        owned.push(format!("  {}: {}{eol}", format_yaml_key(key), format_yaml_version(value)));
    }

    let result: String = owned.concat();
    verify_upsert(&result, &raw_before, section, key, value)?;
    Ok(result)
}

/// Removes `key` from top-level mapping `section` in `text`. Returns `Ok(None)` if `section` or
/// `key` was not present, or `Ok(Some(new_text))` if removed.
pub fn remove_map_entry(text: &str, section: &str, key: &str) -> Result<Option<String>, EditError> {
    let Some((raw_before, blocks)) = verified_blocks(text)? else {
        return Ok(None);
    };
    let Some(range) = blocks.range(section) else {
        return Ok(None);
    };
    let header_idx = find_header_line(blocks.lines(), range.clone(), section, 0)
        .ok_or_else(|| EditError(format!("cannot locate `{section}:` header line")))?;
    let scanned = scan_children(blocks.lines(), header_idx, range.end, 0);
    let Some(entry) = scanned.entries.iter().find(|e| e.key == key) else {
        return Ok(None);
    };

    let mut owned: Vec<String> = blocks.lines().iter().map(|s| (*s).to_string()).collect();
    if scanned.entries.len() == 1 && !scanned.has_unparsed {
        // Removing the sole entry (with no unparsed sibling lines): drop the header line and the
        // entry lines so we don't leave a bare `section:` (which YAML reads as `null`).
        owned.drain(header_idx..entry.content_end);
        // Clean up a double blank line left behind if needed.
        if header_idx < owned.len()
            && owned[header_idx].trim().is_empty()
            && (header_idx == 0 || owned[header_idx - 1].trim().is_empty())
        {
            owned.remove(header_idx);
        }
    } else {
        owned.drain(entry.start..entry.content_end);
    }

    let result: String = owned.concat();
    verify_remove(&result, &raw_before, section, key)?;
    Ok(Some(result))
}

/// Inserts or updates `key: value` inside a nested mapping `<outer>.<inner>` (e.g. `catalogs.spark`).
pub fn upsert_nested_map_entry(
    text: &str,
    outer: &str,
    inner: &str,
    key: &str,
    value: &str,
) -> Result<String, EditError> {
    let eol = line_ending(text);
    let Some((raw_before, blocks)) = verified_blocks(text)? else {
        let prefix = if text.trim() == "{}" {
            String::new()
        } else if text.is_empty() || text.ends_with('\n') {
            text.to_string()
        } else {
            format!("{text}{eol}")
        };
        let out = format!(
            "{prefix}{}:{eol}  {}:{eol}    {}: {}{eol}",
            format_yaml_key(outer),
            format_yaml_key(inner),
            format_yaml_key(key),
            format_yaml_version(value)
        );
        verify_nested_upsert(&out, &Value::Mapping(Default::default()), outer, inner, key, value)?;
        return Ok(out);
    };

    let mut owned: Vec<String> = blocks.lines().iter().map(|s| (*s).to_string()).collect();
    if let Some(range) = blocks.range(outer) {
        let outer_header = find_header_line(blocks.lines(), range.clone(), outer, 0)
            .ok_or_else(|| EditError(format!("cannot locate `{outer}:` header line")))?;
        let (outer_body, outer_eol) = trim_eol(&owned[outer_header]);
        let outer_trimmed = if outer_header == 0 { outer_body.trim_start_matches('\u{feff}') } else { outer_body };
        let (_, outer_after_colon) =
            parse_key_line(outer_trimmed).ok_or_else(|| EditError(format!("cannot parse `{outer}:` header")))?;
        let (_, outer_val, outer_comment) = split_value_and_comment(outer_after_colon);
        if outer_val == "{}" {
            let colon_offset = outer_body.len() - outer_after_colon.len();
            let used_eol = if outer_eol.is_empty() { eol } else { outer_eol };
            owned[outer_header] = format!("{}{outer_comment}{used_eol}", &outer_body[..colon_offset]);
            owned.insert(outer_header + 1, format!("  {}:{eol}", format_yaml_key(inner)));
            owned
                .insert(outer_header + 2, format!("    {}: {}{eol}", format_yaml_key(key), format_yaml_version(value)));
        } else if !outer_val.is_empty() {
            return Err(EditError(format!(
                "`{outer}` uses inline flow syntax; convert it to a block mapping to edit it automatically"
            )));
        } else {
            let inner_scanned = scan_children(blocks.lines(), outer_header, range.end, 0);
            let inner_indent = inner_scanned.child_indent;
            let inners = inner_scanned.entries;
            if let Some(inner_entry) = inners.iter().find(|e| e.key == inner) {
                let (inner_body, inner_eol) = trim_eol(&owned[inner_entry.start]);
                let inner_ind = indent_of(inner_body);
                let (_, inner_after_colon) = parse_key_line(&inner_body[inner_ind..])
                    .ok_or_else(|| EditError(format!("cannot parse `{outer}.{inner}:` header")))?;
                let (_, inner_val, inner_comment) = split_value_and_comment(inner_after_colon);
                let leaf_scanned =
                    scan_children(blocks.lines(), inner_entry.start, inner_entry.content_end, inner_indent);
                let leaf_indent = leaf_scanned.child_indent;
                let leaves = leaf_scanned.entries;
                if inner_val == "{}" {
                    let colon_offset = inner_body.len() - inner_after_colon.len();
                    let used_eol = if inner_eol.is_empty() { eol } else { inner_eol };
                    let spaces = " ".repeat(leaf_indent);
                    let new_line = format!("{spaces}{}: {}{eol}", format_yaml_key(key), format_yaml_version(value));
                    owned[inner_entry.start] = format!("{}{inner_comment}{used_eol}", &inner_body[..colon_offset]);
                    owned.insert(inner_entry.start + 1, new_line);
                } else if !inner_val.is_empty() {
                    return Err(EditError(format!(
                        "`{outer}.{inner}` uses inline flow syntax; convert it to a block mapping to edit it automatically"
                    )));
                } else if let Some(leaf) = leaves.iter().find(|e| e.key == key) {
                    owned[leaf.start] = replace_scalar_on_line(&owned[leaf.start], value)
                        .ok_or_else(|| EditError(format!("cannot update `{key}` in `{outer}.{inner}`")))?;
                } else {
                    let spaces = " ".repeat(leaf_indent);
                    let new_line = format!("{spaces}{}: {}{eol}", format_yaml_key(key), format_yaml_version(value));
                    let insert_at = leaves.last().map_or(inner_entry.start + 1, |e| e.content_end);
                    if insert_at > 0 && !owned[insert_at - 1].ends_with('\n') {
                        owned[insert_at - 1].push_str(eol);
                    }
                    owned.insert(insert_at, new_line);
                }
            } else {
                let sp1 = " ".repeat(inner_indent);
                let sp2 = " ".repeat(inner_indent + 2);
                let insert_at = inners.last().map_or(outer_header + 1, |e| e.content_end);
                if insert_at > 0 && !owned[insert_at - 1].ends_with('\n') {
                    owned[insert_at - 1].push_str(eol);
                }
                owned.insert(insert_at, format!("{sp1}{}:{eol}", format_yaml_key(inner)));
                owned.insert(
                    insert_at + 1,
                    format!("{sp2}{}: {}{eol}", format_yaml_key(key), format_yaml_version(value)),
                );
            }
        }
    } else {
        if let Some(last) = owned.last_mut()
            && !last.ends_with('\n')
        {
            last.push_str(eol);
        }
        let needs_blank = owned.last().is_some_and(|l| !l.trim().is_empty());
        if needs_blank {
            owned.push(eol.to_string());
        }
        owned.push(format!("{}:{eol}", format_yaml_key(outer)));
        owned.push(format!("  {}:{eol}", format_yaml_key(inner)));
        owned.push(format!("    {}: {}{eol}", format_yaml_key(key), format_yaml_version(value)));
    }

    let result: String = owned.concat();
    verify_nested_upsert(&result, &raw_before, outer, inner, key, value)?;
    Ok(result)
}

/// Removes `key` from nested mapping `<outer>.<inner>`. Returns `Ok(None)` if absent.
pub fn remove_nested_map_entry(text: &str, outer: &str, inner: &str, key: &str) -> Result<Option<String>, EditError> {
    let Some((raw_before, blocks)) = verified_blocks(text)? else {
        return Ok(None);
    };
    let Some(range) = blocks.range(outer) else {
        return Ok(None);
    };
    let outer_header = find_header_line(blocks.lines(), range.clone(), outer, 0)
        .ok_or_else(|| EditError(format!("cannot locate `{outer}:` header line")))?;
    let inners = scan_children(blocks.lines(), outer_header, range.end, 0);
    let Some(inner_entry) = inners.entries.iter().find(|e| e.key == inner) else {
        return Ok(None);
    };
    let leaves = scan_children(blocks.lines(), inner_entry.start, inner_entry.content_end, inners.child_indent);
    let Some(leaf) = leaves.entries.iter().find(|e| e.key == key) else {
        return Ok(None);
    };

    let mut owned: Vec<String> = blocks.lines().iter().map(|s| (*s).to_string()).collect();
    let drop_inner = leaves.entries.len() == 1 && !leaves.has_unparsed;
    let drop_outer = drop_inner && inners.entries.len() == 1 && !inners.has_unparsed;
    if drop_outer {
        owned.drain(outer_header..leaf.content_end);
    } else if drop_inner {
        owned.drain(inner_entry.start..leaf.content_end);
    } else {
        owned.drain(leaf.start..leaf.content_end);
    }

    let result: String = owned.concat();
    verify_nested_remove(&result, &raw_before, outer, inner, key)?;
    Ok(Some(result))
}

fn check_other_top_keys_unchanged(before: &Value, after: &Value, edited_section: &str) -> Result<(), EditError> {
    let Some(bm) = before.as_mapping() else {
        return Ok(());
    };
    let am = after.as_mapping();
    for (k, v) in bm {
        if k.as_str() == Some(edited_section) {
            continue;
        }
        let got = am.and_then(|m| m.get(k));
        if got != Some(v) {
            return Err(EditError(format!(
                "internal error: editing `{edited_section}` unexpectedly altered `{}`",
                k.as_str().unwrap_or("?")
            )));
        }
    }
    Ok(())
}

fn verify_upsert(result: &str, before: &Value, section: &str, key: &str, expected: &str) -> Result<(), EditError> {
    let after: Value =
        serde_yaml_ng::from_str(result).map_err(|e| EditError(format!("edited YAML failed verification: {e}")))?;
    check_other_top_keys_unchanged(before, &after, section)?;
    let entry = after
        .as_mapping()
        .and_then(|m| m.get(Value::String(section.to_string())))
        .and_then(Value::as_mapping)
        .and_then(|m| m.get(Value::String(key.to_string())))
        .ok_or_else(|| EditError(format!("edited YAML did not contain `{section}.{key}`")))?;
    let actual_ver = match entry {
        Value::Mapping(m) => m.get(Value::String("version".to_string())).cloned(),
        other => Some(other.clone()),
    };
    let parsed: Ver = actual_ver
        .and_then(|v| serde_yaml_ng::from_value(v).ok())
        .ok_or_else(|| EditError(format!("edited YAML `{section}.{key}` is not a valid version")))?;
    if parsed.0 != expected {
        return Err(EditError(format!(
            "edited YAML `{section}.{key}` parsed as `{}` instead of `{expected}`",
            parsed.0
        )));
    }
    // Verify other fields of a detailed mapping entry (e.g. `exclude`, `transitive`) are preserved.
    if let Some(before_entry) = before
        .as_mapping()
        .and_then(|m| m.get(Value::String(section.to_string())))
        .and_then(Value::as_mapping)
        .and_then(|m| m.get(Value::String(key.to_string())))
        .and_then(Value::as_mapping)
    {
        let after_entry = entry.as_mapping().ok_or_else(|| {
            EditError(format!("internal error: editing `{section}.{key}` lost detailed mapping fields"))
        })?;
        for (fk, fv) in before_entry {
            if fk.as_str() == Some("version") {
                continue;
            }
            if after_entry.get(fk) != Some(fv) {
                return Err(EditError(format!(
                    "internal error: editing `{section}.{key}` unexpectedly altered field `{}`",
                    fk.as_str().unwrap_or("?")
                )));
            }
        }
    }
    Ok(())
}

fn verify_nested_upsert(
    result: &str,
    before: &Value,
    outer: &str,
    inner: &str,
    key: &str,
    expected: &str,
) -> Result<(), EditError> {
    let after: Value =
        serde_yaml_ng::from_str(result).map_err(|e| EditError(format!("edited YAML failed verification: {e}")))?;
    check_other_top_keys_unchanged(before, &after, outer)?;
    let entry = after
        .as_mapping()
        .and_then(|m| m.get(Value::String(outer.to_string())))
        .and_then(Value::as_mapping)
        .and_then(|m| m.get(Value::String(inner.to_string())))
        .and_then(Value::as_mapping)
        .and_then(|m| m.get(Value::String(key.to_string())))
        .ok_or_else(|| EditError(format!("edited YAML did not contain `{outer}.{inner}.{key}`")))?;
    let parsed: Ver = serde_yaml_ng::from_value(entry.clone())
        .map_err(|e| EditError(format!("edited YAML `{outer}.{inner}.{key}` is not a valid version: {e}")))?;
    if parsed.0 != expected {
        return Err(EditError(format!(
            "edited YAML `{outer}.{inner}.{key}` parsed as `{}` instead of `{expected}`",
            parsed.0
        )));
    }
    Ok(())
}

fn verify_remove(result: &str, before: &Value, section: &str, key: &str) -> Result<(), EditError> {
    let after: Value = if result.trim().is_empty() {
        Value::Mapping(Default::default())
    } else {
        serde_yaml_ng::from_str(result).map_err(|e| EditError(format!("edited YAML failed verification: {e}")))?
    };
    check_other_top_keys_unchanged(before, &after, section)?;
    let sec_key = Value::String(section.to_string());
    let entry_key = Value::String(key.to_string());
    let mut expected_map =
        before.as_mapping().and_then(|m| m.get(&sec_key)).and_then(Value::as_mapping).cloned().unwrap_or_default();
    expected_map.remove(&entry_key);

    let after_sec = after.as_mapping().and_then(|m| m.get(&sec_key));
    if expected_map.is_empty() {
        let ok = after_sec.is_none() || after_sec.and_then(Value::as_mapping).is_some_and(|m| m.is_empty());
        if !ok {
            return Err(EditError(format!("edited YAML did not cleanly remove `{section}.{key}`")));
        }
    } else {
        let Some(after_map) = after_sec.and_then(Value::as_mapping) else {
            return Err(EditError(format!(
                "internal error: removing `{section}.{key}` unexpectedly dropped remaining entries in `{section}`"
            )));
        };
        if after_map != &expected_map {
            return Err(EditError(format!(
                "internal error: removing `{section}.{key}` unexpectedly altered sibling entries in `{section}`"
            )));
        }
    }
    Ok(())
}

fn verify_nested_remove(result: &str, before: &Value, outer: &str, inner: &str, key: &str) -> Result<(), EditError> {
    let after: Value = if result.trim().is_empty() {
        Value::Mapping(Default::default())
    } else {
        serde_yaml_ng::from_str(result).map_err(|e| EditError(format!("edited YAML failed verification: {e}")))?
    };
    check_other_top_keys_unchanged(before, &after, outer)?;
    let outer_key = Value::String(outer.to_string());
    let inner_key = Value::String(inner.to_string());
    let entry_key = Value::String(key.to_string());
    let mut expected_outer =
        before.as_mapping().and_then(|m| m.get(&outer_key)).and_then(Value::as_mapping).cloned().unwrap_or_default();
    if let Some(inner_val) = expected_outer.get_mut(&inner_key)
        && let Some(inner_map) = inner_val.as_mapping_mut()
    {
        inner_map.remove(&entry_key);
        if inner_map.is_empty() {
            expected_outer.remove(&inner_key);
        }
    }
    let after_outer = after.as_mapping().and_then(|m| m.get(&outer_key));
    if expected_outer.is_empty() {
        let ok = after_outer.is_none() || after_outer.and_then(Value::as_mapping).is_some_and(|m| m.is_empty());
        if !ok {
            return Err(EditError(format!("edited YAML did not cleanly remove `{outer}.{inner}.{key}`")));
        }
    } else {
        let Some(after_map) = after_outer.and_then(Value::as_mapping) else {
            return Err(EditError(format!(
                "internal error: removing `{outer}.{inner}.{key}` unexpectedly dropped remaining entries in `{outer}`"
            )));
        };
        if after_map != &expected_outer {
            return Err(EditError(format!(
                "internal error: removing `{outer}.{inner}.{key}` unexpectedly altered sibling entries in `{outer}`"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_comments_and_formatting_on_upsert_and_remove() {
        let yaml = "\
# Header comment
name: app
scala: 3.9.0

# Core libraries
dependencies:
  # FP library
  org.typelevel::cats-core: 2.12.0 # pinned
  io.circe::circe-core:
    version: 0.14.10 # json
    exclude:
      - org.slf4j:slf4j-api

# Test libs
testDependencies:
  org.scalameta::munit: 1.2.1
";
        // Update existing scalar preserving inline comment
        let updated = upsert_map_entry(yaml, "dependencies", "org.typelevel::cats-core", "2.13.0").unwrap();
        assert!(updated.contains("org.typelevel::cats-core: 2.13.0 # pinned"), "{updated}");
        assert!(updated.contains("# Header comment") && updated.contains("# FP library"));

        // Update detailed dependency preserving exclude and inline comment
        let updated2 = upsert_map_entry(&updated, "dependencies", "io.circe::circe-core", "^0.14.12").unwrap();
        assert!(updated2.contains("version: '^0.14.12' # json"), "{updated2}");
        assert!(updated2.contains("exclude:\n      - org.slf4j:slf4j-api"), "{updated2}");

        // Insert new dependency into existing section
        let added = upsert_map_entry(&updated2, "dependencies", "org.slf4j:slf4j-api", "2.10").unwrap();
        assert!(added.contains("org.slf4j:slf4j-api: '2.10'"), "{added}");
        assert!(added.contains("\n# Test libs\ntestDependencies:"), "{added}");

        // Insert into new section
        let with_runtime =
            upsert_map_entry(&added, "runtimeDependencies", "ch.qos.logback:logback-classic", "1.5.6").unwrap();
        assert!(
            with_runtime.contains("\nruntimeDependencies:\n  ch.qos.logback:logback-classic: 1.5.6\n"),
            "{with_runtime}"
        );

        // Remove single entry from multi-entry section
        let removed_one = remove_map_entry(&with_runtime, "dependencies", "io.circe::circe-core").unwrap().unwrap();
        assert!(!removed_one.contains("circe-core") && !removed_one.contains("exclude:"));
        assert!(removed_one.contains("org.typelevel::cats-core: 2.13.0 # pinned"));

        // Remove sole entry from section drops empty header
        let removed_section =
            remove_map_entry(&removed_one, "runtimeDependencies", "ch.qos.logback:logback-classic").unwrap().unwrap();
        assert!(!removed_section.contains("runtimeDependencies"));
    }

    #[test]
    fn nested_catalog_upsert_and_remove() {
        let yaml = "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n";
        let added = upsert_nested_map_entry(yaml, "catalogs", "spark", "org.apache.spark::spark-sql", "3.5.0").unwrap();
        assert!(added.contains("catalogs:\n  spark:\n    org.apache.spark::spark-sql: 3.5.0\n"), "{added}");
        let updated =
            upsert_nested_map_entry(&added, "catalogs", "spark", "org.apache.spark::spark-sql", "3.5.2").unwrap();
        assert!(updated.contains("org.apache.spark::spark-sql: 3.5.2"), "{updated}");
        let removed =
            remove_nested_map_entry(&updated, "catalogs", "spark", "org.apache.spark::spark-sql").unwrap().unwrap();
        assert!(!removed.contains("catalogs"));
    }

    #[test]
    fn handles_empty_object_manifest() {
        let yaml = "{}\n";
        let added = upsert_map_entry(yaml, "dependencies", "com.example:hello", "1.0").unwrap();
        assert_eq!(added, "dependencies:\n  com.example:hello: '1.0'\n");
    }

    #[test]
    fn formats_yaml_versions_safely() {
        assert_eq!(format_yaml_version("2.13.0"), "2.13.0");
        assert_eq!(format_yaml_version("2.10"), "'2.10'");
        assert_eq!(format_yaml_version("catalog"), "catalog");
        assert_eq!(format_yaml_version("catalog:spark"), "catalog:spark");
        assert_eq!(format_yaml_version("^1.2.3"), "'^1.2.3'");
        assert_eq!(format_yaml_version(">=1.2 <2"), "'>=1.2 <2'");
    }

    #[test]
    fn flow_mapping_version_preserves_quoted_commas_and_other_fields() {
        let yaml = "\
name: app
dependencies:
  com.example:lib: {version: '[1.0, 2.0)', exclude: ['org.slf4j:slf4j-api']} # keep {braces}
  com.example:lib2: {exclude: ['a:b'], version: \"[1.0,2.0)\", transitive: false}
";
        let u1 = upsert_map_entry(yaml, "dependencies", "com.example:lib", "2.1.0").unwrap();
        assert!(
            u1.contains("com.example:lib: {version: 2.1.0, exclude: ['org.slf4j:slf4j-api']} # keep {braces}"),
            "{u1}"
        );
        let u2 = upsert_map_entry(&u1, "dependencies", "com.example:lib2", "3.0.0").unwrap();
        assert!(u2.contains("com.example:lib2: {exclude: ['a:b'], version: 3.0.0, transitive: false}"), "{u2}");
    }

    #[test]
    fn expands_empty_flow_mappings_in_nested_catalogs_preserving_comments() {
        let yaml = "modules: ['modules/*']\ncatalogs: {} # named catalogs\n";
        let u1 = upsert_nested_map_entry(yaml, "catalogs", "spark", "org.apache.spark::spark-sql", "3.5.0").unwrap();
        assert!(u1.contains("catalogs: # named catalogs\n  spark:\n    org.apache.spark::spark-sql: 3.5.0\n"), "{u1}");

        let yaml2 = "modules: ['modules/*']\ncatalogs:\n  spark: {} # spark deps\n";
        let u2 = upsert_nested_map_entry(yaml2, "catalogs", "spark", "org.apache.spark::spark-sql", "3.5.0").unwrap();
        assert!(u2.contains("catalogs:\n  spark: # spark deps\n    org.apache.spark::spark-sql: 3.5.0\n"), "{u2}");
    }

    #[test]
    fn formats_yaml_keys_safely_for_numeric_bool_and_null_strings() {
        assert_eq!(format_yaml_key("org.typelevel::cats-core"), "org.typelevel::cats-core");
        assert_eq!(format_yaml_key("spark"), "spark");
        for special in ["123", "1.0", "true", "false", "null", "Null", "NULL", "-"] {
            let formatted = format_yaml_key(special);
            assert_ne!(formatted, special, "key `{special}` must be quoted");
            let parsed: Value = serde_yaml_ng::from_str(&format!("{formatted}: 1")).unwrap();
            let k = parsed.as_mapping().unwrap().keys().next().unwrap();
            assert_eq!(k, &Value::String(special.to_string()), "key `{special}` must round-trip as YAML string");
        }
        let added = upsert_nested_map_entry("modules: ['a']\n", "catalogs", "123", "com.example:lib", "1.0.0").unwrap();
        assert!(added.contains("  '123':\n"), "{added}");
    }

    #[test]
    fn flow_mapping_accepts_quoted_keys_without_space_after_colon() {
        let yaml = "\
name: app
dependencies:
  com.example:lib: {\"version\":\"1.2.3\",\"exclude\":[\"org.slf4j:slf4j-api\"],\"transitive\":false}
  com.example:lib2: {'version':'1.0.0', exclude: ['a:b']}
";
        let u1 = upsert_map_entry(yaml, "dependencies", "com.example:lib", "2.0.0").unwrap();
        assert!(u1.contains("\"version\": 2.0.0"), "{u1}");
        assert!(u1.contains("\"exclude\":[\"org.slf4j:slf4j-api\"]") && u1.contains("\"transitive\":false"), "{u1}");

        let u2 = upsert_map_entry(&u1, "dependencies", "com.example:lib2", "^1.5.0").unwrap();
        assert!(u2.contains("'version': '^1.5.0'"), "{u2}");
        assert!(u2.contains("exclude: ['a:b']"), "{u2}");
    }

    #[test]
    fn remove_map_entry_preserves_unparsed_sibling_lines_and_section_header() {
        // Double-quoted key with backslash escape is intentionally unparsed by `parse_key_line`,
        // yet is a valid YAML sibling entry in `dependencies`.
        let yaml = "\
name: app
dependencies:
  com.example:removable: 1.0.0
  \"com.example:kept\\\\x\": 2.0.0
";
        let edited = remove_map_entry(yaml, "dependencies", "com.example:removable").unwrap().unwrap();
        assert!(edited.contains("dependencies:\n"), "section header must stay for unparsed sibling: {edited}");
        assert!(edited.contains("\"com.example:kept\\\\x\": 2.0.0"), "unparsed sibling must stay: {edited}");
        assert!(!edited.contains("com.example:removable"), "{edited}");
    }
}
