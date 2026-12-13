use std::{
    cell::RefCell,
    collections::VecDeque,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, Result, anyhow, bail};
use dotnet::{BuildCommand, build_command_arguments};
use fs::{FakeFs, Fs as _};
use futures::{StreamExt as _, channel::oneshot};
use gpui::{App, AppContext as _, Entity, TestAppContext, VisualTestContext};
use language::{
    Buffer, DiagnosticSourceKind, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher,
};
use lsp::LanguageServerId;
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use text::Point;
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    build_problems::{
        BUILD_SERVER_ID, BuildAction, BuildProgress, BuildProject, BuildResult, BuildSolution,
        BuildTarget, ClearBuildProblems, FilterDirectory, RebuildSolution, Restore, RunBuildAction,
        ShownToasts, TestProblems,
    },
    test_runner::{DotnetInvocation, ProcessEvent, ProcessLauncher, RunningProcess, TestLauncher},
    test_support::toast_shown,
};

// Real: `dotnet build Sample.slnx -nologo -v q -tl:off --no-incremental` on a two-project solution
// (Lib targets net10.0 and net11.0; 2 errors, 2 warnings in Lib/Greeter.cs), the syntax project and
// the project with a package no source has. Sources: zed-dotnet-plan/design/fixtures/W7/
// sample-build.log, sample-syntax-build.log, sample-restore-error-build.log, no-project-build.log.
// The paths of the sample solution are rewritten to /root with `rooted`.
const SAMPLE: &str = include_str!("../../dotnet/fixtures/build.sample.log");
const SYNTAX: &str = include_str!("../../dotnet/fixtures/build.syntax.log");
const RESTORE_ERROR: &str = include_str!("../../dotnet/fixtures/build.restore-error.log");
const NO_PROJECT: &str = include_str!("../../dotnet/fixtures/build.no-project.log");
// Real: `dotnet build` of a project with `<TargetFramework>net99.0</TargetFramework>`: one error
// located in an SDK `.targets` file outside every worktree. Source:
// zed-dotnet-plan/reports/W7-scrutiny/sdkerr/build.log. Its project is rewritten to
// /root/Lib/Lib.csproj with `sdk_error`.
const SDK_ERROR: &str = include_str!("../../dotnet/fixtures/build.sdk-error.log");
const SDK_ERROR_PROJECT: &str =
    "/Users/matheussantos/Projects/zed-dotnet-plan/reports/W7-scrutiny/sdkerr/Bad/Bad.csproj";
const SAMPLE_ROOT: &str = "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/W7/sample";

const GREETER: &str = "/root/Lib/Greeter.cs";
const PROGRAM: &str = "/root/Syntax/Program.cs";

fn rooted(text: &str) -> String {
    text.replace(SAMPLE_ROOT, "/root")
}

// Real: the ten steps of the scratch solution `design/proof/R3/sample` (App -> Lib -> Core, Multi
// with net10.0;net11.0): `dotnet build Sample.slnx -nologo -v m -tl:off`, one edit per step, with
// the json of what the build rewrote. Sources: zed-dotnet-plan/design/fixtures/R3/scenarios/s0..s9.
const R3_STEPS: [(&str, &str); 10] = [
    (
        include_str!("../../dotnet/fixtures/build.sample.s0.log"),
        include_str!("../../dotnet/fixtures/build.sample.s0.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s1.log"),
        include_str!("../../dotnet/fixtures/build.sample.s1.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s2.log"),
        include_str!("../../dotnet/fixtures/build.sample.s2.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s3.log"),
        include_str!("../../dotnet/fixtures/build.sample.s3.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s4.log"),
        include_str!("../../dotnet/fixtures/build.sample.s4.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s5.log"),
        include_str!("../../dotnet/fixtures/build.sample.s5.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s6.log"),
        include_str!("../../dotnet/fixtures/build.sample.s6.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s7.log"),
        include_str!("../../dotnet/fixtures/build.sample.s7.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s8.log"),
        include_str!("../../dotnet/fixtures/build.sample.s8.json"),
    ),
    (
        include_str!("../../dotnet/fixtures/build.sample.s9.log"),
        include_str!("../../dotnet/fixtures/build.sample.s9.json"),
    ),
];
const R3_SAMPLE_ROOT: &str = "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/R3/sample";

fn r3_rooted(text: &str) -> String {
    text.replace(R3_SAMPLE_ROOT, "/root")
}

/// SYNTHETIC tree of the scratch solution: the four projects, a source file at every position
/// the logs name, and the dlls the builds name.
fn sample_tree() -> serde_json::Value {
    json!({
        "App.slnx": "<Solution><Project Path=\"App/App.csproj\" /><Project Path=\"Lib/Lib.csproj\" /><Project Path=\"Core/Core.csproj\" /><Project Path=\"Multi/Multi.csproj\" /></Solution>",
        "App": { "App.csproj": "<Project />\n", "bin": { "Debug": { "net11.0": { "App.dll": "dll" } } } },
        "Lib": {
            "Lib.csproj": "<Project />\n",
            "Util.cs": source_text(),
            "bin": { "Debug": { "net11.0": { "Lib.dll": "dll" } } },
        },
        "Core": {
            "Core.csproj": "<Project />\n",
            "Shape.cs": source_text(),
            "bin": { "Debug": { "net11.0": { "Core.dll": "dll" } } },
        },
        "Multi": {
            "Multi.csproj": "<Project />\n",
            "Thing.cs": source_text(),
            "bin": { "Debug": {
                "net10.0": { "Multi.dll": "dll" },
                "net11.0": { "Multi.dll": "dll" },
            } },
        },
    })
}

const LIB_DLL: &str = "/root/Lib/bin/Debug/net11.0/Lib.dll";
const UTIL: &str = "/root/Lib/Util.cs";

/// SYNTHETIC source text: every line is 43 characters, so every position of the real logs (the
/// widest is column 27 on line 11) lies inside the file and survives clipping.
fn source_text() -> String {
    (0..14)
        .map(|line| format!("//{line:02} {}\n", "x".repeat(38)))
        .collect()
}

/// SYNTHETIC tree shaped like the sample solution of the logs, plus a gitignored `obj/gen.g.cs`, a
/// file outside every project and a second, non-.NET root.
fn tree() -> serde_json::Value {
    json!({
        ".gitignore": "obj/\nbin/\n*.g.cs\n",
        "App.slnx": "<Solution><Project Path=\"Lib/Lib.csproj\" /></Solution>",
        "Lib": {
            "Lib.csproj": "<Project />\n",
            "Greeter.cs": source_text(),
            "Generated.g.cs": source_text(),
        },
        "Syntax": { "Syntax.csproj": "<Project />\n", "Program.cs": source_text() },
        "Broken": { "Broken.csproj": "<Project />\n" },
        "Loose": { "Loose.cs": source_text() },
        "obj": { "gen.g.cs": source_text() },
    })
}

struct Script {
    lines: Vec<String>,
    exit_code: Option<i32>,
    release: Option<oneshot::Receiver<()>>,
    fail_to_start: bool,
    /// Files the process rewrites while it runs: after the start stat and before the end stat,
    /// like the dlls of the projects a build compiles.
    touch: Vec<String>,
    /// Files the process recreates with a given mtime, like MSBuild's obj -> bin copy.
    restore: Vec<(String, SystemTime)>,
}

impl Script {
    fn of(text: &str, exit_code: i32) -> Script {
        Script {
            lines: text.lines().map(str::to_string).collect(),
            exit_code: Some(exit_code),
            release: None,
            fail_to_start: false,
            touch: Vec::new(),
            restore: Vec::new(),
        }
    }

    /// The failed build of the sample solution: 2 errors and 2 warnings in `Lib/Greeter.cs`.
    fn sample() -> Script {
        Script::of(&rooted(SAMPLE), 1)
    }

    /// The sample build and the syntax build in one log: `Lib/Greeter.cs` and `Syntax/Program.cs`.
    fn both() -> Script {
        Script::of(&format!("{}\n{}", rooted(SAMPLE), rooted(SYNTAX)), 1)
    }

    fn clean() -> Script {
        Script::of("", 0)
    }

    fn held(mut self) -> (Script, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        self.release = Some(receiver);
        (self, sender)
    }

    fn touching(mut self, paths: &[&str]) -> Script {
        self.touch = paths.iter().map(|path| path.to_string()).collect();
        self
    }

    /// Step `step` of the scratch solution (real `dotnet build -v m` output, one edit per step).
    /// `touch` is every dll the real build rewrote (`dll_mtime_changed`), under /root.
    fn step(step: usize) -> Script {
        let (log, json) = R3_STEPS[step];
        let value: serde_json::Value = serde_json::from_str(json).expect("a scenario json");
        let exit_code = value["exit"].as_i64().expect("an exit code") as i32;
        let mut script = Script::of(&r3_rooted(log), exit_code);
        script.touch = value["dll_mtime_changed"]
            .as_array()
            .expect("dll_mtime_changed")
            .iter()
            .filter_map(|path| path.as_str())
            .map(|path| format!("/root/{path}"))
            .collect();
        script
    }

    /// The same step as a full rebuild: it writes every output.
    fn rebuilding(step: usize) -> Script {
        let mut script = Script::step(step);
        script.touch = script
            .lines
            .iter()
            .filter_map(|line| {
                line.trim()
                    .split_once(" -> ")
                    .map(|(_, path)| path.to_string())
            })
            .collect();
        script
    }

    fn failing_to_start() -> Script {
        Script {
            fail_to_start: true,
            ..Script::of("", 0)
        }
    }
}

struct ScriptedLauncher {
    scripts: Mutex<VecDeque<Script>>,
    launched: Mutex<Vec<DotnetInvocation>>,
    /// The text of a solution filter at the time `dotnet` was started with it.
    filters: Mutex<Vec<(PathBuf, String)>>,
    kills: Arc<AtomicUsize>,
    fs: Arc<FakeFs>,
}

