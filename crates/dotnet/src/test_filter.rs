use std::collections::{HashMap, HashSet};

use crate::test_tree::{ListedTest, NodeKind, TestNode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltFilter {
    /// Empty: no `--filter` argument is needed, run the whole project. Otherwise one `dotnet test`
    /// run per entry.
    pub filters: Vec<String>,
    /// Indices of tests that will run although they were not selected. A theory row whose display
    /// name holds a backslash followed by a quote, or starts or ends with whitespace, cannot be
    /// addressed by `--filter`; its whole method (or every test whose name contains its longest
    /// expressible piece) runs. A test whose name differs from a selected one only by case also
    /// runs, because VSTest compares names case-insensitively.
    pub over_selected: Vec<usize>,
}

/// The smallest `--filter` expressions that select exactly `selected[i]` for `tests[i]`.
///
/// `None` when nothing is selected, `Some` with empty `filters` when everything is. Each filter
/// is meant to be passed as one argv value, never through a shell. A single term longer than
/// `max_filter_length` is emitted alone.
///
/// `~` means "contains" in `dotnet test`, so every namespace and class term is checked against the
/// whole test list and replaced by narrower terms when it would select an unselected test. VSTest
/// compares case-insensitively, so the check does too. `--list-tests` hides the real fully
/// qualified name of a test with a custom `DisplayName`, and a listed name without a namespace
/// (`Version.Parse`) may be such a test; each unselected one counts as matched by every `~` term,
/// and a selected one is only addressed by its display name.
pub fn build_filter(
    tests: &[ListedTest],
    tree: &[TestNode],
    selected: &[bool],
    max_filter_length: usize,
) -> Option<BuiltFilter> {
    let index = TestIndex::new(tests, selected);
    if index.unselected.len() == tests.len() {
        return None;
    }
    if index.unselected.is_empty() {
        return Some(BuiltFilter {
            filters: Vec::new(),
            over_selected: Vec::new(),
        });
    }

    let mut terms = Vec::new();
    let mut over_selected = Vec::new();
    for node in tree {
        cover_node(node, tests, &index, &mut terms, &mut over_selected);
    }
    terms.dedup();
    over_selected.sort_unstable();
    over_selected.dedup();
    Some(BuiltFilter {
        filters: join_terms(&terms, max_filter_length),
        over_selected,
    })
}

/// Prefixes with `\` each character VSTest treats as syntax: `\ ( ) & | = ! ~ "`. Everything else
/// is literal, and escaping anything else breaks the match. `dotnet test` passes the filter
/// through MSBuild, which decodes `%XX`, so a `%` is written `%25`.
pub fn escape_filter_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' | '(' | ')' | '&' | '|' | '=' | '!' | '~' | '"' => {
                escaped.push('\\');
                escaped.push(character);
            }
            '%' => escaped.push_str("%25"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Term {
    /// `FullyQualifiedName~value`
    QualifiedContains(String),
    /// `FullyQualifiedName=value`
    QualifiedEquals(String),
    /// `DisplayName=value`
    DisplayEquals(String),
    /// `DisplayName~value`
    DisplayContains(String),
}

impl Term {
    fn render(&self) -> String {
        match self {
            Term::QualifiedContains(value) => {
                format!("FullyQualifiedName~{}", escape_filter_value(value))
            }
            Term::QualifiedEquals(value) => {
                format!("FullyQualifiedName={}", escape_filter_value(value))
            }
            Term::DisplayEquals(value) => format!("DisplayName={}", escape_filter_value(value)),
            Term::DisplayContains(value) => format!("DisplayName~{}", escape_filter_value(value)),
        }
    }
}

/// The fully qualified name `dotnet test` matches, when the list shows it. A line without a
/// namespace is not trusted: a `DisplayName` such as `Version.Parse` looks the same as a class in
/// the global namespace.
fn known_name(test: &ListedTest) -> Option<String> {
    if test.namespace.is_empty() {
        return None;
    }
    test.fully_qualified_name()
}

/// VSTest compares `~`, `=` and `DisplayName=` case-insensitively.
fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// A display name `--filter` cannot express: `\"` has no working escape and VSTest trims the
/// value, so a name with whitespace at either end never equals itself.
fn expressible_as_display_name(display_name: &str) -> bool {
    !display_name.contains("\\\"") && display_name.trim() == display_name
}

/// The longest piece of a display name that `--filter` can express.
fn expressible_fragment(display_name: &str) -> String {
    display_name
        .split("\\\"")
        .map(str::trim)
        .max_by_key(|piece| piece.chars().count())
        .unwrap_or_default()
        .to_string()
}

/// The test list folded once, so each candidate term is checked without scanning every test.
struct TestIndex {
    selected: Vec<bool>,
    unselected: Vec<usize>,
    names: Vec<Option<String>>,
    displays: Vec<String>,
    by_name: HashMap<String, Vec<usize>>,
    by_display: HashMap<String, Vec<usize>>,
    /// Every segment before the last of an unselected known name, reversed and sorted, to find
    /// the segments that end with the first segment of a `~` term.
    reversed_segments: Vec<String>,
    /// Unselected known names by each adjacent pair of segments before the last (`ns.cls.` for
    /// `ns.cls.method`).
    unselected_by_pair: HashMap<String, Vec<usize>>,
    unselected_with_hidden_name: bool,
}

impl TestIndex {
    fn new(tests: &[ListedTest], selected: &[bool]) -> TestIndex {
        let selected: Vec<bool> = (0..tests.len())
            .map(|index| selected.get(index).copied().unwrap_or(false))
            .collect();
        let unselected: Vec<usize> = selected
            .iter()
            .enumerate()
            .filter(|(_, is_selected)| !**is_selected)
            .map(|(index, _)| index)
            .collect();
        let names: Vec<Option<String>> = tests
            .iter()
            .map(|test| known_name(test).map(|name| fold(&name)))
            .collect();
        let displays: Vec<String> = tests.iter().map(|test| fold(&test.display_name)).collect();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, name) in names.iter().enumerate() {
            if let Some(name) = name {
                by_name.entry(name.clone()).or_default().push(index);
            }
        }
        let mut by_display: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, display) in displays.iter().enumerate() {
            by_display.entry(display.clone()).or_default().push(index);
        }
        let mut segments: HashSet<&str> = HashSet::new();
        let mut unselected_by_pair: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unselected_with_hidden_name = false;
        for index in &unselected {
            match names.get(*index) {
                Some(Some(name)) => {
                    let parts: Vec<&str> = name.split('.').collect();
                    let before_method = parts
                        .get(..parts.len().saturating_sub(1))
                        .unwrap_or_default();
                    segments.extend(before_method.iter().copied());
                    for pair in before_method.windows(2) {
                        if let [first, second] = pair {
                            unselected_by_pair
                                .entry(format!("{first}.{second}."))
                                .or_default()
                                .push(*index);
                        }
                    }
                }
                _ => unselected_with_hidden_name = true,
            }
        }
        let mut reversed_segments: Vec<String> = segments
            .into_iter()
            .map(|segment| segment.chars().rev().collect())
            .collect();
        reversed_segments.sort_unstable();
        TestIndex {
            selected,
            unselected,
            names,
            displays,
            by_name,
            by_display,
            reversed_segments,
            unselected_by_pair,
            unselected_with_hidden_name,
        }
    }

    /// The unselected segments that end with `suffix`.
    fn segments_ending_with<'a>(&'a self, suffix: &str) -> impl Iterator<Item = String> + 'a {
        let reversed: String = suffix.chars().rev().collect();
        let first = self
            .reversed_segments
            .partition_point(|segment| segment.as_str() < reversed.as_str());
        self.reversed_segments
            .iter()
            .skip(first)
            .take_while(move |segment| segment.starts_with(&reversed))
            .map(|segment| segment.chars().rev().collect())
    }

    /// Whether the term would run an unselected test.
    ///
    /// A term is `seg.seg.`: every segment but the first is a whole name segment, the first may be
    /// the end of one. One segment is answered by the segments that end with it, two by those
    /// followed by the second in some name, more by the names that have the last two segments
    /// together, checked against the whole term.
    fn leaks(&self, term: &Term) -> bool {
        let Term::QualifiedContains(value) = term else {
            return self.unselected_matches(term).next().is_some();
        };
        if self.unselected_with_hidden_name {
            return true;
        }
        let value = fold(value);
        let contains = |index: &usize| matches!(self.names.get(*index), Some(Some(name)) if name.contains(&value));
        let Some(body) = value.strip_suffix('.') else {
            return self.unselected.iter().any(contains);
        };
        let segments: Vec<&str> = body.split('.').collect();
        match segments.as_slice() {
            [only] => self.segments_ending_with(only).next().is_some(),
            [first, second] => self.segments_ending_with(first).any(|segment| {
                self.unselected_by_pair
                    .contains_key(&format!("{segment}.{second}."))
            }),
            [.., second_to_last, last] => self
                .unselected_by_pair
                .get(&format!("{second_to_last}.{last}."))
                .is_some_and(|candidates| candidates.iter().any(contains)),
            [] => false,
        }
    }

    fn is_selected(&self, index: usize) -> bool {
        self.selected.get(index).copied().unwrap_or(false)
    }

    /// Unselected tests the term would run.
    fn unselected_matches<'a>(&'a self, term: &'a Term) -> Box<dyn Iterator<Item = usize> + 'a> {
        let from_map = |map: &'a HashMap<String, Vec<usize>>, value: &str| {
            map.get(&fold(value))
                .into_iter()
                .flatten()
                .copied()
                .filter(|index| !self.is_selected(*index))
                .collect::<Vec<usize>>()
                .into_iter()
        };
        match term {
            Term::QualifiedContains(value) => {
                let value = fold(value);
                Box::new(self.unselected.iter().copied().filter(move |index| {
                    match self.names.get(*index) {
                        Some(Some(name)) => name.contains(&value),
                        Some(None) => true,
                        None => false,
                    }
                }))
            }
            Term::QualifiedEquals(value) => Box::new(from_map(&self.by_name, value)),
            Term::DisplayEquals(value) => Box::new(from_map(&self.by_display, value)),
            Term::DisplayContains(value) => {
                let value = fold(value);
                Box::new(self.unselected.iter().copied().filter(move |index| {
                    self.displays
                        .get(*index)
                        .is_some_and(|display| display.contains(&value))
                }))
            }
        }
    }
}

