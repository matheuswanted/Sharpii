use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use crate::test_run::ProgressLine;
use crate::{ListedTest, NodeKind, Outcome, TestNode, TestResult, build_filter, build_test_tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestState {
    NotRun,
    Running,
    Passed,
    Failed,
    Skipped,
}

/// A test duration in VSTest's words: `< 1 ms`, `12 ms`, `2.5 s`, `1 m 3 s`.
pub fn format_duration(duration: Duration) -> String {
    let milliseconds = duration.as_millis();
    if milliseconds < 1 {
        "< 1 ms".to_string()
    } else if milliseconds < 1000 {
        format!("{milliseconds} ms")
    } else if milliseconds < 60_000 {
        format!("{}.{} s", milliseconds / 1000, milliseconds % 1000 / 100)
    } else {
        let seconds = duration.as_secs();
        format!("{} m {} s", seconds / 60, seconds % 60)
    }
}

/// What is below one node, counted over its tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub running: usize,
}

impl Summary {
    /// The icon of a node: running while any test runs, failed while any failed, passed once every
    /// test passed or was skipped (and at least one passed), skipped when all were skipped; a node
    /// some of whose tests were never run stays not run, its label says how many passed.
    pub fn state(&self) -> TestState {
        if self.running > 0 {
            TestState::Running
        } else if self.failed > 0 {
            TestState::Failed
        } else if self.total > 0 && self.passed + self.skipped == self.total {
            if self.passed > 0 {
                TestState::Passed
            } else {
                TestState::Skipped
            }
        } else {
            TestState::NotRun
        }
    }

    /// The non-zero counts of what ran, in the order passed, failed, skipped, running: what a row
    /// draws as an icon and a number each.
    pub fn segments(&self) -> Vec<(TestState, usize)> {
        [
            (TestState::Passed, self.passed),
            (TestState::Failed, self.failed),
            (TestState::Skipped, self.skipped),
            (TestState::Running, self.running),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .collect()
    }

    /// `3 passed, 3 failed, 1 skipped, 7 total`, or `7 tests` before anything ran: the tooltip of
    /// a count.
    pub fn describe(&self) -> String {
        let segments = self.segments();
        if segments.is_empty() {
            return format!(
                "{} {}",
                self.total,
                if self.total == 1 { "test" } else { "tests" }
            );
        }
        let mut parts: Vec<String> = segments
            .into_iter()
            .map(|(state, count)| {
                let word = match state {
                    TestState::Passed => "passed",
                    TestState::Failed => "failed",
                    TestState::Skipped => "skipped",
                    TestState::Running => "running",
                    TestState::NotRun => "not run",
                };
                format!("{count} {word}")
            })
            .collect();
        parts.push(format!("{} total", self.total));
        parts.join(", ")
    }
}

/// How many finished runs of one test are kept.
pub const HISTORY_LIMIT: usize = 10;

/// One finished run of one test, as the TRX reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub state: TestState,
    pub duration: Duration,
    /// Time of day the test started (`10:41:31`).
    pub started: Option<String>,
}

/// Tests to mark running and the `dotnet test --filter` values that run them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPlan {
    /// Empty: run the whole project without `--filter`. Otherwise one `dotnet test` per entry.
    pub filters: Vec<String>,
    /// The selection plus the tests the filters cannot leave out (`BuiltFilter::over_selected`).
    pub running: Vec<usize>,
}

/// One project's discovered tests, their tree and the state of every test. Indices are positions in
/// `tests`, the same indices `TestNode::test_indices` holds.
#[derive(Debug, Clone)]
pub struct ProjectTests {
    tests: Vec<ListedTest>,
    tree: Vec<TestNode>,
    states: Vec<TestState>,
    results: Vec<Option<TestResult>>,
    by_name: HashMap<String, Vec<usize>>,
    /// Oldest first, at most `HISTORY_LIMIT` each, by display name so that a new list keeps them.
    histories: HashMap<String, VecDeque<HistoryEntry>>,
}