impl ProcessLauncher for ScriptedLauncher {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        if let Some(filter) = invocation
            .arguments
            .get(1)
            .filter(|argument| argument.ends_with(".slnf"))
        {
            self.filters.lock().map_err(|_| anyhow!("poisoned"))?.push((
                PathBuf::from(filter),
                std::fs::read_to_string(filter).unwrap_or_default(),
            ));
        }
        self.launched
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(invocation);
        let script = self
            .scripts
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .pop_front()
            .context("no script for this launch")?;
        if script.fail_to_start {
            bail!("could not start dotnet: No such file or directory");
        }
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, mut kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        let kills = self.kills.clone();
        let fs = self.fs.clone();
        cx.background_spawn(async move {
            for path in &script.touch {
                fs.touch_path(path).await;
            }
            for (path, mtime) in &script.restore {
                let resume = fs.get_and_increment_mtime();
                fs.set_next_mtime(*mtime);
                fs.insert_file(path, b"dll".to_vec()).await;
                fs.set_next_mtime(resume.timestamp_for_user());
            }
            for line in script.lines {
                events_sender.unbounded_send(ProcessEvent::Line(line)).ok();
            }
            let mut exit_code = script.exit_code;
            if let Some(release) = script.release {
                let released = async {
                    release.await.ok();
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

struct Harness {
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    fs: Arc<FakeFs>,
    launcher: Arc<ScriptedLauncher>,
}

/// The production wiring: `build_problems::init` before the workspace exists, so that
/// `observe_new` creates the entities, and a scripted launcher in place of `dotnet`.
async fn setup(cx: &mut TestAppContext, scripts: Vec<Script>) -> (Harness, &mut VisualTestContext) {
    setup_tree(cx, tree(), scripts).await
}

async fn setup_tree(
    cx: &mut TestAppContext,
    root_tree: serde_json::Value,
    scripts: Vec<Script>,
) -> (Harness, &mut VisualTestContext) {
    let fs = FakeFs::new(cx.executor());
    let launcher = Arc::new(ScriptedLauncher {
        scripts: Mutex::new(scripts.into()),
        launched: Mutex::default(),
        filters: Mutex::default(),
        kills: Arc::default(),
        fs: fs.clone(),
    });
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        diagnostics::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(TestLauncher(launcher.clone()));
        crate::build_problems::init(cx);
    });
    fs.insert_tree("/root", root_tree).await;
    fs.insert_tree("/plain", json!({ "notes.txt": "not a .NET folder" }))
        .await;
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (
        Harness {
            workspace,
            project,
            fs,
            launcher,
        },
        cx,
    )
}

impl Harness {
    fn launched(&self) -> Vec<DotnetInvocation> {
        self.launcher
            .launched
            .lock()
            .expect("the launch record is not poisoned")
            .clone()
    }

    fn kills(&self) -> usize {
        self.launcher.kills.load(Ordering::SeqCst)
    }

    fn build(&self, cx: &mut VisualTestContext) {
        cx.dispatch_action(BuildSolution);
        cx.run_until_parked();
    }

    fn rebuild(&self, cx: &mut VisualTestContext) {
        cx.dispatch_action(RebuildSolution);
        cx.run_until_parked();
    }

    /// What a context menu entry does.
    fn run(&self, action: BuildAction, target: BuildTarget, cx: &mut VisualTestContext) {
        cx.dispatch_action(RunBuildAction { action, target });
        cx.run_until_parked();
    }

    /// The raw diagnostics the next merge starts from, as `file code line`.
    fn known(&self, cx: &VisualTestContext) -> Vec<String> {
        let problems = cx.read(|cx| cx.global::<TestProblems>().0[0].clone());
        let mut known: Vec<String> = problems.read_with(cx, |problems, _| {
            problems
                .known()
                .iter()
                .map(|diagnostic| {
                    format!(
                        "{} {} {}",
                        diagnostic.file,
                        diagnostic.code,
                        diagnostic.position.map_or(0, |position| position.line)
                    )
                })
                .collect()
        });
        known.sort();
        known
    }

    /// (errors, warnings) as the status bar counts them.
    fn counts(&self, cx: &VisualTestContext) -> (usize, usize) {
        self.project.read_with(cx, |project, cx| {
            let summary = project.diagnostic_summary(false, cx);
            (summary.error_count, summary.warning_count)
        })
    }

    /// The paths, relative to the worktree, that hold diagnostics of the build server.
    fn build_paths(&self, cx: &VisualTestContext) -> Vec<String> {
        self.project.read_with(cx, |project, cx| {
            let mut paths: Vec<String> = project
                .diagnostic_summaries(true, cx)
                .filter(|(_, server_id, _)| *server_id == BUILD_SERVER_ID)
                .map(|(path, _, _)| path.path.as_unix_str().to_string())
                .collect();
            paths.sort();
            paths
        })
    }

    async fn open(&self, path: &str, cx: &mut VisualTestContext) -> Entity<Buffer> {
        self.project
            .update(cx, |project, cx| project.open_local_buffer(path, cx))
            .await
            .expect("the file opens")
    }

    /// `build CS0103@10:26` or `server CS0103@10:26` for every diagnostic group of the buffer,
    /// sorted. Rows and columns are 0-based.
    fn groups(&self, buffer: &Entity<Buffer>, cx: &VisualTestContext) -> Vec<String> {
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let mut groups: Vec<String> = snapshot
                .diagnostic_groups(None)
                .into_iter()
                .map(|(server_id, group)| {
                    let group = group.resolve::<Point>(&snapshot);
                    let entry = &group.entries[group.primary_ix];
                    format!(
                        "{} {}@{}:{}",
                        if server_id == BUILD_SERVER_ID {
                            "build"
                        } else {
                            "server"
                        },
                        entry
                            .diagnostic
                            .code
                            .as_ref()
                            .map(|code| match code {
                                lsp::NumberOrString::String(code) => code.clone(),
                                lsp::NumberOrString::Number(number) => number.to_string(),
                            })
                            .unwrap_or_default(),
                        entry.range.start.row,
                        entry.range.start.column
                    )
                })
                .collect();
            groups.sort();
            groups
        })
    }

    /// What another language server (id 1) pushes for `path`.
    fn push(&self, path: &str, diagnostics: Vec<lsp::Diagnostic>, cx: &mut VisualTestContext) {
        self.project.update(cx, |project, cx| {
            project.lsp_store().update(cx, |store, cx| {
                store
                    .update_diagnostics(
                        LanguageServerId(1),
                        lsp::PublishDiagnosticsParams {
                            uri: lsp::Uri::from_file_path(path).expect("a file uri"),
                            diagnostics,
                            version: None,
                        },
                        None,
                        DiagnosticSourceKind::Pushed,
                        &[],
                        cx,
                    )
                    .expect("the push is accepted");
            })
        });
        cx.run_until_parked();
    }

    fn toast(&self, id: &NotificationId, cx: &mut VisualTestContext) -> Option<String> {
        if !toast_shown(&self.workspace, id, cx) {
            return None;
        }
        recorded_toast(id, cx).map(|toast| toast.0)
    }

    fn click_toast(&self, id: &NotificationId, label: &str, cx: &mut VisualTestContext) {
        let (_, _, button) = recorded_toast(id, cx).expect("the toast was shown");
        let (found, action) = button.expect("the toast has a button");
        assert_eq!(found, label);
        cx.update(|window, cx| action(window, cx));
        cx.run_until_parked();
    }
}

pub(crate) type RecordedToast = (
    String,
    bool,
    Option<(&'static str, crate::build_problems::ToastAction)>,
);

/// The text, autohide flag and button of the last toast shown with `id`.
pub(crate) fn recorded_toast(id: &NotificationId, cx: &VisualTestContext) -> Option<RecordedToast> {
    cx.read(|cx| {
        cx.try_global::<ShownToasts>()?
            .0
            .iter()
            .rev()
            .find(|toast| toast.id == *id)
            .map(|toast| (toast.message.clone(), toast.autohide, toast.button.clone()))
    })
}

fn result_id() -> NotificationId {
    NotificationId::unique::<BuildResult>()
}

fn progress_id() -> NotificationId {
    NotificationId::unique::<BuildProgress>()
}

fn lsp_diagnostic(
    row: u32,
    column: u32,
    severity: lsp::DiagnosticSeverity,
    code: &str,
) -> lsp::Diagnostic {
    lsp::Diagnostic {
        range: lsp::Range::new(
            lsp::Position::new(row, column),
            lsp::Position::new(row, column + 4),
        ),
        severity: Some(severity),
        code: Some(lsp::NumberOrString::String(code.to_string())),
        source: Some("csharp".to_string()),
        message: lsp::DiagnosticMessage::String(format!("{code} reported by the server")),
        ..lsp::Diagnostic::default()
    }
}

const ERROR: lsp::DiagnosticSeverity = lsp::DiagnosticSeverity::ERROR;
const WARNING: lsp::DiagnosticSeverity = lsp::DiagnosticSeverity::WARNING;

#[gpui::test]
async fn build_solution_runs_dotnet_build_with_the_documented_arguments_in_the_solution_directory(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::clean()]).await;

    harness.build(cx);

    let launched = harness.launched();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0].arguments,
        build_command_arguments(BuildCommand::Build, "/root/App.slnx")
    );
    assert_eq!(launched[0].directory, PathBuf::from("/root"));
    let expected_environment = cx
        .update(|_, cx| {
            crate::test_runner::project_environment(
                &harness.project,
                std::path::Path::new("/root/App.slnx"),
                cx,
            )
        })
        .await;
    assert_eq!(launched[0].environment, expected_environment);
}

#[gpui::test]
async fn a_build_publishes_under_the_build_server_id(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|_, cx| {
        let events = events.clone();
        cx.subscribe(&harness.project, move |_, event: &project::Event, _| {
            if let project::Event::DiagnosticsUpdated {
                language_server_id, ..
            } = event
            {
                events.borrow_mut().push(*language_server_id);
            }
        })
    });

    harness.build(cx);

    assert_eq!(harness.build_paths(cx), vec!["Lib/Greeter.cs"]);
    assert_eq!(harness.counts(cx), (2, 2));
    assert_eq!(*events.borrow(), vec![BUILD_SERVER_ID]);
    let servers = harness.project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .count()
    });
    assert_eq!(servers, 0, "the build id adds no server to the status bar");
}

#[gpui::test]
async fn the_diagnostics_have_source_code_and_severity(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;

    harness.build(cx);

    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let groups = snapshot.diagnostic_groups(None);
        let entry = groups
            .iter()
            .flat_map(|(_, group)| group.entries.iter())
            .find(|entry| {
                entry.diagnostic.code == Some(lsp::NumberOrString::String("CS0103".into()))
            })
            .expect("the CS0103 error");
        assert_eq!(entry.diagnostic.source.as_deref(), Some("dotnet build"));
        assert_eq!(entry.diagnostic.severity, ERROR);
        assert!(!entry.diagnostic.is_disk_based);
        assert_eq!(
            entry.diagnostic.message.to_string(),
            "The name 'missing' does not exist in the current context"
        );
    });
}

#[gpui::test]
async fn a_zero_width_position_shows_one_character(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;

    harness.build(cx);

    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let entry = snapshot
            .diagnostics_in_range::<_, Point>(Point::zero()..snapshot.max_point(), false)
            .find(|entry| {
                entry.diagnostic.code == Some(lsp::NumberOrString::String("CS0029".into()))
            })
            .expect("the CS0029 error");
        assert_eq!(entry.range.start, Point::new(9, 22), "(10,23) of the log");
        assert_eq!(entry.range.end, Point::new(9, 23));
    });
}

#[gpui::test]
async fn a_rebuild_replaces_the_first_build_and_clears_paths_it_no_longer_reports(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::both(), Script::of(&rooted(SYNTAX), 1)]).await;
    let buffer = harness.open(GREETER, cx).await;

    harness.build(cx);
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"]
    );
    assert_eq!(harness.counts(cx), (5, 2));
    assert!(!harness.groups(&buffer, cx).is_empty());

    harness.rebuild(cx);

    assert_eq!(harness.build_paths(cx), vec!["Syntax/Program.cs"]);
    assert_eq!(harness.counts(cx), (3, 0));
    assert_eq!(harness.groups(&buffer, cx), Vec::<String>::new());
}

#[gpui::test]
async fn clear_build_problems_clears_everything_and_a_later_build_publishes_again(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::both(), Script::both()]).await;

    cx.dispatch_action(ClearBuildProblems);
    cx.run_until_parked();
    assert_eq!(
        harness.toast(&result_id(), cx),
        None,
        "clearing with nothing published says nothing"
    );

    harness.build(cx);
    assert_eq!(harness.counts(cx), (5, 2));
    cx.dispatch_action(ClearBuildProblems);
    cx.run_until_parked();

    assert_eq!(harness.counts(cx), (0, 0));
    assert_eq!(harness.build_paths(cx), Vec::<String>::new());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build problems cleared.")
    );

    harness.build(cx);
    assert_eq!(harness.counts(cx), (5, 2));
}

