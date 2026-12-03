//! Resilient lexer and recursive-descent parser for sbt build files (`*.sbt` and `project/*.scala`).
//!
//! Tracks 1-based line numbers on every token and AST node so warnings can report accurate
//! `file:line` locations. Designed to handle real-world sbt idioms (settings assignments, scoped
//! keys, `ModuleID` chains, `lazy val` project definitions, `crossProject`, `Seq`/`List`/`Map`
//! literals, `CrossVersion.partialVersion` `match` blocks, `if`/`else`, `object Versions`/`Deps`)
//! while gracefully skipping unrecognized Scala constructs without failing the import.

use std::fmt;

/// An AST node tagged with its 1-based starting line number.
#[derive(Debug, Clone, PartialEq)]
pub struct Spanned<T> {
    pub node: T,
    pub line: usize,
}

impl<T> Spanned<T> {
    pub fn new(node: T, line: usize) -> Self {
        Self { node, line }
    }
}

/// One piece of an interpolated string (`s"foo $bar ${baz}"`).
#[derive(Debug, Clone, PartialEq)]
pub enum StrPart {
    Literal(String),
    Var(String),
}

/// A top-level or block statement in a `.sbt` or `.scala` file.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    ValDef { is_lazy: bool, name: String, value: Spanned<Expr> },
    DefDef { name: String, value: Spanned<Expr> },
    ObjectDef { name: String, body: Vec<Spanned<Stmt>> },
    Package(String),
    Import(String),
    Expr(Spanned<Expr>),
}

/// A `case <pattern> [if <guard>] => <body>` branch inside a `match` expression.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchCase {
    pub pattern: Spanned<Expr>,
    pub guard: Option<Spanned<Expr>>,
    pub body: Spanned<Expr>,
    pub line: usize,
}

/// An expression in a `.sbt` or `.scala` file.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Str(String),
    InterpStr(Vec<StrPart>),
    Bool(bool),
    Int(i64),
    Ident(String),
    Select {
        target: Box<Spanned<Expr>>,
        name: String,
    },
    Apply {
        func: Box<Spanned<Expr>>,
        args: Vec<Spanned<Expr>>,
    },
    Infix {
        lhs: Box<Spanned<Expr>>,
        op: String,
        rhs: Box<Spanned<Expr>>,
    },
    Tuple(Vec<Spanned<Expr>>),
    Block(Vec<Spanned<Stmt>>),
    Match {
        scrutinee: Box<Spanned<Expr>>,
        cases: Vec<MatchCase>,
    },
    If {
        cond: Box<Spanned<Expr>>,
        then_branch: Box<Spanned<Expr>>,
        else_branch: Option<Box<Spanned<Expr>>>,
    },
    NamedArg {
        name: String,
        value: Box<Spanned<Expr>>,
    },
    /// A lambda `x => body` or `_ => body` (kept opaque for diagnostics).
    Lambda {
        param: String,
        body: Box<Spanned<Expr>>,
    },
    /// Unparsed/opaque construct with a short textual hint for diagnostics.
    Other(String),
}

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Ident(String),
    Op(String),
    Str(String),
    InterpStr(Vec<StrPart>),
    Int(i64),
    Bool(bool),
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semi,
    Colon,
    Eq,
    Newline,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    line: usize,
}

impl fmt::Display for TokKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokKind::Ident(s) | TokKind::Op(s) => f.write_str(s),
            TokKind::Str(s) => write!(f, "\"{s}\""),
            TokKind::InterpStr(_) => f.write_str("s\"...\""),
            TokKind::Int(n) => write!(f, "{n}"),
            TokKind::Bool(b) => write!(f, "{b}"),
            TokKind::LParen => f.write_str("("),
            TokKind::RParen => f.write_str(")"),
            TokKind::LBrace => f.write_str("{"),
            TokKind::RBrace => f.write_str("}"),
            TokKind::LBracket => f.write_str("["),
            TokKind::RBracket => f.write_str("]"),
            TokKind::Comma => f.write_str(","),
            TokKind::Dot => f.write_str("."),
            TokKind::Semi => f.write_str(";"),
            TokKind::Colon => f.write_str(":"),
            TokKind::Eq => f.write_str("="),
            TokKind::Newline => f.write_str("\\n"),
        }
    }
}

/// Parses an entire `.sbt` or `.scala` source file into top-level statements.
pub fn parse_file(src: &str) -> Vec<Spanned<Stmt>> {
    let tokens = tokenize(src);
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_stmts(false)
}

fn is_op_char(c: char) -> bool {
    matches!(
        c,
        '!' | '#' | '%' | '&' | '*' | '+' | '-' | '/' | ':' | '<' | '=' | '>' | '?' | '@' | '\\' | '^' | '|' | '~'
    )
}