impl ProjectTests {
    pub fn new(tests: Vec<ListedTest>) -> ProjectTests {
        let tree = build_test_tree(&tests);
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, test) in tests.iter().enumerate() {
            by_name
                .entry(test.display_name.clone())
                .or_default()
                .push(index);
        }
        ProjectTests {
            states: vec![TestState::NotRun; tests.len()],
            results: vec![None; tests.len()],
            tests,
            tree,
            by_name,
            histories: HashMap::new(),
        }
    }

    /// A new list for the same project (Refresh, or the list after a build). A test that is still
    /// listed keeps its state and result.
    pub fn replaced_by(&self, tests: Vec<ListedTest>) -> ProjectTests {
        let mut next = ProjectTests::new(tests);
        next.histories = self
            .histories
            .iter()
            .filter(|(name, _)| next.by_name.contains_key(*name))
            .map(|(name, history)| (name.clone(), history.clone()))
            .collect();
        for (index, test) in next.tests.iter().enumerate() {
            let Some(old_indices) = self.by_name.get(&test.display_name) else {
                continue;
            };
            if let Some(old) = old_indices.first().copied() {
                if let (Some(state), Some(slot)) =
                    (self.states.get(old), next.states.get_mut(index))
                {
                    *slot = *state;
                }
                if let (Some(result), Some(slot)) =
                    (self.results.get(old), next.results.get_mut(index))
                {
                    slot.clone_from(result);
                }
            }
        }
        next
    }

    pub fn tests(&self) -> &[ListedTest] {
        &self.tests
    }

    pub fn tree(&self) -> &[TestNode] {
        &self.tree
    }

    pub fn state(&self, index: usize) -> TestState {
        self.states.get(index).copied().unwrap_or(TestState::NotRun)
    }

    pub fn result(&self, index: usize) -> Option<&TestResult> {
        self.results.get(index)?.as_ref()
    }

    /// The finished runs of a test this session, oldest first.
    pub fn history(&self, index: usize) -> Vec<&HistoryEntry> {
        let Some(test) = self.tests.get(index) else {
            return Vec::new();
        };
        self.histories
            .get(&test.display_name)
            .map(|history| history.iter().collect())
            .unwrap_or_default()
    }

    pub fn summary(&self, indices: &[usize]) -> Summary {
        let mut summary = Summary::default();
        for index in indices {
            summary.total += 1;
            match self.state(*index) {
                TestState::Passed => summary.passed += 1,
                TestState::Failed => summary.failed += 1,
                TestState::Skipped => summary.skipped += 1,
                TestState::Running => summary.running += 1,
                TestState::NotRun => {}
            }
        }
        summary
    }

    pub fn all_indices(&self) -> Vec<usize> {
        (0..self.tests.len()).collect()
    }

    pub fn failed_indices(&self) -> Vec<usize> {
        (0..self.tests.len())
            .filter(|index| self.state(*index) == TestState::Failed)
            .collect()
    }

    pub fn find_node(&self, kind: NodeKind, qualified_name: &str) -> Option<&TestNode> {
        fn find<'a>(nodes: &'a [TestNode], kind: NodeKind, name: &str) -> Option<&'a TestNode> {
            nodes.iter().find_map(|node| {
                if node.kind == kind && node.qualified_name == name {
                    Some(node)
                } else {
                    find(&node.children, kind, name)
                }
            })
        }
        find(&self.tree, kind, qualified_name)
    }

    /// The filters for `selected` and the tests that will run. `None` when nothing is selected.
    pub fn plan(&self, selected: &[usize], max_filter_length: usize) -> Option<RunPlan> {
        let mut flags = vec![false; self.tests.len()];
        for index in selected {
            if let Some(flag) = flags.get_mut(*index) {
                *flag = true;
            }
        }
        let built = build_filter(&self.tests, &self.tree, &flags, max_filter_length)?;
        let mut running: Vec<usize> = selected
            .iter()
            .copied()
            .chain(built.over_selected.iter().copied())
            .filter(|index| *index < self.tests.len())
            .collect();
        running.sort_unstable();
        running.dedup();
        Some(RunPlan {
            filters: built.filters,
            running,
        })
    }

    pub fn start_run(&mut self, running: &[usize]) {
        for index in running {
            if let Some(state) = self.states.get_mut(*index) {
                *state = TestState::Running;
            }
            if let Some(result) = self.results.get_mut(*index) {
                *result = None;
            }
        }
    }

    /// A line the console logger printed while the run is going. A name the list does not have is
    /// ignored (the project was edited since it was listed).
    pub fn apply_progress(&mut self, line: &ProgressLine) {
        let state = line.state;
        for index in self.by_name.get(&line.test_name).into_iter().flatten() {
            if let Some(slot) = self.states.get_mut(*index) {
                *slot = state;
            }
        }
    }

    /// The TRX results, merged by name (`merge_results`). They replace whatever progress lines said.
    pub fn apply_results(&mut self, results: &HashMap<String, TestResult>) {
        for (name, result) in results {
            let state = match result.outcome {
                Outcome::Passed => TestState::Passed,
                Outcome::Failed => TestState::Failed,
                Outcome::Skipped | Outcome::Other(_) => TestState::Skipped,
            };
            for index in self.by_name.get(name).into_iter().flatten() {
                if let Some(slot) = self.states.get_mut(*index) {
                    *slot = state;
                }
                if let Some(slot) = self.results.get_mut(*index) {
                    *slot = Some(result.clone());
                }
            }
            if self.by_name.contains_key(name) {
                let history = self.histories.entry(name.clone()).or_default();
                if history.len() == HISTORY_LIMIT {
                    history.pop_front();
                }
                history.push_back(HistoryEntry {
                    state,
                    duration: result.duration,
                    started: result.started_clock().map(str::to_string),
                });
            }
        }
    }

    /// The run ended (or was cancelled, or crashed): a test still marked running never reported.
    pub fn finish_run(&mut self) {
        for state in &mut self.states {
            if *state == TestState::Running {
                *state = TestState::NotRun;
            }
        }
    }
}