fn cover_node(
    node: &TestNode,
    tests: &[ListedTest],
    index: &TestIndex,
    terms: &mut Vec<Term>,
    over_selected: &mut Vec<usize>,
) {
    let selected_count = node
        .test_indices
        .iter()
        .filter(|test_index| index.is_selected(**test_index))
        .count();
    if selected_count == 0 {
        return;
    }
    let fully_selected = selected_count == node.test_indices.len();
    let first_test = node
        .test_indices
        .first()
        .and_then(|test_index| tests.get(*test_index));
    let every_name_known = node
        .test_indices
        .iter()
        .all(|test_index| matches!(index.names.get(*test_index), Some(Some(_))));
    let term = match node.kind {
        NodeKind::Namespace | NodeKind::Class if fully_selected && every_name_known => {
            Some(Term::QualifiedContains(format!("{}.", node.qualified_name)))
        }
        NodeKind::Method if fully_selected && every_name_known => {
            Some(Term::QualifiedEquals(node.qualified_name.clone()))
        }
        NodeKind::Method if fully_selected && node.test_indices.len() == 1 => {
            first_test.map(|test| Term::DisplayEquals(test.display_name.clone()))
        }
        NodeKind::Row => Some(Term::DisplayEquals(node.qualified_name.clone())),
        _ => None,
    };

    if let Some(term) = term {
        let addressable = match &term {
            Term::DisplayEquals(display_name) => expressible_as_display_name(display_name),
            _ => true,
        };
        if addressable && !index.leaks(&term) {
            terms.push(term);
            return;
        }
        if node.children.is_empty() {
            let Some(first_test) = first_test else {
                return;
            };
            let fallback = match known_name(first_test) {
                Some(method_name) => Term::QualifiedEquals(method_name),
                None => Term::DisplayContains(expressible_fragment(&first_test.display_name)),
            };
            over_selected.extend(index.unselected_matches(&fallback));
            terms.push(fallback);
            return;
        }
    }
    for child in &node.children {
        cover_node(child, tests, index, terms, over_selected);
    }
}

