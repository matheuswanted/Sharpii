use std::collections::{HashMap, HashSet};

use crate::test_target::SourcePosition;

/// An HTTP endpoint found by scanning C# text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `GET` `POST` `PUT` `DELETE` `PATCH` `HEAD` `OPTIONS`, or `ANY` for a `[Route]` without a
    /// verb attribute.
    pub verb: String,
    /// No leading slash. Class and method templates combined, `[controller]` and `[action]`
    /// replaced. Empty when `unresolved`.
    pub route_template: String,
    /// Class name without the `Controller` suffix. Empty for a minimal API.
    pub controller: String,
    /// Method name. For a minimal API the handler when it is a plain identifier, else empty.
    pub action: String,
    /// 1-based line of the method name, the jump target. For a minimal API the line of the
    /// `Map*` call.
    pub line: u32,
    /// The route argument was not a plain string literal (a constant, a concatenation).
    pub unresolved: bool,
}

/// Why an endpoint's route could not be fully determined from a single-file lexical scan, together
/// with exact 0-based UTF-16 `SourcePosition`s for targeted LSP resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnresolvedKind {
    NonLiteralExpr {
        expr_template: String,
        ident_positions: Vec<(String, SourcePosition)>,
    },
    InheritedClassRoute {
        class_name: String,
        base_type_name: String,
        base_type_pos: SourcePosition,
        method_template: String,
    },
    ExternalRouteGroup {
        helper_method_name: String,
        helper_method_pos: SourcePosition,
        local_template: String,
    },
}

/// Links an unresolved endpoint (by its index in `FileEndpointScan::endpoints`) to the LSP
/// resolution metadata needed to resolve it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedSite {
    pub endpoint_index: usize,
    pub kind: UnresolvedKind,
}

/// A call site invoking a user-defined route-group helper extension method (e.g.
/// `apiGroup.MapChatEndpoints()` or `app.MapGroup("/api/v1").MapChatEndpoints()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupHelperCall {
    pub method_name: String,
    /// 1-based line of the helper method call.
    pub line: u32,
    pub prefix: Option<String>,
    pub enclosing_helper: Option<(String, SourcePosition)>,
}

/// Full result of scanning a single C# source file for endpoints and cross-file resolution clues.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileEndpointScan {
    pub endpoints: Vec<Endpoint>,
    pub unresolved_sites: Vec<UnresolvedSite>,
    pub class_routes: Vec<(String, Vec<String>)>,
    pub group_calls: Vec<GroupHelperCall>,
}

/// Finds attribute-routed controller actions, and, best effort, minimal API `MapGet`-style calls.
///
/// This is a text scan, not a C# parser: comments, preprocessor lines and string contents are
/// ignored, intra-file constants are folded, and routes depending on external constants, base
/// classes, `partial` classes or external route groups are flagged `unresolved`. It returns what
/// it found and never panics.
pub fn extract_endpoints(source: &str) -> Vec<Endpoint> {
    let tokens = lex(source);
    let mut endpoints = extract_controller_endpoints(&tokens);
    endpoints.extend(extract_minimal_api_endpoints(&tokens));
    endpoints.sort_by_key(|endpoint| endpoint.line);
    endpoints
}

/// Like `extract_endpoints`, plus `unresolved_sites`, `class_routes` (for base / `partial` class
/// resolution), and `group_calls` (for external `RouteGroupBuilder` helper resolution).
pub fn extract_endpoints_detailed(source: &str) -> FileEndpointScan {
    let tokens = lex(source);
    let constants = collect_file_constants(&tokens);

    let (mut entries, class_routes) = extract_controller_endpoints_detailed(&tokens, &constants);
    let (minimal_entries, group_calls) =
        extract_minimal_api_endpoints_detailed(&tokens, &constants);
    entries.extend(minimal_entries);
    entries.sort_by_key(|(endpoint, _)| endpoint.line);

    let mut endpoints = Vec::with_capacity(entries.len());
    let mut unresolved_sites = Vec::new();
    for (endpoint, unresolved_kind) in entries {
        let endpoint_index = endpoints.len();
        endpoints.push(endpoint);
        if let Some(kind) = unresolved_kind {
            unresolved_sites.push(UnresolvedSite {
                endpoint_index,
                kind,
            });
        }
    }

    FileEndpointScan {
        endpoints,
        unresolved_sites,
        class_routes,
        group_calls,
    }
}

/// Joins a route prefix and suffix using ASP.NET Core rules, replacing `[controller]` and
/// `[action]` tokens and trimming leading/trailing `/`. A suffix starting with `/` or `~/`
/// overrides `prefix`.
pub fn combine_route_parts(prefix: &str, suffix: &str, controller: &str, action: &str) -> String {
    let class_template = (!prefix.is_empty()).then_some(prefix);
    combine_templates(class_template, suffix, controller, action)
}

/// Extracts a string constant value from Roslyn hover markdown, such as
/// `(constant) string Routes.Base = "api/v1/vendors"` or `const string Base = @"api/v1"`.
pub fn parse_constant_from_hover(hover_markdown: &str) -> Option<String> {
    let mut fenced_lines = Vec::new();
    let mut in_fence = false;
    let mut saw_fence = false;
    for line in hover_markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            saw_fence = true;
            continue;
        }
        if in_fence {
            fenced_lines.push(trimmed);
        }
    }

    let candidate_lines: Vec<&str> = if saw_fence {
        fenced_lines
    } else {
        hover_markdown.lines().map(str::trim).collect()
    };

    for line in candidate_lines {
        let stripped = line.trim_matches('`').trim();
        if let Some(value) = parse_constant_assignment_line(stripped) {
            return Some(value);
        }
    }
    None
}

fn parse_constant_assignment_line(line: &str) -> Option<String> {
    let equals_index = find_assignment_equals(line)?;
    let lhs = line.get(..equals_index)?.trim();
    let rhs = line.get(equals_index + 1..)?.trim();
    let lhs_lower = lhs.to_ascii_lowercase();
    if !lhs_lower.contains("string") && !lhs_lower.contains("const") {
        return None;
    }
    let tokens = lex(rhs);
    match tokens.as_slice() {
        [
            Token {
                kind:
                    TokenKind::Str {
                        value,
                        has_holes: false,
                        ..
                    },
                ..
            },
        ]
        | [
            Token {
                kind:
                    TokenKind::Str {
                        value,
                        has_holes: false,
                        ..
                    },
                ..
            },
            Token {
                kind: TokenKind::Punct(';'),
                ..
            },
        ] => Some(value.clone()),
        _ => None,
    }
}

fn find_assignment_equals(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'=' {
            continue;
        }
        let prev = index.checked_sub(1).and_then(|pos| bytes.get(pos)).copied();
        let next = bytes.get(index + 1).copied();
        if matches!(prev, Some(b'=' | b'!' | b'<' | b'>')) || matches!(next, Some(b'=' | b'>')) {
            continue;
        }
        return Some(index);
    }
    None
}

