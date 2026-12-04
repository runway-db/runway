//! Compiling SQL scripts into package steps.
//!
//! Scripts are split into statements with `sqlparser`'s tokenizer. Statement
//! text is cut out of the source by token position, never rebuilt from
//! tokens, so what runs is exactly what the author wrote.
//!
//! psql-style directives on lines of their own, between statements:
//! - `\i path` / `\include path`: inline a file, relative to the project root;
//! - `\ir path` / `\include_relative path`: inline a file, relative to the
//!   current file;
//! - `\set name value`: set a variable for the rest of the script;
//! - `\copy table (columns) from 'file.csv' with (format csv, …)`: bulk-load
//!   a CSV file from the change's directory, at run time (a copy step). The
//!   file is shipped in the package and covered by the change's hash.
//!
//! Variables are interpolated outside strings, psql-style:
//! - `:'name'` (a string literal) and `:"name"` (an identifier) are filled in
//!   when packaging if the script set `name` with `\set`; otherwise they
//!   become run-time variables, quoted by the client for its engine;
//! - `:name` (raw text) is filled in when packaging, from `\set` or `[vars]`
//!   in `runway.toml`, and left alone if `name` isn't set (as psql does).
//!
//! `-- runway:no-split` on a line of its own ships the script as a single
//! step (directives and variables still apply).

use crate::DatabaseEngine;
use crate::package::format::{CopyStep, Quote, Source, Sql, SqlPart, Step};
use sqlparser::dialect::{Dialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use wherror::Error;

/// A compile error, with where it happened.
#[derive(Debug, Error)]
#[error("{file}:{line}: {kind}")]
pub struct CompileError {
    pub file: String,
    pub line: u32,
    pub kind: CompileErrorKind,
}

#[derive(Debug, Error)]
pub enum CompileErrorKind {
    #[error("can't read {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Tokenize(String),
    #[error("unsupported directive `\\{command}`{hint}")]
    UnsupportedDirective { command: String, hint: String },
    #[error("invalid directive: {0}")]
    InvalidDirective(String),
    #[error("directives must come between statements; this one is inside a statement")]
    DirectiveInsideStatement,
    #[error("{0:?} includes itself")]
    IncludeCycle(PathBuf),
    #[error(
        "a block (BEGIN … END) is never closed; if the splitter is wrong about this script, \
         put `-- runway:no-split` on a line of its own"
    )]
    UnterminatedBlock,
}

/// Compiles the scripts of one project for one engine.
pub struct Compiler<'a> {
    engine: DatabaseEngine,
    project_root: &'a Path,
    /// `[vars]` from runway.toml: defaults, used here only for raw `:name`.
    defaults: BTreeMap<String, String>,
    /// Set with `\set` in the script being compiled.
    set: BTreeMap<String, String>,
    stack: Vec<PathBuf>,
    /// The directory of the first script compiled: `\copy` paths are
    /// relative to it.
    change_dir: Option<PathBuf>,
    /// Data files read by `\copy`, by their path in the change directory.
    data: BTreeMap<String, Vec<u8>>,
}

impl<'a> Compiler<'a> {
    pub fn new(
        engine: DatabaseEngine,
        project_root: &'a Path,
        defaults: BTreeMap<String, String>,
    ) -> Self {
        Self {
            engine,
            project_root,
            defaults,
            set: BTreeMap::new(),
            stack: Vec::new(),
            change_dir: None,
            data: BTreeMap::new(),
        }
    }

    /// The data files `\copy` steps read so far, by path in the change
    /// directory.
    pub fn take_data(&mut self) -> BTreeMap<String, Vec<u8>> {
        std::mem::take(&mut self.data)
    }

    /// Compile a script file. `label` is how the file appears in step sources.
    pub fn compile_file(&mut self, path: &Path, label: &str) -> Result<Vec<Step>, CompileError> {
        let text = read_normalized(path).map_err(|source| CompileError {
            file: label.to_string(),
            line: 0,
            kind: CompileErrorKind::Read {
                path: path.to_path_buf(),
                source,
            },
        })?;
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.stack.contains(&key) {
            return Err(CompileError {
                file: label.to_string(),
                line: 0,
                kind: CompileErrorKind::IncludeCycle(path.to_path_buf()),
            });
        }
        self.stack.push(key);
        let dir = path.parent().unwrap_or(self.project_root).to_path_buf();
        if self.change_dir.is_none() {
            self.change_dir = Some(dir.clone());
        }
        let result = self.compile_text(&text, label, &dir);
        self.stack.pop();
        result
    }

