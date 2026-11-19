use std::collections::{HashMap, HashSet};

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

/// Finds attribute-routed controller actions, and, best effort, minimal API `MapGet`-style calls.
///
/// This is a text scan, not a C# parser: comments, preprocessor lines and string contents are
/// ignored, but constants and `[area]` are not resolved, and a route that may come from a base class or another part of a `partial` class is `unresolved`. It
/// returns what it found and never panics. The minimal API support has no real-code fixture.
pub fn extract_endpoints(source: &str) -> Vec<Endpoint> {
    let tokens = lex(source);
    let mut endpoints = extract_controller_endpoints(&tokens);
    endpoints.extend(extract_minimal_api_endpoints(&tokens));
    endpoints.sort_by_key(|endpoint| endpoint.line);
    endpoints
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    /// `has_holes`: an interpolated string with at least one `{...}` hole, whose value is therefore
    /// not known.
    Str {
        value: String,
        has_holes: bool,
    },
    Char,
    Punct(char),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: u32,
    /// For a bracket token, the index of the token that closes (or opens) it.
    partner: Option<usize>,
}

fn lex(source: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        characters: source.trim_start_matches('\u{feff}').chars().collect(),
        position: 0,
        line: 1,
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

struct Lexer {
    characters: Vec<char>,
    position: usize,
    line: u32,
    tokens: Vec<Token>,
    /// How many interpolation holes deep the string being read is.
    nesting: usize,
}

/// Deeper nested strings inside interpolation holes are skipped without being read, so hostile
/// input cannot exhaust the stack.
const MAX_STRING_NESTING: usize = 32;

impl Lexer {
    fn peek(&self, offset: usize) -> Option<char> {
        self.characters.get(self.position + offset).copied()
    }

    fn push(&mut self, kind: TokenKind, line: u32) {
        self.tokens.push(Token {
            kind,
            line,
            partner: None,
        });
    }

    fn skip_to_end_of_line(&mut self) {
        while self.peek(0).is_some_and(|character| character != '\n') {
            self.position += 1;
        }
    }

    fn run(&mut self) {
        let mut at_line_start = true;
        while let Some(character) = self.peek(0) {
            if character == '\n' {
                self.line += 1;
                self.position += 1;
                at_line_start = true;
                continue;
            }
            if character.is_whitespace() {
                self.position += 1;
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
                self.skip_char_literal();
                self.push(TokenKind::Char, line);
            } else if character.is_alphanumeric() || character == '_' || character == '@' {
                self.read_identifier();
            } else {
                self.push(TokenKind::Punct(character), self.line);
                self.position += 1;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.position += 2;
        while let Some(character) = self.peek(0) {
            if character == '*' && self.peek(1) == Some('/') {
                self.position += 2;
                return;
            }
            if character == '\n' {
                self.line += 1;
            }
            self.position += 1;
        }
    }

    fn read_identifier(&mut self) {
        let mut word = String::new();
        while let Some(character) = self.peek(0) {
            if character.is_alphanumeric()
                || character == '_'
                || (character == '@' && word.is_empty())
            {
                word.push(character);
                self.position += 1;
            } else {
                break;
            }
        }
        let word = word.trim_start_matches('@').to_string();
        self.push(TokenKind::Ident(word), self.line);
    }

    /// A character literal never spans lines, so a stray `'` cannot swallow the rest of the file.
    fn skip_char_literal(&mut self) {
        self.position += 1;
        while let Some(character) = self.peek(0) {
            if character == '\n' {
                break;
            }
            self.position += 1;
            if character == '\\' {
                self.position += 1;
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
        if let Some((value, has_holes)) = self.read_string_literal() {
            self.push(TokenKind::Str { value, has_holes }, start_line);
        }
    }

    /// Reads the string literal that starts here: its text, and whether it is interpolated with at
    /// least one hole.
    fn read_string_literal(&mut self) -> Option<(String, bool)> {
        let (verbatim, dollars, prefix_length) = self.string_start()?;
        self.position += prefix_length;
        let mut quotes = 0;
        while self.peek(quotes) == Some('"') {
            quotes += 1;
        }
        Some(if quotes >= 3 && !verbatim {
            self.position += quotes;
            self.read_raw_string_body(quotes, dollars)
        } else {
            self.position += 1;
            self.read_string_body(verbatim, dollars > 0)
        })
    }

    /// In a raw string with `dollars` `$` signs, a run of at least that many `{` opens a hole.
    fn read_raw_string_body(&mut self, quotes: usize, dollars: usize) -> (String, bool) {
        let mut value = String::new();
        let mut has_holes = false;
        let mut brace_run = 0;
        while let Some(character) = self.peek(0) {
            if character == '{' {
                brace_run += 1;
            } else {
                has_holes |= dollars > 0 && brace_run >= dollars;
                brace_run = 0;
            }
            if character == '"' && (0..quotes).all(|offset| self.peek(offset) == Some('"')) {
                self.position += quotes;
                return (value, has_holes);
            }
            if character == '\n' {
                self.line += 1;
            }
            value.push(character);
            self.position += 1;
        }
        has_holes |= dollars > 0 && brace_run >= dollars;
        (value, has_holes)
    }

    fn read_string_body(&mut self, verbatim: bool, interpolated: bool) -> (String, bool) {
        let mut value = String::new();
        let mut has_holes = false;
        let mut hole_depth = 0usize;
        while let Some(character) = self.peek(0) {
            if hole_depth > 0 {
                if self.string_start().is_some() {
                    self.skip_nested_literal();
                    continue;
                }
                match character {
                    '\'' => {
                        self.skip_char_literal();
                        continue;
                    }
                    '{' => hole_depth += 1,
                    '}' => hole_depth -= 1,
                    '\n' => self.line += 1,
                    _ => {}
                }
                self.position += 1;
                continue;
            }
            if interpolated && character == '{' {
                if self.peek(1) == Some('{') {
                    value.push('{');
                    self.position += 2;
                } else {
                    has_holes = true;
                    hole_depth = 1;
                    self.position += 1;
                }
                continue;
            }
            if interpolated && character == '}' && self.peek(1) == Some('}') {
                value.push('}');
                self.position += 2;
                continue;
            }
            if verbatim && character == '"' {
                if self.peek(1) == Some('"') {
                    value.push('"');
                    self.position += 2;
                    continue;
                }
                self.position += 1;
                return (value, has_holes);
            }
            if !verbatim && character == '\\' {
                if let Some(escaped) = self.peek(1) {
                    value.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                    self.position += 2;
                    continue;
                }
            }
            if !verbatim && character == '"' {
                self.position += 1;
                return (value, has_holes);
            }
            if character == '\n' {
                self.line += 1;
            }
            value.push(character);
            self.position += 1;
        }
        (value, has_holes)
    }

    /// A string of any form inside an interpolation hole, read like the main loop reads it so a
    /// `"`, `{` or `}` inside its text cannot end the hole.
    fn skip_nested_literal(&mut self) {
        if self.nesting >= MAX_STRING_NESTING {
            if let Some((_, _, prefix_length)) = self.string_start() {
                self.position += prefix_length + 1;
                self.skip_nested_string();
            }
            return;
        }
        self.nesting += 1;
        self.read_string_literal();
        self.nesting -= 1;
    }

    /// A regular string inside an interpolation hole. The position is just after the opening quote.
    fn skip_nested_string(&mut self) {
        while let Some(character) = self.peek(0) {
            self.position += 1;
            if character == '\\' {
                self.position += 1;
            } else if character == '"' || character == '\n' {
                return;
            }
        }
    }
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
                    kind: TokenKind::Str { value, has_holes },
                    ..
                },
            ] if name.eq_ignore_ascii_case("template") => {
                return literal(value, *has_holes);
            }
            [
                Token {
                    kind: TokenKind::Str { value, has_holes },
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
                            kind: TokenKind::Str { value, has_holes },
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
}
