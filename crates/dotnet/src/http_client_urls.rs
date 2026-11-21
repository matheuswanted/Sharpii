use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::route_template::InterpolatedSegment;

/// An HTTP client URL string (or route constant/helper literal) discovered in C# source code,
/// with exact UTF-8 byte ranges in the original source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpClientUrl {
    pub byte_range: Range<usize>,
    pub hole_ranges: Vec<Range<usize>>,
    pub verb: Option<String>,
    pub segments: Vec<InterpolatedSegment>,
    pub is_client_call: bool,
}

/// Scans C# source text for HTTP client calls (`GetAsync`, `PostAsJsonAsync`, `PutAsJsonAsync`,
/// `PatchAsync`, `DeleteAsync`, `new HttpRequestMessage(...)`, `RequestUri = new Uri(...)`, etc.)
/// as well as file-local route constants and URL-building helper literals.
///
/// Never panics on arbitrary or truncated UTF-8 input. All byte ranges are valid UTF-8 boundaries
/// in `source` (including when `source` starts with a UTF-8 BOM).
pub fn extract_http_client_urls(source: &str) -> Vec<HttpClientUrl> {
    let tokens = lex(source);
    let constants = collect_file_constants(&tokens);
    let locals = collect_local_string_bindings(&tokens, &constants);

    let mut results = Vec::new();
    let mut emitted_ranges: HashSet<(usize, usize)> = HashSet::new();

    // Pass 1: HTTP client calls (highest priority; carry verb & is_client_call = true).
    collect_client_calls(
        &tokens,
        &constants,
        &locals,
        &mut results,
        &mut emitted_ranges,
    );

    // Pass 2: File-local route constants and URL helper literals (`is_client_call = false`).
    collect_route_literals(
        &tokens,
        &constants,
        &locals,
        &mut results,
        &mut emitted_ranges,
    );

    results.sort_by_key(|item| (item.byte_range.start, item.byte_range.end));
    results
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RawStringPiece {
    Text(String),
    Hole {
        expr_text: String,
        byte_range: Range<usize>,
    },
}

#[derive(Debug, Clone)]
enum TokenKind {
    Ident(String),
    Str {
        content_range: Range<usize>,
        pieces: Vec<RawStringPiece>,
    },
    Char,
    Punct(char),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    byte_range: Range<usize>,
    partner: Option<usize>,
}

const MAX_STRING_NESTING: usize = 32;

fn lex(source: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        source,
        pos: 0,
        tokens: Vec::new(),
        nesting: 0,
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

struct Lexer<'a> {
    source: &'a str,
    pos: usize,
    tokens: Vec<Token>,
    nesting: usize,
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        self.source.get(self.pos..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_nth(&self, index: usize) -> Option<char> {
        self.rest().chars().nth(index)
    }

    fn advance(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.pos += character.len_utf8();
        Some(character)
    }

    fn skip_to_end_of_line(&mut self) {
        while let Some(character) = self.peek() {
            if character == '\n' {
                break;
            }
            self.advance();
        }
    }

    fn skip_block_comment(&mut self) {
        self.advance();
        self.advance();
        while let Some(character) = self.peek() {
            if character == '*' && self.peek_nth(1) == Some('/') {
                self.advance();
                self.advance();
                return;
            }
            self.advance();
        }
    }

    fn skip_char_literal(&mut self) {
        self.advance();
        while let Some(character) = self.peek() {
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

    fn run(&mut self) {
        let mut at_line_start = true;
        if self.peek() == Some('\u{feff}') {
            self.advance();
        }
        while let Some(character) = self.peek() {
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
            } else if character == '/' && self.peek_nth(1) == Some('/') {
                self.skip_to_end_of_line();
            } else if character == '/' && self.peek_nth(1) == Some('*') {
                self.skip_block_comment();
            } else if self.string_start().is_some() {
                self.read_string();
            } else if character == '\'' {
                let start = self.pos;
                self.skip_char_literal();
                let end = self.pos;
                self.tokens.push(Token {
                    kind: TokenKind::Char,
                    byte_range: start..end,
                    partner: None,
                });
            } else if character.is_alphanumeric() || character == '_' || character == '@' {
                self.read_identifier();
            } else {
                let start = self.pos;
                self.advance();
                let end = self.pos;
                self.tokens.push(Token {
                    kind: TokenKind::Punct(character),
                    byte_range: start..end,
                    partner: None,
                });
            }
        }
    }

    fn read_identifier(&mut self) {
        let start = self.pos;
        let mut word = String::new();
        while let Some(character) = self.peek() {
            if character.is_alphanumeric()
                || character == '_'
                || (character == '@' && word.is_empty())
            {
                word.push(character);
                self.advance();
            } else {
                break;
            }
        }
        let end = self.pos;
        let word = word.trim_start_matches('@').to_string();
        self.tokens.push(Token {
            kind: TokenKind::Ident(word),
            byte_range: start..end,
            partner: None,
        });
    }

    /// Returns `(verbatim, dollar_count, prefix_char_count)` if a string literal starts at `pos`.
    fn string_start(&self) -> Option<(bool, usize, usize)> {
        let mut verbatim = false;
        let mut dollars = 0usize;
        for (count, character) in self.rest().chars().enumerate() {
            match character {
                '@' => verbatim = true,
                '$' => dollars += 1,
                '"' => return Some((verbatim, dollars, count)),
                _ => return None,
            }
        }
        None
    }

    fn read_string(&mut self) {
        let token_start = self.pos;
        if let Some((content_range, pieces)) = self.read_string_literal() {
            let token_end = self.pos;
            self.tokens.push(Token {
                kind: TokenKind::Str {
                    content_range,
                    pieces,
                },
                byte_range: token_start..token_end,
                partner: None,
            });
        }
    }

    fn read_string_literal(&mut self) -> Option<(Range<usize>, Vec<RawStringPiece>)> {
        let (verbatim, dollars, prefix_chars) = self.string_start()?;
        for _ in 0..prefix_chars {
            self.advance();
        }
        let mut quotes = 0usize;
        for character in self.rest().chars() {
            if character == '"' {
                quotes += 1;
            } else {
                break;
            }
        }
        if quotes >= 3 && !verbatim {
            for _ in 0..quotes {
                self.advance();
            }
            Some(self.read_raw_string_body(quotes, dollars))
        } else {
            self.advance();
            Some(self.read_string_body(verbatim, dollars > 0))
        }
    }

    fn read_raw_string_body(
        &mut self,
        quotes: usize,
        dollars: usize,
    ) -> (Range<usize>, Vec<RawStringPiece>) {
        let raw_start = self.pos;
        let mut pieces = Vec::new();
        let mut current = String::new();
        let mut raw_end = self.pos;

        while let Some(character) = self.peek() {
            if character == '"' && self.rest().chars().take(quotes).all(|ch| ch == '"') {
                raw_end = self.pos;
                for _ in 0..quotes {
                    self.advance();
                }
                break;
            }
            if dollars > 0 && character == '{' {
                let run_start = self.pos;
                let mut brace_run = 0usize;
                while self.peek() == Some('{') {
                    brace_run += 1;
                    self.advance();
                }
                if brace_run < dollars {
                    for _ in 0..brace_run {
                        current.push('{');
                    }
                } else {
                    for _ in 0..(brace_run - dollars) {
                        current.push('{');
                    }
                    if !current.is_empty() {
                        pieces.push(RawStringPiece::Text(std::mem::take(&mut current)));
                    }
                    let hole_byte_start = run_start + (brace_run - dollars);
                    let expr_start = self.pos;
                    let mut expr_end = self.pos;
                    let mut nested_braces = 0usize;
                    while let Some(inner) = self.peek() {
                        if nested_braces == 0
                            && inner == '}'
                            && self.rest().chars().take(dollars).all(|ch| ch == '}')
                        {
                            expr_end = self.pos;
                            for _ in 0..dollars {
                                self.advance();
                            }
                            break;
                        }
                        if self.string_start().is_some() {
                            self.skip_nested_literal();
                            continue;
                        }
                        match inner {
                            '\'' => {
                                self.skip_char_literal();
                                continue;
                            }
                            '{' => nested_braces += 1,
                            '}' => nested_braces = nested_braces.saturating_sub(1),
                            _ => {}
                        }
                        self.advance();
                        expr_end = self.pos;
                    }
                    let hole_byte_end = self.pos;
                    let raw_expr = self.source.get(expr_start..expr_end).unwrap_or_default();
                    let expr_text = strip_format_specifier(raw_expr).trim().to_string();
                    pieces.push(RawStringPiece::Hole {
                        expr_text,
                        byte_range: hole_byte_start..hole_byte_end,
                    });
                }
                raw_end = self.pos;
                continue;
            }
            current.push(character);
            self.advance();
            raw_end = self.pos;
        }

        if !current.is_empty() {
            pieces.push(RawStringPiece::Text(current));
        }

        // Trim leading/trailing whitespace from raw string content range (multiline raw strings).
        let trimmed_range = trim_byte_range(self.source, raw_start..raw_end);
        // Also trim leading/trailing whitespace from first/last text pieces for raw strings.
        if let Some(RawStringPiece::Text(first)) = pieces.first_mut() {
            *first = first.trim_start().to_string();
        }
        if let Some(RawStringPiece::Text(last)) = pieces.last_mut() {
            *last = last.trim_end().to_string();
        }
        pieces.retain(|piece| !matches!(piece, RawStringPiece::Text(text) if text.is_empty()));

        (trimmed_range, pieces)
    }

    fn read_string_body(
        &mut self,
        verbatim: bool,
        interpolated: bool,
    ) -> (Range<usize>, Vec<RawStringPiece>) {
        let content_start = self.pos;
        let mut content_end = self.pos;
        let mut pieces = Vec::new();
        let mut current = String::new();

        while let Some(character) = self.peek() {
            if interpolated && character == '{' {
                if self.peek_nth(1) == Some('{') {
                    current.push('{');
                    self.advance();
                    self.advance();
                    content_end = self.pos;
                    continue;
                }
                if !current.is_empty() {
                    pieces.push(RawStringPiece::Text(std::mem::take(&mut current)));
                }
                let hole_byte_start = self.pos;
                self.advance(); // consume '{'
                let expr_start = self.pos;
                let mut expr_end = self.pos;
                let mut hole_depth = 1usize;
                while let Some(inner) = self.peek() {
                    if self.string_start().is_some() {
                        self.skip_nested_literal();
                        expr_end = self.pos;
                        continue;
                    }
                    match inner {
                        '\'' => {
                            self.skip_char_literal();
                            expr_end = self.pos;
                            continue;
                        }
                        '{' => {
                            hole_depth += 1;
                            self.advance();
                            expr_end = self.pos;
                        }
                        '}' => {
                            hole_depth -= 1;
                            if hole_depth == 0 {
                                expr_end = self.pos;
                                self.advance(); // consume '}'
                                break;
                            }
                            self.advance();
                            expr_end = self.pos;
                        }
                        _ => {
                            self.advance();
                            expr_end = self.pos;
                        }
                    }
                }
                let hole_byte_end = self.pos;
                let raw_expr = self.source.get(expr_start..expr_end).unwrap_or_default();
                let expr_text = strip_format_specifier(raw_expr).trim().to_string();
                pieces.push(RawStringPiece::Hole {
                    expr_text,
                    byte_range: hole_byte_start..hole_byte_end,
                });
                content_end = self.pos;
                continue;
            }
            if interpolated && character == '}' && self.peek_nth(1) == Some('}') {
                current.push('}');
                self.advance();
                self.advance();
                content_end = self.pos;
                continue;
            }
            if verbatim && character == '"' {
                if self.peek_nth(1) == Some('"') {
                    current.push('"');
                    self.advance();
                    self.advance();
                    content_end = self.pos;
                    continue;
                }
                content_end = self.pos;
                self.advance();
                break;
            }
            if !verbatim && character == '\\' {
                self.advance();
                if let Some(escaped) = self.advance() {
                    current.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        other => other,
                    });
                }
                content_end = self.pos;
                continue;
            }
            if !verbatim && character == '"' {
                content_end = self.pos;
                self.advance();
                break;
            }
            current.push(character);
            self.advance();
            content_end = self.pos;
        }

        if !current.is_empty() {
            pieces.push(RawStringPiece::Text(current));
        }

        (content_start..content_end, pieces)
    }

    fn skip_nested_literal(&mut self) {
        if self.nesting >= MAX_STRING_NESTING {
            if let Some((_, _, prefix_chars)) = self.string_start() {
                for _ in 0..prefix_chars {
                    self.advance();
                }
                self.advance(); // opening quote
                while let Some(character) = self.peek() {
                    self.advance();
                    if character == '\\' {
                        self.advance();
                    } else if character == '"' || character == '\n' {
                        break;
                    }
                }
            }
            return;
        }
        self.nesting += 1;
        let _ = self.read_string_literal();
        self.nesting -= 1;
    }
}

/// Strips a C# interpolation format specifier (`:D`, `:N`) or alignment (`,10`) outside brackets
/// and outside ternary `?:` expressions.
fn strip_format_specifier(expression: &str) -> &str {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut ternary = 0i32;
    let mut in_string = false;
    let mut escaped = false;

    for (byte_index, character) in expression.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            '{' => brace += 1,
            '}' => brace -= 1,
            '?' if paren == 0 && bracket == 0 && brace == 0 => ternary += 1,
            ':' if paren == 0 && bracket == 0 && brace == 0 => {
                if ternary > 0 {
                    ternary -= 1;
                } else {
                    return expression.get(..byte_index).unwrap_or(expression);
                }
            }
            ',' if paren == 0 && bracket == 0 && brace == 0 && ternary == 0 => {
                return expression.get(..byte_index).unwrap_or(expression);
            }
            _ => {}
        }
    }
    expression
}

