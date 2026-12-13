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
use terminal_view::terminal_panel::TerminalPanel;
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
// Real: the global.json of zed-dotnet-plan/design/proof/R6/work/mtp-probe.
const MTP_GLOBAL_JSON: &str = include_str!("../../dotnet/fixtures/global.Mtp.json");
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
const DEMO_BROKEN_BUILD_RUN: &str =
    include_str!("../../dotnet/fixtures/run.TestsDemo-broken-build.lines.txt");
const HOST_CRASH_TRX: &str = include_str!("../../dotnet/fixtures/run.synthetic-host-crash.trx");
// Real `dotnet test` output of a SYNTHETIC project whose host crashes after one test passed:
// zed-dotnet-plan/reports/R1-scrutiny/crash-after-pass (list.stdout.txt, run.stdout.txt, run.trx).
const CRASH_AFTER_PASS_LIST: &str =
    include_str!("../../dotnet/fixtures/list-tests.synthetic-crash-after-pass.stdout.txt");
const CRASH_AFTER_PASS_RUN: &str =
    include_str!("../../dotnet/fixtures/run.synthetic-crash-after-pass.lines.txt");
const CRASH_AFTER_PASS_TRX: &str =
    include_str!("../../dotnet/fixtures/run.synthetic-crash-after-pass.trx");
// Real: zed-dotnet-plan/fixtures/TestsDemo (xunit 2.9.3, FluentAssertions 7.2.0): `dotnet test <csproj>
// --list-tests --no-build`, one run with the panel's loggers (console lines and TRX), and the file the
// stack traces point at. Source: zed-dotnet-plan/design/fixtures/R1 (SOURCES.txt has the commands).
const DEMO_LIST: &str = include_str!("../../dotnet/fixtures/list-tests.TestsDemo.stdout.txt");
const DEMO_RUN: &str = include_str!("../../dotnet/fixtures/run.TestsDemo.all-with-build.lines.txt");
const DEMO_TRX: &str = include_str!("../../dotnet/fixtures/run.TestsDemo.all-with-build.trx");
const DEMO_SOURCE: &str = include_str!("../../dotnet/fixtures/source.TestsDemo.SampleTests.cs");
const DEMO_SOLUTION: &str = r#"<Solution>
  <Project Path="Demo.Tests/Demo.Tests.csproj" />
</Solution>"#;
const DEMO_PROJECT_PATH: &str = "Demo.Tests/Demo.Tests.csproj";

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
    /// The test program that waits for a debugger, as the process list would show it.
    waiting_host: Mutex<Option<u32>>,
}

impl FakeLauncher {
    fn push(&self, script: Script) {
        self.scripts.lock().unwrap().push_back(script);
    }
}

impl ProcessLauncher for FakeLauncher {
    fn testing_platform_host(&self, results_directory: &std::path::Path) -> Option<u32> {
        let launched = self.launched.lock().ok()?;
        let is_this_run = launched.last().is_some_and(|invocation| {
            results_directory_of(&invocation.arguments).as_deref() == Some(results_directory)
        });
        is_this_run
            .then(|| *self.waiting_host.lock().ok()?)
            .flatten()
    }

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
    csharp: source::CSharp,
    /// The workspace has the terminal panel production has; without it the result pane has no host.
    with_terminal_panel: bool,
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
            csharp: source::CSharp::None,
            with_terminal_panel: true,
        }
    }

    fn tree(mut self, tree: serde_json::Value) -> Setup {
        self.tree = tree;
        self
    }

    fn csharp(mut self, csharp: source::CSharp) -> Setup {
        self.csharp = csharp;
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
    project: Entity<Project>,
    csharp: source::CSharpHandle,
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

    /// The message of the newest banner when it is an error.
    fn last_error(&self, cx: &VisualTestContext) -> Option<String> {
        self.panel.read_with(cx, |panel, _| {
            panel
                .banners
                .last()
                .filter(|banner| banner.kind == BannerKind::Error)
                .map(|banner| banner.message.to_string())
        })
    }

    /// `title: message` of the banner the panel shows.
    fn banner_text(&self, cx: &VisualTestContext) -> Option<String> {
        self.panel.read_with(cx, |panel, _| {
            panel
                .banners
                .last()
                .map(|banner| format!("{}: {}", banner.title, banner.message))
        })
    }

    fn banner_kind(&self, cx: &VisualTestContext) -> Option<BannerKind> {
        self.panel.read_with(cx, |panel, _| {
            panel.banners.last().map(|banner| banner.kind)
        })
    }

    fn queued(&self, cx: &VisualTestContext) -> usize {
        self.panel.read_with(cx, |panel, _| panel.pending.len())
    }

    fn status_label(&self, cx: &VisualTestContext) -> Option<String> {
        self.panel.read_with(cx, |panel, _| panel.status_label())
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
            panel.start_run(RunRequest::Row(key.clone()), debug, window, cx);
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
        terminal_view::init(cx);
        // The workspace actions production registers when a workspace is created.
        init(cx);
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
        waiting_host: Mutex::default(),
    });
    if setup.with_launcher {
        cx.update(|cx| cx.set_global(TestLauncher(launcher.clone())));
    }
    let roots: Vec<&std::path::Path> = setup.roots.iter().map(std::path::Path::new).collect();
    let project = Project::test(fs.clone(), roots, cx).await;
    let csharp = source::register_csharp(&project, setup.csharp, cx);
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
        if setup.with_terminal_panel {
            let terminal_panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
            workspace.add_panel(terminal_panel, window, cx);
        }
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
            project,
            csharp,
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
        panel.start_run(RunRequest::Row(phone_class()), false, window, cx);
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
async fn a_second_run_is_queued_while_another_is_going_and_stop_kills_it(cx: &mut TestAppContext) {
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
    assert_eq!(harness.queued(cx), 1, "it waits in the queue");
    harness.stop(cx);
    assert_eq!(harness.queued(cx), 0);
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
    let error = harness.last_error(cx).expect("an error banner");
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
                .log
                .as_ref()
                .unwrap()
                .lines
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
    let error = harness.last_error(cx).expect("an error banner");
    assert!(error.contains("The active test run was aborted"), "{error}");
    assert_eq!(harness.summary(cx).running, 0);
    let results_directory = results_directory_of(&harness.launched()[1].arguments).unwrap();
    assert!(
        !harness.fs.is_dir(&results_directory).await,
        "the TRX was read and the directory deleted"
    );
}

#[gpui::test]
async fn a_run_with_failing_tests_shows_no_error_banner(cx: &mut TestAppContext) {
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
async fn a_run_that_cannot_start_dotnet_shows_a_banner(cx: &mut TestAppContext) {
    let broken = Script {
        fail_to_start: true,
        ..Script::default()
    };
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), broken]).await;
    harness.run_all(cx);
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("an error banner");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.title, "Could not start dotnet");
        assert!(
            banner.message.contains("could not start dotnet"),
            "{}",
            banner.message
        );
        assert!(
            banner
                .command
                .as_deref()
                .is_some_and(|command| command.starts_with("dotnet test ")),
            "{:?}",
            banner.command
        );
    });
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
        panel.launch_run(
            RunRequest::All,
            vec![(TEST_PROJECT_PATH.to_string(), selected)],
            Vec::new(),
            String::new(),
            None,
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

#[gpui::test]
async fn debug_on_the_testing_platform_attaches_to_the_waiting_test_program(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (run, release) = Script::default().until_released();
    let mut setup = Setup::new(vec![
        Script::printing(UNIT_LIST),
        run,
        Script::printing(UNIT_LIST),
    ]);
    setup.tree["global.json"] = json!(MTP_GLOBAL_JSON);
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    harness.run_selection(&phone_class(), true, cx);
    let launched = harness.launched();
    let arguments = &launched[1].arguments;
    assert!(!launched[1].environment.contains_key("VSTEST_HOST_DEBUG"));
    assert!(
        !arguments.contains(&"--logger".to_string()),
        "{arguments:?}"
    );
    for expected in ["--report-xunit-trx", "--debug"] {
        assert!(arguments.contains(&expected.to_string()), "{arguments:?}");
    }
    assert!(harness.scenarios.borrow().is_empty());

    *harness.launcher.waiting_host.lock().unwrap() = Some(54625);
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    assert_eq!(
        *harness.scenarios.borrow(),
        [attach_scenario("sharpdbg", TEST_PROJECT_PATH, 54625)]
    );
    release.send(()).ok();
    cx.run_until_parked();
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
    harness.panel.read_with(cx, |panel, _| {
        assert!(
            panel.solution.is_none(),
            "the selected worktree has no solution, and no other one stands in for it"
        );
    });
    assert_eq!(harness.launch_count(), 0);
    assert_eq!(
        harness
            .panel
            .read_with(cx, |panel, cx| panel.no_solution_text(cx)),
        "No solution in other"
    );
    let solution_worktree = harness.project.update(cx, |project, cx| {
        let worktree = project
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).abs_path().ends_with("root"))
            .map(|worktree| worktree.read(cx).id())
            .expect("the worktree with the solution");
        project.set_active_worktree(worktree, cx);
        Some(worktree)
    });
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.solution.as_ref().map(|solution| solution.worktree_id),
            solution_worktree
        );
    });
    harness.run_selection(&phone_class(), true, cx);
    assert_eq!(
        *harness.scenarios.borrow(),
        [attach_scenario("sharpdbg", TEST_PROJECT_PATH, 4242)]
    );
    assert_eq!(*harness.worktree_ids.borrow(), [solution_worktree]);
}

#[gpui::test]
async fn debug_without_the_adapter_shows_a_banner_and_launches_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness.run_selection(
        &TestRowKey::Project(TEST_PROJECT_PATH.to_string()),
        true,
        cx,
    );
    assert!(!harness.is_running(cx));
    assert_eq!(harness.launch_count(), 1, "only the listing ran");
    let error = harness.last_error(cx).expect("an error banner");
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
async fn go_to_source_of_a_class_no_file_declares_shows_a_banner(cx: &mut TestAppContext) {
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
    select(&harness, &project_key(), cx);
    let message = transcript(&harness, &project_key(), cx);
    assert!(message.contains("error CS0029"), "{message}");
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
async fn a_failing_test_shows_its_message_stack_and_output_in_the_result(cx: &mut TestAppContext) {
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
    select(&harness, &explorer_method(), cx);
    let text = transcript(&harness, &explorer_method(), cx);
    assert!(
        text.starts_with(&format!("FAILED  {EXPLORER_METHOD}  ")),
        "{text}"
    );
    assert!(
        text.contains("Assert.Equal() Failure: Values differ\nExpected: 1\nActual:   2"),
        "{text}"
    );
    assert!(text.contains("line one of captured output"), "{text}");
    assert!(
        text.contains("ExplorerTests.cs:line 16"),
        "the one frame with a source file is shown: {text}"
    );
    assert!(text.contains("framework frame"), "{text}");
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
async fn the_context_menu_keeps_run_and_debug_while_a_run_is_going(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), hanging]).await;
    harness.run_all(cx);
    assert!(harness.is_running(cx));
    deploy_menu(&harness, &phone_class(), cx);
    assert_eq!(menu_entry_count(&harness, cx), 4, "Run and Debug stay");
    // The first entry is Run: it queues behind the run that is going, and no run is launched.
    confirm_menu_entry(&harness, false, cx);
    assert_eq!(harness.launch_count(), 2);
    assert_eq!(harness.queued(cx), 1);
    harness.stop(cx);
    assert_eq!(harness.queued(cx), 0, "Stop drops what was queued");
}