#[gpui::test]
async fn a_stopped_build_keeps_the_previous_problems(cx: &mut TestAppContext) {
    let (second, release) = Script::sample().held();
    let (harness, cx) = setup(cx, vec![Script::sample(), second]).await;
    harness.build(cx);
    assert_eq!(harness.counts(cx), (2, 2));

    harness.build(cx);
    assert_eq!(
        harness.toast(&progress_id(), cx).as_deref(),
        Some("Building App.slnx...")
    );
    harness.click_toast(&progress_id(), "Stop", cx);

    assert_eq!(harness.kills(), 1);
    assert_eq!(harness.counts(cx), (2, 2));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build stopped.")
    );
    assert_eq!(harness.toast(&progress_id(), cx), None);
    drop(release);
}

#[gpui::test]
async fn a_build_that_cannot_start_keeps_the_previous_problems_and_says_so(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample(), Script::failing_to_start()]).await;
    harness.build(cx);

    harness.build(cx);

    let message = harness
        .toast(&result_id(), cx)
        .expect("a toast about the failure");
    assert!(message.starts_with("Could not start dotnet"), "{message}");
    assert_eq!(harness.toast(&progress_id(), cx), None);
    assert_eq!(harness.counts(cx), (2, 2));

    harness
        .launcher
        .scripts
        .lock()
        .expect("scripts")
        .push_back(Script::clean());
    harness.rebuild(cx);
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build succeeded")
    );
}

#[gpui::test]
async fn project_level_diagnostics_attach_to_the_project_file_at_line_one(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::of(&rooted(RESTORE_ERROR), 1)]).await;
    let buffer = harness.open("/root/Broken/Broken.csproj", cx).await;

    harness.build(cx);

    assert_eq!(harness.build_paths(cx), vec!["Broken/Broken.csproj"]);
    assert_eq!(harness.counts(cx), (1, 0));
    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let entry = snapshot
            .diagnostics_in_range::<_, Point>(Point::zero()..snapshot.max_point(), false)
            .next()
            .expect("the NU1101 error");
        assert_eq!(entry.range.start, Point::new(0, 0));
        assert_eq!(entry.range.end, Point::new(0, 1));
    });
}

#[gpui::test]
async fn generated_ignored_and_outside_files_are_hidden_and_counted(cx: &mut TestAppContext) {
    // SYNTHETIC lines: a warning in the gitignored obj/gen.g.cs (whose directory is not scanned, so
    // it has no worktree entry), one in the gitignored file Lib/Generated.g.cs (which has an entry
    // marked ignored) and one in a file that no worktree holds.
    let lines = "/root/obj/gen.g.cs(1,1): warning CS0618: generated [/root/Lib/Lib.csproj]\n\
                 /root/Lib/Generated.g.cs(1,1): warning CS0618: generated [/root/Lib/Lib.csproj]\n\
                 /elsewhere/Other.cs(1,1): warning CS0001: outside [/root/Lib/Lib.csproj]";
    let (harness, cx) = setup(cx, vec![Script::of(lines, 0)]).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 0));
    assert_eq!(harness.build_paths(cx), Vec::<String>::new());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build succeeded (3 not shown: generated or edited files, or outside this project)")
    );
}

#[gpui::test]
async fn an_unattached_error_is_in_the_toast_and_not_in_the_panel(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::of(NO_PROJECT, 1)]).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 0));
    let message = harness.toast(&result_id(), cx).expect("a result toast");
    assert!(
        message.starts_with(
            "Build failed: 1 error, 0 warnings. MSB1003: Specify a project or solution file."
        ),
        "{message}"
    );
    let (_, _, button) = recorded_toast(&result_id(), cx).expect("recorded");
    assert_eq!(
        button.map(|(label, _)| label),
        Some("Show problems"),
        "an error is something to show"
    );
}

#[gpui::test]
async fn a_failed_build_offers_show_problems_and_a_clean_one_autohides(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample(), Script::clean()]).await;

    harness.build(cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build failed: 2 errors, 2 warnings")
    );
    let (_, autohide, button) = recorded_toast(&result_id(), cx).expect("recorded");
    assert!(!autohide, "a failure stays until it is dismissed");
    assert_eq!(
        button.as_ref().map(|(label, _)| *label),
        Some("Show problems")
    );

    harness.click_toast(&result_id(), "Show problems", cx);

    let title = harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .map(|item| item.tab_content_text(0, cx))
    });
    assert_eq!(title.as_deref(), Some("Diagnostics"));

    harness.rebuild(cx);
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build succeeded")
    );
    let (_, autohide, button) = recorded_toast(&result_id(), cx).expect("recorded");
    assert!(autohide);
    assert!(button.is_none(), "nothing to show after a clean build");
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert_eq!(harness.toast(&result_id(), cx), None);
}

#[gpui::test]
async fn a_build_while_one_runs_is_refused(cx: &mut TestAppContext) {
    let (script, release) = Script::sample().held();
    let (harness, cx) = setup(cx, vec![script]).await;

    harness.build(cx);
    harness.build(cx);

    assert_eq!(harness.launched().len(), 1);
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("A build is already running.")
    );
    assert!(toast_shown(&harness.workspace, &progress_id(), cx));
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.counts(cx), (2, 2));
}

async fn open_in_workspace(harness: &Harness, path: &str, cx: &mut VisualTestContext) {
    let project_path = harness.project.read_with(cx, |project, cx| {
        project
            .find_project_path(path, cx)
            .expect("the path is in the project")
    });
    harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        })
        .await
        .expect("the file opens");
}

#[gpui::test]
async fn build_project_builds_the_project_of_the_active_file(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::clean()]).await;
    open_in_workspace(&harness, GREETER, cx).await;

    cx.dispatch_action(BuildProject);
    cx.run_until_parked();

    let launched = harness.launched();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0].arguments,
        build_command_arguments(BuildCommand::Build, "/root/Lib/Lib.csproj")
    );
    assert_eq!(launched[0].directory, PathBuf::from("/root/Lib"));
}

#[gpui::test]
async fn build_project_without_an_open_file_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![]).await;

    cx.dispatch_action(BuildProject);
    cx.run_until_parked();

    assert!(harness.launched().is_empty());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Open a file of the project to build first.")
    );
}

#[gpui::test]
async fn build_project_for_a_file_outside_any_project_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![]).await;
    open_in_workspace(&harness, "/root/Loose/Loose.cs", cx).await;

    cx.dispatch_action(BuildProject);
    cx.run_until_parked();

    assert!(harness.launched().is_empty());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("This file is not in a .NET project.")
    );
}

#[gpui::test]
async fn build_solution_without_a_solution_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        json!({ "Lib.csproj": "<Project />\n", "Greeter.cs": source_text() }),
        vec![],
    )
    .await;

    harness.build(cx);

    assert!(harness.launched().is_empty());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("No solution file found in this project.")
    );
}

#[gpui::test]
async fn a_build_diagnostic_the_language_server_also_reports_is_retired(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);
    assert_eq!(
        harness.groups(&buffer, cx),
        vec![
            "build CS0029@9:22",
            "build CS0103@10:26",
            "build CS0219@8:12",
            "build CS8618@4:18"
        ]
    );
    assert_eq!(harness.counts(cx), (2, 2));

    harness.push(GREETER, vec![lsp_diagnostic(10, 26, ERROR, "CS0103")], cx);

    assert_eq!(
        harness.groups(&buffer, cx),
        vec![
            "build CS0029@9:22",
            "build CS0219@8:12",
            "build CS8618@4:18",
            "server CS0103@10:26"
        ]
    );
    assert_eq!(
        harness.counts(cx),
        (2, 2),
        "one real error counts once, not twice"
    );

    harness.push(GREETER, vec![], cx);

    assert_eq!(
        harness.groups(&buffer, cx),
        vec![
            "build CS0029@9:22",
            "build CS0219@8:12",
            "build CS8618@4:18"
        ],
        "the retired copy does not come back when the server clears its own"
    );
}

#[gpui::test]
async fn a_build_diagnostic_the_server_already_reported_is_retired_at_publish(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.push(GREETER, vec![lsp_diagnostic(10, 26, ERROR, "CS0103")], cx);

    harness.build(cx);

    assert_eq!(
        harness.groups(&buffer, cx),
        vec![
            "build CS0029@9:22",
            "build CS0219@8:12",
            "build CS8618@4:18",
            "server CS0103@10:26"
        ]
    );
    assert_eq!(harness.counts(cx), (2, 2));
}

#[gpui::test]
async fn a_diagnostic_with_another_code_or_column_is_kept(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);

    harness.push(
        GREETER,
        vec![
            lsp_diagnostic(10, 20, ERROR, "CS0103"),
            lsp_diagnostic(10, 26, ERROR, "CS9999"),
        ],
        cx,
    );

    let groups = harness.groups(&buffer, cx);
    assert!(
        groups.contains(&"build CS0103@10:26".to_string()),
        "{groups:?}"
    );
    assert_eq!(groups.len(), 6, "{groups:?}");
    assert_eq!(harness.counts(cx), (4, 2));
}

#[gpui::test]
async fn the_first_edit_drops_the_build_diagnostics_of_the_file(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::both(), Script::both()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);
    assert_eq!(harness.counts(cx), (5, 2));

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// added\n")], None, cx)
    });
    cx.run_until_parked();

    assert_eq!(harness.groups(&buffer, cx), Vec::<String>::new());
    assert_eq!(harness.build_paths(cx), vec!["Syntax/Program.cs"]);
    assert_eq!(
        harness.counts(cx),
        (3, 0),
        "the other file keeps its diagnostics"
    );

    harness
        .project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .expect("the buffer saves");
    cx.run_until_parked();
    harness.build(cx);
    assert_eq!(harness.counts(cx), (5, 2), "a later build publishes again");
}

#[gpui::test]
async fn an_insert_above_then_save_then_a_language_server_pull_does_not_bring_them_back(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);
    harness.push(GREETER, vec![lsp_diagnostic(10, 26, ERROR, "CS0103")], cx);

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// added\n")], None, cx)
    });
    harness
        .project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .expect("the buffer saves");
    cx.run_until_parked();
    harness.push(
        GREETER,
        vec![
            lsp_diagnostic(11, 26, ERROR, "CS0103"),
            lsp_diagnostic(2, 0, WARNING, "CS0168"),
        ],
        cx,
    );

    assert_eq!(
        harness.groups(&buffer, cx),
        vec!["server CS0103@11:26", "server CS0168@2:0"]
    );
    assert_eq!(harness.counts(cx), (1, 1));
}

#[gpui::test]
async fn a_fixed_error_does_not_come_back_when_the_language_server_clears_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);
    harness.push(GREETER, vec![lsp_diagnostic(10, 26, ERROR, "CS0103")], cx);

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// fixed\n")], None, cx)
    });
    cx.run_until_parked();
    harness.push(GREETER, vec![], cx);

    assert_eq!(harness.groups(&buffer, cx), Vec::<String>::new());
    assert_eq!(harness.counts(cx), (0, 0));
}

#[gpui::test]
async fn a_pull_that_swaps_which_error_is_reported_does_not_resurrect_the_build_copy(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: error A on row 1 and error B on row 5 of Greeter.cs.
    let lines = "/root/Lib/Greeter.cs(2,4): error CS0001: A [/root/Lib/Lib.csproj]\n\
                 /root/Lib/Greeter.cs(6,4): error CS0002: B [/root/Lib/Lib.csproj]";
    let (harness, cx) = setup(cx, vec![Script::of(lines, 1)]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);

    harness.push(GREETER, vec![lsp_diagnostic(1, 3, ERROR, "CS0001")], cx);
    harness.push(GREETER, vec![lsp_diagnostic(5, 3, ERROR, "CS0002")], cx);

    assert_eq!(harness.groups(&buffer, cx), vec!["server CS0002@5:3"]);
    assert_eq!(harness.counts(cx), (1, 0));
}

