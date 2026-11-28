use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use dotnet::{SolutionFormat, template_cache_path};
use fs::{FakeFs, Fs as _};
use futures::{StreamExt as _, channel::oneshot};
use gpui::{App, AppContext as _, Context, Entity, TestAppContext, VisualTestContext, Window};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    build_problems::output_for_workspace,
    build_problems_tests::recorded_toast,
    new_project::{
        Entry, LanguageFilter, Mode, NewProject, NewProjectMessage, NewProjectModal,
        NewProjectProgress, NewProjectResult, NewSolution,
    },
    restore::{RestorableProjects, RestoreProjects, RestoreResult},
    test_runner::{DotnetInvocation, ProcessEvent, ProcessLauncher, RunningProcess, TestLauncher},
};

// source: excerpt of the SDK 11.0.100 template cache, see crates/dotnet/src/templates.rs
const CACHE: &str = include_str!("../../dotnet/src/fixtures_templates/templatecache_excerpt.json");
// source: `dotnet new list --columns-all` run with SDK 11.0.100 (49 templates)
const LIST_TABLE: &str =
    include_str!("../../dotnet/src/fixtures_templates/dotnet_new_list_columns_all.txt");
// source: `dotnet sln Demo.slnx add Lib/Lib.csproj`, first run (exit 0)
const SLN_ADDED: &str = include_str!("../../dotnet/src/fixtures_templates/sln_add_added.txt");
// source: the same command run a second time (exit 0)
const SLN_ALREADY: &str = include_str!("../../dotnet/src/fixtures_templates/sln_add_already.txt");
// source: `dotnet sln Demo.slnx add Nope/Nope.csproj` (exit 1)
const SLN_NOT_FOUND: &str =
    include_str!("../../dotnet/src/fixtures_templates/sln_add_notfound.txt");

const SDK_VERSION: &str = "11.0.100";

/// What the fake `dotnet` does for one launch: prints, creates files the way a template would,
/// exits, and optionally waits until it is released or killed.
struct Reply {
    lines: Vec<String>,
    exit_code: Option<i32>,
    creates: Vec<(String, String)>,
    hold: Option<oneshot::Receiver<()>>,
}

impl Reply {
    fn ok(text: &str) -> Self {
        Self::exiting(0, text)
    }

    fn exiting(code: i32, text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_string).collect(),
            exit_code: Some(code),
            creates: Vec::new(),
            hold: None,
        }
    }

    fn creating(mut self, path: &str) -> Self {
        self.creates
            .push((path.to_string(), "<Project />\n".to_string()));
        self
    }

    fn held(mut self) -> (Self, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        self.hold = Some(receiver);
        (self, sender)
    }
}

struct FakeDotnet {
    replies: Mutex<VecDeque<Reply>>,
    launched: Mutex<Vec<DotnetInvocation>>,
    listing: Mutex<(String, i32)>,
    kills: Arc<AtomicUsize>,
    fs: Arc<FakeFs>,
}