#[gpui::test]
async fn a_passed_test_shows_its_duration_in_the_result(cx: &mut TestAppContext) {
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
    let text = transcript(&harness, &method, cx);
    let header = text.lines().next().expect("a header");
    assert!(
        header.starts_with("PASSED  "),
        "a passed test is not blank: {header}"
    );
    assert!(
        header.contains(" ms  ") || header.contains("< 1 ms"),
        "the duration is in the header: {header}"
    );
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
async fn the_output_of_a_run_stays_in_the_log_after_the_list_is_read_again(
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
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).expect("the run's log");
        assert!(
            log.lines.iter().any(|line| line.contains("Passed ")),
            "the project's output is what the run printed"
        );
        assert!(
            !log.lines
                .iter()
                .any(|line| line.contains("The following Tests are available")),
            "the list read after the run does not replace it"
        );
    });
}

#[gpui::test]
async fn a_failed_re_list_is_a_warning_banner_that_keeps_the_tree_and_the_results(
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
    let text = harness.banner_text(cx).expect("the failure is shown");
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Warning));
    assert!(
        text.contains("Could not list the tests of Tests again") && text.contains("not built"),
        "{text}"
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
async fn a_project_without_a_list_offers_build_to_discover_instead_of_run_and_debug(
    cx: &mut TestAppContext,
) {
    let (harness, cx) =
        setup_open(cx, vec![Script::printing(UNBUILT_STDOUT).exiting_with(1)]).await;
    assert_eq!(
        harness.discovery_state(TEST_PROJECT_PATH, cx),
        "needs build"
    );
    deploy_menu(&harness, &project_key(), cx);
    assert_eq!(
        menu_entry_count(&harness, cx),
        3,
        "Build to Discover, Go to Source (the csproj), Copy"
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

fn two_test_projects_setup(scripts: Vec<Script>) -> Setup {
    let mut setup = Setup::new(scripts);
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
    setup
}

#[gpui::test]
async fn a_run_clicked_while_a_listing_runs_is_queued_says_so_and_starts_when_the_listing_ends(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let (building, release) = Script::printing(UNBUILT_WITH_BUILD).until_released();
    harness.launcher.push(building);
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    let launches = harness.launch_count();

    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.launch_count(), launches, "nothing launched yet");
    assert_eq!(harness.queued(cx), 1);
    assert_eq!(harness.summary(cx).running, 0, "no test shows as running");
    assert_eq!(harness.banner_text(cx), None, "queued is not an error");
    assert_eq!(
        harness.status_label(cx).as_deref(),
        Some("Listing tests… · Queued: Run PhoneNumberUtilsTest")
    );

    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    let runs: Vec<DotnetInvocation> = harness.launched().into_iter().filter(is_run).collect();
    assert_eq!(runs.len(), 1, "the queued run started by itself");
    assert_eq!(harness.summary(cx).passed, 13);
}

#[gpui::test]
async fn runs_queued_behind_a_run_start_in_order_and_an_identical_request_is_queued_once(
    cx: &mut TestAppContext,
) {
    let (first, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            first,
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert!(harness.is_running(cx));
    harness.run_all(cx);
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 1, "the same request twice is one entry");
    assert_eq!(
        harness
            .status_label(cx)
            .map(|label| label.contains("Queued: Run all tests")),
        Some(true)
    );
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(harness.launched().iter().filter(|i| is_run(i)).count(), 2);
}

#[gpui::test]
async fn stop_ends_a_listing_and_drops_the_queued_runs(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.launcher.push(Script::default().until_killed());
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    harness.stop(cx);
    assert_eq!(harness.queued(cx), 0);
    assert!(
        harness
            .launched()
            .iter()
            .all(|invocation| is_listing(invocation))
    );
}

#[gpui::test]
async fn running_a_project_that_has_no_list_explains_why_and_offers_what_to_do(
    cx: &mut TestAppContext,
) {
    let (harness, cx) =
        setup_open(cx, vec![Script::printing(UNBUILT_STDOUT).exiting_with(1)]).await;
    harness.run_all(cx);
    assert_eq!(harness.launch_count(), 1, "nothing was launched");
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Warning));
    let text = harness.banner_text(cx).unwrap();
    assert!(
        text.starts_with("Nothing to run: Tests has no test list yet"),
        "{text}"
    );
}

#[gpui::test]
async fn a_failed_build_banner_lists_the_errors_the_command_and_the_exit_code(
    cx: &mut TestAppContext,
) {
    let run = Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1);
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("a banner stays in the panel");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.title, "Build failed");
        assert_eq!(banner.errors.len(), 4);
        assert_eq!(banner.exit_code, Some(1));
        let command = banner.command.as_ref().unwrap();
        assert!(command.starts_with("dotnet test "), "{command}");
        assert!(
            command.contains("--logger 'trx;LogFilePrefix=zed'"),
            "{command}"
        );
        assert!(banner.tail.len() <= BANNER_TAIL_LINES && !banner.tail.is_empty());
        let log = panel
            .discovery_of(TEST_PROJECT_PATH)
            .unwrap()
            .log
            .as_ref()
            .unwrap();
        assert_eq!(&log.command, command);
        assert_eq!(log.exit_code, Some(Some(1)));
        assert!(!log.directory.is_empty());
    });
    // The banner stays until the next run starts.
    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.banner_text(cx), None);
}

#[gpui::test]
async fn a_queued_run_goes_before_the_listings_that_have_not_started(cx: &mut TestAppContext) {
    let mut setup = Setup::new(Vec::new());
    setup.tree = json!({
        "App.slnx": SOLUTION_WITH_THREE_TEST_PROJECTS,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": {
            "Tests": {
                "Tests.csproj": TEST_PROJECT,
                "Utils": { "PhoneNumberUtilsTest.cs": PHONE_SOURCE },
            },
            "Second": { "Second.csproj": TEST_PROJECT },
            "Third": { "Third.csproj": TEST_PROJECT },
        },
    });
    let (second_listing, release) = Script::printing(UNBUILT_STDOUT)
        .exiting_with(1)
        .until_released();
    setup.scripts = vec![
        Script::printing(UNIT_LIST),
        second_listing,
        Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
        Script::printing(UNBUILT_STDOUT).exiting_with(1),
        Script::printing(UNIT_LIST),
    ];
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    assert_eq!(
        harness.launch_count(),
        2,
        "Tests listed, Second is being listed, Third waits"
    );
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    release.send(()).ok();
    cx.run_until_parked();
    let order: Vec<String> = harness
        .launched()
        .iter()
        .map(|invocation| {
            let project = project_of(invocation);
            let project = project.rsplit('/').next().unwrap_or_default().to_string();
            format!(
                "{} {project}",
                if is_run(invocation) { "run" } else { "list" }
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            "list Tests.csproj",
            "list Second.csproj",
            "run Tests.csproj",
            "list Third.csproj",
            "list Tests.csproj"
        ],
        "the run starts when the listing that was going ends; the others follow it"
    );
    assert_eq!(harness.summary(cx).passed, 13);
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

fn launch_order(harness: &Harness) -> Vec<&'static str> {
    harness
        .launched()
        .iter()
        .map(|invocation| if is_run(invocation) { "run" } else { "list" })
        .collect()
}

fn banner_titles(harness: &Harness, cx: &VisualTestContext) -> Vec<String> {
    harness.panel.read_with(cx, |panel, _| {
        panel
            .banners
            .iter()
            .map(|banner| format!("{:?} {}: {}", banner.kind, banner.title, banner.message))
            .collect()
    })
}

#[gpui::test]
async fn a_queued_request_whose_row_vanished_after_the_list_was_read_again_says_so(
    cx: &mut TestAppContext,
) {
    let (list, release_list) = Script::printing(UNIT_LIST).until_released();
    let (run, release_run) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup(cx, vec![list, run, Script::printing(UNIT_LIST)]).await;
    harness.open_panel(cx);
    let gone = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Class,
        qualified_name: "Gone.Class".to_string(),
    };
    harness.run_selection(&gone, false, cx);
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.queued(cx), 2);
    release_list.send(()).ok();
    cx.run_until_parked();
    assert!(harness.is_running(cx), "the second request runs");
    assert_eq!(launch_order(&harness), ["list", "run"]);
    let banners = banners_of(&harness, cx);
    assert_eq!(banners.len(), 1, "the first left its trace: {banners:?}");
    assert_eq!(
        banners[0],
        (
            BannerKind::Warning,
            "Nothing to run".to_string(),
            "Run Gone.Class: There is nothing to run here.".to_string()
        ),
        "the message names the request that was dropped"
    );
    release_run.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        banners_of(&harness, cx),
        banners,
        "still there after the run"
    );
    assert_eq!(harness.summary(cx).passed, 13);
}

#[gpui::test]
async fn a_queued_run_does_not_hide_the_failure_of_the_run_that_just_ended(
    cx: &mut TestAppContext,
) {
    let (first, release_first) = Script::printing(BROKEN_BUILD_RUN)
        .exiting_with(1)
        .until_released();
    let (second, release_second) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            first,
            second,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 1);
    release_first.send(()).ok();
    cx.run_until_parked();
    assert!(harness.is_running(cx));
    assert_eq!(banner_titles(&harness, cx).len(), 1);
    assert!(banner_titles(&harness, cx)[0].contains("Build failed"));
    release_second.send(()).ok();
    cx.run_until_parked();
    assert_eq!(banner_titles(&harness, cx).len(), 1);

    // A run the user starts clears it.
    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(banner_titles(&harness, cx), Vec::<String>::new());
}

#[gpui::test]
async fn a_queued_run_goes_before_the_relist_of_the_project_just_run(cx: &mut TestAppContext) {
    let (first, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            first,
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    harness.run_all(cx);
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 1);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(launch_order(&harness), ["list", "run", "run", "list"]);
    assert_eq!(harness.queued(cx), 0);
}