/// Extracts and folds the string initializer of `ident_name` (from a `const string`, `static
/// readonly string`, local `var`/`string`, or expression-bodied property `=>`) on or near
/// `target_line_zero_based`.
pub fn extract_constant_initializer(
    source: &str,
    target_line_zero_based: u32,
    ident_name: &str,
) -> Option<String> {
    let tokens = lex(source);
    let constants = collect_file_constants(&tokens);
    let target_line = target_line_zero_based.saturating_add(1);

    let mut best_nearby: Option<(u32, String)> = None;
    let mut class_stack: Vec<(i64, String)> = Vec::new();
    let mut brace_depth = 0i64;
    let mut index = 0;

    while let Some(token) = tokens.get(index) {
        match &token.kind {
            TokenKind::Punct('{') => brace_depth += 1,
            TokenKind::Punct('}') => {
                brace_depth -= 1;
                while class_stack
                    .last()
                    .is_some_and(|(depth, _)| *depth > brace_depth)
                {
                    class_stack.pop();
                }
            }
            TokenKind::Ident(word) if word == "class" => {
                if let Some(TokenKind::Ident(class_name)) =
                    tokens.get(index + 1).map(|next| &next.kind)
                {
                    let mut cursor = index + 2;
                    while let Some(next) = tokens.get(cursor) {
                        match next.kind {
                            TokenKind::Punct('{') => {
                                brace_depth += 1;
                                class_stack.push((brace_depth, class_name.clone()));
                                index = cursor + 1;
                                break;
                            }
                            TokenKind::Punct(';') => {
                                index = cursor + 1;
                                break;
                            }
                            _ => cursor += 1,
                        }
                    }
                    if cursor < tokens.len() {
                        continue;
                    }
                }
            }
            TokenKind::Ident(word) if word == ident_name => {
                let distance = token.line.abs_diff(target_line);
                if distance <= 2 {
                    let rhs_start = if matches!(
                        tokens.get(index + 1).map(|next| &next.kind),
                        Some(TokenKind::Punct('='))
                    ) && !matches!(
                        tokens.get(index + 2).map(|next| &next.kind),
                        Some(TokenKind::Punct('=' | '>'))
                    ) {
                        Some(index + 2)
                    } else if matches!(
                        (
                            tokens.get(index + 1).map(|next| &next.kind),
                            tokens.get(index + 2).map(|next| &next.kind),
                        ),
                        (Some(TokenKind::Punct('=')), Some(TokenKind::Punct('>')))
                    ) {
                        Some(index + 3)
                    } else {
                        None
                    };

                    if let Some(rhs_start) = rhs_start {
                        let rhs_end = find_initializer_end(&tokens, rhs_start);
                        let rhs = tokens.get(rhs_start..rhs_end).unwrap_or_default();
                        let current_class = class_stack.last().map(|(_, name)| name.as_str());
                        if let EvalRoute::Resolved(value) =
                            eval_route_expr(rhs, &constants, current_class, None)
                        {
                            if distance == 0 {
                                return Some(value);
                            }
                            if best_nearby
                                .as_ref()
                                .is_none_or(|(best_dist, _)| distance < *best_dist)
                            {
                                best_nearby = Some((distance, value));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }

    best_nearby.map(|(_, value)| value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StringPart {
    Literal(String),
    Hole(Vec<Token>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    /// `has_holes`: an interpolated string with at least one `{...}` hole.
    /// `parts`: structured pieces for interpolated strings with holes.
    Str {
        value: String,
        has_holes: bool,
        parts: Vec<StringPart>,
    },
    Char,
    Punct(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    /// 1-based line number.
    line: u32,
    /// 0-based UTF-16 column on `line`.
    utf16_col: u32,
    /// For a bracket token, the index of the token that closes (or opens) it.
    partner: Option<usize>,
}

impl Token {
    fn source_position(&self) -> SourcePosition {
        SourcePosition {
            line: self.line.saturating_sub(1),
            character: self.utf16_col,
        }
    }
}

fn lex(source: &str) -> Vec<Token> {
    let characters: Vec<char> = source.trim_start_matches('\u{feff}').chars().collect();
    lex_chars(characters, 1, 0, 0)
}

fn lex_chars(characters: Vec<char>, start_line: u32, start_col: u32, nesting: usize) -> Vec<Token> {
    let mut lexer = Lexer {
        characters,
        position: 0,
        line: start_line,
        utf16_col: start_col,
        tokens: Vec::new(),
        nesting,
    };
    lexer.run();
    let mut open_brackets = Vec::new();
    for index in 0..lexer.tokens.len() {
        match lexer.tokens.get(index).map(|token| &token.kind) {
            Some(TokenKind::Punct('(' | '[' | '{')) => open_brackets.push(index),
            Some(TokenKind::Punct(')' | ']' | '}')) => {
                if let Some(open) = open_brackets.pop() {
                    if let Some(token) = lexer.tokens.get_mut(open) {
                        token.partner = Some(index);
                    }
                    if let Some(token) = lexer.tokens.get_mut(index) {
                        token.partner = Some(open);
                    }
                }
            }
            _ => {}
        }
    }
    lexer.tokens
}

struct Lexer {
    characters: Vec<char>,
    position: usize,
    line: u32,
    utf16_col: u32,
    tokens: Vec<Token>,
    /// How many interpolation holes deep the string being read is.
    nesting: usize,
}

/// Deeper nested strings inside interpolation holes are skipped without being read, so hostile
/// input cannot exhaust the stack.
const MAX_STRING_NESTING: usize = 32;
const MAX_HOLE_LEX_CHARS: usize = 4096;

impl Lexer {
    fn peek(&self, offset: usize) -> Option<char> {
        self.characters.get(self.position + offset).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let character = self.characters.get(self.position).copied()?;
        self.position += 1;
        if character == '\n' {
            self.line += 1;
            self.utf16_col = 0;
        } else {
            self.utf16_col = self.utf16_col.saturating_add(character.len_utf16() as u32);
        }
        Some(character)
    }

    fn advance_by(&mut self, count: usize) {
        for _ in 0..count {
            if self.advance().is_none() {
                break;
            }
        }
    }

    fn push(&mut self, kind: TokenKind, line: u32, utf16_col: u32) {
        self.tokens.push(Token {
            kind,
            line,
            utf16_col,
            partner: None,
        });
    }

    fn skip_to_end_of_line(&mut self) {
        while self.peek(0).is_some_and(|character| character != '\n') {
            self.advance();
        }
    }

    fn run(&mut self) {
        let mut at_line_start = true;
        while let Some(character) = self.peek(0) {
            if character == '\n' {
                self.advance();
                at_line_start = true;
                continue;
            }
            if character.is_whitespace() {
                self.advance();
                continue;
            }
            let was_at_line_start = std::mem::replace(&mut at_line_start, false);
            if character == '#' && was_at_line_start {
                self.skip_to_end_of_line();
            } else if character == '/' && self.peek(1) == Some('/') {
                self.skip_to_end_of_line();
            } else if character == '/' && self.peek(1) == Some('*') {
                self.skip_block_comment();
            } else if self.string_start().is_some() {
                self.read_string();
            } else if character == '\'' {
                let line = self.line;
                let col = self.utf16_col;
                self.skip_char_literal();
                self.push(TokenKind::Char, line, col);
            } else if character.is_alphanumeric() || character == '_' || character == '@' {
                self.read_identifier();
            } else {
                let line = self.line;
                let col = self.utf16_col;
                self.advance();
                self.push(TokenKind::Punct(character), line, col);
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.advance_by(2);
        while let Some(character) = self.peek(0) {
            if character == '*' && self.peek(1) == Some('/') {
                self.advance_by(2);
                return;
            }
            self.advance();
        }
    }

    fn read_identifier(&mut self) {
        let start_line = self.line;
        let mut start_col = self.utf16_col;
        let mut word = String::new();
        if self.peek(0) == Some('@') {
            self.advance();
            start_col = self.utf16_col;
        }
        while let Some(character) = self.peek(0) {
            if character.is_alphanumeric() || character == '_' {
                word.push(character);
                self.advance();
            } else {
                break;
            }
        }
        self.push(TokenKind::Ident(word), start_line, start_col);
    }

    /// A character literal never spans lines, so a stray `'` cannot swallow the rest of the file.
    fn skip_char_literal(&mut self) {
        self.advance();
        while let Some(character) = self.peek(0) {
            if character == '\n' {
                break;
            }
            self.advance();
            if character == '\\' {
                self.advance();
            } else if character == '\'' {
                break;
            }
        }
    }

    /// The `@`/`$` prefix of a string literal, as (verbatim, number of `$`, prefix length), when a
    /// string literal starts here.
    fn string_start(&self) -> Option<(bool, usize, usize)> {
        let mut prefix_length = 0;
        let (mut verbatim, mut dollars) = (false, 0);
        while let Some(character) = self.peek(prefix_length) {
            match character {
                '@' => verbatim = true,
                '$' => dollars += 1,
                _ => break,
            }
            prefix_length += 1;
        }
        (self.peek(prefix_length) == Some('"')).then_some((verbatim, dollars, prefix_length))
    }

    fn read_string(&mut self) {
        let start_line = self.line;
        let start_col = self.utf16_col;
        if let Some((value, has_holes, parts)) = self.read_string_literal() {
            self.push(
                TokenKind::Str {
                    value,
                    has_holes,
                    parts,
                },
                start_line,
                start_col,
            );
        }
    }

    /// Reads the string literal that starts here: its text, whether it is interpolated with at
    /// least one hole, and structured parts when `has_holes` is true.
    fn read_string_literal(&mut self) -> Option<(String, bool, Vec<StringPart>)> {
        let (verbatim, dollars, prefix_length) = self.string_start()?;
        self.advance_by(prefix_length);
        let mut quotes = 0;
        while self.peek(quotes) == Some('"') {
            quotes += 1;
        }
        Some(if quotes >= 3 && !verbatim {
            self.advance_by(quotes);
            self.read_raw_string_body(quotes, dollars)
        } else {
            self.advance();
            self.read_string_body(verbatim, dollars > 0)
        })
    }

    /// In a raw string with `dollars` `$` signs, a run of at least that many `{` opens a hole.
    fn read_raw_string_body(
        &mut self,
        quotes: usize,
        dollars: usize,
    ) -> (String, bool, Vec<StringPart>) {
        let mut value = String::new();
        let mut has_holes = false;
        let mut parts: Vec<StringPart> = Vec::new();
        let mut current_literal = String::new();

        while let Some(character) = self.peek(0) {
            if character == '"' && (0..quotes).all(|offset| self.peek(offset) == Some('"')) {
                self.advance_by(quotes);
                break;
            }
            if dollars > 0 && character == '{' {
                let mut brace_run = 0;
                while self.peek(brace_run) == Some('{') {
                    brace_run += 1;
                }
                if brace_run < dollars {
                    for _ in 0..brace_run {
                        value.push('{');
                        current_literal.push('{');
                    }
                    self.advance_by(brace_run);
                } else {
                    has_holes = true;
                    for _ in 0..(brace_run - dollars) {
                        value.push('{');
                        current_literal.push('{');
                    }
                    if !current_literal.is_empty() {
                        parts.push(StringPart::Literal(std::mem::take(&mut current_literal)));
                    }
                    self.advance_by(brace_run);
                    let hole_start = self.position;
                    let hole_line = self.line;
                    let hole_col = self.utf16_col;
                    let mut hole_end = self.position;
                    let mut nested_braces = 0usize;
                    while let Some(inner) = self.peek(0) {
                        if nested_braces == 0
                            && inner == '}'
                            && (0..dollars).all(|offset| self.peek(offset) == Some('}'))
                        {
                            hole_end = self.position;
                            self.advance_by(dollars);
                            break;
                        }
                        if self.string_start().is_some() {
                            self.skip_nested_literal();
                            hole_end = self.position;
                            continue;
                        }
                        match inner {
                            '\'' => {
                                self.skip_char_literal();
                                hole_end = self.position;
                                continue;
                            }
                            '{' => nested_braces += 1,
                            '}' => nested_braces = nested_braces.saturating_sub(1),
                            _ => {}
                        }
                        self.advance();
                        hole_end = self.position;
                    }
                    let hole_tokens =
                        self.lex_hole_range(hole_start, hole_end, hole_line, hole_col);
                    parts.push(StringPart::Hole(hole_tokens));
                }
                continue;
            }
            value.push(character);
            current_literal.push(character);
            self.advance();
        }
        if has_holes {
            if !current_literal.is_empty() {
                parts.push(StringPart::Literal(current_literal));
            }
        } else {
            parts.clear();
        }
        (value, has_holes, parts)
    }

    fn read_string_body(
        &mut self,
        verbatim: bool,
        interpolated: bool,
    ) -> (String, bool, Vec<StringPart>) {
        let mut value = String::new();
        let mut has_holes = false;
        let mut parts: Vec<StringPart> = Vec::new();
        let mut current_literal = String::new();

        while let Some(character) = self.peek(0) {
            if interpolated && character == '{' {
                if self.peek(1) == Some('{') {
                    value.push('{');
                    current_literal.push('{');
                    self.advance_by(2);
                } else {
                    has_holes = true;
                    if !current_literal.is_empty() {
                        parts.push(StringPart::Literal(std::mem::take(&mut current_literal)));
                    }
                    self.advance(); // consume '{'
                    let hole_start = self.position;
                    let hole_line = self.line;
                    let hole_col = self.utf16_col;
                    let mut hole_end = self.position;
                    let mut hole_depth = 1usize;
                    while let Some(inner) = self.peek(0) {
                        if self.string_start().is_some() {
                            self.skip_nested_literal();
                            hole_end = self.position;
                            continue;
                        }
                        match inner {
                            '\'' => {
                                self.skip_char_literal();
                                hole_end = self.position;
                                continue;
                            }
                            '{' => {
                                hole_depth += 1;
                                self.advance();
                                hole_end = self.position;
                            }
                            '}' => {
                                hole_depth -= 1;
                                if hole_depth == 0 {
                                    hole_end = self.position;
                                    self.advance(); // consume '}'
                                    break;
                                }
                                self.advance();
                                hole_end = self.position;
                            }
                            _ => {
                                self.advance();
                                hole_end = self.position;
                            }
                        }
                    }
                    let hole_tokens =
                        self.lex_hole_range(hole_start, hole_end, hole_line, hole_col);
                    parts.push(StringPart::Hole(hole_tokens));
                }
                continue;
            }
            if interpolated && character == '}' && self.peek(1) == Some('}') {
                value.push('}');
                current_literal.push('}');
                self.advance_by(2);
                continue;
            }
            if verbatim && character == '"' {
                if self.peek(1) == Some('"') {
                    value.push('"');
                    current_literal.push('"');
                    self.advance_by(2);
                    continue;
                }
                self.advance();
                break;
            }
            if !verbatim && character == '\\' {
                if let Some(escaped) = self.peek(1) {
                    let unescaped = match escaped {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    };
                    value.push(unescaped);
                    current_literal.push(unescaped);
                    self.advance_by(2);
                    continue;
                }
            }
            if !verbatim && character == '"' {
                self.advance();
                break;
            }
            value.push(character);
            current_literal.push(character);
            self.advance();
        }

        if has_holes {
            if !current_literal.is_empty() {
                parts.push(StringPart::Literal(current_literal));
            }
        } else {
            parts.clear();
        }
        (value, has_holes, parts)
    }

    fn lex_hole_range(
        &self,
        hole_start: usize,
        hole_end: usize,
        hole_line: u32,
        hole_col: u32,
    ) -> Vec<Token> {
        if self.nesting > 0 || hole_end <= hole_start || hole_end - hole_start > MAX_HOLE_LEX_CHARS
        {
            return Vec::new();
        }
        let slice = self
            .characters
            .get(hole_start..hole_end)
            .unwrap_or_default()
            .to_vec();
        let tokens = lex_chars(slice, hole_line, hole_col, self.nesting + 1);
        strip_hole_format_tokens(tokens)
    }

    /// A string of any form inside an interpolation hole, read like the main loop reads it so a
    /// `"`, `{` or `}` inside its text cannot end the hole.
    fn skip_nested_literal(&mut self) {
        if self.nesting >= MAX_STRING_NESTING {
            if let Some((_, _, prefix_length)) = self.string_start() {
                self.advance_by(prefix_length + 1);
                self.skip_nested_string();
            }
            return;
        }
        self.nesting += 1;
        let _ = self.read_string_literal();
        self.nesting -= 1;
    }

    /// A regular string inside an interpolation hole. The position is just after the opening quote.
    fn skip_nested_string(&mut self) {
        while let Some(character) = self.peek(0) {
            self.advance();
            if character == '\\' {
                self.advance();
            } else if character == '"' || character == '\n' {
                return;
            }
        }
    }
}

/// Drops a trailing C# interpolation format specifier (`:D`) or alignment (`,10`) from hole tokens.
fn strip_hole_format_tokens(tokens: Vec<Token>) -> Vec<Token> {
    let mut depth = 0i32;
    let mut ternary = 0i32;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth -= 1,
            TokenKind::Punct('?') if depth == 0 => ternary += 1,
            TokenKind::Punct(':') if depth == 0 => {
                if ternary > 0 {
                    ternary -= 1;
                } else {
                    return tokens.into_iter().take(index).collect();
                }
            }
            TokenKind::Punct(',') if depth == 0 && ternary == 0 => {
                return tokens.into_iter().take(index).collect();
            }
            _ => {}
        }
    }
    tokens
}

#[derive(Debug, Clone, Default)]
struct Attribute {
    /// Last name segment without the `Attribute` suffix.
    name: String,
    template: Option<String>,
    /// The first argument was neither a string literal nor a named argument.
    unresolved: bool,
    /// The verbs of `[AcceptVerbs("GET", "POST")]`, upper case; empty for every other attribute.
    verbs: Vec<String>,
}

/// Index of the bracket that closes the one at `open_index`, counting all three bracket kinds.
fn matching_close(tokens: &[Token], open_index: usize) -> Option<usize> {
    tokens.get(open_index)?.partner
}

/// Token ranges of the top-level arguments of the call whose `(` is at `open_index`, and the
/// index after its `)`. A call that is never closed has no arguments. A nested bracket is jumped
/// over through its partner, so the cost is the number of top-level tokens, not the nesting.
fn call_arguments(tokens: &[Token], open_index: usize) -> (Vec<&[Token]>, usize) {
    let Some(close) = matching_close(tokens, open_index) else {
        return (Vec::new(), open_index + 1);
    };
    let inner = tokens.get(open_index + 1..close).unwrap_or_default();
    let mut arguments = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    while let Some(token) = inner.get(offset) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                let partner = token
                    .partner
                    .and_then(|partner| partner.checked_sub(open_index + 1));
                if let Some(partner) = partner.filter(|partner| *partner > offset) {
                    offset = partner;
                }
            }
            TokenKind::Punct(',') => {
                arguments.push(inner.get(start..offset).unwrap_or_default());
                start = offset + 1;
            }
            _ => {}
        }
        offset += 1;
    }
    if let Some(last) = inner.get(start..)
        && !last.is_empty()
    {
        arguments.push(last);
    }
    (arguments, close + 1)
}

/// What a route-like call or attribute says about its template.
enum RouteArgument {
    None,
    Literal(String),
    Unresolved,
}

fn route_argument(arguments: &[&[Token]]) -> RouteArgument {
    let literal = |value: &str, has_holes: bool| {
        if has_holes {
            RouteArgument::Unresolved
        } else {
            RouteArgument::Literal(value.to_string())
        }
    };
    for (index, argument) in arguments.iter().enumerate() {
        match argument {
            [
                Token {
                    kind: TokenKind::Ident(name),
                    ..
                },
                Token {
                    kind: TokenKind::Punct('=' | ':'),
                    ..
                },
                Token {
                    kind:
                        TokenKind::Str {
                            value, has_holes, ..
                        },
                    ..
                },
            ] if name.eq_ignore_ascii_case("template") => {
                return literal(value, *has_holes);
            }
            [
                Token {
                    kind:
                        TokenKind::Str {
                            value, has_holes, ..
                        },
                    ..
                },
            ] if index == 0 => {
                return literal(value, *has_holes);
            }
            [
                Token {
                    kind: TokenKind::Ident(_),
                    ..
                },
                Token {
                    kind: TokenKind::Punct('=' | ':'),
                    ..
                },
                ..,
            ] => {}
            [] => {}
            _ if index == 0 => return RouteArgument::Unresolved,
            _ => {}
        }
    }
    RouteArgument::None
}

/// The plain string arguments of `[AcceptVerbs("GET", "POST", Route = "x")]`.
fn accept_verbs(arguments: &[&[Token]]) -> Vec<String> {
    arguments
        .iter()
        .filter_map(|argument| match argument {
            [
                Token {
                    kind:
                        TokenKind::Str {
                            value,
                            has_holes: false,
                            ..
                        },
                    ..
                },
            ] => Some(value.to_ascii_uppercase()),
            _ => None,
        })
        .collect()
}

/// The route in an argument written `Name = "..."`.
fn named_route_argument(arguments: &[&[Token]], wanted: &str) -> RouteArgument {
    for argument in arguments {
        match argument {
            [
                Token {
                    kind: TokenKind::Ident(name),
                    ..
                },
                Token {
                    kind: TokenKind::Punct('=' | ':'),
                    ..
                },
                rest @ ..,
            ] if name.eq_ignore_ascii_case(wanted) => {
                return match rest {
                    [
                        Token {
                            kind:
                                TokenKind::Str {
                                    value, has_holes, ..
                                },
                            ..
                        },
                    ] if !has_holes => RouteArgument::Literal(value.clone()),
                    _ => RouteArgument::Unresolved,
                };
            }
            _ => {}
        }
    }
    RouteArgument::None
}

fn parse_attribute_list(tokens: &[Token], open_index: usize) -> (Vec<Attribute>, usize) {
    let end = matching_close(tokens, open_index).unwrap_or(tokens.len());
    let mut index = open_index + 1;
    if let (Some(TokenKind::Ident(_)), Some(TokenKind::Punct(':')), next) = (
        tokens.get(index).map(|token| &token.kind),
        tokens.get(index + 1).map(|token| &token.kind),
        tokens.get(index + 2).map(|token| &token.kind),
    ) && next != Some(&TokenKind::Punct(':'))
    {
        index += 2;
    }
    let mut attributes = Vec::new();
    while index < end {
        let mut name = String::new();
        while let Some(TokenKind::Ident(part)) = tokens.get(index).map(|token| &token.kind) {
            name = part.clone();
            index += 1;
            if matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Punct('.'))
            ) {
                index += 1;
            } else if matches!(
                (
                    tokens.get(index).map(|token| &token.kind),
                    tokens.get(index + 1).map(|token| &token.kind),
                ),
                (Some(TokenKind::Punct(':')), Some(TokenKind::Punct(':')))
            ) {
                index += 2;
            } else {
                break;
            }
        }
        let mut attribute = Attribute {
            name: name.strip_suffix("Attribute").unwrap_or(&name).to_string(),
            ..Attribute::default()
        };
        if matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('<'))
        ) {
            index = skip_type_arguments(tokens, index, end);
        }
        if matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('('))
        ) {
            let (arguments, next) = call_arguments(tokens, index);
            let route = if attribute.name == "AcceptVerbs" {
                attribute.verbs = accept_verbs(&arguments);
                named_route_argument(&arguments, "Route")
            } else {
                route_argument(&arguments)
            };
            match route {
                RouteArgument::None => {}
                RouteArgument::Literal(template) => attribute.template = Some(template),
                RouteArgument::Unresolved => attribute.unresolved = true,
            }
            index = next;
        }
        if !attribute.name.is_empty() {
            attributes.push(attribute);
        }
        match tokens.get(index).map(|token| &token.kind) {
            Some(TokenKind::Punct(',')) => index += 1,
            _ => break,
        }
    }
    (attributes, end + 1)
}

/// The index after the `>` that closes the `<` at `open_index`; `end` when it never closes.
fn skip_type_arguments(tokens: &[Token], open_index: usize, end: usize) -> usize {
    let mut depth = 0usize;
    for (offset, token) in tokens.iter().enumerate().take(end).skip(open_index) {
        match token.kind {
            TokenKind::Punct('<') => depth += 1,
            TokenKind::Punct('>') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return offset + 1;
                }
            }
            _ => {}
        }
    }
    end
}

fn http_verb(attribute_name: &str) -> Option<&'static str> {
    match attribute_name {
        "HttpGet" => Some("GET"),
        "HttpPost" => Some("POST"),
        "HttpPut" => Some("PUT"),
        "HttpDelete" => Some("DELETE"),
        "HttpPatch" => Some("PATCH"),
        "HttpHead" => Some("HEAD"),
        "HttpOptions" => Some("OPTIONS"),
        _ => None,
    }
}

/// Joins templates with `/` after trimming `/` from each. A leading `/` or `~/` on `method_template`
/// replaces the class template.
fn combine_templates(
    class_template: Option<&str>,
    method_template: &str,
    controller: &str,
    action: &str,
) -> String {
    let method_template = replace_tokens(method_template, controller, action);
    if let Some(absolute) = method_template
        .strip_prefix("~/")
        .or_else(|| method_template.strip_prefix('/'))
    {
        return absolute.trim_matches('/').to_string();
    }
    let class_template = class_template
        .map(|template| replace_tokens(template, controller, action))
        .unwrap_or_default();
    let class_template = class_template.strip_prefix("~/").unwrap_or(&class_template);
    join_templates(class_template, &method_template)
}