impl ProcessLauncher for FakeDotnet {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        let arguments = invocation.arguments.clone();
        self.launched
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push(invocation);
        let reply = if arguments == ["--version"] {
            Reply::ok(SDK_VERSION)
        } else if arguments.starts_with(&["new".to_string(), "list".to_string()]) {
            let (table, code) = self
                .listing
                .lock()
                .map_err(|_| anyhow!("poisoned"))?
                .clone();
            Reply::exiting(code, &table)
        } else {
            self.replies
                .lock()
                .map_err(|_| anyhow!("poisoned"))?
                .pop_front()
                .context("no reply for this launch")?
        };
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, mut kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        let kills = self.kills.clone();
        let fs = self.fs.clone();
        cx.background_spawn(async move {
            for (path, content) in &reply.creates {
                if let Some(parent) = std::path::Path::new(path).parent() {
                    fs.create_dir(parent).await.ok();
                }
                fs.insert_file(path, content.clone().into_bytes()).await;
            }
            for line in reply.lines {
                events_sender.unbounded_send(ProcessEvent::Line(line)).ok();
            }
            let mut exit_code = reply.exit_code;
            if let Some(release) = reply.hold {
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

#[derive(Default)]
struct Options {
    /// Whether the SDK template cache exists.
    cache: bool,
    replies: Vec<Reply>,
    roslyn: bool,
    /// Replaces the `dotnet new list` output and exit code.
    listing: Option<(String, i32)>,
    tree: Option<serde_json::Value>,
}

struct Harness {
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    launcher: Arc<FakeDotnet>,
    /// What the fake language server saw.
    calls: Arc<Mutex<Vec<String>>>,
    _buffers: Vec<Entity<language::Buffer>>,
    _lsp_handles: Vec<project::lsp_store::OpenLspBufferHandle>,
}

fn tree() -> serde_json::Value {
    json!({
        "Demo.slnx": "<Solution />",
        "Greeter.cs": "class Greeter {}\n",
        "Lib": { "Lib.csproj": "<Project />\n" },
        "src": { "libs": { "keep.txt": "" } },
    })
}

/// The production wiring: `build_problems::init` and `new_project::init` before the workspace
/// exists, a fake `dotnet` in place of the process, and a `FakeFs` for the project and the cache.
async fn setup(cx: &mut TestAppContext, options: Options) -> (Harness, &mut VisualTestContext) {
    let fs = FakeFs::new(cx.executor());
    let launcher = Arc::new(FakeDotnet {
        replies: Mutex::new(options.replies.into()),
        launched: Mutex::default(),
        listing: Mutex::new(
            options
                .listing
                .unwrap_or_else(|| (LIST_TABLE.to_string(), 0)),
        ),
        kills: Arc::default(),
        fs: fs.clone(),
    });
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(TestLauncher(launcher.clone()));
        crate::build_problems::init(cx);
        crate::new_project::init(cx);
    });
    fs.insert_tree("/root", options.tree.unwrap_or_else(tree))
        .await;
    fs.insert_tree("/empty", json!({ "notes.txt": "not a .NET folder" }))
        .await;
    if options.cache {
        let path = template_cache_path(SDK_VERSION, paths::home_dir(), None);
        let directory = path.parent().expect("the cache file has a directory");
        fs.create_dir(directory).await.expect("the cache directory");
        fs.insert_file(path, CACHE.as_bytes().to_vec()).await;
    }
    let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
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
    let server_receiver = options.roslyn.then(|| {
        language_registry.register_fake_lsp(
            "CSharp",
            FakeLspAdapter {
                name: "roslyn",
                initializer: Some(Box::new({
                    let calls = calls.clone();
                    move |server| install_handlers(server, &calls)
                })),
                ..FakeLspAdapter::default()
            },
        )
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let mut buffers = Vec::new();
    let mut lsp_handles = Vec::new();
    if let Some(mut receiver) = server_receiver {
        let (buffer, lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp("/root/Greeter.cs", cx)
            })
            .await
            .expect("the file opens");
        buffers.push(buffer);
        lsp_handles.push(lsp_handle);
        receiver.next().await.expect("the fake server starts");
    }
    cx.run_until_parked();
    (
        Harness {
            workspace,
            project,
            launcher,
            calls,
            _buffers: buffers,
            _lsp_handles: lsp_handles,
        },
        cx,
    )
}

fn install_handlers(server: &mut lsp::FakeLanguageServer, calls: &Arc<Mutex<Vec<String>>>) {
    server.set_request_handler::<RestorableProjects, _, _>(|_, _| async {
        Ok(vec!["/root/Lib2/Lib2.csproj".to_string()])
    });
    let recorded = calls.clone();
    server.set_request_handler::<RestoreProjects, _, _>(move |params, _| {
        recorded
            .lock()
            .expect("the call record is not poisoned")
            .push(format!(
                "restore {}",
                serde_json::to_string(&params).expect("the params serialize")
            ));
        async { Ok(RestoreResult { success: true }) }
    });
    let recorded = calls.clone();
    server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>(move |params, _| {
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
            .push(format!("watched {}", changes.join(", ")));
    });
}

impl Harness {
    /// The processes started after the template loading: arguments and working directory.
    fn commands(&self) -> Vec<(Vec<String>, PathBuf)> {
        self.launched()
            .into_iter()
            .filter(|invocation| {
                invocation.arguments != ["--version"]
                    && !invocation
                        .arguments
                        .starts_with(&["new".to_string(), "list".to_string()])
            })
            .map(|invocation| (invocation.arguments, invocation.directory))
            .collect()
    }

    fn launched(&self) -> Vec<DotnetInvocation> {
        self.launcher
            .launched
            .lock()
            .expect("the launch record is not poisoned")
            .clone()
    }

    fn open(
        &self,
        action: impl gpui::Action,
        cx: &mut VisualTestContext,
    ) -> Option<Entity<NewProjectModal>> {
        cx.dispatch_action(action);
        cx.run_until_parked();
        self.modal(cx)
    }

    fn modal(&self, cx: &mut VisualTestContext) -> Option<Entity<NewProjectModal>> {
        self.workspace.update(cx, |workspace, cx| {
            workspace.active_modal::<NewProjectModal>(cx)
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("the call record is not poisoned")
            .clone()
    }

    fn result_toast(&self, cx: &VisualTestContext) -> Option<(String, bool)> {
        recorded_toast(&NotificationId::unique::<NewProjectResult>(), cx)
            .map(|(message, autohide, _)| (message, autohide))
    }

    fn build_output(&self, cx: &mut VisualTestContext) -> String {
        let output = cx
            .read(|cx| output_for_workspace(&self.workspace.downgrade(), cx))
            .expect("the workspace has a build output");
        output.read_with(cx, |output, _| output.history_text())
    }
}

fn edit(
    modal: &Entity<NewProjectModal>,
    cx: &mut VisualTestContext,
    update: impl FnOnce(&mut NewProjectModal, &mut Window, &mut Context<NewProjectModal>),
) {
    modal.update_in(cx, update);
    cx.run_until_parked();
}

fn set_name(modal: &Entity<NewProjectModal>, text: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal
            .name
            .update(cx, |field, cx| field.set_text(text, window, cx));
    });
}

fn set_location(modal: &Entity<NewProjectModal>, text: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal
            .location
            .update(cx, |field, cx| field.set_text(text, window, cx));
    });
}

fn set_solution_name(modal: &Entity<NewProjectModal>, text: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal
            .solution_name
            .update(cx, |field, cx| field.set_text(text, window, cx));
    });
}

