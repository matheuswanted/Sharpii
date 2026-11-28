use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, anyhow};
use fs::FakeFs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Entity, TestAppContext, VisualTestContext};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    build_problems::output_for_workspace,
    build_problems_tests::recorded_toast,
    solution_edit::{SolutionEditResult, add_existing_project, remove_from_solution},
    test_runner::{DotnetInvocation, ProcessEvent, ProcessLauncher, RunningProcess, TestLauncher},
};

// source: `dotnet sln Demo.slnx add Lib/Lib.csproj`, first run (exit 0)
const SLN_ADDED: &str = include_str!("../../dotnet/src/fixtures_templates/sln_add_added.txt");
// source: the same command run a second time (exit 0)
const SLN_ALREADY: &str = include_str!("../../dotnet/src/fixtures_templates/sln_add_already.txt");
// source: `dotnet sln Demo.slnx add Nope/Nope.csproj` (exit 1)
const SLN_NOT_FOUND: &str =
    include_str!("../../dotnet/src/fixtures_templates/sln_add_notfound.txt");
// source: `dotnet sln Demo.slnx remove Lib/Lib.csproj` (exit 0)
const SLN_REMOVED: &str =
    include_str!("../../dotnet/src/fixtures_templates/sln_remove_removed.txt");
// source: the same command run a second time (exit 0)
const SLN_REMOVE_MISSING: &str =
    include_str!("../../dotnet/src/fixtures_templates/sln_remove_missing.txt");

struct FakeDotnet {
    replies: Mutex<VecDeque<(i32, String)>>,
    launched: Mutex<Vec<DotnetInvocation>>,
}

impl ProcessLauncher for FakeDotnet {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        self.launched
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(invocation);
        let (code, text) = self
            .replies
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .pop_front()
            .context("no reply for this launch")?;
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, _kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        cx.background_spawn(async move {
            for line in text.lines() {
                events_sender
                    .unbounded_send(ProcessEvent::Line(line.to_string()))
                    .ok();
            }
            events_sender
                .unbounded_send(ProcessEvent::Exited(Some(code)))
                .ok();
        })
        .detach();
        Ok(RunningProcess::new(events, kill_sender))
    }
}

struct Harness {
    workspace: Entity<Workspace>,
    launcher: Arc<FakeDotnet>,
    calls: Arc<Mutex<Vec<String>>>,
    _buffer: Option<Entity<language::Buffer>>,
    _lsp_handle: Option<project::lsp_store::OpenLspBufferHandle>,
}

fn tree() -> serde_json::Value {
    json!({
        "Demo.slnx": "<Solution />",
        "Greeter.cs": "class Greeter {}\n",
        "notes.txt": "not a project",
        "Lib": { "Lib.csproj": "<Project />\n" },
        "sln": { "Nested.slnx": "<Solution />" },
    })
}