#[gpui::test]
async fn a_buffer_with_unsaved_edits_at_publish_time_is_not_published_and_is_counted_as_hidden(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// added\n")], None, cx)
    });

    harness.build(cx);

    assert_eq!(harness.build_paths(cx), Vec::<String>::new());
    assert_eq!(harness.groups(&buffer, cx), Vec::<String>::new());
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build failed: dotnet build exited with code 1 (4 not shown: generated or edited files, or outside this project)"
        )
    );
}

#[gpui::test]
async fn a_file_changed_on_disk_after_the_build_loses_its_diagnostics(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::both()]).await;
    harness.build(cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"],
        "the scan of the worktree is not a change"
    );

    harness
        .fs
        .save(GREETER.as_ref(), &"changed\n".into(), Default::default())
        .await
        .expect("the file saves");
    cx.run_until_parked();

    assert_eq!(harness.build_paths(cx), vec!["Syntax/Program.cs"]);
    assert_eq!(harness.counts(cx), (3, 0));
}

#[gpui::test]
async fn a_file_edited_or_saved_during_the_build_is_not_published(cx: &mut TestAppContext) {
    let (script, release) = Script::both().held();
    let (harness, cx) = setup(cx, vec![script]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// added\n")], None, cx)
    });
    harness
        .fs
        .save(PROGRAM.as_ref(), &"changed\n".into(), Default::default())
        .await
        .expect("the file saves");
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();

    assert_eq!(harness.build_paths(cx), Vec::<String>::new());
    assert_eq!(harness.counts(cx), (0, 0));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build failed: dotnet build exited with code 1 (7 not shown: generated or edited files, or outside this project)"
        )
    );
}

#[gpui::test]
async fn closing_a_buffer_does_not_remove_build_diagnostics(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);

    drop(buffer);
    cx.run_until_parked();

    let still_open = harness.project.read_with(cx, |project, cx| {
        let path = project.find_project_path(GREETER, cx).expect("a path");
        project.get_open_buffer(&path, cx).is_some()
    });
    assert!(!still_open, "the buffer is closed");
    assert_eq!(harness.build_paths(cx), vec!["Lib/Greeter.cs"]);
    assert_eq!(harness.counts(cx), (2, 2));
}

fn offered_actions(cx: &mut VisualTestContext) -> Vec<&'static str> {
    cx.update(|window, cx| {
        let mut names: Vec<&'static str> = window
            .available_actions(cx)
            .iter()
            .map(|action| action.name())
            .filter(|name| name.starts_with("dotnet::"))
            .collect();
        names.sort_unstable();
        names
    })
}

const SEVEN_ACTIONS: [&str; 7] = [
    "dotnet::BuildProject",
    "dotnet::BuildSolution",
    "dotnet::ClearBuildProblems",
    "dotnet::RebuildProject",
    "dotnet::RebuildSolution",
    "dotnet::Restore",
    "dotnet::ShowBuildOutput",
];

#[gpui::test]
async fn the_actions_are_offered_only_when_a_worktree_has_a_dotnet_root(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        crate::build_problems::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root", tree()).await;
    fs.insert_tree("/plain", json!({ "notes.txt": "not a .NET folder" }))
        .await;
    let dotnet_project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
    let (multi_workspace, dotnet_cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(dotnet_project.clone(), window, cx));
    let _ = multi_workspace;
    dotnet_cx.run_until_parked();
    assert_eq!(offered_actions(dotnet_cx), SEVEN_ACTIONS);

    let plain_project = Project::test(fs.clone(), ["/plain".as_ref()], cx).await;
    let (_multi_workspace, plain_cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(plain_project.clone(), window, cx));
    plain_cx.run_until_parked();
    assert_eq!(offered_actions(plain_cx), Vec::<&str>::new());

    fs.insert_file("/plain/P.csproj", b"<Project />".to_vec())
        .await;
    plain_cx.run_until_parked();
    assert_eq!(offered_actions(plain_cx), SEVEN_ACTIONS);

    fs.remove_file("/plain/P.csproj".as_ref(), Default::default())
        .await
        .expect("the file is removed");
    plain_cx.run_until_parked();
    assert_eq!(offered_actions(plain_cx), Vec::<&str>::new());
}

#[gpui::test]
async fn no_process_is_started_in_a_plain_workspace(cx: &mut TestAppContext) {
    let fs = FakeFs::new(cx.executor());
    let launcher = Arc::new(ScriptedLauncher {
        scripts: Mutex::new(VecDeque::from([Script::clean()])),
        launched: Mutex::default(),
        filters: Mutex::default(),
        kills: Arc::default(),
        fs: fs.clone(),
    });
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(TestLauncher(launcher.clone()));
        crate::build_problems::init(cx);
    });
    fs.insert_tree("/plain", json!({ "notes.txt": "not a .NET folder" }))
        .await;
    let project = Project::test(fs, ["/plain".as_ref()], cx).await;
    let (_multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    cx.run_until_parked();

    cx.dispatch_action(BuildSolution);
    cx.dispatch_action(Restore);
    cx.run_until_parked();

    assert!(
        launcher
            .launched
            .lock()
            .expect("the launch record is not poisoned")
            .is_empty()
    );
}

/// O1 of the design as a test: the Project Diagnostics panel opens a buffer for every path that has
/// a diagnostic, but only the buffers on screen are registered with the language server.
#[gpui::test]
async fn the_panel_registers_only_visible_buffers_with_the_language_server(
    cx: &mut TestAppContext,
) {
    const FILES: usize = 50;
    // SYNTHETIC: one warning in each of 50 files.
    let lines: String = (0..FILES)
        .map(|index| {
            format!(
                "/root/Pkg{index}/File{index}.cs(31,4): warning CS8618: Non-nullable property [/root/Lib/Lib.csproj]\n"
            )
        })
        .collect();
    let mut root_tree = serde_json::Map::new();
    root_tree.insert("App.slnx".into(), json!("<Solution />"));
    root_tree.insert("Other.cs".into(), json!(panel_file_text()));
    for index in 0..FILES {
        root_tree.insert(
            format!("Pkg{index}"),
            json!({ format!("File{index}.cs"): panel_file_text() }),
        );
    }
    let (harness, cx) = setup_tree(
        cx,
        serde_json::Value::Object(root_tree),
        vec![Script::of(&lines, 0)],
    )
    .await;
    let language_registry = harness
        .project
        .read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        },
        None,
    )));
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut fake_servers = language_registry.register_fake_lsp(
        "CSharp",
        FakeLspAdapter {
            name: "roslyn",
            initializer: Some(Box::new({
                let opened = opened.clone();
                move |server| {
                    let opened = opened.clone();
                    server.handle_notification::<lsp::notification::DidOpenTextDocument, _>(
                        move |params, _| {
                            opened
                                .lock()
                                .expect("the open record is not poisoned")
                                .push(params.text_document.uri.to_string());
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    let (_other, _handle) = harness
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp("/root/Other.cs", cx)
        })
        .await
        .expect("the file opens");
    fake_servers.next().await.expect("the server starts");
    cx.run_until_parked();
    let panel_files_opened = || {
        opened
            .lock()
            .expect("the open record is not poisoned")
            .iter()
            .filter(|uri| uri.contains("/Pkg"))
            .count()
    };

    harness.build(cx);
    assert_eq!(panel_files_opened(), 0, "publishing opens nothing");

    cx.dispatch_action(diagnostics::Deploy);
    for _ in 0..20 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
    let first_screen = panel_files_opened();
    println!("W7 panel: {first_screen} of {FILES} files registered after Deploy");
    assert!(first_screen > 0, "the visible files are registered");
    assert!(first_screen < FILES, "the files below the screen are not");

    let editor = harness
        .workspace
        .update(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<editor::Editor>(cx))
        })
        .expect("the diagnostics editor is active");
    let rows = editor.update_in(cx, |editor, _, cx| editor.max_point(cx).row().0);
    let mut top = 0.0;
    while top < f64::from(rows) {
        top += 20.0;
        editor.update_in(cx, |editor, window, cx| {
            editor.set_scroll_position(gpui::point(0.0, top), window, cx);
        });
        for _ in 0..3 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
    }
    println!(
        "W7 panel: {} of {FILES} files registered after scrolling to the end",
        panel_files_opened()
    );
    assert_eq!(panel_files_opened(), FILES);
}

fn panel_file_text() -> String {
    (0..60).map(|line| format!("// line {line}\n")).collect()
}

// TEST stage additions (W7 round 1).

#[gpui::test]
async fn paths_with_spaces_unicode_and_a_hash_publish_and_open(cx: &mut TestAppContext) {
    // SYNTHETIC tree and line: C# repositories have folders with spaces, and file names with a `#`
    // or accents; the path goes through a `file://` URI on its way into the diagnostics store.
    let (harness, cx) = setup_tree(
        cx,
        json!({
            "App.slnx": "<Solution />",
            "My Lib": { "Lib.csproj": "<Project />\n", "Grüße #1.cs": source_text() },
        }),
        vec![Script::of(
            "/root/My Lib/Grüße #1.cs(2,3): warning CS0168: unused [/root/My Lib/Lib.csproj]",
            0,
        )],
    )
    .await;
    let buffer = harness.open("/root/My Lib/Grüße #1.cs", cx).await;

    harness.build(cx);

    assert_eq!(harness.build_paths(cx), vec!["My Lib/Grüße #1.cs"]);
    assert_eq!(harness.counts(cx), (0, 1));
    assert_eq!(harness.groups(&buffer, cx), vec!["build CS0168@1:2"]);
}

#[gpui::test]
async fn a_position_past_the_end_of_the_file_is_clipped_in_open_and_closed_files(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: both files have 14 lines of 43 characters.
    let lines = "/root/Lib/Greeter.cs(500,900): error CS0001: far [/root/Lib/Lib.csproj]\n\
                 /root/Syntax/Program.cs(500,900): warning CS0002: far [/root/Syntax/Syntax.csproj]";
    let (harness, cx) = setup(cx, vec![Script::of(lines, 1)]).await;
    let open = harness.open(GREETER, cx).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (1, 1));
    let in_file = |group: &str| -> u32 {
        let row = group
            .split('@')
            .nth(1)
            .and_then(|position| position.split(':').next())
            .and_then(|row| row.parse().ok());
        row.expect("a row in the group text")
    };
    let groups = harness.groups(&open, cx);
    assert_eq!(groups.len(), 1, "{groups:?}");
    assert!(in_file(&groups[0]) <= 14, "{groups:?}");

    let closed = harness.open(PROGRAM, cx).await;
    let groups = harness.groups(&closed, cx);
    assert_eq!(groups.len(), 1, "{groups:?}");
    assert!(in_file(&groups[0]) <= 14, "{groups:?}");
}

#[gpui::test]
async fn build_solution_builds_the_solution_chosen_in_the_project_panel(cx: &mut TestAppContext) {
    // SYNTHETIC: two solutions; "B.slnx" is chosen the way `solution_view` stores a choice (its
    // namespace and key are private there: the namespace `dotnet_solution_view`, the key the
    // worktree path, the value `{"solution":..,"files":..}`).
    let (harness, cx) = setup_tree(
        cx,
        json!({ "A.slnx": "<Solution />", "B.slnx": "<Solution />", "Lib": { "Lib.csproj": "<Project />" } }),
        vec![Script::clean(), Script::clean()],
    )
    .await;
    harness.build(cx);
    assert_eq!(
        harness.launched()[0].arguments,
        build_command_arguments(BuildCommand::Build, "/root/A.slnx"),
        "without a choice the first solution is built"
    );

    let store = cx.update(|_, cx| db::kvp::KeyValueStore::global(cx));
    store
        .scoped("dotnet_solution_view")
        .write(
            "/root".to_string(),
            r#"{"solution":"B.slnx","files":"project"}"#.to_string(),
        )
        .await
        .expect("the store accepts the choice");
    harness.build(cx);

    assert_eq!(
        harness.launched()[1].arguments,
        build_command_arguments(BuildCommand::Build, "/root/B.slnx")
    );
}

/// Runs the production arguments through the real `dotnet` against a copy of the sample solution of
/// the logs, and feeds the real output back through the production code. The fake file system
/// stands for the copy: the launcher swaps `/root` for the copy's directory in the arguments and
/// back in the output.
struct RealDotnet {
    copy: String,
}

impl ProcessLauncher for RealDotnet {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        let to_copy = |text: &str| {
            text.replace("/root/App.slnx", &format!("{}/Sample.slnx", self.copy))
                .replace("/root", &self.copy)
        };
        let mut environment = invocation.environment.clone();
        environment.insert(
            "PATH".to_string(),
            format!(
                "{}:/usr/local/share/dotnet:/usr/local/bin:/usr/bin:/bin",
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        let mapped = DotnetInvocation {
            arguments: invocation
                .arguments
                .iter()
                .map(|text| to_copy(text))
                .collect(),
            directory: PathBuf::from(to_copy(&invocation.directory.to_string_lossy())),
            environment,
        };
        let mut inner = crate::test_runner::SystemLauncher.launch(mapped, cx)?;
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, _kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        let copy = self.copy.clone();
        cx.background_spawn(async move {
            while let Some(event) = inner.events.next().await {
                let event = match event {
                    ProcessEvent::Line(line) => ProcessEvent::Line(line.replace(&copy, "/root")),
                    exited => exited,
                };
                let last = matches!(event, ProcessEvent::Exited(_));
                events_sender.unbounded_send(event).ok();
                if last {
                    break;
                }
            }
        })
        .detach();
        Ok(RunningProcess::new(events, kill_sender))
    }
}

/// Run with `dn test dotnet_ui real_dotnet --ignored`. Needs `dotnet` and the sample solution of
/// `design/proof/W7/sample` (offline: its `nuget.config` points at an empty feed).
#[gpui::test]
#[ignore = "runs the real dotnet build on a copy of the W7 sample solution"]
async fn real_dotnet_build_publishes_the_diagnostics_of_the_sample(cx: &mut TestAppContext) {
    // Real: the sample solution of zed-dotnet-plan/design/proof/W7/sample (copied without bin/obj).
    const SAMPLE_DIRECTORY: &str =
        "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/W7/sample";

    fn copy_without_build_output(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).expect("create the copy");
        for entry in std::fs::read_dir(from).expect("read the sample") {
            let entry = entry.expect("a directory entry");
            let name = entry.file_name();
            if name == "obj" || name == "bin" {
                continue;
            }
            let target = to.join(&name);
            if entry.file_type().expect("a file type").is_dir() {
                copy_without_build_output(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy a file");
            }
        }
    }

    cx.executor().allow_parking();
    let copy = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!("dotnet-ui-build-sample-{}", std::process::id()));
    copy_without_build_output(std::path::Path::new(SAMPLE_DIRECTORY), &copy);
    let copy = std::fs::canonicalize(&copy).expect("the copy exists");

    let (harness, cx) = setup(cx, vec![]).await;
    cx.update(|_, cx| {
        cx.set_global(TestLauncher(Arc::new(RealDotnet {
            copy: copy.to_string_lossy().into_owned(),
        })));
    });
    let buffer = harness.open(GREETER, cx).await;

    cx.dispatch_action(BuildSolution);
    #[allow(clippy::disallowed_methods)]
    {
        let started = std::time::Instant::now();
        while harness.toast(&result_id(), cx).is_none() && started.elapsed().as_secs() < 180 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build failed: 2 errors, 2 warnings")
    );
    assert_eq!(harness.counts(cx), (2, 2));
    assert_eq!(
        harness.groups(&buffer, cx),
        vec![
            "build CS0029@9:22",
            "build CS0103@10:26",
            "build CS0219@8:12",
            "build CS8618@4:18"
        ]
    );
    std::fs::remove_dir_all(&copy).ok();
}

fn sdk_error() -> String {
    SDK_ERROR.replace(SDK_ERROR_PROJECT, "/root/Lib/Lib.csproj")
}

#[gpui::test]
async fn a_build_that_fails_without_a_diagnostic_keeps_the_previous_problems(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: `dotnet` exits 145 (SDK not found) with nothing on stdout, and once dies from a
    // signal (no exit code).
    let killed = Script {
        exit_code: None,
        ..Script::of("", 0)
    };
    let (harness, cx) = setup(cx, vec![Script::sample(), Script::of("", 145), killed]).await;
    harness.build(cx);
    assert_eq!(harness.counts(cx), (2, 2));

    harness.build(cx);

    assert_eq!(harness.counts(cx), (2, 2));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build failed: dotnet build exited with code 145. The problems of the previous build are kept."
        )
    );

    harness.build(cx);

    assert_eq!(harness.counts(cx), (2, 2));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build failed: dotnet build exited with code none. The problems of the previous build are kept."
        )
    );
}