fn trim_byte_range(source: &str, range: Range<usize>) -> Range<usize> {
    let Some(slice) = source.get(range.clone()) else {
        return range;
    };
    let trimmed_start = slice.trim_start();
    let leading_trimmed = slice.len() - trimmed_start.len();
    let trimmed_both = trimmed_start.trim_end();
    let start = range.start + leading_trimmed;
    let end = start + trimmed_both.len();
    start..end
}

fn token_ident(tokens: &[Token], index: usize) -> Option<&str> {
    match tokens.get(index).map(|token| &token.kind) {
        Some(TokenKind::Ident(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn is_punct(tokens: &[Token], index: usize, wanted: char) -> bool {
    matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct(punct)) if *punct == wanted
    )
}

fn skip_type_arguments(tokens: &[Token], open_index: usize) -> Option<usize> {
    if !is_punct(tokens, open_index, '<') {
        return Some(open_index);
    }
    let mut depth = 0usize;
    let mut index = open_index;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punct('<') => depth += 1,
            TokenKind::Punct('>') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            TokenKind::Punct(';' | '{' | '}' | '(' | ')') => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

fn call_arguments(tokens: &[Token], open_paren: usize) -> Option<(Vec<&[Token]>, usize)> {
    let close = tokens.get(open_paren)?.partner?;
    let inner = tokens.get(open_paren + 1..close).unwrap_or_default();
    let mut arguments = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    while let Some(token) = inner.get(offset) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                if let Some(partner) = token
                    .partner
                    .and_then(|partner| partner.checked_sub(open_paren + 1))
                    .filter(|partner| *partner > offset)
                {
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
    Some((arguments, close + 1))
}

#[derive(Debug, Clone)]
enum ExpandedPiece {
    Text(String),
    Wildcard,
}

#[derive(Debug, Clone)]
struct ConstantValue {
    pieces: Vec<ExpandedPiece>,
}

/// Collects file-local `const string` and `static readonly string` declarations (with fixpoint
/// folding for constants referencing other constants in the same file).
fn collect_file_constants(tokens: &[Token]) -> HashMap<String, ConstantValue> {
    let mut raw_decls: Vec<(String, &[Token])> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let is_const_string = token_ident(tokens, index) == Some("const")
            && token_ident(tokens, index + 1) == Some("string");
        let is_static_readonly_string = (token_ident(tokens, index) == Some("static")
            && token_ident(tokens, index + 1) == Some("readonly")
            && token_ident(tokens, index + 2) == Some("string"))
            || (token_ident(tokens, index) == Some("readonly")
                && token_ident(tokens, index + 1) == Some("static")
                && token_ident(tokens, index + 2) == Some("string"));

        let name_index = if is_const_string {
            Some(index + 2)
        } else if is_static_readonly_string {
            Some(index + 3)
        } else {
            None
        };

        if let Some(name_idx) = name_index
            && let Some(name) = token_ident(tokens, name_idx)
            && is_punct(tokens, name_idx + 1, '=')
            && !is_punct(tokens, name_idx + 2, '=')
        {
            let expr_start = name_idx + 2;
            let expr_end = find_statement_end(tokens, expr_start);
            if expr_end > expr_start {
                raw_decls.push((
                    name.to_string(),
                    tokens.get(expr_start..expr_end).unwrap_or_default(),
                ));
            }
            index = expr_end + 1;
            continue;
        }
        index += 1;
    }

    let mut constants: HashMap<String, ConstantValue> = HashMap::new();
    let empty_locals: HashMap<String, ConstantValue> = HashMap::new();
    for _ in 0..4 {
        let mut changed = false;
        for (name, expr_tokens) in &raw_decls {
            if constants.contains_key(name) {
                continue;
            }
            if let Some((pieces, _)) = eval_url_expression(expr_tokens, &constants, &empty_locals) {
                constants.insert(name.clone(), ConstantValue { pieces });
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    constants
}

/// Collects local `var x = ...;` and `string x = ...;` bindings that evaluate to URL-like
/// expressions, so `client.GetAsync(url)` can resolve a local variable defined right above it.
fn collect_local_string_bindings(
    tokens: &[Token],
    constants: &HashMap<String, ConstantValue>,
) -> HashMap<String, ConstantValue> {
    let mut locals: HashMap<String, ConstantValue> = HashMap::new();
    let mut index = 0;
    while index < tokens.len() {
        let is_local_decl = matches!(token_ident(tokens, index), Some("var" | "string"));
        if is_local_decl
            && let Some(name) = token_ident(tokens, index + 1)
            && is_punct(tokens, index + 2, '=')
            && !is_punct(tokens, index + 3, '=')
        {
            let expr_start = index + 3;
            let expr_end = find_statement_end(tokens, expr_start);
            if expr_end > expr_start {
                let expr_tokens = tokens.get(expr_start..expr_end).unwrap_or_default();
                if let Some((pieces, _)) = eval_url_expression(expr_tokens, constants, &locals) {
                    // Only record if the local is not shadowed ambiguously or overwrite with latest.
                    locals.insert(name.to_string(), ConstantValue { pieces });
                }
            }
            index = expr_end + 1;
            continue;
        }
        index += 1;
    }
    locals
}

fn find_statement_end(tokens: &[Token], start: usize) -> usize {
    let mut index = start;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                if let Some(partner) = token.partner.filter(|partner| *partner > index) {
                    index = partner + 1;
                    continue;
                }
            }
            TokenKind::Punct(';' | '}') => return index,
            _ => {}
        }
        index += 1;
    }
    tokens.len()
}

fn http_client_method_verb(name: &str) -> Option<&'static str> {
    match name {
        "GetAsync" | "GetStringAsync" | "GetStreamAsync" | "GetByteArrayAsync"
        | "GetFromJsonAsync" => Some("GET"),
        "PostAsync" | "PostAsJsonAsync" => Some("POST"),
        "PutAsync" | "PutAsJsonAsync" => Some("PUT"),
        "PatchAsync" | "PatchAsJsonAsync" => Some("PATCH"),
        "DeleteAsync" | "DeleteFromJsonAsync" => Some("DELETE"),
        _ => None,
    }
}

fn parse_http_method_verb(tokens: &[Token]) -> Option<String> {
    // HttpMethod.Get / System.Net.Http.HttpMethod.Post
    if tokens.len() >= 3
        && let Some(TokenKind::Ident(last)) = tokens.last().map(|token| &token.kind)
        && matches!(
            tokens
                .get(tokens.len().saturating_sub(2))
                .map(|token| &token.kind),
            Some(TokenKind::Punct('.'))
        )
        && matches!(
            tokens
                .get(tokens.len().saturating_sub(3))
                .map(|token| &token.kind),
            Some(TokenKind::Ident(owner)) if owner == "HttpMethod"
        )
    {
        return Some(last.to_ascii_uppercase());
    }
    // new HttpMethod("PATCH")
    if token_ident(tokens, 0) == Some("new") {
        let mut cursor = 1;
        while token_ident(tokens, cursor).is_some() && is_punct(tokens, cursor + 1, '.') {
            cursor += 2;
        }
        if token_ident(tokens, cursor) == Some("HttpMethod")
            && is_punct(tokens, cursor + 1, '(')
            && is_punct(tokens, cursor + 3, ')')
            && let Some(Token {
                kind: TokenKind::Str { pieces, .. },
                ..
            }) = tokens.get(cursor + 2)
            && let [RawStringPiece::Text(verb)] = pieces.as_slice()
        {
            return Some(verb.to_ascii_uppercase());
        }
    }
    None
}

/// Unwraps `new Uri(<expr>, ...)` or `requestUri: <expr>` to the inner URL argument tokens.
fn unwrap_uri_expression(mut expr: &[Token]) -> &[Token] {
    // Strip named argument prefix `requestUri:`
    if expr.len() >= 2
        && matches!(
            expr.first().map(|token| &token.kind),
            Some(TokenKind::Ident(_))
        )
        && matches!(
            expr.get(1).map(|token| &token.kind),
            Some(TokenKind::Punct(':'))
        )
    {
        expr = expr.get(2..).unwrap_or_default();
    }
    // Unwrap outer parentheses `(expr)`
    while expr.len() >= 2
        && matches!(
            expr.first().map(|token| &token.kind),
            Some(TokenKind::Punct('('))
        )
        && matches!(
            expr.last().map(|token| &token.kind),
            Some(TokenKind::Punct(')'))
        )
    {
        // Only strip if the first '(' matches the last ')'
        let mut depth = 0i32;
        let mut closes_at_end = true;
        for (offset, token) in expr.iter().enumerate() {
            match token.kind {
                TokenKind::Punct('(') => depth += 1,
                TokenKind::Punct(')') => {
                    depth -= 1;
                    if depth == 0 && offset + 1 < expr.len() {
                        closes_at_end = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if closes_at_end && depth == 0 {
            expr = expr.get(1..expr.len() - 1).unwrap_or_default();
        } else {
            break;
        }
    }
    // Unwrap `new Uri(<inner>, ...)` or `new System.Uri(<inner>, ...)`
    if token_ident(expr, 0) == Some("new") {
        let mut cursor = 1;
        while token_ident(expr, cursor).is_some() && is_punct(expr, cursor + 1, '.') {
            cursor += 2;
        }
        if token_ident(expr, cursor) == Some("Uri")
            && is_punct(expr, cursor + 1, '(')
            && matches!(
                expr.last().map(|token| &token.kind),
                Some(TokenKind::Punct(')'))
            )
        {
            // Extract first argument inside `new Uri(...)`
            let inner = expr.get(cursor + 2..expr.len() - 1).unwrap_or_default();
            let mut depth = 0i32;
            let mut comma = inner.len();
            for (offset, token) in inner.iter().enumerate() {
                match token.kind {
                    TokenKind::Punct('(' | '[' | '{') => depth += 1,
                    TokenKind::Punct(')' | ']' | '}') => depth -= 1,
                    TokenKind::Punct(',') if depth == 0 => {
                        comma = offset;
                        break;
                    }
                    _ => {}
                }
            }
            return unwrap_uri_expression(inner.get(..comma).unwrap_or_default());
        }
    }
    expr
}

fn collect_client_calls(
    tokens: &[Token],
    constants: &HashMap<String, ConstantValue>,
    locals: &HashMap<String, ConstantValue>,
    results: &mut Vec<HttpClientUrl>,
    emitted_ranges: &mut HashSet<(usize, usize)>,
) {
    let mut index = 0;
    while index < tokens.len() {
        // 1. `.GetAsync(...)`, `.PostAsJsonAsync<T>(...)`, etc.
        if is_punct(tokens, index, '.')
            && let Some(method_name) = token_ident(tokens, index + 1)
            && let Some(verb) = http_client_method_verb(method_name)
        {
            let after_type_args = skip_type_arguments(tokens, index + 2);
            if let Some(open_paren) = after_type_args
                && is_punct(tokens, open_paren, '(')
                && let Some((arguments, _)) = call_arguments(tokens, open_paren)
            {
                let url_arg =
                    find_named_arg(&arguments, "requestUri").or_else(|| arguments.first().copied());
                if let Some(arg_tokens) = url_arg {
                    try_emit_url_expr(
                        unwrap_uri_expression(arg_tokens),
                        Some(verb.to_string()),
                        true,
                        constants,
                        locals,
                        results,
                        emitted_ranges,
                    );
                }
            }
        }

        // 2. `new HttpRequestMessage(HttpMethod.<Verb>, <url>)` and/or `{ Method = ..., RequestUri = new Uri(<url>, ...) }`
        if token_ident(tokens, index) == Some("new") {
            let mut cursor = index + 1;
            while token_ident(tokens, cursor).is_some() && is_punct(tokens, cursor + 1, '.') {
                cursor += 2;
            }
            if token_ident(tokens, cursor) == Some("HttpRequestMessage") {
                let mut verb: Option<String> = None;
                let mut after_ctor = cursor + 1;
                if is_punct(tokens, after_ctor, '(')
                    && let Some((arguments, next)) = call_arguments(tokens, after_ctor)
                {
                    if let Some(first) = arguments.first() {
                        verb = parse_http_method_verb(first);
                    }
                    if let Some(second) = arguments.get(1) {
                        try_emit_url_expr(
                            unwrap_uri_expression(second),
                            verb.clone(),
                            true,
                            constants,
                            locals,
                            results,
                            emitted_ranges,
                        );
                    }
                    after_ctor = next;
                }
                if is_punct(tokens, after_ctor, '{')
                    && let Some(close_brace) =
                        tokens.get(after_ctor).and_then(|token| token.partner)
                {
                    let init_tokens = tokens.get(after_ctor + 1..close_brace).unwrap_or_default();
                    let assignments = split_top_level_commas(init_tokens);
                    let mut request_uri_expr: Option<&[Token]> = None;
                    for assignment in assignments {
                        if token_ident(assignment, 0) == Some("Method")
                            && is_punct(assignment, 1, '=')
                            && let Some(rhs) = assignment.get(2..)
                            && let Some(parsed) = parse_http_method_verb(rhs)
                        {
                            verb = Some(parsed);
                        } else if token_ident(assignment, 0) == Some("RequestUri")
                            && is_punct(assignment, 1, '=')
                        {
                            request_uri_expr = assignment.get(2..);
                        }
                    }
                    if let Some(rhs) = request_uri_expr {
                        try_emit_url_expr(
                            unwrap_uri_expression(rhs),
                            verb,
                            true,
                            constants,
                            locals,
                            results,
                            emitted_ranges,
                        );
                    }
                }
            }
        }

        // 3. Standalone `RequestUri = new Uri(<url>, ...)`
        if token_ident(tokens, index) == Some("RequestUri")
            && is_punct(tokens, index + 1, '=')
            && !is_punct(tokens, index + 2, '=')
        {
            let expr_start = index + 2;
            let expr_end = find_expression_end_in_initializer_or_stmt(tokens, expr_start);
            if expr_end > expr_start {
                let rhs = tokens.get(expr_start..expr_end).unwrap_or_default();
                try_emit_url_expr(
                    unwrap_uri_expression(rhs),
                    None,
                    true,
                    constants,
                    locals,
                    results,
                    emitted_ranges,
                );
            }
        }

        index += 1;
    }
}

fn find_named_arg<'a>(arguments: &[&'a [Token]], wanted: &str) -> Option<&'a [Token]> {
    arguments.iter().copied().find(|arg| {
        token_ident(arg, 0).is_some_and(|name| name.eq_ignore_ascii_case(wanted))
            && is_punct(arg, 1, ':')
    })
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    for (offset, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth -= 1,
            TokenKind::Punct(',') if depth == 0 => {
                parts.push(tokens.get(start..offset).unwrap_or_default());
                start = offset + 1;
            }
            _ => {}
        }
    }
    if let Some(last) = tokens.get(start..)
        && !last.is_empty()
    {
        parts.push(last);
    }
    parts
}

fn find_expression_end_in_initializer_or_stmt(tokens: &[Token], start: usize) -> usize {
    let mut index = start;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => {
                if let Some(partner) = token.partner.filter(|partner| *partner > index) {
                    index = partner + 1;
                    continue;
                }
            }
            TokenKind::Punct(';' | ',' | '}') => return index,
            _ => {}
        }
        index += 1;
    }
    tokens.len()
}

