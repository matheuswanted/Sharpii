use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, bail};

const LIST_MARKER: &str = "The following Tests are available";

/// What starts a list, and the indent of its lines. VSTest prints `The following Tests are
/// available:` and four spaces; the Testing Platform prints `Discovered 8 tests in assembly - <dll>`
/// and two spaces, and ends the list with an empty line.
fn list_indent(line: &str) -> Option<&'static str> {
    if line.starts_with(LIST_MARKER) {
        Some("    ")
    } else if line.starts_with("Discovered ") && line.contains(" tests in assembly - ") {
        Some("  ")
    } else {
        None
    }
}

/// One line of `dotnet test --list-tests`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedTest {
    /// The line without its four-space indent, whitespace at either end kept (a `DisplayName` may
    /// start or end with a space). Equals the TRX `testName`.
    pub display_name: String,
    /// Empty for the global namespace and for unqualified tests.
    pub namespace: Vec<String>,
    /// Empty when unqualified. Nested classes keep the `+` (`Outer+Inner`).
    pub class: String,
    /// Text before the first `(`, without generic arguments; for a qualified test the part after
    /// the last `.`.
    pub method: String,
    /// Text between the angle brackets that follow the method name of a generic theory
    /// (`Int32` for `Single<Int32>(value: 1)`); `dotnet test` filters never contain it.
    pub type_arguments: Option<String>,
    /// Text between the first `(` and the final `)`.
    pub arguments: Option<String>,
    /// A test with a custom `DisplayName` is listed without namespace and class.
    pub qualified: bool,
}

/// Names that the output lists again for another target framework are one test. The same name
/// twice inside one list is two tests (two `[Fact(DisplayName = "x")]`) and stays twice.
///
/// A custom `DisplayName` such as `Fake.Ns.Name` looks like a qualified name, and its real name
/// is hidden. Real tests of a project share a root namespace, so once some root namespace is
/// shared by several tests, a name whose root no other test has is not trusted. A name nested
/// deeper than `MAX_NAMESPACE_DEPTH` levels is not trusted either. The tests that are not trusted
/// are listed as unqualified. A fake name that shares its root with another test cannot be told
/// from a real one, and neither can a list in which no root is shared.
pub fn parse_list_tests(stdout: &str) -> Result<Vec<ListedTest>> {
    let lines = || stdout.lines().map(|line| line.trim_end_matches('\r'));
    if !lines().any(|line| list_indent(line).is_some()) {
        let output: Vec<&str> = stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(3)
            .collect();
        bail!(
            "no test list in dotnet test output (is the project built?): {}",
            output.join(" | ")
        );
    }

    let mut tests = Vec::new();
    let mut earlier_lists: HashSet<&str> = HashSet::new();
    let mut this_list: Vec<&str> = Vec::new();
    let mut indent: Option<&str> = None;
    let mut markers = 0usize;
    let mut tests_before_last_marker = 0usize;
    for line in lines() {
        if let Some(list_indent) = list_indent(line) {
            markers += 1;
            tests_before_last_marker = tests.len();
            earlier_lists.extend(this_list.drain(..));
            indent = Some(list_indent);
        } else if indent == Some("  ") && line.is_empty() {
            indent = None;
        } else if let Some(indent) = indent
            && let Some(display_name) = line.strip_prefix(indent)
            && !display_name.trim().is_empty()
            && !earlier_lists.contains(display_name)
        {
            this_list.push(display_name);
            tests.push(parse_list_line(display_name));
        }
    }

    if markers > 1 && tests_before_last_marker == 0 {
        tests = collapse_framework_copies(tests, markers);
    }

    let mut roots: HashMap<&str, usize> = HashMap::new();
    for test in &tests {
        if let Some(root) = test.namespace.first() {
            *roots.entry(root.as_str()).or_default() += 1;
        }
    }
    let some_root_is_shared = roots.values().any(|count| *count > 1);
    let unshared: Vec<usize> = tests
        .iter()
        .enumerate()
        .filter(|(_, test)| {
            some_root_is_shared
                && test
                    .namespace
                    .first()
                    .is_some_and(|root| roots.get(root.as_str()) == Some(&1))
        })
        .map(|(index, _)| index)
        .collect();
    for index in unshared {
        if let Some(test) = tests.get_mut(index) {
            *test = parse_unqualified(&test.display_name);
        }
    }
    Ok(tests)
}

/// `dotnet test --list-tests` of a project with several target frameworks prints every `Test run
/// for` and marker line first and then the tests of all frameworks one after the other, so the
/// names that `earlier_lists` drops are not separated from the first framework's. Each name is
/// kept ceil(count / frameworks) times: a test of every framework once, a name that two tests
/// share (two `[Fact(DisplayName = "x")]`) twice, a test of one framework only once.
fn collapse_framework_copies(tests: Vec<ListedTest>, frameworks: usize) -> Vec<ListedTest> {
    let mut totals: HashMap<String, usize> = HashMap::new();
    for test in &tests {
        *totals.entry(test.display_name.clone()).or_default() += 1;
    }
    let mut kept: HashMap<String, usize> = HashMap::new();
    tests
        .into_iter()
        .filter(|test| {
            let total = totals.get(&test.display_name).copied().unwrap_or_default();
            let seen = kept.entry(test.display_name.clone()).or_default();
            *seen += 1;
            *seen <= total.div_ceil(frameworks)
        })
        .collect()
}