/// The production wiring: `build_problems::init` before the workspace exists and a fake `dotnet`
/// in place of the process. With `roslyn`, a fake language server that records what it is told.
async fn setup<'a>(
    cx: &'a mut TestAppContext,
    replies: Vec<(i32, &str)>,
    roslyn: bool,
) -> (Harness, &'a mut VisualTestContext) {
    let fs = FakeFs::new(cx.executor());
    let launcher = Arc::new(FakeDotnet {
        replies: Mutex::new(
            replies
                .into_iter()
                .map(|(code, text)| (code, text.to_string()))
                .collect(),
        ),
        launched: Mutex::default(),
    });
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(TestLauncher(launcher.clone()));
        crate::build_problems::init(cx);
    });
    fs.insert_tree(path!("/root"), tree()).await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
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
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_receiver = roslyn.then(|| {
        language_registry.register_fake_lsp(
            "CSharp",
            FakeLspAdapter {
                name: "roslyn",
                initializer: Some(Box::new({
                    let calls = calls.clone();
                    move |server| {
                        let recorded = calls.clone();
                        server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>(
                            move |params, _| {
                                let changes: Vec<String> = params
                                    .changes
                                    .iter()
                                    .map(|change| {
                                        let kind = if change.typ == lsp::FileChangeType::CREATED {
                                            "created"
                                        } else if change.typ == lsp::FileChangeType::CHANGED {
                                            "changed"
                                        } else {
                                            "other"
                                        };
                                        format!(
                                            "{kind} {}",
                                            change
                                                .uri
                                                .to_file_path()
                                                .expect("a file uri")
                                                .to_string_lossy()
                                        )
                                    })
                                    .collect();
                                recorded
                                    .lock()
                                    .expect("the call record is not poisoned")
                                    .push(changes.join(", "));
                            },
                        );
                    }
                })),
                ..FakeLspAdapter::default()
            },
        )
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let (mut buffer, mut lsp_handle) = (None, None);
    if let Some(mut receiver) = server_receiver {
        let (opened, handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/root/Greeter.cs"), cx)
            })
            .await
            .expect("the file opens");
        buffer = Some(opened);
        lsp_handle = Some(handle);
        receiver.next().await.expect("the fake server starts");
    }
    cx.run_until_parked();
    (
        Harness {
            workspace,
            launcher,
            calls,
            _buffer: buffer,
            _lsp_handle: lsp_handle,
        },
        cx,
    )
}

impl Harness {
    fn commands(&self) -> Vec<(Vec<String>, PathBuf)> {
        self.launcher
            .launched
            .lock()
            .expect("the launch record is not poisoned")
            .iter()
            .map(|invocation| (invocation.arguments.clone(), invocation.directory.clone()))
            .collect()
    }

    fn environments(&self) -> Vec<Option<String>> {
        self.launcher
            .launched
            .lock()
            .expect("the launch record is not poisoned")
            .iter()
            .map(|invocation| {
                invocation
                    .environment
                    .get("DOTNET_CLI_UI_LANGUAGE")
                    .cloned()
            })
            .collect()
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("the call record is not poisoned")
            .clone()
    }

    fn toast(&self, cx: &VisualTestContext) -> Option<(String, bool)> {
        recorded_toast(&NotificationId::unique::<SolutionEditResult>(), cx)
            .map(|(message, autohide, _)| (message, autohide))
    }

    fn build_output(&self, cx: &mut VisualTestContext) -> String {
        let output = cx
            .read(|cx| output_for_workspace(&self.workspace.downgrade(), cx))
            .expect("the workspace has a build output");
        output.read_with(cx, |output, _| output.history_text())
    }

    /// Chooses `Add Existing Project…` and answers the file dialog with `picked`.
    fn add(
        &self,
        solution: &str,
        folder: Option<&str>,
        picked: Option<&str>,
        cx: &mut VisualTestContext,
    ) {
        let workspace = self.workspace.downgrade();
        let solution = PathBuf::from(solution);
        let folder = folder.map(str::to_string);
        cx.update(|window, cx| add_existing_project(workspace, solution, folder, window, cx));
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            picked.map(|picked| vec![PathBuf::from(picked)])
        });
        cx.run_until_parked();
    }

    fn remove(&self, solution: &str, project: &str, answer: &str, cx: &mut VisualTestContext) {
        self.remove_as(solution, project, answer, false, cx)
    }

    fn remove_as(
        &self,
        solution: &str,
        project: &str,
        answer: &str,
        missing: bool,
        cx: &mut VisualTestContext,
    ) {
        let workspace = self.workspace.downgrade();
        let (solution, project) = (PathBuf::from(solution), PathBuf::from(project));
        cx.update(|window, cx| {
            remove_from_solution(
                workspace,
                solution,
                project,
                "Lib".to_string(),
                missing,
                window,
                cx,
            )
        });
        let prompt = cx.pending_prompt().expect("a confirmation is asked");
        assert_eq!(prompt.0, "Remove Lib from the solution?");
        if missing {
            assert!(
                prompt
                    .1
                    .contains("The project file is already missing from disk."),
                "{}",
                prompt.1
            );
            assert!(!prompt.1.contains("stay on disk"), "{}", prompt.1);
        } else {
            assert!(prompt.1.contains("files stay on disk"), "{}", prompt.1);
        }
        assert!(prompt.1.contains("Demo.slnx"), "{}", prompt.1);
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
    }
}