/// Collects non-client-call route constants and URL helper literals (`is_client_call = false`):
/// - `const string Name = "...";`
/// - `static readonly string Name = "...";`
/// - `var url = "...";` / `string url = "...";`
/// - `return "...";` / `=> "...";`
/// Explicitly skips attributes (`[...]`), comparisons (`==`, `!=`), WireMock `.WithPath(...)`,
/// and minimal API `.Map*` calls.
fn collect_route_literals(
    tokens: &[Token],
    constants: &HashMap<String, ConstantValue>,
    locals: &HashMap<String, ConstantValue>,
    results: &mut Vec<HttpClientUrl>,
    emitted_ranges: &mut HashSet<(usize, usize)>,
) {
    let excluded_ranges = compute_excluded_token_ranges(tokens);
    let mut index = 0;
    while index < tokens.len() {
        if is_in_excluded_range(&excluded_ranges, index) {
            index += 1;
            continue;
        }

        // `const string Name = <expr>;` / `static readonly string Name = <expr>;` / `var Name = <expr>;` / `string Name = <expr>;`
        let decl_expr_start = if token_ident(tokens, index) == Some("const")
            && token_ident(tokens, index + 1) == Some("string")
            && token_ident(tokens, index + 2).is_some()
            && is_punct(tokens, index + 3, '=')
            && !is_punct(tokens, index + 4, '=')
        {
            Some(index + 4)
        } else if ((token_ident(tokens, index) == Some("static")
            && token_ident(tokens, index + 1) == Some("readonly"))
            || (token_ident(tokens, index) == Some("readonly")
                && token_ident(tokens, index + 1) == Some("static")))
            && token_ident(tokens, index + 2) == Some("string")
            && token_ident(tokens, index + 3).is_some()
            && is_punct(tokens, index + 4, '=')
            && !is_punct(tokens, index + 5, '=')
        {
            Some(index + 5)
        } else if matches!(token_ident(tokens, index), Some("var" | "string"))
            && token_ident(tokens, index + 1).is_some()
            && is_punct(tokens, index + 2, '=')
            && !is_punct(tokens, index + 3, '=')
        {
            Some(index + 3)
        } else if token_ident(tokens, index) == Some("return") {
            Some(index + 1)
        } else if is_punct(tokens, index, '=') && is_punct(tokens, index + 1, '>') {
            Some(index + 2)
        } else {
            None
        };

        if let Some(expr_start) = decl_expr_start {
            let expr_end = find_statement_end(tokens, expr_start);
            if expr_end > expr_start {
                let expr_tokens = tokens.get(expr_start..expr_end).unwrap_or_default();
                // Skip comparisons like `=> e.Source == $"VendorSmart/Vetting/Tickets/{id}"`
                // and skip non-literal-root calls like `=> client.GetAsync(...)` (already handled in pass 1).
                if is_pure_string_url_expr(expr_tokens) {
                    try_emit_url_expr(
                        expr_tokens,
                        None,
                        false,
                        constants,
                        locals,
                        results,
                        emitted_ranges,
                    );
                }
            }
        }

        index += 1;
    }
}