/// Namespace levels above which a listed name is not taken apart, so a hostile line cannot make
/// the tree as deep as the line is long.
const MAX_NAMESPACE_DEPTH: usize = 64;

/// Byte offset of the `(` that starts the arguments. A `(` inside the angle brackets of a generic
/// method (`Single<(int, int)>`) does not count; if the brackets never close the first `(` does.
fn arguments_start(display_name: &str) -> Option<usize> {
    let mut angle_depth = 0usize;
    for (offset, character) in display_name.char_indices() {
        match character {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            '(' if angle_depth == 0 => return Some(offset),
            _ => {}
        }
    }
    display_name.find('(')
}

/// Splits `Ns.Class.Method<Int32, String>` into `Ns.Class.Method` and `Int32, String`.
fn split_type_arguments(prefix: &str) -> (&str, Option<&str>) {
    let Some(without_close) = prefix.strip_suffix('>') else {
        return (prefix, None);
    };
    let mut depth = 1usize;
    for (offset, character) in without_close.char_indices().rev() {
        match character {
            '>' => depth += 1,
            '<' => {
                depth -= 1;
                if depth == 0 {
                    return match (without_close.get(..offset), without_close.get(offset + 1..)) {
                        (Some(name), Some(arguments)) => (name, Some(arguments)),
                        _ => (prefix, None),
                    };
                }
            }
            _ => {}
        }
    }
    (prefix, None)
}

fn split_arguments(display_name: &str) -> (&str, Option<String>) {
    match arguments_start(display_name).and_then(|start| display_name.split_at_checked(start)) {
        Some((prefix, rest)) => {
            let rest = rest.strip_prefix('(').unwrap_or(rest);
            (
                prefix,
                Some(rest.strip_suffix(')').unwrap_or(rest).to_string()),
            )
        }
        None => (display_name, None),
    }
}

/// A test listed without namespace and class: a custom `DisplayName`, or a name that is not
/// trusted to be a fully qualified one.
fn parse_unqualified(display_name: &str) -> ListedTest {
    let (prefix, arguments) = split_arguments(display_name);
    ListedTest {
        display_name: display_name.to_string(),
        namespace: Vec::new(),
        class: String::new(),
        method: prefix.trim().to_string(),
        type_arguments: None,
        arguments,
        qualified: false,
    }
}

fn parse_list_line(display_name: &str) -> ListedTest {
    let (prefix, arguments) = split_arguments(display_name);
    let (method_path, type_arguments) = split_type_arguments(prefix);
    let qualified = !method_path.contains(char::is_whitespace) && method_path.contains('.');
    let (type_path, method) = method_path.rsplit_once('.').unwrap_or_default();
    if !qualified || type_path.matches('.').count() > MAX_NAMESPACE_DEPTH {
        return parse_unqualified(display_name);
    }
    let (namespace, class) = match type_path.rsplit_once('.') {
        Some((namespace, class)) => (namespace.split('.').map(str::to_string).collect(), class),
        None => (Vec::new(), type_path),
    };
    ListedTest {
        display_name: display_name.to_string(),
        namespace,
        class: class.to_string(),
        method: method.to_string(),
        type_arguments: type_arguments.map(str::to_string),
        arguments,
        qualified,
    }
}

/// The row of a test found in source: split like a listing line, shown under `display_name`.
pub(crate) fn listed_from_source(fully_qualified_name: &str, display_name: &str) -> ListedTest {
    ListedTest {
        display_name: display_name.to_string(),
        ..parse_list_line(fully_qualified_name)
    }
}

