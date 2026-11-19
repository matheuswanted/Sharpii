use crate::SourcePosition;

const TYPE_KEYWORDS: [&str; 4] = ["class", "struct", "record", "interface"];
/// Words after which `Name(` is a call, not a declaration.
const EXPRESSION_KEYWORDS: [&str; 15] = [
    "return", "await", "new", "throw", "else", "yield", "in", "is", "as", "case", "using", "lock",
    "when", "do", "if",
];

/// The position of the name of the class (or of its method) in `source`, found by reading the text:
/// where `workspace/symbol` of the language server puts it (tested against a real answer). Comments
/// and string literals are blanked first. The class is the first `class|struct|record|interface
/// <Name>` that sits in the requested namespace (file-scoped or block-scoped, nested blocks
/// included); the method is the first `<Method>(` or `<Method><` below it that is shaped like a
/// declaration (something that can end a type sits before the name; a call does not). Nested
/// classes are found by their own name, partial classes by the file that holds the match. `None`
/// when the file does not hold it.
pub fn find_declaration_in_text(
    source: &str,
    fully_qualified_name: &str,
    method: bool,
) -> Option<SourcePosition> {
    let (type_path, method_name) = if method {
        let (type_path, name) = fully_qualified_name.rsplit_once('.')?;
        (type_path, Some(name))
    } else {
        (fully_qualified_name, None)
    };
    let (namespace, class) = split_type_path(type_path);
    let class = class.split('`').next().unwrap_or(class);
    if class.is_empty() {
        return None;
    }
    // Zed's buffer does not hold the byte order mark that `Fs::load` keeps.
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let masked = mask_comments_and_strings(source);
    let lines: Vec<&str> = masked.lines().collect();
    let (class_line, class_column) = find_class(&lines, namespace, class)?;
    let Some(method_name) = method_name else {
        return Some(position(class_line, class_column));
    };
    lines
        .iter()
        .enumerate()
        .skip(class_line)
        .find_map(|(index, line)| Some(position(index, method_column(line, method_name)?)))
}

/// `Ns.Outer+Inner` gives (`Ns`, `Inner`); `Ns.Class` gives (`Ns`, `Class`); `Class` gives ("", `Class`).
fn split_type_path(type_path: &str) -> (&str, &str) {
    let (head, nested) = match type_path.split_once('+') {
        Some((head, rest)) => (head, Some(rest)),
        None => (type_path, None),
    };
    let (namespace, outer) = head.rsplit_once('.').unwrap_or(("", head));
    match nested {
        Some(rest) => (namespace, rest.rsplit('+').next().unwrap_or(rest)),
        None => (namespace, outer),
    }
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '.'
}

fn position(line: usize, column: usize) -> SourcePosition {
    SourcePosition {
        line: line as u32,
        character: column as u32,
    }
}

fn utf16_column(line: &str, offset: usize) -> usize {
    line.get(..offset)
        .map_or(0, |before| before.encode_utf16().count())
}