#[gpui::test]
async fn adding_to_the_root_runs_sln_add_in_root_in_the_solution_directory(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![(0, SLN_ADDED)], false).await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );

    assert_eq!(
        harness.commands(),
        vec![(
            [
                "sln",
                path!("/root/Demo.slnx"),
                "add",
                path!("/root/Lib/Lib.csproj"),
                "--in-root"
            ]
            .map(String::from)
            .to_vec(),
            PathBuf::from(path!("/root"))
        )]
    );
    assert_eq!(harness.environments(), vec![Some("en".to_string())]);
    assert_eq!(
        harness.toast(cx),
        Some(("Added Lib.csproj to Demo.slnx.".to_string(), true))
    );
    let output = harness.build_output(cx);
    assert!(
        output.contains("Project `Lib/Lib.csproj` added to the solution."),
        "{output}"
    );
    assert!(output.contains("$ dotnet sln "), "{output}");
    assert!(
        output.contains("Added Lib.csproj to Demo.slnx."),
        "{output}"
    );
}

#[gpui::test]
async fn adding_to_a_folder_passes_the_folder_path_and_runs_where_the_solution_is(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![(0, SLN_ADDED)], false).await;

    harness.add(
        path!("/root/sln/Nested.slnx"),
        Some("Apps/Libs"),
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );

    assert_eq!(
        harness.commands(),
        vec![(
            [
                "sln",
                path!("/root/sln/Nested.slnx"),
                "add",
                path!("/root/Lib/Lib.csproj"),
                "--solution-folder",
                "Apps/Libs"
            ]
            .map(String::from)
            .to_vec(),
            PathBuf::from(path!("/root/sln"))
        )]
    );
}

#[gpui::test]
async fn cancelling_the_file_dialog_runs_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![], false).await;

    harness.add(path!("/root/Demo.slnx"), None, None, cx);

    assert_eq!(harness.commands(), vec![]);
    assert_eq!(harness.toast(cx), None);
}

#[gpui::test]
async fn a_file_that_is_not_a_project_runs_nothing_and_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![], false).await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/notes.txt")),
        cx,
    );

    assert_eq!(harness.commands(), vec![]);
    assert_eq!(
        harness.toast(cx),
        Some((
            "notes.txt is not a project file (.csproj, .fsproj or .vbproj).".to_string(),
            false
        ))
    );
}

#[gpui::test]
async fn fsproj_and_vbproj_files_are_accepted_whatever_their_case(cx: &mut TestAppContext) {
    // synthetic: the dialog hands back paths that need not exist
    let (harness, cx) = setup(cx, vec![(0, SLN_ADDED), (0, SLN_ADDED)], false).await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/F/F.FSPROJ")),
        cx,
    );
    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/V/V.vbproj")),
        cx,
    );

    assert_eq!(harness.commands().len(), 2);
}

#[gpui::test]
async fn an_add_that_finds_the_project_already_there_says_so_and_does_not_notify(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![(0, SLN_ALREADY)], true).await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );

    assert_eq!(
        harness.toast(cx),
        Some(("Lib.csproj is already in Demo.slnx.".to_string(), true))
    );
    assert_eq!(harness.calls(), Vec::<String>::new());
}

#[gpui::test]
async fn failed_adds_say_why_and_keep_the_toast(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        vec![
            (1, SLN_NOT_FOUND),
            (1, "Invalid solution `Demo.slnx`.\n"),
            (0, "garbage"),
        ],
        true,
    )
    .await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Nope/Nope.csproj")),
        cx,
    );
    assert_eq!(
        harness.toast(cx),
        Some((
            format!(
                "dotnet sln could not find {}. Nothing was added to Demo.slnx.",
                path!("/root/Nope/Nope.csproj")
            ),
            false
        ))
    );

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );
    assert_eq!(
        harness.toast(cx),
        Some((
            "Could not add Lib.csproj to Demo.slnx. dotnet sln said: Invalid solution `Demo.slnx`."
                .to_string(),
            false
        ))
    );

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );
    assert_eq!(
        harness.toast(cx),
        Some((
            "Could not add Lib.csproj to Demo.slnx. dotnet sln said: garbage".to_string(),
            false
        ))
    );
    assert_eq!(harness.calls(), Vec::<String>::new(), "nothing changed");
}