impl ListedTest {
    /// What xunit reports as the test's fully qualified name: no arguments. `None` for an
    /// unqualified test, whose real name `--list-tests` does not print.
    pub fn fully_qualified_name(&self) -> Option<String> {
        if !self.qualified {
            return None;
        }
        let mut name = self.namespace.join(".");
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&self.class);
        name.push('.');
        name.push_str(&self.method);
        Some(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    Namespace,
    Class,
    Method,
    Row,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestNode {
    pub kind: NodeKind,
    /// What the tree shows: `VendorSmart.Core.Api.UnitTest` for a collapsed chain, `(raw: null)`
    /// for a row.
    pub label: String,
    /// Namespace `A.B`, class `A.B.C`, method `A.B.C.M` (unqualified: the bare name), row: the
    /// display name.
    pub qualified_name: String,
    /// Precomputed `qualified_name.to_lowercase()` for fast case-insensitive filtering.
    pub lowercase_qualified_name: String,
    pub children: Vec<TestNode>,
    /// Sorted indices into the `ListedTest` slice of every test below (a row has exactly one).
    pub test_indices: Vec<usize>,
}

#[derive(Default)]
struct NamespaceTrie {
    namespaces: BTreeMap<String, NamespaceTrie>,
    classes: BTreeMap<String, BTreeMap<String, Vec<usize>>>,
}

/// Top-level nodes of ONE project's test list; the caller adds the project level.
pub fn build_test_tree(tests: &[ListedTest]) -> Vec<TestNode> {
    let mut root = NamespaceTrie::default();
    let mut unqualified: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, test) in tests.iter().enumerate() {
        if !test.qualified {
            unqualified
                .entry(test.method.clone())
                .or_default()
                .push(index);
            continue;
        }
        let mut trie = &mut root;
        for segment in &test.namespace {
            trie = trie.namespaces.entry(segment.clone()).or_default();
        }
        trie.classes
            .entry(test.class.clone())
            .or_default()
            .entry(test.method.clone())
            .or_default()
            .push(index);
    }

    let mut nodes = trie_nodes(tests, &root, &[]);
    let mut unqualified: Vec<(&String, &Vec<usize>)> = unqualified.iter().collect();
    unqualified.sort_by_cached_key(|(name, _)| name.to_ascii_lowercase());
    nodes.extend(
        unqualified
            .into_iter()
            .map(|(name, indices)| method_node(tests, name.clone(), name, indices)),
    );
    nodes
}

fn trie_nodes(tests: &[ListedTest], trie: &NamespaceTrie, path: &[String]) -> Vec<TestNode> {
    let mut namespaces: Vec<(&String, &NamespaceTrie)> = trie.namespaces.iter().collect();
    namespaces.sort_by_cached_key(|(segment, _)| segment.to_ascii_lowercase());
    let mut nodes: Vec<TestNode> = namespaces
        .into_iter()
        .map(|(segment, child)| {
            let mut child_path = path.to_vec();
            child_path.push(segment.clone());
            let children = trie_nodes(tests, child, &child_path);
            let qualified_name = child_path.join(".");
            collapse_namespaces(TestNode {
                kind: NodeKind::Namespace,
                label: segment.clone(),
                lowercase_qualified_name: qualified_name.to_lowercase(),
                qualified_name,
                test_indices: union_of_indices(&children),
                children,
            })
        })
        .collect();

    let mut classes: Vec<(&String, &BTreeMap<String, Vec<usize>>)> = trie.classes.iter().collect();
    classes.sort_by_cached_key(|(class, _)| class.to_ascii_lowercase());
    for (class, methods) in classes {
        let class_name = if path.is_empty() {
            class.clone()
        } else {
            format!("{}.{class}", path.join("."))
        };
        let mut methods: Vec<(&String, &Vec<usize>)> = methods.iter().collect();
        methods.sort_by_cached_key(|(method, _)| method.to_ascii_lowercase());
        let children: Vec<TestNode> = methods
            .into_iter()
            .map(|(method, indices)| {
                method_node(tests, format!("{class_name}.{method}"), method, indices)
            })
            .collect();
        nodes.push(TestNode {
            kind: NodeKind::Class,
            label: class.clone(),
            lowercase_qualified_name: class_name.to_lowercase(),
            qualified_name: class_name,
            test_indices: union_of_indices(&children),
            children,
        });
    }
    nodes
}

fn method_node(
    tests: &[ListedTest],
    qualified_name: String,
    label: &str,
    indices: &[usize],
) -> TestNode {
    let single_plain_test = indices.len() == 1
        && indices
            .first()
            .and_then(|index| tests.get(*index))
            .is_some_and(|test| test.arguments.is_none());
    let children = if single_plain_test {
        Vec::new()
    } else {
        indices
            .iter()
            .filter_map(|index| Some((*index, tests.get(*index)?)))
            .map(|(index, test)| {
                let row_qualified_name = test.display_name.clone();
                TestNode {
                    kind: NodeKind::Row,
                    label: format!(
                        "{}({})",
                        test.type_arguments
                            .as_deref()
                            .map(|type_arguments| format!("<{type_arguments}>"))
                            .unwrap_or_default(),
                        test.arguments.as_deref().unwrap_or_default()
                    ),
                    lowercase_qualified_name: row_qualified_name.to_lowercase(),
                    qualified_name: row_qualified_name,
                    children: Vec::new(),
                    test_indices: vec![index],
                }
            })
            .collect()
    };
    TestNode {
        kind: NodeKind::Method,
        label: label.to_string(),
        lowercase_qualified_name: qualified_name.to_lowercase(),
        qualified_name,
        children,
        test_indices: indices.to_vec(),
    }
}

fn union_of_indices(children: &[TestNode]) -> Vec<usize> {
    let mut indices: Vec<usize> = children
        .iter()
        .flat_map(|child| child.test_indices.iter().copied())
        .collect();
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// Like Rider: a namespace whose only child is another namespace merges with it
/// (`A` > `B` > `C` becomes `A.B.C`). A namespace that also holds a class is never merged.
fn collapse_namespaces(mut node: TestNode) -> TestNode {
    while node.children.len() == 1
        && node
            .children
            .first()
            .is_some_and(|child| child.kind == NodeKind::Namespace)
    {
        let Some(only_child) = node.children.pop() else {
            break;
        };
        node.label = format!("{}.{}", node.label, only_child.label);
        node.qualified_name = only_child.qualified_name;
        node.lowercase_qualified_name = only_child.lowercase_qualified_name;
        node.children = only_child.children;
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::pseudo_random_text;
    use pretty_assertions::assert_eq;

    // source: `dotnet test VendorSmart.Core.Api.UnitTest --list-tests --no-build` in
    // vs-core-api-net11 (working tree on 2026-11-18, uncommitted net11 changes); copied from
    // zed-dotnet-plan/design/fixtures/W0/list-tests.UnitTest.stdout.txt
    const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
    // source: same command with `--filter "FullyQualifiedName=No.Such.Test"`; copied from
    // zed-dotnet-plan/design/fixtures/W0/list-tests.UnitTest-nomatch.stdout.txt
    const NO_MATCH_LIST: &str = include_str!("../fixtures/list-tests.UnitTest-nomatch.stdout.txt");
    // source: `dotnet test VendorSmart.Core.Api.IntegrationTest --list-tests --no-build` before
    // the project was built (exit 1); copied from
    // zed-dotnet-plan/design/fixtures/W0/list-tests.IntegrationTest-notbuilt.stdout.txt
    const NOT_BUILT_LIST: &str =
        include_str!("../fixtures/list-tests.IntegrationTest-notbuilt.stdout.txt");
    // synthetic: `dotnet test --list-tests` of zed-dotnet-plan/design/fixtures/W0/synthetic-filter-project
    // (names the real project does not have: nested class, custom DisplayName, global namespace)
    const SYNTHETIC_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-filter-project.stdout.txt");

    fn listed(lines: &[&str]) -> Vec<ListedTest> {
        let mut text = String::from("The following Tests are available:\n");
        for line in lines {
            text.push_str("    ");
            text.push_str(line);
            text.push('\n');
        }
        parse_list_tests(&text).unwrap()
    }

    fn find<'a>(nodes: &'a [TestNode], qualified_name: &str) -> Option<&'a TestNode> {
        nodes.iter().find_map(|node| {
            if node.qualified_name == qualified_name && node.kind != NodeKind::Row {
                Some(node)
            } else {
                find(&node.children, qualified_name)
            }
        })
    }

    fn labels(nodes: &[TestNode]) -> Vec<&str> {
        nodes.iter().map(|node| node.label.as_str()).collect()
    }

    #[test]
    fn parse_list_real_unit_test_project() {
        let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();

        assert_eq!(tests.len(), 1144);
        assert!(tests.iter().all(|test| test.qualified));
        let first = &tests[0];
        assert_eq!(
            first.display_name,
            "VendorSmart.Core.Api.UnitTest.Vetting.ComplianceDocumentFileValidatorTest.ValidateAsync_ShouldRefuseTheFile_WhenItIsEmpty(contentType: \"application/pdf\")"
        );
        assert_eq!(
            first.method,
            "ValidateAsync_ShouldRefuseTheFile_WhenItIsEmpty"
        );
        assert_eq!(first.class, "ComplianceDocumentFileValidatorTest");
        assert_eq!(
            first.namespace,
            ["VendorSmart", "Core", "Api", "UnitTest", "Vetting"]
        );
        assert_eq!(
            first.arguments.as_deref(),
            Some("contentType: \"application/pdf\"")
        );
        assert_eq!(
            tests.iter().filter(|test| test.arguments.is_some()).count(),
            420
        );
        let names: HashSet<&str> = tests
            .iter()
            .map(|test| test.display_name.as_str())
            .collect();
        assert_eq!(names.len(), 1144);
    }

    #[test]
    fn parse_list_splits_at_first_paren_even_when_arguments_contain_dots_and_parens() {
        let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
        let find_by_arguments = |needle: &str| {
            tests
                .iter()
                .find(|test| {
                    test.arguments
                        .as_deref()
                        .is_some_and(|arguments| arguments.contains(needle))
                })
                .unwrap_or_else(|| panic!("no test with {needle}"))
        };
        for needle in [
            "raw: \"(212) 555-0100\", expected: \"12125550100\"",
            "raw: \"()- +.\"",
            "exceptionType: typeof(System.ArgumentException)",
            "email: \"Vendor Name <vendor@acme.com>\"",
        ] {
            let test = find_by_arguments(needle);
            assert!(test.qualified, "{needle}");
            assert!(
                !test.method.contains(['(', ' ', '.']),
                "{needle}: {}",
                test.method
            );
            assert!(
                !test.class.is_empty() && !test.class.contains(['(', ' ']),
                "{needle}"
            );
            assert!(test.display_name.ends_with(')'));
            assert_eq!(
                test.display_name,
                format!(
                    "{}.{}.{}({})",
                    test.namespace.join("."),
                    test.class,
                    test.method,
                    test.arguments.as_deref().unwrap_or_default()
                ),
                "{needle}"
            );
            assert!(
                test.arguments
                    .as_deref()
                    .is_some_and(|arguments| arguments.contains(needle))
            );
        }
    }

    #[test]
    fn parse_list_no_match_output_is_an_empty_list() {
        assert_eq!(parse_list_tests(NO_MATCH_LIST).unwrap(), Vec::new());
    }

    #[test]
    fn parse_list_not_built_output_is_an_error() {
        let error = parse_list_tests(NOT_BUILT_LIST).unwrap_err();
        assert!(error.to_string().contains("built"), "{error}");
    }

    // SYNTHETIC: `dotnet test --list-tests --no-build` of a project that targets net10.0 and net11.0
    // (zed-dotnet-plan/design/fixtures/W4/synthetic-multitarget-project): both headers, then six lines.
    const MULTI_TARGET_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-multitarget.stdout.txt");

    #[test]
    fn parse_list_two_frameworks_listed_after_both_headers_are_one_set_of_tests() {
        let tests = parse_list_tests(MULTI_TARGET_LIST).unwrap();
        let names: Vec<&str> = tests
            .iter()
            .map(|test| test.display_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Synthetic.Multi.T.A",
                "Synthetic.Multi.T.B(v: 1)",
                "Synthetic.Multi.T.B(v: 2)"
            ]
        );
    }