/// `source` with the text of comments and string and character literals replaced by spaces, so
/// that lines and UTF-16 columns stay where they were.
fn mask_comments_and_strings(source: &str) -> String {
    let characters: Vec<char> = source.chars().collect();
    let mut masked = String::with_capacity(source.len());
    let blank = |masked: &mut String, character: char| {
        if character == '\n' || character == '\r' {
            masked.push(character);
        } else {
            masked.extend(std::iter::repeat_n(' ', character.len_utf16()));
        }
    };
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let next = characters.get(index + 1).copied();
        match (character, next) {
            ('/', Some('/')) => {
                while index < characters.len() && !matches!(characters[index], '\n' | '\r') {
                    blank(&mut masked, characters[index]);
                    index += 1;
                }
            }
            ('/', Some('*')) => {
                blank(&mut masked, '/');
                blank(&mut masked, '*');
                index += 2;
                while index < characters.len() {
                    let closes =
                        characters[index] == '*' && characters.get(index + 1) == Some(&'/');
                    blank(&mut masked, characters[index]);
                    index += 1;
                    if closes {
                        blank(&mut masked, '/');
                        index += 1;
                        break;
                    }
                }
            }
            ('"', _) => {
                let quotes = characters[index..]
                    .iter()
                    .take_while(|character| **character == '"')
                    .count();
                let verbatim = index > 0
                    && characters[index.saturating_sub(2)..index].contains(&'@')
                    && quotes == 1;
                masked.push_str(&"\"".repeat(quotes));
                index += quotes;
                if quotes == 2 {
                    continue;
                }
                while index < characters.len() {
                    let current = characters[index];
                    if quotes >= 3 {
                        let run = characters[index..]
                            .iter()
                            .take_while(|character| **character == '"')
                            .count();
                        if run >= quotes {
                            masked.push_str(&"\"".repeat(quotes));
                            index += quotes;
                            break;
                        }
                    } else if current == '"' {
                        if verbatim && characters.get(index + 1) == Some(&'"') {
                            masked.push_str("  ");
                            index += 2;
                            continue;
                        }
                        masked.push('"');
                        index += 1;
                        break;
                    } else if current == '\\' && !verbatim {
                        blank(&mut masked, current);
                        index += 1;
                        if let Some(escaped) = characters.get(index).filter(|c| **c != '\n') {
                            blank(&mut masked, *escaped);
                            index += 1;
                        }
                        continue;
                    } else if !verbatim && matches!(current, '\n' | '\r') {
                        break;
                    }
                    blank(&mut masked, current);
                    index += 1;
                }
            }
            ('\'', _) => {
                let literal_length = match (next, characters.get(index + 2)) {
                    (Some('\\'), _) => characters
                        .get(index + 3..)
                        .and_then(|rest| rest.iter().take(8).position(|c| *c == '\''))
                        .map(|closing| closing + 4),
                    (Some(_), Some('\'')) => Some(3),
                    _ => None,
                };
                match literal_length {
                    Some(length) => {
                        masked.push('\'');
                        for character in &characters[index + 1..index + length - 1] {
                            blank(&mut masked, *character);
                        }
                        masked.push('\'');
                        index += length;
                    }
                    None => {
                        masked.push('\'');
                        index += 1;
                    }
                }
            }
            _ => {
                masked.push(character);
                index += 1;
            }
        }
    }
    masked
}

enum Token<'a> {
    Word { offset: usize, text: &'a str },
    Punctuation(char),
}

fn tokens(line: &str) -> impl Iterator<Item = Token<'_>> {
    let mut characters = line.char_indices().peekable();
    std::iter::from_fn(move || {
        loop {
            let (offset, character) = characters.next()?;
            if is_identifier_character(character) {
                let mut end = offset + character.len_utf8();
                while let Some((next_offset, next)) = characters.peek().copied() {
                    if !is_identifier_character(next) {
                        break;
                    }
                    end = next_offset + next.len_utf8();
                    characters.next();
                }
                return Some(Token::Word {
                    offset,
                    text: line.get(offset..end)?,
                });
            }
            if !character.is_whitespace() {
                return Some(Token::Punctuation(character));
            }
        }
    })
}

/// The namespace a position of the file is in: the file-scoped declaration, then every block-scoped
/// one that is still open.
#[derive(Default)]
struct NamespaceScope {
    file_scoped: Option<String>,
    blocks: Vec<(String, usize)>,
    pending: Option<String>,
    depth: usize,
}

impl NamespaceScope {
    fn current(&self) -> &str {
        self.blocks
            .last()
            .map(|(name, _)| name.as_str())
            .or(self.file_scoped.as_deref())
            .unwrap_or("")
    }

    fn joined(&self, name: &str) -> String {
        match self.current() {
            "" => name.to_string(),
            current => format!("{current}.{name}"),
        }
    }

    fn punctuation(&mut self, character: char) {
        match character {
            ';' => {
                if let Some(name) = self.pending.take() {
                    self.file_scoped = Some(self.joined(&name));
                }
            }
            '{' => {
                if let Some(name) = self.pending.take() {
                    let full = self.joined(&name);
                    self.blocks.push((full, self.depth));
                }
                self.depth += 1;
            }
            '}' => {
                self.depth = self.depth.saturating_sub(1);
                while self
                    .blocks
                    .last()
                    .is_some_and(|(_, opened_at)| *opened_at >= self.depth)
                {
                    self.blocks.pop();
                }
            }
            _ => {}
        }
    }
}

