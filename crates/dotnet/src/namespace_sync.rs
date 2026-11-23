use std::{
    collections::{HashMap, HashSet},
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
}

#[derive(Debug, Clone, Copy)]
enum Token<'a> {
    Ident(&'a str, usize, usize),
    Punct(char, usize),
}

fn lex_csharp(source: &str) -> Vec<Token<'_>> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    if source.starts_with('\u{FEFF}') {
        i = 3;
    }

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
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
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
            continue;
        }
        // Raw string literal """..."""
        if b == b'"' && i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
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
            continue;
        }
        // Regular or interpolated string literal
        if b == b'"' || (b == b'$' && i + 1 < len && bytes[i + 1] == b'"') {
            if b == b'$' {
                i += 1;
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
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

    tokens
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
                        parse_using_directive(source, &tokens, start_byte, idx + 2)
                {
                    directives.push(directive);
                    idx = next_idx;
                    continue;
                }
                idx += 1;
            }
            Token::Ident("using", start_byte, _) if brace_depth <= 1 => {
                if let Some((directive, next_idx)) =
                    parse_using_directive(source, &tokens, start_byte, idx + 1)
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
        },
        next_idx + 1,
    ))
}

fn rewrite_qualified_target(target: &str, mappings: &HashMap<String, String>) -> Option<String> {
    if let Some(exact) = mappings.get(target) {
        return Some(exact.clone());
    }
    let mut best: Option<(&str, &str)> = None;
    for (old_ns, new_ns) in mappings {
        if target.len() > old_ns.len()
            && target.starts_with(old_ns.as_str())
            && target.as_bytes()[old_ns.len()] == b'.'
            && best.is_none_or(|(best_old, _)| old_ns.len() > best_old.len())
        {
            best = Some((old_ns.as_str(), new_ns.as_str()));
        }
    }
    best.map(|(old_ns, new_ns)| format!("{new_ns}{}", &target[old_ns.len()..]))
}

/// Computes all namespace declaration edits and referencing `using` directive updates across
/// the workspace. Files with 0 or >1 namespace declarations are skipped safely.
pub fn plan_namespace_sync(
    moved_or_target_files: &[(PathBuf, String, String)],
    all_workspace_files: &[(PathBuf, String)],
) -> NamespaceSyncPlan {
    let mut file_changes = Vec::new();
    let mut mappings: HashMap<String, String> = HashMap::new();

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
        mappings.insert(decl.name.clone(), expected_namespace.clone());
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

    if mappings.is_empty() {
        return NamespaceSyncPlan::default();
    }

    let mut using_changes = Vec::new();
    for (path, source) in all_workspace_files {
        if !is_syncable_csharp_path(path) {
            continue;
        }
        let directives = find_using_directives(source);
        if directives.is_empty() {
            continue;
        }

        let mut existing_plain: HashSet<String> = directives
            .iter()
            .filter(|directive| directive.is_plain)
            .map(|directive| directive.target.clone())
            .collect();

        let mut edits = Vec::new();
        for directive in &directives {
            let Some(new_target) = rewrite_qualified_target(&directive.target, &mappings) else {
                continue;
            };
            if new_target == directive.target {
                continue;
            }
            if directive.is_plain && !existing_plain.insert(new_target.clone()) {
                // Remove redundant `using OldNs;` line when `using NewNs;` already exists.
                edits.push(TextSpanEdit {
                    start: directive.line_start,
                    end: directive.line_end_with_newline,
                    replacement: String::new(),
                });
            } else {
                edits.push(TextSpanEdit {
                    start: directive.target_start,
                    end: directive.target_end,
                    replacement: new_target,
                });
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

    #[test]
    fn plans_file_namespace_and_referencing_using_rewrites_with_dedup() {
        let moved_path = PathBuf::from("/repo/App/Domain/Orders/Order.cs");
        let moved_src = "namespace App.Old.Orders;\n\npublic class Order {}\n";

        let consumer_path = PathBuf::from("/repo/App/Controllers/OrderController.cs");
        let consumer_src = concat!(
            "using App.Old.Orders;\n",
            "using App.Old.Orders.Extensions;\n",
            "using static App.Old.Orders.OrderHelpers;\n",
            "using OrderAlias = App.Old.Orders.Order;\n",
            "namespace App.Controllers;\n",
            "public class OrderController {\n",
            "    void Run() { using var stream = Open(); }\n",
            "}\n",
        );

        let dedup_path = PathBuf::from("/repo/App/Handlers/Handler.cs");
        let dedup_src = concat!(
            "using App.Domain.Orders;\n",
            "using App.Old.Orders;\n",
            "namespace App.Handlers;\n",
        );

        let plan = plan_namespace_sync(
            &[(
                moved_path.clone(),
                moved_src.to_string(),
                "App.Domain.Orders".to_string(),
            )],
            &[
                (moved_path, moved_src.to_string()),
                (consumer_path, consumer_src.to_string()),
                (dedup_path, dedup_src.to_string()),
            ],
        );

        assert_eq!(plan.file_changes.len(), 1);
        assert_eq!(
            apply_text_edits(moved_src, &plan.file_changes[0].edits),
            "namespace App.Domain.Orders;\n\npublic class Order {}\n"
        );

        assert_eq!(plan.using_changes.len(), 2);
        let consumer_updated = apply_text_edits(consumer_src, &plan.using_changes[0].edits);
        assert_eq!(
            consumer_updated,
            concat!(
                "using App.Domain.Orders;\n",
                "using App.Domain.Orders.Extensions;\n",
                "using static App.Domain.Orders.OrderHelpers;\n",
                "using OrderAlias = App.Domain.Orders.Order;\n",
                "namespace App.Controllers;\n",
                "public class OrderController {\n",
                "    void Run() { using var stream = Open(); }\n",
                "}\n",
            )
        );
        let dedup_updated = apply_text_edits(dedup_src, &plan.using_changes[1].edits);
        assert_eq!(
            dedup_updated,
            "using App.Domain.Orders;\nnamespace App.Handlers;\n"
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