    #[test]
    fn parse_list_framework_copies_keep_names_that_two_tests_share() {
        let text = "Test run for a.dll (x)\nThe following Tests are available:\nTest run for b.dll (x)\nThe following Tests are available:\n    Ns.C.One\n    Same\n    Same\n    OnlyHere\n    Ns.C.One\n    Same\n    Same\n";
        let tests = parse_list_tests(text).unwrap();
        let names: Vec<&str> = tests
            .iter()
            .map(|test| test.display_name.as_str())
            .collect();
        assert_eq!(names, ["Ns.C.One", "Same", "Same", "OnlyHere"]);
    }

    #[test]
    fn parse_list_synthetic_edge_names() {
        let tests = parse_list_tests(SYNTHETIC_LIST).unwrap();
        let by_name = |name: &str| {
            tests
                .iter()
                .find(|test| test.display_name == name)
                .unwrap_or_else(|| panic!("no test {name}"))
        };

        let global = by_name("GlobalNamespaceTests.InGlobalNamespace");
        assert_eq!(global.namespace, Vec::<String>::new());
        assert_eq!(global.class, "GlobalNamespaceTests");
        assert_eq!(global.method, "InGlobalNamespace");

        let nested = by_name("Synthetic.Edge.Outer+Inner.NestedMethod");
        assert_eq!(nested.class, "Outer+Inner");
        assert_eq!(nested.namespace, ["Synthetic", "Edge"]);

        let named = by_name("A readable name (with parens)");
        assert!(!named.qualified);
        assert_eq!(named.method, "A readable name");
        assert_eq!(named.arguments.as_deref(), Some("with parens"));
        let theory = by_name("Readable theory(n: 1)");
        assert!(!theory.qualified);
        assert_eq!(theory.method, "Readable theory");

        let complex: Vec<&ListedTest> = tests
            .iter()
            .filter(|test| test.method == "ComplexArgs")
            .collect();
        assert_eq!(complex.len(), 2);
        assert!(
            complex[0]
                .arguments
                .as_deref()
                .is_some_and(|arguments| arguments.contains("d: 1,5"))
        );
        assert!(
            complex[1]
                .arguments
                .as_deref()
                .is_some_and(|arguments| arguments.contains("c: '\\''"))
        );
    }