    /// Compile script text. `dir` is where `\ir` paths are relative to.
    pub fn compile_text(
        &mut self,
        text: &str,
        label: &str,
        dir: &Path,
    ) -> Result<Vec<Step>, CompileError> {
        let no_split = text.lines().any(|l| l.trim() == "-- runway:no-split");
        let mut steps = Vec::new();
        let mut pos = 0usize;
        let mut line_offset = 0u32;

        'segments: loop {
            let rest = &text[pos..];
            for cut in directive_lines(rest) {
                let prefix = &rest[..cut];
                let Ok(tokens) = self.tokenize(prefix) else {
                    // The `\` line is inside a string or comment; try the next.
                    continue;
                };
                let directive_line = line_offset + count_lines(prefix) + 1;
                let ended_inside =
                    self.split(prefix, &tokens, label, line_offset, no_split, &mut steps)?;
                if ended_inside && !no_split {
                    return Err(CompileError {
                        file: label.to_string(),
                        line: directive_line,
                        kind: CompileErrorKind::DirectiveInsideStatement,
                    });
                }
                let eol = rest[cut..].find('\n').map_or(rest.len(), |i| cut + i);
                let directive = rest[cut..eol].trim();
                self.directive(directive, label, directive_line, dir, &mut steps)?;

                pos += (eol + 1).min(rest.len());
                line_offset = directive_line;
                continue 'segments;
            }

            let tokens = self
                .tokenize(rest)
                .map_err(|(location, message)| CompileError {
                    file: label.to_string(),
                    line: line_offset + location.line as u32,
                    kind: CompileErrorKind::Tokenize(message),
                })?;
            let ended_inside =
                self.split(rest, &tokens, label, line_offset, no_split, &mut steps)?;
            debug_assert!(!ended_inside || no_split || steps.last().is_some());
            return Ok(steps);
        }
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        match self.engine {
            DatabaseEngine::Postgres => Box::new(PostgreSqlDialect {}),
            DatabaseEngine::Sqlite => Box::new(SQLiteDialect {}),
            DatabaseEngine::MySQL => Box::new(MySqlDialect {}),
            DatabaseEngine::MSSQL => Box::new(MsSqlDialect {}),
        }
    }

    fn tokenize(&self, text: &str) -> Result<Vec<TokenWithSpan>, (Location, String)> {
        let dialect = self.dialect();
        Tokenizer::new(&*dialect, text)
            .with_unescape(false)
            .tokenize_with_location()
            .map_err(|e| (e.location, e.message))
    }

    /// Split one segment (text between directives) into steps. Returns
    /// whether the segment ended inside an unfinished statement, which is
    /// emitted as a step anyway.
    fn split(
        &self,
        text: &str,
        tokens: &[TokenWithSpan],
        label: &str,
        line_offset: u32,
        no_split: bool,
        steps: &mut Vec<Step>,
    ) -> Result<bool, CompileError> {
        let offsets = Offsets::new(text);
        let significant: Vec<usize> = (0..tokens.len())
            .filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_)))
            .collect();

        let mut current: Option<Statement> = None;
        let mut skip_next = false;

        for (k, &i) in significant.iter().enumerate() {
            if skip_next {
                skip_next = false;
                continue;
            }
            let tok = &tokens[i];
            let next = significant.get(k + 1).map(|&j| &tokens[j]);

            if !no_split && self.is_boundary(tokens, i, current.as_ref()) {
                if let Some(stmt) = current.take() {
                    steps.push(stmt.finish(text, label));
                }
                continue;
            }

            let stmt = current.get_or_insert_with(|| Statement {
                start: offsets.at(tok.span.start),
                end: 0,
                line: line_offset + tok.span.start.line as u32,
                words: 0,
                first_word: None,
                routine: false,
                depth: 0,
                prev_end: false,
                replacements: Vec::new(),
            });
            stmt.end = offsets.at(tok.span.end);

            if let Token::Word(w) = &tok.token
                && w.quote_style.is_none()
            {
                let kw = w.value.to_ascii_uppercase();
                self.track_depth(stmt, &kw, next);
            } else {
                stmt.prev_end = false;
            }

            // Variable interpolation: `:` directly followed by a name.
            if matches!(tok.token, Token::Colon)
                && let Some(next) = next
                && next.span.start == tok.span.end
                && let Some(value) = self.interpolate(&next.token)
            {
                let end = offsets.at(next.span.end);
                stmt.replacements
                    .push((offsets.at(tok.span.start), end, value));
                stmt.end = end;
                skip_next = true;
            }
        }

        if let Some(stmt) = current {
            if stmt.depth > 0 && !no_split {
                return Err(CompileError {
                    file: label.to_string(),
                    line: stmt.line,
                    kind: CompileErrorKind::UnterminatedBlock,
                });
            }
            steps.push(stmt.finish(text, label));
            return Ok(true);
        }
        Ok(false)
    }

    fn is_boundary(&self, tokens: &[TokenWithSpan], i: usize, current: Option<&Statement>) -> bool {
        match self.engine {
            DatabaseEngine::MSSQL => match &tokens[i].token {
                Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("GO") => {
                    alone_on_line(tokens, i)
                }
                _ => false,
            },
            _ => {
                matches!(tokens[i].token, Token::SemiColon) && current.is_none_or(|s| s.depth == 0)
            }
        }
    }

    /// Track BEGIN … END blocks that may contain semicolons.
    fn track_depth(&self, stmt: &mut Statement, kw: &str, next: Option<&TokenWithSpan>) {
        stmt.words += 1;
        let first = stmt.words == 1;
        if first {
            stmt.first_word = Some(kw.to_string());
        }
        let prev_end = std::mem::replace(&mut stmt.prev_end, kw == "END");
        if self.engine == DatabaseEngine::MSSQL {
            return;
        }
        let is_create = stmt.first_word.as_deref() == Some("CREATE");
        if stmt.depth == 0 && is_create {
            let routine_words: &[&str] = match self.engine {
                DatabaseEngine::Sqlite => &["TRIGGER"],
                DatabaseEngine::MySQL => &["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"],
                _ => &[],
            };
            if routine_words.contains(&kw) {
                stmt.routine = true;
            }
        }
        let next_word = next.and_then(|t| match &t.token {
            Token::Word(w) => Some(w.value.to_ascii_uppercase()),
            _ => None,
        });

        match kw {
            "BEGIN" if !first => {
                let opens = match self.engine {
                    DatabaseEngine::Postgres => next_word.as_deref() == Some("ATOMIC"),
                    _ => stmt.routine,
                };
                if opens {
                    stmt.depth += 1;
                }
            }
            "CASE" if stmt.depth > 0 && !prev_end => stmt.depth += 1,
            "END" if stmt.depth > 0 => stmt.depth -= 1,
            "IF" | "LOOP" | "REPEAT" | "WHILE"
                if self.engine == DatabaseEngine::MySQL && stmt.depth > 0 && !prev_end =>
            {
                let is_function_or_exists = kw == "IF"
                    && (matches!(next.map(|t| &t.token), Some(Token::LParen))
                        || matches!(next_word.as_deref(), Some("EXISTS" | "NOT")));
                if !is_function_or_exists {
                    stmt.depth += 1;
                }
            }
            _ => {}
        }
    }

    /// The replacement for `:<token>`, if it's a variable reference.
    fn interpolate(&self, token: &Token) -> Option<SqlPart> {
        let (name, quote) = match token {
            Token::SingleQuotedString(name) => (name, Some(Quote::Literal)),
            Token::DoubleQuotedString(name) => (name, Some(Quote::Identifier)),
            Token::Word(w) if w.quote_style == Some('"') => (&w.value, Some(Quote::Identifier)),
            Token::Word(w) if w.quote_style.is_none() => (&w.value, None),
            _ => return None,
        };
        match quote {
            Some(quote) => Some(match self.set.get(name) {
                Some(value) => SqlPart::Text(quote.apply(&self.engine, value)),
                None => SqlPart::Var {
                    var: name.clone(),
                    quote,
                },
            }),
            None => self
                .set
                .get(name)
                .or_else(|| self.defaults.get(name))
                .map(|value| SqlPart::Text(value.clone())),
        }
    }

    fn directive(
        &mut self,
        line_text: &str,
        label: &str,
        line: u32,
        dir: &Path,
        steps: &mut Vec<Step>,
    ) -> Result<(), CompileError> {
        let err = |kind| CompileError {
            file: label.to_string(),
            line,
            kind,
        };
        let body = &line_text[1..];
        let (command, args) = body
            .split_once(char::is_whitespace)
            .map_or((body, ""), |(c, a)| (c, a.trim()));
        if command == "copy" {
            let copy = parse_copy(args).map_err(|m| err(CompileErrorKind::InvalidDirective(m)))?;
            let change_dir = self.change_dir.clone().unwrap_or_else(|| dir.to_path_buf());
            let file =
                data_path(&copy.file).map_err(|m| err(CompileErrorKind::InvalidDirective(m)))?;
            let path = change_dir.join(&file);
            let bytes = std::fs::read(&path).map_err(|source| {
                err(CompileErrorKind::Read {
                    path: path.clone(),
                    source,
                })
            })?;
            self.data.insert(file.clone(), bytes);
            steps.push(Step {
                sql: None,
                copy: Some(CopyStep { file, ..copy }),
                source: Source {
                    file: label.to_string(),
                    line,
                },
            });
            return Ok(());
        }
        let args = parse_args(args).map_err(|m| err(CompileErrorKind::InvalidDirective(m)))?;

        match command {
            "i" | "include" | "ir" | "include_relative" => {
                let [path] = args.as_slice() else {
                    return Err(err(CompileErrorKind::InvalidDirective(format!(
                        "`\\{command}` takes one path"
                    ))));
                };
                let base = if command.starts_with("ir") || command == "include_relative" {
                    dir
                } else {
                    self.project_root
                };
                let path = base.join(path);
                let included_label = path
                    .strip_prefix(self.project_root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let included = self.compile_file(&path, &included_label).map_err(|mut e| {
                    if e.line == 0 {
                        // The included file itself couldn't be read: point at the directive.
                        e.file = label.to_string();
                        e.line = line;
                    }
                    e
                })?;
                steps.extend(included);
                Ok(())
            }
            "set" => {
                let Some((name, value)) = args.split_first() else {
                    return Err(err(CompileErrorKind::InvalidDirective(
                        "`\\set` needs a variable name".to_string(),
                    )));
                };
                let valid = name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid {
                    return Err(err(CompileErrorKind::InvalidDirective(format!(
                        "invalid variable name `{name}`"
                    ))));
                }
                self.set.insert(name.clone(), value.concat());
                Ok(())
            }
            _ => Err(err(CompileErrorKind::UnsupportedDirective {
                command: command.to_string(),
                hint: "; only \\i, \\ir, \\set and \\copy are supported".to_string(),
            })),
        }
    }
}

