use crate::test_filter::escape_filter_value;

/// A line and a UTF-16 column, both zero-based, as language servers report them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourcePosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceSymbolKind {
    Namespace,
    /// Class, struct or interface.
    Type,
    Method,
    Other,
}

/// One node of a language server's `textDocument/documentSymbol` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSymbol {
    /// Roslyn's text: `Name`, `Generic<T>` for types, `Method(string, int) : void` for methods, the
    /// dotted name for a namespace.
    pub name: String,
    pub kind: SourceSymbolKind,
    pub start: SourcePosition,
    pub end: SourcePosition,
    /// Where the symbol's name starts: for a method with attributes, after the attribute lines
    /// that `start` includes.
    pub selection_start: SourcePosition,
    pub children: Vec<SourceSymbol>,
}

/// What a `Run Test` or `Run All Tests` code lens points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestTarget {
    /// `Namespace.Class.Method`; nested classes are joined with `+`, a generic class carries its
    /// arity (`GenericTests`1`), as VSTest spells them.
    Method { fully_qualified_name: String },
    /// `Namespace.Class`, nested classes included.
    Class { fully_qualified_name: String },
}

impl TestTarget {
    pub fn fully_qualified_name(&self) -> &str {
        match self {
            TestTarget::Method {
                fully_qualified_name,
            }
            | TestTarget::Class {
                fully_qualified_name,
            } => fully_qualified_name,
        }
    }

    /// The `--filter` value, one argv entry (never pass it through a shell). A method uses `=`, so
    /// `Foo` never runs `FooBar`, and runs every theory row and overload. A class uses `~` on
    /// `Name.` and `Name+`, so tests of nested classes run and a class that merely starts with the
    /// same letters does not.
    pub fn filter(&self) -> String {
        let name = escape_filter_value(self.fully_qualified_name());
        match self {
            TestTarget::Method { .. } => format!("FullyQualifiedName={name}"),
            TestTarget::Class { .. } => {
                format!("FullyQualifiedName~{name}.|FullyQualifiedName~{name}+")
            }
        }
    }

    /// The name shown in a task label: the last one or two segments.
    pub fn short_name(&self) -> String {
        let name = self.fully_qualified_name();
        let mut segments = name.rsplit('.');
        let last = segments.next().unwrap_or(name);
        match (self, segments.next()) {
            (TestTarget::Method { .. }, Some(class)) => {
                format!("{}.{last}", class.rsplit('+').next().unwrap_or(class))
            }
            _ => last.rsplit('+').next().unwrap_or(last).to_string(),
        }
    }
}

/// The test the code lens at `position` stands for. The symbols that contain the position are
/// followed from the outside in: namespaces joined with `.`, types with `+`, then the method.
/// `None` when the innermost symbol is neither a method inside a type nor a type.
pub fn test_target_at(symbols: &[SourceSymbol], position: SourcePosition) -> Option<TestTarget> {
    test_target_with_row(symbols, position).map(|(target, _)| target)
}

/// `test_target_at`, and the 0-based row of the target's name: the row a code lens for it sits on.
pub fn test_target_with_row(
    symbols: &[SourceSymbol],
    position: SourcePosition,
) -> Option<(TestTarget, u32)> {
    let mut chain = Vec::new();
    let mut level = symbols;
    while let Some(symbol) = level
        .iter()
        .find(|symbol| symbol.start <= position && position <= symbol.end)
    {
        chain.push(symbol);
        level = &symbol.children;
    }

    let innermost = chain.last()?;
    let namespace: Vec<&str> = chain
        .iter()
        .filter(|symbol| symbol.kind == SourceSymbolKind::Namespace)
        .map(|symbol| symbol.name.as_str())
        .collect();
    let types: Vec<String> = chain
        .iter()
        .filter(|symbol| symbol.kind == SourceSymbolKind::Type)
        .map(|symbol| type_name(&symbol.name))
        .collect();
    if types.is_empty() {
        return None;
    }
    let mut fully_qualified_name = namespace.join(".");
    if !fully_qualified_name.is_empty() {
        fully_qualified_name.push('.');
    }
    fully_qualified_name.push_str(&types.join("+"));

    let row = innermost.selection_start.line;
    match innermost.kind {
        SourceSymbolKind::Method => {
            fully_qualified_name.push('.');
            fully_qualified_name.push_str(method_name(&innermost.name));
            Some((
                TestTarget::Method {
                    fully_qualified_name,
                },
                row,
            ))
        }
        SourceSymbolKind::Type => Some((
            TestTarget::Class {
                fully_qualified_name,
            },
            row,
        )),
        SourceSymbolKind::Namespace | SourceSymbolKind::Other => None,
    }
}

/// `GenericTests<T, U>` becomes ``GenericTests`2``.
fn type_name(name: &str) -> String {
    let Some(open) = name.find('<') else {
        return name.to_string();
    };
    let mut depth = 0usize;
    let mut arity = 1usize;
    for character in name.get(open..).unwrap_or_default().chars() {
        match character {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 1 => arity += 1,
            _ => {}
        }
    }
    format!("{}`{arity}", name.get(..open).unwrap_or(name))
}

/// `Name(string, int) : void` and `Name<T>(T value) : void` both become `Name`.
fn method_name(name: &str) -> &str {
    let end = name.find(['(', '<']).unwrap_or(name.len());
    name.get(..end).unwrap_or(name)
}

/// The project file of the deepest directory that contains `file_path`; with two project files in
/// that directory, the one that sorts first. Paths are relative to one root and use `/`.
pub fn nearest_project<'a>(file_path: &str, project_paths: &[&'a str]) -> Option<&'a str> {
    project_paths
        .iter()
        .copied()
        .filter_map(|project_path| {
            let directory = project_path
                .rsplit_once('/')
                .map(|(directory, _)| directory)
                .unwrap_or_default();
            let contains = directory.is_empty()
                || file_path
                    .strip_prefix(directory)
                    .is_some_and(|rest| rest.starts_with('/'));
            contains.then_some((directory.len(), project_path))
        })
        .max_by(|(left_depth, left), (right_depth, right)| {
            left_depth.cmp(right_depth).then_with(|| right.cmp(left))
        })
        .map(|(_, project_path)| project_path)
}