/// Line and UTF-16 column of `class` in the first type declaration of that name in `namespace`.
fn find_class(lines: &[&str], namespace: &str, class: &str) -> Option<(usize, usize)> {
    let mut scope = NamespaceScope::default();
    let mut previous: Option<&str> = None;
    let mut declaring_namespace = false;
    for (index, line) in lines.iter().enumerate() {
        for token in tokens(line) {
            match token {
                Token::Word { offset, text } => {
                    if declaring_namespace {
                        scope.pending = Some(text.to_string());
                        declaring_namespace = false;
                    } else if text == "namespace" {
                        declaring_namespace = true;
                    } else if text == class
                        && previous.is_some_and(|word| TYPE_KEYWORDS.contains(&word))
                        && scope.current() == namespace
                    {
                        return Some((index, utf16_column(line, offset)));
                    }
                    previous = Some(text);
                }
                Token::Punctuation(character) => {
                    scope.punctuation(character);
                    previous = None;
                }
            }
        }
    }
    None
}

/// UTF-16 column of the first `name(` or `name<` of the line that is shaped like a declaration.
fn method_column(line: &str, name: &str) -> Option<usize> {
    line.match_indices(name).find_map(|(offset, _)| {
        let before = line.get(..offset)?;
        let after = line.get(offset + name.len()..)?;
        let opens = after.starts_with('(') || after.starts_with('<');
        (opens && !before.ends_with(is_identifier_character) && ends_a_type(before))
            .then(|| utf16_column(line, offset))
    })
}