fn join_terms(terms: &[Term], max_filter_length: usize) -> Vec<String> {
    let mut filters: Vec<String> = Vec::new();
    for term in terms {
        let rendered = term.render();
        match filters.last_mut() {
            Some(last) if last.len() + 1 + rendered.len() <= max_filter_length => {
                last.push('|');
                last.push_str(&rendered);
            }
            _ => filters.push(rendered),
        }
    }
    filters
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tree::{build_test_tree, parse_list_tests};
    use pretty_assertions::assert_eq;
    use serde_json_lenient::Value;

    // source: see test_tree.rs, zed-dotnet-plan/design/fixtures/W0/list-tests.UnitTest.stdout.txt
    const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
    // synthetic: see test_tree.rs, list-tests.synthetic-filter-project.stdout.txt
    const SYNTHETIC_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-filter-project.stdout.txt");
    // source: filters built by the proof for 31 selections over the real list, each verified
    // against real `dotnet test --list-tests --filter` (design/W0.md 2.3 P6); copied from
    // zed-dotnet-plan/design/fixtures/W0/filter-roundtrip.UnitTest.cases.json
    const UNIT_TEST_CASES: &str = include_str!("../fixtures/filter-roundtrip.UnitTest.cases.json");
    // synthetic: 44 selections over the synthetic list, each verified against real
    // `dotnet test --list-tests --filter`; copied from
    // zed-dotnet-plan/design/fixtures/W0/filter-roundtrip.synthetic.cases.json
    const SYNTHETIC_CASES: &str = include_str!("../fixtures/filter-roundtrip.synthetic.cases.json");
    // synthetic: `dotnet test --list-tests` of
    // zed-dotnet-plan/design/fixtures/W0/synthetic-hidden-names (a custom `DisplayName` shaped
    // like a qualified name, two tests with the same display name, `%XX` in display names)
    const HIDDEN_NAMES_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-hidden-names.stdout.txt");
    // synthetic: every selection of one test, and of all but one, with the tests the real dotnet
    // listed for the filter we build (checked with tools/check-filter-cases.py)
    const HIDDEN_NAMES_CASES: &str =
        include_str!("../fixtures/filter-roundtrip.synthetic-hidden-names.cases.json");

    const NAMESPACE: &str = "VendorSmart.Core.Api.UnitTest";

    struct RecordedCase {
        name: String,
        filters: Vec<String>,
        expected: Vec<String>,
    }

    fn recorded_cases(json: &str) -> Vec<RecordedCase> {
        let strings = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.as_str().unwrap().to_string())
                .collect()
        };
        serde_json_lenient::from_str::<Value>(json)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|case| RecordedCase {
                name: case["name"].as_str().unwrap().to_string(),
                filters: strings(&case["filters"]),
                expected: strings(&case["expected"]),
            })
            .collect()
    }

    struct Fixture {
        tests: Vec<ListedTest>,
        tree: Vec<TestNode>,
    }

    impl Fixture {
        fn from_list(list: &str) -> Fixture {
            Fixture::from_tests(parse_list_tests(list).unwrap())
        }

        fn from_tests(tests: Vec<ListedTest>) -> Fixture {
            let tree = build_test_tree(&tests);
            Fixture { tests, tree }
        }

        fn node(&self, qualified_name: &str) -> &TestNode {
            fn find<'a>(nodes: &'a [TestNode], qualified_name: &str) -> Option<&'a TestNode> {
                nodes.iter().find_map(|node| {
                    if node.qualified_name == qualified_name && node.kind != NodeKind::Row {
                        Some(node)
                    } else {
                        find(&node.children, qualified_name)
                    }
                })
            }
            find(&self.tree, qualified_name).unwrap_or_else(|| panic!("no node {qualified_name}"))
        }

        fn all_nodes(&self) -> Vec<&TestNode> {
            fn collect<'a>(nodes: &'a [TestNode], out: &mut Vec<&'a TestNode>) {
                for node in nodes {
                    out.push(node);
                    collect(&node.children, out);
                }
            }
            let mut out = Vec::new();
            collect(&self.tree, &mut out);
            out
        }

        fn selection(&self, nodes: &[&TestNode]) -> Vec<bool> {
            let mut selected = vec![false; self.tests.len()];
            for node in nodes {
                for index in &node.test_indices {
                    selected[*index] = true;
                }
            }
            selected
        }

        fn selection_of_names(&self, names: &[String]) -> Vec<bool> {
            self.tests
                .iter()
                .map(|test| names.contains(&test.display_name))
                .collect()
        }

        fn build(&self, selected: &[bool], max_filter_length: usize) -> Option<BuiltFilter> {
            build_filter(&self.tests, &self.tree, selected, max_filter_length)
        }
    }

    /// Splits at unescaped `|` and undoes `escape_filter_value`.
    fn split_filter(filter: &str) -> Vec<String> {
        let filter = crate::test_support::msbuild_decode(filter);
        let mut terms = vec![String::new()];
        let mut characters = filter.chars();
        while let Some(character) = characters.next() {
            match character {
                '\\' => {
                    if let Some(escaped) = characters.next() {
                        terms.last_mut().unwrap().push('\u{0}');
                        terms.last_mut().unwrap().push(escaped);
                    }
                }
                '|' => terms.push(String::new()),
                other => terms.last_mut().unwrap().push(other),
            }
        }
        terms
    }

    /// The tests `dotnet test --filter` would run; VSTest compares case-insensitively.
    /// `real_name` is the real fully qualified name, which for tests with a custom `DisplayName`
    /// comes from the source file.
    fn simulate_run(
        filters: &[String],
        tests: &[ListedTest],
        real_name: impl Fn(&ListedTest) -> String,
    ) -> Vec<usize> {
        let terms: Vec<(String, String, String)> = filters
            .iter()
            .flat_map(|filter| split_filter(filter))
            .map(|term| {
                let term = term.replace('\u{0}', "");
                let (property, rest) = term
                    .split_once(['~', '='])
                    .unwrap_or_else(|| panic!("no operator in {term}"));
                let operator = term
                    .chars()
                    .nth(property.chars().count())
                    .unwrap()
                    .to_string();
                (property.to_string(), operator, rest.to_string())
            })
            .collect();
        tests
            .iter()
            .enumerate()
            .filter(|(_, test)| {
                terms.iter().any(|(property, operator, value)| {
                    let subject = if property == "FullyQualifiedName" {
                        real_name(test)
                    } else {
                        test.display_name.clone()
                    }
                    .to_lowercase();
                    let value = value.to_lowercase();
                    if operator == "~" {
                        subject.contains(&value)
                    } else {
                        subject == value
                    }
                })
            })
            .map(|(index, _)| index)
            .collect()
    }

    // SYNTHETIC: the real fully qualified names of the three unqualified tests, read from
    // zed-dotnet-plan/design/fixtures/W0/synthetic-filter-project/EdgeTests.cs
    fn synthetic_real_name(test: &ListedTest) -> String {
        match test.fully_qualified_name() {
            Some(name) => name,
            None => match test.method.as_str() {
                "A readable name" => "Synthetic.Edge.Named.HasDisplayName".to_string(),
                "Readable theory" => "Synthetic.Edge.Named.ThemedTheory".to_string(),
                other => panic!("unknown unqualified test {other}"),
            },
        }
    }

    fn real_name(test: &ListedTest) -> String {
        test.fully_qualified_name().unwrap()
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize
        }
    }

    #[test]
    fn escape_filter_value_escapes_each_special_character() {
        // synthetic: table from the escape probe (design/W0.md 2.3 P6)
        for character in "\\()&|=!~\"".chars() {
            assert_eq!(
                escape_filter_value(&character.to_string()),
                format!("\\{character}")
            );
        }
        for character in '!'..='~' {
            if !"\\()&|=!~\"%".contains(character) {
                assert_eq!(
                    escape_filter_value(&character.to_string()),
                    character.to_string()
                );
            }
        }
        assert_eq!(escape_filter_value("%"), "%25");
        assert_eq!(escape_filter_value("a%3Bb"), "a%253Bb");
        assert_eq!(escape_filter_value(" "), " ");
        assert_eq!(escape_filter_value("é"), "é");
        assert_eq!(escape_filter_value(""), "");
    }

    #[test]
    fn filter_for_one_namespace_class_method_and_row_uses_the_expected_operators() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let class_name = format!("{NAMESPACE}.Utils.PhoneNumberUtilsTest");
        let method_name =
            format!("{class_name}.ToCanonical_ShouldStripFormattingAndPrependCountryCode");
        let row = fixture
            .node(&method_name)
            .children
            .iter()
            .find(|row| row.label.starts_with("(raw: \"(212) 555-0100\""))
            .unwrap();
        let built = |node: &TestNode| {
            fixture
                .build(&fixture.selection(&[node]), 30_000)
                .unwrap()
                .filters
        };

        assert_eq!(
            built(fixture.node(&format!("{NAMESPACE}.Utils"))),
            [format!("FullyQualifiedName~{NAMESPACE}.Utils.")]
        );
        assert_eq!(
            built(fixture.node(&class_name)),
            [format!("FullyQualifiedName~{class_name}.")]
        );
        assert_eq!(
            built(fixture.node(&method_name)),
            [format!("FullyQualifiedName={method_name}")]
        );
        assert_eq!(
            built(row),
            [format!(
                "DisplayName={method_name}\\(raw: \\\"\\(212\\) 555-0100\\\", expected: \\\"12125550100\\\"\\)"
            )]
        );
    }

    #[test]
    fn filter_for_everything_selected_needs_no_filter() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let everything = fixture
            .build(&vec![true; fixture.tests.len()], 100)
            .unwrap();
        assert_eq!(everything.filters, Vec::<String>::new());
        assert_eq!(everything.over_selected, Vec::<usize>::new());
        assert_eq!(fixture.build(&vec![false; fixture.tests.len()], 100), None);
        assert_eq!(build_filter(&[], &[], &[], 100), None);
    }

    #[test]
    fn filter_unions_sibling_terms_with_a_pipe() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let classes = [
            fixture.node(&format!("{NAMESPACE}.Utils.PhoneNumberUtilsTest")),
            fixture.node(&format!("{NAMESPACE}.Common.ValidationsTest")),
            fixture.node(&format!("{NAMESPACE}.Common.EmailServiceCanSendToTest")),
        ];
        let built = fixture.build(&fixture.selection(&classes), 30_000).unwrap();

        assert_eq!(built.filters.len(), 1);
        assert_eq!(built.filters[0].matches('|').count(), 2);
        assert_eq!(split_filter(&built.filters[0]).len(), 3);
    }

    #[test]
    fn filter_for_class_minus_one_method_lists_the_remaining_methods() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let class = fixture.node(&format!("{NAMESPACE}.Common.AuthorizationStoreTest"));
        let (removed, remaining) = class.children.split_first().unwrap();
        let remaining: Vec<&TestNode> = remaining.iter().collect();
        let built = fixture
            .build(&fixture.selection(&remaining), 30_000)
            .unwrap();

        let expected: Vec<String> = remaining
            .iter()
            .map(|method| format!("FullyQualifiedName={}", method.qualified_name))
            .collect();
        assert_eq!(built.filters, [expected.join("|")]);
        assert!(!built.filters[0].contains(&removed.qualified_name));
        assert!(!built.filters[0].contains('~'));
    }

    #[test]
    fn filter_for_theory_minus_first_row_lists_the_remaining_rows_by_display_name() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let method = fixture.node(&format!(
            "{NAMESPACE}.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldStripFormattingAndPrependCountryCode"
        ));
        let rows: Vec<&TestNode> = method.children.iter().skip(1).collect();
        let built = fixture.build(&fixture.selection(&rows), 30_000).unwrap();

        assert_eq!(built.over_selected, Vec::<usize>::new());
        assert_eq!(built.filters.len(), 1);
        assert_eq!(split_filter(&built.filters[0]).len(), 5);
        assert!(built.filters[0].starts_with("DisplayName="));
        assert!(!built.filters[0].contains("FullyQualifiedName"));
        let ran = simulate_run(&built.filters, &fixture.tests, real_name);
        let expected: Vec<usize> = rows.iter().map(|row| row.test_indices[0]).collect();
        assert_eq!(ran, expected);
    }

    #[test]
    fn filter_never_selects_unselected_tests_on_the_real_list() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let nodes = fixture.all_nodes();
        let mut random = Lcg(12345);
        for round in 0..200 {
            let picked: Vec<&TestNode> = (0..1 + random.next() % 6)
                .map(|_| nodes[random.next() % nodes.len()])
                .collect();
            let selected = fixture.selection(&picked);
            let Some(built) = fixture
                .build(&selected, 30_000)
                .filter(|built| !built.filters.is_empty())
            else {
                continue;
            };

            let ran = simulate_run(&built.filters, &fixture.tests, real_name);
            let expected: Vec<usize> = (0..selected.len())
                .filter(|index| selected[*index] || built.over_selected.contains(index))
                .collect();
            assert_eq!(ran, expected, "round {round}");
        }
    }

    #[test]
    fn filter_reports_the_case_twin_of_a_selected_row_on_the_real_list() {
        // source: the real list has the rows `to: "vendor@acme.com"` and `to: "Vendor@Acme.com"`
        // of EmailServiceCanSendToTest; VSTest runs both for either `DisplayName=` term
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let position = |text: &str| {
            fixture
                .tests
                .iter()
                .position(|test| test.display_name.ends_with(text))
                .unwrap()
        };
        let lower = position("ForWhatTheSendPathDelivers(to: \"vendor@acme.com\")");
        let mixed = position("ForWhatTheSendPathDelivers(to: \"Vendor@Acme.com\")");
        let mut selected = vec![false; fixture.tests.len()];
        selected[lower] = true;

        let built = fixture.build(&selected, 30_000).unwrap();

        let ran = simulate_run(&built.filters, &fixture.tests, real_name);
        assert!(ran.contains(&lower) && ran.contains(&mixed));
        assert!(built.over_selected.contains(&mixed));
        for index in ran {
            assert!(index == lower || built.over_selected.contains(&index));
        }
    }

    #[test]
    fn filter_reports_classes_that_differ_only_by_case() {
        // synthetic: VSTest compares names case-insensitively, so `A.Foo` cannot be selected
        // without `A.foo`
        let fixture = Fixture::from_tests(
            parse_list_tests(
                "The following Tests are available:\n    A.Foo.M\n    A.foo.M\n    A.Bar.M\n",
            )
            .unwrap(),
        );
        let selected = fixture.selection(&[fixture.node("A.Foo")]);

        let built = fixture.build(&selected, 30_000).unwrap();

        assert_eq!(built.filters, ["FullyQualifiedName=A.Foo.M"]);
        assert_eq!(built.over_selected, [1]);
        assert_eq!(
            simulate_run(&built.filters, &fixture.tests, real_name),
            [0, 1]
        );
    }

    #[test]
    fn filter_matches_the_strings_recorded_from_real_dotnet_runs() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let cases = recorded_cases(UNIT_TEST_CASES);
        assert_eq!(cases.len(), 31);
        for case in cases {
            let selected = fixture.selection_of_names(&case.expected);
            assert_eq!(
                selected.iter().filter(|selected| **selected).count(),
                case.expected.len(),
                "{}",
                case.name
            );
            let built = fixture.build(&selected, 7000).unwrap();
            // the two cases that select all 1144 tests need no filter (design gate correction)
            if matches!(case.name.as_str(), "whole root namespace" | "everything") {
                assert_eq!(built.filters, Vec::<String>::new(), "{}", case.name);
            } else {
                assert_eq!(built.filters, case.filters, "{}", case.name);
            }
            assert_eq!(built.over_selected, Vec::<usize>::new(), "{}", case.name);
        }
    }

    #[test]
    fn filter_matches_the_strings_recorded_for_the_synthetic_project() {
        let fixture = Fixture::from_list(SYNTHETIC_LIST);
        let cases = recorded_cases(SYNTHETIC_CASES);
        assert_eq!(cases.len(), 44);
        for case in cases {
            let selected = if let Some(name) = case
                .name
                .strip_prefix("class ")
                .or_else(|| case.name.strip_prefix("namespace "))
            {
                fixture.selection(&[fixture.node(name)])
            } else {
                fixture.selection_of_names(std::slice::from_ref(&case.name))
            };
            let built = fixture.build(&selected, 30_000).unwrap();

            // A line without a namespace may be a custom `DisplayName`, so the global
            // class is addressed by display name. Checked against the real dotnet:
            // `--filter DisplayName=GlobalNamespaceTests.InGlobalNamespace` lists that one test.
            if case.name == "GlobalNamespaceTests.InGlobalNamespace" {
                assert_eq!(
                    built.filters,
                    ["DisplayName=GlobalNamespaceTests.InGlobalNamespace"]
                );
            } else {
                assert_eq!(built.filters, case.filters, "{}", case.name);
            }
            let mut expected_run: Vec<&str> = (0..selected.len())
                .filter(|index| selected[*index] || built.over_selected.contains(index))
                .map(|index| fixture.tests[index].display_name.as_str())
                .collect();
            expected_run.sort_unstable();
            let mut recorded: Vec<&str> = case.expected.iter().map(String::as_str).collect();
            recorded.sort_unstable();
            assert_eq!(expected_run, recorded, "{}", case.name);
            if case.name == "Synthetic.Chars.CharTests.T(s: \"x\\\"y\")" {
                assert_eq!(built.over_selected.len(), 33);
                assert_eq!(
                    built.filters,
                    ["FullyQualifiedName=Synthetic.Chars.CharTests.T"]
                );
            } else {
                assert_eq!(built.over_selected, Vec::<usize>::new(), "{}", case.name);
            }
        }
    }

    #[test]
    fn filter_for_rows_with_special_characters_round_trips() {
        let fixture = Fixture::from_list(SYNTHETIC_LIST);
        let cases = recorded_cases(SYNTHETIC_CASES);
        let punctuation: Vec<&RecordedCase> = cases
            .iter()
            .filter(|case| {
                case.name.starts_with("Synthetic.Chars.CharTests.T(") && !case.name.contains("\\\"")
            })
            .collect();
        assert_eq!(punctuation.len(), 33);
        for case in punctuation {
            let selected = fixture.selection_of_names(std::slice::from_ref(&case.name));
            let built = fixture.build(&selected, 30_000).unwrap();
            assert_eq!(built.filters, case.filters, "{}", case.name);
        }
        let paren =
            fixture.selection_of_names(&["Synthetic.Chars.CharTests.T(s: \"x(y\")".to_string()]);
        assert_eq!(
            fixture.build(&paren, 30_000).unwrap().filters,
            ["DisplayName=Synthetic.Chars.CharTests.T\\(s: \\\"x\\(y\\\"\\)"]
        );
    }

    #[test]
    fn filter_for_custom_display_name_tests_uses_display_name_equality() {
        let fixture = Fixture::from_list(SYNTHETIC_LIST);
        let selected = fixture.selection_of_names(&["Readable theory(n: 1)".to_string()]);
        let built = fixture.build(&selected, 30_000).unwrap();
        assert_eq!(built.filters, ["DisplayName=Readable theory\\(n: 1\\)"]);
        assert_eq!(built.over_selected, Vec::<usize>::new());
    }

    #[test]
    fn filter_for_nested_class_and_global_namespace_classes() {
        let qualified_only: Vec<ListedTest> = parse_list_tests(SYNTHETIC_LIST)
            .unwrap()
            .into_iter()
            .filter(|test| test.qualified && !test.namespace.is_empty())
            .collect();
        let only_qualified = Fixture::from_tests(qualified_only);
        let full = Fixture::from_list(SYNTHETIC_LIST);
        let filter_for = |fixture: &Fixture, class: &str| {
            let selected = fixture.selection(&[fixture.node(class)]);
            fixture.build(&selected, 30_000).unwrap()
        };

        // no unqualified test in the list, so `~` terms are safe
        let nested = filter_for(&only_qualified, "Synthetic.Edge.Outer+Inner");
        assert_eq!(
            nested.filters,
            ["FullyQualifiedName~Synthetic.Edge.Outer+Inner."]
        );
        let outer = filter_for(&only_qualified, "Synthetic.Edge.Outer");
        assert_eq!(outer.filters, ["FullyQualifiedName~Synthetic.Edge.Outer."]);
        let ran = simulate_run(&outer.filters, &only_qualified.tests, real_name);
        let names: Vec<&str> = ran
            .iter()
            .map(|index| only_qualified.tests[*index].display_name.as_str())
            .collect();
        assert_eq!(names, ["Synthetic.Edge.Outer.OuterMethod"]);

        // the full list holds three unqualified tests, so the same selections use method terms
        assert_eq!(
            filter_for(&full, "Synthetic.Edge.Outer+Inner").filters,
            ["FullyQualifiedName=Synthetic.Edge.Outer+Inner.NestedMethod"]
        );
        // a line without a namespace may be a custom `DisplayName`: only `DisplayName=` is safe
        assert_eq!(
            filter_for(&full, "GlobalNamespaceTests").filters,
            ["DisplayName=GlobalNamespaceTests.InGlobalNamespace"]
        );
    }

    #[test]
    fn filter_splits_into_chunks_below_the_maximum_length() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let rows: Vec<&TestNode> = fixture
            .all_nodes()
            .into_iter()
            .filter(|node| node.kind == NodeKind::Row)
            .step_by(7)
            .take(60)
            .collect();
        assert_eq!(rows.len(), 60);
        let selected = fixture.selection(&rows);

        let unsplit = fixture.build(&selected, usize::MAX).unwrap();
        assert_eq!(unsplit.filters.len(), 1);
        let split = fixture.build(&selected, 300).unwrap();

        assert!(split.filters.len() > 1);
        for chunk in &split.filters {
            assert!(chunk.len() <= 300 || !chunk.contains('|'), "{chunk}");
        }
        let split_terms: Vec<String> = split
            .filters
            .iter()
            .flat_map(|chunk| split_filter(chunk))
            .collect();
        assert_eq!(split_terms, split_filter(&unsplit.filters[0]));
        assert_eq!(
            simulate_run(&split.filters, &fixture.tests, real_name),
            simulate_run(&unsplit.filters, &fixture.tests, real_name)
        );
    }

    #[test]
    fn filter_with_a_term_longer_than_the_limit_emits_it_alone() {
        let fixture = Fixture::from_list(UNIT_TEST_LIST);
        let rows: Vec<&TestNode> = fixture
            .all_nodes()
            .into_iter()
            .filter(|node| node.kind == NodeKind::Row)
            .take(2)
            .collect();
        let built = fixture.build(&fixture.selection(&rows), 10).unwrap();

        assert_eq!(built.filters.len(), 2);
        assert!(
            built
                .filters
                .iter()
                .all(|filter| filter.len() > 10 && !filter.contains("\\|"))
        );
        assert!(
            built
                .filters
                .iter()
                .all(|filter| split_filter(filter).len() == 1)
        );
    }

    #[test]
    fn filter_guard_replaces_a_leaking_prefix_term() {
        // synthetic: `A.Foo.` is also contained in `X.A.Foo.m1`
        let tests = parse_list_tests(
            "The following Tests are available:\n    A.Foo.m1\n    A.Foo.m2\n    X.A.Foo.m1\n",
        )
        .unwrap();
        let fixture = Fixture::from_tests(tests);
        let selected = fixture.selection(&[fixture.node("A.Foo")]);

        let built = fixture.build(&selected, 30_000).unwrap();

        assert_eq!(
            built.filters,
            ["FullyQualifiedName=A.Foo.m1|FullyQualifiedName=A.Foo.m2"]
        );
        assert_eq!(built.over_selected, Vec::<usize>::new());
    }

    #[test]
    fn filter_treats_unselected_unqualified_tests_as_matched_by_any_contains_term() {
        let fixture = Fixture::from_list(SYNTHETIC_LIST);

        let class = fixture
            .build(
                &fixture.selection(&[fixture.node("Synthetic.Edge.Named")]),
                30_000,
            )
            .unwrap();
        assert_eq!(
            class.filters,
            ["FullyQualifiedName=Synthetic.Edge.Named.ComplexArgs"]
        );
        assert_eq!(class.over_selected, Vec::<usize>::new());

        let namespace = fixture
            .build(
                &fixture.selection(&[fixture.node("Synthetic.Edge")]),
                30_000,
            )
            .unwrap();
        assert_eq!(
            namespace.filters,
            [
                "FullyQualifiedName=Synthetic.Edge.Named.ComplexArgs|FullyQualifiedName=Synthetic.Edge.Outer.OuterMethod|FullyQualifiedName=Synthetic.Edge.Outer+Inner.NestedMethod"
            ]
        );
        assert_eq!(namespace.over_selected, Vec::<usize>::new());
    }

    #[test]
    fn filter_never_selects_unselected_tests_on_the_synthetic_list() {
        let fixture = Fixture::from_list(SYNTHETIC_LIST);
        let nodes = fixture.all_nodes();
        let mut random = Lcg(12345);
        let (mut checked, mut with_over_selection) = (0, 0);
        for round in 0..2000 {
            let picked: Vec<&TestNode> = (0..1 + random.next() % 6)
                .map(|_| nodes[random.next() % nodes.len()])
                .collect();
            let selected = fixture.selection(&picked);
            if selected.iter().all(|selected| *selected) {
                continue;
            }
            let built = fixture.build(&selected, 30_000).unwrap();
            checked += 1;

            let ran = simulate_run(&built.filters, &fixture.tests, synthetic_real_name);
            let expected: Vec<usize> = (0..selected.len())
                .filter(|index| selected[*index] || built.over_selected.contains(index))
                .collect();
            assert_eq!(ran, expected, "round {round}");
            if !built.over_selected.is_empty() {
                with_over_selection += 1;
                assert!(
                    (0..selected.len()).any(|index| selected[index]
                        && fixture.tests[index].display_name.contains("\\\"")),
                    "round {round}: over-selection without a backslash-quote row"
                );
            }
        }
        assert!(checked > 1500, "{checked}");
        assert!(with_over_selection > 0);
    }

    // synthetic: `dotnet test --list-tests` of
    // zed-dotnet-plan/reports/W0-scrutiny/probe-project (generic theories, `DisplayName`s with a
    // dot and with leading or trailing whitespace, classes that differ only by case)
    const PROBE_LIST: &str =
        include_str!("../fixtures/list-tests.scrutiny-probe.synthetic.stdout.txt");

    // synthetic: the real fully qualified names from ProbeTests.cs
    fn probe_real_name(test: &ListedTest) -> String {
        match test.display_name.as_str() {
            "Version.Parse" => "Probe.Dotted.Named.VersionParse".to_string(),
            " leading space" => "Probe.Dotted.Named.LeadingSpace".to_string(),
            "trailing space " => "Probe.Dotted.Named.TrailingSpace".to_string(),
            _ => test
                .fully_qualified_name()
                .unwrap_or_else(|| panic!("no real name for {}", test.display_name)),
        }
    }

    #[test]
    fn filter_uses_the_method_term_for_generic_theory_rows() {
        let fixture = Fixture::from_list(PROBE_LIST);
        let method = fixture.node("Probe.Generic.GenericTheories.Single");
        let built = fixture
            .build(&fixture.selection(&[method]), 30_000)
            .unwrap();

        assert_eq!(
            built.filters,
            ["FullyQualifiedName=Probe.Generic.GenericTheories.Single"]
        );
        assert_eq!(built.over_selected, Vec::<usize>::new());
        let ran = simulate_run(&built.filters, &fixture.tests, probe_real_name);
        assert_eq!(ran, method.test_indices);
    }

    #[test]
    fn filter_never_selects_unselected_tests_on_the_probe_list() {
        let fixture = Fixture::from_list(PROBE_LIST);
        let nodes = fixture.all_nodes();
        let mut random = Lcg(99);
        for round in 0..1000 {
            let picked: Vec<&TestNode> = (0..1 + random.next() % 4)
                .map(|_| nodes[random.next() % nodes.len()])
                .collect();
            let selected = fixture.selection(&picked);
            if selected.iter().all(|selected| *selected) {
                continue;
            }
            let built = fixture.build(&selected, 30_000).unwrap();

            let ran = simulate_run(&built.filters, &fixture.tests, probe_real_name);
            let expected: Vec<usize> = (0..selected.len())
                .filter(|index| selected[*index] || built.over_selected.contains(index))
                .collect();
            assert_eq!(ran, expected, "round {round}: {:?}", built.filters);
        }
    }

    #[test]
    fn filter_addresses_a_display_name_with_a_dot_by_display_name() {
        // `Version.Parse` is a `[Fact(DisplayName = ...)]`; `FullyQualifiedName=Version.Parse`
        // matches nothing in the real dotnet
        let fixture = Fixture::from_list(PROBE_LIST);
        let selected = fixture.selection_of_names(&["Version.Parse".to_string()]);
        let built = fixture.build(&selected, 30_000).unwrap();
        assert_eq!(built.filters, ["DisplayName=Version.Parse"]);

        let namespace = fixture.selection(&[fixture.node("Probe.Dotted")]);
        let built = fixture.build(&namespace, 30_000).unwrap();
        assert!(!built.filters.iter().any(|filter| filter.contains('~')));
        let ran = simulate_run(&built.filters, &fixture.tests, probe_real_name);
        assert!(
            !ran.contains(
                &fixture
                    .tests
                    .iter()
                    .position(|test| test.display_name == "Version.Parse")
                    .unwrap()
            )
        );
        assert_eq!(built.over_selected, Vec::<usize>::new());
    }

    #[test]
    fn filter_reports_what_a_whitespace_edged_display_name_drags_in() {
        // `DisplayName= leading space` matches nothing (VSTest trims the value), so the filter
        // uses `DisplayName~` on the trimmed text and reports every other test it also runs
        let fixture = Fixture::from_list(PROBE_LIST);
        let leading = fixture.selection_of_names(&[" leading space".to_string()]);
        let built = fixture.build(&leading, 30_000).unwrap();
        assert_eq!(built.filters, ["DisplayName~leading space"]);
        assert_eq!(built.over_selected, Vec::<usize>::new());

        let trailing = fixture.selection_of_names(&["trailing space ".to_string()]);
        let built = fixture.build(&trailing, 30_000).unwrap();
        assert_eq!(built.filters, ["DisplayName~trailing space"]);
        assert_eq!(built.over_selected, Vec::<usize>::new());
    }

    #[test]
    fn filter_for_a_list_of_many_single_test_classes_is_not_quadratic() {
        // synthetic: 50,000 classes; every term for a selected class is checked against the
        // unselected tests (4.5 s in release when each check scanned them all)
        let mut text = String::from("The following Tests are available:\n");
        for index in 0..50_000 {
            text.push_str(&format!("    Ns{}.Cls{index}.M{index}\n", index % 50));
        }
        let fixture = Fixture::from_list(&text);
        let selected: Vec<bool> = (0..fixture.tests.len())
            .map(|index| index % 7 != 0)
            .collect();

        let built = fixture.build(&selected, 30_000).unwrap();

        assert_eq!(built.over_selected, Vec::<usize>::new());
        assert!(built.filters.len() > 1);
        assert!(built.filters.iter().all(|filter| !filter.contains("Cls0.")));
    }

    #[test]
    fn filter_matches_what_real_dotnet_lists_for_hidden_and_percent_names() {
        let fixture = Fixture::from_list(HIDDEN_NAMES_LIST);
        let cases = HIDDEN_NAMES_CASES;
        let cases: Vec<Value> = serde_json_lenient::from_str(cases).unwrap();
        assert_eq!(cases.len(), 20);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let mut selected = vec![false; fixture.tests.len()];
            for index in case["selected"].as_array().unwrap() {
                selected[index.as_u64().unwrap() as usize] = true;
            }
            let built = fixture.build(&selected, 30_000).unwrap();

            let recorded: Vec<String> = case["filters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|filter| filter.as_str().unwrap().to_string())
                .collect();
            assert_eq!(built.filters, recorded, "{name}");
            let mut expected_run: Vec<&str> = (0..selected.len())
                .filter(|index| selected[*index] || built.over_selected.contains(index))
                .map(|index| fixture.tests[index].display_name.as_str())
                .collect();
            expected_run.sort_unstable();
            let mut listed: Vec<&str> = case["expected"]
                .as_array()
                .unwrap()
                .iter()
                .map(|test| test.as_str().unwrap())
                .collect();
            listed.sort_unstable();
            assert_eq!(expected_run, listed, "{name}");
        }
    }

    #[test]
    fn filter_percent_in_a_display_name_is_written_as_percent_25() {
        let fixture = Fixture::from_list(HIDDEN_NAMES_LIST);
        let selected =
            fixture.selection_of_names(&["Real.Percent.Pct.Row(s: \"a%3Bb\")".to_string()]);

        let built = fixture.build(&selected, 30_000).unwrap();

        assert_eq!(
            built.filters,
            ["DisplayName=Real.Percent.Pct.Row\\(s: \\\"a%253Bb\\\"\\)"]
        );
    }

    #[test]
    fn filter_never_runs_the_hidden_test_behind_a_display_name_shaped_like_a_qualified_name() {
        // the list shows `Fake.Ns.Name`; its real name is Real.Ns.C.HiddenByDisplayName
        let fixture = Fixture::from_list(HIDDEN_NAMES_LIST);
        let hidden = fixture
            .tests
            .iter()
            .position(|test| test.display_name == "Fake.Ns.Name")
            .unwrap();
        assert!(!fixture.tests[hidden].qualified);

        let mut everything_else = vec![true; fixture.tests.len()];
        everything_else[hidden] = false;
        let built = fixture.build(&everything_else, 30_000).unwrap();
        assert!(built.filters.iter().all(|filter| !filter.contains('~')));
        let mut only_it = vec![false; fixture.tests.len()];
        only_it[hidden] = true;
        assert_eq!(
            fixture.build(&only_it, 30_000).unwrap().filters,
            ["DisplayName=Fake.Ns.Name"]
        );
    }

    #[test]
    fn filter_is_not_quadratic_for_single_segment_namespaces() {
        // synthetic: 20,000 namespaces of one segment; each `Ns<i>.` term used to be checked
        // against every unselected test (1.08 s in release at this size, 4x per doubling)
        let mut text = String::from("The following Tests are available:\n");
        for index in 0..20_000 {
            text.push_str(&format!("    Ns{index}.Cls.M\n"));
        }
        let fixture = Fixture::from_list(&text);
        let selected: Vec<bool> = (0..fixture.tests.len())
            .map(|index| index % 3 != 0)
            .collect();

        let started = std::time::Instant::now();
        let built = fixture.build(&selected, 30_000).unwrap();

        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(built.over_selected, Vec::<usize>::new());
        assert!(!built.filters.is_empty());
    }

    #[test]
    fn filter_is_not_quadratic_when_every_namespace_has_the_same_class_name() {
        // synthetic: 40,000 tests, one `HandlerTests` class per namespace (563 ms in release)
        let mut text = String::from("The following Tests are available:\n");
        for index in 0..40_000 {
            text.push_str(&format!("    App.Ns{index}.HandlerTests.M\n"));
        }
        let fixture = Fixture::from_list(&text);
        let selected: Vec<bool> = (0..fixture.tests.len())
            .map(|index| index % 3 != 0)
            .collect();

        let started = std::time::Instant::now();
        let built = fixture.build(&selected, 30_000).unwrap();

        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(built.over_selected, Vec::<usize>::new());
        assert!(!built.filters.is_empty());
    }

    #[test]
    fn filter_terms_of_one_and_two_segments_find_a_name_that_only_ends_with_them() {
        // synthetic: `Ns.` and `Ns.Cls.` are contained in the unselected `XNs.Cls.M`
        let fixture = Fixture::from_list(
            "The following Tests are available:\n    XNs.Cls.M\n    Ns.Cls.M\n    Ns.Cls.N\n",
        );
        let mut selected = vec![false; 3];
        selected[1] = true;
        selected[2] = true;

        let built = fixture.build(&selected, 30_000).unwrap();

        assert_eq!(
            built.filters,
            ["FullyQualifiedName=Ns.Cls.M|FullyQualifiedName=Ns.Cls.N"]
        );
    }
}