/// ASP.NET's token replacement: `[controller]` and `[action]` in any letter case, `[[` and `]]`
/// for a literal bracket. Any other token stays as written.
fn replace_tokens(template: &str, controller: &str, action: &str) -> String {
    let characters: Vec<char> = template.chars().collect();
    let mut result = String::with_capacity(template.len());
    let mut index = 0;
    while let Some(character) = characters.get(index) {
        let next = characters.get(index + 1);
        match (character, next) {
            ('[', Some('[')) | (']', Some(']')) => {
                result.push(*character);
                index += 2;
            }
            ('[', _) => {
                let close = characters
                    .iter()
                    .skip(index + 1)
                    .position(|candidate| *candidate == ']')
                    .map(|offset| index + 1 + offset);
                let Some(close) = close else {
                    result.extend(characters.iter().skip(index));
                    break;
                };
                let name: String = characters
                    .get(index + 1..close)
                    .unwrap_or_default()
                    .iter()
                    .collect();
                if name.eq_ignore_ascii_case("controller") {
                    result.push_str(controller);
                } else if name.eq_ignore_ascii_case("action") {
                    result.push_str(action);
                } else {
                    result.push('[');
                    result.push_str(&name);
                    result.push(']');
                }
                index = close + 1;
            }
            _ => {
                result.push(*character);
                index += 1;
            }
        }
    }
    result
}

fn join_templates(prefix: &str, template: &str) -> String {
    [prefix.trim_matches('/'), template.trim_matches('/')]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone)]
struct ClassRoute {
    template: String,
    unresolved: bool,
}

/// What every part of one `partial` class declares, gathered in a first pass over the file.
#[derive(Default)]
struct PartialClass {
    routes: Vec<ClassRoute>,
    base_unknown: bool,
}

struct ClassScope {
    brace_depth: i64,
    name: String,
    routes: Vec<ClassRoute>,
    /// No `[Route]` is visible but one may exist elsewhere: on a base class, or on another part
    /// of a `partial` class that is not in this file. Its endpoints cannot be resolved.
    route_may_be_inherited: bool,
    /// ASP.NET does not build a controller from this class (abstract, static, generic, nested or
    /// not public), so its members are no actions. Inherited actions are not resolved.
    not_a_controller: bool,
}

const MEMBER_MODIFIERS: [&str; 15] = [
    "public",
    "private",
    "protected",
    "internal",
    "static",
    "async",
    "virtual",
    "override",
    "sealed",
    "new",
    "abstract",
    "extern",
    "unsafe",
    "partial",
    "readonly",
];

/// Public methods ASP.NET never makes an action: those every object has, the `IDisposable` and
/// action filter members a controller implements.
const NOT_ACTION_NAMES: [&str; 7] = [
    "ToString",
    "Equals",
    "GetHashCode",
    "Dispose",
    "OnActionExecuting",
    "OnActionExecuted",
    "OnActionExecutionAsync",
];

/// A method found at the start of a class member.
struct Method<'a> {
    name_index: usize,
    generic: bool,
    modifiers: Vec<&'a str>,
}

fn extract_controller_endpoints(tokens: &[Token]) -> Vec<Endpoint> {
    let (_, parts) = scan_controllers(tokens, &HashMap::new());
    scan_controllers(tokens, &parts).0
}

/// A base class other than `ControllerBase`/`Controller` may carry the class route. An entry that
/// is written like an interface (`IName`) is not a base class.
fn has_unknown_base(tokens: &[Token], start: usize, end: usize) -> bool {
    let (mut parentheses, mut angles) = (0i32, 0i32);
    let mut in_base_list = false;
    let mut current: Option<&str> = None;
    let mut unknown = false;
    let mut finish = |current: &mut Option<&str>| {
        if let Some(name) = current.take() {
            let mut characters = name.chars();
            let interface_like =
                characters.next() == Some('I') && characters.next().is_some_and(char::is_uppercase);
            unknown |= !interface_like && !matches!(name, "ControllerBase" | "Controller");
        }
    };
    for token in tokens.get(start..end).unwrap_or_default() {
        match &token.kind {
            TokenKind::Punct('(') => parentheses += 1,
            TokenKind::Punct(')') => parentheses -= 1,
            TokenKind::Punct('<') => angles += 1,
            TokenKind::Punct('>') => angles -= 1,
            TokenKind::Punct(':') if parentheses == 0 && angles == 0 => in_base_list = true,
            TokenKind::Punct(',') if in_base_list && parentheses == 0 && angles == 0 => {
                finish(&mut current)
            }
            TokenKind::Ident(word) if in_base_list && parentheses == 0 && angles == 0 => {
                if word == "where" {
                    break;
                }
                current = Some(word.as_str());
            }
            _ => {}
        }
    }
    finish(&mut current);
    unknown
}

fn scan_controllers(
    tokens: &[Token],
    known_parts: &HashMap<String, PartialClass>,
) -> (Vec<Endpoint>, HashMap<String, PartialClass>) {
    let mut parts: HashMap<String, PartialClass> = HashMap::new();
    let mut endpoints = Vec::new();
    let mut classes: Vec<ClassScope> = Vec::new();
    let mut brace_depth = 0i64;
    let mut pending: Vec<Attribute> = Vec::new();
    let mut at_member_start = true;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        match &token.kind {
            TokenKind::Punct('[') if at_member_start => {
                let (attributes, next) = parse_attribute_list(tokens, index);
                pending.extend(attributes);
                index = next.max(index + 1);
                continue;
            }
            TokenKind::Punct('{') => {
                brace_depth += 1;
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Punct('}') => {
                brace_depth -= 1;
                while classes
                    .last()
                    .is_some_and(|class| class.brace_depth > brace_depth)
                {
                    classes.pop();
                }
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Punct(';') => {
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Ident(word) if word == "class" => {
                let Some(TokenKind::Ident(name)) = tokens.get(index + 1).map(|next| &next.kind)
                else {
                    at_member_start = false;
                    index += 1;
                    continue;
                };
                let own_routes: Vec<ClassRoute> = pending
                    .iter()
                    .filter(|attribute| attribute.name == "Route")
                    .map(|attribute| ClassRoute {
                        template: attribute.template.clone().unwrap_or_default(),
                        unresolved: attribute.unresolved,
                    })
                    .collect();
                let modifiers = modifiers_before(tokens, index);
                let generic = matches!(
                    tokens.get(index + 2).map(|next| &next.kind),
                    Some(TokenKind::Punct('<'))
                );
                let not_a_controller = generic
                    || !classes.is_empty()
                    || modifiers.iter().any(|modifier| {
                        matches!(
                            *modifier,
                            "abstract" | "static" | "internal" | "private" | "protected"
                        )
                    });
                let mut cursor = index + 2;
                let mut parentheses = 0i32;
                while let Some(next) = tokens.get(cursor) {
                    match next.kind {
                        TokenKind::Punct('(') => parentheses += 1,
                        TokenKind::Punct(')') => parentheses -= 1,
                        TokenKind::Punct('{' | ';') if parentheses <= 0 => break,
                        _ => {}
                    }
                    cursor += 1;
                }
                let own_base_unknown = has_unknown_base(tokens, index + 2, cursor);
                let partial = modifiers.contains(&"partial");
                let (routes, base_unknown) = if partial {
                    let part = parts.entry(name.clone()).or_default();
                    part.routes.extend(own_routes.iter().cloned());
                    part.base_unknown |= own_base_unknown;
                    known_parts.get(name).map_or_else(
                        || (own_routes, own_base_unknown),
                        |known| (known.routes.clone(), known.base_unknown),
                    )
                } else {
                    (own_routes, own_base_unknown)
                };
                let route_may_be_inherited = routes.is_empty() && (base_unknown || partial);
                pending.clear();
                at_member_start = true;
                if matches!(
                    tokens.get(cursor).map(|next| &next.kind),
                    Some(TokenKind::Punct('{'))
                ) {
                    brace_depth += 1;
                    classes.push(ClassScope {
                        brace_depth,
                        name: name.clone(),
                        routes,
                        route_may_be_inherited,
                        not_a_controller,
                    });
                    cursor += 1;
                }
                index = cursor;
                continue;
            }
            _ => {
                if at_member_start
                    && let Some(class) = classes
                        .last()
                        .filter(|class| class.brace_depth == brace_depth && !class.not_a_controller)
                    && let Some(method) = find_method(tokens, index)
                    && let Some(Token {
                        kind: TokenKind::Ident(action),
                        line,
                        ..
                    }) = tokens.get(method.name_index)
                    && is_action(class, &method, action)
                {
                    add_method_endpoints(&mut endpoints, class, action, *line, &pending);
                    pending.clear();
                }
                at_member_start = false;
            }
        }
        index += 1;
    }
    (endpoints, parts)
}

/// The modifier words directly before the keyword at `keyword_index`.
fn modifiers_before(tokens: &[Token], keyword_index: usize) -> Vec<&str> {
    tokens
        .get(..keyword_index)
        .unwrap_or_default()
        .iter()
        .rev()
        .map_while(|token| match &token.kind {
            TokenKind::Ident(word) if MEMBER_MODIFIERS.contains(&word.as_str()) => {
                Some(word.as_str())
            }
            _ => None,
        })
        .collect()
}

/// ASP.NET makes an action of a public, non-static, non-abstract, non-generic method that is no
/// constructor and no member every object (or a filter) has.
fn is_action(class: &ClassScope, method: &Method, name: &str) -> bool {
    method.modifiers.contains(&"public")
        && !method.modifiers.contains(&"static")
        && !method.modifiers.contains(&"abstract")
        && !method.generic
        && name != class.name
        && !NOT_ACTION_NAMES.contains(&name)
}

/// The method of the member starting at `start`: the identifier before the first `(` that comes
/// before any `{ ; =`. Generic arguments (`Name<T>(`) are skipped and so is a tuple return type.
fn find_method(tokens: &[Token], start: usize) -> Option<Method<'_>> {
    let mut angle_depth = 0i32;
    let mut index = start;
    while let Some(token) = tokens.get(index) {
        match &token.kind {
            TokenKind::Punct('<') => angle_depth += 1,
            TokenKind::Punct('>') => angle_depth -= 1,
            TokenKind::Punct('(') if angle_depth <= 0 => {
                let previous = index
                    .checked_sub(1)
                    .filter(|previous| *previous >= start)
                    .and_then(|previous| Some((previous, &tokens.get(previous)?.kind)));
                let (name_index, generic) = match previous {
                    Some((previous, TokenKind::Ident(word)))
                        if !MEMBER_MODIFIERS.contains(&word.as_str()) =>
                    {
                        (previous, false)
                    }
                    Some((previous, TokenKind::Punct('>'))) => {
                        (generic_method_name(tokens, previous, start)?, true)
                    }
                    _ => {
                        index = matching_close(tokens, index)?;
                        index += 1;
                        continue;
                    }
                };
                let modifiers = tokens
                    .get(start..name_index)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|token| match &token.kind {
                        TokenKind::Ident(word) if MEMBER_MODIFIERS.contains(&word.as_str()) => {
                            Some(word.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                return Some(Method {
                    name_index,
                    generic,
                    modifiers,
                });
            }
            TokenKind::Punct('{' | ';' | '=') => return None,
            TokenKind::Ident(word)
                if matches!(
                    word.as_str(),
                    "class" | "struct" | "interface" | "enum" | "record" | "delegate" | "namespace"
                ) =>
            {
                return None;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// `tokens[closing]` is the `>` of `Name<...>(`: the index of `Name`.
fn generic_method_name(tokens: &[Token], closing: usize, start: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut index = closing;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::Punct('>') => depth += 1,
            TokenKind::Punct('<') => {
                depth -= 1;
                if depth == 0 {
                    let name = index.checked_sub(1).filter(|name| *name >= start)?;
                    return matches!(tokens.get(name)?.kind, TokenKind::Ident(_)).then_some(name);
                }
            }
            _ => {}
        }
        index = index.checked_sub(1).filter(|previous| *previous >= start)?;
    }
}

fn add_method_endpoints(
    endpoints: &mut Vec<Endpoint>,
    class: &ClassScope,
    action: &str,
    line: u32,
    attributes: &[Attribute],
) {
    if attributes
        .iter()
        .any(|attribute| attribute.name == "NonAction")
    {
        return;
    }
    let controller = class
        .name
        .len()
        .checked_sub("Controller".len())
        .and_then(|prefix| Some((class.name.get(..prefix)?, class.name.get(prefix..)?)))
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case("Controller"))
        .map_or(class.name.as_str(), |(prefix, _)| prefix);
    // What `[action]` stands for: `[ActionName("x")]`, else the method name without an `Async`
    // suffix (MVC's default `SuppressAsyncSuffixInActionNames`; checked against a real app).
    let route_action = attributes
        .iter()
        .find(|attribute| attribute.name == "ActionName")
        .and_then(|attribute| attribute.template.as_deref())
        .unwrap_or_else(|| action.strip_suffix("Async").unwrap_or(action));
    let verb_attributes: Vec<(Vec<String>, &Attribute)> = attributes
        .iter()
        .filter_map(|attribute| {
            let verbs = match http_verb(&attribute.name) {
                Some(verb) => vec![verb.to_string()],
                None => attribute.verbs.clone(),
            };
            (!verbs.is_empty()).then_some((verbs, attribute))
        })
        .collect();
    let method_routes: Vec<&Attribute> = attributes
        .iter()
        .filter(|attribute| attribute.name == "Route")
        .collect();
    let class_routes: Vec<(Option<&str>, bool)> = if class.routes.is_empty() {
        vec![(None, false)]
    } else {
        class
            .routes
            .iter()
            .map(|route| (Some(route.template.as_str()), route.unresolved))
            .collect()
    };
    let has_own_template =
        |attribute: &Attribute| attribute.template.is_some() || attribute.unresolved;
    // A verb attribute without a template only narrows the `[Route]` of the method or class.
    let plain_verbs: Vec<&String> = verb_attributes
        .iter()
        .filter(|(_, attribute)| !has_own_template(attribute))
        .flat_map(|(verbs, _)| verbs)
        .collect();

    let mut push = |verb: &str,
                    class_route: Option<&str>,
                    class_unresolved: bool,
                    attribute: Option<&Attribute>| {
        let has_template =
            attribute.is_some_and(|attribute| attribute.template.is_some() || attribute.unresolved);
        // Without any class route and no possible inherited one, a verb attribute that has no
        // template of its own registers nothing in ASP.NET.
        if class.routes.is_empty() && !class.route_may_be_inherited && !has_template {
            return;
        }
        let unresolved = class_unresolved
            || class.route_may_be_inherited
            || attribute.is_some_and(|attribute| attribute.unresolved);
        let method_template = attribute
            .and_then(|attribute| attribute.template.as_deref())
            .unwrap_or_default();
        endpoints.push(Endpoint {
            verb: verb.to_string(),
            route_template: if unresolved {
                String::new()
            } else {
                combine_templates(class_route, method_template, controller, route_action)
            },
            controller: controller.to_string(),
            action: action.to_string(),
            line,
            unresolved,
        });
    };

    for (class_route, class_unresolved) in class_routes {
        for (verbs, attribute) in &verb_attributes {
            if has_own_template(attribute) {
                for verb in verbs {
                    push(verb, class_route, class_unresolved, Some(attribute));
                }
            }
        }
        if method_routes.is_empty() {
            for verb in &plain_verbs {
                push(verb, class_route, class_unresolved, None);
            }
        }
        for route in &method_routes {
            if plain_verbs.is_empty() {
                push("ANY", class_route, class_unresolved, Some(route));
            }
            for verb in &plain_verbs {
                push(verb, class_route, class_unresolved, Some(route));
            }
        }
        if verb_attributes.is_empty() && method_routes.is_empty() && !class.routes.is_empty() {
            push("ANY", class_route, class_unresolved, None);
        }
    }
}

fn minimal_api_verb(method: &str) -> Option<&'static str> {
    match method {
        "MapGet" => Some("GET"),
        "MapPost" => Some("POST"),
        "MapPut" => Some("PUT"),
        "MapDelete" => Some("DELETE"),
        "MapPatch" => Some("PATCH"),
        _ => None,
    }
}

#[derive(Clone, Default)]
struct GroupPrefix {
    prefix: String,
    unresolved: bool,
    /// Brace depth of the block that declares the variable; the variable is gone after it.
    depth: i64,
}

/// Names that hold a route group somewhere in the file: assigned a chain with `MapGroup`, or
/// declared as a `RouteGroupBuilder` (a parameter, a field). A `Map*` call on one of these that
/// is not a group declared in the enclosing blocks has an unknown prefix.
fn group_variable_names(tokens: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    for (index, token) in tokens.iter().enumerate() {
        let TokenKind::Ident(name) = &token.kind else {
            continue;
        };
        let kind_at = |offset: usize| tokens.get(index + offset).map(|token| &token.kind);
        let is_assignment = kind_at(1) == Some(&TokenKind::Punct('='))
            && kind_at(2) != Some(&TokenKind::Punct('='));
        if is_assignment
            && tokens
                .iter()
                .skip(index + 2)
                .take_while(|token| token.kind != TokenKind::Punct(';'))
                .any(|token| matches!(&token.kind, TokenKind::Ident(word) if word == "MapGroup"))
        {
            names.insert(name.clone());
        }
        if name == "RouteGroupBuilder" {
            let offset = if kind_at(1) == Some(&TokenKind::Punct('?')) {
                2
            } else {
                1
            };
            if let Some(TokenKind::Ident(variable)) = kind_at(offset) {
                names.insert(variable.clone());
            }
        }
    }
    names
}

/// `app.MapGet("/x", Handler)`, `app.MapGroup("/y").MapGet(...)`, and groups kept in variables
/// (`var g = app.MapGroup("/y"); g.MapPost(...)`). Only chains that start a statement are seen,
/// so a call inside another call's lambda body is found but one inside an expression is not.
fn extract_minimal_api_endpoints(tokens: &[Token]) -> Vec<Endpoint> {
    let mut endpoints = Vec::new();
    let mut groups: HashMap<String, GroupPrefix> = HashMap::new();
    let group_names = group_variable_names(tokens);
    let mut depth = 0i64;
    let mut at_statement_start = true;
    for (index, token) in tokens.iter().enumerate() {
        let starts_statement = std::mem::replace(&mut at_statement_start, false);
        match token.kind {
            TokenKind::Punct('{') => {
                depth += 1;
                at_statement_start = true;
            }
            TokenKind::Punct('}') => {
                depth -= 1;
                groups.retain(|_, group| group.depth <= depth);
                at_statement_start = true;
            }
            TokenKind::Punct(';') => at_statement_start = true,
            TokenKind::Punct('>')
                if index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous))
                    .is_some_and(|previous| previous.kind == TokenKind::Punct('=')) =>
            {
                at_statement_start = true;
            }
            _ => {}
        }
        if starts_statement {
            read_map_statement(
                tokens,
                index,
                depth,
                &group_names,
                &mut groups,
                &mut endpoints,
            );
        }
    }
    endpoints
}

fn read_map_statement(
    tokens: &[Token],
    start: usize,
    depth: i64,
    group_names: &HashSet<String>,
    groups: &mut HashMap<String, GroupPrefix>,
    endpoints: &mut Vec<Endpoint>,
) {
    let identifier = |index: usize| match tokens.get(index).map(|token| &token.kind) {
        Some(TokenKind::Ident(word)) => Some(word.as_str()),
        _ => None,
    };
    let is_assign = |index: usize| {
        matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('='))
        )
    };
    let (assigned_to, chain_start) = match (identifier(start), identifier(start + 1)) {
        (Some("var"), Some(variable)) if is_assign(start + 2) => (Some(variable), start + 3),
        (Some(variable), _) if is_assign(start + 1) => (Some(variable), start + 2),
        (Some(_), Some(variable)) if is_assign(start + 2) => (Some(variable), start + 3),
        (Some(_), None)
            if tokens.get(start + 1).map(|token| &token.kind) == Some(&TokenKind::Punct('?'))
                && identifier(start + 2).is_some()
                && is_assign(start + 3) =>
        {
            (identifier(start + 2), start + 4)
        }
        _ => (None, start),
    };
    let Some(root) = identifier(chain_start) else {
        return;
    };

    let mut group = groups.get(root).cloned().unwrap_or_default();
    let mut is_group = groups.contains_key(root);
    if !is_group && group_names.contains(root) {
        group.unresolved = true;
    }
    group.depth = depth;
    let mut index = chain_start + 1;
    while matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct('.'))
    ) {
        let Some(method) = identifier(index + 1) else {
            break;
        };
        let call_line = tokens.get(index + 1).map_or(0, |token| token.line);
        index += 2;
        if !matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('('))
        ) {
            continue;
        }
        let Some(close) = matching_close(tokens, index) else {
            break;
        };
        let verb = minimal_api_verb(method);
        if method != "MapGroup" && verb.is_none() {
            index = close + 1;
            continue;
        }
        let (arguments, next) = call_arguments(tokens, index);
        index = next;
        if method == "MapGroup" {
            match route_argument(&arguments) {
                RouteArgument::Literal(template) => {
                    group.prefix = join_templates(&group.prefix, &template)
                }
                RouteArgument::Unresolved | RouteArgument::None => group.unresolved = true,
            }
            is_group = true;
        } else if let Some(verb) = verb {
            let (template, route_unresolved) = match route_argument(&arguments) {
                RouteArgument::Literal(template) => (template, false),
                RouteArgument::Unresolved | RouteArgument::None => (String::new(), true),
            };
            let unresolved = route_unresolved || group.unresolved;
            let handler = match arguments.get(1) {
                Some(
                    [
                        Token {
                            kind: TokenKind::Ident(name),
                            ..
                        },
                    ],
                ) => name.clone(),
                _ => String::new(),
            };
            endpoints.push(Endpoint {
                verb: verb.to_string(),
                route_template: if unresolved {
                    String::new()
                } else {
                    join_templates(&group.prefix, &template)
                },
                controller: String::new(),
                action: handler,
                line: call_line,
                unresolved,
            });
        }
    }
    if let Some(variable) = assigned_to
        && is_group
    {
        groups.insert(variable.to_string(), group);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EvalRoute {
    Resolved(String),
    Unresolved {
        expr_template: String,
        ident_positions: Vec<(String, SourcePosition)>,
    },
}

fn find_initializer_end(tokens: &[Token], start: usize) -> usize {
    let mut index = start;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                if let Some(partner) = token.partner.filter(|partner| *partner > index) {
                    index = partner + 1;
                    continue;
                }
            }
            TokenKind::Punct(';' | '}' | ',') => return index,
            _ => {}
        }
        index += 1;
    }
    tokens.len()
}

