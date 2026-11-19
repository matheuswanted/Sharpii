use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::{Mutex, atomic::AtomicUsize},
};

use anyhow::{anyhow, bail};
use dotnet::Summary;
use fs::FakeFs;
use futures::channel::oneshot;
use gpui::{TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use serde_json::json;
use settings::SettingsStore;
use task::DebugScenario;
use util::path;
use workspace::{AppState, MultiWorkspace};

use super::*;
use crate::{
    solution_view::{SolutionChoice, SolutionView},
    test_runner::{ProcessLauncher, RunningProcess},
    test_support::{AdapterStandIn, RecordingDebuggerProvider, select_dotnet_adapter},
};

// Real: zed-dotnet-target/VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs
const PHONE_SOURCE: &str = include_str!("../../dotnet/fixtures/source.PhoneNumberUtilsTest.cs");

// Real: `dotnet test VendorSmart.Core.Api.UnitTest --list-tests --no-build` and the console
// output of `... --filter FullyQualifiedName~...PhoneNumberUtilsTest.` with its TRX, in
// zed-dotnet-target. Source: zed-dotnet-plan/design/fixtures/W4 (SOURCES.txt has the commands).
const UNIT_LIST: &str = include_str!("../../dotnet/fixtures/list-tests.UnitTest.stdout.txt");
const PHONE_CONSOLE: &str =
    include_str!("../../dotnet/fixtures/run.UnitTest.phone.console-normal.stdout.txt");
const PHONE_TRX: &str = include_str!("../../dotnet/fixtures/run.UnitTest.phone.trx");
// SYNTHETIC project design/fixtures/W4/synthetic-explorer-project: its list, one run (passes,
// failures with stack traces and output, a skip) and the TRX of that run.
const EXPLORER_LIST: &str =
    include_str!("../../dotnet/fixtures/list-tests.synthetic-explorer.stdout.txt");
const OUTCOMES_CONSOLE: &str =
    include_str!("../../dotnet/fixtures/run.synthetic.outcomes.lines.txt");
const OUTCOMES_TRX: &str = include_str!("../../dotnet/fixtures/run.synthetic.outcomes.trx");
// SYNTHETIC projects design/fixtures/W4/synthetic-{restored-unbuilt,broken-build,host-crash}-project.
const UNBUILT_STDOUT: &str =
    include_str!("../../dotnet/fixtures/list-tests.synthetic-restored-unbuilt.stdout.txt");
const UNBUILT_STDERR: &str =
    include_str!("../../dotnet/fixtures/list-tests.synthetic-restored-unbuilt.stderr.txt");
const UNBUILT_WITH_BUILD: &str = include_str!(
    "../../dotnet/fixtures/list-tests.synthetic-restored-unbuilt.with-build.stdout.txt"
);
const BROKEN_LIST_WITH_BUILD: &str =
    include_str!("../../dotnet/fixtures/list-tests.synthetic-broken-build.with-build.stdout.txt");
const BROKEN_BUILD_RUN: &str =
    include_str!("../../dotnet/fixtures/run.synthetic-broken-build.lines.txt");
const HOST_CRASH_RUN: &str =
    include_str!("../../dotnet/fixtures/run.synthetic-host-crash.lines.txt");
const HOST_CRASH_TRX: &str = include_str!("../../dotnet/fixtures/run.synthetic-host-crash.trx");

// SYNTHETIC: a solution of one test project and one library; the csproj files name the test
// framework packages the way `ProjectFile` recognizes a test project.
const SOLUTION: &str = r#"<Solution>
  <Project Path="src/Lib/Lib.csproj" />
  <Project Path="tests/Tests/Tests.csproj" />
</Solution>"#;
const SOLUTION_WITH_SECOND_TEST_PROJECT: &str = r#"<Solution>
  <Project Path="src/Lib/Lib.csproj" />
  <Project Path="tests/Tests/Tests.csproj" />
  <Project Path="tests/Second/Second.csproj" />
</Solution>"#;
const SOLUTION_WITH_THREE_TEST_PROJECTS: &str = r#"<Solution>
  <Project Path="src/Lib/Lib.csproj" />
  <Project Path="tests/Tests/Tests.csproj" />
  <Project Path="tests/Second/Second.csproj" />
  <Project Path="tests/Third/Third.csproj" />
</Solution>"#;
const LIBRARY_ONLY_SOLUTION: &str = r#"<Solution>
  <Project Path="src/Lib/Lib.csproj" />
</Solution>"#;
const SECOND_SOLUTION: &str = r#"<Solution>
  <Project Path="tests/Second/Second.csproj" />
</Solution>"#;
const TEST_PROJECT: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.3" /></ItemGroup>
</Project>"#;
const LIBRARY: &str = r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#;
// SYNTHETIC: the file the stack traces of `run.synthetic.outcomes.trx` point at (line 16).
const EXPLORER_SOURCE: &str = "using Xunit;\n\nnamespace Synthetic.Explorer;\n\npublic class OutcomeTests\n{\n    [Fact]\n    public void Passes() { }\n\n    [Fact]\n    public void FailsWithMessageAndStack()\n    {\n        // line 12\n        // line 13\n        // line 14\n        Assert.Equal(1, 2);\n    }\n}\n";
const EXPLORER_SOURCE_PATH: &str = path!(
    "/Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W4/synthetic-explorer-project/ExplorerTests.cs"
);

const PHONE_CLASS: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest";
const TEST_PROJECT_PATH: &str = "tests/Tests/Tests.csproj";
const SECOND_PROJECT_PATH: &str = "tests/Second/Second.csproj";
const EXPLORER_METHOD: &str = "Synthetic.Explorer.OutcomeTests.FailsWithMessageAndStack";

/// What one fake `dotnet` prints, writes (TRX files into the results directory the arguments
/// name), how it exits, and whether it keeps running until it is killed or released.
struct Script {
    lines: Vec<String>,
    trx_files: Vec<(String, String)>,
    exit_code: Option<i32>,
    hold_open: bool,
    release: Option<oneshot::Receiver<()>>,
    fail_to_start: bool,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            lines: Vec::new(),
            trx_files: Vec::new(),
            exit_code: Some(0),
            hold_open: false,
            release: None,
            fail_to_start: false,
        }
    }
}

impl Script {
    fn printing(text: &str) -> Script {
        Script {
            lines: text.lines().map(str::to_string).collect(),
            ..Script::default()
        }
    }

    fn with_trx(mut self, text: &str) -> Script {
        self.trx_files
            .push(("zed_net11.0_1.trx".to_string(), text.to_string()));
        self
    }

    fn exiting_with(mut self, code: i32) -> Script {
        self.exit_code = Some(code);
        self
    }

    fn until_killed(mut self) -> Script {
        self.hold_open = true;
        self
    }

    fn until_released(mut self) -> (Script, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        self.release = Some(receiver);
        (self, sender)
    }
}

struct FakeLauncher {
    fs: Arc<FakeFs>,
    scripts: Mutex<VecDeque<Script>>,
    launched: Mutex<Vec<DotnetInvocation>>,
    kills: Arc<AtomicUsize>,
}

impl FakeLauncher {
    fn push(&self, script: Script) {
        self.scripts.lock().unwrap().push_back(script);
    }
}