#[gpui::test]
async fn removing_runs_sln_remove_after_the_confirmation(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![(0, SLN_REMOVED)], false).await;

    harness.remove(
        path!("/root/Demo.slnx"),
        path!("/root/Lib/Lib.csproj"),
        "Remove",
        cx,
    );

    assert_eq!(
        harness.commands(),
        vec![(
            [
                "sln",
                path!("/root/Demo.slnx"),
                "remove",
                path!("/root/Lib/Lib.csproj")
            ]
            .map(String::from)
            .to_vec(),
            PathBuf::from(path!("/root"))
        )]
    );
    assert_eq!(harness.environments(), vec![Some("en".to_string())]);
    assert_eq!(
        harness.toast(cx),
        Some((
            "Removed Lib from Demo.slnx. Its files are still on disk.".to_string(),
            true
        ))
    );
    assert!(
        harness
            .build_output(cx)
            .contains("removed from the solution.")
    );
}

#[gpui::test]
async fn cancelling_the_confirmation_removes_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![], false).await;

    harness.remove(
        path!("/root/Demo.slnx"),
        path!("/root/Lib/Lib.csproj"),
        "Cancel",
        cx,
    );

    assert_eq!(harness.commands(), vec![]);
    assert_eq!(harness.toast(cx), None);
}

#[gpui::test]
async fn removing_a_project_that_is_not_in_the_solution_says_so_and_does_not_notify(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![(0, SLN_REMOVE_MISSING)], true).await;

    harness.remove(
        path!("/root/Demo.slnx"),
        path!("/root/Lib/Lib.csproj"),
        "Remove",
        cx,
    );

    assert_eq!(
        harness.toast(cx),
        Some((
            "dotnet sln could not find Lib in Demo.slnx. Nothing was removed.".to_string(),
            false
        ))
    );
    assert_eq!(harness.calls(), Vec::<String>::new());
}

#[gpui::test]
async fn a_failed_remove_says_what_dotnet_said(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![(1, "Invalid solution `Demo.slnx`.\n")], false).await;

    harness.remove(
        path!("/root/Demo.slnx"),
        path!("/root/Lib/Lib.csproj"),
        "Remove",
        cx,
    );

    assert_eq!(
        harness.toast(cx),
        Some((
            "Could not remove Lib from Demo.slnx. dotnet sln said: Invalid solution `Demo.slnx`."
                .to_string(),
            false
        ))
    );
}

#[gpui::test]
async fn the_language_server_learns_of_the_added_project_and_the_changed_solution(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, vec![(0, SLN_ADDED), (0, SLN_REMOVED)], true).await;

    harness.add(
        path!("/root/Demo.slnx"),
        None,
        Some(path!("/root/Lib/Lib.csproj")),
        cx,
    );
    harness.remove(
        path!("/root/Demo.slnx"),
        path!("/root/Lib/Lib.csproj"),
        "Remove",
        cx,
    );

    assert_eq!(
        harness.calls(),
        vec![
            format!(
                "created {}, changed {}",
                path!("/root/Lib/Lib.csproj"),
                path!("/root/Demo.slnx")
            ),
            format!("changed {}", path!("/root/Demo.slnx")),
        ]
    );
}

#[gpui::test]
async fn removing_a_missing_project_does_not_say_its_files_stay_on_disk(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, vec![(0, SLN_REMOVED)], false).await;

    harness.remove_as(
        path!("/root/Demo.slnx"),
        path!("/root/Gone/Gone.csproj"),
        "Remove",
        true,
        cx,
    );

    assert_eq!(harness.commands().len(), 1, "the removal still runs");
}