fn search(modal: &Entity<NewProjectModal>, text: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal
            .search
            .update(cx, |field, cx| field.set_text(text, window, cx));
    });
}

fn choose_template(modal: &Entity<NewProjectModal>, short_name: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        let entry = modal.entry_for(short_name);
        assert!(
            entry.is_some(),
            "no template with the short name {short_name}"
        );
        modal.select_entry(entry, window, cx);
    });
}

fn choose_empty_solution(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal.select_entry(Some(Entry::EmptySolution), window, cx);
    });
}

fn create(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| modal.create(window, cx));
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

fn names(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) -> Vec<String> {
    modal.read_with(cx, |modal, _| modal.entry_names())
}

fn solution_row() -> NewProject {
    NewProject {
        solution: Some(PathBuf::from("/root/Demo.slnx")),
        solution_folder: None,
    }
}

#[gpui::test]
async fn the_template_list_loads_from_the_cache_and_filters_by_query_and_language(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;

    let modal = harness
        .open(NewProject::default(), cx)
        .expect("the dialog opens from the palette with no data");

    assert_eq!(
        harness
            .launched()
            .into_iter()
            .map(|launch| launch.arguments)
            .collect::<Vec<_>>(),
        vec![strings(&["--version"])],
        "the cache is read; `dotnet new list` is not needed"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.options_available()),
        Some(true)
    );
    assert_eq!(
        names(&modal, cx),
        strings(&[
            "ASP.NET Core Web API",
            "Class Library",
            "xUnit Test Project"
        ]),
        "C# project templates only: no items, no solution"
    );
    modal.update_in(cx, |modal, window, cx| {
        modal.choose_language_filter(LanguageFilter::FSharp, window, cx);
    });
    assert_eq!(
        names(&modal, cx),
        strings(&["ASP.NET Core Web API", "Class Library"])
    );
    modal.update_in(cx, |modal, window, cx| {
        modal.choose_language_filter(LanguageFilter::VisualBasic, window, cx);
    });
    assert_eq!(names(&modal, cx), Vec::<String>::new());
    modal.update_in(cx, |modal, window, cx| {
        modal.choose_language_filter(LanguageFilter::All, window, cx);
    });
    assert_eq!(names(&modal, cx).len(), 3);

    search(&modal, "xunit", cx);
    assert_eq!(names(&modal, cx), strings(&["xUnit Test Project"]));
    search(&modal, "class lib", cx);
    assert_eq!(names(&modal, cx), strings(&["Class Library"]));
    search(&modal, "", cx);
    choose_template(&modal, "classlib", cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.frameworks()),
        strings(&["net11.0", "netstandard2.1", "netstandard2.0", "net10.0"]),
        "newest first"
    );
}