fn collect_file_constants(tokens: &[Token]) -> HashMap<String, String> {
    let mut raw_decls: Vec<(Option<String>, String, &[Token])> = Vec::new();
    let mut class_stack: Vec<(i64, String)> = Vec::new();
    let mut brace_depth = 0i64;
    let mut index = 0;

    while let Some(token) = tokens.get(index) {
        match &token.kind {
            TokenKind::Punct('{') => brace_depth += 1,
            TokenKind::Punct('}') => {
                brace_depth -= 1;
                while class_stack
                    .last()
                    .is_some_and(|(depth, _)| *depth > brace_depth)
                {
                    class_stack.pop();
                }
            }
            TokenKind::Ident(word) if word == "class" => {
                if let Some(TokenKind::Ident(class_name)) =
                    tokens.get(index + 1).map(|next| &next.kind)
                {
                    let mut cursor = index + 2;
                    while let Some(next) = tokens.get(cursor) {
                        match next.kind {
                            TokenKind::Punct('{') => {
                                brace_depth += 1;
                                class_stack.push((brace_depth, class_name.clone()));
                                index = cursor + 1;
                                break;
                            }
                            TokenKind::Punct(';') => {
                                index = cursor + 1;
                                break;
                            }
                            _ => cursor += 1,
                        }
                    }
                    if cursor < tokens.len() {
                        continue;
                    }
                }
            }
            _ => {}
        }

        let ident_at = |offset: usize| match tokens.get(index + offset).map(|t| &t.kind) {
            Some(TokenKind::Ident(name)) => Some(name.as_str()),
            _ => None,
        };
        let is_const_string = ident_at(0) == Some("const") && ident_at(1) == Some("string");
        let is_static_readonly_string = (ident_at(0) == Some("static")
            && ident_at(1) == Some("readonly")
            && ident_at(2) == Some("string"))
            || (ident_at(0) == Some("readonly")
                && ident_at(1) == Some("static")
                && ident_at(2) == Some("string"));

        let name_offset = if is_const_string {
            Some(2)
        } else if is_static_readonly_string {
            Some(3)
        } else {
            None
        };

        if let Some(offset) = name_offset
            && let Some(name) = ident_at(offset)
            && matches!(
                tokens.get(index + offset + 1).map(|t| &t.kind),
                Some(TokenKind::Punct('='))
            )
            && !matches!(
                tokens.get(index + offset + 2).map(|t| &t.kind),
                Some(TokenKind::Punct('=' | '>'))
            )
        {
            let rhs_start = index + offset + 2;
            let rhs_end = find_initializer_end(tokens, rhs_start);
            if rhs_end > rhs_start {
                let current_class = class_stack.last().map(|(_, cls)| cls.clone());
                raw_decls.push((
                    current_class,
                    name.to_string(),
                    tokens.get(rhs_start..rhs_end).unwrap_or_default(),
                ));
            }
            index = rhs_end + 1;
            continue;
        }

        index += 1;
    }

    let mut constants: HashMap<String, String> = HashMap::new();
    for _ in 0..4 {
        let mut changed = false;
        for (class_name, name, expr_tokens) in &raw_decls {
            let qualified = class_name
                .as_ref()
                .map(|cls| format!("{cls}.{name}"))
                .unwrap_or_else(|| name.clone());
            if constants.contains_key(&qualified) {
                continue;
            }
            if let EvalRoute::Resolved(value) =
                eval_route_expr(expr_tokens, &constants, class_name.as_deref(), None)
            {
                constants.insert(qualified, value.clone());
                constants.entry(name.clone()).or_insert(value);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    constants
}

fn eval_route_expr(
    tokens: &[Token],
    constants: &HashMap<String, String>,
    current_class: Option<&str>,
    locals: Option<&HashMap<String, String>>,
) -> EvalRoute {
    if tokens.is_empty() {
        return EvalRoute::Unresolved {
            expr_template: String::new(),
            ident_positions: Vec::new(),
        };
    }

    let mut operands: Vec<&[Token]> = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                if let Some(partner) = token.partner.filter(|partner| *partner > index) {
                    index = partner + 1;
                    continue;
                }
            }
            TokenKind::Punct('+') => {
                operands.push(tokens.get(start..index).unwrap_or_default());
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    operands.push(tokens.get(start..).unwrap_or_default());

    let mut out = String::new();
    let mut ident_positions: Vec<(String, SourcePosition)> = Vec::new();

    for operand in operands {
        match eval_single_route_operand(operand, constants, current_class, locals) {
            EvalRoute::Resolved(piece) => out.push_str(&piece),
            EvalRoute::Unresolved {
                expr_template,
                ident_positions: sub_idents,
            } => {
                if expr_template.is_empty() && sub_idents.is_empty() {
                    return EvalRoute::Unresolved {
                        expr_template: String::new(),
                        ident_positions: Vec::new(),
                    };
                }
                let base_idx = ident_positions.len();
                let mut remapped = expr_template;
                for (sub_i, item) in sub_idents.into_iter().enumerate() {
                    remapped = remapped.replace(
                        &format!("{{__expr:{sub_i}}}"),
                        &format!("{{__swapped:{new_i}}}", new_i = base_idx + sub_i),
                    );
                    ident_positions.push(item);
                }
                for new_i in base_idx..ident_positions.len() {
                    remapped = remapped.replace(
                        &format!("{{__swapped:{new_i}}}"),
                        &format!("{{__expr:{new_i}}}"),
                    );
                }
                out.push_str(&remapped);
            }
        }
    }

    if ident_positions.is_empty() {
        EvalRoute::Resolved(out)
    } else {
        EvalRoute::Unresolved {
            expr_template: out,
            ident_positions,
        }
    }
}

fn eval_single_route_operand(
    mut operand: &[Token],
    constants: &HashMap<String, String>,
    current_class: Option<&str>,
    locals: Option<&HashMap<String, String>>,
) -> EvalRoute {
    while let (
        Some(Token {
            kind: TokenKind::Punct('('),
            partner: Some(close),
            ..
        }),
        Some(last_idx),
    ) = (operand.first(), operand.len().checked_sub(1))
    {
        if operand.len() >= 2 && *close >= last_idx && operand.get(1..last_idx).is_some() {
            operand = operand.get(1..last_idx).unwrap_or_default();
        } else {
            break;
        }
    }

    match operand {
        [
            Token {
                kind:
                    TokenKind::Str {
                        value,
                        has_holes: false,
                        ..
                    },
                ..
            },
        ] => EvalRoute::Resolved(value.clone()),
        [
            Token {
                kind:
                    TokenKind::Str {
                        has_holes: true,
                        parts,
                        ..
                    },
                ..
            },
        ] => {
            let mut out = String::new();
            let mut ident_positions: Vec<(String, SourcePosition)> = Vec::new();
            for part in parts {
                match part {
                    StringPart::Literal(text) => out.push_str(text),
                    StringPart::Hole(hole_tokens) => {
                        match eval_route_expr(hole_tokens, constants, current_class, locals) {
                            EvalRoute::Resolved(piece) => out.push_str(&piece),
                            EvalRoute::Unresolved {
                                expr_template,
                                ident_positions: sub_idents,
                            } => {
                                if expr_template.is_empty() && sub_idents.is_empty() {
                                    return EvalRoute::Unresolved {
                                        expr_template: String::new(),
                                        ident_positions: Vec::new(),
                                    };
                                }
                                let base_idx = ident_positions.len();
                                let mut remapped = expr_template;
                                for (sub_i, item) in sub_idents.into_iter().enumerate() {
                                    remapped = remapped.replace(
                                        &format!("{{__expr:{sub_i}}}"),
                                        &format!("{{__swapped:{new_i}}}", new_i = base_idx + sub_i),
                                    );
                                    ident_positions.push(item);
                                }
                                for new_i in base_idx..ident_positions.len() {
                                    remapped = remapped.replace(
                                        &format!("{{__swapped:{new_i}}}"),
                                        &format!("{{__expr:{new_i}}}"),
                                    );
                                }
                                out.push_str(&remapped);
                            }
                        }
                    }
                }
            }
            if ident_positions.is_empty() {
                EvalRoute::Resolved(out)
            } else {
                EvalRoute::Unresolved {
                    expr_template: out,
                    ident_positions,
                }
            }
        }
        [
            Token {
                kind: TokenKind::Ident(nameof_kw),
                ..
            },
            Token {
                kind: TokenKind::Punct('('),
                ..
            },
            inner @ ..,
            Token {
                kind: TokenKind::Punct(')'),
                ..
            },
        ] if nameof_kw == "nameof" => {
            let last_ident = inner.iter().rev().find_map(|token| match &token.kind {
                TokenKind::Ident(name) => Some(name.clone()),
                _ => None,
            });
            match last_ident {
                Some(name) => EvalRoute::Resolved(name),
                None => EvalRoute::Unresolved {
                    expr_template: String::new(),
                    ident_positions: Vec::new(),
                },
            }
        }
        _ => {
            if let Some((qualified, last_name, last_pos)) = parse_ident_chain(operand) {
                if !qualified.contains('.')
                    && let Some(local_val) = locals.and_then(|map| map.get(&last_name))
                {
                    return EvalRoute::Resolved(local_val.clone());
                }
                if let Some(val) = constants.get(&qualified) {
                    return EvalRoute::Resolved(val.clone());
                }
                if let Some(cls) = current_class
                    && let Some(val) = constants.get(&format!("{cls}.{qualified}"))
                {
                    return EvalRoute::Resolved(val.clone());
                }
                if let Some(val) = constants.get(&last_name) {
                    return EvalRoute::Resolved(val.clone());
                }
                EvalRoute::Unresolved {
                    expr_template: "{__expr:0}".to_string(),
                    ident_positions: vec![(last_name, last_pos)],
                }
            } else {
                EvalRoute::Unresolved {
                    expr_template: String::new(),
                    ident_positions: Vec::new(),
                }
            }
        }
    }
}

fn parse_ident_chain(tokens: &[Token]) -> Option<(String, String, SourcePosition)> {
    if tokens.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut last_name = String::new();
    let mut last_pos = SourcePosition {
        line: 0,
        character: 0,
    };
    for (index, token) in tokens.iter().enumerate() {
        if index % 2 == 0 {
            let TokenKind::Ident(name) = &token.kind else {
                return None;
            };
            parts.push(name.as_str());
            last_name = name.clone();
            last_pos = token.source_position();
        } else if !matches!(token.kind, TokenKind::Punct('.')) {
            return None;
        }
    }
    if parts.is_empty() || tokens.len().is_multiple_of(2) {
        return None;
    }
    Some((parts.join("."), last_name, last_pos))
}

#[derive(Debug, Clone, Default)]
enum DetailedRouteArg {
    #[default]
    None,
    Resolved(String),
    Unresolved {
        expr_template: String,
        ident_positions: Vec<(String, SourcePosition)>,
    },
}

#[derive(Debug, Clone, Default)]
struct DetailedAttribute {
    name: String,
    route: DetailedRouteArg,
    verbs: Vec<String>,
}

fn eval_detailed_route_argument(
    arguments: &[&[Token]],
    constants: &HashMap<String, String>,
    current_class: Option<&str>,
    locals: Option<&HashMap<String, String>>,
) -> DetailedRouteArg {
    for (index, argument) in arguments.iter().enumerate() {
        match argument {
            [
                Token {
                    kind: TokenKind::Ident(name),
                    ..
                },
                Token {
                    kind: TokenKind::Punct('=' | ':'),
                    ..
                },
                rest @ ..,
            ] => {
                if name.eq_ignore_ascii_case("template") {
                    return match eval_route_expr(rest, constants, current_class, locals) {
                        EvalRoute::Resolved(value) => DetailedRouteArg::Resolved(value),
                        EvalRoute::Unresolved {
                            expr_template,
                            ident_positions,
                        } => DetailedRouteArg::Unresolved {
                            expr_template,
                            ident_positions,
                        },
                    };
                }
            }
            [] => {}
            _ if index == 0 => {
                return match eval_route_expr(argument, constants, current_class, locals) {
                    EvalRoute::Resolved(value) => DetailedRouteArg::Resolved(value),
                    EvalRoute::Unresolved {
                        expr_template,
                        ident_positions,
                    } => DetailedRouteArg::Unresolved {
                        expr_template,
                        ident_positions,
                    },
                };
            }
            _ => {}
        }
    }
    DetailedRouteArg::None
}

fn eval_named_detailed_route_argument(
    arguments: &[&[Token]],
    wanted: &str,
    constants: &HashMap<String, String>,
    current_class: Option<&str>,
) -> DetailedRouteArg {
    for argument in arguments {
        if let [
            Token {
                kind: TokenKind::Ident(name),
                ..
            },
            Token {
                kind: TokenKind::Punct('=' | ':'),
                ..
            },
            rest @ ..,
        ] = argument
            && name.eq_ignore_ascii_case(wanted)
        {
            return match eval_route_expr(rest, constants, current_class, None) {
                EvalRoute::Resolved(value) => DetailedRouteArg::Resolved(value),
                EvalRoute::Unresolved {
                    expr_template,
                    ident_positions,
                } => DetailedRouteArg::Unresolved {
                    expr_template,
                    ident_positions,
                },
            };
        }
    }
    DetailedRouteArg::None
}

fn parse_attribute_list_detailed(
    tokens: &[Token],
    open_index: usize,
    constants: &HashMap<String, String>,
    current_class: Option<&str>,
) -> (Vec<DetailedAttribute>, usize) {
    let end = matching_close(tokens, open_index).unwrap_or(tokens.len());
    let mut index = open_index + 1;
    if let (Some(TokenKind::Ident(_)), Some(TokenKind::Punct(':')), next) = (
        tokens.get(index).map(|token| &token.kind),
        tokens.get(index + 1).map(|token| &token.kind),
        tokens.get(index + 2).map(|token| &token.kind),
    ) && next != Some(&TokenKind::Punct(':'))
    {
        index += 2;
    }
    let mut attributes = Vec::new();
    while index < end {
        let mut name = String::new();
        while let Some(TokenKind::Ident(part)) = tokens.get(index).map(|token| &token.kind) {
            name = part.clone();
            index += 1;
            if matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Punct('.'))
            ) {
                index += 1;
            } else if matches!(
                (
                    tokens.get(index).map(|token| &token.kind),
                    tokens.get(index + 1).map(|token| &token.kind),
                ),
                (Some(TokenKind::Punct(':')), Some(TokenKind::Punct(':')))
            ) {
                index += 2;
            } else {
                break;
            }
        }
        let mut attribute = DetailedAttribute {
            name: name.strip_suffix("Attribute").unwrap_or(&name).to_string(),
            ..DetailedAttribute::default()
        };
        if matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('<'))
        ) {
            index = skip_type_arguments(tokens, index, end);
        }
        if matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('('))
        ) {
            let (arguments, next) = call_arguments(tokens, index);
            attribute.route = if attribute.name == "AcceptVerbs" {
                attribute.verbs = accept_verbs(&arguments);
                eval_named_detailed_route_argument(&arguments, "Route", constants, current_class)
            } else {
                eval_detailed_route_argument(&arguments, constants, current_class, None)
            };
            index = next;
        }
        if !attribute.name.is_empty() {
            attributes.push(attribute);
        }
        match tokens.get(index).map(|token| &token.kind) {
            Some(TokenKind::Punct(',')) => index += 1,
            _ => break,
        }
    }
    (attributes, end + 1)
}