#[gpui::test]
async fn a_run_clicked_during_the_list_after_a_run_is_queued_and_starts_when_it_ends(
    cx: &mut TestAppContext,
) {
    let (relisting, release) = Script::printing(UNIT_LIST).until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            relisting,
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(launch_order(&harness), ["list", "run", "list"]);
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    assert_eq!(launch_order(&harness), ["list", "run", "list"]);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        launch_order(&harness),
        ["list", "run", "list", "run", "list"]
    );
    assert_eq!(harness.queued(cx), 0);
}

#[gpui::test]
async fn the_toolbar_run_all_queues_during_a_listing_and_stop_is_its_own_button(
    cx: &mut TestAppContext,
) {
    let (list, release_list) = Script::printing(UNIT_LIST).until_released();
    let (harness, cx) = setup(
        cx,
        vec![
            list,
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.open_panel(cx);
    cx.run_until_parked();
    let run_all = cx
        .debug_bounds("run-all")
        .expect("the Run All button is drawn");
    let stop = cx
        .debug_bounds("stop")
        .expect("Stop is drawn while a listing runs");
    assert_ne!(run_all.origin, stop.origin);
    cx.simulate_click(run_all.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 1);
    assert!(
        harness
            .status_label(cx)
            .unwrap()
            .contains("Queued: Run all tests")
    );
    release_list.send(()).ok();
    cx.run_until_parked();
    assert_eq!(launch_order(&harness), ["list", "run", "list"]);
}

// ---- R1: queue, banners, output, counts and details ----

fn demo_setup(scripts: Vec<Script>) -> Setup {
    Setup::new(scripts).tree(json!({
        "App.slnx": DEMO_SOLUTION,
        "Demo.Tests": {
            "Demo.Tests.csproj": TEST_PROJECT,
            "SampleTests.cs": DEMO_SOURCE,
        },
    }))
}

fn demo_run() -> Script {
    Script::printing(DEMO_RUN)
        .with_trx(DEMO_TRX)
        .exiting_with(1)
}

/// The panel is open on TestsDemo, which was run once (three tests fail) and listed again.
async fn demo_after_a_run(cx: &mut TestAppContext) -> (Harness, &mut VisualTestContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            demo_run(),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_all(cx);
    (harness, cx)
}

fn demo_key(kind: NodeKind, name: &str) -> TestRowKey {
    TestRowKey::Node {
        project: DEMO_PROJECT_PATH.to_string(),
        kind,
        qualified_name: name.to_string(),
    }
}

fn demo_method(name: &str) -> TestRowKey {
    demo_key(NodeKind::Method, &format!("Demo.Tests.SampleTests.{name}"))
}

fn demo_class() -> TestRowKey {
    demo_key(NodeKind::Class, "Demo.Tests.SampleTests")
}

/// What the result pane shows for a row, with its escape sequences removed.
fn transcript(harness: &Harness, key: &TestRowKey, cx: &VisualTestContext) -> String {
    harness.panel.read_with(cx, |panel, cx| {
        let (_, text, _) = panel
            .transcript_of(&DetailsTarget::Row(key.clone()), cx)
            .expect("the row has a transcript");
        plain(&text)
    })
}

/// `text` without its SGR and OSC 8 sequences.
fn plain(text: &str) -> String {
    let mut plain = String::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            plain.push(character);
            continue;
        }
        match characters.next() {
            Some('[') => {
                for next in characters.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = characters.next() {
                    if next == '\u{1b}' {
                        characters.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    plain
}

/// The text of the result pane's terminal, `None` while there is no tab.
fn pane_text(harness: &Harness, cx: &VisualTestContext) -> Option<String> {
    harness.panel.read_with(cx, |panel, cx| {
        panel
            .result
            .as_ref()
            .map(|pane| pane.terminal().read(cx).get_content())
    })
}

fn filter_of(invocation: &DotnetInvocation) -> Option<String> {
    let index = invocation
        .arguments
        .iter()
        .position(|argument| argument == "--filter")?;
    invocation.arguments.get(index + 1).cloned()
}

fn runs_of(harness: &Harness) -> Vec<DotnetInvocation> {
    harness.launched().into_iter().filter(is_run).collect()
}

fn banners_of(harness: &Harness, cx: &VisualTestContext) -> Vec<(BannerKind, String, String)> {
    harness.panel.read_with(cx, |panel, _| {
        panel
            .banners
            .iter()
            .map(|banner| {
                (
                    banner.kind,
                    banner.title.to_string(),
                    banner.message.to_string(),
                )
            })
            .collect()
    })
}

fn select(harness: &Harness, key: &TestRowKey, cx: &mut VisualTestContext) {
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select(key.clone(), window, cx)
    });
    cx.run_until_parked();
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

/// A listing of the second project that waits until released, with the first project listed.
async fn with_a_held_listing(
    cx: &mut TestAppContext,
) -> (Harness, &mut VisualTestContext, oneshot::Sender<()>) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let (building, release) = Script::printing(UNBUILT_WITH_BUILD).until_released();
    harness.launcher.push(building);
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    (harness, cx, release)
}

// criterion 1

#[gpui::test]
async fn a_queued_debug_run_attaches_once_it_starts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx, release) = with_a_held_listing(cx).await;
    harness.run_selection(&phone_class(), true, cx);
    assert_eq!(harness.queued(cx), 1);
    assert!(
        harness.scenarios.borrow().is_empty(),
        "nothing attached yet"
    );
    harness.launcher.push(Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    });
    harness.launcher.push(Script::printing(UNIT_LIST));
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        *harness.scenarios.borrow(),
        [attach_scenario("sharpdbg", TEST_PROJECT_PATH, 4242)]
    );
    let solution_worktree = harness.panel.read_with(cx, |panel, _| {
        panel.solution.as_ref().map(|solution| solution.worktree_id)
    });
    assert_eq!(*harness.worktree_ids.borrow(), [solution_worktree]);
}

#[gpui::test]
async fn two_dropped_queued_requests_leave_two_banners(cx: &mut TestAppContext) {
    let (list, release_list) = Script::printing(UNIT_LIST).until_released();
    let (harness, cx) = setup(cx, vec![list]).await;
    harness.open_panel(cx);
    let gone = |name: &str| TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Class,
        qualified_name: name.to_string(),
    };
    harness.run_selection(&gone("Gone.First"), false, cx);
    harness.run_selection(&gone("Gone.Second"), false, cx);
    assert_eq!(harness.queued(cx), 2);
    release_list.send(()).ok();
    cx.run_until_parked();
    let banners = banners_of(&harness, cx);
    assert_eq!(banners.len(), 2, "neither replaced the other: {banners:?}");
    assert!(
        banners
            .iter()
            .all(|(kind, title, _)| { *kind == BannerKind::Warning && title == "Nothing to run" })
    );
    assert!(banners[0].2.contains("Gone.First"), "{banners:?}");
    assert!(banners[1].2.contains("Gone.Second"), "{banners:?}");
    assert_eq!(launch_order(&harness), ["list"]);
}

#[gpui::test]
async fn the_toolbar_run_failed_queues_while_a_run_goes_and_is_disabled_when_idle_with_no_failure(
    cx: &mut TestAppContext,
) {
    let (run, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert!(harness.is_running(cx));
    click("run-failed", cx);
    assert_eq!(harness.queued(cx), 1);
    assert!(
        harness
            .status_label(cx)
            .is_some_and(|label| label.contains("Queued: Run failed tests")),
        "{:?}",
        harness.status_label(cx)
    );
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    let banners = banners_of(&harness, cx);
    assert_eq!(banners.len(), 1, "{banners:?}");
    assert_eq!(
        banners[0].2, "Run failed tests: No test failed in the last run.",
        "the queued request resolved to nothing when it started"
    );
    let launches = harness.launch_count();
    click("run-failed", cx);
    assert_eq!(harness.queued(cx), 0, "idle, nothing failed: no click");
    assert_eq!(harness.launch_count(), launches);
    assert_eq!(banners_of(&harness, cx).len(), 1);
}

#[gpui::test]
async fn a_failed_all_request_with_one_project_that_needs_a_build_runs_the_other_and_warns(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_all(cx);
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), 1, "only the project with a list ran");
    assert!(project_of(&runs[0]).ends_with("Tests.csproj"));
    let banners = banners_of(&harness, cx);
    assert_eq!(banners.len(), 1, "{banners:?}");
    assert_eq!(
        banners[0],
        (
            BannerKind::Warning,
            "Some projects were skipped".to_string(),
            "Second has no test list yet: use Build to discover".to_string()
        )
    );
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.banners[0].build_to_discover.as_deref(),
            Some(SECOND_PROJECT_PATH)
        );
    });
}

#[gpui::test]
async fn run_failed_with_no_failed_test_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.run_failed(&RunFailed, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(harness.launch_count(), 1);
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Warning));
    assert_eq!(
        harness.banner_text(cx).as_deref(),
        Some("Nothing to run: No test failed in the last run.")
    );
}

/// The index of the first entry a keyboard can reach: entries before it are disabled or separators.
fn first_selectable_entry(harness: &Harness, cx: &mut VisualTestContext) -> Option<usize> {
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
        menu.selected_index()
    })
}

#[gpui::test]
async fn the_menu_keeps_run_and_debug_while_a_listing_runs(cx: &mut TestAppContext) {
    let (harness, cx, release) = with_a_held_listing(cx).await;
    deploy_menu(&harness, &phone_class(), cx);
    assert_eq!(
        menu_entry_count(&harness, cx),
        4,
        "Run, Debug, Source, Copy"
    );
    assert_eq!(first_selectable_entry(&harness, cx), Some(0));
    confirm_menu_entry(&harness, false, cx);
    assert_eq!(
        harness.queued(cx),
        1,
        "the first entry is Run and it queues"
    );
    release.send(()).ok();
    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    cx.run_until_parked();
    assert_eq!(harness.summary(cx).passed, 13);
}