#[gpui::test]
async fn an_unreadable_cache_falls_back_to_dotnet_new_list_without_options(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, Options::default()).await;

    let modal = harness
        .open(NewProject::default(), cx)
        .expect("the dialog opens");

    let launched: Vec<Vec<String>> = harness
        .launched()
        .into_iter()
        .map(|launch| launch.arguments)
        .collect();
    assert_eq!(
        launched,
        vec![
            strings(&["--version"]),
            strings(&["new", "list", "--columns-all"])
        ]
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.options_available()),
        Some(false)
    );
    assert!(
        names(&modal, cx).contains(&"Class Library".to_string()),
        "{:?}",
        names(&modal, cx)
    );
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    modal.read_with(cx, |modal, _| {
        assert!(modal.form.shown.is_empty() && modal.form.advanced.is_empty());
    });
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        plan.project.expect("a project step").arguments,
        strings(&[
            "new",
            "classlib",
            "-n",
            "Lib2",
            "-o",
            "/root/Lib2",
            "--no-restore"
        ])
    );
}

#[gpui::test]
async fn a_failing_template_list_shows_the_command_that_failed(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            listing: Some(("The command could not be loaded.".to_string(), 1)),
            ..Options::default()
        },
    )
    .await;

    let modal = harness
        .open(NewProject::default(), cx)
        .expect("the dialog opens");

    let error = modal
        .read_with(cx, |modal, _| modal.load_error().map(str::to_string))
        .expect("loading failed");
    assert!(error.contains("dotnet new list --columns-all"), "{error}");
}

#[gpui::test]
async fn an_invalid_name_blocks_create(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);

    set_name(&modal, "a/b", cx);
    create(&modal, cx);

    assert!(modal.read_with(cx, |modal, _| modal.name_error.is_some()));
    assert_eq!(harness.commands(), Vec::new());
    assert!(harness.modal(cx).is_some(), "the dialog stays open");

    set_name(&modal, "", cx);
    create(&modal, cx);
    assert_eq!(harness.commands(), Vec::new());
    assert!(harness.modal(cx).is_some());

    set_name(&modal, "Fine.Name", cx);
    assert!(modal.read_with(cx, |modal, _| modal.name_error.is_none()));
}