fn find_unknown_base(
    tokens: &[Token],
    start: usize,
    end: usize,
) -> Option<(String, SourcePosition)> {
    let (mut parentheses, mut angles) = (0i32, 0i32);
    let mut in_base_list = false;
    let mut current: Option<(&str, SourcePosition)> = None;
    let mut found: Option<(String, SourcePosition)> = None;
    let mut finish = |current: &mut Option<(&str, SourcePosition)>| {
        if let Some((name, pos)) = current.take() {
            let mut characters = name.chars();
            let interface_like =
                characters.next() == Some('I') && characters.next().is_some_and(char::is_uppercase);
            if !interface_like
                && !matches!(name, "ControllerBase" | "Controller")
                && found.is_none()
            {
                found = Some((name.to_string(), pos));
            }
        }
    };
    for token in tokens.get(start..end).unwrap_or_default() {
        match &token.kind {
            TokenKind::Punct('(') => parentheses += 1,
            TokenKind::Punct(')') => parentheses -= 1,
            TokenKind::Punct('<') => angles += 1,
            TokenKind::Punct('>') => angles -= 1,
            TokenKind::Punct(':') if parentheses == 0 && angles == 0 => in_base_list = true,
            TokenKind::Punct(',') if in_base_list && parentheses == 0 && angles == 0 => {
                finish(&mut current)
            }
            TokenKind::Ident(word) if in_base_list && parentheses == 0 && angles == 0 => {
                if word == "where" {
                    break;
                }
                current = Some((word.as_str(), token.source_position()));
            }
            _ => {}
        }
    }
    finish(&mut current);
    found
}

#[derive(Clone, Default)]
struct DetailedPartialClass {
    routes: Vec<DetailedRouteArg>,
    unknown_base: Option<(String, SourcePosition)>,
}

struct DetailedClassScope {
    brace_depth: i64,
    name: String,
    routes: Vec<DetailedRouteArg>,
    unknown_base: Option<(String, SourcePosition)>,
    is_partial: bool,
    not_a_controller: bool,
}

fn extract_controller_endpoints_detailed(
    tokens: &[Token],
    constants: &HashMap<String, String>,
) -> (
    Vec<(Endpoint, Option<UnresolvedKind>)>,
    Vec<(String, Vec<String>)>,
) {
    let (_, parts) = scan_controllers_detailed(tokens, constants, &HashMap::new());
    let (entries, merged_parts) = scan_controllers_detailed(tokens, constants, &parts);
    let mut class_routes: Vec<(String, Vec<String>)> = merged_parts
        .into_iter()
        .filter_map(|(name, part)| {
            let resolved: Vec<String> = part
                .routes
                .into_iter()
                .filter_map(|route| match route {
                    DetailedRouteArg::Resolved(template) => Some(template),
                    _ => None,
                })
                .collect();
            (!resolved.is_empty()).then_some((name, resolved))
        })
        .collect();
    class_routes.sort_by(|a, b| a.0.cmp(&b.0));
    (entries, class_routes)
}