/// Computes token index ranges that must never produce non-client-call URLs:
/// - `[...]` attribute lists
/// - `.WithPath(...)` WireMock calls
/// - `.MapGet/Post/Put/Delete/Patch/Methods/Group(...)` Minimal API calls
fn compute_excluded_token_ranges(tokens: &[Token]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if is_punct(tokens, index, '[')
            && let Some(close) = tokens.get(index).and_then(|token| token.partner)
        {
            ranges.push(index..close + 1);
            index = close + 1;
            continue;
        }
        if is_punct(tokens, index, '.')
            && let Some(method_name) = token_ident(tokens, index + 1)
            && matches!(
                method_name,
                "WithPath"
                    | "MapGet"
                    | "MapPost"
                    | "MapPut"
                    | "MapDelete"
                    | "MapPatch"
                    | "MapMethods"
                    | "MapGroup"
            )
            && let Some(open_paren) = skip_type_arguments(tokens, index + 2)
            && is_punct(tokens, open_paren, '(')
            && let Some(close) = tokens.get(open_paren).and_then(|token| token.partner)
        {
            ranges.push(open_paren..close + 1);
        }
        index += 1;
    }
    ranges
}

fn is_in_excluded_range(ranges: &[Range<usize>], index: usize) -> bool {
    ranges.iter().any(|range| range.contains(&index))
}