#[gpui::test]
async fn a_project_that_is_still_listing_shows_disabled_run_and_debug(cx: &mut TestAppContext) {
    let (harness, cx, release) = with_a_held_listing(cx).await;
    assert_eq!(harness.discovery_state(SECOND_PROJECT_PATH, cx), "loading");
    deploy_menu(
        &harness,
        &TestRowKey::Project(SECOND_PROJECT_PATH.to_string()),
        cx,
    );
    assert_eq!(
        menu_entry_count(&harness, cx),
        2,
        "only Go to Source and Copy can be chosen"
    );
    assert_eq!(
        first_selectable_entry(&harness, cx),
        Some(3),
        "Run, Debug (disabled) and a separator come before them"
    );
    release.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn the_banner_build_to_discover_button_lists_the_project_with_a_build(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(UNBUILT_WITH_BUILD),
        ],
    )
    .await;
    harness.run_all(cx);
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.banners[0].build_to_discover.as_deref(),
            Some(TEST_PROJECT_PATH)
        );
    });
    click("banner-build-to-discover-0", cx);
    let launched = harness.launched();
    assert_eq!(launched.len(), 2);
    assert_eq!(
        launched[1].arguments,
        test_list_arguments(path!("/root/tests/Tests/Tests.csproj"), true)
    );
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
}

#[gpui::test]
async fn no_solution_run_shows_a_banner_and_marks_nothing_running(cx: &mut TestAppContext) {
    let setup = Setup::new(vec![Script::printing(UNIT_LIST)])
        .tree(json!({ "Program.cs": "class P {}", "readme.md": "" }));
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    harness.run_all(cx);
    assert_eq!(
        harness.banner_text(cx).as_deref(),
        Some("Nothing to run: No solution with test projects was found in this folder.")
    );
    assert!(!harness.is_running(cx));
    assert_eq!(harness.launch_count(), 0);
}

#[gpui::test]
async fn changing_the_solution_drops_queued_runs_and_says_so(cx: &mut TestAppContext) {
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
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.queued(cx), 1, "the run waits for the listing");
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
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(
        harness.banner_text(cx).as_deref(),
        Some("The solution changed: queued runs were dropped")
    );
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Info));
    release.send(()).ok();
    cx.run_until_parked();
    assert!(
        harness.launched().iter().all(is_listing),
        "the dropped run never started"
    );
}

// criterion 2

#[gpui::test]
async fn a_failed_build_to_discover_shows_an_error_banner_with_the_compiler_errors(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1),
        ],
    )
    .await;
    harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "failed");
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("an error banner");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.title, "Could not list the tests of Tests");
        assert_eq!(banner.errors.len(), 4);
        assert_eq!(banner.exit_code, Some(1));
        assert_eq!(banner.project.as_deref(), Some(TEST_PROJECT_PATH));
        assert!(banner.tail.len() <= BANNER_TAIL_LINES && !banner.tail.is_empty());
    });
}

#[gpui::test]
async fn a_run_whose_dotnet_cannot_start_shows_the_command_and_the_directory(
    cx: &mut TestAppContext,
) {
    let broken = Script {
        fail_to_start: true,
        ..Script::default()
    };
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), broken]).await;
    harness.run_all(cx);
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("an error banner");
        assert!(
            banner
                .message
                .contains(&format!("In {}", path!("/root/tests/Tests"))),
            "{}",
            banner.message
        );
        let command = banner.command.as_deref().expect("the command");
        assert!(command.starts_with("dotnet test "), "{command}");
        let log = panel.log_of(TEST_PROJECT_PATH).expect("the run's log");
        assert_eq!(log.command, command);
    });
    // The banner draws the command, and a click on it copies it.
    let command = harness.panel.read_with(cx, |panel, _| {
        panel
            .banners
            .last()
            .and_then(|banner| banner.command.clone())
    });
    click("banner-command-0", cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        command
    );
}

#[gpui::test]
async fn a_stopped_run_shows_how_many_tests_had_finished(cx: &mut TestAppContext) {
    let run = Script {
        lines: progress_lines(PHONE_CONSOLE, 3),
        ..Script::default()
    }
    .until_killed();
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST), run]).await;
    harness.run_selection(&phone_class(), false, cx);
    harness.stop(cx);
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Info));
    assert_eq!(
        harness.banner_text(cx).as_deref(),
        Some("Run stopped: 3 of 13 tests had finished.")
    );
    assert_eq!(harness.last_error(cx), None);
}

#[gpui::test]
async fn a_banner_stays_until_dismissed_or_a_run_the_user_starts(cx: &mut TestAppContext) {
    // A skipped project leaves a Warning, a failed build an Error.
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_all(cx);
    let titles: Vec<String> = banners_of(&harness, cx)
        .into_iter()
        .map(|(_, title, _)| title)
        .collect();
    assert_eq!(titles, ["Some projects were skipped", "Build failed"]);

    // Its own dismiss button removes one banner.
    click("banner-dismiss-0", cx);
    let titles: Vec<String> = banners_of(&harness, cx)
        .into_iter()
        .map(|(_, title, _)| title)
        .collect();
    assert_eq!(titles, ["Some projects were skipped"], "the newest went");

    // DismissBanner clears the rest.
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.dismiss_all_banners(&DismissBanner, window, cx)
    });
    assert!(banners_of(&harness, cx).is_empty());

    // A run the user starts clears banners; one from the queue does not.
    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.panel.update(cx, |panel, cx| {
        panel.set_banner(
            Banner::new(BannerKind::Warning, "Old", "left from before"),
            cx,
        );
    });
    harness.run_selection(&phone_class(), false, cx);
    assert!(
        banners_of(&harness, cx).is_empty(),
        "a run the user starts clears them: {:?}",
        banners_of(&harness, cx)
    );
}

#[gpui::test]
async fn a_failed_listing_keeps_its_command_and_directory_in_the_log(cx: &mut TestAppContext) {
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
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).expect("the listing's log");
        assert!(log.command.starts_with("dotnet test "), "{}", log.command);
        assert!(log.command.contains("--list-tests"), "{}", log.command);
        assert_eq!(log.directory, path!("/root/tests/Tests"));
        assert_eq!(log.exit_code, Some(Some(1)));
        let text = panel.log_text(TEST_PROJECT_PATH).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some(format!("$ {}", log.command).as_str()));
        assert_eq!(
            lines.next(),
            Some(format!("in {}", path!("/root/tests/Tests")).as_str())
        );
    });
}

#[gpui::test]
async fn a_compiler_error_in_the_banner_opens_the_file_at_the_line(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    let (file, position) = harness.panel.read_with(cx, |panel, _| {
        let error = &panel.banners[0].errors[0];
        (error.file.clone(), error.position.expect("a position"))
    });
    harness
        .fs
        .insert_tree(
            Path::new(&file).parent().expect("a directory"),
            json!({ Path::new(&file).file_name().unwrap().to_string_lossy().to_string(): format!("{}\n", "x".repeat(80)).repeat(10) }),
        )
        .await;
    click("banner-error-0-0", cx);
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((PathBuf::from(&file), position.line - 1, position.column - 1))
    );
}

// criterion 3

#[gpui::test]
async fn the_output_view_shows_the_command_the_directory_and_the_exit_code_of_the_last_run(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.show_output(&ShowOutput, window, cx)
    });
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.result_target(),
            Some(DetailsTarget::Output(DEMO_PROJECT_PATH.to_string()))
        );
        assert_eq!(
            panel.target_title(&DetailsTarget::Output(DEMO_PROJECT_PATH.to_string())),
            "Run: Demo.Tests"
        );
        let log = panel.log_of(DEMO_PROJECT_PATH).expect("a log");
        assert!(log.command.starts_with("dotnet test "), "{}", log.command);
        assert_eq!(log.directory, path!("/root/Demo.Tests"));
        assert_eq!(log.exit_code, Some(Some(1)));
        assert!(log.lines.iter().any(|line| line.contains("Failed ")));
    });
    let shown = pane_text(&harness, cx).expect("the result pane is open");
    let mut lines = shown.lines();
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("$ dotnet test ")),
        "{shown}"
    );
    assert_eq!(
        lines.next().map(str::trim_end),
        Some(format!("in {}", path!("/root/Demo.Tests")).as_str())
    );
    assert_eq!(lines.next().map(str::trim_end), Some("exit code 1"));
    assert!(shown.contains("Failed "), "{shown}");
    // Copy puts the whole log on the clipboard.
    harness.panel.update(cx, |panel, cx| {
        panel.copy_target(
            &DetailsTarget::Output(DEMO_PROJECT_PATH.to_string()),
            CopyKind::Output,
            cx,
        )
    });
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("the log was copied");
    let mut lines = copied.lines();
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("$ dotnet test "))
    );
    assert_eq!(
        lines.next(),
        Some(format!("in {}", path!("/root/Demo.Tests")).as_str())
    );
    assert!(copied.contains("Failed "));
}

#[gpui::test]
async fn a_second_run_replaces_the_log_and_a_later_chunk_adds_its_command_line(
    cx: &mut TestAppContext,
) {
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
    assert!(chunks >= 2);
    for _ in 0..chunks {
        harness
            .launcher
            .push(Script::printing("a line of the chunk"));
    }
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.launch_run(
            RunRequest::All,
            vec![(TEST_PROJECT_PATH.to_string(), selected)],
            Vec::new(),
            String::new(),
            None,
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).unwrap();
        let first = &runs_of(&harness)[0];
        assert_eq!(
            log.command,
            command_line("dotnet", &[], &first.arguments),
            "the first process is pinned at the top"
        );
        let commands = log
            .lines
            .iter()
            .filter(|line| line.starts_with("$ dotnet test "))
            .count();
        assert_eq!(commands, chunks - 1, "each later chunk adds its command");
    });
    // A second run replaces the log.
    harness
        .launcher
        .push(Script::printing("only the second run"));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.run_selection(&phone_class(), false, cx);
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).unwrap();
        assert!(log.lines.iter().any(|line| line == "only the second run"));
        assert!(!log.lines.iter().any(|line| line == "a line of the chunk"));
    });
}

#[gpui::test]
async fn a_successful_listing_does_not_replace_the_log_of_a_run(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.panel.read_with(cx, |panel, _| {
        assert!(
            panel.log_of(TEST_PROJECT_PATH).is_none(),
            "a successful listing keeps no log"
        );
    });
    harness.run_selection(&phone_class(), false, cx);
    assert_eq!(harness.launch_count(), 3, "the list was read again");
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).unwrap();
        assert!(
            log.command.contains("FullyQualifiedName"),
            "{}",
            log.command
        );
        assert_eq!(log.exit_code, Some(Some(0)));
    });
}

#[gpui::test]
async fn the_show_output_button_of_a_banner_opens_the_output_of_its_project(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    click("banner-show-output-0", cx);
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.result_target(),
            Some(DetailsTarget::Output(TEST_PROJECT_PATH.to_string()))
        );
    });
    let shown = pane_text(&harness, cx).expect("the pane is open");
    assert!(
        shown.contains("error CS"),
        "the build output is in the pane: {shown}"
    );
}