fn scan_controllers_detailed(
    tokens: &[Token],
    constants: &HashMap<String, String>,
    known_parts: &HashMap<String, DetailedPartialClass>,
) -> (
    Vec<(Endpoint, Option<UnresolvedKind>)>,
    HashMap<String, DetailedPartialClass>,
) {
    let mut parts: HashMap<String, DetailedPartialClass> = HashMap::new();
    let mut entries = Vec::new();
    let mut classes: Vec<DetailedClassScope> = Vec::new();
    let mut brace_depth = 0i64;
    let mut pending: Vec<DetailedAttribute> = Vec::new();
    let mut at_member_start = true;
    let mut index = 0;

    while let Some(token) = tokens.get(index) {
        match &token.kind {
            TokenKind::Punct('[') if at_member_start => {
                let current_class = classes.last().map(|cls| cls.name.as_str());
                let (attributes, next) =
                    parse_attribute_list_detailed(tokens, index, constants, current_class);
                pending.extend(attributes);
                index = next.max(index + 1);
                continue;
            }
            TokenKind::Punct('{') => {
                brace_depth += 1;
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Punct('}') => {
                brace_depth -= 1;
                while classes
                    .last()
                    .is_some_and(|class| class.brace_depth > brace_depth)
                {
                    classes.pop();
                }
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Punct(';') => {
                at_member_start = true;
                pending.clear();
            }
            TokenKind::Ident(word) if word == "class" => {
                let Some(TokenKind::Ident(name)) = tokens.get(index + 1).map(|next| &next.kind)
                else {
                    at_member_start = false;
                    index += 1;
                    continue;
                };
                let own_routes: Vec<DetailedRouteArg> = pending
                    .iter()
                    .filter(|attribute| attribute.name == "Route")
                    .map(|attribute| match &attribute.route {
                        DetailedRouteArg::None => DetailedRouteArg::Resolved(String::new()),
                        other => other.clone(),
                    })
                    .collect();
                let modifiers = modifiers_before(tokens, index);
                let generic = matches!(
                    tokens.get(index + 2).map(|next| &next.kind),
                    Some(TokenKind::Punct('<'))
                );
                let not_a_controller = generic
                    || !classes.is_empty()
                    || modifiers.iter().any(|modifier| {
                        matches!(
                            *modifier,
                            "abstract" | "static" | "internal" | "private" | "protected"
                        )
                    });
                let mut cursor = index + 2;
                let mut parentheses = 0i32;
                while let Some(next) = tokens.get(cursor) {
                    match next.kind {
                        TokenKind::Punct('(') => parentheses += 1,
                        TokenKind::Punct(')') => parentheses -= 1,
                        TokenKind::Punct('{' | ';') if parentheses <= 0 => break,
                        _ => {}
                    }
                    cursor += 1;
                }
                let own_unknown_base = find_unknown_base(tokens, index + 2, cursor);
                let partial = modifiers.contains(&"partial");
                let entry = parts.entry(name.clone()).or_default();
                entry.routes.extend(own_routes.iter().cloned());
                if entry.unknown_base.is_none() {
                    entry.unknown_base = own_unknown_base.clone();
                }
                let (routes, unknown_base) = if partial {
                    known_parts.get(name).map_or_else(
                        || (own_routes, own_unknown_base),
                        |known| (known.routes.clone(), known.unknown_base.clone()),
                    )
                } else {
                    (own_routes, own_unknown_base)
                };
                pending.clear();
                at_member_start = true;
                if matches!(
                    tokens.get(cursor).map(|next| &next.kind),
                    Some(TokenKind::Punct('{'))
                ) {
                    brace_depth += 1;
                    classes.push(DetailedClassScope {
                        brace_depth,
                        name: name.clone(),
                        routes,
                        unknown_base,
                        is_partial: partial,
                        not_a_controller,
                    });
                    cursor += 1;
                }
                index = cursor;
                continue;
            }
            _ => {
                if at_member_start
                    && let Some(class) = classes
                        .last()
                        .filter(|class| class.brace_depth == brace_depth && !class.not_a_controller)
                    && let Some(method) = find_method(tokens, index)
                    && let Some(Token {
                        kind: TokenKind::Ident(action),
                        line,
                        ..
                    }) = tokens.get(method.name_index)
                    && is_detailed_action(class, &method, action)
                {
                    add_method_endpoints_detailed(&mut entries, class, action, *line, &pending);
                    pending.clear();
                }
                at_member_start = false;
            }
        }
        index += 1;
    }
    (entries, parts)
}

fn is_detailed_action(class: &DetailedClassScope, method: &Method, name: &str) -> bool {
    method.modifiers.contains(&"public")
        && !method.modifiers.contains(&"static")
        && !method.modifiers.contains(&"abstract")
        && !method.generic
        && name != class.name
        && !NOT_ACTION_NAMES.contains(&name)
}

fn strip_expr_placeholders(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{__expr:") {
        out.push_str(rest.get(..start).unwrap_or_default());
        if let Some(close) = rest.get(start..).and_then(|tail| tail.find('}')) {
            rest = rest.get(start + close + 1..).unwrap_or_default();
        } else {
            break;
        }
    }
    out.push_str(rest);
    out.split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

fn combine_detailed_routes(
    class_route: &DetailedRouteArg,
    method_route: &DetailedRouteArg,
    unknown_base: Option<&(String, SourcePosition)>,
    is_partial_without_route: bool,
    class_name: &str,
    controller: &str,
    route_action: &str,
) -> (String, bool, Option<UnresolvedKind>) {
    let method_overrides_class = match method_route {
        DetailedRouteArg::Resolved(m) => m.starts_with('/') || m.starts_with("~/"),
        DetailedRouteArg::Unresolved { expr_template, .. } => {
            expr_template.starts_with('/') || expr_template.starts_with("~/")
        }
        DetailedRouteArg::None => false,
    };

    if method_overrides_class {
        return match method_route {
            DetailedRouteArg::Resolved(m) => (
                combine_templates(None, m, controller, route_action),
                false,
                None,
            ),
            DetailedRouteArg::Unresolved {
                expr_template,
                ident_positions,
            } => {
                let combined_expr =
                    combine_templates(None, expr_template, controller, route_action);
                let partial = strip_expr_placeholders(&combined_expr);
                let kind = (!ident_positions.is_empty()).then(|| UnresolvedKind::NonLiteralExpr {
                    expr_template: combined_expr,
                    ident_positions: ident_positions.clone(),
                });
                (partial, true, kind)
            }
            DetailedRouteArg::None => (String::new(), true, None),
        };
    }

    if matches!(class_route, DetailedRouteArg::None) {
        if let Some((base_type_name, base_type_pos)) = unknown_base {
            return match method_route {
                DetailedRouteArg::Resolved(m) => {
                    let method_tpl = replace_tokens(m, controller, route_action);
                    let partial = method_tpl.trim_matches('/').to_string();
                    (
                        partial,
                        true,
                        Some(UnresolvedKind::InheritedClassRoute {
                            class_name: class_name.to_string(),
                            base_type_name: base_type_name.clone(),
                            base_type_pos: *base_type_pos,
                            method_template: method_tpl,
                        }),
                    )
                }
                DetailedRouteArg::None => (
                    String::new(),
                    true,
                    Some(UnresolvedKind::InheritedClassRoute {
                        class_name: class_name.to_string(),
                        base_type_name: base_type_name.clone(),
                        base_type_pos: *base_type_pos,
                        method_template: String::new(),
                    }),
                ),
                DetailedRouteArg::Unresolved { expr_template, .. } => {
                    let partial = strip_expr_placeholders(&replace_tokens(
                        expr_template,
                        controller,
                        route_action,
                    ));
                    (partial, true, None)
                }
            };
        }
        if is_partial_without_route {
            let partial = match method_route {
                DetailedRouteArg::Resolved(m) => {
                    combine_templates(None, m, controller, route_action)
                }
                DetailedRouteArg::Unresolved { expr_template, .. } => strip_expr_placeholders(
                    &combine_templates(None, expr_template, controller, route_action),
                ),
                DetailedRouteArg::None => String::new(),
            };
            return (partial, true, None);
        }
    }

    match (class_route, method_route) {
        (DetailedRouteArg::Resolved(c), DetailedRouteArg::Resolved(m)) => (
            combine_templates(Some(c), m, controller, route_action),
            false,
            None,
        ),
        (DetailedRouteArg::Resolved(c), DetailedRouteArg::None) => (
            combine_templates(Some(c), "", controller, route_action),
            false,
            None,
        ),
        (DetailedRouteArg::None, DetailedRouteArg::Resolved(m)) => (
            combine_templates(None, m, controller, route_action),
            false,
            None,
        ),
        (DetailedRouteArg::None, DetailedRouteArg::None) => (String::new(), false, None),
        _ => {
            let mut idents: Vec<(String, SourcePosition)> = Vec::new();
            let class_tpl = match class_route {
                DetailedRouteArg::Resolved(c) => Some(c.clone()),
                DetailedRouteArg::None => None,
                DetailedRouteArg::Unresolved {
                    expr_template,
                    ident_positions,
                } => {
                    if expr_template.is_empty() && ident_positions.is_empty() {
                        return (String::new(), true, None);
                    }
                    idents.extend(ident_positions.iter().cloned());
                    Some(expr_template.clone())
                }
            };
            let method_tpl = match method_route {
                DetailedRouteArg::Resolved(m) => m.clone(),
                DetailedRouteArg::None => String::new(),
                DetailedRouteArg::Unresolved {
                    expr_template,
                    ident_positions,
                } => {
                    if expr_template.is_empty() && ident_positions.is_empty() {
                        return (String::new(), true, None);
                    }
                    let base = idents.len();
                    let mut remapped = expr_template.clone();
                    for (sub_i, item) in ident_positions.iter().cloned().enumerate() {
                        remapped = remapped.replace(
                            &format!("{{__expr:{sub_i}}}"),
                            &format!("{{__swapped:{new_i}}}", new_i = base + sub_i),
                        );
                        idents.push(item);
                    }
                    for new_i in base..idents.len() {
                        remapped = remapped.replace(
                            &format!("{{__swapped:{new_i}}}"),
                            &format!("{{__expr:{new_i}}}"),
                        );
                    }
                    remapped
                }
            };
            let combined_expr =
                combine_templates(class_tpl.as_deref(), &method_tpl, controller, route_action);
            let partial = strip_expr_placeholders(&combined_expr);
            let kind = (!idents.is_empty()).then(|| UnresolvedKind::NonLiteralExpr {
                expr_template: combined_expr,
                ident_positions: idents,
            });
            (partial, true, kind)
        }
    }
}

fn add_method_endpoints_detailed(
    entries: &mut Vec<(Endpoint, Option<UnresolvedKind>)>,
    class: &DetailedClassScope,
    action: &str,
    line: u32,
    attributes: &[DetailedAttribute],
) {
    if attributes
        .iter()
        .any(|attribute| attribute.name == "NonAction")
    {
        return;
    }
    let controller = class
        .name
        .len()
        .checked_sub("Controller".len())
        .and_then(|prefix| Some((class.name.get(..prefix)?, class.name.get(prefix..)?)))
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case("Controller"))
        .map_or(class.name.as_str(), |(prefix, _)| prefix);
    let route_action = attributes
        .iter()
        .find(|attribute| attribute.name == "ActionName")
        .and_then(|attribute| match &attribute.route {
            DetailedRouteArg::Resolved(template) => Some(template.as_str()),
            _ => None,
        })
        .unwrap_or_else(|| action.strip_suffix("Async").unwrap_or(action));

    let verb_attributes: Vec<(Vec<String>, &DetailedAttribute)> = attributes
        .iter()
        .filter_map(|attribute| {
            let verbs = match http_verb(&attribute.name) {
                Some(verb) => vec![verb.to_string()],
                None => attribute.verbs.clone(),
            };
            (!verbs.is_empty()).then_some((verbs, attribute))
        })
        .collect();
    let method_routes: Vec<&DetailedAttribute> = attributes
        .iter()
        .filter(|attribute| attribute.name == "Route")
        .collect();
    let class_routes: Vec<DetailedRouteArg> = if class.routes.is_empty() {
        vec![DetailedRouteArg::None]
    } else {
        class.routes.clone()
    };
    let has_own_template =
        |attribute: &DetailedAttribute| !matches!(attribute.route, DetailedRouteArg::None);
    let plain_verbs: Vec<&String> = verb_attributes
        .iter()
        .filter(|(_, attribute)| !has_own_template(attribute))
        .flat_map(|(verbs, _)| verbs)
        .collect();

    let is_partial_without_route =
        class.routes.is_empty() && class.unknown_base.is_none() && class.is_partial;
    let route_may_be_inherited =
        class.routes.is_empty() && (class.unknown_base.is_some() || class.is_partial);

    let mut push =
        |verb: &str, class_route: &DetailedRouteArg, attribute: Option<&DetailedAttribute>| {
            let method_route = attribute
                .map(|attr| &attr.route)
                .unwrap_or(&DetailedRouteArg::None);
            let has_template = !matches!(method_route, DetailedRouteArg::None);
            if class.routes.is_empty() && !route_may_be_inherited && !has_template {
                return;
            }
            let (route_template, unresolved, kind) = combine_detailed_routes(
                class_route,
                method_route,
                class.unknown_base.as_ref(),
                is_partial_without_route,
                &class.name,
                controller,
                route_action,
            );
            entries.push((
                Endpoint {
                    verb: verb.to_string(),
                    route_template,
                    controller: controller.to_string(),
                    action: action.to_string(),
                    line,
                    unresolved,
                },
                kind,
            ));
        };

    for class_route in &class_routes {
        for (verbs, attribute) in &verb_attributes {
            if has_own_template(attribute) {
                for verb in verbs {
                    push(verb, class_route, Some(attribute));
                }
            }
        }
        if method_routes.is_empty() {
            for verb in &plain_verbs {
                push(verb, class_route, None);
            }
        }
        for route in &method_routes {
            if plain_verbs.is_empty() {
                push("ANY", class_route, Some(route));
            }
            for verb in &plain_verbs {
                push(verb, class_route, Some(route));
            }
        }
        if verb_attributes.is_empty() && method_routes.is_empty() && !class.routes.is_empty() {
            push("ANY", class_route, None);
        }
    }
}

#[derive(Clone, Default)]
struct DetailedGroupState {
    prefix: String,
    unresolved_expr: Option<(String, Vec<(String, SourcePosition)>)>,
    external_helper: Option<(String, SourcePosition)>,
    unknown_unresolved: bool,
    depth: i64,
}

fn parse_map_methods_verbs(argument: &[Token]) -> Vec<String> {
    let mut verbs = Vec::new();
    for (index, token) in argument.iter().enumerate() {
        match &token.kind {
            TokenKind::Str {
                value,
                has_holes: false,
                ..
            } => {
                let v = value.trim().to_ascii_uppercase();
                if !v.is_empty() && !verbs.contains(&v) {
                    verbs.push(v);
                }
            }
            TokenKind::Ident(word) if word == "HttpMethods" => {
                if matches!(
                    argument.get(index + 1).map(|t| &t.kind),
                    Some(TokenKind::Punct('.'))
                ) && let Some(TokenKind::Ident(member)) =
                    argument.get(index + 2).map(|t| &t.kind)
                {
                    let v = member.to_ascii_uppercase();
                    if matches!(
                        v.as_str(),
                        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
                    ) && !verbs.contains(&v)
                    {
                        verbs.push(v);
                    }
                }
            }
            _ => {}
        }
    }
    if verbs.is_empty() {
        vec!["ANY".to_string()]
    } else {
        verbs
    }
}

fn extract_minimal_api_endpoints_detailed(
    tokens: &[Token],
    constants: &HashMap<String, String>,
) -> (
    Vec<(Endpoint, Option<UnresolvedKind>)>,
    Vec<GroupHelperCall>,
) {
    let mut entries = Vec::new();
    let mut group_calls = Vec::new();
    let mut groups: HashMap<String, DetailedGroupState> = HashMap::new();
    let mut locals: HashMap<String, String> = HashMap::new();
    let group_names = group_variable_names(tokens);
    let mut enclosing_helpers: Vec<(i64, String, SourcePosition, String)> = Vec::new();
    let mut depth = 0i64;
    let mut at_statement_start = true;

    for (index, token) in tokens.iter().enumerate() {
        let starts_statement = std::mem::replace(&mut at_statement_start, false);

        if let TokenKind::Punct('(') = token.kind
            && index >= 1
            && let Some(Token {
                kind: TokenKind::Ident(method_name),
                line,
                utf16_col,
                ..
            }) = tokens.get(index - 1)
            && !matches!(
                method_name.as_str(),
                "if" | "for" | "foreach" | "while" | "switch" | "using" | "lock" | "catch"
            )
            && let Some(close) = matching_close(tokens, index)
        {
            let params = tokens.get(index + 1..close).unwrap_or_default();
            for (p_idx, p_tok) in params.iter().enumerate() {
                if let TokenKind::Ident(type_name) = &p_tok.kind
                    && matches!(
                        type_name.as_str(),
                        "RouteGroupBuilder" | "IEndpointRouteBuilder"
                    )
                {
                    let name_offset = if matches!(
                        params.get(p_idx + 1).map(|t| &t.kind),
                        Some(TokenKind::Punct('?'))
                    ) {
                        2
                    } else {
                        1
                    };
                    if let Some(TokenKind::Ident(param_name)) =
                        params.get(p_idx + name_offset).map(|t| &t.kind)
                    {
                        let method_pos = SourcePosition {
                            line: line.saturating_sub(1),
                            character: *utf16_col,
                        };
                        enclosing_helpers.push((
                            depth + 1,
                            method_name.clone(),
                            method_pos,
                            param_name.clone(),
                        ));
                    }
                }
            }
        }

        match token.kind {
            TokenKind::Punct('{') => {
                depth += 1;
                at_statement_start = true;
            }
            TokenKind::Punct('}') => {
                depth -= 1;
                groups.retain(|_, group| group.depth <= depth);
                enclosing_helpers.retain(|(helper_depth, _, _, _)| *helper_depth <= depth);
                at_statement_start = true;
            }
            TokenKind::Punct(';') => at_statement_start = true,
            TokenKind::Punct('>')
                if index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous))
                    .is_some_and(|previous| previous.kind == TokenKind::Punct('=')) =>
            {
                at_statement_start = true;
            }
            _ => {}
        }

        if starts_statement {
            if let (
                Some(TokenKind::Ident(kw)),
                Some(TokenKind::Ident(var_name)),
                Some(TokenKind::Punct('=')),
            ) = (
                tokens.get(index).map(|t| &t.kind),
                tokens.get(index + 1).map(|t| &t.kind),
                tokens.get(index + 2).map(|t| &t.kind),
            ) && matches!(kw.as_str(), "var" | "string")
                && !matches!(
                    tokens.get(index + 3).map(|t| &t.kind),
                    Some(TokenKind::Punct('='))
                )
            {
                let rhs_start = index + 3;
                let rhs_end = find_initializer_end(tokens, rhs_start);
                let rhs = tokens.get(rhs_start..rhs_end).unwrap_or_default();
                if let EvalRoute::Resolved(val) =
                    eval_route_expr(rhs, constants, None, Some(&locals))
                {
                    locals.insert(var_name.clone(), val);
                }
            }

            read_map_statement_detailed(
                tokens,
                index,
                depth,
                constants,
                &locals,
                &group_names,
                &enclosing_helpers,
                &mut groups,
                &mut entries,
                &mut group_calls,
            );
        }
    }

    (entries, group_calls)
}

