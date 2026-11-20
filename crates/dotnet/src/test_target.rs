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

    match innermost.kind {
        SourceSymbolKind::Method => {
            fully_qualified_name.push('.');
            fully_qualified_name.push_str(method_name(&innermost.name));
            Some(TestTarget::Method {
                fully_qualified_name,
            })
        }
        SourceSymbolKind::Type => Some(TestTarget::Class {
            fully_qualified_name,
        }),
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

/// The arguments for `dotnet`. Debugging adds `--tl:off`: with the terminal logger on (the default
/// in a terminal) `dotnet test` swallows the line that holds the process id.
pub fn test_arguments(project_path: &str, target: &TestTarget, debug: bool) -> Vec<String> {
    let mut arguments = vec![
        "test".to_string(),
        project_path.to_string(),
        "--filter".to_string(),
        target.filter(),
    ];
    if debug {
        arguments.push("--tl:off".to_string());
    }
    arguments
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

    #[test]
    fn arguments_add_tl_off_only_when_debugging() {
        let target = method("A.C.M");
        assert_eq!(
            test_arguments("/p/X.csproj", &target, false),
            [
                "test",
                "/p/X.csproj",
                "--filter",
                "FullyQualifiedName=A.C.M"
            ]
        );
        assert_eq!(
            test_arguments("/p/X.csproj", &target, true),
            [
                "test",
                "/p/X.csproj",
                "--filter",
                "FullyQualifiedName=A.C.M",
                "--tl:off"
            ]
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
}