#[gpui::test]
async fn the_output_button_opens_the_log_of_the_selected_rows_project_else_the_last_runs(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(EXPLORER_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(OUTCOMES_CONSOLE)
                .with_trx(OUTCOMES_TRX)
                .exiting_with(1),
            Script::printing(UNIT_LIST),
            Script::printing(EXPLORER_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    // Before any run the button has nothing to open.
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.output_project(), None);
    });
    harness.run_all(cx);

    // Nothing selected: the project of the last run.
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.output_project().as_deref(), Some(TEST_PROJECT_PATH));
    });
    // A row of the second project is selected: its log, and the header names it.
    select(
        &harness,
        &TestRowKey::Project(SECOND_PROJECT_PATH.to_string()),
        cx,
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.show_output(&ShowOutput, window, cx)
    });
    harness.panel.read_with(cx, |panel, _| {
        let target = DetailsTarget::Output(SECOND_PROJECT_PATH.to_string());
        assert_eq!(panel.result_target(), Some(target.clone()));
        assert_eq!(panel.target_title(&target), "Run: Second");
    });
}

// criterion 4

#[gpui::test]
async fn failed_only_toggle_limits_the_rows_and_the_action_toggles_it(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    assert_eq!(harness.labels(cx), ["Demo.Tests", "  Demo.Tests"]);
    let toggle = cx.debug_bounds("failed-only").expect("the toggle is drawn");
    let filter_row = cx
        .debug_bounds("filter-row")
        .expect("the filter row is drawn");
    assert!(
        filter_row.contains(&toggle.center()),
        "the toggle sits in the filter row: {toggle:?} in {filter_row:?}"
    );
    click("failed-only", cx);
    assert!(harness.panel.read_with(cx, |panel, _| panel.failed_only));
    assert_eq!(
        harness.labels(cx),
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
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.toggle_failed_only(&ToggleFailedOnly, window, cx)
    });
    assert!(!harness.panel.read_with(cx, |panel, _| panel.failed_only));
    assert_eq!(harness.labels(cx), ["Demo.Tests", "  Demo.Tests"]);
}

#[gpui::test]
async fn the_counts_of_a_row_have_icons_and_a_tooltip_text(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            demo_run(),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let project_row = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.panel.update_in(cx, |panel, _, cx| {
            panel.visible_rows(cx).into_iter().next().expect("a row")
        })
    };
    let before = project_row(&harness, cx);
    assert_eq!(before.summary.describe(), "7 tests");
    assert_eq!(before.summary.segments(), []);
    harness.run_all(cx);
    let after = project_row(&harness, cx);
    assert_eq!(
        after.summary.describe(),
        "3 passed, 3 failed, 1 skipped, 7 total"
    );
    assert_eq!(
        after.summary.segments(),
        [
            (TestState::Passed, 3),
            (TestState::Failed, 3),
            (TestState::Skipped, 1)
        ]
    );
}

#[gpui::test]
async fn the_summary_strip_counts_every_ready_project(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let total = harness
        .panel
        .read_with(cx, |panel, _| panel.total_summary());
    assert_eq!(
        total.map(|summary| summary.total),
        Some(1144),
        "the project that needs a build is not counted"
    );
    harness.launcher.push(Script::printing(EXPLORER_LIST));
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, false, cx);
    });
    cx.run_until_parked();
    let total = harness
        .panel
        .read_with(cx, |panel, _| panel.total_summary());
    assert_eq!(total.map(|summary| summary.total), Some(1144 + 12));
}

// criterion 5

#[gpui::test]
async fn the_transcript_of_a_failed_assertion_has_expected_actual_folded_frames_and_output(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let name = "Demo.Tests.SampleTests.Fails_WithExpectedActual";
    let text = transcript(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    let header = text.lines().next().expect("a header");
    assert_eq!(header, format!("FAILED  {name}  1 ms  10:41:31"));
    assert!(
        text.contains("- Expected: hello there\n+ Actual:   hello world"),
        "{text}"
    );
    assert!(text.contains("\nOutput\nabout to fail\n"), "{text}");
    let stack: Vec<&str> = text
        .split("\nStack trace\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .expect("a stack")
        .lines()
        .collect();
    assert_eq!(stack.len(), 3, "{stack:?}");
    assert_eq!(stack[0], "  ... 9 framework frames");
    assert!(stack[1].contains("SampleTests.cs:line 21"), "{stack:?}");
    assert_eq!(stack[2], "  ... 2 framework frames");

    let nested = transcript(&harness, &demo_method("Throws_FromNestedCall"), cx);
    assert!(!nested.contains("- Expected"), "plain text: {nested}");
    assert_eq!(nested.matches("SampleTests.cs:line").count(), 3);
    let passing = transcript(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    assert!(
        passing.contains("\nOutput\nhello from a passing test\n"),
        "{passing}"
    );
    assert!(passing.starts_with("PASSED  "));
}

#[gpui::test]
async fn the_transcript_of_a_theory_method_lists_its_rows_failed_first(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let text = transcript(&harness, &demo_method("Theory_OneFails"), cx);
    assert!(
        text.starts_with("FAILED Theory_OneFails  2 tests, 1 passed, 1 failed, 0 skipped"),
        "{text}"
    );
    let failed = text
        .find("FAILED  Demo.Tests.SampleTests.Theory_OneFails(a: 2, b: 3)")
        .expect("the failed row");
    let passed = text
        .find("PASSED  Demo.Tests.SampleTests.Theory_OneFails(a: 1, b: 1)")
        .expect("the passed row");
    assert!(failed < passed, "the failed row comes first: {text}");
    let row = transcript(
        &harness,
        &demo_key(
            NodeKind::Row,
            "Demo.Tests.SampleTests.Theory_OneFails(a: 2, b: 3)",
        ),
        cx,
    );
    assert!(row.contains("- Expected: 3\n+ Actual:   2"), "{row}");
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.row_title(&demo_method("Theory_OneFails")),
            "Test: Theory_OneFails"
        );
    });
}

#[gpui::test]
async fn the_transcript_of_a_class_puts_its_failed_tests_first_and_lists_the_rest(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let text = transcript(&harness, &demo_class(), cx);
    assert!(
        text.starts_with("FAILED SampleTests  7 tests, 3 passed, 3 failed, 1 skipped"),
        "{text}"
    );
    let last_failed = text.rfind("FAILED  Demo.Tests").expect("failures");
    let first_other = text.find("\nPASSED  Demo.Tests").expect("passes");
    assert!(last_failed < first_other, "{text}");
    assert!(
        text.contains("SKIPPED  Demo.Tests.SampleTests.Skipped_Test"),
        "{text}"
    );
    let namespace = transcript(&harness, &demo_key(NodeKind::Namespace, "Demo.Tests"), cx);
    assert!(
        namespace.starts_with("FAILED Demo.Tests  7 tests"),
        "{namespace}"
    );
    let project = transcript(&harness, &project_key_of(DEMO_PROJECT_PATH), cx);
    assert!(
        project.starts_with("FAILED Demo.Tests  7 tests"),
        "{project}"
    );
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.row_title(&demo_class()), "Tests: SampleTests");
        assert_eq!(
            panel.row_title(&project_key_of(DEMO_PROJECT_PATH)),
            "Tests: Demo.Tests"
        );
    });
}

fn project_key_of(path: &str) -> TestRowKey {
    TestRowKey::Project(path.to_string())
}

#[gpui::test]
async fn rerun_and_debug_of_the_result_start_the_same_request_as_the_menu(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx) = demo_after_a_run(cx).await;
    let key = demo_method("Passes_AndWritesOutput");
    select(&harness, &key, cx);
    for _ in 0..3 {
        harness.launcher.push(demo_run());
        harness.launcher.push(Script::printing(DEMO_LIST));
    }
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.act_on_test(|panel, target| panel.rerun_target(target, false, window, cx))
    });
    cx.run_until_parked();
    harness.run_selection(&key, false, cx);
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), 3);
    assert!(filter_of(&runs[1]).is_some());
    assert_eq!(
        filter_of(&runs[1]),
        filter_of(&runs[2]),
        "the result asks for what the menu asks for"
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.act_on_test(|panel, target| panel.rerun_target(target, true, window, cx))
    });
    cx.run_until_parked();
    let runs = runs_of(&harness);
    let debug_run = runs.last().expect("a debug run");
    assert_eq!(
        debug_run
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(filter_of(debug_run), filter_of(&runs[1]));
}

#[gpui::test]
async fn the_rerun_action_runs_the_test_once(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    let before = runs_of(&harness).len();
    let panel_focus = harness
        .panel
        .read_with(cx, |panel, _| panel.focus_handle.clone());
    cx.update(|window, cx| window.focus(&panel_focus, cx));
    cx.dispatch_action(RerunTest);
    cx.run_until_parked();
    assert_eq!(runs_of(&harness).len(), before + 1, "the action ran once");
}

#[gpui::test]
async fn go_to_source_of_the_result_opens_the_file(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_class(), cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.act_on_test(|panel, target| panel.go_to_target_source(target, window, cx))
    });
    cx.run_until_parked();
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((
            PathBuf::from(path!("/root/Demo.Tests/SampleTests.cs")),
            6,
            13
        ))
    );
}

#[gpui::test]
async fn copy_message_stack_and_output_write_the_clipboard(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let key = demo_method("Fails_WithExpectedActual");
    select(&harness, &key, cx);
    let clipboard = |cx: &mut VisualTestContext| {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .expect("something was copied")
    };
    let copy = |kind: CopyKind, cx: &mut VisualTestContext| {
        harness.panel.update(cx, |panel, cx| {
            panel.act_on_result(|panel, target| panel.copy_target(target, kind, cx))
        })
    };
    copy(CopyKind::Message, cx);
    let message = clipboard(cx);
    assert!(
        message.starts_with("Expected actual to be the same string"),
        "{message}"
    );
    copy(CopyKind::Stack, cx);
    let stack = clipboard(cx);
    assert!(
        stack.trim_start().starts_with("at FluentAssertions."),
        "{stack}"
    );
    assert!(
        stack.contains("SampleTests.Fails_WithExpectedActual()"),
        "{stack}"
    );
    copy(CopyKind::Output, cx);
    assert_eq!(clipboard(cx), "about to fail");
}