#[gpui::test]
async fn an_error_in_an_sdk_file_attaches_to_the_project_that_failed(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::of(&sdk_error(), 1)]).await;
    let buffer = harness.open("/root/Lib/Lib.csproj", cx).await;

    harness.build(cx);

    assert_eq!(harness.build_paths(cx), vec!["Lib/Lib.csproj"]);
    assert_eq!(harness.counts(cx), (1, 0));
    assert_eq!(harness.groups(&buffer, cx), vec!["build NETSDK1045@0:0"]);
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build failed: 1 error, 0 warnings"),
        "the error is in the panel, so nothing is left out of the toast"
    );
}

#[gpui::test]
async fn an_error_outside_every_project_is_named_in_the_toast(cx: &mut TestAppContext) {
    // SYNTHETIC: an error in a file no worktree holds and that names no project of the worktree,
    // and a warning from the same file.
    let lines = "/elsewhere/Gen.cs(3,4): error CS0001: boom\n\
                 /elsewhere/Gen.cs(5,4): warning CS0002: noise";
    let (harness, cx) = setup(cx, vec![Script::of(lines, 1)]).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 0));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build failed: 1 error, 0 warnings. CS0001: boom (1 not shown: generated or edited files, or outside this project)"
        )
    );
}

#[gpui::test]
async fn an_unattached_warning_is_not_counted(cx: &mut TestAppContext) {
    // SYNTHETIC: the shape of a compiler warning that has no file.
    let lines = "CSC : warning CS8032: An instance of analyzer X cannot be created";
    let (harness, cx) = setup(cx, vec![Script::of(lines, 0)]).await;

    harness.build(cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build succeeded"),
        "the toast and the status bar agree"
    );
}

/// The real `Syntax/Program.cs` of the log `build.syntax.log`: its first and fourth lines are 26
/// characters long, and the compiler reports the missing `;` and `}` at the end of them.
const SYNTAX_PROGRAM: &str = "Console.WriteLine(\"hello\")\n\
    Console.WriteLine(new string[] { \"a\" });\n\
    class Broken {\n\
    \x20   void M() { var x = ; }\n";

/// What Roslyn reports for `SYNTAX_PROGRAM` (real, zed-dotnet-plan/reports/W7-scrutiny/out-syntax2/wire.jsonl, line 135): CS1002 and
/// CS1513 are zero-width at the end of their lines.
fn roslyn_syntax_errors() -> Vec<lsp::Diagnostic> {
    let at = |start: (u32, u32), end: (u32, u32), code: &str| lsp::Diagnostic {
        range: lsp::Range::new(
            lsp::Position::new(start.0, start.1),
            lsp::Position::new(end.0, end.1),
        ),
        severity: Some(ERROR),
        code: Some(lsp::NumberOrString::String(code.to_string())),
        source: Some("csharp".to_string()),
        message: lsp::DiagnosticMessage::String(format!("{code} reported by the server")),
        ..lsp::Diagnostic::default()
    };
    vec![
        at((0, 26), (0, 26), "CS1002"),
        at((3, 23), (3, 24), "CS1525"),
        at((3, 26), (3, 26), "CS1513"),
    ]
}

async fn syntax_harness(
    cx: &mut TestAppContext,
) -> (Harness, &mut VisualTestContext, Entity<Buffer>) {
    let mut root_tree = tree();
    root_tree["Syntax"]["Program.cs"] = json!(SYNTAX_PROGRAM);
    let (harness, cx) = setup_tree(cx, root_tree, vec![Script::of(&rooted(SYNTAX), 1)]).await;
    let buffer = harness.open(PROGRAM, cx).await;
    (harness, cx, buffer)
}

const SYNTAX_RETIRED: [&str; 3] = [
    "server CS1002@0:25",
    "server CS1513@3:25",
    "server CS1525@3:23",
];

#[gpui::test]
async fn a_zero_width_error_at_the_end_of_a_line_is_retired_when_the_server_reports_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx, buffer) = syntax_harness(cx).await;
    harness.build(cx);
    assert_eq!(harness.counts(cx), (3, 0));

    harness.push(PROGRAM, roslyn_syntax_errors(), cx);

    assert_eq!(harness.groups(&buffer, cx), SYNTAX_RETIRED);
    assert_eq!(harness.counts(cx), (3, 0), "three errors count three times");
}

#[gpui::test]
async fn a_zero_width_error_at_the_end_of_a_line_is_retired_at_publish(cx: &mut TestAppContext) {
    let (harness, cx, buffer) = syntax_harness(cx).await;
    harness.push(PROGRAM, roslyn_syntax_errors(), cx);

    harness.build(cx);

    assert_eq!(harness.groups(&buffer, cx), SYNTAX_RETIRED);
    assert_eq!(harness.counts(cx), (3, 0));
}

#[gpui::test]
async fn a_file_edited_while_a_later_build_runs_loses_its_old_diagnostics_at_once(
    cx: &mut TestAppContext,
) {
    let (second, release) = Script::both().held();
    let (harness, cx) = setup(cx, vec![Script::both(), second]).await;
    let buffer = harness.open(GREETER, cx).await;
    harness.build(cx);
    assert_eq!(harness.counts(cx), (5, 2));
    harness.build(cx);

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// added\n")], None, cx)
    });
    cx.run_until_parked();

    assert_eq!(
        harness.counts(cx),
        (3, 0),
        "at once, not when the build ends"
    );

    harness
        .fs
        .save(PROGRAM.as_ref(), &"changed\n".into(), Default::default())
        .await
        .expect("the file saves");
    cx.run_until_parked();
    assert_eq!(harness.counts(cx), (0, 0));

    harness.click_toast(&progress_id(), "Stop", cx);

    assert_eq!(harness.counts(cx), (0, 0), "stopping brings nothing back");
    drop(release);
}

// TEST stage additions (W7 round 2).