impl ProcessLauncher for FakeLauncher {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        let results_directory = results_directory_of(&invocation.arguments);
        self.launched
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(invocation);
        let Script {
            lines,
            trx_files,
            exit_code,
            hold_open,
            release,
            fail_to_start,
        } = self
            .scripts
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .pop_front()
            .context("no script for this launch")?;
        if fail_to_start {
            bail!("could not start dotnet: No such file or directory");
        }
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, mut kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        let fs = self.fs.clone();
        let kills = self.kills.clone();
        cx.background_spawn(async move {
            if let Some(directory) = results_directory {
                for (name, text) in trx_files {
                    fs.insert_file(directory.join(name), text.into_bytes())
                        .await;
                }
            }
            for line in lines {
                events_sender.unbounded_send(ProcessEvent::Line(line)).ok();
            }
            let mut exit_code = exit_code;
            if hold_open || release.is_some() {
                let released = async {
                    match release {
                        Some(release) => {
                            release.await.ok();
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                let killed = async { kill_receiver.next().await.is_some() };
                if let futures::future::Either::Right((true, _)) =
                    futures::future::select(Box::pin(released), Box::pin(killed)).await
                {
                    kills.fetch_add(1, Ordering::SeqCst);
                    exit_code = None;
                }
            }
            events_sender
                .unbounded_send(ProcessEvent::Exited(exit_code))
                .ok();
        })
        .detach();
        Ok(RunningProcess::new(events, kill_sender))
    }
}

fn results_directory_of(arguments: &[String]) -> Option<PathBuf> {
    arguments
        .iter()
        .position(|argument| argument == "--results-directory")
        .and_then(|index| arguments.get(index + 1))
        .map(PathBuf::from)
}

struct Setup {
    scripts: Vec<Script>,
    tree: serde_json::Value,
    roots: Vec<&'static str>,
    with_launcher: bool,
}

impl Setup {
    fn new(scripts: Vec<Script>) -> Setup {
        Setup {
            scripts,
            tree: json!({
                "App.slnx": SOLUTION,
                "src": { "Lib": { "Lib.csproj": LIBRARY } },
                "tests": { "Tests": {
                    "Tests.csproj": TEST_PROJECT,
                    "Utils": { "PhoneNumberUtilsTest.cs": PHONE_SOURCE },
                } },
            }),
            roots: vec![path!("/root")],
            with_launcher: true,
        }
    }

    fn tree(mut self, tree: serde_json::Value) -> Setup {
        self.tree = tree;
        self
    }
}

struct Harness {
    panel: Entity<TestPanel>,
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
    launcher: Arc<FakeLauncher>,
    scenarios: Rc<RefCell<Vec<DebugScenario>>>,
    worktree_ids: Rc<RefCell<Vec<Option<WorktreeId>>>>,
}

impl Harness {
    fn launched(&self) -> Vec<DotnetInvocation> {
        self.launcher.launched.lock().unwrap().clone()
    }

    fn launch_count(&self) -> usize {
        self.launcher.launched.lock().unwrap().len()
    }

    fn kills(&self) -> usize {
        self.launcher.kills.load(Ordering::SeqCst)
    }

    fn last_error(&self, cx: &VisualTestContext) -> Option<String> {
        self.panel
            .read_with(cx, |panel, _| panel.last_error.clone())
    }

    fn summary(&self, cx: &VisualTestContext) -> Summary {
        self.summary_of(TEST_PROJECT_PATH, cx)
    }

    fn summary_of(&self, project: &str, cx: &VisualTestContext) -> Summary {
        self.panel.read_with(cx, |panel, _| {
            match panel.discovery_of(project).map(|entry| &entry.discovery) {
                Some(Discovery::Ready(tests)) => tests.summary(&tests.all_indices()),
                _ => Summary::default(),
            }
        })
    }

    fn discovery_state(&self, project: &str, cx: &VisualTestContext) -> &'static str {
        self.panel.read_with(cx, |panel, _| {
            match panel.discovery_of(project).map(|entry| &entry.discovery) {
                None => "missing",
                Some(Discovery::Loading) => "loading",
                Some(Discovery::Ready(_)) => "ready",
                Some(Discovery::NeedsBuild) => "needs build",
                Some(Discovery::Failed(_)) => "failed",
            }
        })
    }

    fn state_of(&self, project: &str, name: &str, cx: &VisualTestContext) -> TestState {
        self.panel.read_with(cx, |panel, _| {
            match panel.discovery_of(project).map(|entry| &entry.discovery) {
                Some(Discovery::Ready(tests)) => tests
                    .tests()
                    .iter()
                    .position(|test| test.display_name == name)
                    .map_or(TestState::NotRun, |index| tests.state(index)),
                _ => TestState::NotRun,
            }
        })
    }

    fn run_all(&self, cx: &mut VisualTestContext) {
        self.panel
            .update_in(cx, |panel, window, cx| panel.run_all(&RunAll, window, cx));
        cx.run_until_parked();
    }

    fn run_selection(&self, key: &TestRowKey, debug: bool, cx: &mut VisualTestContext) {
        self.panel.update_in(cx, |panel, window, cx| {
            let selection = panel.selection_of(key);
            panel.start_run(selection, debug, window, cx);
        });
        cx.run_until_parked();
    }

    fn stop(&self, cx: &mut VisualTestContext) {
        self.panel
            .update_in(cx, |panel, window, cx| panel.stop(&Stop, window, cx));
        cx.run_until_parked();
    }

    fn open_panel(&self, cx: &mut VisualTestContext) {
        self.workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx)
        });
        cx.run_until_parked();
    }

    fn is_running(&self, cx: &VisualTestContext) -> bool {
        self.panel.read_with(cx, |panel, _| panel.is_running())
    }

    fn labels(&self, cx: &mut VisualTestContext) -> Vec<String> {
        self.panel.update_in(cx, |panel, _, cx| {
            panel
                .visible_rows(cx)
                .into_iter()
                .map(|row| format!("{}{}", "  ".repeat(row.depth), row.label))
                .collect()
        })
    }
}

fn phone_class() -> TestRowKey {
    TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Class,
        qualified_name: PHONE_CLASS.to_string(),
    }
}

fn explorer_method() -> TestRowKey {
    TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: EXPLORER_METHOD.to_string(),
    }
}

fn is_listing(invocation: &DotnetInvocation) -> bool {
    invocation.arguments.contains(&"--list-tests".to_string())
}

fn is_run(invocation: &DotnetInvocation) -> bool {
    !is_listing(invocation)
}

async fn setup(cx: &mut TestAppContext, scripts: Vec<Script>) -> (Harness, &mut VisualTestContext) {
    setup_with(cx, Setup::new(scripts)).await
}

/// The panel is built the way production builds it (`TestPanel::new` and `add_panel`) over a
/// `FakeFs` tree and a scripted launcher; it is not opened.
async fn setup_with(cx: &mut TestAppContext, setup: Setup) -> (Harness, &mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), setup.tree).await;
    fs.insert_tree(path!("/other"), json!({ "notes.txt": "not a .NET folder" }))
        .await;
    let launcher = Arc::new(FakeLauncher {
        fs: fs.clone(),
        scripts: Mutex::new(setup.scripts.into()),
        launched: Mutex::default(),
        kills: Arc::default(),
    });
    if setup.with_launcher {
        cx.update(|cx| cx.set_global(TestLauncher(launcher.clone())));
    }
    let roots: Vec<&std::path::Path> = setup.roots.iter().map(std::path::Path::new).collect();
    let project = Project::test(fs.clone(), roots, cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let debugger = RecordingDebuggerProvider::default();
    let scenarios = debugger.scenarios.clone();
    let worktree_ids = debugger.worktree_ids.clone();
    workspace.update(cx, |workspace, _| workspace.set_debugger_provider(debugger));
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = TestPanel::new(workspace, window, cx);
        workspace.add_panel(panel.clone(), window, cx);
        panel
    });
    cx.run_until_parked();
    (
        Harness {
            panel,
            workspace,
            fs,
            launcher,
            scenarios,
            worktree_ids,
        },
        cx,
    )
}