fn read_map_statement_detailed(
    tokens: &[Token],
    start: usize,
    depth: i64,
    constants: &HashMap<String, String>,
    locals: &HashMap<String, String>,
    group_names: &HashSet<String>,
    enclosing_helpers: &[(i64, String, SourcePosition, String)],
    groups: &mut HashMap<String, DetailedGroupState>,
    entries: &mut Vec<(Endpoint, Option<UnresolvedKind>)>,
    group_calls: &mut Vec<GroupHelperCall>,
) {
    let identifier = |index: usize| match tokens.get(index).map(|token| &token.kind) {
        Some(TokenKind::Ident(word)) => Some(word.as_str()),
        _ => None,
    };
    let is_assign = |index: usize| {
        matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('='))
        )
    };
    let (assigned_to, chain_start) = match (identifier(start), identifier(start + 1)) {
        (Some("var"), Some(variable)) if is_assign(start + 2) => (Some(variable), start + 3),
        (Some(variable), _) if is_assign(start + 1) => (Some(variable), start + 2),
        (Some(_), Some(variable)) if is_assign(start + 2) => (Some(variable), start + 3),
        (Some(_), None)
            if tokens.get(start + 1).map(|token| &token.kind) == Some(&TokenKind::Punct('?'))
                && identifier(start + 2).is_some()
                && is_assign(start + 3) =>
        {
            (identifier(start + 2), start + 4)
        }
        _ => (None, start),
    };
    let Some(root) = identifier(chain_start) else {
        return;
    };

    let mut group = groups.get(root).cloned().unwrap_or_default();
    let mut is_group = groups.contains_key(root);
    if !is_group {
        if let Some((_, helper_name, helper_pos, _)) = enclosing_helpers
            .iter()
            .rev()
            .find(|(_, _, _, param_name)| param_name == root)
        {
            group.external_helper = Some((helper_name.clone(), *helper_pos));
            is_group = true;
        } else if group_names.contains(root) {
            group.unknown_unresolved = true;
        }
    }
    group.depth = depth;
    let mut index = chain_start + 1;
    while matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct('.'))
    ) {
        let Some(method) = identifier(index + 1) else {
            break;
        };
        let call_line = tokens.get(index + 1).map_or(0, |token| token.line);
        index += 2;
        if !matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Punct('('))
        ) {
            continue;
        }
        let Some(close) = matching_close(tokens, index) else {
            break;
        };
        let is_map_methods = method == "MapMethods";
        let single_verb = minimal_api_verb(method);
        if method != "MapGroup" && !is_map_methods && single_verb.is_none() {
            let is_known_builder_fluent = matches!(
                method,
                "RequireAuthorization"
                    | "AllowAnonymous"
                    | "WithName"
                    | "WithTags"
                    | "WithOpenApi"
                    | "WithMetadata"
                    | "WithSummary"
                    | "WithDescription"
                    | "WithDisplayName"
                    | "WithGroupName"
                    | "AddEndpointFilter"
                    | "Produces"
                    | "ProducesProblem"
                    | "ProducesValidationProblem"
                    | "DisableAntiforgery"
                    | "RequireCors"
                    | "RequireRateLimiting"
                    | "CacheOutput"
            );
            if !is_known_builder_fluent {
                let prefix = if group.unknown_unresolved || group.unresolved_expr.is_some() {
                    None
                } else {
                    Some(group.prefix.clone())
                };
                group_calls.push(GroupHelperCall {
                    method_name: method.to_string(),
                    line: call_line,
                    prefix,
                    enclosing_helper: group.external_helper.clone(),
                });
            }
            index = close + 1;
            continue;
        }
        let (arguments, next) = call_arguments(tokens, index);
        index = next;
        let route_arg = eval_detailed_route_argument(&arguments, constants, None, Some(locals));
        if method == "MapGroup" {
            match route_arg {
                DetailedRouteArg::Resolved(template) => {
                    group.prefix = join_templates(&group.prefix, &template);
                    if let Some((expr_tpl, _)) = &mut group.unresolved_expr {
                        *expr_tpl = join_templates(expr_tpl, &template);
                    }
                }
                DetailedRouteArg::Unresolved {
                    expr_template,
                    ident_positions,
                } => {
                    if expr_template.is_empty() && ident_positions.is_empty() {
                        group.unknown_unresolved = true;
                    } else if let Some((existing_tpl, existing_idents)) = &mut group.unresolved_expr
                    {
                        let base = existing_idents.len();
                        let mut remapped = expr_template;
                        for (sub_i, item) in ident_positions.into_iter().enumerate() {
                            remapped = remapped.replace(
                                &format!("{{__expr:{sub_i}}}"),
                                &format!("{{__swapped:{new_i}}}", new_i = base + sub_i),
                            );
                            existing_idents.push(item);
                        }
                        for new_i in base..existing_idents.len() {
                            remapped = remapped.replace(
                                &format!("{{__swapped:{new_i}}}"),
                                &format!("{{__expr:{new_i}}}"),
                            );
                        }
                        *existing_tpl = join_templates(existing_tpl, &remapped);
                    } else {
                        let combined = join_templates(&group.prefix, &expr_template);
                        group.unresolved_expr = Some((combined, ident_positions));
                    }
                }
                DetailedRouteArg::None => group.unknown_unresolved = true,
            }
            is_group = true;
        } else {
            let verbs: Vec<String> = if is_map_methods {
                arguments
                    .get(1)
                    .map(|arg| parse_map_methods_verbs(arg))
                    .unwrap_or_else(|| vec!["ANY".to_string()])
            } else if let Some(verb) = single_verb {
                vec![verb.to_string()]
            } else {
                continue;
            };
            let handler_index = if is_map_methods { 2 } else { 1 };
            let handler = match arguments.get(handler_index) {
                Some(
                    [
                        Token {
                            kind: TokenKind::Ident(name),
                            ..
                        },
                    ],
                ) => name.clone(),
                _ => String::new(),
            };

            let (route_template, unresolved, kind) = if group.unknown_unresolved {
                let partial = match &route_arg {
                    DetailedRouteArg::Resolved(t) => join_templates(&group.prefix, t),
                    DetailedRouteArg::Unresolved { expr_template, .. } => {
                        strip_expr_placeholders(&join_templates(&group.prefix, expr_template))
                    }
                    DetailedRouteArg::None => String::new(),
                };
                (partial, true, None)
            } else if let Some((helper_name, helper_pos)) = &group.external_helper {
                match &route_arg {
                    DetailedRouteArg::Resolved(t) => {
                        let local_template = join_templates(&group.prefix, t);
                        (
                            local_template.clone(),
                            true,
                            Some(UnresolvedKind::ExternalRouteGroup {
                                helper_method_name: helper_name.clone(),
                                helper_method_pos: *helper_pos,
                                local_template,
                            }),
                        )
                    }
                    DetailedRouteArg::Unresolved { expr_template, .. } => {
                        let partial =
                            strip_expr_placeholders(&join_templates(&group.prefix, expr_template));
                        (partial, true, None)
                    }
                    DetailedRouteArg::None => (String::new(), true, None),
                }
            } else {
                match (&group.unresolved_expr, &route_arg) {
                    (None, DetailedRouteArg::Resolved(t)) => {
                        (join_templates(&group.prefix, t), false, None)
                    }
                    (None, DetailedRouteArg::None) => (String::new(), true, None),
                    (
                        None,
                        DetailedRouteArg::Unresolved {
                            expr_template,
                            ident_positions,
                        },
                    ) => {
                        if expr_template.is_empty() && ident_positions.is_empty() {
                            (String::new(), true, None)
                        } else {
                            let combined = join_templates(&group.prefix, expr_template);
                            let partial = strip_expr_placeholders(&combined);
                            (
                                partial,
                                true,
                                Some(UnresolvedKind::NonLiteralExpr {
                                    expr_template: combined,
                                    ident_positions: ident_positions.clone(),
                                }),
                            )
                        }
                    }
                    (Some((grp_tpl, grp_idents)), DetailedRouteArg::Resolved(t)) => {
                        let combined = join_templates(grp_tpl, t);
                        let partial = strip_expr_placeholders(&combined);
                        (
                            partial,
                            true,
                            Some(UnresolvedKind::NonLiteralExpr {
                                expr_template: combined,
                                ident_positions: grp_idents.clone(),
                            }),
                        )
                    }
                    (
                        Some((grp_tpl, grp_idents)),
                        DetailedRouteArg::Unresolved {
                            expr_template,
                            ident_positions,
                        },
                    ) => {
                        if expr_template.is_empty() && ident_positions.is_empty() {
                            (String::new(), true, None)
                        } else {
                            let mut idents = grp_idents.clone();
                            let base = idents.len();
                            let mut remapped = expr_template.clone();
                            for (sub_i, item) in ident_positions.iter().cloned().enumerate() {
                                remapped = remapped.replace(
                                    &format!("{{__expr:{sub_i}}}"),
                                    &format!("{{__swapped:{new_i}}}", new_i = base + sub_i),
                                );
                                idents.push(item);
                            }
                            for new_i in base..idents.len() {
                                remapped = remapped.replace(
                                    &format!("{{__swapped:{new_i}}}"),
                                    &format!("{{__expr:{new_i}}}"),
                                );
                            }
                            let combined = join_templates(grp_tpl, &remapped);
                            let partial = strip_expr_placeholders(&combined);
                            (
                                partial,
                                true,
                                Some(UnresolvedKind::NonLiteralExpr {
                                    expr_template: combined,
                                    ident_positions: idents,
                                }),
                            )
                        }
                    }
                    (Some(_), DetailedRouteArg::None) => (String::new(), true, None),
                }
            };

            for verb in verbs {
                entries.push((
                    Endpoint {
                        verb,
                        route_template: route_template.clone(),
                        controller: String::new(),
                        action: handler.clone(),
                        line: call_line,
                        unresolved,
                    },
                    kind.clone(),
                ));
            }
        }
    }
    if let Some(variable) = assigned_to
        && is_group
    {
        groups.insert(variable.to_string(), group);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{pseudo_random_text, truncations};
    use pretty_assertions::assert_eq;

    // source for the ten controllers: vs-core-api-net11 (working tree on 2026-11-18, file
    // unchanged from HEAD), copied from zed-dotnet-plan/design/fixtures/W0/controllers/. The
    // paths in vs-core-api-net11 are given per test below.
    // VendorSmart.Core.Vendors/Endpoints/VendorsV2Controller.cs
    const VENDORS_V2: &str = include_str!("../fixtures/controllers/VendorsV2Controller.cs");
    // VendorSmart.Core.Vendors/Endpoints/VendorsController.cs
    const VENDORS: &str = include_str!("../fixtures/controllers/VendorsController.cs");
    // VendorSmart.Core.Vendors/Endpoints/CommunityRelationshipsController.cs
    const COMMUNITY_RELATIONSHIPS: &str =
        include_str!("../fixtures/controllers/CommunityRelationshipsController.cs");
    // VendorSmart.Core.CRM/Endpoints/JobController.cs
    const JOB: &str = include_str!("../fixtures/controllers/JobController.cs");
    // VendorSmart.Core.CRM/Endpoints/ProposalsController.cs
    const PROPOSALS: &str = include_str!("../fixtures/controllers/ProposalsController.cs");
    // VendorCoreApi/Controllers/FilesController.cs
    const FILES: &str = include_str!("../fixtures/controllers/FilesController.cs");
    // VendorSmart.Core.Administration/Endpoints/EmailSupressionStatusController.cs
    const EMAIL_SUPPRESSION: &str =
        include_str!("../fixtures/controllers/EmailSupressionStatusController.cs");
    // VendorSmart.Core.Administration/Endpoints/ServiceCategoriesController.cs
    const SERVICE_CATEGORIES: &str =
        include_str!("../fixtures/controllers/AdministrationServiceCategoriesController.cs");
    // VendorSmart.Core.Vetting/Endpoints/ComplianceDocumentsControllerV2.cs
    const COMPLIANCE_DOCUMENTS: &str =
        include_str!("../fixtures/controllers/ComplianceDocumentsControllerV2.cs");
    // VendorSmart.Core.Legacy/Controllers/VendorReportController.cs
    const VENDOR_REPORT: &str = include_str!("../fixtures/controllers/VendorReportController.cs");
    // source: the output of the independent proof implementation in
    // zed-dotnet-plan/design/proof/W0/runner for the ten controllers above, one line per
    // endpoint: file, verb, template, Controller.Action, line
    const EXPECTED: &str = include_str!("../fixtures/controllers.expected.txt");

    // synthetic: zed-dotnet-plan/tools/endpoint-oracle/Controllers.cs, and what ASP.NET Core 11
    // `MapControllers` registers for it (routes.txt there, one line per verb group).
    const PROBE_CONTROLLERS: &str = include_str!("../fixtures/controllers-probe.synthetic.cs");
    const PROBE_ROUTES: &str = include_str!("../fixtures/controllers-probe.routes.txt");

    #[test]
    fn extract_matches_what_aspnet_registers_for_the_probe_controllers() {
        let mut expected: Vec<String> = Vec::new();
        for line in PROBE_ROUTES.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [verbs, route, controller, action] = fields.as_slice() else {
                panic!("bad probe line {line:?}");
            };
            // ASP.NET also routes the actions a class inherits; the scan does not resolve
            // inheritance, so `BaseApiController.Health` (abstract base) is not found under
            // `DerivedController`.
            if *action == "Health" {
                continue;
            }
            for verb in verbs.split('/') {
                expected.push(format!("{verb}\t{route}\t{controller}\t{action}"));
            }
        }
        let mut actual: Vec<String> = extract_endpoints(PROBE_CONTROLLERS)
            .iter()
            .map(|endpoint| {
                format!(
                    "{}\t{}\t{}\t{}",
                    endpoint.verb, endpoint.route_template, endpoint.controller, endpoint.action
                )
            })
            .collect();
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);
    }

    fn summary(endpoints: &[Endpoint]) -> Vec<String> {
        endpoints
            .iter()
            .map(|endpoint| {
                format!(
                    "{} {} {}.{} L{}",
                    endpoint.verb,
                    endpoint.route_template,
                    endpoint.controller,
                    endpoint.action,
                    endpoint.line
                )
            })
            .collect()
    }

    fn found(source: &str) -> Vec<String> {
        summary(&extract_endpoints(source))
    }

    #[test]
    fn extract_class_route_and_absolute_override() {
        assert_eq!(
            found(VENDORS_V2),
            [
                "GET api/v2/vendors VendorsV2.GetVendors L22",
                "GET api/v2/public/vendors VendorsV2.GetVendorSearch L30"
            ]
        );
    }

    #[test]
    fn extract_http_attribute_plus_route_on_the_method() {
        let endpoints = found(JOB);

        assert_eq!(endpoints.len(), 7);
        assert_eq!(endpoints[0], "GET v1/job/sales Job.GetSalesJobs L19");
        assert!(
            endpoints
                .contains(&"PATCH v1/job/{jobId}/deal-owner Job.UpdateDealOwner L39".to_string())
        );
        assert!(endpoints.contains(
            &"DELETE v1/job/{jobId}/deal-owner Job.UnassignJobDealOwner L75".to_string()
        ));
        assert!(
            endpoints
                .contains(&"GET v1/job/{jobId}/status-logs Job.GetJobStatusLogs L30".to_string())
        );
    }

    #[test]
    fn extract_controller_token_and_leading_slash_class_route() {
        let endpoints = found(PROPOSALS);

        assert_eq!(endpoints.len(), 9);
        assert_eq!(
            endpoints[0],
            "GET api/v1/Proposals Proposals.GetByJobId L19"
        );
        assert!(endpoints.contains(
            &"PUT api/v1/vendors/{vendorUuid}/jobs/{jobId:long}/proposal Proposals.UpdateProposal L68".to_string()
        ));
    }

    #[test]
    fn extract_combined_attribute_list() {
        assert!(FILES.contains("[ApiController, Route(\"api/v1/[controller]\")]"));
        let endpoints = found(FILES);

        assert_eq!(endpoints.len(), 3);
        assert!(endpoints.contains(
            &"GET api/v1/Files/{fileId}/download-url Files.DownloadFile L34".to_string()
        ));
    }

    #[test]
    fn extract_controller_without_api_controller_or_base_class() {
        assert_eq!(
            found(EMAIL_SUPPRESSION),
            [
                "POST api/v1/email-suppression-status EmailSupressionStatus.CheckSuppressionStatus L15"
            ]
        );
    }

    #[test]
    fn extract_http_attribute_before_route_attribute() {
        let endpoints = found(COMMUNITY_RELATIONSHIPS);

        assert_eq!(endpoints.len(), 7);
        assert!(endpoints.contains(&"GET api/v1/community-relationships/{uuid} CommunityRelationships.GetCommunityRelationship L35".to_string()));
        assert!(endpoints.contains(&"PUT api/v1/community-relationships/{uuid}/status CommunityRelationships.UpdateCommunityRelationshipStatus L75".to_string()));
    }

    #[test]
    fn extract_two_class_routes_produce_two_endpoints_each() {
        assert_eq!(
            found(SERVICE_CATEGORIES),
            [
                "GET api/v1/administration/service-category/lookup ServiceCategories.Get L16",
                "GET api/v1/administration/service-categories/lookup ServiceCategories.Get L16"
            ]
        );
    }

    #[test]
    fn extract_class_name_taken_from_the_declaration_not_the_file() {
        let endpoints = extract_endpoints(COMPLIANCE_DOCUMENTS);

        assert_eq!(endpoints.len(), 10);
        assert!(
            endpoints
                .iter()
                .all(|endpoint| endpoint.controller == "ComplianceDocuments")
        );
        assert!(summary(&endpoints).contains(
            &"PUT api/v1/compliance-documents/{complianceDocumentId:long}/verification-items/{verificationItemUuid:guid} ComplianceDocuments.UpdateVerificationItem L74".to_string()
        ));
        assert!(COMPLIANCE_DOCUMENTS.contains("/// <summary>"));
    }

    #[test]
    fn extract_largest_real_controller() {
        let endpoints = found(VENDORS);

        assert_eq!(endpoints.len(), 21);
        assert!(endpoints.contains(
            &"GET api/v1/vendors/{id:guid}/management-companies Vendors.GetVendorManagementCompanies L169".to_string()
        ));
        assert!(endpoints.contains(
            &"POST api/v1/vendors/{vendorUuid:guid}/registration Vendors.CompleteVendorRegistration L289".to_string()
        ));
    }

    #[test]
    fn extract_legacy_route_token_with_route_and_post() {
        assert_eq!(
            found(VENDOR_REPORT),
            [
                "GET api/VendorReport VendorReport.Get L22",
                "POST api/VendorReport/Export VendorReport.Export L32"
            ]
        );
    }

    #[test]
    fn extract_every_fixture_controller_equals_the_proof_output() {
        let sources = [
            (
                "AdministrationServiceCategoriesController.cs",
                SERVICE_CATEGORIES,
            ),
            (
                "CommunityRelationshipsController.cs",
                COMMUNITY_RELATIONSHIPS,
            ),
            ("ComplianceDocumentsControllerV2.cs", COMPLIANCE_DOCUMENTS),
            ("EmailSupressionStatusController.cs", EMAIL_SUPPRESSION),
            ("FilesController.cs", FILES),
            ("JobController.cs", JOB),
            ("ProposalsController.cs", PROPOSALS),
            ("VendorReportController.cs", VENDOR_REPORT),
            ("VendorsController.cs", VENDORS),
            ("VendorsV2Controller.cs", VENDORS_V2),
        ];
        let mut total = 0;
        for (file, source) in sources {
            let expected: Vec<String> = EXPECTED
                .lines()
                .filter_map(|line| line.strip_prefix(file)?.strip_prefix(' '))
                .map(|rest| {
                    let mut fields = rest.split(' ');
                    let (verb, template, name, line) = (
                        fields.next().unwrap_or_default(),
                        fields.next().unwrap_or_default(),
                        fields.next().unwrap_or_default(),
                        fields.next().unwrap_or_default(),
                    );
                    format!("{verb} {template} {name} L{line}")
                })
                .collect();
            total += expected.len();
            assert_eq!(found(source), expected, "{file}");
        }
        assert_eq!(total, 64);
    }

    #[test]
    fn extract_ignores_attributes_in_comments_and_strings() {
        // synthetic
        let source = r#"
public class C : ControllerBase
{
    // [HttpGet("a")]
    /* [HttpPost("b")] */
    public string s1 = "[HttpGet(\"c\")]";
    public string s2 = @"[HttpGet(""d"")]";
    public string s3 = $"[HttpGet(\"e\")] {Name("x")}";
    public string s4 = """[HttpGet("f")]""";
    public string s5 = $@"[HttpGet(""g"")] {x}";
#if DEBUG
    [HttpGet("real1")]
    public IActionResult A() => Ok();
#else
    [HttpGet("real2")]
    public IActionResult B() => Ok();
#endif
}
"#;
        assert_eq!(found(source), ["GET real1 C.A L13", "GET real2 C.B L16"]);
    }

    #[test]
    fn extract_handles_string_forms_and_char_literals_in_arguments() {
        // synthetic
        let source = "public class C : ControllerBase\n{\n\
            char quote = '\"';\n\
            [HttpGet(@\"a\"\"b\")] public void V() {}\n\
            [HttpGet(\"\"\"raw\"\"\")] public void R() {}\n\
            [HttpGet(\"tab\\t\")] public void T() {}\n\
            [HttpGet('c')] public void Ch() {}\n\
            [HttpGet(\"z\")] public void Z() {}\n}\n";
        let endpoints = extract_endpoints(source);

        assert_eq!(
            endpoints
                .iter()
                .map(|endpoint| (
                    endpoint.action.as_str(),
                    endpoint.route_template.as_str(),
                    endpoint.unresolved
                ))
                .collect::<Vec<_>>(),
            [
                ("V", "a\"b", false),
                ("R", "raw", false),
                ("T", "tab\t", false),
                ("Ch", "", true),
                ("Z", "z", false)
            ]
        );
    }

    #[test]
    fn extract_action_token_and_route_only_methods() {
        // synthetic
        let source = r#"
[Route("api/[controller]")]
public class ItemsController : ControllerBase
{
    [Route("[action]")] public IActionResult Index() => Ok();
    [HttpGet("x")] [Route("y")] public IActionResult Both() => Ok();
    [HttpGet] [HttpPost] [Route("z")] public IActionResult Multi() => Ok();
    [NonAction] [HttpGet("skip")] public IActionResult Skipped() => Ok();
    [HttpGet("~/abs")] public IActionResult Abs() => Ok();
    [HttpGet("/abs2/[action]")] public IActionResult Abs2() => Ok();
    [HttpGet] public IActionResult Silent() => Ok();
    [HttpDelete("{id}")] public async Task<ActionResult<List<Item>>> Remove(int id) => Ok();
    [HttpPut("g")] public Task Generic<T>(T value) => Task.CompletedTask;
    [HttpGet("t")] public (int, int) Tuple() => (1, 2);
    [HttpGet("prop")] public int Property { get; set; }
}

[Route("")]
public class RootController : ControllerBase
{
    [HttpGet("p")] public IActionResult P() => Ok();
    [HttpGet] public IActionResult Home() => Ok();
}
"#;
        let endpoints = found(source);
        assert_eq!(
            endpoints,
            [
                "ANY api/Items/Index Items.Index L5",
                "GET api/Items/x Items.Both L6",
                "ANY api/Items/y Items.Both L6",
                "GET api/Items/z Items.Multi L7",
                "POST api/Items/z Items.Multi L7",
                "GET abs Items.Abs L9",
                "GET abs2/Abs2 Items.Abs2 L10",
                "GET api/Items Items.Silent L11",
                "DELETE api/Items/{id} Items.Remove L12",
                "GET api/Items/t Items.Tuple L14",
                "GET p Root.P L21",
                "GET  Root.Home L22",
            ]
        );
    }

    #[test]
    fn extract_nested_and_multiple_classes_in_one_file() {
        // synthetic
        let source = r#"
namespace N
{
    public class AController : ControllerBase
    {
        [HttpGet("a")] public string A() { var s = "}}}"; return s; }
        public class Nested
        {
            [HttpGet("n")] public void M() { }
        }
        [HttpGet("a2")] public string A2() => "{";
    }

    public class BController : ControllerBase
    {
        [HttpGet("b")] public void B() { }
    }
}
"#;
        assert_eq!(
            found(source),
            ["GET a A.A L6", "GET a2 A.A2 L11", "GET b B.B L16"]
        );
    }

    #[test]
    fn extract_unresolved_route_argument_is_flagged() {
        // synthetic
        let source = r#"
public class C : ControllerBase
{
    [HttpGet(Routes.Item)] public void A() { }
    [HttpGet("a" + "b")] public void B() { }
    [HttpPost(Name = "named")] public void Named() { } // no template, no class route: nothing registered
    [HttpPut(template: "t")] public void Keyword() { }
}
[Route(Constants.Base)]
public class DController : ControllerBase
{
    [HttpGet("x")] public void X() { }
}
"#;
        let endpoints = extract_endpoints(source);
        let flat: Vec<(&str, &str, bool)> = endpoints
            .iter()
            .map(|endpoint| {
                (
                    endpoint.action.as_str(),
                    endpoint.route_template.as_str(),
                    endpoint.unresolved,
                )
            })
            .collect();
        assert_eq!(
            flat,
            [
                ("A", "", true),
                ("B", "", true),
                ("Keyword", "t", false),
                ("X", "", true)
            ]
        );
    }

    #[test]
    fn extract_interpolated_strings_with_holes_are_unresolved() {
        // synthetic: only a plain string literal is a known route (design D6)
        let source = r##"
public class AController : ControllerBase
{
    [HttpGet($"api/{Constants.Version}/x")] public void Hole() { }
    [HttpGet($"literal-{{brace}}")] public void EscapedBraces() { }
    [HttpGet($@"v/{Version}")] public void VerbatimHole() { }
    [Route($$"""api/{{Version}}/raw""")] public void RawHole() { }
    [HttpGet($$"""api/{single}/raw""")] public void RawLiteralBraces() { }
    [HttpGet($"""api/{Version}""")] public void RawSingleDollarHole() { }
    [HttpGet("plain/{id}")] public void NotInterpolated() { }
    [HttpGet(Template = $"t/{x}")] public void NamedHole() { }
}
"##;
        let endpoints = extract_endpoints(source);
        let flat: Vec<(&str, &str, bool)> = endpoints
            .iter()
            .map(|endpoint| {
                (
                    endpoint.action.as_str(),
                    endpoint.route_template.as_str(),
                    endpoint.unresolved,
                )
            })
            .collect();
        assert_eq!(
            flat,
            [
                ("Hole", "", true),
                ("EscapedBraces", "literal-{brace}", false),
                ("VerbatimHole", "", true),
                ("RawHole", "", true),
                ("RawLiteralBraces", "api/{single}/raw", false),
                ("RawSingleDollarHole", "", true),
                ("NotInterpolated", "plain/{id}", false),
                ("NamedHole", "", true),
            ]
        );
        let minimal = extract_endpoints("app.MapGet($\"/dyn/{x}\", () => 1);");
        assert_eq!(minimal.len(), 1);
        assert!(minimal[0].unresolved);
        assert_eq!(minimal[0].route_template, "");
    }

    #[test]
    fn extract_survives_character_literals_and_nested_strings_inside_interpolation_holes() {
        // synthetic: each hole holds a `"`, `{` or `}` that must not end the string early
        let holes = [
            r#"$"{string.Join('"', xs)}""#,
            r#"$"{(b ? '{' : 'x')}""#,
            r#"$"{(b ? '}' : 'x')}""#,
            r#"$"{Format(@"a ""quoted"" {brace}")}""#,
            r#"$"{Format("""raw " { text""")}""#,
            r#"$"{Format($"inner {Deep("x")} {{}}")}""#,
            r#"$"{Format('\'')}""#,
        ];
        for hole in holes {
            let source = format!(
                "public class XController : ControllerBase {{ private string A(string[] xs) => {hole}; \
                 [HttpGet(\"one\")] public IActionResult One() => Ok(); \
                 [HttpGet(\"two\")] public IActionResult Two() => Ok(); }}"
            );
            assert_eq!(
                found(&source),
                ["GET one X.One L1", "GET two X.Two L1"],
                "{hole}"
            );
        }
    }

    #[test]
    fn extract_trims_slashes_at_both_ends_of_an_absolute_route() {
        // synthetic; ASP.NET reports `api/public` for `[HttpGet("/api/public/")]`
        let source = r#"
[Route("api/x")]
public class AController : ControllerBase
{
    [HttpGet("/api/public/")] public void Slash() { }
    [HttpGet("~/api/home/")] public void Tilde() { }
    [HttpGet("tail/")] public void Relative() { }
}
"#;
        assert_eq!(
            found(source),
            [
                "GET api/public A.Slash L5",
                "GET api/home A.Tilde L6",
                "GET api/x/tail A.Relative L7"
            ]
        );
    }

    #[test]
    fn extract_reads_attribute_lists_with_generic_attributes() {
        // synthetic; `[ProducesResponseType<int>(200), HttpGet("g")]` is one attribute list in
        // ASP.NET 7+
        let source = r#"
[Route("api")]
public class AController : ControllerBase
{
    [ProducesResponseType<int>(200), HttpGet("g")] public void A() { }
    [ProducesResponseType<Dictionary<string, int>>(200)]
    [HttpPost("p")]
    public void B() { }
}
"#;
        assert_eq!(found(source), ["GET api/g A.A L5", "POST api/p A.B L8"]);
    }

    #[test]
    fn extract_action_token_drops_the_async_suffix_and_follows_action_name() {
        // synthetic; the routes were taken from a real ASP.NET Core app (11.0) with the same
        // controller (zed-dotnet-plan/reports/W0-round2/aspnet-probe)
        let source = r#"
[Route("api/[controller]/[action]")]
public class ThingsController : ControllerBase
{
    [HttpGet] public Task<IActionResult> ListAsync() => null;
    [HttpGet] public IActionResult Plain() => null;
    [HttpGet, ActionName("renamed")] public IActionResult Original() => null;
    [HttpGet] public Task<IActionResult> Async() => null;
}
"#;
        let endpoints = extract_endpoints(source);
        let routes: Vec<(&str, &str)> = endpoints
            .iter()
            .map(|endpoint| (endpoint.action.as_str(), endpoint.route_template.as_str()))
            .collect();
        assert_eq!(
            routes,
            [
                ("ListAsync", "api/Things/List"),
                ("Plain", "api/Things/Plain"),
                ("Original", "api/Things/renamed"),
                ("Async", "api/Things"),
            ]
        );
    }

    #[test]
    fn extract_deeply_nested_interpolations_do_not_overflow_the_stack() {
        // synthetic
        let source = "$\"{".repeat(100_000);
        assert_eq!(extract_endpoints(&source), Vec::new());
        let with_attribute = format!(
            "public class AController {{ string S = {}\"x\"{}; [HttpGet(\"a\")] public void M() {{ }} }}",
            "$\"{".repeat(100),
            "}\"".repeat(100)
        );
        assert_eq!(found(&with_attribute).len(), 1);
    }

    #[test]
    fn extract_unclosed_calls_cost_linear_time() {
        // synthetic: every call is unclosed, so a scan to the end of the file per call is quadratic
        let source = "a.MapGet(;\n".repeat(40_000);
        assert_eq!(extract_endpoints(&source), Vec::new());
        let nested = "a.MapGet(\n".repeat(40_000);
        assert_eq!(extract_endpoints(&nested), Vec::new());
    }

    #[test]
    fn extract_minimal_api_calls_best_effort() {
        // synthetic: the repo has no minimal API to take a real fixture from
        let source = r#"
app.MapGet("/ping", Ping);
var g = app.MapGroup("/api");
g.MapPost("/x", H);
app.MapGroup("/v1").MapDelete("/y/{id:int}", (int id) => Results.Ok());
var nested = g.MapGroup("/inner").RequireAuthorization();
nested.MapPut("z", Handlers.Z);
g.MapPatch(Routes.R, Q);
static void Map(WebApplication app)
{
    var group = app.MapGroup("api/v2");
    group.MapGet("items/{id}", GetItem).WithName("GetItem");
}
"#;
        assert_eq!(
            summary(&extract_endpoints(source)),
            [
                "GET ping .Ping L2",
                "POST api/x .H L4",
                "DELETE v1/y/{id:int} . L5",
                "PUT api/inner/z . L7",
                "PATCH  .Q L8",
                "GET api/v2/items/{id} .GetItem L12",
            ]
        );
    }

    #[test]
    fn extract_never_panics_on_truncated_and_garbage_input() {
        let garbage = [
            "[",
            "[[[[",
            "class",
            "class X(",
            "[Route(\"",
            "\"\"\"",
            "[HttpGet(",
            "@\"",
            "/*",
            "}}}}",
            "class A { [HttpGet( ",
            "$\"{",
            "'",
            "\u{feff}",
            "[return:",
            "class A { [HttpGet] public (",
            "x = app.MapGroup(",
            "app.MapGet(",
        ];
        for text in garbage {
            let _ = extract_endpoints(text);
        }
        for truncated in truncations(VENDORS, 37) {
            let _ = extract_endpoints(truncated);
        }
        for seed in 0..5 {
            let _ = extract_endpoints(&pseudo_random_text(10_000, seed));
        }
    }

    #[test]
    fn extract_detailed_folds_intra_file_constants_interpolations_concat_and_nameof() {
        let source = r#"
public static class ApiRoutes
{
    public const string Prefix = "api/v2";
    public static readonly string Sub = Prefix + "/orders";
}

[Route($"{ApiRoutes.Sub}/[controller]")]
public class OrdersController : ControllerBase
{
    private const string Suffix = "details";

    [HttpGet(Suffix + "/" + nameof(GetDetails))]
    public void GetDetails() { }
}
"#;
        let out = extract_endpoints_detailed(source);
        assert!(out.unresolved_sites.is_empty());
        assert_eq!(out.endpoints.len(), 1);
        assert_eq!(
            out.endpoints[0].route_template,
            "api/v2/orders/Orders/details/GetDetails"
        );
        assert!(!out.endpoints[0].unresolved);
    }

    #[test]
    fn extract_detailed_emits_non_literal_inherited_and_external_group_sites() {
        let source = r#"
[Route($"api/{ExternalConst.Version}/[controller]")]
public class ItemsController : ControllerBase
{
    [HttpGet("list")]
    public void List() { }
}

public class DerivedController : BaseApiController
{
    [HttpPost("create")]
    public void Create() { }
}

public static class OrdersEndpoints
{
    public static void MapOrders(this RouteGroupBuilder group)
    {
        group.MapGet("/pending", GetPending);
        group.MapMethods("/search", new[] { "POST", " custom " }, Search);
    }

    public static void Configure(WebApplication app)
    {
        var g = app.MapGroup("/api/orders");
        g.MapOrders();
    }
}
"#;
        let out = extract_endpoints_detailed(source);
        assert_eq!(out.endpoints.len(), 5);
        assert_eq!(out.unresolved_sites.len(), 5);

        let items = &out.endpoints[0];
        assert_eq!(items.route_template, "api/Items/list");
        assert!(items.unresolved);

        let derived = &out.endpoints[1];
        assert_eq!(derived.route_template, "create");
        assert!(derived.unresolved);

        let methods: Vec<(&str, &str)> = out
            .endpoints
            .iter()
            .skip(2)
            .map(|e| (e.verb.as_str(), e.route_template.as_str()))
            .collect();
        assert_eq!(
            methods,
            [("GET", "pending"), ("POST", "search"), ("CUSTOM", "search"),]
        );
        assert_eq!(out.group_calls.len(), 1);
        assert_eq!(out.group_calls[0].method_name, "MapOrders");
        assert_eq!(out.group_calls[0].prefix.as_deref(), Some("api/orders"));
    }

    #[test]
    fn parse_constant_from_hover_and_initializer_handles_common_roslyn_formats() {
        let hover = "```csharp\npublic const string BaseRoute = \"api/v1/tickets\";\n```";
        assert_eq!(
            parse_constant_from_hover(hover).as_deref(),
            Some("api/v1/tickets")
        );

        let source = "namespace X;\npublic static class R {\n    public static readonly string Path = \"api/\" + \"vendors\";\n}\n";
        assert_eq!(
            extract_constant_initializer(source, 2, "Path").as_deref(),
            Some("api/vendors")
        );
    }
}