#[gpui::test]
async fn an_existing_target_directory_blocks_create(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);

    set_name(&modal, "Lib", cx);
    create(&modal, cx);

    let error = modal
        .read_with(cx, |modal, _| modal.target_error.clone())
        .expect("an inline error");
    assert!(error.contains("/root/Lib already exists"), "{error}");
    assert_eq!(
        harness.commands(),
        Vec::new(),
        "nothing runs, nothing is forced"
    );
    assert!(harness.modal(cx).is_some());

    set_name(&modal, "Lib2", cx);
    assert!(modal.read_with(cx, |modal, _| modal.target_error.is_none()));
}

#[gpui::test]
async fn from_the_solution_row_the_project_goes_in_the_root(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("The template \"Class Library\" was created successfully.")
                    .creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![
            (
                strings(&[
                    "new",
                    "classlib",
                    "-n",
                    "Lib2",
                    "-o",
                    "/root/Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&[
                    "sln",
                    "/root/Demo.slnx",
                    "add",
                    "/root/Lib2/Lib2.csproj",
                    "--in-root"
                ]),
                PathBuf::from("/root")
            ),
        ]
    );
    assert!(harness.modal(cx).is_none(), "the dialog closes");
    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert!(
        message.starts_with("Created the project /root/Lib2/Lib2.csproj"),
        "{message}"
    );
    assert!(autohide);
    let output = harness.build_output(cx);
    assert!(
        output.contains("The template \"Class Library\" was created successfully."),
        "{output}"
    );
    assert!(
        output.contains("Project `Lib/Lib.csproj` added to the solution."),
        "{output}"
    );
    for launch in harness.launched() {
        assert_eq!(
            launch
                .environment
                .get("DOTNET_CLI_UI_LANGUAGE")
                .map(String::as_str),
            Some("en")
        );
    }
}

#[gpui::test]
async fn from_a_solution_folder_the_project_is_created_in_its_folder_and_added_to_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/src/libs/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness
        .open(
            NewProject {
                solution: Some(PathBuf::from("/root/Demo.slnx")),
                solution_folder: Some("src/libs".to_string()),
            },
            cx,
        )
        .expect("the dialog opens");
    assert_eq!(
        modal.read_with(cx, |modal, cx| modal.location.read(cx).text(cx)),
        "/root/src/libs",
        "the folder on disk that matches the solution folder"
    );
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![
            (
                strings(&[
                    "new",
                    "classlib",
                    "-n",
                    "Lib2",
                    "-o",
                    "/root/src/libs/Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&[
                    "sln",
                    "/root/Demo.slnx",
                    "add",
                    "/root/src/libs/Lib2/Lib2.csproj",
                    "--solution-folder",
                    "src/libs"
                ]),
                PathBuf::from("/root")
            ),
        ]
    );
}

#[gpui::test]
async fn a_solution_folder_without_a_folder_on_disk_creates_in_the_solution_directory(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;

    let modal = harness
        .open(
            NewProject {
                solution: Some(PathBuf::from("/root/Demo.slnx")),
                solution_folder: Some("virtual/only".to_string()),
            },
            cx,
        )
        .expect("the dialog opens");

    assert_eq!(
        modal.read_with(cx, |modal, cx| modal.location.read(cx).text(cx)),
        "/root"
    );
}

#[gpui::test]
async fn from_the_palette_the_project_uses_the_active_solution_and_the_default_placement(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness
        .open(NewProject::default(), cx)
        .expect("the dialog opens");
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.mode.clone()),
        Mode::Project {
            solution: PathBuf::from("/root/Demo.slnx"),
            placement: crate::new_project::Placement::Default
        }
    );
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![
            (
                strings(&[
                    "new",
                    "classlib",
                    "-n",
                    "Lib2",
                    "-o",
                    "/root/Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&["sln", "/root/Demo.slnx", "add", "/root/Lib2/Lib2.csproj"]),
                PathBuf::from("/root")
            ),
        ]
    );
}