/// `setup`, then the first open of the panel, which lists the project.
async fn setup_open(
    cx: &mut TestAppContext,
    scripts: Vec<Script>,
) -> (Harness, &mut VisualTestContext) {
    let (harness, cx) = setup(cx, scripts).await;
    harness.open_panel(cx);
    (harness, cx)
}

fn progress_lines(text: &str, count: usize) -> Vec<String> {
    text.lines()
        .filter(|line| parse_progress_line(line).is_some())
        .take(count)
        .map(str::to_string)
        .collect()
}

fn cursor_of_active_editor(
    harness: &Harness,
    cx: &mut VisualTestContext,
) -> Option<(PathBuf, u32, u32)> {
    harness.workspace.update_in(cx, |workspace, _, cx| {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let path = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()?
            .read(cx)
            .file()?
            .as_local()?
            .abs_path(cx);
        let point = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor.selections.newest::<text::Point>(&snapshot).head()
        });
        Some((path, point.row, point.column))
    })
}

#[gpui::test]
async fn nothing_is_launched_before_the_panel_is_opened_and_one_listing_follows(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::printing(UNIT_LIST)]).await;
    assert_eq!(harness.labels(cx), ["Tests"]);
    let has_icon = harness.panel.update_in(cx, |panel, window, cx| {
        assert!(panel.has_test_projects());
        panel.icon(window, cx).is_some()
    });
    assert!(has_icon, "the status bar button exists");
    assert_eq!(harness.launch_count(), 0);

    harness.open_panel(cx);
    let launched = harness.launched();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0].arguments,
        test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), false)
    );
    assert_eq!(
        launched[0].directory,
        PathBuf::from(path!("/root/tests/Tests"))
    );
    assert_eq!(
        harness.labels(cx),
        ["Tests", "  VendorSmart.Core.Api.UnitTest"]
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        let rows = panel.visible_rows(cx);
        assert_eq!(rows[0].summary.total, 1144);
        assert!(rows[0].expanded, "a project opens when its list arrives");
        panel.set_active(true, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        harness.launch_count(),
        1,
        "a second activation lists nothing"
    );
}

#[gpui::test]
async fn a_project_that_appears_later_is_listed_only_after_the_panel_was_opened(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNIT_LIST),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness
        .fs
        .insert_tree(
            path!("/root/tests/Second"),
            json!({ "Second.csproj": TEST_PROJECT }),
        )
        .await;
    harness
        .fs
        .insert_file(
            path!("/root/App.slnx"),
            SOLUTION_WITH_SECOND_TEST_PROJECT.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert_eq!(harness.launch_count(), 0);
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "loading");

    harness.open_panel(cx);
    let listed: Vec<Vec<String>> = harness
        .launched()
        .into_iter()
        .map(|invocation| invocation.arguments)
        .collect();
    assert_eq!(
        listed,
        [
            test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), false),
            test_list_arguments(path!("/root/tests/Second/Second.csproj"), false),
        ]
    );
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");

    harness
        .fs
        .insert_tree(
            path!("/root/tests/Third"),
            json!({ "Third.csproj": TEST_PROJECT }),
        )
        .await;
    harness
        .fs
        .insert_file(
            path!("/root/App.slnx"),
            SOLUTION_WITH_THREE_TEST_PROJECTS.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert_eq!(harness.launch_count(), 3, "the new project is listed");
    assert_eq!(
        harness.discovery_state("tests/Third/Third.csproj", cx),
        "ready"
    );
}

#[gpui::test]
async fn a_new_test_project_in_the_solution_file_is_listed(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![Script::printing(UNIT_LIST), Script::printing(UNIT_LIST)],
    )
    .await;
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "missing");
    harness
        .fs
        .insert_tree(
            path!("/root/tests/Second"),
            json!({ "Second.csproj": TEST_PROJECT }),
        )
        .await;
    harness
        .fs
        .insert_file(
            path!("/root/App.slnx"),
            SOLUTION_WITH_SECOND_TEST_PROJECT.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.launch_count(), 2);
}

#[gpui::test]
async fn running_a_class_marks_running_then_applies_progress_and_the_trx(cx: &mut TestAppContext) {
    let run = Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX);
    // The run is followed by a new listing of the project (a build may have changed it).
    let relisting = Script::printing(UNIT_LIST);
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run, relisting]).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        let selection = panel.selection_of(&phone_class());
        panel.start_run(selection, false, window, cx);
        assert!(panel.is_running());
    });
    cx.run_until_parked();
    let launched = harness.launched();
    assert_eq!(launched.len(), 3);
    assert_eq!(
        launched[2].arguments,
        test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), false)
    );
    let arguments = &launched[1].arguments;
    assert!(arguments.contains(&format!("FullyQualifiedName~{PHONE_CLASS}.")));
    assert!(
        !arguments.contains(&"--no-build".to_string()),
        "the first step builds"
    );
    assert!(!launched[1].environment.contains_key("VSTEST_HOST_DEBUG"));
    assert!(!harness.is_running(cx));
    let summary = harness.summary(cx);
    assert_eq!(
        (summary.passed, summary.running, summary.total),
        (13, 0, 1144)
    );
    assert_eq!(harness.last_error(cx), None);
}

#[gpui::test]
async fn a_run_shows_how_many_of_its_tests_have_finished(cx: &mut TestAppContext) {
    let run = Script {
        lines: progress_lines(PHONE_CONSOLE, 3),
        ..Script::default()
    }
    .until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    let progress = harness.panel.read_with(cx, |panel, _| panel.run_progress());
    assert_eq!(progress, Some((3, 13)));
    harness.stop(cx);
}

#[gpui::test]
async fn a_run_is_refused_while_another_is_going_and_stop_kills_it(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.run_all(cx);
    assert!(harness.is_running(cx));
    harness.run_all(cx);
    assert_eq!(
        harness.launch_count(),
        2,
        "the second click launched nothing"
    );
    harness.stop(cx);
    assert_eq!(harness.kills(), 1);
    assert!(!harness.is_running(cx));
    assert_eq!(
        harness.summary(cx).running,
        0,
        "unreported tests are not run"
    );
}

#[gpui::test]
async fn a_cancelled_run_shows_no_error(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.run_all(cx);
    harness.stop(cx);
    assert_eq!(harness.kills(), 1);
    assert_eq!(harness.last_error(cx), None);
}

#[gpui::test]
async fn a_cancelled_run_does_not_list_the_project_again_and_keeps_finished_results(
    cx: &mut TestAppContext,
) {
    let run = Script {
        lines: progress_lines(PHONE_CONSOLE, 3),
        ..Script::default()
    }
    .until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    harness.stop(cx);
    assert_eq!(harness.launch_count(), 2, "no new listing after a cancel");
    let summary = harness.summary(cx);
    assert_eq!((summary.passed, summary.running), (3, 0));
}

#[gpui::test]
async fn refresh_while_running_does_nothing(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.run_all(cx);
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.refresh(&Refresh, window, cx));
    cx.run_until_parked();
    assert_eq!(harness.launch_count(), 2);
    harness.stop(cx);
}