/// True when `tokens` is a string literal (or concatenation of strings/identifiers with `+`) and
/// not a comparison (`==`/`!=`) or method call.
fn is_pure_string_url_expr(tokens: &[Token]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let has_string = tokens
        .iter()
        .any(|token| matches!(token.kind, TokenKind::Str { .. }));
    if !has_string {
        return false;
    }
    tokens.iter().all(|token| {
        matches!(
            token.kind,
            TokenKind::Str { .. } | TokenKind::Ident(_) | TokenKind::Punct('+' | '.')
        )
    })
}

fn try_emit_url_expr(
    expr_tokens: &[Token],
    verb: Option<String>,
    is_client_call: bool,
    constants: &HashMap<String, ConstantValue>,
    locals: &HashMap<String, ConstantValue>,
    results: &mut Vec<HttpClientUrl>,
    emitted_ranges: &mut HashSet<(usize, usize)>,
) {
    if expr_tokens.is_empty() {
        return;
    }

    let (byte_range, pieces, hole_ranges) = match expr_tokens {
        // Single string literal
        [
            Token {
                kind:
                    TokenKind::Str {
                        content_range,
                        pieces,
                    },
                ..
            },
        ] => {
            if content_range.start >= content_range.end {
                return;
            }
            let (expanded, holes) = expand_string_pieces(pieces, constants, locals);
            (content_range.clone(), expanded, holes)
        }
        // Bare constant or local identifier (only for HTTP client calls!)
        _ if is_client_call && is_ident_or_member_access(expr_tokens) => {
            let Some(value) = lookup_ident_chain(expr_tokens, constants, locals) else {
                return;
            };
            let Some(first) = expr_tokens.first() else {
                return;
            };
            let Some(last) = expr_tokens.last() else {
                return;
            };
            let byte_range = first.byte_range.start..last.byte_range.end;
            (byte_range, value.pieces.clone(), Vec::new())
        }
        // Concatenation expression (`Route + "/hidden"`, `"api/v1/" + "tickets"`, etc.)
        _ => {
            let Some((pieces, holes)) = eval_url_expression(expr_tokens, constants, locals) else {
                return;
            };
            let Some(first) = expr_tokens.first() else {
                return;
            };
            let Some(last) = expr_tokens.last() else {
                return;
            };
            let byte_range = first.byte_range.start..last.byte_range.end;
            (byte_range, pieces, holes)
        }
    };

    if byte_range.start >= byte_range.end {
        return;
    }

    let Some(segments) = normalize_pieces_to_segments(&pieces) else {
        return;
    };

    // For non-client-call literals (route constants / URL helpers), require at least 2 segments
    // so plain single-word string constants are never matched.
    if !is_client_call && segments.len() < 2 {
        return;
    }

    let key = (byte_range.start, byte_range.end);
    if !emitted_ranges.insert(key) {
        return;
    }

    results.push(HttpClientUrl {
        byte_range,
        hole_ranges,
        verb,
        segments,
        is_client_call,
    });
}

fn is_ident_or_member_access(tokens: &[Token]) -> bool {
    if tokens.is_empty() || tokens.len().is_multiple_of(2) {
        return false;
    }
    for (index, token) in tokens.iter().enumerate() {
        if index % 2 == 0 {
            if !matches!(token.kind, TokenKind::Ident(_)) {
                return false;
            }
        } else if !matches!(token.kind, TokenKind::Punct('.')) {
            return false;
        }
    }
    true
}

fn lookup_ident_chain<'a>(
    tokens: &[Token],
    constants: &'a HashMap<String, ConstantValue>,
    locals: &'a HashMap<String, ConstantValue>,
) -> Option<&'a ConstantValue> {
    let last_name = match tokens.last().map(|token| &token.kind) {
        Some(TokenKind::Ident(name)) => name.as_str(),
        _ => return None,
    };
    if tokens.len() == 1 {
        return locals.get(last_name).or_else(|| constants.get(last_name));
    }
    // Support `this.Route` or `ClassName.Route` for file-local constants.
    constants.get(last_name)
}

fn lookup_expr_text<'a>(
    expr_text: &str,
    constants: &'a HashMap<String, ConstantValue>,
    locals: &'a HashMap<String, ConstantValue>,
) -> Option<&'a ConstantValue> {
    let trimmed = expr_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_simple_ident(trimmed) {
        return locals.get(trimmed).or_else(|| constants.get(trimmed));
    }
    if let Some((owner, member)) = trimmed.rsplit_once('.')
        && is_simple_ident(member)
        && owner
            .split('.')
            .all(|part| part == "this" || is_simple_ident(part))
    {
        return constants.get(member);
    }
    None
}