#[gpui::test]
async fn the_palette_without_a_solution_offers_new_solution(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            tree: Some(json!({ "notes.txt": "no solution here" })),
            ..Options::default()
        },
    )
    .await;

    assert!(harness.open(NewProject::default(), cx).is_none());

    let (message, _, button) =
        recorded_toast(&NotificationId::unique::<NewProjectMessage>(), cx).expect("a message");
    assert!(message.contains("No solution found"), "{message}");
    let (label, action) = button.expect("a button");
    assert_eq!(label, "New Solution");
    cx.update(|window, cx| action(window, cx));
    cx.run_until_parked();
    let modal = harness.modal(cx).expect("New Solution opened");
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.mode.clone()),
        Mode::Solution
    );
}

#[gpui::test]
async fn only_the_parameters_that_differ_from_the_default_are_passed(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "webapi", cx);
    set_name(&modal, "Api", cx);

    let default_plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        default_plan.project.expect("a project step").arguments,
        strings(&[
            "new",
            "webapi",
            "-n",
            "Api",
            "-o",
            "/root/Api",
            "--no-restore"
        ]),
        "nothing changed, nothing passed"
    );

    let (auth, controllers, called_api) = modal.read_with(cx, |modal, _| {
        let option = |name: &str| {
            modal
                .form
                .shown
                .iter()
                .chain(&modal.form.advanced)
                .find(|parameter| parameter.name == name)
                .map(|parameter| parameter.option_name.clone())
                .unwrap_or_else(|| panic!("the form has {name}"))
        };
        (
            option("auth"),
            option("UseControllers"),
            option("CalledApiUrl"),
        )
    });
    edit(&modal, cx, |modal, _, cx| {
        modal.set_value("auth", "Windows", cx);
        // The default of UseControllers is false: choosing it again changes nothing.
        modal.set_value("UseControllers", "false", cx);
    });
    edit(&modal, cx, |modal, window, cx| {
        let input = modal
            .text_inputs
            .get("CalledApiUrl")
            .expect("a text field for the advanced parameter")
            .clone();
        input.update(cx, |field, cx| {
            field.set_text("https://example.test", window, cx)
        });
    });
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        plan.project.expect("a project step").arguments,
        vec![
            "new".to_string(),
            "webapi".to_string(),
            "-n".to_string(),
            "Api".to_string(),
            "-o".to_string(),
            "/root/Api".to_string(),
            format!("--{auth}"),
            "Windows".to_string(),
            format!("--{called_api}"),
            "https://example.test".to_string(),
            "--no-restore".to_string(),
        ],
        "only auth and the called API URL; --{controllers} equals its default"
    );
}

#[gpui::test]
async fn changing_language_or_framework_picks_the_identity_and_keeps_values_that_still_exist(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    edit(&modal, cx, |modal, window, cx| {
        modal.choose_language("F#".to_string(), window, cx);
        modal.choose_framework("net10.0".to_string(), window, cx);
    });
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        plan.project.expect("a project step").arguments,
        strings(&[
            "new",
            "classlib",
            "-n",
            "Lib2",
            "-o",
            "/root/Lib2",
            "-lang",
            "F#",
            "-f",
            "net10.0",
            "--no-restore"
        ])
    );
    let template = modal.read_with(cx, |modal, _| modal.template.clone().expect("a template"));
    assert_eq!(template.identity, "Microsoft.Common.Library.FSharp.10.0");

    choose_template(&modal, "webapi", cx);
    edit(&modal, cx, |modal, _, cx| {
        modal.set_value("auth", "Windows", cx)
    });
    edit(&modal, cx, |modal, window, cx| {
        modal.choose_language("F#".to_string(), window, cx);
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.values.get("auth").cloned()),
        None,
        "the F# template has no auth parameter"
    );
}