#[gpui::test]
async fn a_run_whose_build_fails_shows_the_build_error(cx: &mut TestAppContext) {
    let run = Script::printing(BROKEN_BUILD_RUN).exiting_with(1);
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    let error = harness.last_error(cx).expect("an error toast");
    assert!(error.starts_with("Build failed:"), "{error}");
    assert!(error.contains("error CS0029"), "{error}");
    assert!(!harness.is_running(cx));
    let summary = harness.summary(cx);
    assert_eq!((summary.running, summary.passed), (0, 0));
    assert_eq!(harness.launch_count(), 2, "the project is not listed again");
    harness.panel.read_with(cx, |panel, _| {
        let entry = panel.discovery_of(TEST_PROJECT_PATH).unwrap();
        assert!(
            entry
                .output
                .iter()
                .any(|line| line.contains("error CS0029"))
        );
    });
}

#[gpui::test]
async fn a_run_whose_test_host_crashes_shows_the_abort_reason(cx: &mut TestAppContext) {
    let run = Script::printing(HOST_CRASH_RUN)
        .with_trx(HOST_CRASH_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    let error = harness.last_error(cx).expect("an error toast");
    assert!(error.contains("The active test run was aborted"), "{error}");
    assert_eq!(harness.summary(cx).running, 0);
    let results_directory = results_directory_of(&harness.launched()[1].arguments).unwrap();
    assert!(
        !harness.fs.is_dir(&results_directory).await,
        "the TRX was read and the directory deleted"
    );
}

#[gpui::test]
async fn a_run_with_failing_tests_shows_no_error_toast(cx: &mut TestAppContext) {
    let run = Script::printing(OUTCOMES_CONSOLE)
        .with_trx(OUTCOMES_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    assert_eq!(harness.last_error(cx), None);
    let summary = harness.summary(cx);
    assert_eq!((summary.passed, summary.failed, summary.skipped), (7, 3, 1));
    assert_eq!(
        harness.state_of(TEST_PROJECT_PATH, EXPLORER_METHOD, cx),
        TestState::Failed
    );
}

#[gpui::test]
async fn run_failed_runs_only_the_failed_tests(cx: &mut TestAppContext) {
    let run = Script::printing(OUTCOMES_CONSOLE)
        .with_trx(OUTCOMES_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
            Script::default(),
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    assert_eq!(harness.launch_count(), 3);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.run_failed(&RunFailed, window, cx)
    });
    cx.run_until_parked();
    let launched = harness.launched();
    assert_eq!(launched.len(), 5);
    let arguments = &launched[3].arguments;
    let filter = arguments
        .iter()
        .position(|argument| argument == "--filter")
        .and_then(|index| arguments.get(index + 1))
        .expect("a filter");
    for failed in [
        "OutcomeTests.FailsWithMessageAndStack",
        "OutcomeTests.ThrowsFromHelper",
        "OutcomeTests.TheoryFailsOnSecondRow",
    ] {
        assert!(filter.contains(failed), "{filter}");
    }
    for other in ["Passes", "IsSkipped", "SlowTests", "ConsoleTests"] {
        assert!(!filter.contains(other), "{filter}");
    }
}

#[gpui::test]
async fn a_run_that_cannot_start_dotnet_shows_a_toast(cx: &mut TestAppContext) {
    let broken = Script {
        fail_to_start: true,
        ..Script::default()
    };
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), broken]).await;
    harness.run_all(cx);
    let error = harness.last_error(cx).expect("an error toast");
    assert!(error.contains("could not start dotnet"), "{error}");
    assert!(!harness.is_running(cx));
    assert_eq!(harness.summary(cx).running, 0);
}

#[gpui::test]
async fn the_first_filter_chunk_builds_and_the_others_do_not(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let (selected, chunks) = harness.panel.read_with(cx, |panel, _| {
        let Some(Discovery::Ready(tests)) = panel
            .discovery_of(TEST_PROJECT_PATH)
            .map(|entry| &entry.discovery)
        else {
            panic!("the project is ready");
        };
        let selected: Vec<usize> = tests.all_indices().into_iter().step_by(2).collect();
        let plan = tests.plan(&selected, MAX_FILTER_LENGTH).unwrap();
        (selected, plan.filters.len())
    });
    assert!(chunks >= 2, "a long selection needs several runs: {chunks}");
    for _ in 0..chunks {
        harness.launcher.push(Script::default());
    }
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(
            vec![(TEST_PROJECT_PATH.to_string(), selected)],
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let runs: Vec<DotnetInvocation> = harness.launched().into_iter().filter(is_run).collect();
    assert_eq!(runs.len(), chunks);
    let builds: Vec<bool> = runs
        .iter()
        .map(|run| !run.arguments.contains(&"--no-build".to_string()))
        .collect();
    assert!(builds[0], "the first chunk builds");
    assert!(builds[1..].iter().all(|build| !build), "{builds:?}");
}

#[gpui::test]
async fn debug_sets_the_host_debug_variable_and_attaches_once_per_process_id(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script {
        lines: vec![
            "Host debugging is enabled. Please attach debugger to testhost process to continue."
                .to_string(),
            "Process Id: 77965, Name: dotnet".to_string(),
            "Waiting for debugger attach...".to_string(),
            "Process Id: 77965, Name: dotnet".to_string(),
        ],
        ..Script::default()
    };
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), true, cx);
    let launched = harness.launched();
    assert_eq!(
        launched[1]
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
    let scenarios = harness.scenarios.borrow();
    assert_eq!(scenarios.len(), 1);
    assert_eq!(scenarios[0].adapter.as_ref(), "sharpdbg");
    assert_eq!(
        scenarios[0].config,
        serde_json::json!({ "request": "attach", "processId": 77965 })
    );
}

/// The adapter of the session that a Debug run starts, with both adapters installed so that only
/// the setting can decide.
async fn adapter_of_a_debug_run(
    cx: &mut TestAppContext,
    selected: Option<settings::DotnetDebugAdapter>,
) -> String {
    let run = Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    };
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    cx.update(|_, cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("netcoredbg")));
        if let Some(adapter) = selected {
            select_dotnet_adapter(adapter, cx);
        }
    });
    harness.run_selection(&phone_class(), true, cx);
    let scenarios = harness.scenarios.borrow();
    assert_eq!(scenarios.len(), 1);
    scenarios[0].adapter.to_string()
}

#[gpui::test]
async fn debug_uses_sharpdbg_by_default(cx: &mut TestAppContext) {
    assert_eq!(adapter_of_a_debug_run(cx, None).await, "sharpdbg");
}

#[gpui::test]
async fn debug_uses_netcoredbg_when_the_setting_selects_it(cx: &mut TestAppContext) {
    let selected = Some(settings::DotnetDebugAdapter::Netcoredbg);
    assert_eq!(adapter_of_a_debug_run(cx, selected).await, "netcoredbg");
}

#[gpui::test]
async fn debug_starts_the_attach_session_with_the_solutions_worktree(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    };
    let mut setup = Setup::new(vec![
        Script::printing(UNIT_LIST),
        run,
        Script::printing(UNIT_LIST),
    ]);
    setup.roots = vec![path!("/other"), path!("/root")];
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    let (solution_worktree, first_worktree) = harness.panel.read_with(cx, |panel, cx| {
        let first = panel
            .project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).id());
        (
            panel.solution.as_ref().map(|solution| solution.worktree_id),
            first,
        )
    });
    assert_ne!(
        solution_worktree, first_worktree,
        "another worktree comes first"
    );
    harness.run_selection(&phone_class(), true, cx);
    assert_eq!(
        *harness.scenarios.borrow(),
        [attach_scenario("sharpdbg", TEST_PROJECT_PATH, 4242)]
    );
    assert_eq!(*harness.worktree_ids.borrow(), [solution_worktree]);
}