/// Whether the text before a name can end a return type or a modifier, as it does in a declaration
/// and does not in a call (`{ M()`, `= M()`, `=> M()`, `await M()`, `x ? M()`).
fn ends_a_type(before: &str) -> bool {
    if !before.ends_with(char::is_whitespace) {
        return false;
    }
    let trimmed = before.trim_end();
    let Some(last) = trimmed.chars().next_back() else {
        return false;
    };
    let last_word = trimmed
        .rsplit(|character: char| !is_identifier_character(character))
        .next()
        .unwrap_or_default();
    if EXPRESSION_KEYWORDS.contains(&last_word) {
        return false;
    }
    match last {
        '>' => !trimmed.ends_with("=>") && trimmed.contains('<'),
        '?' => trimmed
            .strip_suffix('?')
            .is_some_and(|rest| !rest.ends_with(char::is_whitespace)),
        ']' => true,
        other => is_identifier_character(other),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    // Real: the source file zed-dotnet-target/VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs.
    // Source: zed-dotnet-plan/design/fixtures/W4/source.PhoneNumberUtilsTest.cs
    const PHONE_SOURCE: &str = include_str!("../fixtures/source.PhoneNumberUtilsTest.cs");
    // Real: Roslyn `workspace/symbol` for the class and one method of that file.
    // Source: design/fixtures/W4/workspace-symbol.roslyn.json (ws_symbol_probe.py)
    const WORKSPACE_SYMBOLS: &str = include_str!("../fixtures/workspace-symbol.roslyn.json");
    // SYNTHETIC: design/fixtures/W1/synthetic-lens-project/{Shapes,FileScoped}.cs
    const SHAPES_SOURCE: &str = include_str!("../fixtures/source.synthetic.Shapes.cs");
    const FILE_SCOPED_SOURCE: &str = include_str!("../fixtures/source.synthetic.FileScoped.cs");

    const PHONE_CLASS: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest";
    const PHONE_METHOD: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue";

    fn at(line: u32, character: u32) -> SourcePosition {
        SourcePosition { line, character }
    }

    fn workspace_symbol(query: &str) -> SourcePosition {
        let value: serde_json_lenient::Value =
            serde_json_lenient::from_str(WORKSPACE_SYMBOLS).unwrap();
        let start = &value["ready"][query]["result"][0]["location"]["range"]["start"];
        at(
            start["line"].as_u64().unwrap() as u32,
            start["character"].as_u64().unwrap() as u32,
        )
    }

    #[test]
    fn the_text_scan_lands_where_the_language_server_does() {
        assert_eq!(
            find_declaration_in_text(PHONE_SOURCE, PHONE_CLASS, false),
            Some(workspace_symbol("PhoneNumberUtilsTest"))
        );
        assert_eq!(
            find_declaration_in_text(PHONE_SOURCE, PHONE_METHOD, true),
            Some(workspace_symbol(
                "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"
            ))
        );
    }

    #[test]
    fn the_text_scan_on_shapes() {
        let find = |name, method| find_declaration_in_text(SHAPES_SOURCE, name, method);
        assert_eq!(find("GlobalNamespaceTests", false), Some(at(4, 13)));
        assert_eq!(
            find("GlobalNamespaceTests.InGlobalNamespace", true),
            Some(at(6, 23))
        );
        assert!(find("Synthetic.Block.Outer+Inner", false).is_some());
        assert!(find("Synthetic.Block.Outer+Inner.NestedMethod", true).is_some());
        assert!(find("Synthetic.Block.GenericTests`1.GenericClassMethod", true).is_some());
        assert!(find("Synthetic.Block.SplitTests.SecondHalf", true).is_some());
        assert_eq!(
            find("Synthetic.Other.Outer", false),
            None,
            "another namespace"
        );
        assert_eq!(find("Synthetic.Block.Missing", false), None);
        assert_eq!(find("Synthetic.Block.Outer.Missing", true), None);
        assert_eq!(find("", false), None);
        assert_eq!(
            find_declaration_in_text(
                FILE_SCOPED_SOURCE,
                "Synthetic.File.Scoped.FileScopedTests.Works",
                true
            )
            .is_some(),
            true
        );
    }

    #[test]
    fn the_text_scan_skips_comments_and_longer_names() {
        let source = "namespace N;\n// class Target\npublic class TargetBase { }\npublic class Target\n{\n    // void Go()\n    void GoFurther() { }\n    void Go() { }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "N.Target", false),
            Some(at(3, 13))
        );
        assert_eq!(
            find_declaration_in_text(source, "N.Target.Go", true),
            Some(at(7, 9))
        );
        assert_eq!(
            find_declaration_in_text("namespace NN;\nclass T { }", "N.T", false),
            None
        );
    }

    // SYNTHETIC: every shape the text scan used to get wrong (see the test names).
    #[test]
    fn a_byte_order_mark_does_not_hide_a_namespace_on_the_first_line() {
        let source = "\u{feff}namespace A.B;\r\npublic class C\r\n{\r\n    [Fact]\r\n    public void M() {}\r\n}";
        assert_eq!(
            find_declaration_in_text(source, "A.B.C.M", true),
            Some(at(4, 16))
        );
        assert_eq!(
            find_declaration_in_text(source, "A.B.C", false),
            Some(at(1, 13))
        );
    }

    #[test]
    fn a_call_in_an_earlier_method_is_not_the_declaration() {
        let source = "namespace N;\npublic class T\n{\n    [Fact] public void Other() { M(); }\n    public void Arrow() => M();\n    public void Later()\n    {\n        var x = M();\n        return M();\n    }\n    [Fact]\n    public void M() { }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "N.T.M", true),
            Some(at(11, 16))
        );
    }

    #[test]
    fn block_comments_and_strings_hide_what_they_hold() {
        let source = "namespace N;\n/* class T\n   void M() */\npublic class T\n{\n    string s = \"class T { void M() }\";\n    char c = '\\'';\n    string v = @\"say \"\"M(\"\" \n void M()\";\n    /* M(1); */ public void M() { }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "N.T", false),
            Some(at(3, 13))
        );
        assert_eq!(
            find_declaration_in_text(source, "N.T.M", true),
            Some(at(9, 28))
        );
    }

    #[test]
    fn the_class_is_looked_up_in_the_requested_block_namespace() {
        let source = "namespace First\n{\n    public class C { public void M() { } }\n}\nnamespace Second\n{\n    public class C\n    {\n        public void M() { }\n    }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "First.C", false),
            Some(at(2, 17))
        );
        assert_eq!(
            find_declaration_in_text(source, "Second.C", false),
            Some(at(6, 17))
        );
        assert_eq!(
            find_declaration_in_text(source, "Second.C.M", true),
            Some(at(8, 20))
        );
        assert_eq!(find_declaration_in_text(source, "Third.C", false), None);
    }

    #[test]
    fn nested_block_namespaces_join_into_one_name() {
        let source = "namespace A { namespace B {\n    public class C { }\n} public class D { } }\nnamespace E.F\n{\n    public class G { }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "A.B.C", false),
            Some(at(1, 17))
        );
        assert_eq!(
            find_declaration_in_text(source, "A.D", false),
            Some(at(2, 15))
        );
        assert_eq!(find_declaration_in_text(source, "A.C", false), None);
        assert_eq!(
            find_declaration_in_text(source, "E.F.G", false),
            Some(at(5, 17))
        );
    }

    #[test]
    fn the_text_scan_counts_columns_in_utf16() {
        let source =
            "namespace N;\npublic class T { const string S = \"\u{1F600}\"; void M() { } }\n";
        assert_eq!(
            find_declaration_in_text(source, "N.T.M", true),
            Some(at(1, 45))
        );
    }
    fn cs_files(directory: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path.is_dir() {
                if name != "bin" && name != "obj" {
                    cs_files(&path, files);
                }
            } else if path.extension().is_some_and(|extension| extension == "cs") {
                files.push(path);
            }
        }
    }

    // TEST-STAGE: every real test of zed-dotnet-target must be found by the scan the panel uses for Go to
    // source (class and method, in any .cs file of the project). Reads the target, so it is ignored by
    // default: `dn test dotnet scan_finds_every_real -- --ignored`.
    fn every_listed_test_is_found(list: &str, project_directory: &str) {
        let tests = crate::parse_list_tests(list).unwrap();
        let mut files = Vec::new();
        cs_files(std::path::Path::new(project_directory), &mut files);
        let sources: Vec<String> = files
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut missing_class = Vec::new();
        let mut missing_method = Vec::new();
        for test in tests.iter().filter(|test| test.qualified) {
            let class_name = test
                .namespace
                .iter()
                .map(String::as_str)
                .chain(std::iter::once(test.class.as_str()))
                .collect::<Vec<_>>()
                .join(".");
            let method_name = format!("{class_name}.{}", test.method);
            if !seen.insert(method_name.clone()) {
                continue;
            }
            if !sources
                .iter()
                .any(|source| find_declaration_in_text(source, &class_name, false).is_some())
            {
                missing_class.push(class_name.clone());
            } else if !sources
                .iter()
                .any(|source| find_declaration_in_text(source, &method_name, true).is_some())
            {
                missing_method.push(method_name);
            }
        }
        assert!(
            missing_class.is_empty() && missing_method.is_empty(),
            "{} of {} methods: classes not found {:?}; methods not found {:?}",
            missing_class.len() + missing_method.len(),
            seen.len(),
            &missing_class[..missing_class.len().min(10)],
            &missing_method[..missing_method.len().min(10)],
        );
    }

    #[test]
    #[ignore = "reads /Users/matheussantos/Projects/zed-dotnet-target"]
    fn scan_finds_every_real_unit_test() {
        every_listed_test_is_found(
            include_str!("../fixtures/list-tests.UnitTest.stdout.txt"),
            "/Users/matheussantos/Projects/zed-dotnet-target/VendorSmart.Core.Api.UnitTest",
        );
    }

    #[test]
    #[ignore = "reads /Users/matheussantos/Projects/zed-dotnet-target"]
    fn scan_finds_every_real_integration_test() {
        every_listed_test_is_found(
            include_str!("../fixtures/list-tests.IntegrationTest.stdout.txt"),
            "/Users/matheussantos/Projects/zed-dotnet-target/VendorSmart.Core.Api.IntegrationTest",
        );
    }

    // SYNTHETIC: CRLF line endings and a class name that is a prefix of another.
    #[test]
    fn crlf_sources_and_prefix_names() {
        let source = "namespace N;\r\npublic class TTT {\r\n  public void M() { }\r\n}\r\npublic class T {\r\n  public void M() { }\r\n}\r\n";
        assert_eq!(
            find_declaration_in_text(source, "N.T", false),
            Some(at(4, 13))
        );
        assert_eq!(
            find_declaration_in_text(source, "N.T.M", true),
            Some(at(5, 14))
        );
    }
}