#[gpui::test]
async fn the_selection_moves_with_next_and_previous_and_confirm_opens_or_toggles(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let selected = |harness: &Harness, cx: &VisualTestContext| {
        harness
            .panel
            .read_with(cx, |panel, _| panel.selected.clone())
    };
    assert_eq!(
        selected(&harness, cx),
        Some(project_key_of(DEMO_PROJECT_PATH)),
        "the end of the run selected the project it ran"
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_next(&menu::SelectNext, window, cx);
        panel.confirm(&menu::Confirm, window, cx);
    });
    assert_eq!(
        harness.labels(cx),
        ["Demo.Tests", "  Demo.Tests", "    SampleTests"],
        "Enter on a namespace opens it"
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_next(&menu::SelectNext, window, cx);
        panel.confirm(&menu::Confirm, window, cx);
    });
    assert_eq!(harness.labels(cx).len(), 9, "the class is open: 6 methods");
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_last(&menu::SelectLast, window, cx);
    });
    assert_eq!(
        selected(&harness, cx),
        Some(demo_method("Throws_FromNestedCall"))
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_previous(&menu::SelectPrevious, window, cx);
    });
    assert_eq!(selected(&harness, cx), Some(demo_method("Theory_OneFails")));
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_next(&menu::SelectNext, window, cx);
        panel.select_next(&menu::SelectNext, window, cx);
        assert_eq!(
            panel.selected,
            Some(demo_method("Throws_FromNestedCall")),
            "the end of the list stays on the last row"
        );
        panel.confirm(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();
    let title = harness.workspace.update_in(cx, |workspace, _, cx| {
        let panel = workspace
            .panel::<TerminalPanel>(cx)
            .expect("a terminal panel");
        panel
            .read(cx)
            .panes()
            .into_iter()
            .flat_map(|pane| pane.read(cx).items())
            .map(|item| item.tab_content_text(0, cx).to_string())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        title,
        ["Test: Throws_FromNestedCall"],
        "Enter on a test opens its result"
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_first(&menu::SelectFirst, window, cx)
    });
    assert_eq!(
        selected(&harness, cx),
        Some(project_key_of(DEMO_PROJECT_PATH))
    );
}

#[gpui::test]
async fn clicking_a_row_focuses_the_panel(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let filter_focus = harness.panel.read_with(cx, |panel, cx| {
        panel.filter_editor.read(cx).focus_handle(cx)
    });
    cx.update(|window, cx| window.focus(&filter_focus, cx));
    let is_focused = |harness: &Harness, cx: &mut VisualTestContext| {
        harness
            .panel
            .update_in(cx, |panel, window, _| panel.focus_handle.is_focused(window))
    };
    assert!(!is_focused(&harness, cx), "the filter box has the focus");
    click("test-row-1", cx);
    assert!(
        is_focused(&harness, cx),
        "a click gives the panel the focus"
    );
}

// criterion 6

#[gpui::test]
async fn the_transcript_lists_the_earlier_runs_newest_first(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            demo_run(),
            Script::printing(DEMO_LIST),
            demo_run(),
            Script::printing(DEMO_LIST),
            demo_run(),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let key = demo_method("Fails_WithExpectedActual");
    assert!(!transcript(&harness, &key, cx).contains("History"));
    for _ in 0..3 {
        harness.run_all(cx);
    }
    let text = transcript(&harness, &key, cx);
    let history: Vec<&str> = text
        .split("\nHistory\n")
        .nth(1)
        .expect("a history")
        .lines()
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        history.len(),
        2,
        "the two runs before the one shown: {history:?}"
    );
    assert!(
        history
            .iter()
            .all(|line| line.starts_with("  FAILED  ") && line.ends_with("10:41:31")),
        "{history:?}"
    );
}

// SYNTHETIC: a TRX file that is not XML, as a killed or disk-full run could leave behind.
#[gpui::test]
async fn a_run_with_an_unreadable_trx_still_reports_the_command_the_exit_code_and_the_tail(
    cx: &mut TestAppContext,
) {
    let run = Script::printing(PHONE_CONSOLE)
        .with_trx("<<< this is not a trx file")
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    assert!(!harness.is_running(cx));
    assert_eq!(harness.summary(cx).running, 0, "nothing stays running");
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("a banner stays in the panel");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.title, "The results could not be read");
        assert!(
            banner.message.contains("not valid XML"),
            "{}",
            banner.message
        );
        assert_eq!(banner.project.as_deref(), Some(TEST_PROJECT_PATH));
        assert_eq!(
            banner.exit_code,
            Some(1),
            "the banner `{}: {}` has no exit code",
            banner.title,
            banner.message
        );
        assert!(
            banner.command.is_some(),
            "the banner `{}` has no command",
            banner.title
        );
        assert!(
            !banner.tail.is_empty(),
            "the banner `{}` has no output tail",
            banner.title
        );
    });
}

#[gpui::test]
async fn a_queued_run_behind_a_listing_that_then_fails_says_why_and_launches_nothing(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_with(
        cx,
        two_test_projects_setup(vec![
            Script::printing(UNIT_LIST),
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
        ]),
    )
    .await;
    harness.open_panel(cx);
    let (building, release) = Script::printing(BROKEN_LIST_WITH_BUILD)
        .exiting_with(1)
        .until_released();
    harness.launcher.push(building);
    harness.panel.update(cx, |panel, cx| {
        panel.discover(SECOND_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    let launches = harness.launch_count();
    harness.run_selection(
        &TestRowKey::Project(SECOND_PROJECT_PATH.to_string()),
        false,
        cx,
    );
    assert_eq!(harness.queued(cx), 1);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0, "the request left the queue");
    assert_eq!(harness.launch_count(), launches, "no run was launched");
    let banners = banners_of(&harness, cx);
    assert!(
        banners
            .iter()
            .any(|(_, title, message)| title == "Nothing to run"
                && message.contains("Second")
                && message.contains("could not list")),
        "the dropped request leaves a trace: {banners:?}"
    );
}

#[gpui::test]
async fn a_queued_debug_run_without_the_adapter_leaves_a_banner_and_launches_nothing(
    cx: &mut TestAppContext,
) {
    let (harness, cx, release) = with_a_held_listing(cx).await;
    let launches = harness.launch_count();
    harness.run_selection(&phone_class(), true, cx);
    assert_eq!(harness.queued(cx), 1);
    harness.launcher.push(Script::printing(UNIT_LIST));
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    assert!(!harness.is_running(cx));
    let banners = banners_of(&harness, cx);
    assert!(
        banners
            .iter()
            .any(|(kind, title, _)| *kind == BannerKind::Error && title == "Cannot debug"),
        "{banners:?}"
    );
    assert!(
        harness.launched()[launches..].iter().all(is_listing),
        "only listings after the release"
    );
}

#[gpui::test]
async fn the_log_keeps_its_command_and_the_last_lines_when_a_run_prints_more_than_the_cap(
    cx: &mut TestAppContext,
) {
    let mut run = Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX);
    run.lines = (0..(OUTPUT_LINES + 1_500))
        .map(|line| format!("line {line}"))
        .collect();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    harness.panel.read_with(cx, |panel, _| {
        let log = panel.log_of(TEST_PROJECT_PATH).expect("a log");
        assert!(log.command.starts_with("dotnet test "), "{}", log.command);
        assert!(!log.directory.is_empty());
        assert_eq!(log.lines.len(), OUTPUT_LINES);
        assert_eq!(
            log.lines.back().map(String::as_str),
            Some(format!("line {}", OUTPUT_LINES + 1_499).as_str())
        );
        let text = panel.log_text(TEST_PROJECT_PATH).expect("the log text");
        assert!(text.starts_with("$ dotnet test ") || text.contains(&log.command));
    });
}

#[gpui::test]
async fn a_host_that_crashes_after_some_tests_reported_shows_the_crash_and_keeps_the_results(
    cx: &mut TestAppContext,
) {
    let run = Script::printing(CRASH_AFTER_PASS_RUN)
        .with_trx(CRASH_AFTER_PASS_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(CRASH_AFTER_PASS_LIST),
            run,
            Script::printing(CRASH_AFTER_PASS_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("the crash is shown");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.title, "Test host crashed");
        assert!(
            banner
                .message
                .starts_with("The active test run was aborted"),
            "{}",
            banner.message
        );
        assert_eq!(banner.exit_code, Some(1));
        assert!(!banner.tail.is_empty());
    });
    let summary = harness.summary(cx);
    assert_eq!(summary.passed, 1, "the test that finished keeps its result");
    assert_eq!(summary.running, 0);
}

#[gpui::test]
async fn run_all_asked_while_the_projects_are_listed_waits_for_every_one_of_them(
    cx: &mut TestAppContext,
) {
    let (first_listing, release) = Script::printing(UNIT_LIST).until_released();
    let (harness, cx) = setup_with(
        cx,
        two_project_setup(vec![
            first_listing,
            Script::printing(EXPLORER_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(OUTCOMES_CONSOLE)
                .with_trx(OUTCOMES_TRX)
                .exiting_with(1),
            Script::printing(UNIT_LIST),
            Script::printing(EXPLORER_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 1);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        launch_order(&harness),
        ["list", "list", "run", "run", "list", "list"],
        "both projects are listed before anything runs, then both run"
    );
    assert_eq!(harness.summary_of(TEST_PROJECT_PATH, cx).passed, 13);
    assert_eq!(harness.summary_of(SECOND_PROJECT_PATH, cx).failed, 3);
    assert_eq!(
        banner_titles(&harness, cx),
        Vec::<String>::new(),
        "no project was skipped"
    );
}

#[gpui::test]
async fn re_run_from_the_palette_acts_on_the_selected_test_while_the_pane_shows_an_output(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let tested = demo_method("Passes_AndWritesOutput");
    select(&harness, &tested, cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.show_output_of(DEMO_PROJECT_PATH.to_string(), window, cx)
    });
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    let before = runs_of(&harness).len();
    let panel_focus = harness
        .panel
        .read_with(cx, |panel, _| panel.focus_handle.clone());
    cx.update(|window, cx| window.focus(&panel_focus, cx));
    cx.dispatch_action(RerunTest);
    cx.run_until_parked();
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), before + 1);
    let filter = filter_of(runs.last().expect("a run")).expect("a filter");
    assert!(filter.contains("Passes_AndWritesOutput"), "{filter}");
}

#[gpui::test]
async fn the_transcript_of_a_project_with_a_failed_listing_carries_the_message(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNBUILT_STDOUT).exiting_with(1),
            Script::printing(DEMO_BROKEN_BUILD_RUN).exiting_with(1),
        ],
    )
    .await;
    harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, true, cx);
    });
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(TEST_PROJECT_PATH, cx), "failed");
    let message = transcript(&harness, &project_key(), cx);
    assert!(message.contains("error CS0029"), "{message}");
}