    #[test]
    fn parse_list_ignores_build_output_before_the_marker_and_crlf() {
        // synthetic
        let text = "Build warning CS0168: something\r\n        warning: noise before the marker\r\n\
            Test run for a.dll (.NETCoreApp,Version=v11.0)\r\n\
            The following Tests are available:\r\n\
            \x20   A.B.C.One\r\n\
            \x20   A.B.C.Two(x: 1)\r\n\
            No test matches the given testcase filter `X` in a.dll\r\n";
        let tests = parse_list_tests(text).unwrap();
        assert_eq!(
            tests
                .iter()
                .map(|test| test.display_name.as_str())
                .collect::<Vec<_>>(),
            ["A.B.C.One", "A.B.C.Two(x: 1)"]
        );
    }

    // synthetic: `dotnet test --list-tests` of zed-dotnet-plan/reports/W0-scrutiny/probe-project
    // (generic theories, `DisplayName`s with a dot and with whitespace at either end)
    const PROBE_LIST: &str =
        include_str!("../fixtures/list-tests.scrutiny-probe.synthetic.stdout.txt");

    #[test]
    fn parse_list_generic_theories_keep_the_method_name_without_type_arguments() {
        let tests = parse_list_tests(PROBE_LIST).unwrap();
        let by_name = |name: &str| tests.iter().find(|test| test.display_name == name).unwrap();

        let single = by_name("Probe.Generic.GenericTheories.Single<Int32>(value: 1)");
        assert!(single.qualified);
        assert_eq!(single.method, "Single");
        assert_eq!(single.type_arguments.as_deref(), Some("Int32"));
        assert_eq!(single.arguments.as_deref(), Some("value: 1"));
        assert_eq!(single.class, "GenericTheories");
        assert_eq!(
            single.fully_qualified_name().as_deref(),
            Some("Probe.Generic.GenericTheories.Single")
        );

        let two = by_name("Probe.Generic.GenericTheories.Two<Int32, String>(a: 1, b: \"x\")");
        assert!(two.qualified);
        assert_eq!(two.method, "Two");
        assert_eq!(two.type_arguments.as_deref(), Some("Int32, String"));
        assert_eq!(two.class, "GenericTheories");
        assert_eq!(two.namespace, ["Probe", "Generic"]);
    }