#[gpui::test]
async fn debug_without_the_adapter_shows_a_toast_and_launches_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness.run_selection(
        &TestRowKey::Project(TEST_PROJECT_PATH.to_string()),
        true,
        cx,
    );
    assert!(!harness.is_running(cx));
    assert_eq!(harness.launch_count(), 1, "only the listing ran");
    let error = harness.last_error(cx).expect("an error toast");
    assert!(error.contains("sharpdbg"), "{error}");
}

#[gpui::test]
async fn go_to_source_opens_the_file_at_the_class_and_at_the_method(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.go_to_source(&phone_class(), window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((
            PathBuf::from(path!("/root/tests/Tests/Utils/PhoneNumberUtilsTest.cs")),
            6,
            13
        ))
    );
    let method = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: format!(
            "{PHONE_CLASS}.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"
        ),
    };
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.go_to_source(&method, window, cx)
    });
    cx.run_until_parked();
    let cursor = cursor_of_active_editor(&harness, cx).unwrap();
    assert_eq!((cursor.1, cursor.2), (39, 16));
}

#[gpui::test]
async fn go_to_source_of_a_class_no_file_declares_shows_a_toast(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let missing = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Class,
        qualified_name: "Nowhere.Missing".to_string(),
    };
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.go_to_source(&missing, window, cx)
    });
    cx.run_until_parked();
    assert!(harness.workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&NotificationId::unique::<TestExplorerError>())
    }));
    assert_eq!(
        harness.last_error(cx).as_deref(),
        Some("The source of this test was not found.")
    );
    assert_eq!(cursor_of_active_editor(&harness, cx), None);
}

#[gpui::test]
async fn a_project_that_is_not_built_offers_build_to_discover_and_building_lists_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(&format!("{UNBUILT_STDOUT}\n{UNBUILT_STDERR}")).exiting_with(1),
            Script::printing(UNBUILT_WITH_BUILD),
        ],
    )
    .await;
    assert_eq!(
        harness.discovery_state(TEST_PROJECT_PATH, cx),
        "needs build"
    );
    harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    let launched = harness.launched();
    assert_eq!(
        launched[1].arguments,
        test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), true)
    );
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.summary(cx).total, 1);
}

#[gpui::test]
async fn a_failed_listing_shows_the_message_on_the_project_row(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(BROKEN_LIST_WITH_BUILD).exiting_with(1),
        ],
    )
    .await;
    harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "failed");
    harness.panel.update(cx, |panel, cx| {
        panel.select(TestRowKey::Project(TEST_PROJECT_PATH.to_string()), cx);
        let lines = panel.details_lines();
        assert!(lines[0].text.contains("error CS0029"), "{}", lines[0].text);
    });
}

#[gpui::test]
async fn a_run_is_refused_while_a_build_to_discover_is_going(cx: &mut TestAppContext) {
    let mut setup = Setup::new(vec![
        Script::printing(UNIT_LIST),
        Script::printing(UNBUILT_STDOUT).exiting_with(1),
    ]);
    setup.tree = json!({
        "App.slnx": SOLUTION_WITH_SECOND_TEST_PROJECT,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": {
            "Tests": {
                "Tests.csproj": TEST_PROJECT,
                "Utils": { "PhoneNumberUtilsTest.cs": PHONE_SOURCE },
            },
            "Second": { "Second.csproj": TEST_PROJECT },
        },
    });
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(
        harness.discovery_state(SECOND_PROJECT_PATH, cx),
        "needs build"
    );
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.can_start_run())
    );

    let (building, release) = Script::printing(UNBUILT_WITH_BUILD).until_released();
    harness.launcher.push(building);
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    let launches = harness.launch_count();
    assert_eq!(launches, 3);
    harness.panel.read_with(cx, |panel, _| {
        assert!(panel.is_discovering());
        assert!(
            !panel.can_start_run(),
            "the toolbar and the menu offer no run"
        );
    });

    harness.run_all(cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.run_failed(&RunFailed, window, cx)
    });
    harness.run_selection(&phone_class(), false, cx);
    harness.run_selection(&phone_class(), true, cx);
    assert_eq!(harness.launch_count(), launches, "no run was launched");
    assert_eq!(harness.summary(cx).running, 0);
    assert!(!harness.is_running(cx));

    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");
    harness.launcher.push(Script::printing(PHONE_CONSOLE));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.run_selection(&phone_class(), false, cx);
    assert!(
        harness.launched().iter().any(is_run),
        "the same Run launches once the listing is over"
    );
}

#[gpui::test]
async fn a_run_is_refused_while_the_list_after_a_run_is_still_going(cx: &mut TestAppContext) {
    let (relisting, release) = Script::printing(UNIT_LIST).until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            relisting,
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.launch_count(), 3);
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.is_discovering())
    );
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.launch_count(), 3);
    release.send(()).ok();
    cx.run_until_parked();
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.can_start_run())
    );
}

#[gpui::test]
async fn the_results_directory_is_under_the_data_directory(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::default(),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    let directory = results_directory_of(&harness.launched()[1].arguments).unwrap();
    assert!(
        directory.starts_with(paths::data_dir().join("dotnet-tests")),
        "{directory:?}"
    );
}

#[gpui::test]
async fn a_missing_launcher_global_is_an_error_not_a_panic(cx: &mut TestAppContext) {
    let mut setup = Setup::new(Vec::new());
    setup.with_launcher = false;
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "failed");
    harness.run_all(cx);
    assert_eq!(
        harness.last_error(cx).as_deref(),
        Some("the test explorer is not set up")
    );
    assert!(!harness.is_running(cx));
}

#[gpui::test]
async fn no_solution_hides_the_button_and_lists_nothing(cx: &mut TestAppContext) {
    let setup = Setup::new(vec![Script::printing(UNIT_LIST)])
        .tree(json!({ "Program.cs": "class P {}", "readme.md": "" }));
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    let (has_icon, rows) = harness.panel.update_in(cx, |panel, window, cx| {
        (
            panel.icon(window, cx).is_some(),
            panel.visible_rows(cx).len(),
        )
    });
    assert!(!has_icon);
    assert_eq!(rows, 0);
    assert_eq!(harness.launch_count(), 0);
}

#[gpui::test]
async fn a_solution_without_a_test_project_hides_the_button(cx: &mut TestAppContext) {
    let setup = Setup::new(vec![Script::printing(UNIT_LIST)]).tree(json!({
        "App.slnx": LIBRARY_ONLY_SOLUTION,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
    }));
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    let has_icon = harness
        .panel
        .update_in(cx, |panel, window, cx| panel.icon(window, cx).is_some());
    assert!(!has_icon);
    assert_eq!(harness.launch_count(), 0);
}