#[gpui::test]
async fn a_banner_whose_runs_log_was_replaced_no_longer_offers_show_output(
    cx: &mut TestAppContext,
) {
    let (first, release_first) = Script::printing(BROKEN_BUILD_RUN)
        .exiting_with(1)
        .until_released();
    let (second, release_second) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            first,
            second,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    harness.run_all(cx);
    release_first.send(()).ok();
    cx.run_until_parked();
    assert!(harness.is_running(cx), "the queued run started");
    assert!(
        cx.debug_bounds("banner-show-output-0").is_none(),
        "the log is the newer run's now"
    );
    assert!(cx.debug_bounds("banner-command-0").is_some());
    release_second.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn a_failed_re_list_banner_carries_the_command_the_exit_code_and_the_output(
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
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("the failure is shown");
        let command = banner.command.as_deref().expect("the listing's command");
        assert!(command.contains("--list-tests"), "{command}");
        assert_eq!(banner.exit_code, Some(1));
        assert!(!banner.tail.is_empty());
        assert_eq!(
            banner.project, None,
            "Show Output would open the run's log, not the listing's"
        );
    });
}

#[gpui::test]
async fn a_class_with_more_methods_than_the_transcript_lists_says_how_many_are_left_out(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: 250 methods of one class in the shape of `dotnet test --list-tests`.
    let mut list = String::from(
        "Test run for /w/Big.dll (.NETCoreApp,Version=v11.0)\nThe following Tests are available:\n",
    );
    for number in 0..250 {
        list.push_str(&format!("    Big.Tests.Many.Method{number:03}\n"));
    }
    let (harness, cx) = setup_open(cx, vec![Script::printing(&list)]).await;
    let text = transcript(
        &harness,
        &TestRowKey::Node {
            project: TEST_PROJECT_PATH.to_string(),
            kind: NodeKind::Class,
            qualified_name: "Big.Tests.Many".to_string(),
        },
        cx,
    );
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("NOT RUN  "))
            .count(),
        dotnet::MAX_LISTED_ROWS
    );
    assert!(text.contains("and 50 more"), "{text}");
}

// TEST STAGE round 2 (added by the tester). FAILS BECAUSE OF A PRODUCT BUG (finding: `ProjectRun::run`
// keeps only the FIRST OUTPUT_LINES lines in `output`, which `run_failure` reads, so the crash line
// at the end is lost and no banner is shown). Left failing on purpose. A host crash is read from the end of the output
// ("The active test run was aborted"). The run keeps only the first OUTPUT_LINES lines for that
// decision while the log keeps the last ones, so a run that printed more lines than the cap before
// the crash must still say the host crashed.
#[gpui::test]
async fn a_host_crash_after_more_output_than_the_cap_is_still_reported_as_a_crash(
    cx: &mut TestAppContext,
) {
    let mut run = Script::printing(CRASH_AFTER_PASS_RUN)
        .with_trx(CRASH_AFTER_PASS_TRX)
        .exiting_with(1);
    let mut lines: Vec<String> = CRASH_AFTER_PASS_RUN
        .lines()
        .take_while(|line| !line.contains("Passed Crash.Tests"))
        .map(str::to_string)
        .collect();
    lines.extend((0..(OUTPUT_LINES + 500)).map(|line| format!("  noise {line}")));
    lines.extend(
        CRASH_AFTER_PASS_RUN
            .lines()
            .skip_while(|line| !line.contains("Passed Crash.Tests"))
            .map(str::to_string),
    );
    run.lines = lines;
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(CRASH_AFTER_PASS_LIST),
            run,
            Script::printing(CRASH_AFTER_PASS_LIST),
        ],
    )
    .await;
    harness.run_all(cx);
    harness.panel.read_with(cx, |panel, _| {
        let titles: Vec<&str> = panel
            .banners
            .iter()
            .map(|banner| banner.title.as_str())
            .collect();
        assert_eq!(
            titles,
            vec!["Test host crashed"],
            "the crash line is past the first {OUTPUT_LINES} lines of the output"
        );
    });
}

// TEST STAGE round 2 (added by the tester). FAILS BECAUSE OF A PRODUCT BUG (finding: `run_failure`
// returns `None` for exit code 0, so a run whose filter matched no test is silent). Left failing on
// purpose. Real output: `dotnet test fixtures/TestsDemo/Demo.Tests --no-build --filter
// "FullyQualifiedName~Nope.Nothing" --logger "trx;LogFilePrefix=zed" --logger "console;verbosity=normal"`
// exits 0, prints "No test matches the given testcase filter ..." and writes a TRX with total="0".
// This is what the user sees after renaming a test and pressing Run before the list is read again.
const NO_MATCH_RUN: &str = include_str!("../../dotnet/fixtures/run.TestsDemo.no-match.lines.txt");
const NO_MATCH_TRX: &str = include_str!("../../dotnet/fixtures/run.TestsDemo.no-match.trx");

#[gpui::test]
async fn a_run_whose_filter_matched_no_test_says_so_instead_of_ending_silently(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            Script::printing(NO_MATCH_RUN).with_trx(NO_MATCH_TRX),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&demo_method("Passes_AndWritesOutput"), false, cx);
    assert_eq!(runs_of(&harness).len(), 1, "the run was launched");
    assert!(
        !banners_of(&harness, cx).is_empty(),
        "the user pressed Run, nothing ran, and the panel says nothing"
    );
}

// R3: Run Tests and Debug Tests of the project panel's menu.

fn run_project_tests_through_the_menu(
    harness: &Harness,
    projects: &[&str],
    debug: bool,
    cx: &mut VisualTestContext,
) {
    let projects: Vec<String> = projects.iter().map(|project| project.to_string()).collect();
    harness.workspace.update_in(cx, |workspace, window, cx| {
        run_project_tests(workspace, &projects, debug, window, cx)
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn run_project_tests_runs_through_the_panel_and_focuses_it(cx: &mut TestAppContext) {
    let scripts = vec![
        Script::printing(UNIT_LIST),
        Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
        Script::printing(UNIT_LIST),
    ];
    let (harness, cx) = setup(cx, scripts).await;
    assert_eq!(harness.launch_count(), 0, "the panel was never opened");

    run_project_tests_through_the_menu(&harness, &[TEST_PROJECT_PATH], false, cx);

    let launched = harness.launched();
    assert_eq!(
        launched.iter().map(is_run).collect::<Vec<_>>(),
        [false, true, false],
        "the panel listed the project, then ran it, then listed it again"
    );
    assert_eq!(harness.summary_of(TEST_PROJECT_PATH, cx).passed, 13);
    let focused = cx.update(|window, cx| {
        harness
            .panel
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx)
    });
    assert!(focused, "the Tests panel is the active panel afterwards");
}

#[gpui::test]
async fn run_project_tests_without_the_panel_says_so(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "a.txt": "a" }))
        .await;
    let project = Project::test(fs, [std::path::Path::new(path!("/root"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

    workspace.update_in(cx, |workspace, window, cx| {
        run_project_tests(
            workspace,
            &[TEST_PROJECT_PATH.to_string()],
            false,
            window,
            cx,
        )
    });
    cx.run_until_parked();

    assert!(crate::test_support::toast_shown(
        &workspace,
        &workspace::notifications::NotificationId::unique::<TestExplorerMissing>(),
        cx
    ));
}

#[gpui::test]
async fn run_project_tests_of_two_projects_runs_them_one_after_the_other(cx: &mut TestAppContext) {
    // Focusing the panel starts the listing of the first project; the first run goes before the
    // listing of the second, whose run waits for that listing.
    let scripts = vec![
        Script::printing(UNIT_LIST),
        Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
        Script::printing(EXPLORER_LIST),
        Script::printing(OUTCOMES_CONSOLE)
            .with_trx(OUTCOMES_TRX)
            .exiting_with(1),
        Script::printing(UNIT_LIST),
        Script::printing(EXPLORER_LIST),
    ];
    let (harness, cx) = setup_with(cx, two_project_setup(scripts)).await;

    run_project_tests_through_the_menu(
        &harness,
        &[TEST_PROJECT_PATH, SECOND_PROJECT_PATH],
        false,
        cx,
    );

    let order: Vec<(bool, String)> = harness
        .launched()
        .iter()
        .map(|invocation| (is_run(invocation), project_of(invocation)))
        .collect();
    let tests = path!("/root/tests/Tests/Tests.csproj").to_string();
    let second = path!("/root/tests/Second/Second.csproj").to_string();
    let runs: Vec<&(bool, String)> = order.iter().filter(|(run, _)| *run).collect();
    assert_eq!(
        runs.iter()
            .map(|(_, project)| project.clone())
            .collect::<Vec<_>>(),
        [tests, second],
        "the first project runs first, the second queues behind it"
    );
    assert!(!harness.is_running(cx));
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(harness.summary_of(TEST_PROJECT_PATH, cx).passed, 13);
    assert_eq!(
        harness.summary_of(SECOND_PROJECT_PATH, cx).failed,
        3,
        "each project keeps its own result"
    );
}

#[gpui::test]
async fn debug_tests_of_a_project_starts_the_debugger(cx: &mut TestAppContext) {
    let run = Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    };
    let (harness, cx) = setup(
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
    });

    run_project_tests_through_the_menu(&harness, &[TEST_PROJECT_PATH], true, cx);

    let scenarios = harness.scenarios.borrow();
    assert_eq!(scenarios.len(), 1, "one attach session for the test host");
    assert_eq!(scenarios[0].adapter.to_string(), "sharpdbg");
    assert!(
        harness
            .launched()
            .iter()
            .filter(|invocation| is_run(invocation))
            .all(|invocation| invocation.environment.contains_key("VSTEST_HOST_DEBUG")),
        "Debug sets VSTEST_HOST_DEBUG"
    );
}

#[gpui::test]
async fn repeat_run_without_edits_uses_no_build_until_source_edit(cx: &mut TestAppContext) {
    let make_run = || {
        Script {
            lines: progress_lines(PHONE_CONSOLE, 13),
            ..Script::default()
        }
        .with_trx(PHONE_TRX)
    };
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            make_run(),
            Script::printing(UNIT_LIST),
            make_run(),
            Script::printing(UNIT_LIST),
            make_run(),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;

    // 1st run builds.
    harness.run_selection(&phone_class(), false, cx);
    let launched_after_first = harness.launched();
    assert_eq!(launched_after_first.len(), 3);
    assert!(
        !launched_after_first[1]
            .arguments
            .contains(&"--no-build".to_string())
    );

    // 2nd run with no edits uses `--no-build`.
    harness.run_selection(&phone_class(), false, cx);
    let launched_after_second = harness.launched();
    assert_eq!(launched_after_second.len(), 5);
    assert!(
        launched_after_second[3]
            .arguments
            .contains(&"--no-build".to_string())
    );

    // Dirtying an opened .cs buffer invalidates `built_projects` so 3rd run builds again.
    let cs_path = harness
        .project
        .read_with(cx, |project, cx| {
            project.find_project_path(path!("tests/Tests/Utils/PhoneNumberUtilsTest.cs"), cx)
        })
        .expect("cs project path");
    let buffer = harness
        .project
        .update(cx, |project, cx| project.open_buffer(cs_path, cx))
        .await
        .expect("open cs buffer");
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edit\n")], None, cx);
    });
    cx.run_until_parked();

    harness.run_selection(&phone_class(), false, cx);
    let launched_after_edit = harness.launched();
    assert_eq!(launched_after_edit.len(), 7);
    assert!(
        !launched_after_edit[5]
            .arguments
            .contains(&"--no-build".to_string())
    );
}