// Real: `dotnet build U.csproj -nologo -v q -tl:off --no-incremental`; the project directory is
// rewritten to /root/U. Source: zed-dotnet-plan/reports/W7-test-round2/utf/build.log, built from the
// U.cs below.
const UTF16_LOG: &str = include_str!("../../dotnet/fixtures/build.utf16.log");
const UTF16_ROOT: &str = "/Users/matheussantos/Projects/zed-dotnet-plan/reports/W7-test-round2/utf";
// Real: the exact U.cs of that build. `😀` is two UTF-16 units and four UTF-8 bytes.
const UTF16_SOURCE: &str = "class U\n{\n    string s = \"ñ😀é\"; int x = missing;\n    string t = \"日本語\"; int y = absent;\n}\n";

/// What the buffer holds, from the start of each build `CS0103` to the end of its line.
fn build_text_from_start_of_each_error(
    buffer: &Entity<Buffer>,
    cx: &VisualTestContext,
) -> Vec<String> {
    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let mut texts: Vec<String> = snapshot
            .diagnostic_groups(Some(BUILD_SERVER_ID))
            .into_iter()
            .filter_map(|(_, group)| {
                let group = group.resolve::<Point>(&snapshot);
                let entry = group.entries.get(group.primary_ix)?;
                if entry.diagnostic.code != Some(lsp::NumberOrString::String("CS0103".to_string()))
                {
                    return None;
                }
                let start = entry.range.start;
                Some(
                    snapshot
                        .text_for_range(start..Point::new(start.row, snapshot.line_len(start.row)))
                        .collect(),
                )
            })
            .collect();
        texts.sort();
        texts
    })
}

#[gpui::test]
async fn real_compiler_columns_after_non_ascii_text_land_on_the_word_and_match_the_servers(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        json!({
            "App.slnx": "<Solution />",
            "U": { "U.csproj": "<Project />\n", "U.cs": UTF16_SOURCE },
        }),
        vec![Script::of(&UTF16_LOG.replace(UTF16_ROOT, "/root/U"), 1)],
    )
    .await;
    let buffer = harness.open("/root/U/U.cs", cx).await;

    harness.build(cx);

    assert_eq!(
        build_text_from_start_of_each_error(&buffer, cx),
        vec!["absent;".to_string(), "missing;".to_string()],
        "the build's UTF-16 column puts the diagnostic on the word, after the emoji and the CJK text"
    );

    // The server reports the same two errors in UTF-16 positions (0-based): line 3 column 31 and
    // line 4 column 30. Both build copies are the same diagnostic and are retired.
    harness.push(
        "/root/U/U.cs",
        vec![
            lsp_diagnostic(2, 31, ERROR, "CS0103"),
            lsp_diagnostic(3, 30, ERROR, "CS0103"),
        ],
        cx,
    );

    assert_eq!(
        build_text_from_start_of_each_error(&buffer, cx),
        Vec::<String>::new()
    );
    assert_eq!(
        harness.counts(cx),
        (2, 2),
        "two errors and two warnings, none twice"
    );
}

#[gpui::test]
async fn a_watcher_overflow_after_the_build_keeps_the_diagnostics_of_files_that_did_not_change(
    cx: &mut TestAppContext,
) {
    // The native watcher reports a lost-events overflow as one `Rescan` of the worktree root, and
    // the worktree then reports every entry under it as `Updated`, changed or not. A build writes
    // thousands of files under bin/ and obj/, so on a big solution this happens right after the
    // build. Seen live on zed-dotnet-target: 1374 warnings in the status bar for one second, then 0.
    let (harness, cx) = setup(cx, vec![Script::both()]).await;
    harness.build(cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"]
    );

    harness.fs.simulate_watcher_overflow("/root");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    // PRODUCT BUG if this fails: `on_entries_changed` drops a file's diagnostics on every
    // non-`Loaded` entry change, including the `Updated` entries a rescan reports for files whose
    // content did not change.
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"],
        "no source file changed: the files' diagnostics stay"
    );
    assert_eq!(harness.counts(cx), (5, 2));
}

#[gpui::test]
async fn a_watcher_overflow_during_the_build_does_not_hide_files_that_did_not_change(
    cx: &mut TestAppContext,
) {
    let (script, release) = Script::both().held();
    let (harness, cx) = setup(cx, vec![script]).await;
    harness.build(cx);

    harness.fs.simulate_watcher_overflow("/root");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();

    // PRODUCT BUG if this fails: `changed` collects every `Updated` entry of the rescan, so every
    // file is treated as edited during the build and counted as not shown.
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"],
        "no source file changed during the build"
    );
}

#[gpui::test]
async fn stopping_and_restarting_a_build_several_times_ends_in_a_consistent_state(
    cx: &mut TestAppContext,
) {
    let (first, _first_release) = Script::sample().held();
    let (second, _second_release) = Script::sample().held();
    let (third, _third_release) = Script::sample().held();
    let (harness, cx) = setup(cx, vec![first, second, third, Script::both()]).await;

    for round in 1..=3 {
        harness.build(cx);
        assert_eq!(harness.launched().len(), round);
        harness.click_toast(&progress_id(), "Stop", cx);
        assert_eq!(harness.kills(), round);
        assert_eq!(
            harness.toast(&result_id(), cx).as_deref(),
            Some("Build stopped.")
        );
        assert_eq!(
            harness.counts(cx),
            (0, 0),
            "a stopped build publishes nothing"
        );
    }

    harness.build(cx);

    assert_eq!(harness.launched().len(), 4);
    assert_eq!(harness.counts(cx), (5, 2));
    assert_eq!(harness.toast(&progress_id(), cx), None);
}

#[gpui::test]
async fn a_build_without_the_dotnet_launcher_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    cx.update(|_, cx| {
        cx.remove_global::<TestLauncher>();
    });

    harness.build(cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(".NET support is not set up.")
    );
    assert_eq!(harness.toast(&progress_id(), cx), None);
    assert_eq!(harness.launched().len(), 0);
}

#[gpui::test]
async fn a_watcher_overflow_after_a_real_change_drops_only_the_file_that_changed(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::both()]).await;
    harness.build(cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    harness
        .fs
        .save(GREETER.as_ref(), &"changed\n".into(), Default::default())
        .await
        .expect("the file saves");
    harness.fs.simulate_watcher_overflow("/root");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(harness.build_paths(cx), vec!["Syntax/Program.cs"]);
    assert_eq!(harness.counts(cx), (3, 0));
}

#[gpui::test]
async fn a_watcher_overflow_during_the_build_hides_only_the_file_that_changed(
    cx: &mut TestAppContext,
) {
    let (script, release) = Script::both().held();
    let (harness, cx) = setup(cx, vec![script]).await;
    harness.build(cx);

    harness
        .fs
        .save(PROGRAM.as_ref(), &"changed\n".into(), Default::default())
        .await
        .expect("the file saves");
    harness.fs.simulate_watcher_overflow("/root");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();

    assert_eq!(harness.build_paths(cx), vec!["Lib/Greeter.cs"]);
}

// R3: incremental builds, rebuilds and the menu actions.

const UP_TO_DATE_SENTENCE: &str = "built outside this list or not seen before";

fn sample_root_projects() -> Vec<&'static str> {
    vec![
        "/root/Core/Core.csproj",
        "/root/Lib/Lib.csproj",
        "/root/Multi/Multi.csproj",
    ]
}

#[gpui::test]
async fn an_incremental_build_keeps_the_problems_of_projects_that_did_not_compile(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(2)],
    )
    .await;
    harness.rebuild(cx);
    assert_eq!(harness.counts(cx), (0, 4));

    harness.build(cx);

    assert_eq!(
        harness.counts(cx),
        (0, 4),
        "Lib compiled, the others did not"
    );
    assert_eq!(
        harness.build_paths(cx),
        vec!["Core/Shape.cs", "Lib/Util.cs", "Multi/Thing.cs"]
    );
    let message = harness.toast(&result_id(), cx).expect("a result toast");
    assert_eq!(message, "Build succeeded: 4 warnings");
}

#[gpui::test]
async fn an_incremental_build_replaces_the_problems_of_the_project_that_compiled(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(3)],
    )
    .await;
    harness.rebuild(cx);

    harness.build(cx);

    assert_eq!(
        harness.counts(cx),
        (0, 3),
        "Lib compiled without its warning"
    );
    assert_eq!(
        harness.build_paths(cx),
        vec!["Core/Shape.cs", "Multi/Thing.cs"]
    );
}

#[gpui::test]
async fn a_rebuild_of_the_solution_replaces_everything(cx: &mut TestAppContext) {
    // Synthetic: a Rebuild that prints one warning for Lib only.
    let only_lib = Script::of(
        "  Lib -> /root/Lib/bin/Debug/net11.0/Lib.dll\n\
         /root/Lib/Util.cs(7,13): warning CS0219: m [/root/Lib/Lib.csproj]",
        0,
    )
    .touching(&[LIB_DLL]);
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![Script::rebuilding(0), only_lib]).await;
    harness.rebuild(cx);
    assert_eq!(harness.counts(cx), (0, 4));

    harness.rebuild(cx);

    assert_eq!(harness.counts(cx), (0, 1));
    assert_eq!(harness.build_paths(cx), vec!["Lib/Util.cs"]);
}

#[gpui::test]
async fn a_rebuild_of_a_project_keeps_the_other_projects(cx: &mut TestAppContext) {
    // Synthetic: the Rebuild of Lib prints nothing for it.
    let lib_only =
        Script::of("  Lib -> /root/Lib/bin/Debug/net11.0/Lib.dll", 0).touching(&[LIB_DLL]);
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![Script::rebuilding(0), lib_only]).await;
    harness.rebuild(cx);

    harness.run(
        BuildAction::Rebuild,
        BuildTarget::Project(PathBuf::from("/root/Lib/Lib.csproj")),
        cx,
    );

    assert_eq!(
        harness.counts(cx),
        (0, 3),
        "Lib's warning is gone, the rest stays"
    );
    assert_eq!(
        harness.build_paths(cx),
        vec!["Core/Shape.cs", "Multi/Thing.cs"]
    );
}

#[gpui::test]
async fn a_failed_incremental_build_keeps_what_it_did_not_touch(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(6)],
    )
    .await;
    harness.rebuild(cx);

    harness.build(cx);

    assert_eq!(harness.counts(cx), (1, 4), "Lib fails, Core and Multi stay");
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build failed: 1 error, 4 warnings")
    );
}

#[gpui::test]
async fn the_first_build_of_a_session_on_an_up_to_date_solution_says_the_list_is_incomplete(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![Script::step(1), Script::step(1)]).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 0));
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build succeeded. 4 projects were built outside this list or not seen before, so their warnings may be missing: Rebuild to refresh."
        )
    );

    harness.build(cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Build succeeded"),
        "the second build of the session has seen every output"
    );
}

#[gpui::test]
async fn a_rebuild_solution_has_no_unknown_projects(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![Script::rebuilding(0)]).await;

    harness.rebuild(cx);

    let message = harness.toast(&result_id(), cx).expect("a result toast");
    assert_eq!(message, "Build succeeded: 4 warnings");
    assert!(!message.contains(UP_TO_DATE_SENTENCE));
}

#[gpui::test]
async fn a_build_run_between_two_builds_marks_the_project_unknown(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(1)],
    )
    .await;
    harness.rebuild(cx);
    // The Tests panel's `dotnet test` or a terminal rewrites Lib.dll outside any Zed build.
    harness.fs.touch_path(LIB_DLL).await;

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 4), "Lib's entries stay");
    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some(
            "Build succeeded: 4 warnings. 1 project was built outside this list or not seen before, so its warnings may be missing: Rebuild to refresh."
        )
    );
}