/// Every `Process Id: N, Name: M` line of what `dotnet test` printed with `VSTEST_HOST_DEBUG=1`,
/// first occurrence of each id, in order. A project with several target frameworks prints one per
/// test host.
pub fn process_ids(output: &str) -> Vec<u32> {
    let mut ids = Vec::new();
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("Process Id: ") else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(id) = digits.parse::<u32>()
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// The test program `dotnet test` started for the run that writes to `results_directory`, among
/// the command lines of the running processes. The Testing Platform shows nothing of a program
/// that waits for a debugger (`--debug`) until it ends, so its process id cannot be read from the
/// output; `dotnet test` passes it the run's own `--results-directory` and `--dotnet-test-pipe`.
pub fn testing_platform_host<'a>(
    processes: impl IntoIterator<Item = (u32, &'a [String])>,
    results_directory: &str,
) -> Option<u32> {
    processes.into_iter().find_map(|(process_id, arguments)| {
        let has_pipe = arguments
            .iter()
            .any(|argument| argument == "--dotnet-test-pipe");
        let writes_here = arguments
            .windows(2)
            .any(|pair| matches!(pair, [name, value] if name == "--results-directory" && value == results_directory));
        (has_pipe && writes_here).then_some(process_id)
    })
}

/// Test target resolved directly from a C# Tree-sitter syntax tree at a buffer offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTestTarget {
    pub target: TestTarget,
    /// Zero-based row of the method or type identifier name.
    pub row: u32,
}

fn is_type_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration" | "struct_declaration" | "record_declaration"
    )
}

fn is_namespace_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "namespace_declaration" | "file_scoped_namespace_declaration"
    )
}

fn node_text<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> Option<&'a str> {
    source.get(node.byte_range()).map(str::trim)
}

fn attribute_simple_base<'a>(attribute: tree_sitter::Node<'_>, source: &'a str) -> Option<&'a str> {
    let name_node = attribute.child_by_field_name("name")?;
    let raw = node_text(name_node, source)?;
    let before_generic = raw.split('<').next().unwrap_or(raw).trim();
    let simple = before_generic
        .rsplit('.')
        .next()
        .unwrap_or(before_generic)
        .trim();
    Some(crate::without_attribute_suffix(simple))
}

fn is_test_method(
    method_node: tree_sitter::Node<'_>,
    source: &str,
    extra_test_attributes: &[&str],
    extra_test_rows: &[u32],
) -> bool {
    if let Some(name_node) = method_node.child_by_field_name("name") {
        let row = name_node.start_position().row as u32;
        if extra_test_rows.contains(&row) {
            return true;
        }
    }
    let mut cursor = method_node.walk();
    for child in method_node.children(&mut cursor) {
        if child.kind() != "attribute_list" {
            continue;
        }
        let mut attr_cursor = child.walk();
        for attr in child.children(&mut attr_cursor) {
            if attr.kind() != "attribute" {
                continue;
            }
            let Some(base) = attribute_simple_base(attr, source) else {
                continue;
            };
            if crate::TEST_ATTRIBUTES.contains(&base) || extra_test_attributes.contains(&base) {
                return true;
            }
        }
    }
    false
}

fn type_contains_test(
    type_node: tree_sitter::Node<'_>,
    source: &str,
    extra_test_attributes: &[&str],
    extra_test_rows: &[u32],
) -> bool {
    if let Some(name_node) = type_node.child_by_field_name("name") {
        let row = name_node.start_position().row as u32;
        if extra_test_rows.contains(&row) {
            return true;
        }
    }
    let Some(body) = type_node.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    for member in body.children(&mut cursor) {
        if member.kind() == "method_declaration"
            && is_test_method(member, source, extra_test_attributes, extra_test_rows)
        {
            return true;
        }
        if is_type_declaration(member.kind())
            && type_contains_test(member, source, extra_test_attributes, extra_test_rows)
        {
            return true;
        }
    }
    false
}

fn type_arity(type_node: tree_sitter::Node<'_>) -> usize {
    let params = type_node
        .child_by_field_name("type_parameters")
        .or_else(|| {
            let mut cursor = type_node.walk();
            type_node
                .children(&mut cursor)
                .find(|child| child.kind() == "type_parameter_list")
        });
    let Some(params) = params else {
        return 0;
    };
    let mut cursor = params.walk();
    params
        .children(&mut cursor)
        .filter(|child| child.kind() == "type_parameter")
        .count()
}