/// What a row of the tree is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TestRowKey {
    /// The csproj path relative to the worktree.
    Project(String),
    Node {
        project: String,
        kind: NodeKind,
        qualified_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorerRow {
    pub depth: usize,
    pub key: TestRowKey,
    pub label: String,
    pub expandable: bool,
    pub expanded: bool,
    pub summary: Summary,
}

/// A project of the solution as the tree sees it. `tests` is `None` while it is loading, needs a
/// build, or failed: such a project is a row without children.
pub struct ProjectView<'a> {
    pub path: &'a str,
    pub name: &'a str,
    pub tests: Option<&'a ProjectTests>,
}

/// The rows to draw. With a non-empty `filter` a node is shown when its qualified name contains the
/// filter (case-insensitive) or a node below it does, and every shown node with such a node below
/// it is open whatever `expanded` says; a project is shown when its name matches too. With
/// `failed_only` a node is shown only when a test below it failed (and a project only when it has
/// such a node), and such nodes are open the same way.
pub fn visible_rows(
    projects: &[ProjectView<'_>],
    expanded: &HashSet<TestRowKey>,
    filter: &str,
    failed_only: bool,
) -> Vec<ExplorerRow> {
    let filter = filter.trim().to_lowercase();
    let is_filtering = !filter.is_empty() || failed_only;
    let mut rows = Vec::new();
    for project in projects {
        let name_matches =
            !is_filtering || (!failed_only && project.name.to_lowercase().contains(&filter));
        let any_match = project.tests.is_some_and(|tests| {
            !is_filtering
                || tests
                    .tree()
                    .iter()
                    .any(|node| matches(node, tests, &filter, failed_only))
        });
        if !name_matches && !any_match {
            continue;
        }
        let key = TestRowKey::Project(project.path.to_string());
        let summary = project
            .tests
            .map(|tests| tests.summary(&tests.all_indices()))
            .unwrap_or_default();
        let has_children = project.tests.is_some_and(|tests| !tests.tree().is_empty());
        let open = has_children
            && if !is_filtering {
                expanded.contains(&key)
            } else {
                any_match || expanded.contains(&key)
            };
        rows.push(ExplorerRow {
            depth: 0,
            key,
            label: project.name.to_string(),
            expandable: has_children,
            expanded: open,
            summary,
        });
        if let (true, Some(tests)) = (open, project.tests) {
            push_nodes(
                project.path,
                tests,
                tests.tree(),
                1,
                expanded,
                // A project that matched by its name only shows its whole tree once opened.
                if any_match { &filter } else { "" },
                failed_only && any_match,
                &mut rows,
            );
        }
    }
    rows
}

/// The name a row or a tab shows for a test: `Ns.C.M` is `M`, and the arguments of a theory row
/// stay whole (`Ns.C.M(a: 1, b: x.y)` is `M(a: 1, b: x.y)`). A name without a namespace is kept.
pub fn short_test_name(qualified_name: &str) -> String {
    let arguments_start = qualified_name
        .find(['(', '<'])
        .unwrap_or(qualified_name.len());
    let (head, arguments) = qualified_name.split_at(arguments_start);
    let name = head.rsplit('.').next().unwrap_or(head);
    format!("{name}{arguments}")
}

fn matches(node: &TestNode, tests: &ProjectTests, filter: &str, failed_only: bool) -> bool {
    let shown_itself = (filter.is_empty() || node.qualified_name.to_lowercase().contains(filter))
        && (!failed_only || tests.summary(&node.test_indices).failed > 0);
    shown_itself
        || node
            .children
            .iter()
            .any(|child| matches(child, tests, filter, failed_only))
}

fn push_nodes(
    project: &str,
    tests: &ProjectTests,
    nodes: &[TestNode],
    depth: usize,
    expanded: &HashSet<TestRowKey>,
    filter: &str,
    failed_only: bool,
    rows: &mut Vec<ExplorerRow>,
) {
    let is_filtering = !filter.is_empty() || failed_only;
    for node in nodes {
        if is_filtering && !matches(node, tests, filter, failed_only) {
            continue;
        }
        let key = TestRowKey::Node {
            project: project.to_string(),
            kind: node.kind,
            qualified_name: node.qualified_name.clone(),
        };
        let expandable = !node.children.is_empty();
        let open = expandable
            && if !is_filtering {
                expanded.contains(&key)
            } else {
                node.children
                    .iter()
                    .any(|child| matches(child, tests, filter, failed_only))
            };
        rows.push(ExplorerRow {
            depth,
            key,
            label: node.label.clone(),
            expandable,
            expanded: open,
            summary: tests.summary(&node.test_indices),
        });
        if open {
            push_nodes(
                project,
                tests,
                &node.children,
                depth + 1,
                expanded,
                filter,
                failed_only,
                rows,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::test_run::{merge_results, parse_progress_line};
    use crate::{parse_list_tests, parse_trx};

    // Real: `dotnet test <project> --list-tests --no-build` in zed-dotnet-target (1144 and 2942 tests).
    // Source: zed-dotnet-plan/design/fixtures/W4/list-tests.{UnitTest,IntegrationTest}.stdout.txt
    const UNIT_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
    const INTEGRATION_LIST: &str =
        include_str!("../fixtures/list-tests.IntegrationTest.stdout.txt");
    // SYNTHETIC project design/fixtures/W4/synthetic-explorer-project: its list, the console output and
    // the TRX of one run of everything but the test that hangs.
    const EXPLORER_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-explorer.stdout.txt");
    const EXPLORER_CONSOLE: &str = include_str!("../fixtures/run.synthetic.outcomes.lines.txt");
    const EXPLORER_TRX: &str = include_str!("../fixtures/run.synthetic.outcomes.trx");
    // Real: zed-dotnet-plan/fixtures/TestsDemo (xunit: pass, three failures, a skip, a theory with
    // one failing row): `dotnet test <csproj> --list-tests --no-build` and one run with the panel's
    // loggers. Source: zed-dotnet-plan/design/fixtures/R1 (SOURCES.txt has the commands).
    const DEMO_LIST: &str = include_str!("../fixtures/list-tests.TestsDemo.stdout.txt");
    const DEMO_TRX: &str = include_str!("../fixtures/run.TestsDemo.all-with-build.trx");
    // SYNTHETIC: design/fixtures/W0/synthetic-filter-project (a row that `--filter` cannot name).
    const FILTER_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-filter-project.stdout.txt");

    fn project(list: &str) -> ProjectTests {
        ProjectTests::new(parse_list_tests(list).unwrap())
    }

    fn index_of(tests: &ProjectTests, display_name: &str) -> usize {
        tests
            .tests()
            .iter()
            .position(|test| test.display_name == display_name)
            .unwrap()
    }

    fn views<'a>(tests: &'a ProjectTests, name: &'a str) -> Vec<ProjectView<'a>> {
        vec![ProjectView {
            path: "UnitTest/UnitTest.csproj",
            name,
            tests: Some(tests),
        }]
    }

    #[test]
    fn duration_labels() {
        for (duration, label) in [
            (Duration::ZERO, "< 1 ms"),
            (Duration::from_micros(999), "< 1 ms"),
            (Duration::from_millis(1), "1 ms"),
            (Duration::from_millis(12), "12 ms"),
            (Duration::from_millis(999), "999 ms"),
            (Duration::from_secs(1), "1.0 s"),
            (Duration::from_millis(2500), "2.5 s"),
            (Duration::from_millis(59_900), "59.9 s"),
            (Duration::from_secs(60), "1 m 0 s"),
            (Duration::from_secs(63), "1 m 3 s"),
        ] {
            assert_eq!(format_duration(duration), label, "{duration:?}");
        }
    }

    #[test]
    fn a_new_project_has_nothing_run_and_counts_every_test() {
        let tests = project(UNIT_LIST);
        assert_eq!(tests.tests().len(), 1144);
        let summary = tests.summary(&tests.all_indices());
        assert_eq!(
            summary,
            Summary {
                total: 1144,
                ..Summary::default()
            }
        );
        assert_eq!(summary.state(), TestState::NotRun);
        assert_eq!(summary.describe(), "1144 tests");
        assert_eq!(tests.failed_indices(), Vec::<usize>::new());
    }

    #[test]
    fn summary_state() {
        let summary = |passed, failed, skipped, running, total| Summary {
            total,
            passed,
            failed,
            skipped,
            running,
        };
        assert_eq!(summary(0, 0, 0, 0, 3).state(), TestState::NotRun);
        assert_eq!(summary(3, 0, 0, 0, 3).state(), TestState::Passed);
        assert_eq!(summary(2, 0, 1, 0, 3).state(), TestState::Passed);
        assert_eq!(summary(0, 0, 3, 0, 3).state(), TestState::Skipped);
        assert_eq!(summary(1, 0, 0, 0, 3).state(), TestState::NotRun);
        assert_eq!(summary(2, 1, 0, 0, 3).state(), TestState::Failed);
        assert_eq!(summary(2, 1, 0, 1, 4).state(), TestState::Running);
        assert_eq!(summary(0, 0, 0, 0, 0).state(), TestState::NotRun);
    }

    #[test]
    fn progress_lines_then_the_trx_set_state_and_details() {
        let mut tests = project(EXPLORER_LIST);
        let plan = tests.plan(&tests.all_indices(), 24_000).unwrap();
        assert_eq!(plan.filters, Vec::<String>::new());
        assert_eq!(plan.running.len(), 12);
        tests.start_run(&plan.running);
        assert_eq!(tests.summary(&tests.all_indices()).running, 12);

        for line in EXPLORER_CONSOLE.lines().filter_map(parse_progress_line) {
            tests.apply_progress(&line);
        }
        let hangs = index_of(&tests, "Synthetic.Explorer.SlowTests.Hangs");
        assert_eq!(tests.state(hangs), TestState::Running);
        let summary = tests.summary(&tests.all_indices());
        assert_eq!(
            (
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.running
            ),
            (7, 3, 1, 1)
        );
        let failing = index_of(
            &tests,
            "Synthetic.Explorer.OutcomeTests.FailsWithMessageAndStack",
        );
        assert_eq!(tests.state(failing), TestState::Failed);
        assert!(tests.result(failing).is_none());

        tests.apply_results(&merge_results(parse_trx(EXPLORER_TRX).unwrap()));
        let result = tests.result(failing).unwrap();
        assert!(
            result
                .message
                .as_deref()
                .unwrap()
                .starts_with("Assert.Equal() Failure")
        );
        assert!(
            result
                .stdout
                .as_deref()
                .unwrap()
                .contains("line one of captured output")
        );
        let skipped = index_of(&tests, "Synthetic.Explorer.OutcomeTests.IsSkipped");
        assert_eq!(tests.state(skipped), TestState::Skipped);
        assert_eq!(
            tests.result(skipped).unwrap().message.as_deref(),
            Some("skipped on purpose")
        );

        tests.finish_run();
        assert_eq!(tests.state(hangs), TestState::NotRun);
        assert_eq!(tests.summary(&tests.all_indices()).running, 0);
        assert_eq!(tests.failed_indices().len(), 3);
    }

    #[test]
    fn a_name_the_list_does_not_have_is_ignored() {
        let mut tests = project(EXPLORER_LIST);
        let before = tests.summary(&tests.all_indices());
        tests.apply_progress(&parse_progress_line("  Passed Not.In.The.List [1 ms]").unwrap());
        assert_eq!(tests.summary(&tests.all_indices()), before);
    }

    #[test]
    fn start_run_forgets_the_old_result_of_the_tests_it_runs() {
        let mut tests = project(EXPLORER_LIST);
        tests.apply_results(&merge_results(parse_trx(EXPLORER_TRX).unwrap()));
        let failing = index_of(
            &tests,
            "Synthetic.Explorer.OutcomeTests.FailsWithMessageAndStack",
        );
        let passes = index_of(&tests, "Synthetic.Explorer.OutcomeTests.Passes");
        tests.start_run(&[failing]);
        assert!(tests.result(failing).is_none());
        assert_eq!(tests.state(failing), TestState::Running);
        assert_eq!(tests.state(passes), TestState::Passed);
    }

    #[test]
    fn plan_for_a_class_is_its_class_filter_and_its_tests() {
        let tests = project(UNIT_LIST);
        let class = tests
            .find_node(
                NodeKind::Class,
                "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest",
            )
            .unwrap();
        let plan = tests.plan(&class.test_indices, 24_000).unwrap();
        assert_eq!(
            plan.filters,
            ["FullyQualifiedName~VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest."]
        );
        assert_eq!(plan.running.len(), 13);
        assert_eq!(plan.running, class.test_indices);
    }

    #[test]
    fn plan_for_everything_has_no_filter_and_for_nothing_no_plan() {
        let tests = project(UNIT_LIST);
        let everything = tests.plan(&tests.all_indices(), 24_000).unwrap();
        assert_eq!(everything.filters, Vec::<String>::new());
        assert_eq!(everything.running.len(), 1144);
        assert_eq!(tests.plan(&[], 24_000), None);
    }

    #[test]
    fn plan_for_failed_tests_of_a_project_is_their_methods() {
        let mut tests = project(UNIT_LIST);
        let selected: Vec<usize> = (0..3).collect();
        tests.start_run(&selected);
        for index in &selected {
            let name = tests.tests()[*index].display_name.clone();
            tests.apply_progress(&parse_progress_line(&format!("  Failed {name} [1 ms]")).unwrap());
        }
        let failed = tests.failed_indices();
        assert_eq!(failed, selected);
        let plan = tests.plan(&failed, 24_000).unwrap();
        assert_eq!(plan.running, selected);
        assert!(!plan.filters.is_empty());
    }

    #[test]
    fn plan_marks_the_tests_a_filter_cannot_leave_out() {
        let tests = project(FILTER_LIST);
        let quote_row = tests
            .tests()
            .iter()
            .position(|test| test.display_name.contains("x\\\"y"))
            .unwrap();
        let plan = tests.plan(&[quote_row], 24_000).unwrap();
        assert!(plan.running.contains(&quote_row));
        assert!(
            plan.running.len() > 1,
            "the whole method runs: {:?}",
            plan.running.len()
        );
    }

    #[test]
    fn replaced_by_keeps_state_and_result_of_tests_still_listed() {
        let mut tests = project(EXPLORER_LIST);
        tests.apply_results(&merge_results(parse_trx(EXPLORER_TRX).unwrap()));
        let shorter: String = EXPLORER_LIST
            .lines()
            .filter(|line| !line.contains("FastAfter") && !line.contains("Hangs"))
            .collect::<Vec<_>>()
            .join("\n");
        let next = tests.replaced_by(parse_list_tests(&shorter).unwrap());
        assert_eq!(next.tests().len(), 10);
        let failing = index_of(
            &next,
            "Synthetic.Explorer.OutcomeTests.FailsWithMessageAndStack",
        );
        assert_eq!(next.state(failing), TestState::Failed);
        assert!(next.result(failing).is_some());
    }

    #[test]
    fn rows_of_a_collapsed_and_an_expanded_project() {
        let tests = project(UNIT_LIST);
        let collapsed = visible_rows(
            &views(&tests, "VendorSmart.Core.Api.UnitTest"),
            &HashSet::new(),
            "",
            false,
        );
        assert_eq!(collapsed.len(), 1);
        assert!(collapsed[0].expandable && !collapsed[0].expanded);
        assert_eq!(collapsed[0].summary.total, 1144);

        let project_key = TestRowKey::Project("UnitTest/UnitTest.csproj".to_string());
        let expanded_project = HashSet::from([project_key.clone()]);
        let rows = visible_rows(&views(&tests, "UnitTest"), &expanded_project, "", false);
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].label, "VendorSmart.Core.Api.UnitTest");
        assert!(
            rows.len() == 2 || rows[2].depth == 2,
            "only the project is open"
        );

        let root = rows[1].key.clone();
        let both = HashSet::from([project_key, root]);
        let rows = visible_rows(&views(&tests, "UnitTest"), &both, "", false);
        assert!(rows.len() > 2);
        assert!(rows.iter().skip(2).all(|row| row.depth >= 2));
    }

    #[test]
    fn filter_shows_matches_with_their_ancestors_opened_and_ignores_case() {
        let tests = project(UNIT_LIST);
        let rows = visible_rows(
            &views(&tests, "UnitTest"),
            &HashSet::new(),
            "phoneNUMBERutilstest",
            false,
        );
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels[0], "UnitTest");
        assert!(labels.contains(&"PhoneNumberUtilsTest"));
        assert!(labels.contains(&"ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"));
        assert!(rows.iter().all(|row| row.label == "UnitTest"
            || row.label == "VendorSmart.Core.Api.UnitTest"
            || row.label == "Utils"
            || row.expandable
            || row.summary.total >= 1));
        let class = rows
            .iter()
            .find(|row| row.label == "PhoneNumberUtilsTest")
            .unwrap();
        assert!(class.expanded);
        assert_eq!(class.summary.total, 13);
        assert!(rows.len() < 40, "{}", rows.len());
    }

    #[test]
    fn filter_matching_nothing_shows_no_project() {
        let tests = project(UNIT_LIST);
        assert_eq!(
            visible_rows(
                &views(&tests, "UnitTest"),
                &HashSet::new(),
                "zzz-nothing",
                false
            ),
            Vec::new()
        );
    }

    #[test]
    fn a_project_whose_name_matches_is_shown_alone() {
        let tests = project(UNIT_LIST);
        let rows = visible_rows(
            &views(&tests, "Zzproj.Name"),
            &HashSet::new(),
            "zzproj",
            false,
        );
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].expanded);
    }

    #[test]
    fn a_project_that_matched_by_its_name_opens_with_its_chevron() {
        let tests = project(UNIT_LIST);
        let key = TestRowKey::Project("UnitTest/UnitTest.csproj".into());
        let alone = visible_rows(
            &views(&tests, "Zzproj.Name"),
            &HashSet::new(),
            "zzproj",
            false,
        );
        assert_eq!(alone.len(), 1);
        assert!(alone[0].expandable && !alone[0].expanded);
        let opened = visible_rows(
            &views(&tests, "Zzproj.Name"),
            &HashSet::from([key]),
            "zzproj",
            false,
        );
        assert!(opened[0].expanded);
        assert!(opened.len() > 1, "the namespaces of the project show");
        assert_eq!(opened[1].depth, 1);
    }

    #[test]
    fn a_project_without_tests_is_a_row_without_children() {
        let projects = [ProjectView {
            path: "A/A.csproj",
            name: "A",
            tests: None,
        }];
        let rows = visible_rows(
            &projects,
            &HashSet::from([TestRowKey::Project("A/A.csproj".into())]),
            "",
            false,
        );
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].expandable && !rows[0].expanded);
        assert_eq!(rows[0].summary, Summary::default());
        assert_eq!(
            visible_rows(&projects, &HashSet::new(), "x", false),
            Vec::new()
        );
    }

    #[test]
    fn every_row_key_of_a_fully_open_integration_project_resolves_to_its_node() {
        let tests = project(INTEGRATION_LIST);
        assert_eq!(tests.tests().len(), 2942);
        let rows = visible_rows(
            &views(&tests, "IntegrationTest"),
            &HashSet::new(),
            "e",
            false,
        );
        assert!(rows.len() > 2942, "{}", rows.len());
        for row in &rows {
            if let TestRowKey::Node {
                kind,
                qualified_name,
                ..
            } = &row.key
            {
                let node = tests.find_node(*kind, qualified_name).unwrap();
                assert_eq!(tests.summary(&node.test_indices).total, row.summary.total);
            }
        }
    }

    fn demo_after_a_run() -> ProjectTests {
        let mut tests = project(DEMO_LIST);
        tests.apply_results(&merge_results(parse_trx(DEMO_TRX).unwrap()));
        tests
    }

    fn demo_views(tests: &ProjectTests) -> Vec<ProjectView<'_>> {
        vec![ProjectView {
            path: "Demo.Tests/Demo.Tests.csproj",
            name: "Demo.Tests",
            tests: Some(tests),
        }]
    }

    #[test]
    fn summary_segments_and_description() {
        let summary = |passed, failed, skipped, running, total| Summary {
            total,
            passed,
            failed,
            skipped,
            running,
        };
        assert_eq!(
            summary(3, 3, 1, 0, 7).segments(),
            [
                (TestState::Passed, 3),
                (TestState::Failed, 3),
                (TestState::Skipped, 1)
            ]
        );
        assert_eq!(
            summary(3, 3, 1, 0, 7).describe(),
            "3 passed, 3 failed, 1 skipped, 7 total"
        );
        assert_eq!(summary(0, 0, 0, 0, 7).segments(), []);
        assert_eq!(summary(0, 0, 0, 0, 7).describe(), "7 tests");
        assert_eq!(summary(0, 0, 0, 0, 1).describe(), "1 test");
        assert_eq!(summary(0, 0, 0, 2, 2).describe(), "2 running, 2 total");
        let tests = demo_after_a_run();
        assert_eq!(
            tests.summary(&tests.all_indices()).describe(),
            "3 passed, 3 failed, 1 skipped, 7 total"
        );
    }

    #[test]
    fn history_keeps_the_last_ten_runs_oldest_first_and_survives_a_new_list() {
        let mut tests = project(DEMO_LIST);
        let slow = index_of(&tests, "Demo.Tests.SampleTests.Slow_Test");
        assert!(tests.history(slow).is_empty());
        for run in 0..12u64 {
            let mut results = parse_trx(DEMO_TRX).unwrap();
            for result in &mut results {
                result.duration = Duration::from_millis(run);
            }
            tests.apply_results(&merge_results(results));
        }
        let history = tests.history(slow);
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!(history[0].duration, Duration::from_millis(2));
        assert_eq!(history[9].duration, Duration::from_millis(11));
        assert_eq!(history[9].state, TestState::Passed);
        assert_eq!(history[9].started.as_deref(), Some("10:41:31"));
        let failing = index_of(&tests, "Demo.Tests.SampleTests.Fails_WithExpectedActual");
        assert_eq!(tests.history(failing)[0].state, TestState::Failed);

        let relisted = tests.replaced_by(parse_list_tests(DEMO_LIST).unwrap());
        assert_eq!(relisted.history(slow).len(), HISTORY_LIMIT);
        let only_one = relisted.replaced_by(
            parse_list_tests("Test run for x\nThe following Tests are available:\n    Demo.Tests.SampleTests.Slow_Test\n")
                .unwrap(),
        );
        assert_eq!(only_one.history(0).len(), HISTORY_LIMIT);
        assert_eq!(tests.history(usize::MAX), Vec::<&HistoryEntry>::new());
    }

    #[test]
    fn a_result_for_a_test_the_list_does_not_have_leaves_no_history() {
        let mut tests = project(EXPLORER_LIST);
        tests.apply_results(&merge_results(parse_trx(DEMO_TRX).unwrap()));
        assert!(
            tests
                .all_indices()
                .iter()
                .all(|index| tests.history(*index).is_empty())
        );
    }

    #[test]
    fn failed_only_shows_the_failed_tests_with_their_ancestors_open() {
        let tests = demo_after_a_run();
        let rows = visible_rows(&demo_views(&tests), &HashSet::new(), "", true);
        let labels: Vec<String> = rows
            .iter()
            .map(|row| format!("{}{}", "  ".repeat(row.depth), row.label))
            .collect();
        assert_eq!(
            labels,
            [
                "Demo.Tests",
                "  Demo.Tests",
                "    SampleTests",
                "      Fails_WithExpectedActual",
                "      Theory_OneFails",
                "        (a: 2, b: 3)",
                "      Throws_FromNestedCall",
            ]
        );
        assert!(rows.iter().all(|row| row.summary.failed > 0));
    }

    #[test]
    fn failed_only_combines_with_the_text_filter_and_shows_nothing_without_failures() {
        let tests = demo_after_a_run();
        let rows = visible_rows(&demo_views(&tests), &HashSet::new(), "theory", true);
        assert_eq!(
            rows.last().map(|row| row.label.as_str()),
            Some("(a: 2, b: 3)")
        );
        assert_eq!(rows.len(), 5);
        assert_eq!(
            visible_rows(&demo_views(&tests), &HashSet::new(), "passes", true),
            Vec::new(),
            "a passing test matches the text but did not fail"
        );
        let untouched = project(DEMO_LIST);
        assert_eq!(
            visible_rows(&demo_views(&untouched), &HashSet::new(), "", true),
            Vec::new()
        );
        let all = visible_rows(&demo_views(&tests), &HashSet::new(), "", false);
        assert_eq!(
            all.len(),
            1,
            "without the toggle the collapsed project is one row"
        );
    }

    #[test]
    fn short_test_name_keeps_the_arguments_whole() {
        for (qualified, short) in [
            (
                "Demo.Tests.SampleTests.Fails_WithExpectedActual",
                "Fails_WithExpectedActual",
            ),
            ("Ns.C.M", "M"),
            ("Ns.C.M(a: 1, b: x.y)", "M(a: 1, b: x.y)"),
            ("Equal_Ints", "Equal_Ints"),
            ("Ns.C.M<System.Int32>(v: 1)", "M<System.Int32>(v: 1)"),
            ("M<Int32>(v: 1)", "M<Int32>(v: 1)"),
            ("", ""),
        ] {
            assert_eq!(short_test_name(qualified), short, "{qualified}");
        }
    }

    #[test]
    fn failed_only_with_a_project_that_matches_by_name_shows_nothing_without_failures() {
        let untouched = project(DEMO_LIST);
        // The project name matches the text filter, but nothing failed.
        assert_eq!(
            visible_rows(&demo_views(&untouched), &HashSet::new(), "demo", true),
            Vec::new()
        );
        let tests = demo_after_a_run();
        let rows = visible_rows(&demo_views(&tests), &HashSet::new(), "demo", true);
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| row.summary.failed > 0));
    }
}