struct Statement {
    start: usize,
    end: usize,
    line: u32,
    words: usize,
    first_word: Option<String>,
    /// A CREATE TRIGGER (SQLite) or routine (MySQL) whose body is a block.
    routine: bool,
    depth: u32,
    prev_end: bool,
    replacements: Vec<(usize, usize, SqlPart)>,
}

impl Statement {
    fn finish(self, text: &str, label: &str) -> Step {
        let mut parts: Vec<SqlPart> = Vec::new();
        let mut push = |part: SqlPart| match (parts.last_mut(), part) {
            (_, SqlPart::Text(t)) if t.is_empty() => {}
            (Some(SqlPart::Text(prev)), SqlPart::Text(t)) => prev.push_str(&t),
            (_, part) => parts.push(part),
        };
        let mut at = self.start;
        for (start, end, part) in self.replacements {
            push(SqlPart::Text(text[at..start].to_string()));
            push(part);
            at = end;
        }
        push(SqlPart::Text(text[at..self.end].to_string()));
        Step::sql(
            Sql::from_parts(parts),
            Source {
                file: label.to_string(),
                line: self.line,
            },
        )
    }
}

/// Converts tokenizer locations (1-based line and character column) to byte
/// offsets.
struct Offsets<'t> {
    text: &'t str,
    line_starts: Vec<usize>,
}