#[gpui::test]
async fn a_failing_dotnet_new_stops_the_sequence(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![Reply::exiting(
                1,
                "Error: the template could not be created.",
            )],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands().len(),
        1,
        "no `dotnet sln add` after a failed `dotnet new`"
    );
    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert!(
        message.starts_with("dotnet new failed (exit code 1)"),
        "{message}"
    );
    assert!(!autohide);
    assert!(
        harness
            .build_output(cx)
            .contains("the template could not be created.")
    );
}

#[gpui::test]
async fn a_failing_sln_add_says_the_project_exists_but_is_not_in_the_solution(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::exiting(1, SLN_NOT_FOUND),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert!(
        message.starts_with(
            "The project exists on disk at /root/Lib2/Lib2.csproj but is not in the solution /root/Demo.slnx."
        ),
        "{message}"
    );
    assert!(!autohide);
    assert_eq!(
        harness.calls().len(),
        0,
        "the language server is not told about a project that was not added"
    );
}

#[gpui::test]
async fn a_project_that_is_already_in_the_solution_counts_as_added(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ALREADY),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert!(message.starts_with("Created the project"), "{message}");
    assert!(autohide);
}

#[gpui::test]
async fn stop_kills_the_running_process_and_says_what_was_left_on_disk(cx: &mut TestAppContext) {
    let (held, _release) = Reply::ok("Creating the project...").held();
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![held],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    create(&modal, cx);
    assert_eq!(harness.commands().len(), 1, "dotnet new is running");

    let (_, _, button) =
        recorded_toast(&NotificationId::unique::<NewProjectProgress>(), cx).expect("progress");
    let (label, stop) = button.expect("a Stop button");
    assert_eq!(label, "Stop");
    cx.update(|window, cx| stop(window, cx));
    cx.run_until_parked();

    assert_eq!(harness.launcher.kills.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness.commands().len(),
        1,
        "no `dotnet sln add` after Stop"
    );
    let (message, _) = harness.result_toast(cx).expect("a result");
    assert_eq!(
        message,
        "Stopped. /root/Lib2 may be partly created and was not added to the solution."
    );
}

#[gpui::test]
async fn the_language_server_is_told_about_the_new_project_and_the_changed_solution(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            roslyn: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    edit(&modal, cx, |modal, _, _| modal.restore = false);

    create(&modal, cx);

    assert_eq!(
        harness.calls(),
        vec!["watched created /root/Lib2/Lib2.csproj, changed /root/Demo.slnx".to_string()]
    );
}

#[gpui::test]
async fn with_restore_on_the_new_project_is_restored_through_the_language_server(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            roslyn: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    assert!(
        modal.read_with(cx, |modal, _| modal.restore),
        "restore is on by default"
    );

    create(&modal, cx);

    let calls = harness.calls();
    assert!(
        calls.contains(
            &"watched created /root/Lib2/Lib2.csproj, changed /root/Demo.slnx".to_string()
        ),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"restore {\"projectFilePaths\":[\"/root/Lib2/Lib2.csproj\"]}".to_string()),
        "{calls:?}"
    );
    assert_eq!(
        harness.commands().len(),
        2,
        "the restore is not a dotnet process"
    );
}

fn solution_mode_options(replies: Vec<Reply>) -> Options {
    Options {
        cache: true,
        replies,
        ..Options::default()
    }
}

#[gpui::test]
async fn an_empty_solution_runs_dotnet_new_sln_and_asks_whether_to_open_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            Reply::ok("The template \"Solution File\" was created successfully.")
                .creating("/root/Acme/Acme.slnx"),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    assert_eq!(
        modal.read_with(cx, |modal, cx| modal.location.read(cx).text(cx)),
        "/",
        "the parent of the current worktree"
    );
    assert_eq!(names(&modal, cx)[0], "Empty solution");
    choose_empty_solution(&modal, cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![(
            strings(&[
                "new",
                "sln",
                "-n",
                "Acme",
                "--format",
                "slnx",
                "-o",
                "/root/Acme"
            ]),
            PathBuf::from("/root")
        )]
    );
    assert!(
        cx.has_pending_prompt(),
        "the dialog asks whether to open the solution"
    );
    cx.simulate_prompt_answer("Add to this window");
    cx.run_until_parked();
    let roots: Vec<PathBuf> = harness.project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    });
    assert!(roots.contains(&PathBuf::from("/root/Acme")), "{roots:?}");
}

