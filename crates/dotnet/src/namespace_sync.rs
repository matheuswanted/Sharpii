use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSpanEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceStyleDecl {
    FileScoped,
    BlockScoped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceDecl {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub style: NamespaceStyleDecl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNamespaceChange {
    pub path: PathBuf,
    pub old_namespace: String,
    pub new_namespace: String,
    pub edits: Vec<TextSpanEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsingReferenceChange {
    pub path: PathBuf,
    pub edit_count: usize,
    pub edits: Vec<TextSpanEdit>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceSyncPlan {
    pub file_changes: Vec<FileNamespaceChange>,
    pub using_changes: Vec<UsingReferenceChange>,
}

impl NamespaceSyncPlan {
    pub fn is_empty(&self) -> bool {
        self.file_changes.is_empty() && self.using_changes.is_empty()
    }

    pub fn total_using_edits(&self) -> usize {
        self.using_changes
            .iter()
            .map(|change| change.edit_count)
            .sum()
    }
}

/// Whether a path is a user-authored C# source file eligible for namespace synchronization.
pub fn is_syncable_csharp_path(path: &Path) -> bool {
    let is_cs = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cs"));
    if !is_cs {
        return false;
    }
    !path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy();
        name.eq_ignore_ascii_case("bin")
            || name.eq_ignore_ascii_case("obj")
            || name.eq_ignore_ascii_case(".git")
            || name.eq_ignore_ascii_case("Migrations")
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsingDirective {
    line_start: usize,
    line_end_with_newline: usize,
    target: String,
    target_start: usize,
    target_end: usize,
    is_plain: bool,
    is_global: bool,
}

#[derive(Debug, Clone, Copy)]
enum Token<'a> {
    Ident(&'a str, usize, usize),
    Punct(char, usize),
}

fn lex_csharp(source: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let start = if source.starts_with('\u{FEFF}') { 3 } else { 0 };
    lex_range(source, start, source.len(), &mut tokens);
    tokens
}

/// The `{…}` holes of the interpolated string literal at `start..end`, each without its format
/// or alignment part. `dollars` is the number of `$` in front of a raw literal; `None` for the
/// other kinds, where `{{` is an escaped brace.
fn interpolation_holes(
    bytes: &[u8],
    start: usize,
    end: usize,
    raw_dollars: Option<usize>,
) -> Vec<(usize, usize)> {
    let mut holes = Vec::new();
    let mut i = start;
    while i < end {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let run = bytes[i..end]
            .iter()
            .take_while(|&&byte| byte == b'{')
            .count();
        i += run;
        let opens = match raw_dollars {
            Some(dollars) => run >= dollars,
            None => run % 2 == 1,
        };
        if !opens {
            continue;
        }
        let hole_start = i;
        let mut brace_depth = 1usize;
        let mut bracket_depth = 0usize;
        let mut format_start = None;
        while i < end {
            match bytes[i] {
                b'{' => brace_depth += 1,
                b'}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                b'(' | b'[' => bracket_depth += 1,
                b')' | b']' => bracket_depth = bracket_depth.saturating_sub(1),
                quote @ (b'"' | b'\'') => {
                    i += 1;
                    while i < end && bytes[i] != quote {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b':' if brace_depth == 1 && bracket_depth == 0 && format_start.is_none() => {
                    if bytes.get(i + 1) == Some(&b':') {
                        i += 1;
                    } else {
                        format_start = Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        holes.push((hole_start, format_start.unwrap_or(i).min(end)));
    }
    holes
}

fn lex_range<'a>(source: &'a str, start: usize, len: usize, tokens: &mut Vec<Token<'a>>) {
    let bytes = source.as_bytes();
    let mut i = start;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Verbatim string literal @"..." or interpolated $@"..." / @$"..."
        if (b == b'@' && i + 1 < len && bytes[i + 1] == b'"')
            || (b == b'$' && i + 2 < len && bytes[i + 1] == b'@' && bytes[i + 2] == b'"')
            || (b == b'@' && i + 2 < len && bytes[i + 1] == b'$' && bytes[i + 2] == b'"')
        {
            let start = i;
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
            let interpolated = source[start..i.min(len)].contains('$');
            i += 1; // opening quote
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            let end = i.min(len);
            if interpolated {
                for (hole_start, hole_end) in interpolation_holes(bytes, start, end, None) {
                    lex_range(source, hole_start, hole_end, tokens);
                }
            }
            continue;
        }
        // Raw string literal """..."""
        let dollars = bytes[i..len]
            .iter()
            .take_while(|&&byte| byte == b'$')
            .count();
        if bytes[i + dollars..len].starts_with(b"\"\"\"") {
            let start = i;
            i += dollars;
            let mut quotes = 0;
            while i < len && bytes[i] == b'"' {
                quotes += 1;
                i += 1;
            }
            while i < len {
                if bytes[i] == b'"' {
                    let mut run = 0;
                    while i < len && bytes[i] == b'"' {
                        run += 1;
                        i += 1;
                    }
                    if run >= quotes {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if dollars > 0 {
                let end = i.min(len);
                for (hole_start, hole_end) in interpolation_holes(bytes, start, end, Some(dollars))
                {
                    lex_range(source, hole_start, hole_end, tokens);
                }
            }
            continue;
        }
        // Regular or interpolated string literal
        if b == b'"' || (b == b'$' && i + 1 < len && bytes[i + 1] == b'"') {
            let start = i;
            let interpolated = b == b'$';
            if interpolated {
                i += 1;
            }
            i += 1;
            let mut hole_depth = 0usize;
            while i < len {
                let byte = bytes[i];
                if hole_depth > 0 {
                    match byte {
                        b'{' => hole_depth += 1,
                        b'}' => hole_depth -= 1,
                        b'"' | b'\'' => {
                            i += 1;
                            while i < len && bytes[i] != byte {
                                if bytes[i] == b'\\' {
                                    i += 1;
                                }
                                i += 1;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                    continue;
                }
                if byte == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if byte == b'"' {
                    i += 1;
                    break;
                }
                if interpolated && byte == b'{' {
                    if bytes.get(i + 1) == Some(&b'{') {
                        i += 2;
                        continue;
                    }
                    hole_depth = 1;
                }
                i += 1;
            }
            let end = i.min(len);
            if interpolated {
                for (hole_start, hole_end) in interpolation_holes(bytes, start, end, None) {
                    lex_range(source, hole_start, hole_end, tokens);
                }
            }
            continue;
        }
        // Char literal
        if b == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Preprocessor line `#...`
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'@' && i + 1 < len && is_ident_start(bytes[i + 1]) {
            let start = i;
            i += 2;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token::Ident(&source[start..i], start, i));
            continue;
        }

        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token::Ident(&source[start..i], start, i));
            continue;
        }

        if matches!(b, b';' | b'{' | b'}' | b'.' | b'=' | b'(' | b')') {
            tokens.push(Token::Punct(b as char, i));
        }
        i += 1;
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn parse_qualified_name<'a>(
    tokens: &[Token<'a>],
    start_idx: usize,
) -> Option<(String, usize, usize, usize)> {
    let &Token::Ident(first, start_byte, mut end_byte) = tokens.get(start_idx)? else {
        return None;
    };
    let mut name = first.to_string();
    let mut idx = start_idx + 1;
    while idx + 1 < tokens.len() {
        let Token::Punct('.', _) = tokens[idx] else {
            break;
        };
        let Token::Ident(part, _, part_end) = tokens[idx + 1] else {
            break;
        };
        name.push('.');
        name.push_str(part);
        end_byte = part_end;
        idx += 2;
    }
    Some((name, start_byte, end_byte, idx))
}

/// Finds all C# file-scoped and block-scoped `namespace` declarations outside comments/strings.
pub fn find_namespace_declarations(source: &str) -> Vec<NamespaceDecl> {
    let tokens = lex_csharp(source);
    let mut declarations = Vec::new();
    let mut brace_depth: usize = 0;
    let mut idx = 0;

    while idx < tokens.len() {
        match tokens[idx] {
            Token::Punct('{', _) => {
                brace_depth += 1;
                idx += 1;
            }
            Token::Punct('}', _) => {
                brace_depth = brace_depth.saturating_sub(1);
                idx += 1;
            }
            Token::Ident("namespace", _, _) if brace_depth == 0 => {
                if let Some((name, name_start, name_end, next_idx)) =
                    parse_qualified_name(&tokens, idx + 1)
                    && let Some(terminator) = tokens.get(next_idx)
                {
                    match terminator {
                        Token::Punct(';', _) => {
                            declarations.push(NamespaceDecl {
                                name,
                                name_start,
                                name_end,
                                style: NamespaceStyleDecl::FileScoped,
                            });
                            idx = next_idx + 1;
                            continue;
                        }
                        Token::Punct('{', _) => {
                            declarations.push(NamespaceDecl {
                                name,
                                name_start,
                                name_end,
                                style: NamespaceStyleDecl::BlockScoped,
                            });
                            brace_depth += 1;
                            idx = next_idx + 1;
                            continue;
                        }
                        _ => {}
                    }
                }
                idx += 1;
            }
            _ => idx += 1,
        }
    }

    declarations
}

fn line_bounds(source: &str, byte_offset: usize) -> (usize, usize) {
    let start = source[..byte_offset].rfind('\n').map_or(0, |pos| pos + 1);
    let end = source[byte_offset..]
        .find('\n')
        .map_or(source.len(), |rel| byte_offset + rel + 1);
    (start, end)
}

fn find_using_directives(source: &str) -> Vec<UsingDirective> {
    let tokens = lex_csharp(source);
    let mut directives = Vec::new();
    let mut brace_depth: usize = 0;
    let mut idx = 0;

    while idx < tokens.len() {
        match tokens[idx] {
            Token::Punct('{', _) => {
                brace_depth += 1;
                idx += 1;
            }
            Token::Punct('}', _) => {
                brace_depth = brace_depth.saturating_sub(1);
                idx += 1;
            }
            Token::Ident("global", start_byte, _) => {
                if let Some(Token::Ident("using", _, _)) = tokens.get(idx + 1)
                    && let Some((directive, next_idx)) =
                        parse_using_directive(source, &tokens, start_byte, idx + 2, true)
                {
                    directives.push(directive);
                    idx = next_idx;
                    continue;
                }
                idx += 1;
            }
            Token::Ident("using", start_byte, _) if brace_depth <= 1 => {
                if let Some((directive, next_idx)) =
                    parse_using_directive(source, &tokens, start_byte, idx + 1, false)
                {
                    directives.push(directive);
                    idx = next_idx;
                    continue;
                }
                idx += 1;
            }
            _ => idx += 1,
        }
    }

    directives
}

fn parse_using_directive(
    source: &str,
    tokens: &[Token<'_>],
    keyword_start: usize,
    mut idx: usize,
    is_global: bool,
) -> Option<(UsingDirective, usize)> {
    let mut is_plain = true;
    if let Some(Token::Ident("static", _, _)) = tokens.get(idx) {
        is_plain = false;
        idx += 1;
    } else if let Some(Token::Ident(_, _, _)) = tokens.get(idx)
        && let Some(Token::Punct('=', _)) = tokens.get(idx + 1)
    {
        is_plain = false;
        idx += 2;
    }

    let (target, target_start, target_end, next_idx) = parse_qualified_name(tokens, idx)?;
    let &Token::Punct(';', semi_byte) = tokens.get(next_idx)? else {
        return None;
    };
    if is_plain && matches!(target.as_str(), "var" | "await") {
        return None;
    }

    let (line_start, line_end_with_newline) = line_bounds(source, keyword_start);
    if semi_byte >= line_end_with_newline {
        return None;
    }

    Some((
        UsingDirective {
            line_start,
            line_end_with_newline,
            target,
            target_start,
            target_end,
            is_plain,
            is_global,
        },
        next_idx + 1,
    ))
}

/// Names of the types declared directly in a namespace (not nested types) in `source`.
pub fn find_declared_types(source: &str) -> Vec<String> {
    let tokens = lex_csharp(source);
    let mut types = Vec::new();
    let mut depth: usize = 0;
    let mut namespace_blocks: Vec<usize> = Vec::new();
    let mut idx = 0;

    while idx < tokens.len() {
        match tokens[idx] {
            Token::Punct('{', _) => {
                depth += 1;
                idx += 1;
            }
            Token::Punct('}', _) => {
                if namespace_blocks.last() == Some(&depth) {
                    namespace_blocks.pop();
                }
                depth = depth.saturating_sub(1);
                idx += 1;
            }
            Token::Ident("namespace", _, _) => {
                if let Some((_, _, _, next_idx)) = parse_qualified_name(&tokens, idx + 1)
                    && let Some(Token::Punct('{', _)) = tokens.get(next_idx)
                {
                    depth += 1;
                    namespace_blocks.push(depth);
                    idx = next_idx + 1;
                } else {
                    idx += 1;
                }
            }
            Token::Ident("class" | "struct" | "interface" | "enum" | "record", _, _)
                if depth == namespace_blocks.len() =>
            {
                let mut name_idx = idx + 1;
                if matches!(tokens[idx], Token::Ident("record", _, _))
                    && let Some(Token::Ident("class" | "struct", _, _)) = tokens.get(name_idx)
                {
                    name_idx += 1;
                }
                let Some(&Token::Ident(name, _, _)) = tokens.get(name_idx) else {
                    idx += 1;
                    continue;
                };
                types.push(name.trim_start_matches('@').to_string());
                idx = name_idx + 1;
                while idx < tokens.len() && !matches!(tokens[idx], Token::Punct('{' | ';', _)) {
                    idx += 1;
                }
            }
            _ => idx += 1,
        }
    }

    types
}

fn is_inside_namespace(file_namespaces: &[String], namespace: &str) -> bool {
    file_namespaces.iter().any(|candidate| {
        candidate == namespace
            || (candidate.starts_with(namespace)
                && candidate.as_bytes().get(namespace.len()) == Some(&b'.'))
    })
}

fn leading_whitespace(source: &str, line_start: usize) -> &str {
    let rest = &source[line_start..];
    let end = rest
        .find(|character: char| character != ' ' && character != '\t')
        .unwrap_or(rest.len());
    &rest[..end]
}

fn using_sort_key(namespace: &str) -> (bool, &str) {
    let is_system = namespace == "System" || namespace.starts_with("System.");
    (!is_system, namespace)
}

fn insert_line_after(source: &str, line_end: usize, indent: &str, line: &str) -> TextSpanEdit {
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let replacement = if source[..line_end].ends_with('\n') {
        format!("{indent}{line}{newline}")
    } else {
        format!("{newline}{indent}{line}")
    };
    TextSpanEdit {
        start: line_end,
        end: line_end,
        replacement,
    }
}

fn using_insertion(
    source: &str,
    remaining: &[&UsingDirective],
    first_token_start: usize,
    namespace: &str,
) -> TextSpanEdit {
    let line = format!("using {namespace};");
    let plain: Vec<&&UsingDirective> = remaining
        .iter()
        .filter(|directive| directive.is_plain && !directive.is_global)
        .collect();

    if let Some(first) = plain.first() {
        let indent = leading_whitespace(source, first.line_start);
        let group: Vec<&&&UsingDirective> = plain
            .iter()
            .filter(|directive| leading_whitespace(source, directive.line_start) == indent)
            .collect();
        let new_key = using_sort_key(namespace);
        if let Some(next) = group
            .iter()
            .find(|directive| using_sort_key(&directive.target) > new_key)
        {
            let newline = if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            return TextSpanEdit {
                start: next.line_start,
                end: next.line_start,
                replacement: format!("{indent}{line}{newline}"),
            };
        }
        if let Some(last) = group.last() {
            return insert_line_after(source, last.line_end_with_newline, indent, &line);
        }
    }

    if let Some(last) = remaining
        .iter()
        .max_by_key(|directive| directive.line_end_with_newline)
    {
        let indent = leading_whitespace(source, last.line_start);
        return insert_line_after(source, last.line_end_with_newline, indent, &line);
    }

    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let (line_start, _) = line_bounds(source, first_token_start);
    let start = if source.starts_with('\u{FEFF}') && line_start == 0 {
        3
    } else {
        line_start
    };
    TextSpanEdit {
        start,
        end: start,
        replacement: format!("{line}{newline}{newline}"),
    }
}

/// Computes all namespace declaration edits and the edits other files need so they keep resolving
/// the moved types. Files with 0 or >1 namespace declarations are skipped safely as move targets.
///
/// A file that references a moved type gets `using NewNs;` added; `using OldNs;` is removed only
/// when no type is left in the old namespace; fully qualified references follow the type.
pub fn plan_namespace_sync(
    moved_or_target_files: &[(PathBuf, String, String)],
    all_workspace_files: &[(PathBuf, String)],
) -> NamespaceSyncPlan {
    let mut file_changes = Vec::new();
    let mut moved_types: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut moved_paths: HashMap<PathBuf, String> = HashMap::new();

    for (path, source, expected_namespace) in moved_or_target_files {
        if !is_syncable_csharp_path(path) || expected_namespace.is_empty() {
            continue;
        }
        let declarations = find_namespace_declarations(source);
        if declarations.len() != 1 {
            continue;
        }
        let decl = &declarations[0];
        if decl.name == *expected_namespace {
            continue;
        }
        moved_types
            .entry((decl.name.clone(), expected_namespace.clone()))
            .or_default()
            .extend(find_declared_types(source));
        moved_paths.insert(path.clone(), expected_namespace.clone());
        file_changes.push(FileNamespaceChange {
            path: path.clone(),
            old_namespace: decl.name.clone(),
            new_namespace: expected_namespace.clone(),
            edits: vec![TextSpanEdit {
                start: decl.name_start,
                end: decl.name_end,
                replacement: expected_namespace.clone(),
            }],
        });
    }

    moved_types.retain(|_, types| !types.is_empty());
    if moved_types.is_empty() {
        return NamespaceSyncPlan {
            file_changes,
            using_changes: Vec::new(),
        };
    }

    let mut populated_namespaces: HashSet<String> = HashSet::new();
    let mut global_usings: HashSet<String> = HashSet::new();
    for (path, source) in all_workspace_files {
        if !is_syncable_csharp_path(path) {
            continue;
        }
        for directive in find_using_directives(source) {
            if directive.is_global && directive.is_plain {
                global_usings.insert(directive.target);
            }
        }
        if moved_paths.contains_key(path) || find_declared_types(source).is_empty() {
            continue;
        }
        for decl in find_namespace_declarations(source) {
            populated_namespaces.insert(decl.name);
        }
    }
    for (_, new_namespace) in moved_types.keys() {
        populated_namespaces.insert(new_namespace.clone());
    }

    let mut using_changes = Vec::new();
    for (path, source) in all_workspace_files {
        if !is_syncable_csharp_path(path) {
            continue;
        }
        let tokens = lex_csharp(source);
        let directives = find_using_directives(source);
        let file_namespaces: Vec<String> = match moved_paths.get(path) {
            Some(new_namespace) => vec![new_namespace.clone()],
            None => find_namespace_declarations(source)
                .into_iter()
                .map(|decl| decl.name)
                .collect(),
        };

        let mut edits = Vec::new();
        let mut removed: BTreeSet<usize> = BTreeSet::new();
        let mut usings_to_add: BTreeSet<&str> = BTreeSet::new();

        for ((old_namespace, new_namespace), types) in &moved_types {
            let mut references_type = false;
            for (index, token) in tokens.iter().enumerate() {
                let Token::Ident(name, start, _) = *token else {
                    continue;
                };
                let previous = index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous));
                if matches!(
                    previous,
                    Some(Token::Punct('.', _) | Token::Ident("namespace", _, _))
                ) {
                    continue;
                }
                if types.iter().any(|type_name| type_name == name) {
                    references_type = true;
                    continue;
                }
                if name != old_namespace.split('.').next().unwrap_or_default() {
                    continue;
                }
                let Some((qualified, _, _, _)) = parse_qualified_name(&tokens, index) else {
                    continue;
                };
                let refers_to_moved_type = types.iter().any(|type_name| {
                    let prefix = format!("{old_namespace}.{type_name}");
                    qualified == prefix
                        || qualified
                            .strip_prefix(&prefix)
                            .is_some_and(|rest| rest.starts_with('.'))
                });
                if refers_to_moved_type
                    && source.get(start..start + old_namespace.len()) == Some(old_namespace)
                {
                    edits.push(TextSpanEdit {
                        start,
                        end: start + old_namespace.len(),
                        replacement: new_namespace.clone(),
                    });
                }
            }

            if !populated_namespaces.contains(old_namespace) {
                for (index, directive) in directives.iter().enumerate() {
                    if directive.is_plain && directive.target == *old_namespace {
                        removed.insert(index);
                    }
                }
            }

            let already_imported = global_usings.contains(new_namespace)
                || directives
                    .iter()
                    .any(|directive| directive.is_plain && directive.target == *new_namespace);
            if references_type
                && !already_imported
                && !is_inside_namespace(&file_namespaces, new_namespace)
            {
                usings_to_add.insert(new_namespace);
            }
        }

        let remaining: Vec<&UsingDirective> = directives
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .map(|(_, directive)| directive)
            .collect();

        let first_removed = removed.first().and_then(|index| directives.get(*index));
        if remaining.is_empty()
            && !usings_to_add.is_empty()
            && let Some(first_removed) = first_removed
        {
            let indent = leading_whitespace(source, first_removed.line_start);
            let newline = if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let replacement: String = usings_to_add
                .iter()
                .map(|namespace| format!("{indent}using {namespace};{newline}"))
                .collect();
            for (position, index) in removed.iter().enumerate() {
                let Some(directive) = directives.get(*index) else {
                    continue;
                };
                edits.push(TextSpanEdit {
                    start: directive.line_start,
                    end: directive.line_end_with_newline,
                    replacement: if position == 0 {
                        replacement.clone()
                    } else {
                        String::new()
                    },
                });
            }
        } else {
            for index in &removed {
                if let Some(directive) = directives.get(*index) {
                    edits.push(TextSpanEdit {
                        start: directive.line_start,
                        end: directive.line_end_with_newline,
                        replacement: String::new(),
                    });
                }
            }
            let first_token_start = tokens
                .first()
                .map(|token| match *token {
                    Token::Ident(_, start, _) | Token::Punct(_, start) => start,
                })
                .unwrap_or_default();
            for namespace in &usings_to_add {
                edits.push(using_insertion(
                    source,
                    &remaining,
                    first_token_start,
                    namespace,
                ));
            }
        }

        if !edits.is_empty() {
            using_changes.push(UsingReferenceChange {
                path: path.clone(),
                edit_count: edits.len(),
                edits,
            });
        }
    }

    NamespaceSyncPlan {
        file_changes,
        using_changes,
    }
}

/// Applies non-overlapping byte-span edits safely back-to-front.
pub fn apply_text_edits(source: &str, edits: &[TextSpanEdit]) -> String {
    let mut sorted = edits.to_vec();
    sorted.sort_by(|left, right| right.start.cmp(&left.start).then(right.end.cmp(&left.end)));
    let mut result = source.to_string();
    for edit in sorted {
        if edit.start <= edit.end && edit.end <= result.len() {
            result.replace_range(edit.start..edit.end, &edit.replacement);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_file_and_block_scoped_namespaces_ignoring_comments_and_strings() {
        let source = r#"
// namespace Fake.InComment;
/* namespace Fake.BlockComment; */
var s = "namespace Fake.InString;";
namespace App.Services;

public class OrderService {}
"#;
        let decls = find_namespace_declarations(source);
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name, "App.Services");
        assert_eq!(decls[0].style, NamespaceStyleDecl::FileScoped);

        let block_src = "namespace Legacy.Core\n{\n    class Foo {}\n}\n";
        let block_decls = find_namespace_declarations(block_src);
        assert_eq!(block_decls.len(), 1);
        assert_eq!(block_decls[0].name, "Legacy.Core");
        assert_eq!(block_decls[0].style, NamespaceStyleDecl::BlockScoped);
    }

    fn plan_for(
        moved: &[(&str, &str, &str)],
        files: &[(&str, &str)],
    ) -> (NamespaceSyncPlan, HashMap<PathBuf, String>) {
        let plan = plan_namespace_sync(
            &moved
                .iter()
                .map(|(path, source, namespace)| {
                    (
                        PathBuf::from(path),
                        source.to_string(),
                        namespace.to_string(),
                    )
                })
                .collect::<Vec<_>>(),
            &files
                .iter()
                .map(|(path, source)| (PathBuf::from(path), source.to_string()))
                .collect::<Vec<_>>(),
        );
        let mut results = HashMap::new();
        for (path, source) in files {
            let mut edits = Vec::new();
            for change in &plan.file_changes {
                if change.path == Path::new(path) {
                    edits.extend(change.edits.clone());
                }
            }
            for change in &plan.using_changes {
                if change.path == Path::new(path) {
                    edits.extend(change.edits.clone());
                }
            }
            results.insert(PathBuf::from(path), apply_text_edits(source, &edits));
        }
        (plan, results)
    }

    const PRICING: &str = "namespace Lib.Models;\n\npublic class Pricing {}\n";

    fn models_repro_files() -> Vec<(&'static str, &'static str)> {
        vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/Lib/Models/Order.cs",
                "namespace Lib.Models;\n\npublic class Order {}\n",
            ),
            (
                "/r/Lib/Models/Customer.cs",
                "namespace Lib.Models;\n\npublic class Customer {}\n",
            ),
            (
                "/r/Lib/Models/OrderLine.cs",
                "namespace Lib.Models;\n\npublic class OrderLine {}\n",
            ),
            (
                "/r/App/Program.cs",
                "using System;\nusing Lib.Models;\n\nvar order = new Order();\nvar customer = new Customer();\nvar line = new OrderLine();\n",
            ),
            (
                "/r/App/Checkout.cs",
                "using System;\nusing Lib.Models;\n\nnamespace App;\n\npublic class Checkout\n{\n    Order order;\n    Pricing pricing;\n}\n",
            ),
        ]
    }

    #[test]
    fn using_is_added_only_to_files_referencing_the_moved_type() {
        let files = models_repro_files();
        let (plan, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );

        assert_eq!(plan.using_changes.len(), 1);
        assert_eq!(plan.total_using_edits(), 1);
        assert_eq!(
            results[Path::new("/r/App/Program.cs")],
            files[4].1,
            "Program.cs does not use Pricing and must stay untouched"
        );
        assert_eq!(
            results[Path::new("/r/App/Checkout.cs")],
            "using System;\nusing Lib.Models;\nusing Lib.Services;\n\nnamespace App;\n\npublic class Checkout\n{\n    Order order;\n    Pricing pricing;\n}\n"
        );
        assert_eq!(
            results[Path::new("/r/Lib/Services/Pricing.cs")],
            "namespace Lib.Services;\n\npublic class Pricing {}\n"
        );
    }

    #[test]
    fn using_is_replaced_when_the_old_namespace_becomes_empty() {
        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/App/Checkout.cs",
                "using System;\nusing Lib.Models;\n\nnamespace App;\n\npublic class Checkout { Pricing pricing; }\n",
            ),
            (
                "/r/App/Unrelated.cs",
                "using Lib.Models;\n\nnamespace App;\n\npublic class Unrelated {}\n",
            ),
            (
                "/r/App/Child.cs",
                "using Lib.Models.Sub;\n\nnamespace App;\n\npublic class Child {}\n",
            ),
            (
                "/r/Lib/Services/Inside.cs",
                "namespace Lib.Services;\n\npublic class Inside { Pricing pricing; }\n",
            ),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );

        assert_eq!(
            results[Path::new("/r/App/Checkout.cs")],
            "using System;\nusing Lib.Services;\n\nnamespace App;\n\npublic class Checkout { Pricing pricing; }\n"
        );
        assert_eq!(
            results[Path::new("/r/App/Unrelated.cs")],
            "\nnamespace App;\n\npublic class Unrelated {}\n"
        );
        assert_eq!(results[Path::new("/r/App/Child.cs")], files[3].1);
        assert_eq!(results[Path::new("/r/Lib/Services/Inside.cs")], files[4].1);
    }

    #[test]
    fn qualified_static_and_alias_references_follow_the_type() {
        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/Lib/Models/Order.cs",
                "namespace Lib.Models;\n\npublic class Order {}\n",
            ),
            (
                "/r/App/Consumer.cs",
                concat!(
                    "using Lib.Models;\n",
                    "using static Lib.Models.Pricing;\n",
                    "using Price = Lib.Models.Pricing;\n",
                    "namespace App;\n",
                    "public class Consumer {\n",
                    "    Lib.Models.Pricing a;\n",
                    "    Lib.Models.Order b;\n",
                    "    string text = \"Lib.Models.Pricing\"; // Pricing\n",
                    "}\n",
                ),
            ),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );

        assert_eq!(
            results[Path::new("/r/App/Consumer.cs")],
            concat!(
                "using Lib.Models;\n",
                "using static Lib.Services.Pricing;\n",
                "using Price = Lib.Services.Pricing;\n",
                "namespace App;\n",
                "public class Consumer {\n",
                "    Lib.Services.Pricing a;\n",
                "    Lib.Models.Order b;\n",
                "    string text = \"Lib.Models.Pricing\"; // Pricing\n",
                "}\n",
            )
        );
    }

    #[test]
    fn using_is_not_added_when_already_imported_globally_or_present() {
        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/Lib/Models/Order.cs",
                "namespace Lib.Models;\n\npublic class Order {}\n",
            ),
            ("/r/App/Usings.cs", "global using Lib.Services;\n"),
            (
                "/r/App/A.cs",
                "using Lib.Models;\n\nnamespace App;\n\npublic class A { Pricing p; }\n",
            ),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );
        assert_eq!(results[Path::new("/r/App/A.cs")], files[3].1);

        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/Lib/Models/Order.cs",
                "namespace Lib.Models;\n\npublic class Order {}\n",
            ),
            (
                "/r/App/A.cs",
                "using Lib.Models;\nusing Lib.Services;\n\nnamespace App;\n\npublic class A { Pricing p; }\n",
            ),
            (
                "/r/Lib/Services/Deep/B.cs",
                "using Lib.Models;\n\nnamespace Lib.Services.Deep;\n\npublic class B { Pricing p; }\n",
            ),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );
        assert_eq!(results[Path::new("/r/App/A.cs")], files[2].1);
        assert_eq!(results[Path::new("/r/Lib/Services/Deep/B.cs")], files[3].1);
    }

    #[test]
    fn using_is_inserted_at_the_top_when_the_file_has_none() {
        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            (
                "/r/Lib/Models/Order.cs",
                "namespace Lib.Models;\n\npublic class Order {}\n",
            ),
            (
                "/r/App/A.cs",
                "// header\nnamespace App;\n\npublic class A { Pricing p; }\n",
            ),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );
        assert_eq!(
            results[Path::new("/r/App/A.cs")],
            "// header\nusing Lib.Services;\n\nnamespace App;\n\npublic class A { Pricing p; }\n"
        );
    }

    #[test]
    fn a_type_used_only_inside_an_interpolated_string_counts_as_a_use() {
        let uses = [
            r#"$"{Pricing.Of(1)} total""#,
            r#"$"{names["a"]} {Pricing.Of(1)}""#,
            r#"$@"{Pricing.Of(1)}""#,
            "$\"\"\"{Pricing.Of(1)}\"\"\"",
        ];
        for usage in uses {
            let source = format!("namespace App;\n\nclass A {{ string s = {usage}; }}\n");
            let files = vec![
                ("/r/Lib/Services/Pricing.cs", PRICING),
                (
                    "/r/Lib/Models/Order.cs",
                    "namespace Lib.Models;\n\npublic class Order {}\n",
                ),
                ("/r/App/A.cs", source.as_str()),
            ];
            let (_, results) = plan_for(
                &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
                &files,
            );
            assert_eq!(
                results[Path::new("/r/App/A.cs")],
                format!("using Lib.Services;\n\n{source}"),
                "{usage}"
            );
        }

        for text_only in [
            "\"Pricing\"",
            "$\"Pricing {1} and {{Pricing}}\"",
            "$\"{1:Pricing}\"",
        ] {
            let source = format!("namespace App;\n\nclass A {{ string s = {text_only}; }}\n");
            let files = vec![
                ("/r/Lib/Services/Pricing.cs", PRICING),
                ("/r/App/A.cs", source.as_str()),
            ];
            let (_, results) = plan_for(
                &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
                &files,
            );
            assert_eq!(results[Path::new("/r/App/A.cs")], source, "{text_only}");
        }

        let qualified =
            "namespace App;\n\nclass A { string s = $\"{Lib.Models.Pricing.Of(1)}\"; }\n";
        let files = vec![
            ("/r/Lib/Services/Pricing.cs", PRICING),
            ("/r/App/A.cs", qualified),
        ];
        let (_, results) = plan_for(
            &[("/r/Lib/Services/Pricing.cs", PRICING, "Lib.Services")],
            &files,
        );
        assert_eq!(
            results[Path::new("/r/App/A.cs")],
            qualified.replace("Lib.Models.Pricing", "Lib.Services.Pricing")
        );
    }

    #[test]
    fn finds_top_level_types_only() {
        let source = r#"
namespace A.B
{
    public class First { class Nested {} }
    public record struct Second(int X);
    public enum Third { One }
}
namespace C { interface IFourth<T> where T : class, new() {} }
// class Commented {}
"#;
        assert_eq!(
            find_declared_types(source),
            vec!["First", "Second", "Third", "IFourth"]
        );
        assert_eq!(
            find_declared_types(
                "namespace A;\npublic sealed record Rec(int X);\nstatic class S {}\n"
            ),
            vec!["Rec", "S"]
        );
    }

    #[test]
    fn ignores_migrations_and_unchanged_namespaces() {
        assert!(!is_syncable_csharp_path(Path::new(
            "/repo/App/Migrations/2026_Init.cs"
        )));
        let path = PathBuf::from("/repo/App/Services/Mailer.cs");
        let src = "namespace App.Services;\nclass Mailer {}\n";
        let plan = plan_namespace_sync(
            &[(path.clone(), src.to_string(), "App.Services".to_string())],
            &[(path, src.to_string())],
        );
        assert!(plan.is_empty());
    }
}