impl<'t> Offsets<'t> {
    fn new(text: &'t str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Self { text, line_starts }
    }

    fn at(&self, loc: Location) -> usize {
        let Some(&start) = self.line_starts.get(loc.line.saturating_sub(1) as usize) else {
            return self.text.len();
        };
        let line = &self.text[start..];
        let column = loc.column.saturating_sub(1) as usize;
        start
            + line
                .char_indices()
                .nth(column)
                .map_or(line.len(), |(i, _)| i)
    }
}

fn read_normalized(path: &Path) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(path)?.replace("\r\n", "\n"))
}

fn count_lines(text: &str) -> u32 {
    text.matches('\n').count() as u32
}

/// Byte offsets of lines starting (after indentation) with `\`.
fn directive_lines(text: &str) -> impl Iterator<Item = usize> + '_ {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .filter(|&start| {
            text[start..]
                .trim_start_matches([' ', '\t'])
                .starts_with('\\')
        })
}

/// Whether token `i` is the only thing on its line (spaces aside).
fn alone_on_line(tokens: &[TokenWithSpan], i: usize) -> bool {
    let is_space = |t: &Token| matches!(t, Token::Whitespace(Whitespace::Space | Whitespace::Tab));
    let before = tokens[..i].iter().rev().find(|t| !is_space(&t.token));
    let after = tokens[i + 1..].iter().find(|t| !is_space(&t.token));
    let newline_or_edge = |t: Option<&TokenWithSpan>| {
        t.is_none_or(|t| matches!(t.token, Token::Whitespace(Whitespace::Newline)))
    };
    newline_or_edge(before) && newline_or_edge(after)
}