#[gpui::test]
async fn an_output_restored_by_the_obj_copy_with_its_old_mtime_is_up_to_date(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(1)],
    )
    .await;
    harness.rebuild(cx);
    let stamp = harness
        .fs
        .metadata(LIB_DLL.as_ref())
        .await
        .expect("the stat works")
        .expect("Lib.dll exists")
        .mtime
        .timestamp_for_user();
    harness
        .fs
        .remove_file(LIB_DLL.as_ref(), Default::default())
        .await
        .expect("Lib.dll is removed");
    let mut scripts = harness.launcher.scripts.lock().expect("scripts");
    let next = scripts.front_mut().expect("the build script");
    next.restore.push((LIB_DLL.to_string(), stamp));
    drop(scripts);

    harness.build(cx);

    assert_eq!(
        harness.counts(cx),
        (0, 4),
        "CoreCompile was skipped, Lib's entries stay"
    );
    let message = harness.toast(&result_id(), cx).expect("a result toast");
    assert_eq!(message, "Build succeeded: 4 warnings");
}

#[gpui::test]
async fn a_build_run_between_two_builds_after_a_save_is_not_silent(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(1)],
    )
    .await;
    harness.rebuild(cx);
    let buffer = harness.open(UTIL, cx).await;
    harness.fs.touch_path(LIB_DLL).await;
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// ")], None, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.counts(cx),
        (0, 3),
        "the edit retired the entries of Util.cs"
    );

    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 3));
    let message = harness.toast(&result_id(), cx).expect("a result toast");
    assert!(
        message.contains("1 project was built outside this list"),
        "{message}"
    );
}

#[gpui::test]
async fn a_file_edited_between_builds_is_not_resurrected_by_the_next_incremental_build(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(1)],
    )
    .await;
    harness.rebuild(cx);
    let buffer = harness.open(UTIL, cx).await;
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// ")], None, cx));
    cx.run_until_parked();

    // Lib did not compile in this build.
    harness.build(cx);

    assert_eq!(
        harness.build_paths(cx),
        vec!["Core/Shape.cs", "Multi/Thing.cs"]
    );
    assert!(
        harness
            .known(cx)
            .iter()
            .any(|known| known.contains("Util.cs")),
        "the disk still holds what the build read, so the entries wait out of view"
    );
}

#[gpui::test]
async fn an_edit_that_is_undone_gets_its_problems_back_at_the_next_incremental_build(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::step(1)],
    )
    .await;
    harness.rebuild(cx);
    let buffer = harness.open(UTIL, cx).await;
    assert_eq!(harness.counts(cx), (0, 4));
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// ")], None, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.counts(cx),
        (0, 3),
        "the edit hides the file's entries"
    );
    buffer.update(cx, |buffer, cx| buffer.undo(cx));
    cx.run_until_parked();
    assert!(
        !buffer.read_with(cx, |buffer, _| buffer.is_dirty()),
        "the buffer is clean again"
    );

    // Lib did not compile in this build, and the file on disk never changed.
    harness.build(cx);

    assert_eq!(harness.counts(cx), (0, 4));
    assert!(harness.build_paths(cx).contains(&"Lib/Util.cs".to_string()));
}

#[gpui::test]
async fn publish_keeps_unattached_diagnostics_that_have_an_owner_in_known(cx: &mut TestAppContext) {
    // Synthetic: a tool diagnostic without a file, printed for Lib while it compiles.
    let first = Script::of(
        "  Lib -> /root/Lib/bin/Debug/net11.0/Lib.dll\n\
         CSC : warning CS8032: m [/root/Lib/Lib.csproj]",
        0,
    )
    .touching(&[LIB_DLL]);
    let second = Script::of("  Lib -> /root/Lib/bin/Debug/net11.0/Lib.dll", 0);
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![first, second]).await;
    harness.rebuild(cx);
    assert_eq!(harness.known(cx), vec!["CSC CS8032 0".to_string()]);
    assert_eq!(
        harness.counts(cx),
        (0, 0),
        "an unattached warning is counted nowhere"
    );

    harness.build(cx);

    assert_eq!(
        harness.known(cx),
        vec!["CSC CS8032 0".to_string()],
        "Lib did not compile, so what it printed stays"
    );
    assert_eq!(harness.counts(cx), (0, 0));
}

#[gpui::test]
async fn the_arguments_follow_the_command(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        tree(),
        vec![Script::clean(), Script::clean(), Script::clean()],
    )
    .await;

    harness.build(cx);
    harness.rebuild(cx);
    harness.run(
        BuildAction::Clean,
        BuildTarget::Solution(PathBuf::from("/root/App.slnx")),
        cx,
    );

    let launched = harness.launched();
    assert_eq!(launched.len(), 3);
    assert_eq!(
        launched[0].arguments,
        build_command_arguments(BuildCommand::Build, "/root/App.slnx")
    );
    assert!(
        !launched[0]
            .arguments
            .contains(&"--no-incremental".to_string())
    );
    assert_eq!(
        launched[1].arguments,
        build_command_arguments(BuildCommand::Rebuild, "/root/App.slnx")
    );
    assert!(
        launched[1]
            .arguments
            .contains(&"--no-incremental".to_string())
    );
    assert_eq!(
        launched[2].arguments,
        build_command_arguments(BuildCommand::Clean, "/root/App.slnx")
    );
    assert_eq!(launched[2].arguments[0], "clean");
    for invocation in launched {
        assert_eq!(invocation.directory, PathBuf::from("/root"));
    }
}

#[gpui::test]
async fn clean_runs_dotnet_clean_and_keeps_the_problems(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::rebuilding(0), Script::clean(), Script::of("", 1)],
    )
    .await;
    harness.rebuild(cx);
    let clean = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.run(
            BuildAction::Clean,
            BuildTarget::Solution(PathBuf::from("/root/App.slnx")),
            cx,
        )
    };

    clean(&harness, cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Clean succeeded")
    );
    assert!(recorded_toast(&result_id(), cx).expect("recorded").1);
    assert_eq!(
        harness.counts(cx),
        (0, 4),
        "a clean does not touch the list"
    );

    clean(&harness, cx);

    assert_eq!(
        harness.toast(&result_id(), cx).as_deref(),
        Some("Clean failed: dotnet clean exited with code 1")
    );
    assert_eq!(harness.counts(cx), (0, 4));
}

#[gpui::test]
async fn a_menu_action_builds_the_project_it_names(cx: &mut TestAppContext) {
    let (harness, cx) = setup_tree(cx, sample_tree(), vec![Script::clean()]).await;

    harness.run(
        BuildAction::Rebuild,
        BuildTarget::Project(PathBuf::from("/root/Lib/Lib.csproj")),
        cx,
    );

    let launched = harness.launched();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0].arguments,
        build_command_arguments(BuildCommand::Rebuild, "/root/Lib/Lib.csproj")
    );
    assert_eq!(launched[0].directory, PathBuf::from("/root/Lib"));
    let (message, ..) = recorded_toast(&progress_id(), cx).expect("the progress toast");
    assert_eq!(message, "Rebuilding Lib.csproj...");
}

#[gpui::test]
async fn a_folder_action_builds_through_a_solution_filter(cx: &mut TestAppContext) {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/dotnet-build-filter-test");
    cx.update(|cx| cx.set_global(FilterDirectory(directory.clone())));
    let (harness, cx) = setup_tree(
        cx,
        sample_tree(),
        vec![Script::clean(), Script::failing_to_start()],
    )
    .await;
    let folder = BuildTarget::Folder {
        solution: PathBuf::from("/root/App.slnx"),
        projects: vec!["Core/Core.csproj".to_string(), "Lib/Lib.csproj".to_string()],
        name: "Src".to_string(),
    };

    harness.run(BuildAction::Build, folder.clone(), cx);

    let launched = harness.launched();
    let filter = PathBuf::from(&launched[0].arguments[1]);
    assert!(filter.starts_with(&directory), "{filter:?}");
    assert_eq!(filter.extension().and_then(|e| e.to_str()), Some("slnf"));
    assert_eq!(launched[0].directory, PathBuf::from("/root"));
    let written = harness.launcher.filters.lock().expect("filters").clone();
    let text = &written
        .iter()
        .find(|(path, _)| *path == filter)
        .expect("filter written")
        .1;
    let value: serde_json::Value = serde_json::from_str(text).expect("a JSON filter");
    assert_eq!(
        value,
        json!({"solution": {"path": "/root/App.slnx", "projects": ["Core/Core.csproj", "Lib/Lib.csproj"]}})
    );
    assert!(
        !filter.exists(),
        "the filter is deleted when the build ends"
    );
    let (message, ..) = recorded_toast(&progress_id(), cx).expect("the progress toast");
    assert_eq!(message, "Building Src...");

    harness.run(BuildAction::Rebuild, folder, cx);

    let launched = harness.launched();
    let second = PathBuf::from(&launched[1].arguments[1]);
    assert_ne!(second, filter);
    assert!(
        !second.exists(),
        "a build that could not start leaves no filter"
    );
    std::fs::remove_dir(&directory).ok();
}

#[gpui::test]
async fn the_sample_replay_equals_a_full_rebuild_at_the_start_and_the_end(cx: &mut TestAppContext) {
    let mut scripts = vec![Script::rebuilding(0)];
    scripts.extend((1..=9).map(Script::step));
    let (harness, cx) = setup_tree(cx, sample_tree(), scripts).await;
    harness.rebuild(cx);
    assert_eq!(harness.counts(cx), (0, 4));

    for _ in 1..=9 {
        harness.build(cx);
        assert!(
            !harness
                .toast(&result_id(), cx)
                .is_some_and(|message| message.contains(UP_TO_DATE_SENTENCE))
        );
    }

    assert_eq!(harness.counts(cx), (0, 4));
    assert_eq!(
        harness.build_paths(cx),
        sample_root_projects()
            .iter()
            .map(|project| {
                let directory = project
                    .trim_start_matches("/root/")
                    .split('/')
                    .next()
                    .unwrap_or_default();
                match directory {
                    "Core" => "Core/Shape.cs",
                    "Lib" => "Lib/Util.cs",
                    _ => "Multi/Thing.cs",
                }
                .to_string()
            })
            .collect::<Vec<_>>()
    );
}

#[gpui::test]
async fn watcher_subtree_remove_and_readd_during_build_does_not_hide_warnings(
    cx: &mut TestAppContext,
) {
    let (script, release) = Script::both().held();
    let (harness, cx) = setup(cx, vec![script]).await;
    let worktree_id = harness.project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("visible worktree")
            .read(cx)
            .id()
    });
    harness.build(cx);

    let removed_changes: worktree::UpdatedEntriesSet = Arc::from([
        (
            Arc::from(util::rel_path::rel_path("Lib/Greeter.cs")),
            worktree::ProjectEntryId::from_usize(9001),
            worktree::PathChange::Removed,
        ),
        (
            Arc::from(util::rel_path::rel_path("Syntax/Program.cs")),
            worktree::ProjectEntryId::from_usize(9002),
            worktree::PathChange::Removed,
        ),
    ]);
    let readded_changes: worktree::UpdatedEntriesSet = Arc::from([
        (
            Arc::from(util::rel_path::rel_path("Lib/Greeter.cs")),
            worktree::ProjectEntryId::from_usize(9003),
            worktree::PathChange::Added,
        ),
        (
            Arc::from(util::rel_path::rel_path("Syntax/Program.cs")),
            worktree::ProjectEntryId::from_usize(9004),
            worktree::PathChange::Added,
        ),
    ]);

    cx.update(|_, cx| {
        let problems = cx
            .global::<TestProblems>()
            .0
            .last()
            .expect("problems")
            .clone();
        problems.update(cx, |problems, cx| {
            problems.on_entries_changed(worktree_id, &removed_changes, cx);
            problems.on_entries_changed(worktree_id, &readded_changes, cx);
        });
    });
    cx.run_until_parked();

    release.send(()).ok();
    cx.run_until_parked();

    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"]
    );
    assert_eq!(harness.counts(cx), (5, 2));
}

