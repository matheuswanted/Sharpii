use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::{Mutex, atomic::AtomicUsize},
};

use anyhow::{anyhow, bail};
use dotnet::{FrameGroup, Summary};
use fs::FakeFs;
use futures::channel::oneshot;
use gpui::{TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use serde_json::json;
use settings::SettingsStore;
use task::DebugScenario;
use util::path;
use workspace::{AppState, Item as _, MultiWorkspace};

use super::*;
use crate::{
    solution_view::{SolutionChoice, SolutionView},
    test_details::DetailsTab,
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
const DEMO_SOURCE_PATH: &str = path!(
    "/Users/matheussantos/Projects/zed-dotnet-plan/fixtures/TestsDemo/Demo.Tests/SampleTests.cs"
);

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
    csharp: source::CSharp,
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
    harness.panel.update(cx, |panel, cx| {
        panel.select(TestRowKey::Project(TEST_PROJECT_PATH.to_string()), cx);
        let data = panel
            .details_data(&DetailsTarget::Row(project_key()))
            .expect("the project row has details");
        let message = data.message.expect("the failure text");
        assert!(message.contains("error CS0029"), "{message}");
    });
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
        let data = panel
            .details_data(&DetailsTarget::Row(explorer_method()))
            .expect("the test has details");
        assert!(data.duration.is_some());
        assert_eq!(
            data.message.as_deref(),
            Some("Assert.Equal() Failure: Values differ\nExpected: 1\nActual:   2")
        );
        assert!(
            data.stdout
                .as_deref()
                .is_some_and(|text| text.contains("line one of captured output")),
            "{:?}",
            data.stdout
        );
        let users: Vec<_> = data
            .frames
            .iter()
            .filter_map(|group| match group {
                FrameGroup::User(frame) => frame.location.as_ref(),
                FrameGroup::Hidden(_) => None,
            })
            .collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].line, 16);
        assert!(
            data.frames
                .iter()
                .any(|group| matches!(group, FrameGroup::Hidden(_)))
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
            .details_data(&DetailsTarget::Row(explorer_method()))
            .expect("the test has details")
            .frames
            .into_iter()
            .find_map(|group| match group {
                FrameGroup::User(frame) => frame.location,
                FrameGroup::Hidden(_) => None,
            })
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
        panel.select(method.clone(), cx);
        let data = panel
            .details_data(&DetailsTarget::Row(method))
            .expect("the test has details");
        assert!(data.duration.is_some(), "a passed test is not blank");
        assert_eq!(data.summary.state(), TestState::Passed);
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
async fn opening_details_in_a_tab_shows_one_tab_per_row_and_follows_the_panel(
    cx: &mut TestAppContext,
) {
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
    let open = |harness: &Harness, key: TestRowKey, cx: &mut VisualTestContext| {
        harness.panel.update_in(cx, |panel, window, cx| {
            panel.select(key, cx);
            panel.open_details_in_tab(&OpenDetailsInTab, window, cx);
        });
        cx.run_until_parked();
    };
    let tab_count = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.workspace.update_in(cx, |workspace, _, cx| {
            workspace
                .active_pane()
                .read(cx)
                .items_of_type::<crate::test_details::TestDetailsView>()
                .count()
        })
    };
    open(&harness, explorer_method(), cx);
    assert_eq!(tab_count(&harness, cx), 1);
    open(&harness, explorer_method(), cx);
    assert_eq!(
        tab_count(&harness, cx),
        1,
        "the same row shows the same tab"
    );
    open(&harness, project_key(), cx);
    assert_eq!(tab_count(&harness, cx), 2);
    let title = harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace
            .active_item(cx)
            .map(|item| item.tab_content_text(0, cx).to_string())
    });
    assert_eq!(title.as_deref(), Some("Tests: Tests"));
    // The tab renders without a panic.
    cx.run_until_parked();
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