#[gpui::test]
async fn declining_to_open_leaves_the_windows_as_they_are(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![Reply::ok("created").creating("/root/Acme/Acme.sln")]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_empty_solution(&modal, cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root", cx);
    edit(&modal, cx, |modal, _, _| modal.format = SolutionFormat::Sln);

    create(&modal, cx);

    assert_eq!(
        harness.commands()[0].0,
        strings(&[
            "new",
            "sln",
            "-n",
            "Acme",
            "--format",
            "sln",
            "-o",
            "/root/Acme"
        ])
    );
    cx.simulate_prompt_answer("Don't open");
    cx.run_until_parked();
    let count = harness
        .project
        .read_with(cx, |project, cx| project.visible_worktrees(cx).count());
    assert_eq!(count, 1);
}

#[gpui::test]
async fn a_solution_with_a_first_project_creates_the_project_inside_and_adds_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            Reply::ok("sln created").creating("/root/Acme/Acme.slnx"),
            Reply::ok("project created").creating("/root/Acme/Lib/Lib.csproj"),
            Reply::ok(SLN_ADDED),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![
            (
                strings(&[
                    "new",
                    "sln",
                    "-n",
                    "Acme",
                    "--format",
                    "slnx",
                    "-o",
                    "/root/Acme"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&["new", "classlib", "-n", "Lib", "-o", "/root/Acme/Lib"]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&[
                    "sln",
                    "/root/Acme/Acme.slnx",
                    "add",
                    "/root/Acme/Lib/Lib.csproj"
                ]),
                PathBuf::from("/root/Acme")
            ),
        ],
        "dotnet new restores itself here: there is no language server for the new solution yet"
    );
    assert!(cx.has_pending_prompt());
}

#[gpui::test]
async fn putting_solution_and_project_in_the_same_directory_uses_the_solution_directory(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            Reply::ok("sln created").creating("/root/Acme/Acme.slnx"),
            Reply::ok("project created").creating("/root/Acme/Lib.csproj"),
            Reply::ok(SLN_ADDED),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root", cx);
    edit(&modal, cx, |modal, _, _| {
        modal.same_directory = true;
        modal.restore = false;
    });

    create(&modal, cx);

    assert_eq!(
        harness.commands()[1..].to_vec(),
        vec![
            (
                strings(&[
                    "new",
                    "classlib",
                    "-n",
                    "Lib",
                    "-o",
                    "/root/Acme",
                    "--no-restore"
                ]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&[
                    "sln",
                    "/root/Acme/Acme.slnx",
                    "add",
                    "/root/Acme/Lib.csproj"
                ]),
                PathBuf::from("/root/Acme")
            ),
        ]
    );
}

#[gpui::test]
async fn an_existing_solution_directory_blocks_new_solution(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_empty_solution(&modal, cx);
    set_solution_name(&modal, "Lib", cx);
    set_location(&modal, "/root", cx);

    create(&modal, cx);

    let error = modal
        .read_with(cx, |modal, _| modal.target_error.clone())
        .expect("an inline error");
    assert!(error.contains("/root/Lib already exists"), "{error}");
    assert_eq!(harness.commands(), Vec::new());
}

#[gpui::test]
async fn solution_and_project_names_are_validated_in_new_solution(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_location(&modal, "/root", cx);

    set_solution_name(&modal, "Bad:Name", cx);
    set_name(&modal, "Lib", cx);
    create(&modal, cx);

    assert!(modal.read_with(cx, |modal, _| modal.solution_name_error.is_some()));
    assert_eq!(harness.commands(), Vec::new());
}