/// psql-style arguments: words separated by spaces, `'quoted'` with `''`
/// for a quote.
/// A `\copy` file's path inside the change directory, with `/` separators.
fn data_path(file: &str) -> Result<String, String> {
    let path = Path::new(file);
    let parts: Vec<String> = path
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .map(|c| match c {
            std::path::Component::Normal(p) => Ok(p.to_string_lossy().into_owned()),
            _ => Err(format!(
                "`\\copy` reads files inside the change's directory; `{file}` isn't a relative path there"
            )),
        })
        .collect::<Result<_, _>>()?;
    let joined = parts.join("/");
    if matches!(
        joined.as_str(),
        "" | "change.json" | "deploy.json" | "revert.json" | "verify.json"
    ) {
        return Err(format!(
            "`{file}` can't be a data file name; put data files under `data/`"
        ));
    }
    Ok(joined)
}

#[derive(Debug, PartialEq)]
enum CopyToken {
    Word(String),
    Str(String),
    Open,
    Close,
    Comma,
}

fn copy_tokens(text: &str) -> Result<Vec<CopyToken>, String> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            }
            '(' | ')' | ',' => {
                chars.next();
                tokens.push(match c {
                    '(' => CopyToken::Open,
                    ')' => CopyToken::Close,
                    _ => CopyToken::Comma,
                });
            }
            '\'' => {
                chars.next();
                let mut value = String::new();
                loop {
                    match chars.next() {
                        Some('\'') if chars.peek() == Some(&'\'') => {
                            chars.next();
                            value.push('\'');
                        }
                        Some('\'') => break,
                        Some(ch) => value.push(ch),
                        None => return Err("unterminated quoted string".to_string()),
                    }
                }
                tokens.push(CopyToken::Str(value));
            }
            _ => {
                // A word, verbatim: may hold "quoted" parts and dots.
                let mut word = String::new();
                let mut in_quotes = false;
                while let Some(&ch) = chars.peek() {
                    if !in_quotes && (ch.is_whitespace() || "(),'".contains(ch)) {
                        break;
                    }
                    if ch == '"' {
                        in_quotes = !in_quotes;
                    }
                    word.push(ch);
                    chars.next();
                }
                if in_quotes {
                    return Err("unterminated quoted identifier".to_string());
                }
                tokens.push(CopyToken::Word(word));
            }
        }
    }
    Ok(tokens)
}

const COPY_USAGE: &str = "expected `\\copy table (columns) from 'file.csv' with (format csv[, header true][, delimiter ','][, quote '\"'][, null ''])`";

/// Parse the arguments of a `\copy` line: psql's syntax, restricted to what
/// every engine can load (CSV from a file, with a column list).
fn parse_copy(text: &str) -> Result<CopyStep, String> {
    use CopyToken::*;
    let mut tokens = copy_tokens(text)?.into_iter().peekable();
    let usage = |what: &str| format!("{what}; {COPY_USAGE}");

    let Some(Word(table)) = tokens.next() else {
        return Err(usage("missing table name"));
    };
    if tokens.next() != Some(Open) {
        return Err(usage(
            "a column list is required, so the file's column order is explicit",
        ));
    }
    let mut columns = Vec::new();
    loop {
        match tokens.next() {
            Some(Word(column)) => columns.push(column),
            _ => return Err(usage("invalid column list")),
        }
        match tokens.next() {
            Some(Comma) => {}
            Some(Close) => break,
            _ => return Err(usage("invalid column list")),
        }
    }
    match tokens.next() {
        Some(Word(w)) if w.eq_ignore_ascii_case("from") => {}
        Some(Word(w)) if w.eq_ignore_ascii_case("to") => {
            return Err("only `\\copy … from` is supported".to_string());
        }
        _ => return Err(usage("expected `from`")),
    }
    let file = match tokens.next() {
        Some(Str(file)) => file,
        Some(Word(w))
            if ["stdin", "stdout", "pstdin", "pstdout"]
                .contains(&w.to_ascii_lowercase().as_str())
                || w.eq_ignore_ascii_case("program") =>
        {
            return Err("`\\copy` must read from a file in the change's directory".to_string());
        }
        Some(Word(file)) => file,
        _ => return Err(usage("expected a file name")),
    };

    if matches!(tokens.peek(), Some(Word(w)) if w.eq_ignore_ascii_case("with")) {
        tokens.next();
    }
    let mut step = CopyStep {
        table,
        columns,
        file,
        format: String::new(),
        header: false,
        delimiter: ",".to_string(),
        quote: "\"".to_string(),
        null: String::new(),
    };
    if tokens.peek().is_some() {
        if tokens.next() != Some(Open) {
            return Err(usage("options go in parentheses"));
        }
        loop {
            let Some(Word(name)) = tokens.next() else {
                return Err(usage("expected an option name"));
            };
            let name = name.to_ascii_lowercase();
            let value = match tokens.peek() {
                Some(Word(_)) | Some(Str(_)) => match tokens.next() {
                    Some(Word(v)) | Some(Str(v)) => Some(v),
                    _ => unreachable!(),
                },
                _ => None,
            };
            let single = |v: Option<String>| -> Result<String, String> {
                match v {
                    Some(v) if v.chars().count() == 1 => Ok(v),
                    _ => Err(format!("`{name}` takes a single character in quotes")),
                }
            };
            match name.as_str() {
                "format" => step.format = value.unwrap_or_default().to_ascii_lowercase(),
                "header" => {
                    step.header = match value.as_deref().map(str::to_ascii_lowercase).as_deref() {
                        None | Some("true" | "on" | "1") => true,
                        Some("false" | "off" | "0") => false,
                        Some(other) => return Err(format!("unsupported `header {other}`")),
                    }
                }
                "delimiter" => step.delimiter = single(value)?,
                "quote" => step.quote = single(value)?,
                "null" => step.null = value.ok_or_else(|| "`null` needs a value".to_string())?,
                "encoding" => {
                    let v = value
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .replace(['-', '_'], "");
                    if v != "utf8" {
                        return Err("data files must be UTF-8".to_string());
                    }
                }
                other => return Err(format!("unsupported `\\copy` option `{other}`")),
            }
            match tokens.next() {
                Some(Comma) => {}
                Some(Close) => break,
                _ => return Err(usage("invalid options")),
            }
        }
    }
    if let Some(extra) = tokens.next() {
        return Err(usage(&format!("unexpected {extra:?}")));
    }
    if step.format != "csv" {
        return Err(
            "`\\copy` needs `format csv`: Runway loads CSV files only (psql's default is text)"
                .to_string(),
        );
    }
    if step.delimiter == step.quote {
        return Err("`delimiter` and `quote` must differ".to_string());
    }
    Ok(step)
}