fn demo_data(harness: &Harness, key: &TestRowKey, cx: &VisualTestContext) -> DetailsData {
    harness.panel.read_with(cx, |panel, _| {
        panel
            .details_data(&DetailsTarget::Row(key.clone()))
            .expect("the row has details")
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

fn inline_details(harness: &Harness, cx: &VisualTestContext) -> Entity<TestDetailsView> {
    harness
        .panel
        .read_with(cx, |panel, _| panel.details.clone())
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
    harness
        .panel
        .update(cx, |panel, cx| panel.select(key.clone(), cx));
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
    harness.panel.read_with(cx, |panel, cx| {
        assert_eq!(
            panel.details_target,
            Some(DetailsTarget::Output(DEMO_PROJECT_PATH.to_string()))
        );
        assert_eq!(
            panel.target_title(&DetailsTarget::Output(DEMO_PROJECT_PATH.to_string())),
            "Output: Demo.Tests"
        );
        let log = panel.log_of(DEMO_PROJECT_PATH).expect("a log");
        assert!(log.command.starts_with("dotnet test "), "{}", log.command);
        assert_eq!(log.directory, path!("/root/Demo.Tests"));
        assert_eq!(log.exit_code, Some(Some(1)));
        assert!(log.lines.iter().any(|line| line.contains("Failed ")));
        let _ = cx;
    });
    assert!(
        cx.debug_bounds("output-header").is_some(),
        "the output is drawn"
    );
    // Copy puts the whole log on the clipboard.
    let view = inline_details(&harness, cx);
    view.update(cx, |view, cx| view.copy_output(cx));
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
            panel.details_target,
            Some(DetailsTarget::Output(TEST_PROJECT_PATH.to_string()))
        );
    });
    // Nothing was selected by the button: the output is a target of its own.
    assert_eq!(
        inline_details(&harness, cx).read_with(cx, |view, _| view.target().clone()),
        DetailsTarget::Output(TEST_PROJECT_PATH.to_string())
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
        assert_eq!(panel.details_target, Some(target.clone()));
        assert_eq!(panel.target_title(&target), "Output: Second");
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
async fn details_data_of_a_failed_assertion_has_expected_actual_folded_frames_and_output(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let data = demo_data(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    assert_eq!(data.title, "Test: Fails_WithExpectedActual");
    assert_eq!(data.summary.state(), TestState::Failed);
    assert_eq!(data.started.as_deref(), Some("10:41:31"));
    assert_eq!(data.duration.map(|duration| duration.as_millis()), Some(1));
    let pair = data.expected_actual.as_ref().expect("a diff");
    assert_eq!(
        (pair.expected.as_str(), pair.actual.as_str()),
        ("hello there", "hello world")
    );
    assert_eq!(data.stdout.as_deref(), Some("about to fail"));
    let shape: Vec<String> = data
        .frames
        .iter()
        .map(|group| match group {
            FrameGroup::User(frame) => format!(
                "user line {}",
                frame.location.as_ref().map_or(0, |location| location.line)
            ),
            FrameGroup::Hidden(frames) => format!("hidden {}", frames.len()),
        })
        .collect();
    assert_eq!(shape, ["hidden 9", "user line 21", "hidden 2"]);
    assert!(data.can_run && data.has_source && !data.is_group);

    let nested = demo_data(&harness, &demo_method("Throws_FromNestedCall"), cx);
    assert!(nested.expected_actual.is_none(), "plain text");
    let users = nested
        .frames
        .iter()
        .filter(|group| matches!(group, FrameGroup::User(_)))
        .count();
    assert_eq!(users, 3);
    let passing = demo_data(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    assert_eq!(passing.stdout.as_deref(), Some("hello from a passing test"));
    assert!(passing.message.is_none());
}

#[gpui::test]
async fn details_data_of_a_theory_method_lists_its_rows_with_their_own_state(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let data = demo_data(&harness, &demo_method("Theory_OneFails"), cx);
    assert!(data.is_group);
    let rows: Vec<(String, TestState)> = data
        .rows
        .iter()
        .map(|row| (row.label.clone(), row.summary.state()))
        .collect();
    assert_eq!(
        rows,
        [
            ("(a: 2, b: 3)".to_string(), TestState::Failed),
            ("(a: 1, b: 1)".to_string(), TestState::Passed),
        ],
        "the failed row comes first"
    );
    assert!(data.rows[0].duration.is_some());
    assert_eq!(data.summary.describe(), "1 passed, 1 failed, 2 total");
    assert!(data.message.is_none());
    let row = demo_data(
        &harness,
        &demo_key(
            NodeKind::Row,
            "Demo.Tests.SampleTests.Theory_OneFails(a: 2, b: 3)",
        ),
        cx,
    );
    assert_eq!(row.title, "Test: Theory_OneFails(a: 2, b: 3)");
    let pair = row.expected_actual.expect("FluentAssertions one-liner");
    assert_eq!((pair.expected.as_str(), pair.actual.as_str()), ("3", "2"));
}

#[gpui::test]
async fn details_data_of_a_class_lists_its_methods_failed_first(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let data = demo_data(&harness, &demo_class(), cx);
    assert!(data.is_group);
    let labels: Vec<&str> = data.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Fails_WithExpectedActual",
            "Theory_OneFails",
            "Throws_FromNestedCall",
            "Passes_AndWritesOutput",
            "Skipped_Test",
            "Slow_Test",
        ]
    );
    assert_eq!(data.title, "Tests: SampleTests");
    let namespace = demo_data(&harness, &demo_key(NodeKind::Namespace, "Demo.Tests"), cx);
    assert!(!namespace.has_source, "a namespace has no source");
    let project = demo_data(&harness, &project_key_of(DEMO_PROJECT_PATH), cx);
    assert!(project.has_source, "a project opens its csproj");
    assert_eq!(project.title, "Tests: Demo.Tests");
}

fn project_key_of(path: &str) -> TestRowKey {
    TestRowKey::Project(path.to_string())
}

#[gpui::test]
async fn the_details_view_draws_for_a_leaf_and_a_group_row(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    for selector in [
        "details-header",
        "details-diff",
        "details-frame-1",
        "details-hidden-frames-0",
        "details-open-in-tab",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector} is drawn");
    }
    // Unfolding the hidden frames and the message toggle do not panic.
    click("details-hidden-frames-0", cx);
    click("details-message", cx);

    select(&harness, &demo_class(), cx);
    assert!(
        cx.debug_bounds("detail-row-0").is_some(),
        "the methods are listed"
    );
    assert!(cx.debug_bounds("details-diff").is_none());

    // A row that a new list removed: the muted line, no controls, in the panel and in a tab.
    let gone_test = demo_method("Gone");
    select(&harness, &gone_test, cx);
    assert!(cx.debug_bounds("details-header").is_none());
    let gone_group = demo_key(NodeKind::Class, "Gone.Class");
    for key in [gone_test.clone(), gone_group] {
        harness.panel.update_in(cx, |panel, window, cx| {
            panel.select(key.clone(), cx);
            panel.open_details_in_tab(&OpenDetailsInTab, window, cx);
        });
        cx.run_until_parked();
    }
    let titles: Vec<String> = harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace
            .active_pane()
            .read(cx)
            .items_of_type::<TestDetailsView>()
            .map(|view| view.read(cx).tab_content_text(0, cx).to_string())
            .collect()
    });
    assert_eq!(
        titles,
        ["Test: Gone", "Tests: Class"],
        "titles come from the key"
    );
    assert!(cx.debug_bounds("details-header").is_none());
}

