/// Parses either a JSON depfile (`["a", ...]` / `{"inputs": [...]}`) or a Makefile `.d` depfile.
pub(super) fn parse_depfile(text: &str) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
        let arr = match &val {
            serde_json::Value::Array(a) => a,
            serde_json::Value::Object(obj) => obj
                .get("inputs")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| "JSON depfile object must have an `inputs` string array".to_string())?,
            _ => return Err("JSON depfile must be an array or `{ \"inputs\": [...] }`".into()),
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str().ok_or_else(|| "JSON depfile entries must be strings".to_string())?;
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
        return Ok(out);
    }

    // Makefile `.d` format: join backslash-newline continuations, split at rule `:`, unescape deps.
    let mut logical = String::with_capacity(text.len());
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(prefix) = line.strip_suffix('\\') {
            logical.push_str(prefix);
            logical.push(' ');
        } else {
            logical.push_str(line);
            logical.push('\n');
        }
    }

    let mut deps = Vec::new();
    for rule in logical.lines() {
        let rule = rule.trim();
        if rule.is_empty() || rule.starts_with('#') {
            continue;
        }
        let Some(rhs) = split_make_rule_rhs(rule) else { continue };
        deps.extend(split_make_tokens(rhs));
    }
    Ok(deps)
}

fn split_make_rule_rhs(rule: &str) -> Option<&str> {
    let bytes = rule.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            // Skip Windows drive prefix like `C:\...` or `C:/...`.
            let is_drive = i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'\\' | b'/'));
            if !is_drive {
                return Some(&rule[i + 1..]);
            }
        }
        i += 1;
    }
    None
}

fn split_make_tokens(rhs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek().copied() {
                Some(' ' | '\t' | '#' | ':' | '\\') => {
                    cur.push(chars.next().expect("peeked"));
                }
                _ => cur.push('\\'),
            },
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                cur.push('$');
            }
            c if c.is_ascii_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_makefile_and_json_depfiles() {
        let make = "out/A.scala out/B.scala: src/a.proto \\\n  src/my\\ dir/b.proto src/c.proto\n";
        assert_eq!(parse_depfile(make).unwrap(), vec!["src/a.proto", "src/my dir/b.proto", "src/c.proto"]);

        let win = "C:\\out\\A.scala: C:\\src\\a.proto D:/shared/b.proto\n";
        assert_eq!(parse_depfile(win).unwrap(), vec!["C:\\src\\a.proto", "D:/shared/b.proto"]);

        assert_eq!(parse_depfile(r#"["x.proto", "y.proto"]"#).unwrap(), vec!["x.proto", "y.proto"]);
        assert_eq!(parse_depfile(r#"{"inputs": ["a.smithy", "b.smithy"]}"#).unwrap(), vec!["a.smithy", "b.smithy"]);
        assert!(parse_depfile(r#"{"other": []}"#).is_err());
    }
}