    #[test]
    fn build_tree_groups_the_instantiations_of_a_generic_theory_under_one_method() {
        let tests = parse_list_tests(PROBE_LIST).unwrap();
        let tree = build_test_tree(&tests);

        let method = find(&tree, "Probe.Generic.GenericTheories.Single").unwrap();
        assert_eq!(method.kind, NodeKind::Method);
        assert_eq!(
            labels(&method.children),
            ["<Int32>(value: 1)", "<String>(value: \"s\")"]
        );
        let two = find(&tree, "Probe.Generic.GenericTheories.Two").unwrap();
        assert_eq!(two.test_indices.len(), 1);
        // nothing from the generic class leaks to the top level
        assert!(tree.iter().all(|node| node.label != "Two<Int32,"));
    }

    #[test]
    fn parse_list_keeps_whitespace_at_either_end_of_a_display_name() {
        let tests = parse_list_tests(PROBE_LIST).unwrap();
        let names: Vec<&str> = tests
            .iter()
            .map(|test| test.display_name.as_str())
            .collect();

        assert!(names.contains(&" leading space"));
        assert!(names.contains(&"trailing space "));
        let leading = tests
            .iter()
            .find(|test| test.display_name == " leading space")
            .unwrap();
        assert!(!leading.qualified);
        assert_eq!(leading.method, "leading space");
        assert_eq!(tests.len(), 10);
    }

    #[test]
    fn parse_list_angle_brackets_that_never_close_do_not_hide_the_arguments() {
        // synthetic
        let tests = listed(&["a < b (x: 1)", "N.C.M<(int, int)>(x: 1)"]);
        assert_eq!(tests[0].method, "a < b");
        assert_eq!(tests[0].arguments.as_deref(), Some("x: 1"));
        assert_eq!(tests[1].method, "M");
        assert_eq!(tests[1].type_arguments.as_deref(), Some("(int, int)"));
    }

    #[test]
    fn parse_list_merges_multiple_test_run_blocks() {
        // synthetic
        let text = "Test run for a.dll (.NETCoreApp,Version=v8.0)\n\
            The following Tests are available:\n    N.C.A\n    N.C.B\n\
            Test run for a.dll (.NETCoreApp,Version=v9.0)\n\
            The following Tests are available:\n    N.C.A\n    N.C.C\n";
        let tests = parse_list_tests(text).unwrap();
        assert_eq!(
            tests
                .iter()
                .map(|test| test.display_name.as_str())
                .collect::<Vec<_>>(),
            ["N.C.A", "N.C.B", "N.C.C"]
        );
    }