#[gpui::test]
async fn a_failing_test_shows_its_message_stack_and_output_in_the_details(cx: &mut TestAppContext) {
    let run = Script::printing(OUTCOMES_CONSOLE)
        .with_trx(OUTCOMES_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    harness.panel.update(cx, |panel, cx| {
        panel.select(explorer_method(), cx);
        let lines = panel.details_lines();
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert!(texts[0].starts_with("Duration: "), "{texts:?}");
        assert!(
            texts.contains(&"Assert.Equal() Failure: Values differ\nExpected: 1\nActual:   2"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("line one of captured output")),
            "{texts:?}"
        );
        let located: Vec<&DetailLine> = lines
            .iter()
            .filter(|line| line.location.is_some())
            .collect();
        assert_eq!(located.len(), 1);
        assert_eq!(located[0].color, Color::Accent);
        assert_eq!(
            located[0].location.as_ref().map(|location| location.line),
            Some(16)
        );
        assert!(
            lines
                .iter()
                .any(|line| line.color == Color::Muted && line.location.is_none())
        );
    });
}

#[gpui::test]
async fn clicking_a_stack_frame_opens_the_file_at_the_line(cx: &mut TestAppContext) {
    let run = Script::printing(OUTCOMES_CONSOLE)
        .with_trx(OUTCOMES_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    harness
        .fs
        .insert_tree(
            Path::new(EXPLORER_SOURCE_PATH).parent().unwrap(),
            json!({ "ExplorerTests.cs": EXPLORER_SOURCE }),
        )
        .await;
    harness.run_all(cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select(explorer_method(), cx);
        let location = panel
            .details_lines()
            .into_iter()
            .find_map(|line| line.location)
            .expect("a frame with a location");
        assert_eq!(location.path, EXPLORER_SOURCE_PATH);
        panel.open_location(&location, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((PathBuf::from(EXPLORER_SOURCE_PATH), 15, 0))
    );
}

#[gpui::test]
async fn the_filter_box_limits_the_rows(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let set_filter = |text: &'static str, cx: &mut VisualTestContext| {
        harness.panel.update_in(cx, |panel, window, cx| {
            panel
                .filter_editor
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
        });
        cx.run_until_parked();
    };
    set_filter(
        "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue",
        cx,
    );
    let filtered = harness.labels(cx);
    assert_eq!(
        filtered
            .iter()
            .map(|label| label.trim())
            .collect::<Vec<_>>(),
        [
            "Tests",
            "VendorSmart.Core.Api.UnitTest",
            "Utils",
            "PhoneNumberUtilsTest",
            "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue",
        ]
    );
    set_filter("no such test anywhere", cx);
    assert_eq!(harness.labels(cx), Vec::<String>::new());
    set_filter("", cx);
    assert_eq!(harness.labels(cx).len(), 2);
}

#[gpui::test]
async fn collapse_all_closes_every_node(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    assert!(harness.labels(cx).len() > 1);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_all(&CollapseAll, window, cx)
    });
    assert_eq!(harness.labels(cx), ["Tests"]);
}

#[gpui::test]
async fn expanded_nodes_and_results_survive_closing_and_reopening_the_panel(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    let namespace = harness.panel.update_in(cx, |panel, _, cx| {
        let row = panel.visible_rows(cx).remove(1);
        panel.toggle(&row.key, cx);
        row.key
    });
    harness.run_selection(&phone_class(), false, cx);
    let labels = harness.labels(cx);
    assert!(labels.len() > 2, "{labels:?}");
    let summary = harness.summary(cx);
    assert_eq!(summary.passed, 13);

    harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<TestPanel>(window, cx)
    });
    cx.run_until_parked();
    harness.open_panel(cx);
    let same_panel = harness
        .workspace
        .read_with(cx, |workspace, cx| workspace.panel::<TestPanel>(cx));
    assert_eq!(same_panel, Some(harness.panel.clone()));
    assert_eq!(harness.labels(cx), labels);
    assert_eq!(harness.summary(cx), summary);
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.expanded.contains(&namespace))
    );
    assert_eq!(harness.launch_count(), 3, "reopening lists nothing");
}

#[gpui::test]
async fn panel_position_follows_the_setting(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, Vec::new()).await;
    let position = |harness: &Harness, cx: &mut VisualTestContext| {
        harness
            .panel
            .update_in(cx, |panel, window, cx| panel.position(window, cx))
    };
    assert_eq!(position(&harness, cx), DockPosition::Left);
    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.test_explorer_panel.get_or_insert_default().dock = Some(DockSide::Right);
            });
        });
    });
    cx.run_until_parked();
    assert_eq!(position(&harness, cx), DockPosition::Right);
}

#[gpui::test]
async fn the_project_panel_choice_selects_the_solution(cx: &mut TestAppContext) {
    let setup = Setup::new(vec![Script::printing(UNIT_LIST)]).tree(json!({
        "A.slnx": SOLUTION,
        "B.slnx": SECOND_SOLUTION,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": {
            "Tests": { "Tests.csproj": TEST_PROJECT },
            "Second": { "Second.csproj": TEST_PROJECT },
        },
    }));
    let (harness, cx) = setup_with(cx, setup).await;
    let solution_file = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.panel.read_with(cx, |panel, _| {
            panel
                .solution
                .as_ref()
                .map(|solution| solution.solution_file.clone())
        })
    };
    assert_eq!(solution_file(&harness, cx).as_deref(), Some("A.slnx"));

    let worktree_id = harness.panel.read_with(cx, |panel, _| {
        panel.solution.as_ref().map(|solution| solution.worktree_id)
    });
    cx.update(|_, cx| {
        SolutionView::new().set_choice(
            worktree_id.expect("a solution"),
            Path::new(path!("/root")),
            Some(SolutionChoice {
                solution_file: "B.slnx".to_string(),
                files_mode: dotnet::ProjectFilesMode::ProjectFiles,
            }),
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(
        solution_file(&harness, cx).as_deref(),
        Some("A.slnx"),
        "the store is read on Refresh, not on every worktree event"
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.refresh(&Refresh, window, cx));
    cx.run_until_parked();
    assert_eq!(solution_file(&harness, cx).as_deref(), Some("B.slnx"));
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "missing");
}

fn deploy_menu(harness: &Harness, key: &TestRowKey, cx: &mut VisualTestContext) {
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.deploy_context_menu(gpui::point(px(10.), px(10.)), key.clone(), window, cx)
    });
    cx.run_until_parked();
}