fn is_simple_ident(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_')
        && chars.all(|character| character.is_alphanumeric() || character == '_')
}

/// True when an interpolation hole at the very start of a URL string looks like a base URL
/// variable (e.g. `baseUrl`, `_baseUri`, `BaseAddress`, `credentials.BaseUrl.TrimEnd('/')`).
fn is_base_url_hole(expr_text: &str) -> bool {
    let trimmed = expr_text.trim();
    // Strip trailing `.TrimEnd(...)` or `()` method calls if present.
    let base = trimmed
        .split(".Trim")
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches("()");
    let last_ident = base
        .rsplit(|character: char| !character.is_alphanumeric() && character != '_')
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .trim_start_matches('_');
    let lower = last_ident.to_ascii_lowercase();
    matches!(lower.as_str(), "host" | "origin" | "url" | "uri")
        || lower.ends_with("baseurl")
        || lower.ends_with("baseuri")
        || lower.ends_with("baseaddress")
        || lower.ends_with("hosturl")
        || lower.ends_with("serverurl")
        || lower.ends_with("apiurl")
        || lower.ends_with("serviceurl")
}

fn expand_string_pieces(
    raw_pieces: &[RawStringPiece],
    constants: &HashMap<String, ConstantValue>,
    locals: &HashMap<String, ConstantValue>,
) -> (Vec<ExpandedPiece>, Vec<Range<usize>>) {
    let mut expanded = Vec::new();
    let mut hole_ranges = Vec::new();

    for (index, piece) in raw_pieces.iter().enumerate() {
        match piece {
            RawStringPiece::Text(text) => expanded.push(ExpandedPiece::Text(text.clone())),
            RawStringPiece::Hole {
                expr_text,
                byte_range,
            } => {
                hole_ranges.push(byte_range.clone());
                if let Some(constant) = lookup_expr_text(expr_text, constants, locals) {
                    expanded.extend(constant.pieces.iter().cloned());
                } else if index == 0 && is_base_url_hole(expr_text) {
                    // Strip leading interpolated base URL (e.g. `$"{baseUrl}/api/v1/tickets"`).
                } else {
                    expanded.push(ExpandedPiece::Wildcard);
                }
            }
        }
    }

    (expanded, hole_ranges)
}

/// Evaluates a string literal or `+`-concatenation expression into expanded pieces and hole ranges.
fn eval_url_expression(
    tokens: &[Token],
    constants: &HashMap<String, ConstantValue>,
    locals: &HashMap<String, ConstantValue>,
) -> Option<(Vec<ExpandedPiece>, Vec<Range<usize>>)> {
    // Split on top-level `+`.
    let mut parts: Vec<&[Token]> = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    for (offset, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth -= 1,
            TokenKind::Punct('+') if depth == 0 => {
                parts.push(tokens.get(start..offset).unwrap_or_default());
                start = offset + 1;
            }
            _ => {}
        }
    }
    if let Some(last) = tokens.get(start..)
        && !last.is_empty()
    {
        parts.push(last);
    }
    if parts.is_empty() {
        return None;
    }

    let mut all_pieces = Vec::new();
    let mut all_holes = Vec::new();
    let mut saw_string_or_known = false;

    for (part_index, part) in parts.iter().enumerate() {
        match part {
            [
                Token {
                    kind: TokenKind::Str { pieces, .. },
                    ..
                },
            ] => {
                saw_string_or_known = true;
                let (expanded, holes) = expand_string_pieces(pieces, constants, locals);
                all_pieces.extend(expanded);
                all_holes.extend(holes);
            }
            _ if is_ident_or_member_access(part) => {
                if let Some(value) = lookup_ident_chain(part, constants, locals) {
                    saw_string_or_known = true;
                    all_pieces.extend(value.pieces.iter().cloned());
                    // Record identifier range as a hole in concatenations so hovering the
                    // constant identifier still preserves C# symbol navigation.
                    if parts.len() > 1
                        && let (Some(first), Some(last)) = (part.first(), part.last())
                    {
                        all_holes.push(first.byte_range.start..last.byte_range.end);
                    }
                } else {
                    let expr_text: String = part
                        .iter()
                        .filter_map(|token| match &token.kind {
                            TokenKind::Ident(name) => Some(name.as_str()),
                            TokenKind::Punct('.') => Some("."),
                            _ => None,
                        })
                        .collect();
                    if part_index == 0 && is_base_url_hole(&expr_text) {
                        // Strip leading base URL variable in `baseUrl + "/api/..."`
                    } else {
                        all_pieces.push(ExpandedPiece::Wildcard);
                    }
                    if let (Some(first), Some(last)) = (part.first(), part.last()) {
                        all_holes.push(first.byte_range.start..last.byte_range.end);
                    }
                }
            }
            _ if parts.len() > 1 => {
                // Dynamic expression operand in a `+` concatenation (e.g. `Guid.NewGuid()`,
                // `id.ToString()`, `Uri.EscapeDataString(q)`).
                all_pieces.push(ExpandedPiece::Wildcard);
                if let (Some(first), Some(last)) = (part.first(), part.last()) {
                    all_holes.push(first.byte_range.start..last.byte_range.end);
                }
            }
            _ => return None,
        }
    }

    if !saw_string_or_known {
        return None;
    }

    Some((all_pieces, all_holes))
}

/// Normalizes expanded URL pieces into path segments:
/// - truncates at `?` or `#` outside `{...}`
/// - strips `scheme://authority`
/// - rejects whitespace in the path
/// - strips leading `~/` or `/` and trailing `/`
/// - rejects empty interior segments (`a//b`) and paths with zero literal segments
fn normalize_pieces_to_segments(pieces: &[ExpandedPiece]) -> Option<Vec<InterpolatedSegment>> {
    // 1. Truncate at `?` or `#` in literal text pieces.
    let mut truncated: Vec<ExpandedPiece> = Vec::new();
    for piece in pieces {
        match piece {
            ExpandedPiece::Text(text) => {
                if let Some(cut) = text.find(['?', '#']) {
                    if let Some(before) = text.get(..cut)
                        && !before.is_empty()
                    {
                        truncated.push(ExpandedPiece::Text(before.to_string()));
                    }
                    break;
                }
                if !text.is_empty() {
                    truncated.push(ExpandedPiece::Text(text.clone()));
                }
            }
            ExpandedPiece::Wildcard => truncated.push(ExpandedPiece::Wildcard),
        }
    }

    // Coalesce adjacent Text pieces so `scheme://` and `~/` detection sees full prefixes.
    let mut coalesced: Vec<ExpandedPiece> = Vec::new();
    for piece in truncated {
        match piece {
            ExpandedPiece::Text(text) => {
                if let Some(ExpandedPiece::Text(previous)) = coalesced.last_mut() {
                    previous.push_str(&text);
                } else {
                    coalesced.push(ExpandedPiece::Text(text));
                }
            }
            ExpandedPiece::Wildcard => coalesced.push(ExpandedPiece::Wildcard),
        }
    }

    // 2. Strip `scheme://authority` if present at the start.
    let mut path_pieces = strip_scheme_and_authority(coalesced)?;

    // 3. Reject whitespace in the path.
    for piece in &path_pieces {
        if let ExpandedPiece::Text(text) = piece
            && text.chars().any(char::is_whitespace)
        {
            return None;
        }
    }

    // 4. Strip leading `~/` or `/` from the first text piece.
    if let Some(ExpandedPiece::Text(first)) = path_pieces.first_mut() {
        if let Some(stripped) = first.strip_prefix("~/") {
            *first = stripped.to_string();
        }
        let trimmed = first.trim_start_matches('/');
        if trimmed.len() != first.len() {
            *first = trimmed.to_string();
        }
    }

    // 5. Strip trailing `/` from the last text piece.
    if let Some(ExpandedPiece::Text(last)) = path_pieces.last_mut() {
        let trimmed = last.trim_end_matches('/');
        if trimmed.len() != last.len() {
            *last = trimmed.to_string();
        }
    }

    path_pieces.retain(|piece| !matches!(piece, ExpandedPiece::Text(text) if text.is_empty()));
    if path_pieces.is_empty() {
        return None;
    }

    // 6. Split on `/` into segments.
    let mut segments: Vec<InterpolatedSegment> = Vec::new();
    let mut current_text = String::new();
    let mut current_has_wildcard = false;
    let mut current_started = false;

    for piece in path_pieces {
        match piece {
            ExpandedPiece::Wildcard => {
                current_has_wildcard = true;
                current_started = true;
            }
            ExpandedPiece::Text(text) => {
                let mut parts = text.split('/').peekable();
                while let Some(part) = parts.next() {
                    if !part.is_empty() {
                        current_text.push_str(part);
                        current_started = true;
                    }
                    if parts.peek().is_some() {
                        // Encountered a `/`: close current segment.
                        if !current_started {
                            // Empty interior segment (`a//b`) — not a valid route path.
                            return None;
                        }
                        if current_has_wildcard {
                            segments.push(InterpolatedSegment::Wildcard);
                        } else {
                            segments.push(InterpolatedSegment::Literal(std::mem::take(
                                &mut current_text,
                            )));
                        }
                        current_text.clear();
                        current_has_wildcard = false;
                        current_started = false;
                    }
                }
            }
        }
    }

    if current_started {
        if current_has_wildcard {
            segments.push(InterpolatedSegment::Wildcard);
        } else {
            segments.push(InterpolatedSegment::Literal(current_text));
        }
    }

    let has_literal = segments
        .iter()
        .any(|segment| matches!(segment, InterpolatedSegment::Literal(_)));
    if segments.is_empty() || !has_literal {
        return None;
    }

    Some(segments)
}