#[gpui::test]
async fn rerun_and_debug_in_the_details_start_the_same_request_as_the_menu(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx) = demo_after_a_run(cx).await;
    let key = demo_method("Passes_AndWritesOutput");
    select(&harness, &key, cx);
    let view = inline_details(&harness, cx);
    for _ in 0..3 {
        harness.launcher.push(demo_run());
        harness.launcher.push(Script::printing(DEMO_LIST));
    }
    view.update_in(cx, |view, window, cx| view.rerun(false, window, cx));
    cx.run_until_parked();
    harness.run_selection(&key, false, cx);
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), 3);
    assert!(filter_of(&runs[1]).is_some());
    assert_eq!(
        filter_of(&runs[1]),
        filter_of(&runs[2]),
        "the details ask for what the menu asks for"
    );
    view.update_in(cx, |view, window, cx| view.rerun(true, window, cx));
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
async fn details_actions_in_a_tab_run_the_tabs_test_not_the_panels_selection(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let tested = demo_method("Fails_WithExpectedActual");
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select(tested.clone(), cx);
        panel.open_details_in_tab(&OpenDetailsInTab, window, cx);
    });
    cx.run_until_parked();
    // The panel moves on to another test.
    select(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    let tab = harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace
            .active_pane()
            .read(cx)
            .items_of_type::<TestDetailsView>()
            .find(|view| view.read(cx).target() == &DetailsTarget::Row(tested.clone()))
            .expect("the tab of the first test")
    });
    let launches = runs_of(&harness).len();
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    tab.update_in(cx, |view, window, cx| {
        view.rerun(false, window, cx);
    });
    cx.run_until_parked();
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), launches + 1);
    let filter = filter_of(runs.last().unwrap()).expect("a filter");
    assert!(filter.contains("Fails_WithExpectedActual"), "{filter}");
    assert!(!filter.contains("Passes_AndWritesOutput"), "{filter}");
    tab.update(cx, |view, cx| view.copy_message(cx));
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert!(
        copied
            .as_deref()
            .is_some_and(|text| text.starts_with("Expected actual to be the same string")),
        "{copied:?}"
    );
}