fn confirm_menu_entry(harness: &Harness, last: bool, cx: &mut VisualTestContext) {
    let menu = harness.panel.read_with(cx, |panel, _| {
        panel
            .context_menu
            .as_ref()
            .expect("the menu is open")
            .0
            .clone()
    });
    menu.update_in(cx, |menu, window, cx| {
        if last {
            menu.select_last(window, cx);
        } else {
            menu.select_first(&menu::SelectFirst, window, cx);
        }
        menu.confirm(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn the_context_menu_runs_the_row_and_copies_its_name(cx: &mut TestAppContext) {
    let run = Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    deploy_menu(&harness, &phone_class(), cx);
    confirm_menu_entry(&harness, false, cx);
    let runs: Vec<DotnetInvocation> = harness.launched().into_iter().filter(is_run).collect();
    assert_eq!(runs.len(), 1, "the first entry is Run");
    assert!(
        runs[0]
            .arguments
            .contains(&format!("FullyQualifiedName~{PHONE_CLASS}."))
    );
    assert_eq!(harness.summary(cx).passed, 13);

    deploy_menu(&harness, &phone_class(), cx);
    confirm_menu_entry(&harness, true, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(PHONE_CLASS.to_string()),
        "the last entry copies the fully qualified name"
    );
}

#[gpui::test]
async fn the_context_menu_offers_only_go_to_source_and_copy_while_a_run_is_going(
    cx: &mut TestAppContext,
) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.run_all(cx);
    assert!(harness.is_running(cx));
    deploy_menu(&harness, &phone_class(), cx);
    // The first entry is Go to Source: it opens the class, and no run is launched.
    confirm_menu_entry(&harness, false, cx);
    assert_eq!(harness.launch_count(), 2);
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((
            PathBuf::from(path!("/root/tests/Tests/Utils/PhoneNumberUtilsTest.cs")),
            6,
            13
        ))
    );
    harness.stop(cx);
}

#[gpui::test]
async fn a_passed_test_shows_its_duration_in_the_details(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    let method = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: format!(
            "{PHONE_CLASS}.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"
        ),
    };
    harness.panel.update(cx, |panel, cx| {
        panel.select(method, cx);
        let lines = panel.details_lines();
        assert!(
            lines
                .first()
                .is_some_and(|line| line.text.starts_with("Duration: ")),
            "a passed test is not blank"
        );
    });
}

// BUG (W4 test round 1, criterion 6): Stop pressed while the run waits for the project environment
// (before the process is launched) has no process to kill (`ActiveRun::kill` is still `None`).
// `run_project` does not look at `cancelled` before it launches, so the process starts anyway and
// the run goes on until it ends by itself.
#[gpui::test]
async fn stop_before_the_process_is_launched_launches_nothing(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.run_all(&RunAll, window, cx);
        assert!(panel.is_running());
        panel.stop(&Stop, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        harness.launch_count(),
        1,
        "a run that was stopped before it started must not launch dotnet"
    );
    assert!(!harness.is_running(cx));
}

// Real: `dotnet test VendorSmart.Core.Api.IntegrationTest --list-tests --no-build` in
// zed-dotnet-target (2942 tests, listed without starting Docker).
const INTEGRATION_LIST: &str =
    include_str!("../../dotnet/fixtures/list-tests.IntegrationTest.stdout.txt");

#[gpui::test]
async fn the_real_integration_list_is_listed_and_every_row_of_it_can_be_built(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(INTEGRATION_LIST)]).await;
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.summary(cx).total, 2942);
    assert_eq!(harness.labels(cx).len(), 2, "only the project row is open");
    harness.panel.update_in(cx, |panel, _, cx| {
        let started = std::time::Instant::now();
        let mut opened = 0;
        for _ in 0..8 {
            let rows = panel.visible_rows(cx);
            for row in rows.iter().filter(|row| row.expandable && !row.expanded) {
                panel.expanded.insert(row.key.clone());
                opened += 1;
            }
        }
        let rows = panel.visible_rows(cx);
        assert!(
            opened > 100 && rows.len() > 2942,
            "{opened} opened, {} rows",
            rows.len()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "opening and listing every row took {:?}",
            started.elapsed()
        );
    });
}

fn project_key() -> TestRowKey {
    TestRowKey::Project(TEST_PROJECT_PATH.to_string())
}

fn first_namespace_key(harness: &Harness, cx: &mut VisualTestContext) -> TestRowKey {
    harness.panel.update_in(cx, |panel, _, cx| {
        panel
            .visible_rows(cx)
            .into_iter()
            .find(|row| {
                matches!(
                    &row.key,
                    TestRowKey::Node {
                        kind: NodeKind::Namespace,
                        ..
                    }
                )
            })
            .map(|row| row.key)
            .expect("a namespace row under the open project")
    })
}

/// How many entries the open context menu has, found by stepping through them.
fn menu_entry_count(harness: &Harness, cx: &mut VisualTestContext) -> usize {
    let menu = harness.panel.read_with(cx, |panel, _| {
        panel
            .context_menu
            .as_ref()
            .expect("the menu is open")
            .0
            .clone()
    });
    menu.update_in(cx, |menu, window, cx| {
        menu.select_first(&menu::SelectFirst, window, cx);
        let first = menu.selected_index();
        let mut count = 1;
        while count < 20 {
            menu.select_next(&menu::SelectNext, window, cx);
            if menu.selected_index() == first {
                break;
            }
            count += 1;
        }
        count
    })
}

#[gpui::test]
async fn the_output_of_a_run_stays_in_the_details_after_the_list_is_read_again(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.launch_count(), 3, "the project was listed again");
    harness.panel.update(cx, |panel, cx| {
        panel.select(project_key(), cx);
        let lines = panel.details_lines();
        assert!(
            lines.iter().any(|line| line.text.contains("Passed ")),
            "the project row shows what the run printed"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("The following Tests are available")),
            "the list read after the run does not replace it"
        );
    });
}

#[gpui::test]
async fn a_listing_that_fails_after_a_run_keeps_the_tree_and_the_results_and_says_so(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.summary(cx).passed, 13);
    let error = harness.last_error(cx).expect("the failure is shown");
    assert!(
        error.contains("Could not list the tests of Tests again") && error.contains("not built"),
        "{error}"
    );
}

#[gpui::test]
async fn run_failed_is_available_only_when_a_test_failed(cx: &mut TestAppContext) {
    let run = Script::printing(OUTCOMES_CONSOLE)
        .with_trx(OUTCOMES_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    assert!(
        !harness
            .panel
            .read_with(cx, |panel, _| panel.has_failed_tests())
    );
    harness.run_all(cx);
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.has_failed_tests())
    );
}

#[gpui::test]
async fn the_menu_offers_only_what_the_row_can_do(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    deploy_menu(&harness, &phone_class(), cx);
    assert_eq!(
        menu_entry_count(&harness, cx),
        4,
        "Run, Debug, Go to Source, Copy"
    );
    let namespace = first_namespace_key(&harness, cx);
    deploy_menu(&harness, &namespace, cx);
    assert_eq!(
        menu_entry_count(&harness, cx),
        3,
        "a namespace has no source"
    );
}

#[gpui::test]
async fn a_project_without_a_list_has_no_run_or_debug_in_its_menu(cx: &mut TestAppContext) {
    let (harness, cx) =
        setup_open(cx, vec![Script::printing(UNBUILT_STDOUT).exiting_with(1)]).await;
    assert_eq!(
        harness.discovery_state(TEST_PROJECT_PATH, cx),
        "needs build"
    );
    deploy_menu(&harness, &project_key(), cx);
    assert_eq!(
        menu_entry_count(&harness, cx),
        2,
        "Go to Source (the csproj), Copy"
    );
}