#[gpui::test]
async fn watcher_subtree_remove_and_readd_after_build_preserves_warnings_until_actual_delete(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::both()]).await;
    let worktree_id = harness.project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("visible worktree")
            .read(cx)
            .id()
    });

    harness.build(cx);
    cx.run_until_parked();
    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"]
    );
    assert_eq!(harness.counts(cx), (5, 2));

    let removed_changes: worktree::UpdatedEntriesSet = Arc::from([(
        Arc::from(util::rel_path::rel_path("Lib/Greeter.cs")),
        worktree::ProjectEntryId::from_usize(9101),
        worktree::PathChange::Removed,
    )]);
    let readded_changes: worktree::UpdatedEntriesSet = Arc::from([(
        Arc::from(util::rel_path::rel_path("Lib/Greeter.cs")),
        worktree::ProjectEntryId::from_usize(9102),
        worktree::PathChange::Added,
    )]);

    // Transient watcher subtree rescan while Lib/Greeter.cs still exists untouched on disk.
    cx.update(|_, cx| {
        let problems = cx
            .global::<TestProblems>()
            .0
            .last()
            .expect("problems")
            .clone();
        problems.update(cx, |problems, cx| {
            problems.on_entries_changed(worktree_id, &removed_changes, cx);
            problems.on_entries_changed(worktree_id, &readded_changes, cx);
        });
    });
    cx.run_until_parked();

    assert_eq!(
        harness.build_paths(cx),
        vec!["Lib/Greeter.cs", "Syntax/Program.cs"],
        "diagnostics stay when file still exists on disk with unchanged mtime"
    );
    assert_eq!(harness.counts(cx), (5, 2));

    // Actual deletion on disk clears only the deleted file's diagnostics.
    harness
        .fs
        .remove_file(GREETER.as_ref(), Default::default())
        .await
        .expect("remove Greeter.cs");
    cx.run_until_parked();

    assert_eq!(harness.build_paths(cx), vec!["Syntax/Program.cs"]);
    assert_eq!(harness.counts(cx), (3, 0));
}

#[gpui::test]
async fn build_output_streams_to_terminal_tab_without_stealing_editor_focus(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![Script::sample()]).await;
    harness.workspace.update_in(cx, |workspace, window, cx| {
        let terminal_panel =
            cx.new(|cx| terminal_view::terminal_panel::TerminalPanel::new(workspace, window, cx));
        workspace.add_panel(terminal_panel, window, cx);
    });
    let editor_item = harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            let project_path = harness
                .project
                .read(cx)
                .find_project_path(std::path::Path::new(GREETER), cx)
                .expect("greeter path");
            workspace.open_path(project_path, None, true, window, cx)
        })
        .await
        .expect("open greeter");
    cx.run_until_parked();

    let editor_focus_before = harness
        .workspace
        .read_with(cx, |_, cx| editor_item.item_focus_handle(cx));
    harness.workspace.update_in(cx, |_, window, cx| {
        window.focus(&editor_focus_before, cx);
    });

    harness.build(cx);
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();

    let problems = cx.read(|cx| {
        cx.global::<TestProblems>()
            .0
            .last()
            .expect("problems")
            .clone()
    });
    let output_pane = problems.read_with(cx, |problems, _| problems.output().clone());
    let history = output_pane.read_with(cx, |output, _| output.history_text());
    assert!(history.contains("=== Build App.slnx ==="), "{history}");
    assert!(history.contains("dotnet build"), "{history}");
    assert!(history.contains("\x1b[31m"), "error colored: {history}");
    assert!(history.contains("\x1b[33m"), "warning colored: {history}");
    assert!(
        history.contains("Build failed: 2 errors, 2 warnings"),
        "{history}"
    );

    let focused_is_editor = harness
        .workspace
        .update_in(cx, |_, window, _| editor_focus_before.is_focused(window));
    assert!(
        focused_is_editor,
        "starting a build must keep keyboard focus in the editor"
    );

    let used_lines = harness.workspace.update_in(cx, |_, window, cx| {
        let terminal = output_pane
            .read(cx)
            .terminal()
            .expect("terminal tab opened")
            .clone();
        terminal.update(cx, |terminal, cx| {
            terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
            terminal.used_lines()
        })
    });
    assert!(
        used_lines >= 4,
        "expected streamed lines in terminal, got {used_lines}"
    );

    let tab_title = harness.workspace.read_with(cx, |workspace, cx| {
        workspace
            .panel::<terminal_view::terminal_panel::TerminalPanel>(cx)
            .and_then(|panel| {
                panel
                    .read(cx)
                    .panes()
                    .first()
                    .and_then(|pane| pane.read(cx).active_item())
                    .map(|item| item.tab_content_text(0, cx).to_string())
            })
    });
    assert_eq!(tab_title.as_deref(), Some("Build Output"));
}

#[gpui::test]
async fn build_problems_panel_groups_filters_and_navigates_on_activation(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![Script::both()]).await;
    let load_task = harness.workspace.update_in(cx, |workspace, window, cx| {
        crate::build_problems_panel::BuildProblemsPanel::load(
            workspace.weak_handle(),
            window.to_async(cx),
        )
    });
    let panel = load_task.await.expect("load panel");
    harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    cx.run_until_parked();

    harness.build(cx);
    cx.run_until_parked();

    let row_count = panel.update(cx, |panel, cx| panel.rows(cx).len());
    assert!(row_count > 4, "expected grouped rows, got {row_count}");

    panel.update(cx, |panel, cx| panel.toggle_errors(cx));
    let warning_only_count = panel.update(cx, |panel, cx| {
        panel
            .rows(cx)
            .iter()
            .filter(|row| {
                matches!(
                    &row.kind,
                    crate::build_problems_panel::ProblemRowKind::Diagnostic { .. }
                )
            })
            .count()
    });
    assert_eq!(
        warning_only_count, 2,
        "only warnings remain when errors toggled off"
    );

    panel.update(cx, |panel, cx| panel.toggle_warnings(cx));
    let none_count = panel.update(cx, |panel, cx| panel.rows(cx).len());
    assert_eq!(none_count, 0);
    panel.update(cx, |panel, cx| {
        panel.toggle_errors(cx);
        panel.toggle_warnings(cx);
    });
    panel.update_in(cx, |panel, window, cx| {
        panel.set_filter_text("Greeter", window, cx)
    });
    let diag_index = panel.update(cx, |panel, cx| {
        panel
            .rows(cx)
            .iter()
            .position(|row| {
                matches!(
                    &row.kind,
                    crate::build_problems_panel::ProblemRowKind::Diagnostic { .. }
                )
            })
            .expect("diagnostic row for Greeter")
    });

    panel.update_in(cx, |panel, window, cx| {
        panel.activate_index(diag_index, window, cx)
    });
    cx.run_until_parked();

    let active_title = harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .map(|item| item.tab_content_text(0, cx).to_string())
    });
    assert_eq!(active_title.as_deref(), Some("Greeter.cs"));
}

#[gpui::test]
async fn build_solution_and_problems_panel_follow_active_worktree(cx: &mut TestAppContext) {
    let second_log = "\
  /second/App2/Program.cs(1,1): warning CS0219: Unused in second [/second/App2/App2.csproj]\n";
    let (harness, cx) = setup(
        cx,
        vec![Script::both(), Script::of(second_log, 0), Script::both()],
    )
    .await;

    harness
        .fs
        .insert_tree(
            "/second",
            json!({
                "Second.slnx": "<Solution><Project Path=\"App2/App2.csproj\" /></Solution>",
                "App2": {
                    "App2.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>",
                    "Program.cs": "class SecondProgram {}",
                },
            }),
        )
        .await;
    let second_wt = harness
        .project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(std::path::Path::new("/second"), true, cx)
        })
        .await
        .expect("add second worktree")
        .0;
    let wt2 = second_wt.read_with(cx, |wt, _| wt.id());
    let wt1 = harness.project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .find(|wt| wt.read(cx).id() != wt2)
            .expect("first worktree")
            .read(cx)
            .id()
    });

    let load_task = harness.workspace.update_in(cx, |workspace, window, cx| {
        crate::build_problems_panel::BuildProblemsPanel::load(
            workspace.weak_handle(),
            window.to_async(cx),
        )
    });
    let panel = load_task.await.expect("load panel");
    harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    cx.run_until_parked();

    // 1. Build first solution.
    harness.build(cx);
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 1);
    assert!(
        harness.launched()[0]
            .arguments
            .iter()
            .any(|arg| arg == "/root/App.slnx")
    );
    assert!(
        panel.update(cx, |panel, cx| panel.rows(cx).iter().any(|row| {
            matches!(
                &row.kind,
                crate::build_problems_panel::ProblemRowKind::Project { title, .. }
                    if title.as_ref() == "Lib"
            )
        }))
    );

    // 2. Switch top-left folder to wt2: panel hides Solution 1's problems until Solution 2 is built.
    harness.project.update(cx, |project, cx| {
        project.set_active_worktree(wt2, cx);
    });
    cx.run_until_parked();
    assert_eq!(panel.update(cx, |panel, cx| panel.rows(cx).len()), 0);

    // 3. BuildSolution now builds /second/Second.slnx and populates Solution 2 diagnostics.
    harness.build(cx);
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 2);
    assert!(
        harness.launched()[1]
            .arguments
            .iter()
            .any(|arg| arg == "/second/Second.slnx")
    );
    let second_rows: Vec<String> = panel.update(cx, |panel, cx| {
        panel
            .rows(cx)
            .iter()
            .filter_map(|row| match &row.kind {
                crate::build_problems_panel::ProblemRowKind::Project { title, .. } => {
                    Some(title.to_string())
                }
                _ => None,
            })
            .collect()
    });
    assert_eq!(second_rows, vec!["App2".to_string()]);

    // 4. Switch back to wt1: Solution 1 diagnostics are still preserved and Rebuild targets Solution 1.
    harness.project.update(cx, |project, cx| {
        project.set_active_worktree(wt1, cx);
    });
    cx.run_until_parked();
    let first_rows: Vec<String> = panel.update(cx, |panel, cx| {
        panel
            .rows(cx)
            .iter()
            .filter_map(|row| match &row.kind {
                crate::build_problems_panel::ProblemRowKind::Project { title, .. } => {
                    Some(title.to_string())
                }
                _ => None,
            })
            .collect()
    });
    assert_eq!(first_rows, vec!["Lib".to_string(), "Syntax".to_string()]);

    let problems = cx.read(|cx| cx.global::<TestProblems>().0[0].clone());
    problems.update(cx, |problems, cx| {
        problems.rebuild_last_or_solution(None, cx);
    });
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 3);
    assert!(
        harness.launched()[2]
            .arguments
            .iter()
            .any(|arg| arg == "/root/App.slnx")
    );
}