fn tokenize(src: &str) -> Vec<Token> {
    let chars: Vec<char> = src.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut out = Vec::new();

    while i < len {
        let c = chars[i];
        // Line endings
        if c == '\n' {
            out.push(Token { kind: TokKind::Newline, line });
            line += 1;
            i += 1;
            continue;
        }
        if c == '\r' {
            if i + 1 < len && chars[i + 1] == '\n' {
                i += 1;
            }
            out.push(Token { kind: TokKind::Newline, line });
            line += 1;
            i += 1;
            continue;
        }
        // Horizontal whitespace
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Single-line comment
        if c == '/' && i + 1 < len && chars[i + 1] == '/' {
            i += 2;
            while i < len && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
            continue;
        }
        // Nested block comment /* ... */
        if c == '/' && i + 1 < len && chars[i + 1] == '*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if chars[i] == '\n' {
                    line += 1;
                    i += 1;
                } else if chars[i] == '/' && i + 1 < len && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Punctuation
        match c {
            '(' => {
                out.push(Token { kind: TokKind::LParen, line });
                i += 1;
                continue;
            }
            ')' => {
                out.push(Token { kind: TokKind::RParen, line });
                i += 1;
                continue;
            }
            '{' => {
                out.push(Token { kind: TokKind::LBrace, line });
                i += 1;
                continue;
            }
            '}' => {
                out.push(Token { kind: TokKind::RBrace, line });
                i += 1;
                continue;
            }
            '[' => {
                out.push(Token { kind: TokKind::LBracket, line });
                i += 1;
                continue;
            }
            ']' => {
                out.push(Token { kind: TokKind::RBracket, line });
                i += 1;
                continue;
            }
            ',' => {
                out.push(Token { kind: TokKind::Comma, line });
                i += 1;
                continue;
            }
            '.' => {
                out.push(Token { kind: TokKind::Dot, line });
                i += 1;
                continue;
            }
            ';' => {
                out.push(Token { kind: TokKind::Semi, line });
                i += 1;
                continue;
            }
            _ => {}
        }
        // Backtick identifier: `my-module`
        if c == '`' {
            let start_line = line;
            i += 1;
            let mut name = String::new();
            while i < len && chars[i] != '`' && chars[i] != '\n' {
                name.push(chars[i]);
                i += 1;
            }
            if i < len && chars[i] == '`' {
                i += 1;
            }
            out.push(Token { kind: TokKind::Ident(name), line: start_line });
            continue;
        }
        // Character literal `'a'` (skip cleanly; rarely used in sbt)
        if c == '\'' {
            let start_line = line;
            i += 1;
            let mut s = String::new();
            while i < len && chars[i] != '\'' && chars[i] != '\n' {
                if chars[i] == '\\' && i + 1 < len {
                    i += 1;
                }
                s.push(chars[i]);
                i += 1;
            }
            if i < len && chars[i] == '\'' {
                i += 1;
            }
            out.push(Token { kind: TokKind::Str(s), line: start_line });
            continue;
        }
        // String literal ("..." or """...""")
        if c == '"' {
            let start_line = line;
            let s = lex_string(&chars, &mut i, &mut line, StringMode::Plain);
            out.push(Token { kind: TokKind::Str(s), line: start_line });
            continue;
        }
        // Numbers (integers; negative numbers handled in parser)
        if c.is_ascii_digit() {
            let start_line = line;
            let mut num = String::new();
            while i < len && (chars[i].is_ascii_digit() || chars[i] == '_') {
                if chars[i] != '_' {
                    num.push(chars[i]);
                }
                i += 1;
            }
            // Skip optional L/f/d suffix
            if i < len && matches!(chars[i], 'L' | 'l') {
                i += 1;
            }
            let val = num.parse::<i64>().unwrap_or(0);
            out.push(Token { kind: TokKind::Int(val), line: start_line });
            continue;
        }
        // Identifiers, keywords, and interpolated strings (s"...", raw"...", f"...")
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start_line = line;
            let mut ident = String::new();
            while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                ident.push(chars[i]);
                i += 1;
            }
            // Interpolated string: `s"..."`, `raw"..."`, `f"..."` (single or triple-quoted)
            if i < len && chars[i] == '"' && matches!(ident.as_str(), "s" | "raw" | "f") {
                let mode = if ident == "raw" { StringMode::Raw } else { StringMode::Interpolated };
                let raw = lex_string(&chars, &mut i, &mut line, mode);
                let parts = parse_interp_parts(&raw);
                if parts.len() == 1
                    && let StrPart::Literal(lit) = &parts[0]
                {
                    out.push(Token { kind: TokKind::Str(lit.clone()), line: start_line });
                } else {
                    out.push(Token { kind: TokKind::InterpStr(parts), line: start_line });
                }
                continue;
            }
            let kind = match ident.as_str() {
                "true" => TokKind::Bool(true),
                "false" => TokKind::Bool(false),
                _ => TokKind::Ident(ident),
            };
            out.push(Token { kind, line: start_line });
            continue;
        }
        // Operators
        if is_op_char(c) {
            let start_line = line;
            let mut op = String::new();
            while i < len && is_op_char(chars[i]) {
                // Stop before a comment start `//` or `/*`
                if chars[i] == '/' && i + 1 < len && (chars[i + 1] == '/' || chars[i + 1] == '*') {
                    break;
                }
                op.push(chars[i]);
                i += 1;
            }
            let kind = match op.as_str() {
                ":" => TokKind::Colon,
                "=" => TokKind::Eq,
                _ => TokKind::Op(op),
            };
            out.push(Token { kind, line: start_line });
            continue;
        }
        // Any other character: skip safely
        i += 1;
    }

    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringMode {
    /// Plain `"..."` (decodes escapes) or `"""..."""` (preserves backslashes verbatim).
    Plain,
    /// `s` / `f` interpolators (decode standard Scala escapes in both single- and triple-quoted literals).
    Interpolated,
    /// `raw` interpolator (preserves backslashes verbatim in both single- and triple-quoted literals).
    Raw,
}