#[gpui::test]
async fn a_project_found_during_a_run_is_listed_when_the_run_ends(cx: &mut TestAppContext) {
    let (run, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    assert!(harness.is_running(cx));
    assert_eq!(harness.launch_count(), 2);

    harness
        .fs
        .insert_tree(
            path!("/root/tests/Second"),
            json!({ "Second.csproj": TEST_PROJECT }),
        )
        .await;
    harness
        .fs
        .insert_file(
            path!("/root/App.slnx"),
            SOLUTION_WITH_SECOND_TEST_PROJECT.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert_eq!(
        harness.launch_count(),
        2,
        "no listing next to the run's build"
    );
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "loading");

    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.launcher.push(Script::printing(UNIT_LIST));
    release.send(()).ok();
    cx.run_until_parked();
    let launched = harness.launched();
    assert_eq!(launched.len(), 4);
    assert!(launched[2..].iter().all(is_listing));
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
}

#[gpui::test]
async fn choosing_another_solution_drops_the_listings_of_the_old_one(cx: &mut TestAppContext) {
    let (held, release) = Script::printing(UNIT_LIST).until_released();
    let setup = Setup::new(vec![held, Script::printing(UNIT_LIST)]).tree(json!({
        "A.slnx": SOLUTION_WITH_SECOND_TEST_PROJECT,
        "B.slnx": r#"<Solution><Project Path="tests/Third/Third.csproj" /></Solution>"#,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": {
            "Tests": { "Tests.csproj": TEST_PROJECT },
            "Second": { "Second.csproj": TEST_PROJECT },
            "Third": { "Third.csproj": TEST_PROJECT },
        },
    }));
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    assert_eq!(
        harness.launch_count(),
        1,
        "Tests is being listed, Second is queued"
    );
    harness
        .panel
        .read_with(cx, |panel, _| assert!(panel.is_discovering()));

    let worktree_id = harness.panel.read_with(cx, |panel, _| {
        panel.solution.as_ref().map(|solution| solution.worktree_id)
    });
    cx.update(|_, cx| {
        SolutionView::new().set_choice(
            worktree_id.expect("a solution"),
            Path::new(path!("/root")),
            Some(SolutionChoice {
                solution_file: "B.slnx".to_string(),
                files_mode: dotnet::ProjectFilesMode::ProjectFiles,
            }),
            cx,
        );
    });
    cx.run_until_parked();
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.refresh(&Refresh, window, cx));
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();
    let listed: Vec<Vec<String>> = harness
        .launched()
        .into_iter()
        .map(|invocation| invocation.arguments)
        .collect();
    assert_eq!(
        listed,
        [
            test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), false),
            test_list_arguments(path!("/root/tests/Third/Third.csproj"), false),
        ],
        "nothing of the old solution is listed after the change"
    );
    assert_eq!(
        harness.discovery_state("tests/Third/Third.csproj", cx),
        "ready"
    );
}

#[gpui::test]
async fn a_cancelled_run_ignores_a_trx_that_was_cut_short(cx: &mut TestAppContext) {
    const CUT_SHORT_TRX: &str = "<TestRun><Results><UnitTestResult testName=\"x\"";
    assert!(
        parse_trx(CUT_SHORT_TRX).is_err(),
        "the fixture is not valid"
    );
    let run = Script::printing(PHONE_CONSOLE)
        .with_trx(CUT_SHORT_TRX)
        .until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    assert!(harness.is_running(cx));
    harness.stop(cx);
    assert_eq!(harness.kills(), 1);
    assert!(!harness.is_running(cx));
    assert_eq!(harness.last_error(cx), None);
}

#[gpui::test]
async fn a_run_with_results_is_not_a_failure_when_its_start_line_is_in_another_language(
    cx: &mut TestAppContext,
) {
    // The real start line under DOTNET_CLI_UI_LANGUAGE=pt-BR begins "Execução de teste para".
    let run =
        Script::printing("Execução de teste para /x/Synthetic.dll (.NETCoreApp,Version=v11.0)")
            .with_trx(OUTCOMES_TRX)
            .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            run,
            Script::printing(EXPLORER_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    assert_eq!(harness.last_error(cx), None);
    assert_eq!(harness.summary(cx).failed, 3);
    assert_eq!(harness.launch_count(), 3, "the project is listed again");
}

#[gpui::test]
async fn stop_ends_a_listing_and_the_project_offers_build_to_discover_again(
    cx: &mut TestAppContext,
) {
    let (harness, cx) =
        setup_open(cx, vec![Script::printing(UNBUILT_STDOUT).exiting_with(1)]).await;
    assert_eq!(
        harness.discovery_state(TEST_PROJECT_PATH, cx),
        "needs build"
    );
    harness
        .launcher
        .push(Script::printing(UNBUILT_WITH_BUILD).until_killed());
    harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        assert!(panel.is_discovering() && panel.can_stop());
        assert_eq!(panel.status_label().as_deref(), Some("Listing tests…"));
    });
    harness.stop(cx);
    assert_eq!(harness.kills(), 1);
    assert_eq!(
        harness.discovery_state(TEST_PROJECT_PATH, cx),
        "needs build"
    );
    harness.panel.read_with(cx, |panel, _| {
        assert!(!panel.is_discovering() && !panel.can_stop());
    });
    assert_eq!(harness.last_error(cx), None);
}

// TEST-STAGE additions: Run All over the two test projects of a solution (the real target has two).
fn two_project_setup(scripts: Vec<Script>) -> Setup {
    Setup::new(scripts).tree(json!({
        "App.slnx": SOLUTION_WITH_SECOND_TEST_PROJECT,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": {
            "Tests": { "Tests.csproj": TEST_PROJECT },
            "Second": { "Second.csproj": TEST_PROJECT },
        },
    }))
}

fn project_of(invocation: &DotnetInvocation) -> String {
    invocation.arguments[1].clone()
}

#[gpui::test]
async fn run_all_runs_each_test_project_in_turn_and_lists_both_again(cx: &mut TestAppContext) {
    let scripts = vec![
        Script::printing(UNIT_LIST),
        Script::printing(EXPLORER_LIST),
        Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
        Script::printing(OUTCOMES_CONSOLE)
            .with_trx(OUTCOMES_TRX)
            .exiting_with(1),
        Script::printing(UNIT_LIST),
        Script::printing(EXPLORER_LIST),
    ];
    let (harness, cx) = setup_with(cx, two_project_setup(scripts)).await;
    harness.open_panel(cx);
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "ready");

    harness.run_all(cx);
    let launched = harness.launched();
    let order: Vec<(bool, String)> = launched
        .iter()
        .map(|invocation| (is_run(invocation), project_of(invocation)))
        .collect();
    let tests = path!("/root/tests/Tests/Tests.csproj").to_string();
    let second = path!("/root/tests/Second/Second.csproj").to_string();
    assert_eq!(
        order,
        [
            (false, tests.clone()),
            (false, second.clone()),
            (true, tests.clone()),
            (true, second.clone()),
            (false, tests),
            (false, second),
        ]
    );
    assert!(!harness.is_running(cx));
    assert_eq!(harness.summary_of(TEST_PROJECT_PATH, cx).passed, 13);
    assert_eq!(harness.summary_of(SECOND_PROJECT_PATH, cx).failed, 3);
    assert_eq!(harness.last_error(cx), None, "failing tests are no error");
}

#[gpui::test]
async fn stop_during_the_first_project_never_launches_the_second(cx: &mut TestAppContext) {
    let scripts = vec![
        Script::printing(UNIT_LIST),
        Script::printing(EXPLORER_LIST),
        Script::default().until_killed(),
        Script::printing(OUTCOMES_CONSOLE).with_trx(OUTCOMES_TRX),
    ];
    let (harness, cx) = setup_with(cx, two_project_setup(scripts)).await;
    harness.open_panel(cx);
    harness.run_all(cx);
    assert!(harness.is_running(cx));
    assert_eq!(harness.launch_count(), 3);
    harness.stop(cx);
    assert_eq!(harness.kills(), 1);
    assert!(!harness.is_running(cx));
    assert_eq!(
        harness.launch_count(),
        3,
        "no second run and no new listing after a cancelled run"
    );
    assert_eq!(harness.summary_of(SECOND_PROJECT_PATH, cx).failed, 0);
    assert_eq!(harness.summary_of(SECOND_PROJECT_PATH, cx).running, 0);
    assert_eq!(harness.last_error(cx), None);
}