fn strip_scheme_and_authority(pieces: Vec<ExpandedPiece>) -> Option<Vec<ExpandedPiece>> {
    let Some(ExpandedPiece::Text(first)) = pieces.first() else {
        return Some(pieces);
    };
    let Some((scheme, after_scheme)) = first.split_once("://") else {
        return Some(pieces);
    };
    let valid_scheme = !scheme.is_empty()
        && scheme
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character));
    if !valid_scheme {
        return Some(pieces);
    }

    // Find the first `/` after `://` (may be in `after_scheme` or a later text piece if the host
    // itself is interpolated like `https://{host}/api/v1/tickets`).
    if let Some(slash) = after_scheme.find('/') {
        let mut remaining = Vec::with_capacity(pieces.len());
        let tail = after_scheme.get(slash + 1..).unwrap_or_default();
        if !tail.is_empty() {
            remaining.push(ExpandedPiece::Text(tail.to_string()));
        }
        remaining.extend(pieces.into_iter().skip(1));
        return Some(remaining);
    }

    // No `/` in the first text piece: skip authority pieces until a `/` appears.
    let mut iterator = pieces.into_iter().skip(1);
    while let Some(piece) = iterator.next() {
        if let ExpandedPiece::Text(text) = piece
            && let Some(slash) = text.find('/')
        {
            let mut remaining = Vec::new();
            let tail = text.get(slash + 1..).unwrap_or_default();
            if !tail.is_empty() {
                remaining.push(ExpandedPiece::Text(tail.to_string()));
            }
            remaining.extend(iterator);
            return Some(remaining);
        }
    }

    // URL had `scheme://authority` with no path.
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{pseudo_random_text, truncations};
    use pretty_assertions::assert_eq;

    fn lit(value: &str) -> InterpolatedSegment {
        InterpolatedSegment::Literal(value.to_string())
    }

    #[test]
    fn extracts_tickets_test_patterns_with_exact_byte_and_hole_ranges() {
        let source = r#"
public class TicketsTest
{
    public async Task AssignTicket()
    {
        var response = await _client.PutAsJsonAsync($"api/v1/tickets/{ticket.Uuid}/assignment", request);
        var fetched = await _client.GetFromJsonAsync<TicketDto>($"api/v1/tickets/{ticket.Uuid}?includeHistory=true");
    }
}
"#;
        let urls = extract_http_client_urls(source);
        assert_eq!(urls.len(), 2);

        assert_eq!(urls[0].verb.as_deref(), Some("PUT"));
        assert!(urls[0].is_client_call);
        assert_eq!(
            &source[urls[0].byte_range.clone()],
            "api/v1/tickets/{ticket.Uuid}/assignment"
        );
        assert_eq!(urls[0].hole_ranges.len(), 1);
        assert_eq!(&source[urls[0].hole_ranges[0].clone()], "{ticket.Uuid}");
        assert_eq!(
            urls[0].segments,
            [
                lit("api"),
                lit("v1"),
                lit("tickets"),
                InterpolatedSegment::Wildcard,
                lit("assignment"),
            ]
        );

        assert_eq!(urls[1].verb.as_deref(), Some("GET"));
        assert!(urls[1].is_client_call);
        assert_eq!(
            &source[urls[1].byte_range.clone()],
            "api/v1/tickets/{ticket.Uuid}?includeHistory=true"
        );
        assert_eq!(urls[1].hole_ranges.len(), 1);
        assert_eq!(&source[urls[1].hole_ranges[0].clone()], "{ticket.Uuid}");
        assert_eq!(
            urls[1].segments,
            [
                lit("api"),
                lit("v1"),
                lit("tickets"),
                InterpolatedSegment::Wildcard,
            ]
        );
    }

    #[test]
    fn extracts_set_attendee_hidden_test_file_local_const_interpolation_and_bare_const() {
        let source = r#"
public class SetAttendeeHiddenTest
{
    private const string Route = "api/v1/events/attendees";

    public async Task HideAttendee(Guid uuid)
    {
        await _client.PatchAsJsonAsync($"{Route}/{uuid}/hidden", new { Hidden = true });
        await _client.PatchAsJsonAsync(Route, new { Hidden = false });
    }
}
"#;
        let urls = extract_http_client_urls(source);
        assert_eq!(urls.len(), 3);

        // 1. Constant declaration literal (`is_client_call: false`)
        assert_eq!(
            &source[urls[0].byte_range.clone()],
            "api/v1/events/attendees"
        );
        assert_eq!(urls[0].verb, None);
        assert!(!urls[0].is_client_call);
        assert_eq!(
            urls[0].segments,
            [lit("api"), lit("v1"), lit("events"), lit("attendees")]
        );

        // 2. Interpolated string substituting `{Route}`
        assert_eq!(&source[urls[1].byte_range.clone()], "{Route}/{uuid}/hidden");
        assert_eq!(urls[1].verb.as_deref(), Some("PATCH"));
        assert!(urls[1].is_client_call);
        assert_eq!(urls[1].hole_ranges.len(), 2);
        assert_eq!(&source[urls[1].hole_ranges[0].clone()], "{Route}");
        assert_eq!(&source[urls[1].hole_ranges[1].clone()], "{uuid}");
        assert_eq!(
            urls[1].segments,
            [
                lit("api"),
                lit("v1"),
                lit("events"),
                lit("attendees"),
                InterpolatedSegment::Wildcard,
                lit("hidden"),
            ]
        );

        // 3. Bare constant argument `Route`
        assert_eq!(&source[urls[2].byte_range.clone()], "Route");
        assert_eq!(urls[2].verb.as_deref(), Some("PATCH"));
        assert!(urls[2].is_client_call);
        assert!(urls[2].hole_ranges.is_empty());
        assert_eq!(
            urls[2].segments,
            [lit("api"), lit("v1"), lit("events"), lit("attendees")]
        );
    }

    #[test]
    fn extracts_http_request_message_and_request_uri_and_all_client_methods() {
        let source = r#"
public class AuthenticationTest
{
    public async Task AllMethods()
    {
        await _client.GetAsync("/api/v1/auth/me");
        await _client.GetStringAsync("~/api/v1/auth/status/");
        await _client.GetStreamAsync("https://localhost:5001/api/v1/files/download#section");
        await _client.GetByteArrayAsync($"{_baseUrl}/api/v1/files/bytes");
        await _client.PostAsync("api/v1/auth/login", content);
        await _client.PostAsJsonAsync("api/v1/auth/refresh", body);
        await _client.PutAsync("api/v1/auth/password", content);
        await _client.PatchAsync("api/v1/auth/profile", content);
        await _client.DeleteAsync($"api/v1/auth/sessions/{sessionId}");
        await _client.DeleteFromJsonAsync<bool>($"api/v1/auth/tokens/{tokenId}");
        await _client.SendAsync(new HttpRequestMessage(HttpMethod.Post, "api/v1/auth/logout"));
        var request = new HttpRequestMessage
        {
            Method = HttpMethod.Put,
            RequestUri = new Uri("api/v1/auth/mfa", UriKind.Relative)
        };
        request.RequestUri = new Uri("api/v1/auth/fallback", UriKind.Relative);
    }
}
"#;
        let urls = extract_http_client_urls(source);
        let summary: Vec<(Option<&str>, bool, Vec<InterpolatedSegment>)> = urls
            .iter()
            .map(|url| {
                (
                    url.verb.as_deref(),
                    url.is_client_call,
                    url.segments.clone(),
                )
            })
            .collect();

        assert_eq!(
            summary,
            [
                (
                    Some("GET"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("me")]
                ),
                (
                    Some("GET"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("status")]
                ),
                (
                    Some("GET"),
                    true,
                    vec![lit("api"), lit("v1"), lit("files"), lit("download")]
                ),
                (
                    Some("GET"),
                    true,
                    vec![lit("api"), lit("v1"), lit("files"), lit("bytes")]
                ),
                (
                    Some("POST"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("login")]
                ),
                (
                    Some("POST"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("refresh")]
                ),
                (
                    Some("PUT"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("password")]
                ),
                (
                    Some("PATCH"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("profile")]
                ),
                (
                    Some("DELETE"),
                    true,
                    vec![
                        lit("api"),
                        lit("v1"),
                        lit("auth"),
                        lit("sessions"),
                        InterpolatedSegment::Wildcard
                    ],
                ),
                (
                    Some("DELETE"),
                    true,
                    vec![
                        lit("api"),
                        lit("v1"),
                        lit("auth"),
                        lit("tokens"),
                        InterpolatedSegment::Wildcard
                    ],
                ),
                (
                    Some("POST"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("logout")]
                ),
                (
                    Some("PUT"),
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("mfa")]
                ),
                (
                    None,
                    true,
                    vec![lit("api"), lit("v1"), lit("auth"), lit("fallback")]
                ),
            ]
        );
    }

    #[test]
    fn skips_wiremock_with_path_attributes_minimal_api_and_non_http_comparisons() {
        let source = r#"
[Route("api/v1/tickets")]
public class NoiseTest
{
    public void WireMockAndComparisons(Guid id, Event e)
    {
        server.Given(Request.Create().WithPath("/api/v1/external/webhook").UsingPost());
        var matched = e.Source == $"VendorSmart/Vetting/Tickets/{id}";
        app.MapGet("api/v1/health/check", () => "ok");
        var notAUrl = "hello world/not a url";
        const string SingleWord = "Admin";
    }
}
"#;
        let urls = extract_http_client_urls(source);
        assert_eq!(urls, Vec::new());
    }

    #[test]
    fn supports_verbatim_raw_interpolated_and_bom_preserving_exact_byte_offsets() {
        let source = "\u{feff}// café\n\
class T {\n\
    void M(int id) {\n\
        client.GetAsync(@\"api/v1/users\");\n\
        client.PostAsync($@\"api/v1/users/{id}/roles\", null);\n\
        client.PutAsync(@$\"api/v1/users/{id}/claims\", null);\n\
        client.DeleteAsync(\"\"\"api/v1/raw/items\"\"\");\n\
        client.PatchAsync($\"\"\"api/v1/raw/{id}/edit\"\"\", null);\n\
    }\n\
}\n";
        let urls = extract_http_client_urls(source);
        assert_eq!(urls.len(), 5);
        assert_eq!(&source[urls[0].byte_range.clone()], "api/v1/users");
        assert_eq!(
            &source[urls[1].byte_range.clone()],
            "api/v1/users/{id}/roles"
        );
        assert_eq!(&source[urls[1].hole_ranges[0].clone()], "{id}");
        assert_eq!(
            &source[urls[2].byte_range.clone()],
            "api/v1/users/{id}/claims"
        );
        assert_eq!(&source[urls[3].byte_range.clone()], "api/v1/raw/items");
        assert_eq!(&source[urls[4].byte_range.clone()], "api/v1/raw/{id}/edit");
        assert_eq!(&source[urls[4].hole_ranges[0].clone()], "{id}");
    }

    #[test]
    fn supports_concatenation_with_dynamic_expressions_and_helpers() {
        let source = r#"
public class UserAdministrationTest
{
    private static string UserUrl(Guid id) => $"api/v1/users/{id}/roles";

    public async Task Run(Guid id, string q)
    {
        await _client.GetAsync("api/v1/tickets/" + Guid.NewGuid());
        await _client.GetAsync("api/v1/tickets?q=" + Uri.EscapeDataString(q));
    }
}
"#;
        let urls = extract_http_client_urls(source);
        assert_eq!(urls.len(), 3);
        assert!(!urls[0].is_client_call);
        assert_eq!(
            urls[0].segments,
            [
                lit("api"),
                lit("v1"),
                lit("users"),
                InterpolatedSegment::Wildcard,
                lit("roles")
            ]
        );
        assert!(urls[1].is_client_call);
        assert_eq!(urls[1].verb.as_deref(), Some("GET"));
        assert_eq!(
            urls[1].segments,
            [
                lit("api"),
                lit("v1"),
                lit("tickets"),
                InterpolatedSegment::Wildcard
            ]
        );
        assert!(urls[2].is_client_call);
        assert_eq!(urls[2].verb.as_deref(), Some("GET"));
        assert_eq!(urls[2].segments, [lit("api"), lit("v1"), lit("tickets")]);
    }

    #[test]
    fn never_panics_on_truncated_multibyte_or_garbage_input() {
        let sample = "\u{feff}client.GetAsync($\"api/v1/日本語/{x}?a=1\"); // 🚀\nnew HttpRequestMessage(HttpMethod.Post, \"api/v1/x\");";
        for truncated in truncations(sample, 1) {
            let urls = extract_http_client_urls(truncated);
            for url in urls {
                assert!(truncated.is_char_boundary(url.byte_range.start));
                assert!(truncated.is_char_boundary(url.byte_range.end));
                for hole in url.hole_ranges {
                    assert!(truncated.is_char_boundary(hole.start));
                    assert!(truncated.is_char_boundary(hole.end));
                }
            }
        }
        for seed in 0..5 {
            let text = pseudo_random_text(4_000, seed);
            let _ = extract_http_client_urls(&text);
        }
    }
}