fn qualified_type_name(
    namespaces: &[tree_sitter::Node<'_>],
    types: &[tree_sitter::Node<'_>],
    source: &str,
) -> Option<String> {
    let mut parts = Vec::new();
    for ns in namespaces {
        let name_node = ns.child_by_field_name("name")?;
        let text = node_text(name_node, source)?;
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }
    let mut type_parts = Vec::with_capacity(types.len());
    for ty in types {
        let name_node = ty.child_by_field_name("name")?;
        let name = node_text(name_node, source)?;
        if name.is_empty() {
            return None;
        }
        let arity = type_arity(*ty);
        if arity > 0 {
            type_parts.push(format!("{name}`{arity}"));
        } else {
            type_parts.push(name.to_string());
        }
    }
    if type_parts.is_empty() {
        return None;
    }
    let class_name = type_parts.join("+");
    if parts.is_empty() {
        Some(class_name)
    } else {
        Some(format!("{}.{class_name}", parts.join(".")))
    }
}

/// Resolves the test target at `byte_offset` from a C# Tree-sitter syntax tree:
/// - Inside a test method (its attributes, signature, or body) -> `TestTarget::Method`.
/// - Inside a test class outside any test method (header, fields, helpers, blank lines) ->
///   `TestTarget::Class`.
/// - Outside any test class or inside a non-test class -> `None`.
pub fn test_target_in_syntax_tree(
    root: tree_sitter::Node<'_>,
    source: &str,
    byte_offset: usize,
    extra_test_attributes: &[&str],
    extra_test_rows: &[u32],
) -> Option<SourceTestTarget> {
    if source.is_empty() {
        return None;
    }
    let clamped = byte_offset.min(source.len().saturating_sub(1));
    let mut cursor_node = root.descendant_for_byte_range(clamped, clamped)?;

    let mut enclosing_method = None;
    let mut types = Vec::new();
    let mut namespaces = Vec::new();

    loop {
        let kind = cursor_node.kind();
        if kind == "method_declaration" && enclosing_method.is_none() {
            enclosing_method = Some(cursor_node);
        } else if is_type_declaration(kind) {
            types.push(cursor_node);
        } else if is_namespace_declaration(kind) {
            namespaces.push(cursor_node);
        }
        match cursor_node.parent() {
            Some(parent) => cursor_node = parent,
            None => break,
        }
    }

    types.reverse();
    namespaces.reverse();

    if namespaces.is_empty() {
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if child.kind() == "file_scoped_namespace_declaration" && child.start_byte() <= clamped
            {
                namespaces.push(child);
            }
        }
    }

    if types.is_empty() {
        return None;
    }

    if let Some(method_node) = enclosing_method
        && is_test_method(method_node, source, extra_test_attributes, extra_test_rows)
        && let Some(class_fqn) = qualified_type_name(&namespaces, &types, source)
        && let Some(name_node) = method_node.child_by_field_name("name")
        && let Some(method_name) = node_text(name_node, source)
        && !method_name.is_empty()
    {
        return Some(SourceTestTarget {
            target: TestTarget::Method {
                fully_qualified_name: format!("{class_fqn}.{method_name}"),
            },
            row: name_node.start_position().row as u32,
        });
    }

    for index in (0..types.len()).rev() {
        if type_contains_test(types[index], source, extra_test_attributes, extra_test_rows)
            && let Some(class_fqn) = qualified_type_name(&namespaces, &types[..=index], source)
            && let Some(name_node) = types[index].child_by_field_name("name")
        {
            return Some(SourceTestTarget {
                target: TestTarget::Class {
                    fully_qualified_name: class_fqn,
                },
                row: name_node.start_position().row as u32,
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::parse_list_tests;
    use crate::test_support::symbols_from_lsp_json;

    // Real: Roslyn LS 5.14 `textDocument/documentSymbol` and `textDocument/codeLens` (tests code
    // lens on) for vs-core-api-net11/VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs.
    // Source: zed-dotnet-plan/design/fixtures/W1/{symbols,codelens}.PhoneNumberUtilsTest.json
    // (SOURCES.txt has the command).
    const PHONE_SYMBOLS: &str = include_str!("../fixtures/symbols.PhoneNumberUtilsTest.json");
    const PHONE_LENSES: &str = include_str!("../fixtures/codelens.PhoneNumberUtilsTest.json");
    // Real: vs-core-api-net11/VendorSmart.Core.Api.UnitTest/UseCases/CheckDuplicateVendorCommandHandlerTest.cs
    // (32 methods, 66 lenses). Source: zed-dotnet-plan/design/fixtures/W1/{symbols,codelens}.CheckDuplicateVendorCommandHandlerTest.json
    const DUPLICATE_SYMBOLS: &str =
        include_str!("../fixtures/symbols.CheckDuplicateVendorCommandHandlerTest.json");
    const DUPLICATE_LENSES: &str =
        include_str!("../fixtures/codelens.CheckDuplicateVendorCommandHandlerTest.json");
    // Real: vs-core-api-net11/VendorSmart.Core.Vendors/UseCases/VendorManagement/UpdateVendorHandler.cs
    // (not a test file). Source: zed-dotnet-plan/design/fixtures/W1/codelens.UpdateVendorHandler.json
    const NON_TEST_LENSES: &str = include_str!("../fixtures/codelens.UpdateVendorHandler.json");
    // Real: vs-core-api-net11/VendorSmart.Core.Api.IntegrationTest/Endpoint/ManagersTest.cs (two
    // `[Fact]` and two `[LoadTestFact]`). Source: zed-dotnet-plan/design/fixtures/W1/codelens.ManagersTest.json
    const MANAGERS_LENSES: &str = include_str!("../fixtures/codelens.ManagersTest.json");
    // SYNTHETIC: zed-dotnet-plan/design/fixtures/W1/synthetic-lens-project/{Shapes,FileScoped,OtherFrameworks}.cs
    // through the same two requests.
    const SHAPES_SYMBOLS: &str = include_str!("../fixtures/symbols.synthetic.Shapes.json");
    const SHAPES_LENSES: &str = include_str!("../fixtures/codelens.synthetic.Shapes.json");
    const FILE_SCOPED_SYMBOLS: &str = include_str!("../fixtures/symbols.synthetic.FileScoped.json");
    const FILE_SCOPED_LENSES: &str = include_str!("../fixtures/codelens.synthetic.FileScoped.json");
    const OTHER_SYMBOLS: &str = include_str!("../fixtures/symbols.synthetic.OtherFrameworks.json");
    const OTHER_LENSES: &str = include_str!("../fixtures/codelens.synthetic.OtherFrameworks.json");

    fn lens_starts(lenses_json: &str, title: &str) -> Vec<SourcePosition> {
        let lenses: serde_json_lenient::Value =
            serde_json_lenient::from_str(lenses_json).expect("fixture is JSON");
        lenses
            .as_array()
            .expect("array")
            .iter()
            .filter(|lens| lens["command"]["title"] == title)
            .map(|lens| SourcePosition {
                line: lens["range"]["start"]["line"].as_u64().expect("line") as u32,
                character: lens["range"]["start"]["character"]
                    .as_u64()
                    .expect("character") as u32,
            })
            .collect()
    }

    fn targets(
        symbols: &[SourceSymbol],
        lenses_json: &str,
        title: &str,
    ) -> Vec<Option<TestTarget>> {
        lens_starts(lenses_json, title)
            .into_iter()
            .map(|position| test_target_at(symbols, position))
            .collect()
    }

    fn method(name: &str) -> TestTarget {
        TestTarget::Method {
            fully_qualified_name: name.to_string(),
        }
    }

    fn class(name: &str) -> TestTarget {
        TestTarget::Class {
            fully_qualified_name: name.to_string(),
        }
    }

    #[test]
    fn real_file_methods_and_class_from_their_lenses() {
        let symbols = symbols_from_lsp_json(PHONE_SYMBOLS);
        let prefix = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest";
        assert_eq!(
            targets(&symbols, PHONE_LENSES, "Run Test"),
            [
                "ToCanonical_ShouldStripFormattingAndPrependCountryCode",
                "ToCanonical_ShouldReturnNull_ForEmptyOrFormattingOnlyInput",
                "ToCanonical_ShouldNotPrependCountryCode_ForPartialInput",
                "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue",
            ]
            .map(|name| Some(method(&format!("{prefix}.{name}"))))
        );
        assert_eq!(
            targets(&symbols, PHONE_LENSES, "Run All Tests"),
            [Some(class(prefix))]
        );
    }

    #[test]
    fn real_file_every_lens_has_a_target_and_methods_are_unique() {
        let symbols = symbols_from_lsp_json(DUPLICATE_SYMBOLS);
        let mut all_lenses = 0;
        for title in ["Run Test", "Debug Test", "Run All Tests", "Debug All Tests"] {
            let found = targets(&symbols, DUPLICATE_LENSES, title);
            assert!(found.iter().all(Option::is_some), "{title}: {found:?}");
            all_lenses += found.len();
        }
        assert_eq!(all_lenses, 66);

        let run = targets(&symbols, DUPLICATE_LENSES, "Run Test");
        assert_eq!(run.len(), 32);
        let distinct: HashSet<&str> = run
            .iter()
            .flatten()
            .map(TestTarget::fully_qualified_name)
            .collect();
        assert_eq!(distinct.len(), 32);
        assert!(
            run.iter()
                .flatten()
                .all(|target| matches!(target, TestTarget::Method { .. }))
        );
        assert_eq!(run, targets(&symbols, DUPLICATE_LENSES, "Debug Test"));
        assert_eq!(
            targets(&symbols, DUPLICATE_LENSES, "Run All Tests"),
            targets(&symbols, DUPLICATE_LENSES, "Debug All Tests")
        );
    }

    #[test]
    fn real_non_test_file_has_no_lens_and_loadtestfact_has_none() {
        assert!(lens_starts(NON_TEST_LENSES, "Run Test").is_empty());
        assert!(lens_starts(NON_TEST_LENSES, "Run All Tests").is_empty());

        // The file has four attributed methods; the two `[LoadTestFact]` ones (a class that
        // derives `FactAttribute`) get no lens from Roslyn: 2 methods and 1 class, each twice.
        let symbols = symbols_from_lsp_json(include_str!("../fixtures/symbols.ManagersTest.json"));
        let lenses: serde_json_lenient::Value =
            serde_json_lenient::from_str(MANAGERS_LENSES).expect("fixture is JSON");
        assert_eq!(lenses.as_array().map(Vec::len), Some(6));
        assert_eq!(targets(&symbols, MANAGERS_LENSES, "Run Test").len(), 2);
        assert_eq!(targets(&symbols, MANAGERS_LENSES, "Run All Tests").len(), 1);
    }

    #[test]
    fn synthetic_shapes() {
        let symbols = symbols_from_lsp_json(SHAPES_SYMBOLS);
        let names: Vec<String> = lens_starts(SHAPES_LENSES, "Run Test")
            .into_iter()
            .chain(lens_starts(SHAPES_LENSES, "Run All Tests"))
            .map(|position| {
                test_target_at(&symbols, position)
                    .expect("every lens has a target")
                    .fully_qualified_name()
                    .to_string()
            })
            .collect();
        for expected in [
            "GlobalNamespaceTests.InGlobalNamespace",
            "Synthetic.Block.Outer+Inner.NestedMethod",
            "Synthetic.Block.Outer.OuterMethod",
            "Synthetic.Block.Outer.Overloaded",
            "Synthetic.Block.GenericTests`1.GenericClassMethod",
            "Synthetic.Block.SplitTests.SecondHalf",
            "GlobalNamespaceTests",
            "Synthetic.Block.Outer",
            "Synthetic.Block.Outer+Inner",
            "Synthetic.Block.GenericTests`1",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "{expected} in {names:?}"
            );
        }
    }

    #[test]
    fn synthetic_file_scoped_and_other_frameworks() {
        let symbols = symbols_from_lsp_json(FILE_SCOPED_SYMBOLS);
        assert!(
            targets(&symbols, FILE_SCOPED_LENSES, "Run Test")
                .contains(&Some(method("Synthetic.File.Scoped.FileScopedTests.Works")))
        );

        let symbols = symbols_from_lsp_json(OTHER_SYMBOLS);
        let found = targets(&symbols, OTHER_LENSES, "Run Test");
        assert!(found.contains(&Some(method("Synthetic.Other.NUnitTests.NUnitTest"))));
        assert!(found.contains(&Some(method("Synthetic.Other.MsTestTests.MsTestMethod"))));
    }

    #[test]
    fn positions_outside_any_type_have_no_target() {
        let symbols = symbols_from_lsp_json(PHONE_SYMBOLS);
        let on_using = SourcePosition {
            line: 0,
            character: 3,
        };
        assert_eq!(test_target_at(&symbols, on_using), None);
        let on_namespace_line = SourcePosition {
            line: 4,
            character: 12,
        };
        assert_eq!(test_target_at(&symbols, on_namespace_line), None);
        assert_eq!(test_target_at(&[], on_using), None);
    }

    #[test]
    fn filters() {
        assert_eq!(method("A.B.C.M").filter(), "FullyQualifiedName=A.B.C.M");
        assert_eq!(
            class("A.B.C").filter(),
            "FullyQualifiedName~A.B.C.|FullyQualifiedName~A.B.C+"
        );
        assert_eq!(
            method("Synthetic.Block.GenericTests`1.GenericClassMethod").filter(),
            "FullyQualifiedName=Synthetic.Block.GenericTests`1.GenericClassMethod"
        );
    }

    #[test]
    fn short_names() {
        assert_eq!(
            method("A.B.Outer+Inner.NestedMethod").short_name(),
            "Inner.NestedMethod"
        );
        assert_eq!(method("GlobalTests.M").short_name(), "GlobalTests.M");
        assert_eq!(class("A.B.Outer+Inner").short_name(), "Inner");
        assert_eq!(class("A.B.C").short_name(), "C");
    }

    #[test]
    fn type_and_method_names() {
        assert_eq!(type_name("Plain"), "Plain");
        assert_eq!(type_name("G<T>"), "G`1");
        assert_eq!(type_name("G<T, U>"), "G`2");
        assert_eq!(type_name("G<List<int>, U>"), "G`2");
        assert_eq!(method_name("M(string, int) : void"), "M");
        assert_eq!(method_name("M<T>(T value) : void"), "M");
        assert_eq!(method_name("M"), "M");
    }

    #[test]
    fn nearest_project_picks_the_deepest_directory() {
        let projects = [
            "VendorSmart.Core.Api.UnitTest/VendorSmart.Core.Api.UnitTest.csproj",
            "VendorSmart.Core.Api.UnitTest.Extra/Extra.csproj",
            "VendorSmart.Core.Api.UnitTest/Sub/Sub.csproj",
            "Root.csproj",
        ];
        assert_eq!(
            nearest_project("VendorSmart.Core.Api.UnitTest/Utils/T.cs", &projects),
            Some("VendorSmart.Core.Api.UnitTest/VendorSmart.Core.Api.UnitTest.csproj")
        );
        assert_eq!(
            nearest_project("VendorSmart.Core.Api.UnitTest/Sub/Deep/T.cs", &projects),
            Some("VendorSmart.Core.Api.UnitTest/Sub/Sub.csproj")
        );
        assert_eq!(
            nearest_project("Other/T.cs", &projects),
            Some("Root.csproj")
        );
        assert_eq!(nearest_project("Other/T.cs", &projects[..3]), None);
        assert_eq!(
            nearest_project("a/T.cs", &["a/Z.csproj", "a/B.csproj"]),
            Some("a/B.csproj")
        );
    }

    // Real: `VSTEST_HOST_DEBUG=1 dotnet test ... --filter ...` on vs-core-api-net11 (2026-11-18),
    // stdout through a pipe; the same through a PTY with `--tl:off`. Source:
    // zed-dotnet-plan/design/fixtures/W1/vstest-host-debug.*.txt (SOURCES.txt has the commands).
    const PIPE_OUTPUT: &str = include_str!("../fixtures/vstest-host-debug.nobuild.pipe.txt");
    const PTY_OUTPUT: &str = include_str!("../fixtures/vstest-host-debug.attach-run.pty.txt");
    // Real: the same through a PTY without `--tl:off`; the terminal logger swallows the line.
    const HIDDEN_OUTPUT: &str =
        include_str!("../fixtures/vstest-host-debug.terminal-logger-hides-pid.nobuild.pty.txt");
    const HIDDEN_BUILD_OUTPUT: &str =
        include_str!("../fixtures/vstest-host-debug.terminal-logger-hides-pid.build.pty.txt");

    #[test]
    fn process_ids_from_real_output() {
        assert_eq!(process_ids(PIPE_OUTPUT), [77965]);
        assert_eq!(process_ids(PTY_OUTPUT), [84318]);
        assert_eq!(process_ids(HIDDEN_OUTPUT), Vec::<u32>::new());
    }

    #[test]
    fn process_ids_ignore_the_terminal_logger_build_output() {
        assert!(HIDDEN_BUILD_OUTPUT.len() > 9000);
        assert_eq!(process_ids(HIDDEN_BUILD_OUTPUT), Vec::<u32>::new());
    }

    #[test]
    fn process_ids_synthetic_edge_cases() {
        let two_hosts = "Process Id: 11, Name: dotnet\nother\nProcess Id: 22, Name: dotnet\nProcess Id: 11, Name: dotnet\n";
        assert_eq!(process_ids(two_hosts), [11, 22]);
        assert_eq!(process_ids("  Process Id: 5\r\n"), [5]);
        assert_eq!(
            process_ids("Process Id: , Name: x\nProcess Id: abc"),
            Vec::<u32>::new()
        );
        assert_eq!(
            process_ids("Process Id: 99999999999999999999"),
            Vec::<u32>::new()
        );
        assert_eq!(process_ids(""), Vec::<u32>::new());
    }

    fn symbol(
        name: &str,
        kind: SourceSymbolKind,
        start: (u32, u32),
        end: (u32, u32),
        children: Vec<SourceSymbol>,
    ) -> SourceSymbol {
        SourceSymbol {
            name: name.to_string(),
            kind,
            start: SourcePosition {
                line: start.0,
                character: start.1,
            },
            end: SourcePosition {
                line: end.0,
                character: end.1,
            },
            selection_start: SourcePosition {
                line: start.0,
                character: start.1,
            },
            children,
        }
    }

    fn at(line: u32, character: u32) -> SourcePosition {
        SourcePosition { line, character }
    }

    // SYNTHETIC (hand written): nested block namespaces, a struct, a generic method in a generic
    // class, a property, and a method that sits directly in a namespace.
    fn synthetic_tree() -> Vec<SourceSymbol> {
        use SourceSymbolKind::*;
        vec![symbol(
            "Outer",
            Namespace,
            (0, 0),
            (40, 1),
            vec![symbol(
                "Inner",
                Namespace,
                (1, 4),
                (39, 5),
                vec![
                    symbol(
                        "Holder<T, U>",
                        Type,
                        (2, 8),
                        (20, 9),
                        vec![
                            symbol("Value : int", Other, (3, 12), (3, 30), vec![]),
                            symbol("Run<V>(V input) : void", Method, (5, 12), (8, 13), vec![]),
                        ],
                    ),
                    symbol(
                        "Point",
                        Type,
                        (22, 8),
                        (30, 9),
                        vec![symbol("Check() : void", Method, (24, 12), (26, 13), vec![])],
                    ),
                    symbol("Stray() : void", Method, (32, 8), (34, 9), vec![]),
                ],
            )],
        )]
    }

    #[test]
    fn synthetic_nested_namespaces_generic_method_and_struct() {
        let symbols = synthetic_tree();
        assert_eq!(
            test_target_at(&symbols, at(5, 17)),
            Some(method("Outer.Inner.Holder`2.Run"))
        );
        assert_eq!(
            test_target_at(&symbols, at(2, 15)),
            Some(class("Outer.Inner.Holder`2"))
        );
        assert_eq!(
            test_target_at(&symbols, at(24, 17)),
            Some(method("Outer.Inner.Point.Check"))
        );
    }

    #[test]
    fn synthetic_non_test_symbols_have_no_target() {
        let symbols = synthetic_tree();
        assert_eq!(test_target_at(&symbols, at(3, 14)), None, "a property");
        assert_eq!(
            test_target_at(&symbols, at(33, 10)),
            None,
            "method outside a type"
        );
        assert_eq!(test_target_at(&symbols, at(1, 6)), None, "a namespace");
        assert_eq!(
            test_target_at(&symbols, at(50, 0)),
            None,
            "past the end of the file"
        );
    }

    #[test]
    fn synthetic_symbol_ranges_include_both_ends() {
        let symbols = synthetic_tree();
        let check = Some(method("Outer.Inner.Point.Check"));
        assert_eq!(test_target_at(&symbols, at(24, 12)), check);
        assert_eq!(test_target_at(&symbols, at(26, 13)), check);
        assert_eq!(
            test_target_at(&symbols, at(26, 14)),
            Some(class("Outer.Inner.Point")),
            "just past the method is the class"
        );
        assert_eq!(
            test_target_at(&symbols, at(23, 0)),
            Some(class("Outer.Inner.Point"))
        );
    }

    #[test]
    fn synthetic_special_characters_in_a_name_are_escaped_in_the_filter() {
        let target = method("A.B(1).M|N");
        assert_eq!(
            target.filter(),
            format!(
                "FullyQualifiedName={}",
                crate::escape_filter_value("A.B(1).M|N")
            )
        );
        assert_ne!(target.filter(), "FullyQualifiedName=A.B(1).M|N");
        assert_eq!(
            method("A.GenericTests`1.M").short_name(),
            "GenericTests`1.M"
        );
    }

    #[test]
    fn synthetic_process_ids_in_awkward_output() {
        assert_eq!(
            process_ids("\x1b[1mProcess Id: 5, Name: dotnet\x1b[0m"),
            [5]
        );
        assert_eq!(process_ids("Process Id:12"), Vec::<u32>::new());
        assert_eq!(process_ids("Process Id: -4"), Vec::<u32>::new());
        assert_eq!(process_ids("Process Id: 4294967295"), [u32::MAX]);
        assert_eq!(process_ids("Process Id: 4294967296"), Vec::<u32>::new());
        assert_eq!(
            process_ids("Host debugging is enabled.\nProcess Id: 8, Name: dotnet\nWaiting"),
            [8]
        );
    }

    #[test]
    fn synthetic_nearest_project_edge_cases() {
        assert_eq!(nearest_project("a/T.cs", &[]), None);
        assert_eq!(nearest_project("T.cs", &["sub/S.csproj"]), None);
        assert_eq!(
            nearest_project("T.cs", &["Root.csproj"]),
            Some("Root.csproj")
        );
        assert_eq!(
            nearest_project("a/b/T.cs", &["a/b", "a/b/Fake.csproj"]),
            Some("a/b/Fake.csproj"),
            "only a path with a directory part that is an ancestor counts"
        );
    }

    #[test]
    fn real_loadtestfact_methods_exist_in_symbols_but_not_in_lenses() {
        let symbols = symbols_from_lsp_json(include_str!("../fixtures/symbols.ManagersTest.json"));
        let lensed: HashSet<String> = targets(&symbols, MANAGERS_LENSES, "Run Test")
            .into_iter()
            .flatten()
            .map(|target| target.fully_qualified_name().to_string())
            .collect();
        assert_eq!(lensed.len(), 2);
        assert!(lensed.iter().all(|name| name.contains("ManagersTest.")));
    }

    // Real: `dotnet test --list-tests` of vs-core-api-net11's unit test project (1144 rows).
    // Source: zed-dotnet-plan/design/fixtures/W0/list-tests.UnitTest.stdout.txt
    const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");

    #[test]
    fn class_filter_never_matches_another_class_by_substring() {
        let tests = parse_list_tests(UNIT_TEST_LIST).expect("fixture lists tests");
        assert_eq!(tests.len(), 1144);

        let names: Vec<String> = tests
            .iter()
            .filter(|test| test.qualified && !test.class.is_empty())
            .map(|test| {
                let mut name = test.namespace.join(".");
                if !name.is_empty() {
                    name.push('.');
                }
                format!("{name}{}.{}", test.class, test.method)
            })
            .collect();
        let classes: HashSet<String> = names
            .iter()
            .filter_map(|name| name.rsplit_once('.').map(|(class, _)| class.to_string()))
            .collect();
        assert!(classes.len() > 50, "{} classes", classes.len());

        for class in &classes {
            let matched: Vec<&String> = names
                .iter()
                .filter(|name| {
                    name.contains(&format!("{class}.")) || name.contains(&format!("{class}+"))
                })
                .collect();
            let owned: Vec<&String> = names
                .iter()
                .filter(|name| {
                    name.starts_with(&format!("{class}.")) || name.starts_with(&format!("{class}+"))
                })
                .collect();
            assert_eq!(matched, owned, "class {class}");
        }
    }

    // Real: Roslyn LS 5.14 `textDocument/codeLens` (tests code lens on) and `textDocument/documentSymbol`
    // for all 89 test files of VendorSmart.Core.Api.UnitTest that have a lens, reduced to
    // {path, lenses: [{title, line, character}], symbols: namespace/type/method nodes only}.
    // Source: zed-dotnet-plan/reports/W1-scrutiny/out/dump.json (dump_lenses.py on the target).
    const UNIT_CORPUS: &str =
        include_str!("../fixtures/real-corpus.UnitTest.lenses-and-symbols.json");

    // The 89 real unit test files against `dotnet test --list-tests` of the same
    // project. Every Run Test lens must resolve to exactly one listed test name, every listed
    // qualified test must have a lens, and Run/Debug and Run All/Debug All must agree.
    #[test]
    fn real_unit_corpus_lenses_resolve_to_exactly_the_listed_tests() {
        let corpus: serde_json_lenient::Value =
            serde_json_lenient::from_str(UNIT_CORPUS).expect("fixture is JSON");
        let files = corpus.as_array().expect("array of files");
        assert_eq!(files.len(), 89);

        let mut method_names: HashSet<String> = HashSet::new();
        let mut run_lenses = 0;
        let mut class_lenses = 0;
        for file in files {
            let path = file["path"].as_str().expect("path");
            let symbols = symbols_from_lsp_json(&file["symbols"].to_string());
            for lens in file["lenses"].as_array().expect("lenses") {
                let title = lens["title"].as_str().expect("title");
                let position = SourcePosition {
                    line: lens["line"].as_u64().expect("line") as u32,
                    character: lens["character"].as_u64().expect("character") as u32,
                };
                let target = test_target_at(&symbols, position)
                    .unwrap_or_else(|| panic!("{path}: no target for {title} at {position:?}"));
                match title {
                    "Run Test" | "Debug Test" => {
                        assert!(
                            matches!(target, TestTarget::Method { .. }),
                            "{path}: {title} is {target:?}"
                        );
                        if title == "Run Test" {
                            run_lenses += 1;
                            method_names.insert(target.fully_qualified_name().to_string());
                        }
                    }
                    "Run All Tests" | "Debug All Tests" => {
                        assert!(
                            matches!(target, TestTarget::Class { .. }),
                            "{path}: {title} is {target:?}"
                        );
                        if title == "Run All Tests" {
                            class_lenses += 1;
                        }
                    }
                    other => panic!("{path}: unexpected lens {other}"),
                }
            }
        }
        assert_eq!(run_lenses, 837);
        assert_eq!(class_lenses, 89);
        assert_eq!(method_names.len(), 837, "no two lenses name the same test");

        let listed: HashSet<String> = parse_list_tests(UNIT_TEST_LIST)
            .expect("fixture lists tests")
            .iter()
            .filter(|test| test.qualified && !test.class.is_empty())
            .map(|test| {
                let mut name = test.namespace.join(".");
                if !name.is_empty() {
                    name.push('.');
                }
                format!("{name}{}.{}", test.class, test.method)
            })
            .collect();
        let mut only_lens: Vec<&String> = method_names.difference(&listed).collect();
        let mut only_list: Vec<&String> = listed.difference(&method_names).collect();
        only_lens.sort();
        only_list.sort();
        assert_eq!(
            (only_lens, only_list),
            (Vec::<&String>::new(), Vec::<&String>::new())
        );
    }

    // Every real class filter and method filter is one argv entry with no
    // character that `dotnet test --filter` treats as an operator, apart from the ones the filter
    // itself adds (`=`, `~`, `|`), so no escaping is silently dropped for the real names.
    #[test]
    fn real_unit_corpus_filters_hold_only_the_operators_the_filter_adds() {
        let corpus: serde_json_lenient::Value =
            serde_json_lenient::from_str(UNIT_CORPUS).expect("fixture is JSON");
        for file in corpus.as_array().expect("array") {
            let symbols = symbols_from_lsp_json(&file["symbols"].to_string());
            for lens in file["lenses"].as_array().expect("lenses") {
                let position = SourcePosition {
                    line: lens["line"].as_u64().expect("line") as u32,
                    character: lens["character"].as_u64().expect("character") as u32,
                };
                let target = test_target_at(&symbols, position).expect("a target");
                let name = target.fully_qualified_name();
                assert!(
                    name.chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '+' | '`')),
                    "{name}"
                );
                let filter = target.filter();
                assert!(filter.contains(name), "{filter} keeps {name} unescaped");
            }
        }
    }

    #[test]
    fn selection_start_is_the_method_name() {
        // Real documentSymbol answer (see PHONE_SYMBOLS): a method with one attribute line starts
        // on the attribute and has its name on the next line; one with several attribute lines has
        // its name after all of them.
        fn methods(symbols: &[SourceSymbol], into: &mut Vec<SourceSymbol>) {
            for symbol in symbols {
                if symbol.kind == SourceSymbolKind::Method {
                    into.push(symbol.clone());
                }
                methods(&symbol.children, into);
            }
        }
        let mut found = Vec::new();
        methods(&symbols_from_lsp_json(PHONE_SYMBOLS), &mut found);
        let one_attribute = found
            .iter()
            .find(|method| method.name.starts_with("ToCanonical_ShouldBeIdempotent"))
            .expect("the fixture has the method");
        assert_eq!(
            one_attribute.selection_start.line,
            one_attribute.start.line + 1
        );
        let several_attributes = found.first().expect("the fixture has methods");
        assert!(several_attributes.selection_start.line > several_attributes.start.line + 1);
        for method in &found {
            assert!(method.selection_start > method.start);
            assert!(method.selection_start <= method.end);
        }
    }

    fn parse_csharp(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .expect("c_sharp grammar");
        parser.parse(source, None).expect("parse")
    }

    fn offset_of(source: &str, needle: &str) -> usize {
        assert_eq!(
            source.matches(needle).count(),
            1,
            "needle must be unique: {needle}"
        );
        source.find(needle).expect("needle present")
    }

    fn resolve_at(
        source: &str,
        needle: &str,
        extra_attributes: &[&str],
        extra_rows: &[u32],
    ) -> Option<SourceTestTarget> {
        let tree = parse_csharp(source);
        test_target_in_syntax_tree(
            tree.root_node(),
            source,
            offset_of(source, needle),
            extra_attributes,
            extra_rows,
        )
    }

    #[test]
    fn syntax_tree_target_distinguishes_test_methods_and_classes() {
        let source = r#"using Xunit;

namespace VendorSmart.Core.Api.UnitTest.Common;

public class AuthorizationStoreTest
{
    private readonly string _field = "x";

    public AuthorizationStoreTest()
    {
        var init = 1;
    }

    private void HelperMethod()
    {
        var helperVar = 2;
    }

    [Fact]
    public void ShouldPass_WhenValid()
    {
        var localVar = 3;
        void LocalHelper()
        {
            var nested = 4;
        }
        LocalHelper();
    }

    [Theory]
    [InlineData(1)]
    public void ShouldPass_WithTheory(int value)
    {
        var ok = value > 0;
    }
}
"#;
        // Outside class
        assert_eq!(resolve_at(source, "using Xunit;", &[], &[]), None);

        // Class header, field, constructor, helper method -> Class target
        for needle in [
            "public class AuthorizationStoreTest",
            "_field",
            "var init = 1;",
            "HelperMethod",
            "var helperVar = 2;",
        ] {
            let resolved = resolve_at(source, needle, &[], &[]).expect(needle);
            assert_eq!(
                resolved,
                SourceTestTarget {
                    target: TestTarget::Class {
                        fully_qualified_name:
                            "VendorSmart.Core.Api.UnitTest.Common.AuthorizationStoreTest"
                                .to_string(),
                    },
                    row: 4,
                },
                "needle: {needle}"
            );
        }

        // Test attribute, signature, body, local function -> Method target
        for needle in [
            "[Fact]",
            "ShouldPass_WhenValid",
            "var localVar = 3;",
            "var nested = 4;",
        ] {
            let resolved = resolve_at(source, needle, &[], &[]).expect(needle);
            assert_eq!(
                resolved,
                SourceTestTarget {
                    target: TestTarget::Method {
                        fully_qualified_name:
                            "VendorSmart.Core.Api.UnitTest.Common.AuthorizationStoreTest.ShouldPass_WhenValid"
                                .to_string(),
                    },
                    row: 19,
                },
                "needle: {needle}"
            );
        }

        let theory = resolve_at(source, "var ok = value > 0;", &[], &[]).expect("theory");
        assert_eq!(
            theory,
            SourceTestTarget {
                target: TestTarget::Method {
                    fully_qualified_name:
                        "VendorSmart.Core.Api.UnitTest.Common.AuthorizationStoreTest.ShouldPass_WithTheory"
                            .to_string(),
                },
                row: 31,
            }
        );
    }

    #[test]
    fn syntax_tree_target_handles_primary_constructors_nested_generic_and_custom_attributes() {
        let source = r#"namespace Outer.Ns
{
    public class GenericTests<T, U>(int dep) : BaseTests(dep)
    {
        [LoadTestFact]
        public void CustomTest()
        {
            var x = dep;
        }

        public class NestedTests
        {
            [Fact]
            public void InnerTest()
            {
                var y = 1;
            }
        }

        public class NonTestInner
        {
            public void Helper() {}
        }
    }
}
"#;
        // Primary constructor parameter on class header -> Class target with arity `2
        let on_class = resolve_at(source, "BaseTests(dep)", &["LoadTestFact"], &[]).expect("class");
        assert_eq!(
            on_class.target,
            TestTarget::Class {
                fully_qualified_name: "Outer.Ns.GenericTests`2".to_string(),
            }
        );

        // Custom attribute matched via extra_attributes
        let custom = resolve_at(source, "var x = dep;", &["LoadTestFact"], &[]).expect("custom");
        assert_eq!(
            custom.target,
            TestTarget::Method {
                fully_qualified_name: "Outer.Ns.GenericTests`2.CustomTest".to_string(),
            }
        );

        // Custom attribute matched via extra_rows (e.g. Roslyn code lens row)
        let by_row = resolve_at(source, "var x = dep;", &[], &[5]).expect("by_row");
        assert_eq!(by_row.target, custom.target);

        // Inside NestedTests method -> Outer+NestedTests.InnerTest
        let inner_method = resolve_at(source, "var y = 1;", &[], &[]).expect("inner_method");
        assert_eq!(
            inner_method.target,
            TestTarget::Method {
                fully_qualified_name: "Outer.Ns.GenericTests`2+NestedTests.InnerTest".to_string(),
            }
        );

        // Inside NestedTests header -> Outer+NestedTests
        let inner_class = resolve_at(source, "NestedTests", &[], &[]).expect("inner_class");
        assert_eq!(
            inner_class.target,
            TestTarget::Class {
                fully_qualified_name: "Outer.Ns.GenericTests`2+NestedTests".to_string(),
            }
        );

        // Inside NonTestInner walks up to enclosing test class GenericTests`2
        let non_test_inner = resolve_at(source, "Helper()", &["LoadTestFact"], &[]).expect("outer");
        assert_eq!(
            non_test_inner.target,
            TestTarget::Class {
                fully_qualified_name: "Outer.Ns.GenericTests`2".to_string(),
            }
        );
    }

    #[test]
    fn syntax_tree_target_handles_inherited_lens_row_and_non_test_class() {
        let inherited = r#"namespace App.Tests;

public class DerivedTests : BaseTests
{
    public void Helper() {}
}
"#;
        // Without code lens row -> None (plain class without test attributes)
        assert_eq!(resolve_at(inherited, "Helper()", &[], &[]), None);
        // With Roslyn code lens row on class declaration line -> Class target
        let with_lens = resolve_at(inherited, "Helper()", &[], &[2]).expect("inherited lens");
        assert_eq!(
            with_lens.target,
            TestTarget::Class {
                fully_qualified_name: "App.Tests.DerivedTests".to_string(),
            }
        );

        let controller = r#"namespace App.Api;

[ApiController]
public class TicketsController
{
    [HttpGet]
    public void GetTicket()
    {
        var x = 1;
    }
}
"#;
        assert_eq!(resolve_at(controller, "var x = 1;", &[], &[]), None);
        assert_eq!(resolve_at(controller, "TicketsController", &[], &[]), None);
    }
}