fn decode_scala_escape(ch: char) -> Option<char> {
    match ch {
        'b' => Some('\u{0008}'),
        't' => Some('\t'),
        'n' => Some('\n'),
        'f' => Some('\u{000C}'),
        'r' => Some('\r'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '\\' => Some('\\'),
        _ => None,
    }
}

fn decode_scala_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(next) = chars.next()
        {
            if let Some(decoded) = decode_scala_escape(next) {
                out.push(decoded);
            } else {
                out.push('\\');
                out.push(next);
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn lex_string(chars: &[char], i: &mut usize, line: &mut usize, mode: StringMode) -> String {
    let len = chars.len();
    // Triple-quoted string """...""" (plain & raw preserve backslashes verbatim; `s"""..."""` and
    // `f"""..."""` decode standard Scala escapes per `StringContext.processEscapes`).
    if *i + 2 < len && chars[*i] == '"' && chars[*i + 1] == '"' && chars[*i + 2] == '"' {
        *i += 3;
        let mut s = String::new();
        while *i < len {
            if *i + 2 < len && chars[*i] == '"' && chars[*i + 1] == '"' && chars[*i + 2] == '"' {
                // Handle trailing extra quotes before closing `"""`
                if *i + 3 < len && chars[*i + 3] == '"' {
                    s.push('"');
                    *i += 1;
                    continue;
                }
                *i += 3;
                break;
            }
            if chars[*i] == '\n' {
                *line += 1;
            }
            s.push(chars[*i]);
            *i += 1;
        }
        return if mode == StringMode::Interpolated { decode_scala_escapes(&s) } else { s };
    }
    // Single-line string "..."
    *i += 1; // skip opening `"`
    let mut s = String::new();
    while *i < len {
        let c = chars[*i];
        if c == '"' {
            *i += 1;
            break;
        }
        if c == '\n' {
            // Unterminated string: stop at newline without swallowing the rest of the file.
            break;
        }
        if c == '\\' && *i + 1 < len && chars[*i + 1] != '\n' {
            *i += 1;
            if mode == StringMode::Raw {
                s.push('\\');
                s.push(chars[*i]);
            } else if let Some(decoded) = decode_scala_escape(chars[*i]) {
                s.push(decoded);
            } else {
                s.push('\\');
                s.push(chars[*i]);
            }
            *i += 1;
            continue;
        }
        s.push(c);
        *i += 1;
    }
    s
}

fn parse_interp_parts(raw: &str) -> Vec<StrPart> {
    let mut parts = Vec::new();
    let mut lit = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let len = chars.len();
    let mut i = 0;
    while i < len {
        if chars[i] == '$' {
            if i + 1 < len && chars[i + 1] == '$' {
                lit.push('$');
                i += 2;
                continue;
            }
            if i + 1 < len && chars[i + 1] == '{' {
                if !lit.is_empty() {
                    parts.push(StrPart::Literal(std::mem::take(&mut lit)));
                }
                i += 2;
                let mut expr = String::new();
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    if chars[i] == '{' {
                        depth += 1;
                        expr.push('{');
                    } else if chars[i] == '}' {
                        depth -= 1;
                        if depth > 0 {
                            expr.push('}');
                        }
                    } else {
                        expr.push(chars[i]);
                    }
                    i += 1;
                }
                parts.push(StrPart::Var(expr.trim().to_string()));
                continue;
            }
            if i + 1 < len && (chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_') {
                if !lit.is_empty() {
                    parts.push(StrPart::Literal(std::mem::take(&mut lit)));
                }
                i += 1;
                let mut var = String::new();
                while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    var.push(chars[i]);
                    i += 1;
                }
                parts.push(StrPart::Var(var));
                continue;
            }
        }
        lit.push(chars[i]);
        i += 1;
    }
    if !lit.is_empty() || parts.is_empty() {
        parts.push(StrPart::Literal(lit));
    }
    parts
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_kind(&self) -> Option<&TokKind> {
        self.peek().map(|t| &t.kind)
    }

    fn current_line(&self) -> usize {
        self.peek().map(|t| t.line).or_else(|| self.tokens.last().map(|t| t.line)).unwrap_or(1)
    }

    fn bump(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let t = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(t)
        } else {
            None
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek_kind(), Some(TokKind::Newline)) {
            self.pos += 1;
        }
    }

    fn skip_sep(&mut self) {
        while matches!(self.peek_kind(), Some(TokKind::Newline | TokKind::Semi)) {
            self.pos += 1;
        }
    }

    /// Peeks at the next non-newline token without consuming newlines.
    fn peek_non_nl(&self) -> Option<&Token> {
        let mut p = self.pos;
        while matches!(self.tokens.get(p).map(|t| &t.kind), Some(TokKind::Newline)) {
            p += 1;
        }
        self.tokens.get(p)
    }

    fn is_ident(&self, expected: &str) -> bool {
        matches!(self.peek_kind(), Some(TokKind::Ident(s)) if s == expected)
    }

    fn eat_ident(&mut self, expected: &str) -> bool {
        if self.is_ident(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_stmts(&mut self, stop_at_rbrace: bool) -> Vec<Spanned<Stmt>> {
        let mut stmts = Vec::new();
        loop {
            self.skip_sep();
            match self.peek_kind() {
                None => break,
                Some(TokKind::RBrace) if stop_at_rbrace => break,
                Some(TokKind::RBrace) => {
                    self.pos += 1;
                    continue;
                }
                _ => {}
            }
            let before = self.pos;
            if let Some(stmt) = self.parse_stmt() {
                stmts.push(stmt);
            }
            // Guarantee forward progress even on unexpected tokens
            if self.pos == before {
                self.pos += 1;
            }
        }
        stmts
    }

    fn parse_stmt(&mut self) -> Option<Spanned<Stmt>> {
        let line = self.current_line();
        // Skip visibility/modifier keywords like `private`, `override`, `final`, `implicit`, `sealed`
        let mut is_lazy = false;
        loop {
            if self.eat_ident("lazy") {
                is_lazy = true;
                self.skip_newlines();
            } else if self.eat_ident("private")
                || self.eat_ident("protected")
                || self.eat_ident("override")
                || self.eat_ident("final")
                || self.eat_ident("implicit")
                || self.eat_ident("sealed")
                || self.eat_ident("abstract")
                || self.eat_ident("case")
            {
                // Skip optional `[this]` scope on `private[pkg]`
                if matches!(self.peek_kind(), Some(TokKind::LBracket)) {
                    self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                }
                self.skip_newlines();
            } else {
                break;
            }
        }

        if self.eat_ident("package") {
            let mut pkg = String::new();
            while let Some(tok) = self.peek() {
                match &tok.kind {
                    TokKind::Newline | TokKind::Semi | TokKind::LBrace => break,
                    TokKind::Ident(s) => {
                        pkg.push_str(s);
                        self.pos += 1;
                    }
                    TokKind::Dot => {
                        pkg.push('.');
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
            return Some(Spanned::new(Stmt::Package(pkg), line));
        }

        if self.eat_ident("import") {
            let mut imp = String::new();
            while let Some(tok) = self.peek() {
                match &tok.kind {
                    TokKind::Newline | TokKind::Semi => break,
                    TokKind::LBrace => {
                        self.skip_balanced(TokKind::LBrace, TokKind::RBrace);
                        imp.push_str("{...}");
                    }
                    other => {
                        imp.push_str(&other.to_string());
                        self.pos += 1;
                    }
                }
            }
            return Some(Spanned::new(Stmt::Import(imp), line));
        }

        if self.eat_ident("object") {
            self.skip_newlines();
            let name = match self.bump() {
                Some(Token { kind: TokKind::Ident(s), .. }) => s,
                _ => return None,
            };
            // Skip `extends Foo with Bar` until `{` or newline
            while let Some(tok) = self.peek() {
                match tok.kind {
                    TokKind::LBrace => break,
                    TokKind::Newline | TokKind::Semi => {
                        if matches!(self.peek_non_nl().map(|t| &t.kind), Some(TokKind::LBrace)) {
                            self.skip_newlines();
                        }
                        break;
                    }
                    _ => {
                        self.pos += 1;
                    }
                }
            }
            let body = if matches!(self.peek_kind(), Some(TokKind::LBrace)) {
                self.pos += 1;
                let stmts = self.parse_stmts(true);
                if matches!(self.peek_kind(), Some(TokKind::RBrace)) {
                    self.pos += 1;
                }
                stmts
            } else {
                Vec::new()
            };
            return Some(Spanned::new(Stmt::ObjectDef { name, body }, line));
        }

        // Skip `class` / `trait` / `type` definitions cleanly
        if self.eat_ident("class") || self.eat_ident("trait") {
            while let Some(tok) = self.peek() {
                match tok.kind {
                    TokKind::LBrace => {
                        self.skip_balanced(TokKind::LBrace, TokKind::RBrace);
                        break;
                    }
                    TokKind::Newline | TokKind::Semi => break,
                    TokKind::LParen => self.skip_balanced(TokKind::LParen, TokKind::RParen),
                    TokKind::LBracket => self.skip_balanced(TokKind::LBracket, TokKind::RBracket),
                    _ => self.pos += 1,
                }
            }
            return Some(Spanned::new(Stmt::Expr(Spanned::new(Expr::Other("class/trait".into()), line)), line));
        }

        if self.eat_ident("type") {
            while let Some(tok) = self.peek() {
                if matches!(tok.kind, TokKind::Newline | TokKind::Semi) {
                    break;
                }
                self.pos += 1;
            }
            return None;
        }

        if self.eat_ident("val") || self.eat_ident("var") {
            return self.parse_val_or_def(line, is_lazy, false);
        }

        if self.eat_ident("def") {
            return self.parse_val_or_def(line, false, true);
        }

        let expr = self.parse_expr()?;
        Some(Spanned::new(Stmt::Expr(expr), line))
    }

    fn parse_val_or_def(&mut self, line: usize, is_lazy: bool, is_def: bool) -> Option<Spanned<Stmt>> {
        self.skip_newlines();
        let name = match self.bump() {
            Some(Token { kind: TokKind::Ident(s), .. }) => s,
            _ => {
                self.skip_to_stmt_end();
                return None;
            }
        };
        // Skip optional type params `[...]`, parameter lists `(...)`, and type annotation `: Type`
        // until `=`.
        let mut saw_eq = false;
        while let Some(tok) = self.peek() {
            match tok.kind {
                TokKind::Eq => {
                    self.pos += 1;
                    saw_eq = true;
                    break;
                }
                TokKind::LBracket => self.skip_balanced(TokKind::LBracket, TokKind::RBracket),
                TokKind::LParen => self.skip_balanced(TokKind::LParen, TokKind::RParen),
                TokKind::Newline | TokKind::Semi => break,
                _ => self.pos += 1,
            }
        }
        if !saw_eq {
            return None;
        }
        self.skip_newlines();
        let value = self.parse_expr()?;
        if is_def {
            Some(Spanned::new(Stmt::DefDef { name, value }, line))
        } else {
            Some(Spanned::new(Stmt::ValDef { is_lazy, name, value }, line))
        }
    }

    fn skip_balanced(&mut self, open: TokKind, close: TokKind) {
        if self.peek_kind() != Some(&open) {
            return;
        }
        self.pos += 1;
        let mut depth = 1usize;
        while let Some(tok) = self.bump() {
            if tok.kind == open {
                depth += 1;
            } else if tok.kind == close {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
    }

    fn skip_to_stmt_end(&mut self) {
        while let Some(tok) = self.peek() {
            if matches!(tok.kind, TokKind::Newline | TokKind::Semi | TokKind::RBrace) {
                break;
            }
            self.pos += 1;
        }
    }

    /// Parses an expression with precedence climbing.
    fn parse_expr(&mut self) -> Option<Spanned<Expr>> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Option<Spanned<Expr>> {
        let mut lhs = self.parse_prefix()?;

        loop {
            // Check postfix `.member`, `(args)`, `[typeArgs]`, `match { ... }` — possibly across newlines
            if self.try_parse_postfix(&mut lhs) {
                continue;
            }

            // Check named argument `name = expr` (only at lowest precedence inside arg lists, handled in parse_args;
            // here handle `=>` lambda if `lhs` is an ident or tuple)
            if min_bp <= 1 && matches!(self.peek_kind(), Some(TokKind::Op(op)) if op == "=>") {
                let line = lhs.line;
                self.pos += 1;
                self.skip_newlines();
                let body = self.parse_expr_bp(0).unwrap_or_else(|| Spanned::new(Expr::Other("empty".into()), line));
                let param = match &lhs.node {
                    Expr::Ident(s) => s.clone(),
                    _ => "_".to_string(),
                };
                lhs = Spanned::new(Expr::Lambda { param, body: Box::new(body) }, line);
                continue;
            }

            // Determine if there is an infix operator (either directly, or after a newline for known continuations)
            let op_info = self.peek_infix_op();
            let Some((op, l_bp, r_bp, skip_nl_first, is_method_infix)) = op_info else {
                break;
            };
            if l_bp < min_bp {
                break;
            }

            if skip_nl_first {
                self.skip_newlines();
            }
            let op_line = self.current_line();
            self.pos += 1; // consume operator token

            // For `a intransitive()` or `a withSources()`, the rhs might be `()` or absent
            if is_method_infix {
                match self.peek_kind() {
                    Some(TokKind::LParen) => {
                        let args = self.parse_paren_args();
                        lhs = Spanned::new(
                            Expr::Apply {
                                func: Box::new(Spanned::new(Expr::Select { target: Box::new(lhs), name: op }, op_line)),
                                args,
                            },
                            op_line,
                        );
                        continue;
                    }
                    Some(TokKind::LBrace) => {
                        if let Some(blk) = self.parse_block() {
                            lhs = Spanned::new(
                                Expr::Apply {
                                    func: Box::new(Spanned::new(
                                        Expr::Select { target: Box::new(lhs), name: op },
                                        op_line,
                                    )),
                                    args: vec![blk],
                                },
                                op_line,
                            );
                            continue;
                        }
                    }
                    None
                    | Some(TokKind::Newline | TokKind::Semi | TokKind::Comma | TokKind::RParen | TokKind::RBrace) => {
                        // Zero-arg postfix method (e.g. `dep intransitive`)
                        lhs = Spanned::new(Expr::Select { target: Box::new(lhs), name: op }, op_line);
                        continue;
                    }
                    _ => {}
                }
            }

            // Allow newline after an infix operator before its RHS (e.g. `libraryDependencies ++= \n Seq(...)`)
            self.skip_newlines();
            let Some(rhs) = self.parse_expr_bp(r_bp) else {
                break;
            };
            let line = lhs.line;
            if is_method_infix {
                lhs = Spanned::new(
                    Expr::Apply {
                        func: Box::new(Spanned::new(Expr::Select { target: Box::new(lhs), name: op }, op_line)),
                        args: vec![rhs],
                    },
                    line,
                );
            } else {
                lhs = Spanned::new(Expr::Infix { lhs: Box::new(lhs), op, rhs: Box::new(rhs) }, line);
            }
        }

        Some(lhs)
    }

    /// Tries to parse postfix constructs: `.field`, `(args)`, `[T]`, `match { ... }`.
    fn try_parse_postfix(&mut self, lhs: &mut Spanned<Expr>) -> bool {
        // `.member` (allowed across newlines: `\n  .settings(...)`)
        if matches!(self.peek_kind(), Some(TokKind::Dot))
            || (matches!(self.peek_kind(), Some(TokKind::Newline))
                && matches!(self.peek_non_nl().map(|t| &t.kind), Some(TokKind::Dot)))
        {
            self.skip_newlines();
            self.pos += 1; // `.`
            self.skip_newlines();
            if let Some(tok) = self.bump() {
                let name = match tok.kind {
                    TokKind::Ident(s) | TokKind::Op(s) => s,
                    _ => return true,
                };
                let line = lhs.line;
                let prev = std::mem::replace(lhs, Spanned::new(Expr::Other(String::new()), line));
                *lhs = Spanned::new(Expr::Select { target: Box::new(prev), name }, line);
                return true;
            }
            return false;
        }

        // Type arguments `[T, U]` right after an identifier/select (e.g. `Seq[String](...)`, `taskKey[Unit]("...")`)
        if matches!(self.peek_kind(), Some(TokKind::LBracket)) {
            self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
            return true;
        }

        // Function call `(args...)` on the same line (or immediately after)
        if matches!(self.peek_kind(), Some(TokKind::LParen)) {
            let args = self.parse_paren_args();
            let line = lhs.line;
            let prev = std::mem::replace(lhs, Spanned::new(Expr::Other(String::new()), line));
            *lhs = Spanned::new(Expr::Apply { func: Box::new(prev), args }, line);
            return true;
        }

        // Brace application `Def.task { ... }` or `Def.setting { ... }` on the same line
        if matches!(self.peek_kind(), Some(TokKind::LBrace)) {
            let line = lhs.line;
            if let Some(blk) = self.parse_block() {
                let prev = std::mem::replace(lhs, Spanned::new(Expr::Other(String::new()), line));
                *lhs = Spanned::new(Expr::Apply { func: Box::new(prev), args: vec![blk] }, line);
                return true;
            }
        }

        // `expr match { case ... }` (allowed across newlines if `match` follows immediately)
        if self.is_ident("match")
            || (matches!(self.peek_kind(), Some(TokKind::Newline))
                && matches!(self.peek_non_nl().map(|t| &t.kind), Some(TokKind::Ident(s)) if s == "match"))
        {
            self.skip_newlines();
            self.pos += 1; // consume `match`
            self.skip_newlines();
            let cases = self.parse_match_cases();
            let line = lhs.line;
            let prev = std::mem::replace(lhs, Spanned::new(Expr::Other(String::new()), line));
            *lhs = Spanned::new(Expr::Match { scrutinee: Box::new(prev), cases }, line);
            return true;
        }

        false
    }

    /// Returns `(op, left_bp, right_bp, skip_newlines_first, is_method_infix)`.
    fn peek_infix_op(&self) -> Option<(String, u8, u8, bool, bool)> {
        let (tok, skip_nl) = match self.peek()? {
            Token { kind: TokKind::Newline, .. } => {
                // Only allow continuation across a newline for unambiguous infix methods/operators
                let next = self.peek_non_nl()?;
                match &next.kind {
                    TokKind::Ident(s) if is_multiline_infix_method(s) => (next, true),
                    TokKind::Op(op) if matches!(op.as_str(), "++" | "+" | ":=" | "+=" | "++=") => (next, true),
                    _ => return None,
                }
            }
            tok => (tok, false),
        };

        match &tok.kind {
            TokKind::Op(op) => {
                // `=>` is handled separately as lambda/case arrow
                if op == "=>" {
                    return None;
                }
                let (l, r) = op_precedence(op);
                Some((op.clone(), l, r, skip_nl, false))
            }
            TokKind::Ident(s) if is_sbt_infix_word(s) => {
                let (l, r) = word_precedence(s);
                Some((s.clone(), l, r, skip_nl, is_method_style_infix(s)))
            }
            _ => None,
        }
    }

    fn parse_prefix(&mut self) -> Option<Spanned<Expr>> {
        let tok = self.peek()?.clone();
        let line = tok.line;
        match tok.kind {
            TokKind::Str(s) => {
                self.pos += 1;
                Some(Spanned::new(Expr::Str(s), line))
            }
            TokKind::InterpStr(parts) => {
                self.pos += 1;
                Some(Spanned::new(Expr::InterpStr(parts), line))
            }
            TokKind::Bool(b) => {
                self.pos += 1;
                Some(Spanned::new(Expr::Bool(b), line))
            }
            TokKind::Int(n) => {
                self.pos += 1;
                Some(Spanned::new(Expr::Int(n), line))
            }
            TokKind::Ident(ref s) if s == "if" => self.parse_if(line),
            TokKind::Ident(ref s) if s == "new" => {
                self.pos += 1;
                self.skip_newlines();
                self.parse_expr_bp(90)
            }
            TokKind::Ident(s) => {
                self.pos += 1;
                Some(Spanned::new(Expr::Ident(s), line))
            }
            TokKind::Op(ref op) if op == "-" || op == "!" => {
                let op = op.clone();
                self.pos += 1;
                let rhs = self.parse_expr_bp(85)?;
                if op == "-"
                    && let Expr::Int(n) = rhs.node
                {
                    return Some(Spanned::new(Expr::Int(-n), line));
                }
                Some(Spanned::new(
                    Expr::Infix {
                        lhs: Box::new(Spanned::new(Expr::Ident(String::new()), line)),
                        op,
                        rhs: Box::new(rhs),
                    },
                    line,
                ))
            }
            TokKind::LParen => self.parse_paren_or_tuple(line),
            TokKind::LBrace => self.parse_block(),
            _ => None,
        }
    }

    fn parse_if(&mut self, line: usize) -> Option<Spanned<Expr>> {
        self.pos += 1; // `if`
        self.skip_newlines();
        let cond = if matches!(self.peek_kind(), Some(TokKind::LParen)) {
            self.pos += 1;
            self.skip_newlines();
            let c = self.parse_expr().unwrap_or_else(|| Spanned::new(Expr::Other("cond".into()), line));
            self.skip_newlines();
            if matches!(self.peek_kind(), Some(TokKind::RParen)) {
                self.pos += 1;
            }
            c
        } else {
            // Scala 3 `if cond then ...`
            let c = self.parse_expr().unwrap_or_else(|| Spanned::new(Expr::Other("cond".into()), line));
            self.skip_newlines();
            self.eat_ident("then");
            c
        };
        self.skip_newlines();
        let then_branch = self.parse_expr().unwrap_or_else(|| Spanned::new(Expr::Other("then".into()), line));
        let else_branch = if self.is_ident("else")
            || (matches!(self.peek_kind(), Some(TokKind::Newline))
                && matches!(self.peek_non_nl().map(|t| &t.kind), Some(TokKind::Ident(s)) if s == "else"))
        {
            self.skip_newlines();
            self.pos += 1; // `else`
            self.skip_newlines();
            self.parse_expr().map(Box::new)
        } else {
            None
        };
        Some(Spanned::new(Expr::If { cond: Box::new(cond), then_branch: Box::new(then_branch), else_branch }, line))
    }

    fn parse_paren_or_tuple(&mut self, line: usize) -> Option<Spanned<Expr>> {
        self.pos += 1; // `(`
        self.skip_newlines();
        if matches!(self.peek_kind(), Some(TokKind::RParen)) {
            self.pos += 1;
            return Some(Spanned::new(Expr::Tuple(Vec::new()), line));
        }
        let mut items = Vec::new();
        while !matches!(self.peek_kind(), None | Some(TokKind::RParen)) {
            let before = self.pos;
            self.skip_newlines();
            if matches!(self.peek_kind(), None | Some(TokKind::RParen)) {
                break;
            }
            if let Some(e) = self.parse_arg_expr() {
                items.push(e);
            }
            self.skip_newlines();
            if matches!(self.peek_kind(), Some(TokKind::Comma)) {
                self.pos += 1;
                self.skip_newlines();
            } else {
                break;
            }
            if self.pos == before {
                self.pos += 1;
            }
        }
        if matches!(self.peek_kind(), Some(TokKind::RParen)) {
            self.pos += 1;
        }
        if items.len() == 1 {
            Some(items.into_iter().next().expect("one item"))
        } else {
            Some(Spanned::new(Expr::Tuple(items), line))
        }
    }

    fn parse_paren_args(&mut self) -> Vec<Spanned<Expr>> {
        self.pos += 1; // `(`
        let mut args = Vec::new();
        loop {
            self.skip_newlines();
            match self.peek_kind() {
                None => break,
                Some(TokKind::RParen) => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let before = self.pos;
            if let Some(arg) = self.parse_arg_expr() {
                args.push(arg);
            }
            self.skip_newlines();
            if matches!(self.peek_kind(), Some(TokKind::Comma)) {
                self.pos += 1;
            } else if matches!(self.peek_kind(), Some(TokKind::RParen)) {
                self.pos += 1;
                break;
            } else if self.pos == before {
                self.pos += 1;
            }
        }
        args
    }

    fn parse_arg_expr(&mut self) -> Option<Spanned<Expr>> {
        // Check for named argument `ident = expr`
        if let Some(Token { kind: TokKind::Ident(name), line }) = self.peek().cloned()
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokKind::Eq))
        {
            self.pos += 2;
            self.skip_newlines();
            let value = self.parse_expr()?;
            return Some(Spanned::new(Expr::NamedArg { name, value: Box::new(value) }, line));
        }
        let expr = self.parse_expr()?;
        // Skip Scala varargs `: _*` or Scala 3 `*`
        if matches!(self.peek_kind(), Some(TokKind::Colon))
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokKind::Ident(s)) if s == "_")
        {
            self.pos += 2;
            if matches!(self.peek_kind(), Some(TokKind::Op(op)) if op == "*") {
                self.pos += 1;
            }
        }
        Some(expr)
    }

    fn parse_block(&mut self) -> Option<Spanned<Expr>> {
        let line = self.current_line();
        self.pos += 1; // `{`
        let stmts = self.parse_stmts(true);
        if matches!(self.peek_kind(), Some(TokKind::RBrace)) {
            self.pos += 1;
        }
        Some(Spanned::new(Expr::Block(stmts), line))
    }

    fn parse_match_cases(&mut self) -> Vec<MatchCase> {
        let mut cases = Vec::new();
        if !matches!(self.peek_kind(), Some(TokKind::LBrace)) {
            return cases;
        }
        self.pos += 1; // `{`
        loop {
            self.skip_sep();
            match self.peek_kind() {
                None => break,
                Some(TokKind::RBrace) => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let case_line = self.current_line();
            if !self.eat_ident("case") {
                self.pos += 1;
                continue;
            }
            self.skip_newlines();
            // Parse pattern up to `if` or `=>`
            let pattern = self.parse_expr_bp(2).unwrap_or_else(|| Spanned::new(Expr::Ident("_".into()), case_line));
            self.skip_newlines();
            let guard = if self.eat_ident("if") {
                self.skip_newlines();
                self.parse_expr_bp(2)
            } else {
                None
            };
            self.skip_newlines();
            // Expect `=>`
            if matches!(self.peek_kind(), Some(TokKind::Op(op)) if op == "=>") {
                self.pos += 1;
            } else {
                self.skip_to_stmt_end();
                continue;
            }
            self.skip_newlines();
            // Parse body statements until next `case` or `}`
            let mut body_stmts = Vec::new();
            loop {
                self.skip_sep();
                if matches!(self.peek_kind(), None | Some(TokKind::RBrace)) || self.is_ident("case") {
                    break;
                }
                let before = self.pos;
                if let Some(s) = self.parse_stmt() {
                    body_stmts.push(s);
                }
                if self.pos == before {
                    self.pos += 1;
                }
            }
            let body = if body_stmts.len() == 1
                && let Stmt::Expr(e) = body_stmts.pop().expect("one").node
            {
                e
            } else {
                Spanned::new(Expr::Block(body_stmts), case_line)
            };
            cases.push(MatchCase { pattern, guard, body, line: case_line });
        }
        cases
    }
}

/// Precedence table approximating Scala's operator precedence for sbt DSL expressions.
fn op_precedence(op: &str) -> (u8, u8) {
    match op {
        // Assignment-like sbt operators (lowest, right-associative feel)
        ":=" | "+=" | "++=" | "~=" | "-=" | "--=" | "<<=" => (10, 9),
        // Logical
        "||" => (20, 21),
        "&&" => (25, 26),
        // Comparisons
        "==" | "!=" | "<" | "<=" | ">" | ">=" => (35, 36),
        // Tuple arrow `a -> b`
        "->" => (40, 41),
        // List / Seq concat (`::` is right-associative in Scala)
        "::" | "+:" | ":+" => (46, 45),
        "++" | "+" | "-" | "--" => (50, 51),
        // Dependency `%`, `%%`, `%%%`, and sbt `/` scope operator
        "%" | "%%" | "%%%" => (60, 61),
        "/" | "*" => (65, 66),
        // Default
        _ => (45, 46),
    }
}

fn is_sbt_infix_word(s: &str) -> bool {
    matches!(
        s,
        "in" | "at"
            | "cross"
            | "exclude"
            | "excludeAll"
            | "classifier"
            | "intransitive"
            | "withSources"
            | "withJavadoc"
            | "settings"
            | "dependsOn"
            | "aggregate"
            | "enablePlugins"
            | "disablePlugins"
            | "crossType"
            | "jvmSettings"
            | "jsSettings"
            | "nativeSettings"
            | "configure"
            | "platformsSettings"
    )
}

fn is_multiline_infix_method(s: &str) -> bool {
    matches!(
        s,
        "settings"
            | "dependsOn"
            | "aggregate"
            | "enablePlugins"
            | "disablePlugins"
            | "crossType"
            | "jvmSettings"
            | "jsSettings"
            | "nativeSettings"
            | "configure"
            | "exclude"
            | "excludeAll"
            | "classifier"
            | "cross"
            | "intransitive"
    )
}

fn is_method_style_infix(s: &str) -> bool {
    !matches!(s, "in" | "at")
}

fn word_precedence(s: &str) -> (u8, u8) {
    match s {
        // `project in file(".")` or `scalaVersion in ThisBuild := ...`
        "in" => (64, 65),
        // `"My Repo" at "https://..."`
        "at" => (55, 56),
        // ModuleID modifiers bind looser than `%` so `"org" %% "name" % "1.0" exclude("a", "b")` attaches to the whole ModuleID!
        "cross" | "exclude" | "excludeAll" | "classifier" | "intransitive" | "withSources" | "withJavadoc" => (56, 57),
        // Project builders
        _ => (54, 55),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_sbt_settings_and_deps() {
        let src = r#"
ThisBuild / scalaVersion := "3.3.4"
ThisBuild / organization := "com.acme"

lazy val core = (project in file("modules/core"))
  .settings(
    name := "core",
    libraryDependencies ++= Seq(
      "org.typelevel" %% "cats-core" % "2.12.0",
      "org.scalameta" %% "munit" % "1.0.0" % Test,
    ),
  )
"#;
        let stmts = parse_file(src);
        assert_eq!(stmts.len(), 3, "{stmts:#?}");
        assert!(matches!(&stmts[0].node, Stmt::Expr(e) if matches!(&e.node, Expr::Infix { op, .. } if op == ":=")));
        assert!(matches!(&stmts[2].node, Stmt::ValDef { is_lazy: true, name, .. } if name == "core"));
    }

    #[test]
    fn parses_interpolated_strings_and_nested_comments() {
        let src = r#"
/* outer /* nested */ comment */
val v = "2.12.0"
val dep = "org.typelevel" %% "cats-core" % s"$v" // trailing comment
"#;
        let stmts = parse_file(src);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0].line, 3);
        assert_eq!(stmts[1].line, 4);
    }

    #[test]
    fn parses_partial_version_match_and_module_id_modifiers() {
        let src = r#"
scalacOptions ++= (CrossVersion.partialVersion(scalaVersion.value) match {
  case Some((2, 13)) => Seq("-Xsource:3")
  case Some((3, _))  => Seq("-Wunused:all")
  case _ => Nil
})

libraryDependencies += ("org.apache.spark" %% "spark-sql" % "3.5.1" % Provided)
  .exclude("org.slf4j", "slf4j-log4j12")
  .classifier("jdk15")

addCompilerPlugin("org.typelevel" % "kind-projector" % "0.13.3" cross CrossVersion.full)
"#;
        let stmts = parse_file(src);
        assert_eq!(stmts.len(), 3, "{stmts:#?}");
    }

    #[test]
    fn raw_strings_preserve_backslashes_while_ordinary_strings_decode_escapes() {
        let src = r#"
val rawSingle = raw"a\nb\tc\\d\"e"
val rawTriple = raw"""x\ny\\z"""
val rawInterp = raw"dir\name\$v"
val rawInterpVar = raw"dir\name/$v"
val plain = "a\nb\tc\\d\"e"
val sInterp = s"a\nb/$v"
val plainTriple = """a\nb\tc\\d\"e"""
val sTriple = s"""a\nb\tc\\d\"e\'f"""
val fTriple = f"""a\nb/$v"""
val sTripleTrailingSlash = s"""foo\"""
"#;
        let stmts = parse_file(src);
        assert_eq!(stmts.len(), 10, "{stmts:#?}");

        let val_expr = |idx: usize| match &stmts[idx].node {
            Stmt::ValDef { value, .. } => &value.node,
            other => panic!("expected ValDef at {idx}, got {other:#?}"),
        };

        assert_eq!(val_expr(0), &Expr::Str(r#"a\nb\tc\\d\"e"#.to_string()));
        assert_eq!(val_expr(1), &Expr::Str(r#"x\ny\\z"#.to_string()));
        assert_eq!(
            val_expr(2),
            &Expr::InterpStr(vec![StrPart::Literal(r#"dir\name\"#.to_string()), StrPart::Var("v".to_string())])
        );
        assert_eq!(
            val_expr(3),
            &Expr::InterpStr(vec![StrPart::Literal(r#"dir\name/"#.to_string()), StrPart::Var("v".to_string())])
        );
        assert_eq!(val_expr(4), &Expr::Str("a\nb\tc\\d\"e".to_string()));
        assert_eq!(
            val_expr(5),
            &Expr::InterpStr(vec![StrPart::Literal("a\nb/".to_string()), StrPart::Var("v".to_string())])
        );
        // Plain triple-quoted preserves backslashes verbatim.
        assert_eq!(val_expr(6), &Expr::Str(r#"a\nb\tc\\d\"e"#.to_string()));
        // Triple-quoted `s"""..."""` and `f"""..."""` decode standard Scala escapes.
        assert_eq!(val_expr(7), &Expr::Str("a\nb\tc\\d\"e'f".to_string()));
        assert_eq!(
            val_expr(8),
            &Expr::InterpStr(vec![StrPart::Literal("a\nb/".to_string()), StrPart::Var("v".to_string())])
        );
        // Trailing backslash before closing `"""` does not consume the delimiter.
        assert_eq!(val_expr(9), &Expr::Str(r"foo\".to_string()));
    }
}