    #[test]
    fn parse_list_rejects_garbage_without_panicking() {
        // synthetic
        let random = pseudo_random_text(10_000, 11);
        for text in ["", "hello", random.as_str()] {
            assert!(parse_list_tests(text).is_err());
        }
        let cut = "The following Tests are available:\n    A.B.C.M(x: \"(1";
        let tests = parse_list_tests(cut).unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].method, "M");
        assert_eq!(tests[0].arguments.as_deref(), Some("x: \"(1"));
        let odd = parse_list_tests(
            "The following Tests are available:\n    .\n    ..\n    (\n    A.(\n    ).x",
        )
        .unwrap();
        assert_eq!(odd.len(), 5);
    }

    #[test]
    fn build_tree_real_collapses_the_root_namespace() {
        let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
        let tree = build_test_tree(&tests);

        assert_eq!(tree.len(), 1);
        let root = &tree[0];
        assert_eq!(root.kind, NodeKind::Namespace);
        assert_eq!(root.label, "VendorSmart.Core.Api.UnitTest");
        assert_eq!(root.qualified_name, "VendorSmart.Core.Api.UnitTest");
        assert_eq!(root.test_indices.len(), 1144);
        assert_eq!(
            labels(&root.children)
                .iter()
                .take(4)
                .copied()
                .collect::<Vec<_>>(),
            ["Common", "Domain", "Extensions", "Handlers"]
        );
        let domain = root
            .children
            .iter()
            .find(|node| node.label == "Domain")
            .unwrap();
        assert!(
            domain
                .children
                .iter()
                .any(|node| node.kind == NodeKind::Class)
        );
        assert!(
            domain
                .children
                .iter()
                .any(|node| node.kind == NodeKind::Namespace && node.label == "Services")
        );
    }

    #[test]
    fn build_tree_collapses_only_single_child_namespace_chains() {
        // synthetic
        let tests = listed(&["A.B.C.D.T.m", "A.B.X.T.m"]);
        let tree = build_test_tree(&tests);

        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].label, "A.B");
        assert_eq!(tree[0].qualified_name, "A.B");
        assert_eq!(labels(&tree[0].children), ["C.D", "X"]);
        assert_eq!(tree[0].children[0].qualified_name, "A.B.C.D");
        assert_eq!(tree[0].children[0].kind, NodeKind::Namespace);
    }

    #[test]
    fn build_tree_groups_theory_rows_under_their_method() {
        let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
        let tree = build_test_tree(&tests);

        let method = find(
            &tree,
            "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldStripFormattingAndPrependCountryCode",
        )
        .unwrap();
        assert_eq!(method.kind, NodeKind::Method);
        assert_eq!(method.children.len(), 6);
        assert!(method.children.iter().all(|row| row.kind == NodeKind::Row));
        assert_eq!(
            method.children[0].label,
            "(raw: \"(212) 555-0100\", expected: \"12125550100\")"
        );
        assert_eq!(
            method.children[0].qualified_name,
            "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldStripFormattingAndPrependCountryCode(raw: \"(212) 555-0100\", expected: \"12125550100\")"
        );
        for row in &method.children {
            let index = row.test_indices[0];
            assert_eq!(row.qualified_name, tests[index].display_name);
        }

        let plain = find(
            &tree,
            "VendorSmart.Core.Api.UnitTest.ServiceClients.SovosHttpClientTimeoutTest",
        )
        .and_then(|class| {
            class
                .children
                .iter()
                .find(|method| method.children.is_empty())
        })
        .unwrap();
        assert_eq!(plain.kind, NodeKind::Method);
        assert_eq!(plain.test_indices.len(), 1);
    }

    #[test]
    fn build_tree_orders_namespaces_then_classes_case_insensitively() {
        // synthetic; every root namespace is shared by two tests, so none is distrusted
        let tests = listed(&[
            "b.C.t",
            "b.C.u",
            "B.A.t",
            "B.A.u",
            "a.z.t",
            "a.z.u",
            "Zed.t",
            "alpha.t",
            "N.Zed.t",
            "N.alpha.t",
            "N.Sub.X.t",
        ]);
        let tree = build_test_tree(&tests);

        assert_eq!(labels(&tree), ["a", "B", "b", "N", "alpha", "Zed"]);
        let n = tree.iter().find(|node| node.label == "N").unwrap();
        assert_eq!(labels(&n.children), ["Sub", "alpha", "Zed"]);
        assert_eq!(n.children[0].kind, NodeKind::Namespace);
        assert_eq!(n.children[1].kind, NodeKind::Class);
    }

    #[test]
    fn build_tree_places_unqualified_tests_after_namespaces_and_classes() {
        // synthetic
        let tests = listed(&[
            "zebra thing",
            "Ns.Class.m",
            "Global.m",
            "another thing(n: 1)",
            "another thing(n: 2)",
        ]);
        let tree = build_test_tree(&tests);

        assert_eq!(
            labels(&tree),
            ["Ns", "Global", "another thing", "zebra thing"]
        );
        let another = &tree[2];
        assert_eq!(another.kind, NodeKind::Method);
        assert_eq!(another.qualified_name, "another thing");
        assert_eq!(another.children.len(), 2);
        assert_eq!(another.children[1].label, "(n: 2)");
        assert_eq!(tree[3].children.len(), 0);
    }

    #[test]
    fn build_tree_handles_zero_tests_and_one_test() {
        assert_eq!(build_test_tree(&[]), Vec::new());
        // synthetic
        let tests = listed(&["A.B.C.m"]);
        let tree = build_test_tree(&tests);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].label, "A.B");
        assert_eq!(tree[0].children[0].label, "C");
        assert_eq!(tree[0].children[0].children[0].kind, NodeKind::Method);
    }

    #[test]
    fn build_tree_test_indices_are_consistent() {
        fn check(node: &TestNode, seen: &mut Vec<usize>) {
            let mut sorted = node.test_indices.clone();
            sorted.sort_unstable();
            assert_eq!(
                node.test_indices, sorted,
                "{} is not sorted",
                node.qualified_name
            );
            if !node.children.is_empty() {
                let mut union: Vec<usize> = node
                    .children
                    .iter()
                    .flat_map(|child| child.test_indices.iter().copied())
                    .collect();
                union.sort_unstable();
                assert_eq!(node.test_indices, union, "{}", node.qualified_name);
            }
            if node.kind == NodeKind::Row {
                assert_eq!(node.test_indices.len(), 1);
            }
            if node.children.is_empty() {
                seen.extend(node.test_indices.iter().copied());
            }
            for child in &node.children {
                check(child, seen);
            }
        }
        for text in [UNIT_TEST_LIST, SYNTHETIC_LIST] {
            let tests = parse_list_tests(text).unwrap();
            let tree = build_test_tree(&tests);
            let mut seen = Vec::new();
            for node in &tree {
                check(node, &mut seen);
            }
            seen.sort_unstable();
            assert_eq!(seen, (0..tests.len()).collect::<Vec<_>>());
            let top_level: usize = tree.iter().map(|node| node.test_indices.len()).sum();
            assert_eq!(top_level, tests.len());
        }
    }

    #[test]
    fn parse_list_keeps_the_same_name_listed_twice_inside_one_block() {
        // synthetic: two `[Fact(DisplayName = "Same")]` in different classes
        let tests = listed(&["Real.Ns.C.M", "Same", "Same", "Real.Ns.C.N"]);

        assert_eq!(tests.len(), 4);
        let tree = build_test_tree(&tests);
        let same = tree.iter().find(|node| node.label == "Same").unwrap();
        assert_eq!(same.test_indices, [1, 2]);
    }

    #[test]
    fn parse_list_does_not_trust_a_display_name_shaped_like_a_qualified_name() {
        // synthetic: `Fake.Ns.Name` is a custom DisplayName and the only name with the root `Fake`;
        // two such names would share a root and pass for real ones (design D10)
        let tests = listed(&["Real.Ns.C.M", "Real.Ns.C.N", "Fake.Ns.Name"]);

        assert!(tests[0].qualified && tests[1].qualified);
        assert!(!tests[2].qualified);
        assert_eq!(tests[2].method, "Fake.Ns.Name");
        assert_eq!(tests[2].fully_qualified_name(), None);
    }

    #[test]
    fn parse_list_trusts_every_name_while_no_root_namespace_is_shared() {
        // synthetic: nothing tells a custom DisplayName from a real name here
        let tests = listed(&["A.B.C.m", "X.Y.Z.n"]);

        assert!(tests.iter().all(|test| test.qualified));
    }

    #[test]
    fn parse_list_and_tree_survive_a_name_with_a_hundred_thousand_segments() {
        // synthetic: one hostile line used to overflow the stack while the tree was built and dropped
        let hostile = format!("{}.C.M", vec!["n"; 100_000].join("."));
        let tests = listed(&["Real.Ns.C.M", &hostile]);

        assert!(tests[0].qualified);
        assert!(!tests[1].qualified);
        let tree = build_test_tree(&tests);
        assert_eq!(tree.len(), 2);
        drop(tree);

        let at_the_limit = format!("{}.C.M", vec!["n"; MAX_NAMESPACE_DEPTH].join("."));
        let deepest = listed(&["Real.Ns.C.M", &at_the_limit]);
        assert!(deepest[1].qualified);
        assert_eq!(deepest[1].namespace.len(), MAX_NAMESPACE_DEPTH);
        let tree = build_test_tree(&deepest);
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn listed_from_source_splits_like_a_listing_line() {
        // REAL names from the listing of zed-dotnet-plan/fixtures/Frameworks (R4 fixtures).
        let nested = listed_from_source(
            "Xunit.Shapes.Plain.PlainTests+Nested.In_A_Nested_Class",
            "x",
        );
        assert_eq!(nested.namespace, vec!["Xunit", "Shapes", "Plain"]);
        assert_eq!(nested.class, "PlainTests+Nested");
        assert_eq!(nested.method, "In_A_Nested_Class");
        assert!(nested.qualified);

        let generic =
            listed_from_source("Xunit.Shapes.Plain.GenericTests`1.In_A_Generic_Class", "x");
        assert_eq!(generic.class, "GenericTests`1");
        assert_eq!(generic.method, "In_A_Generic_Class");

        let global = listed_from_source("GlobalNamespaceTests.In_The_Global_Namespace", "x");
        assert!(global.namespace.is_empty());
        assert_eq!(global.class, "GlobalNamespaceTests");
        assert!(global.qualified);

        let shown = listed_from_source(
            "Xunit.Shapes.Plain.PlainTests.Custom_Display_Name",
            "A custom display name",
        );
        assert_eq!(shown.display_name, "A custom display name");
        assert_eq!(shown.method, "Custom_Display_Name");
        assert_eq!(shown.arguments, None);
        assert_eq!(
            shown.fully_qualified_name().as_deref(),
            Some("Xunit.Shapes.Plain.PlainTests.Custom_Display_Name")
        );
    }
}