fn parse_args(text: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut arg = String::new();
        if c == '\'' {
            chars.next();
            loop {
                match chars.next() {
                    Some('\'') if chars.peek() == Some(&'\'') => {
                        chars.next();
                        arg.push('\'');
                    }
                    Some('\'') => break,
                    Some(ch) => arg.push(ch),
                    None => return Err("unterminated quoted argument".to_string()),
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                arg.push(ch);
                chars.next();
            }
        }
        args.push(arg);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(engine: DatabaseEngine, text: &str) -> Vec<String> {
        try_compile(engine, text, &[]).unwrap()
    }

    fn try_compile(
        engine: DatabaseEngine,
        text: &str,
        vars: &[(&str, &str)],
    ) -> Result<Vec<String>, CompileError> {
        let root = Path::new("/nonexistent");
        let vars = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut compiler = Compiler::new(engine, root, vars);
        Ok(compiler
            .compile_text(text, "deploy.sql", root)?
            .into_iter()
            .map(|s| match s.sql.unwrap() {
                Sql::Text(t) => t,
                parts => serde_json::to_string(&parts).unwrap(),
            })
            .collect())
    }

    use DatabaseEngine::*;

    #[test]
    fn splits_on_semicolons_and_keeps_source_text() {
        let steps = compile(
            Postgres,
            "-- header\nBEGIN;\nCREATE TABLE t (\n  a int -- note\n);\n\nINSERT INTO t VALUES (1); COMMIT",
        );
        assert_eq!(
            steps,
            [
                "BEGIN",
                "CREATE TABLE t (\n  a int -- note\n)",
                "INSERT INTO t VALUES (1)",
                "COMMIT"
            ]
        );
    }

    #[test]
    fn records_source_lines() {
        let root = Path::new("/");
        let mut c = Compiler::new(Postgres, root, BTreeMap::new());
        let steps = c
            .compile_text("\n\nSELECT 1;\n  SELECT\n2;", "x.sql", root)
            .unwrap();
        let lines: Vec<u32> = steps.iter().map(|s| s.source.line).collect();
        assert_eq!(lines, [3, 4]);
    }

    #[test]
    fn keeps_semicolons_in_strings_and_dollar_quotes() {
        let steps = compile(
            Postgres,
            "SELECT 'a;b';\nCREATE FUNCTION f() RETURNS int AS $body$\nBEGIN\n  RETURN 1;\nEND;\n$body$ LANGUAGE plpgsql;\nDO $$ BEGIN PERFORM 1; END $$;",
        );
        assert_eq!(steps.len(), 3);
        assert!(steps[1].ends_with("LANGUAGE plpgsql"));
    }

    #[test]
    fn postgres_begin_atomic_is_one_statement() {
        let steps = compile(
            Postgres,
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC\n  SELECT CASE WHEN true THEN 1 END;\n  SELECT 2;\nEND;\nSELECT 3;",
        );
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert!(steps[0].ends_with("END"));
    }

    #[test]
    fn column_named_begin_does_not_open_a_block() {
        let steps = compile(Postgres, "SELECT begin FROM t;\nSELECT 2;");
        assert_eq!(steps.len(), 2);
    }

    #[test]
    fn sqlite_trigger_body_is_one_statement() {
        let steps = compile(
            Sqlite,
            "CREATE TRIGGER t AFTER INSERT ON a BEGIN\n  UPDATE b SET n = CASE WHEN 1 THEN 2 END;\n  DELETE FROM c;\nEND;\nBEGIN;\nCOMMIT;",
        );
        assert_eq!(steps.len(), 3, "{steps:?}");
        assert_eq!(steps[1], "BEGIN");
    }

    #[test]
    fn mysql_procedure_body_is_one_statement() {
        let steps = compile(
            MySQL,
            "CREATE PROCEDURE p()\nBEGIN\n  DROP TABLE IF EXISTS x;\n  IF 1 THEN SELECT IF(1, 2, 3); END IF;\n  WHILE 0 DO SELECT 1; END WHILE;\nEND;\nSELECT 1;",
        );
        assert_eq!(steps.len(), 2, "{steps:?}");
    }

    #[test]
    fn mssql_splits_on_go_only() {
        let steps = compile(
            MSSQL,
            "CREATE TABLE t (a int);\nINSERT INTO t VALUES (1);\nGO\nCREATE PROCEDURE p AS\nBEGIN\n  SELECT 1;\nEND\n  go  \nSELECT 'GO'",
        );
        assert_eq!(steps.len(), 3, "{steps:?}");
        assert!(steps[0].ends_with("VALUES (1);"));
    }

    #[test]
    fn set_variables_are_filled_in_when_packaging() {
        let steps = try_compile(
            Postgres,
            "\\set owner 'it''s'\n\\set t users\nSELECT :'owner', :\"t\", :t, :schema, a::int, arr[1:n];",
            &[("schema", "app")],
        )
        .unwrap();
        assert_eq!(
            steps,
            [r#"SELECT 'it''s', "users", users, app, a::int, arr[1:n]"#]
        );
    }

    #[test]
    fn quoted_references_become_run_time_variables() {
        // Even with a default in [vars]: the value is chosen per database.
        let steps = try_compile(
            Postgres,
            "GRANT SELECT ON t TO :\"app_role\";\nSELECT :'label'",
            &[("app_role", "app")],
        )
        .unwrap();
        assert_eq!(
            steps,
            [
                r#"["GRANT SELECT ON t TO ",{"var":"app_role","quote":"identifier"}]"#,
                r#"["SELECT ",{"var":"label","quote":"literal"}]"#,
            ]
        );
    }

    #[test]
    fn quoting_follows_the_engine() {
        assert_eq!(Quote::Literal.apply(&MySQL, r"a\b'"), r"'a\\b'''");
        assert_eq!(Quote::Identifier.apply(&MySQL, "a`b"), "`a``b`");
        assert_eq!(Quote::Identifier.apply(&MSSQL, "a]b"), "[a]]b]");
        assert_eq!(Quote::Identifier.apply(&Postgres, r#"a"b"#), r#""a""b""#);
        assert_eq!(Quote::Literal.apply(&Sqlite, "it's"), "'it''s'");
    }

    #[test]
    fn backslash_lines_inside_strings_are_not_directives() {
        let steps = compile(
            Postgres,
            "SELECT 'x\n\\i nope.sql\n';\nSELECT $$\n\\set a b\n$$;",
        );
        assert_eq!(steps.len(), 2);
    }

    #[test]
    fn directive_inside_a_statement_is_an_error() {
        let err = try_compile(Postgres, "SELECT\n\\set a 1\n1;", &[]).unwrap_err();
        assert!(matches!(
            err.kind,
            CompileErrorKind::DirectiveInsideStatement
        ));
        assert_eq!(err.line, 2);
    }

    #[test]
    fn unknown_directives_are_rejected() {
        let err = try_compile(Postgres, "SELECT 1;\n\\gexec\n", &[]).unwrap_err();
        assert!(matches!(
            err.kind,
            CompileErrorKind::UnsupportedDirective { .. }
        ));
    }

    #[test]
    fn copy_directives_become_copy_steps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("data/c.csv"), "code,name\r\nde,Germany\r\n").unwrap();
        std::fs::write(
            dir.path().join("deploy.sql"),
            "BEGIN;\n\\copy \"Geo\".countries (code, \"Name\") FROM './data/c.csv' WITH (FORMAT csv, HEADER, NULL 'n''a', DELIMITER ',')\nCOMMIT;\n",
        )
        .unwrap();
        let mut compiler = Compiler::new(Postgres, dir.path(), BTreeMap::new());
        let steps = compiler
            .compile_file(&dir.path().join("deploy.sql"), "changes/c/deploy.sql")
            .unwrap();
        let copy = steps[1].copy.as_ref().unwrap();
        assert_eq!(copy.table, "\"Geo\".countries");
        assert_eq!(copy.columns, ["code", "\"Name\""]);
        assert_eq!(copy.file, "data/c.csv");
        assert!(copy.header);
        assert_eq!(copy.null, "n'a");
        assert_eq!(steps[1].source.line, 2);
        assert_eq!(steps.len(), 3);
        let data = compiler.take_data();
        assert_eq!(data["data/c.csv"], b"code,name\r\nde,Germany\r\n");
    }

    #[test]
    fn copy_directives_are_checked() {
        for (line, message) in [
            ("\\copy t from 'x.csv' with (format csv)", "column list"),
            ("\\copy t (a) to 'x.csv' with (format csv)", "only"),
            (
                "\\copy t (a) from stdin with (format csv)",
                "file in the change",
            ),
            ("\\copy t (a) from 'x.csv'", "format csv"),
            ("\\copy t (a) from 'x.csv' with (format text)", "format csv"),
            (
                "\\copy t (a) from '../x.csv' with (format csv)",
                "relative path",
            ),
            (
                "\\copy t (a) from '/x.csv' with (format csv)",
                "relative path",
            ),
            (
                "\\copy t (a) from 'x.csv' with (format csv, freeze)",
                "freeze",
            ),
            (
                "\\copy t (a) from 'x.csv' with (format csv, delimiter ';;')",
                "single",
            ),
            (
                "\\copy t (a) from 'missing.csv' with (format csv)",
                "missing.csv",
            ),
        ] {
            let err = try_compile(Postgres, line, &[]).unwrap_err().to_string();
            assert!(err.contains(message), "{line}: {err}");
        }
    }

    #[test]
    fn no_split_ships_one_step() {
        let steps = compile(Postgres, "-- runway:no-split\nSELECT 1;\nSELECT 2;\n");
        assert_eq!(steps, ["SELECT 1;\nSELECT 2;"]);
    }

    #[test]
    fn unterminated_block_is_an_error() {
        let err =
            try_compile(Postgres, "CREATE FUNCTION f() BEGIN ATOMIC SELECT 1;", &[]).unwrap_err();
        assert!(matches!(err.kind, CompileErrorKind::UnterminatedBlock));
    }

    #[test]
    fn tokenizer_errors_report_the_line() {
        let err = try_compile(Postgres, "SELECT 1;\n\nSELECT 'oops", &[]).unwrap_err();
        assert_eq!(err.line, 3);
    }

    #[test]
    fn includes_files_and_detects_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::create_dir_all(root.join("changes/a")).unwrap();
        std::fs::write(
            root.join("shared/fn.sql"),
            "\\set n 2\r\nSELECT 1;\r\n\\ir more.sql\n",
        )
        .unwrap();
        std::fs::write(root.join("shared/more.sql"), "SELECT :n;").unwrap();
        std::fs::write(
            root.join("changes/a/deploy.sql"),
            "\\i shared/fn.sql\nSELECT 3;",
        )
        .unwrap();

        let mut c = Compiler::new(Postgres, root, BTreeMap::new());
        let steps = c
            .compile_file(&root.join("changes/a/deploy.sql"), "deploy.sql")
            .unwrap();
        let sql: Vec<_> = steps
            .iter()
            .map(|s| match s.sql.clone().unwrap() {
                Sql::Text(t) => t,
                parts => panic!("unexpected parts: {parts:?}"),
            })
            .collect();
        assert_eq!(sql, ["SELECT 1", "SELECT 2", "SELECT 3"]);
        assert_eq!(steps[1].source.file, "shared/more.sql");

        std::fs::write(root.join("shared/more.sql"), "\\i shared/fn.sql").unwrap();
        let err = c
            .compile_file(&root.join("changes/a/deploy.sql"), "deploy.sql")
            .unwrap_err();
        assert!(
            matches!(err.kind, CompileErrorKind::IncludeCycle(_)),
            "{err}"
        );
    }
}