#[gpui::test]
async fn details_actions_run_once_whether_the_focus_is_in_the_list_or_in_the_details(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    for _ in 0..2 {
        harness.launcher.push(demo_run());
        harness.launcher.push(Script::printing(DEMO_LIST));
    }
    let before = runs_of(&harness).len();

    let panel_focus = harness
        .panel
        .read_with(cx, |panel, _| panel.focus_handle.clone());
    cx.update(|window, cx| window.focus(&panel_focus, cx));
    cx.dispatch_action(RerunTest);
    cx.run_until_parked();
    assert_eq!(
        runs_of(&harness).len(),
        before + 1,
        "focus in the list: the panel forwards the action once"
    );

    let details_focus =
        inline_details(&harness, cx).read_with(cx, |view, cx| view.focus_handle(cx));
    cx.update(|window, cx| window.focus(&details_focus, cx));
    cx.dispatch_action(RerunTest);
    cx.run_until_parked();
    assert_eq!(
        runs_of(&harness).len(),
        before + 2,
        "focus in the details: the view handles it once"
    );
}

#[gpui::test]
async fn go_to_source_in_the_details_opens_the_file(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_class(), cx);
    let view = inline_details(&harness, cx);
    view.update_in(cx, |view, window, cx| view.go_to_source(window, cx));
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
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    let view = inline_details(&harness, cx);
    let clipboard = |cx: &mut VisualTestContext| {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .expect("something was copied")
    };
    view.update(cx, |view, cx| view.copy_message(cx));
    let message = clipboard(cx);
    assert!(
        message.starts_with("Expected actual to be the same string"),
        "{message}"
    );
    view.update(cx, |view, cx| view.copy_stack(cx));
    let stack = clipboard(cx);
    assert!(stack.starts_with("at FluentAssertions."), "{stack}");
    assert!(
        stack.contains("SampleTests.Fails_WithExpectedActual()"),
        "{stack}"
    );
    view.update(cx, |view, cx| view.copy_output(cx));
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
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select_next(&menu::SelectNext, window, cx)
    });
    assert_eq!(
        selected(&harness, cx),
        Some(project_key_of(DEMO_PROJECT_PATH))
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
    let titles: Vec<String> = harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace
            .active_pane()
            .read(cx)
            .items_of_type::<TestDetailsView>()
            .map(|view| view.read(cx).tab_content_text(0, cx).to_string())
            .collect()
    });
    assert_eq!(
        titles,
        ["Test: Throws_FromNestedCall"],
        "Enter on a test opens a tab"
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
async fn the_history_tab_lists_the_last_runs_newest_first(cx: &mut TestAppContext) {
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
    assert!(demo_data(&harness, &key, cx).history.is_empty());
    for _ in 0..3 {
        harness.run_all(cx);
    }
    let history = demo_data(&harness, &key, cx).history;
    assert_eq!(history.len(), 3);
    assert!(history.iter().all(|entry| entry.state == TestState::Failed));
    assert!(
        history
            .iter()
            .all(|entry| entry.started.as_deref() == Some("10:41:31"))
    );
    // The details view draws its History tab without a panic.
    select(&harness, &key, cx);
    let view = inline_details(&harness, cx);
    view.update(cx, |view, cx| {
        view.set_tab(DetailsTab::History, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        DetailsTab::History
    );
}

#[gpui::test]
async fn clicking_a_user_frame_in_the_details_opens_the_file_at_the_line(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness
        .fs
        .insert_tree(
            Path::new(DEMO_SOURCE_PATH).parent().unwrap(),
            json!({ "SampleTests.cs": DEMO_SOURCE }),
        )
        .await;
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    click("details-frame-1", cx);
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((PathBuf::from(DEMO_SOURCE_PATH), 20, 0)),
        "line 21 of SampleTests.cs"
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
async fn clicking_a_frame_whose_file_is_missing_says_so_and_opens_no_editor(
    cx: &mut TestAppContext,
) {
    // The TestsDemo source is not in the file system of this test.
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    click("details-frame-1", cx);
    assert_eq!(cursor_of_active_editor(&harness, cx), None);
    assert_eq!(
        banners_of(&harness, cx),
        [(
            BannerKind::Warning,
            "Source file not found".to_string(),
            DEMO_SOURCE_PATH.to_string()
        )]
    );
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
async fn clicking_a_row_of_a_groups_details_selects_it_inline_and_in_a_tab(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    // A class lists its methods and a theory method lists its rows: both are group details.
    for group in [demo_class(), demo_method("Theory_OneFails")] {
        select(&harness, &group, cx);
        click("detail-row-0", cx);
        let selected = harness
            .panel
            .read_with(cx, |panel, _| panel.selected.clone());
        assert_ne!(
            selected,
            Some(group),
            "the clicked row became the selection"
        );
        assert_eq!(
            inline_details(&harness, cx).read_with(cx, |view, _| view.target().clone()),
            DetailsTarget::Row(selected.expect("a selection"))
        );
    }

    select(&harness, &demo_class(), cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.open_details_in_tab(&OpenDetailsInTab, window, cx)
    });
    cx.run_until_parked();
    // The tab and the inline view show the same class; the click is delivered to the tab.
    click("detail-row-0", cx);
    cx.run_until_parked();
    assert_ne!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.selected.clone()),
        Some(demo_class())
    );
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
async fn re_run_from_the_palette_acts_on_the_selected_test_while_the_details_show_an_output(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let tested = demo_method("Passes_AndWritesOutput");
    select(&harness, &tested, cx);
    harness.panel.update(cx, |panel, cx| {
        panel.show_output_of(DEMO_PROJECT_PATH.to_string(), cx)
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
async fn details_data_of_a_project_with_a_failed_listing_carries_the_message(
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
    let data = harness.panel.read_with(cx, |panel, _| {
        panel
            .details_data(&DetailsTarget::Row(TestRowKey::Project(
                TEST_PROJECT_PATH.to_string(),
            )))
            .expect("the project has details")
    });
    assert!(data.is_group);
    assert!(data.rows.is_empty());
    let message = data.message.expect("the failure of the listing");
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
async fn a_class_with_more_methods_than_the_list_holds_says_how_many_are_left_out(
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
    let data = harness.panel.read_with(cx, |panel, _| {
        panel
            .details_data(&DetailsTarget::Row(TestRowKey::Node {
                project: TEST_PROJECT_PATH.to_string(),
                kind: NodeKind::Class,
                qualified_name: "Big.Tests.Many".to_string(),
            }))
            .expect("the class has details")
    });
    assert_eq!(data.rows.len(), crate::test_details::MAX_DETAIL_ROWS);
    assert_eq!(data.hidden_rows, 50);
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

// A line of build output is far wider than the panel. It must stay on one row, at the height of a
// short line, instead of wrapping over the rows below it.
#[gpui::test]
async fn a_long_line_of_output_stays_on_one_row(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.panel.update(cx, |panel, cx| {
        let log = panel
            .project_mut(DEMO_PROJECT_PATH)
            .and_then(|entry| entry.log.as_mut())
            .expect("a log");
        log.lines = VecDeque::from([
            format!(
                "/Users/someone/{}/Broken.cs(12,5): error CS1002: ; expected [{}]",
                "x/".repeat(120),
                "y".repeat(80)
            ),
            "short".to_string(),
        ]);
        cx.notify();
    });
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.show_output(&ShowOutput, window, cx)
    });
    cx.run_until_parked();
    let long = cx
        .debug_bounds(Box::leak(format!("output-line-{}", 0).into_boxed_str()))
        .expect("the long line is drawn");
    let short = cx
        .debug_bounds(Box::leak(format!("output-line-{}", 1).into_boxed_str()))
        .expect("the short line is drawn");
    assert_eq!(long.size.height, short.size.height, "the long line wrapped");
    let panel_bounds = cx
        .debug_bounds("output-header")
        .expect("the header is drawn");
    assert!(
        long.size.width <= panel_bounds.size.width,
        "the long line is wider than the panel: {:?} vs {:?}",
        long.size.width,
        panel_bounds.size.width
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

#[path = "test_source_discovery_tests.rs"]
mod source;