#[gpui::test]
async fn edits_to_a_dirty_buffer_decorate_the_lenses_once(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let cs_path = harness
        .project
        .read_with(cx, |project, cx| {
            project.find_project_path(path!("tests/Tests/Utils/PhoneNumberUtilsTest.cs"), cx)
        })
        .expect("cs project path");
    let buffer = harness
        .project
        .update(cx, |project, cx| project.open_buffer(cs_path, cx))
        .await
        .expect("open cs buffer");
    cx.run_until_parked();
    let before = harness.panel.read_with(cx, |panel, _| panel.lens_refreshes);

    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// one\n")], None, cx));
    cx.run_until_parked();
    let after_first = harness.panel.read_with(cx, |panel, _| panel.lens_refreshes);
    assert_eq!(after_first, before + 1, "the buffer became dirty");

    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// two\n")], None, cx));
    cx.run_until_parked();
    let after_second = harness.panel.read_with(cx, |panel, _| panel.lens_refreshes);
    assert_eq!(after_second, after_first, "the buffer was dirty already");
}

#[gpui::test]
async fn fresh_assets_use_no_restore_and_netsdk1004_retries_with_full_restore(
    cx: &mut TestAppContext,
) {
    let restore_error = Script {
        lines: vec![
            "error NETSDK1004: Assets file '/root/tests/Tests/obj/project.assets.json' not found. Run a NuGet package restore to generate this file.".to_string(),
        ],
        exit_code: Some(1),
        ..Script::default()
    };
    let success_run = Script {
        lines: progress_lines(PHONE_CONSOLE, 13),
        ..Script::default()
    }
    .with_trx(PHONE_TRX);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            restore_error,
            success_run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    // Write a fresh obj/project.assets.json inside Tests/.
    let assets_path = PathBuf::from(path!("/root/tests/Tests/obj/project.assets.json"));
    harness
        .fs
        .create_dir(&PathBuf::from(path!("/root/tests/Tests/obj")))
        .await
        .unwrap();
    harness
        .fs
        .write(&assets_path, b"{}".as_slice())
        .await
        .unwrap();

    harness.run_selection(&phone_class(), false, cx);
    let launched = harness.launched();
    assert_eq!(
        launched.len(),
        4,
        "list, --no-restore attempt, full retry, relist"
    );
    assert!(launched[1].arguments.contains(&"--no-restore".to_string()));
    assert!(!launched[2].arguments.contains(&"--no-restore".to_string()));
    assert!(!launched[2].arguments.contains(&"--no-build".to_string()));
}

#[gpui::test]
async fn double_clicking_row_jumps_to_source_and_preserves_expandable_toggle_state(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let class_key = phone_class();
    let class_index = harness.panel.update_in(cx, |panel, window, cx| {
        assert!(panel.reveal(&class_key, window, cx), "class revealed");
        panel.ensure_rows(cx);
        panel
            .rows
            .iter()
            .position(|row| row.key == class_key)
            .expect("class row is visible")
    });
    cx.run_until_parked();
    let initially_expanded = harness
        .panel
        .read_with(cx, |panel, _| panel.expanded.contains(&class_key));
    let selector: &'static str = Box::leak(format!("test-row-{class_index}").into_boxed_str());
    let position = cx
        .debug_bounds(selector)
        .expect("class row bounds")
        .center();
    for click_count in [1usize, 2usize] {
        cx.simulate_event(gpui::MouseDownEvent {
            position,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count,
        });
    }
    cx.run_until_parked();
    assert_eq!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.expanded.contains(&class_key)),
        initially_expanded,
        "double-clicking an expandable class row restores its expand state"
    );
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((
            PathBuf::from(path!("/root/tests/Tests/Utils/PhoneNumberUtilsTest.cs")),
            6,
            13
        ))
    );
}

#[gpui::test]
async fn launch_run_sets_immediate_starting_log_before_process_output(cx: &mut TestAppContext) {
    let (run, release) = Script {
        lines: progress_lines(PHONE_CONSOLE, 13),
        ..Script::default()
    }
    .with_trx(PHONE_TRX)
    .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.panel.update_in(cx, |panel, window, cx| {
        let log_before = panel.log_of(TEST_PROJECT_PATH).is_some();
        assert!(!log_before);
        panel.start_run(RunRequest::Row(phone_class()), false, window, cx);
        let log = panel
            .log_of(TEST_PROJECT_PATH)
            .expect("placeholder log populated immediately");
        assert!(!log.lines.is_empty());
    });
    release.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn narrow_panel_marks_long_test_names_truncated_for_hover_tooltip(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let long_method = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: format!(
            "{PHONE_CLASS}.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"
        ),
    };
    let row_index = harness.panel.update_in(cx, |panel, window, cx| {
        assert!(
            panel.reveal(&long_method, window, cx),
            "long method revealed"
        );
        panel.ensure_rows(cx);
        panel
            .rows
            .iter()
            .position(|row| row.key == long_method)
            .expect("long method row is visible")
    });
    cx.run_until_parked();
    let truncated = harness.panel.read_with(cx, |panel, _| {
        panel.truncated_rows.borrow().get(&row_index).copied()
    });
    assert_eq!(
        truncated,
        Some(true),
        "canvas measured long method label truncation for visible row {row_index}"
    );
}

#[gpui::test]
async fn switches_solution_when_active_worktree_changes(cx: &mut TestAppContext) {
    let second_solution =
        "<Solution><Project Path=\"tests/SecondTests/SecondTests.csproj\" /></Solution>";
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness
        .fs
        .insert_tree(
            path!("/second"),
            json!({
                "Second.slnx": second_solution,
                "tests": {
                    "SecondTests": {
                        "SecondTests.csproj": TEST_PROJECT,
                        "SecondTests.cs": "public class SecondTests {}"
                    }
                }
            }),
        )
        .await;
    let second_task = harness.project.update(cx, |project, cx| {
        project.find_or_create_worktree(std::path::Path::new(path!("/second")), true, cx)
    });
    let (second_wt, _) = second_task.await.expect("add second solution worktree");
    let wt2 = second_wt.read_with(cx, |worktree, _| worktree.id());
    let wt1 = harness.project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .find(|wt| wt.read(cx).id() != wt2)
            .expect("first worktree")
            .read(cx)
            .id()
    });
    cx.run_until_parked();

    harness.panel.read_with(cx, |panel, _| {
        let solution = panel.solution.as_ref().expect("first solution loaded");
        assert_eq!(solution.worktree_id, wt1);
        assert_eq!(solution.solution_file, "App.slnx");
    });

    harness
        .launcher
        .scripts
        .lock()
        .unwrap()
        .push_back(Script::printing("<TestRun />"));
    harness.project.update(cx, |project, cx| {
        project.set_active_worktree(wt2, cx);
    });
    cx.run_until_parked();

    harness.panel.read_with(cx, |panel, _| {
        let solution = panel.solution.as_ref().expect("second solution loaded");
        assert_eq!(solution.worktree_id, wt2);
        assert_eq!(solution.solution_file, "Second.slnx");
        assert_eq!(
            solution
                .projects
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["tests/SecondTests/SecondTests.csproj"]
        );
    });

    harness
        .launcher
        .scripts
        .lock()
        .unwrap()
        .push_back(Script::printing(UNIT_LIST));
    harness.project.update(cx, |project, cx| {
        project.set_active_worktree(wt1, cx);
    });
    cx.run_until_parked();

    harness.panel.read_with(cx, |panel, _| {
        let solution = panel.solution.as_ref().expect("switched back to first");
        assert_eq!(solution.worktree_id, wt1);
        assert_eq!(solution.solution_file, "App.slnx");
    });
}

#[path = "test_source_discovery_tests.rs"]
mod source;

#[path = "result_pane_tests.rs"]
mod result;

#[gpui::test]
async fn a_deep_test_row_keeps_its_duration_inside_the_row(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    click("failed-only", cx);
    let labels = harness.labels(cx);
    let mut checked = 0;
    for index in 0..labels.len() {
        let duration_selector: &'static str =
            Box::leak(format!("test-duration-{index}").into_boxed_str());
        let row_selector: &'static str = Box::leak(format!("test-row-{index}").into_boxed_str());
        let Some(duration) = cx.debug_bounds(duration_selector) else {
            continue;
        };
        let row = cx.debug_bounds(row_selector).expect("the row is drawn");
        assert!(
            duration.right() <= row.right(),
            "{}: duration {duration:?} outside row {row:?}",
            labels[index]
        );
        checked += 1;
    }
    assert!(checked >= 2, "{labels:?}");
}

#[gpui::test]
async fn a_debug_run_whose_session_ended_by_the_user_is_stopped_not_crashed(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (held, release) = Script::printing(CRASH_AFTER_PASS_RUN)
        .with_trx(CRASH_AFTER_PASS_TRX)
        .exiting_with(1)
        .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(CRASH_AFTER_PASS_LIST),
            held,
            Script::printing(CRASH_AFTER_PASS_LIST),
        ],
    )
    .await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(RunRequest::All, true, window, cx);
    });
    cx.run_until_parked();
    assert!(harness.is_running(cx));
    harness
        .panel
        .update(cx, |panel, cx| panel.on_debug_session_ended(7, cx));
    release.send(()).ok();
    cx.run_until_parked();
    assert!(!harness.is_running(cx));
    assert_eq!(harness.last_error(cx), None);
    assert_eq!(harness.banner_kind(cx), Some(BannerKind::Info));
    let summary = harness.summary(cx);
    assert_eq!(summary.running, 0);
}

#[gpui::test]
async fn a_debug_run_whose_host_died_without_the_session_ending_still_shows_the_crash(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script::printing(CRASH_AFTER_PASS_RUN)
        .with_trx(CRASH_AFTER_PASS_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(CRASH_AFTER_PASS_LIST),
            run,
            Script::printing(CRASH_AFTER_PASS_LIST),
        ],
    )
    .await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(RunRequest::All, true, window, cx);
    });
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        let banner = panel.banners.last().expect("the crash is shown");
        assert_eq!(banner.title, "Test host crashed");
    });
}
