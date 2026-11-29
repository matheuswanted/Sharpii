use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use dotnet::{SolutionFormat, TemplateCategory, template_cache_path};
use fs::{FakeFs, Fs as _};
use futures::{StreamExt as _, channel::oneshot};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Focusable as _, KeyBinding, TestAppContext,
    VisualTestContext, Window, point, px, size,
};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    build_problems::output_for_workspace,
    build_problems_tests::recorded_toast,
    new_project::{
        Entry, Mode, NewProject, NewProjectMessage, NewProjectModal, NewProjectProgress,
        NewProjectResult, NewSolution, clamp_size, collapsed_preview, dragged_size,
        project_folder_path,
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
        // The default keymap is not loaded in tests: the bindings the dialog relies on.
        cx.bind_keys([
            KeyBinding::new("tab", menu::SelectNext, None),
            KeyBinding::new("shift-tab", menu::SelectPrevious, None),
            KeyBinding::new("down", menu::SelectNext, None),
            KeyBinding::new("up", menu::SelectPrevious, None),
            KeyBinding::new("enter", menu::Confirm, None),
            KeyBinding::new("escape", menu::Cancel, None),
        ]);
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

fn set_project_folder(modal: &Entity<NewProjectModal>, text: &str, cx: &mut VisualTestContext) {
    edit(modal, cx, |modal, window, cx| {
        modal
            .project_folder
            .update(cx, |field, cx| field.set_text(text, window, cx));
    });
}

fn field_text(
    modal: &Entity<NewProjectModal>,
    field: impl Fn(&NewProjectModal) -> Entity<ui_input::InputField>,
    cx: &mut VisualTestContext,
) -> String {
    modal.read_with(cx, |modal, cx| field(modal).read(cx).text(cx))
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
        let group = modal.group_for(short_name);
        assert!(
            group.is_some(),
            "no template with the short name {short_name}"
        );
        if let Some(group) = group {
            modal.choose_group(group, window, cx);
        }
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

/// Lets the debounced folder check run.
fn settle(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

/// The rows of the left pane.
fn names(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) -> Vec<String> {
    modal.read_with(cx, |modal, _| modal.entry_names())
}

/// The templates of the Template list that can be selected.
fn templates(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) -> Vec<String> {
    modal.read_with(cx, |modal, _| modal.template_names())
}

fn viewport(cx: &mut VisualTestContext) -> gpui::Size<gpui::Pixels> {
    cx.update(|window, _| window.viewport_size())
}

fn solution_row() -> NewProject {
    NewProject {
        solution: Some(PathBuf::from("/root/Demo.slnx")),
        solution_folder: None,
    }
}

#[gpui::test]
async fn the_categories_load_from_the_cache_and_the_template_list_follows_category_language_and_query(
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
        strings(&["Class Library", "Web", "Unit Test"]),
        "categories only, in screen order, none without a template; no items, no solution"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected),
        Some(Entry::Category(TemplateCategory::Web)),
        "the category of the first C# template of the list"
    );
    assert_eq!(templates(&modal, cx), strings(&["ASP.NET Core Web API"]));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.language_choices.clone()),
        strings(&["C#", "F#"])
    );

    edit(&modal, cx, |modal, window, cx| {
        modal.choose_language("F#".to_string(), window, cx);
        modal.select_entry(
            Some(Entry::Category(TemplateCategory::ClassLibrary)),
            window,
            cx,
        );
    });
    assert_eq!(templates(&modal, cx), strings(&["Class Library"]));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.language.clone()),
        Some("F#".to_string()),
        "the language stays while the next category has it"
    );
    edit(&modal, cx, |modal, window, cx| {
        modal.select_entry(
            Some(Entry::Category(TemplateCategory::UnitTest)),
            window,
            cx,
        );
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.language_choices.clone()),
        strings(&["C#"]),
        "only the languages of the selected category"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.language.clone()),
        Some("C#".to_string())
    );
    assert_eq!(templates(&modal, cx), strings(&["xUnit Test Project"]));

    search(&modal, "xunit", cx);
    assert_eq!(names(&modal, cx), strings(&["Unit Test"]));
    assert_eq!(templates(&modal, cx), strings(&["xUnit Test Project"]));
    search(&modal, "class lib", cx);
    assert_eq!(names(&modal, cx), strings(&["Class Library"]));
    assert_eq!(templates(&modal, cx), strings(&["Class Library"]));
    search(&modal, "", cx);
    assert_eq!(
        names(&modal, cx),
        strings(&["Class Library", "Web", "Unit Test"]),
        "clearing the search brings every category back"
    );
    choose_template(&modal, "classlib", cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.frameworks()),
        strings(&["net11.0", "netstandard2.1", "netstandard2.0", "net10.0"]),
        "newest first"
    );
}

#[gpui::test]
async fn searching_filters_the_templates_of_every_category(cx: &mut TestAppContext) {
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
        .expect("the dialog opens");
    choose_template(&modal, "classlib", cx);

    // "web" is in the name and tags of the web API and in the tags of the xUnit template.
    search(&modal, "web", cx);

    assert_eq!(names(&modal, cx), strings(&["Web", "Unit Test"]));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected),
        Some(Entry::Category(TemplateCategory::Web)),
        "the first category with a match is selected"
    );
    assert_eq!(templates(&modal, cx), strings(&["ASP.NET Core Web API"]));
    edit(&modal, cx, |modal, window, cx| {
        modal.select_entry(
            Some(Entry::Category(TemplateCategory::UnitTest)),
            window,
            cx,
        );
    });
    assert_eq!(templates(&modal, cx), strings(&["xUnit Test Project"]));

    search(&modal, "no such template", cx);
    assert_eq!(names(&modal, cx), Vec::<String>::new());
    assert_eq!(templates(&modal, cx), Vec::<String>::new());
    assert_eq!(modal.read_with(cx, |modal, _| modal.selected), None);

    search(&modal, "", cx);
    assert_eq!(
        names(&modal, cx),
        strings(&["Class Library", "Web", "Unit Test"])
    );
}

#[gpui::test]
async fn the_language_toggle_filters_the_template_list_and_picks_that_languages_template(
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
    // The excerpt has one template per category; together they differ in language.
    edit(&modal, cx, |modal, window, cx| {
        modal.put_all_templates_in(TemplateCategory::Console, window, cx);
    });
    choose_template(&modal, "webapi", cx);
    set_name(&modal, "Api", cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.language_choices.clone()),
        strings(&["C#", "F#"])
    );
    assert_eq!(
        templates(&modal, cx),
        strings(&[
            "ASP.NET Core Web API",
            "Class Library",
            "xUnit Test Project"
        ])
    );

    edit(&modal, cx, |modal, window, cx| {
        modal.choose_language("F#".to_string(), window, cx);
    });

    assert_eq!(
        templates(&modal, cx),
        strings(&["ASP.NET Core Web API", "Class Library"]),
        "xUnit has no F# template"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected_template_name()),
        Some("ASP.NET Core Web API".to_string())
    );
    let template = modal.read_with(cx, |modal, _| modal.template.clone().expect("a template"));
    assert_eq!(template.identity, "Microsoft.Web.WebApi.FSharp.11.0");
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    let arguments = plan.project.expect("a project step").arguments;
    assert!(
        arguments.windows(2).any(|pair| pair == ["-lang", "F#"]),
        "{arguments:?}"
    );

    edit(&modal, cx, |modal, window, cx| {
        modal.choose_language("C#".to_string(), window, cx);
    });
    assert_eq!(templates(&modal, cx).len(), 3);
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert!(
        !plan
            .project
            .expect("a project step")
            .arguments
            .contains(&"-lang".to_string()),
        "C# is the default language of the template"
    );
}

#[gpui::test]
async fn a_template_without_the_chosen_framework_is_listed_apart_and_cannot_be_selected(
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
    edit(&modal, cx, |modal, window, cx| {
        modal.put_all_templates_in(TemplateCategory::Console, window, cx);
    });
    choose_template(&modal, "webapi", cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.frameworks()),
        strings(&[
            "net11.0",
            "net9.0",
            "netstandard2.1",
            "netstandard2.0",
            "net10.0"
        ]),
        "the frameworks of every template of the category"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.unsupported_template_names()),
        Vec::<String>::new(),
        "net11.0 is offered by all three"
    );

    // Only the 9.0 web API template offers net9.0.
    edit(&modal, cx, |modal, window, cx| {
        modal.choose_framework("net9.0".to_string(), window, cx);
    });

    assert_eq!(templates(&modal, cx), strings(&["ASP.NET Core Web API"]));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.unsupported_template_names()),
        strings(&["Class Library", "xUnit Test Project"])
    );
    assert!(
        cx.debug_bounds("new-project-template-list").is_some(),
        "the list is drawn"
    );
    let unsupported = modal
        .read_with(cx, |modal, _| modal.group_for("classlib"))
        .expect("the class library is in the fixture");
    edit(&modal, cx, |modal, window, cx| {
        modal.select_template(unsupported, window, cx);
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected_template_name()),
        Some("ASP.NET Core Web API".to_string()),
        "an unsupported row cannot be selected"
    );
    let template = modal.read_with(cx, |modal, _| modal.template.clone().expect("a template"));
    assert_eq!(template.identity, "Microsoft.Web.WebApi.CSharp.9.0");

    // The framework that only the class library offers moves the selection to it.
    edit(&modal, cx, |modal, window, cx| {
        modal.choose_framework("netstandard2.0".to_string(), window, cx);
    });
    assert_eq!(templates(&modal, cx), strings(&["Class Library"]));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected_template_name()),
        Some("Class Library".to_string()),
        "the selection moves to a template that is still supported"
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
    assert!(
        templates(&modal, cx).contains(&"Class Library".to_string()),
        "the categories come from the tags of the table: {:?}",
        templates(&modal, cx)
    );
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
            "Lib2",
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
async fn an_existing_target_directory_is_reported_while_typing_and_blocks_create(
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

    set_name(&modal, "Lib", cx);
    assert!(
        modal.read_with(cx, |modal, _| modal.exists_error.is_none()),
        "the check waits for the typing to stop"
    );
    settle(cx);

    let error = modal
        .read_with(cx, |modal, _| modal.exists_error.clone())
        .expect("an inline error without pressing Create");
    assert_eq!(error, "A folder named 'Lib' already exists here.");
    assert_eq!(
        modal.read_with(cx, |modal, cx| modal.name.read(cx).text(cx)),
        "Lib"
    );
    create(&modal, cx);
    assert_eq!(
        harness.commands(),
        Vec::new(),
        "nothing runs, nothing is forced"
    );
    assert!(harness.modal(cx).is_some());

    set_name(&modal, "Lib2", cx);
    settle(cx);
    assert!(modal.read_with(cx, |modal, _| modal.exists_error.is_none()));
}

#[gpui::test]
async fn create_checks_the_folder_even_when_the_typing_check_has_not_run(cx: &mut TestAppContext) {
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

    assert_eq!(
        modal.read_with(cx, |modal, _| modal.exists_error.clone()),
        Some("A folder named 'Lib' already exists here.".into())
    );
    assert_eq!(harness.commands(), Vec::new());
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
                Reply::ok("Restored /root/Lib2/Lib2.csproj (in 80 ms)."),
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
                    "Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&["sln", "Demo.slnx", "add", "Lib2/Lib2.csproj", "--in-root"]),
                PathBuf::from("/root")
            ),
            (
                strings(&["restore", "Lib2/Lib2.csproj"]),
                PathBuf::from("/root")
            ),
        ],
        "restore is the last step, run by the dialog itself"
    );
    assert!(harness.modal(cx).is_none(), "the dialog closes");
    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert_eq!(
        message,
        "Created project Lib2.\nLib2/Lib2.csproj added to Demo.slnx."
    );
    assert!(autohide);
    let output = harness.build_output(cx);
    assert_eq!(
        output.matches("=== ").count(),
        1,
        "one section for the whole run: {output}"
    );
    for expected in [
        "The template \"Class Library\" was created successfully.",
        "Project `Lib/Lib.csproj` added to the solution.",
        "$ dotnet restore Lib2/Lib2.csproj",
        "Restored /root/Lib2/Lib2.csproj (in 80 ms).",
    ] {
        assert!(output.contains(expected), "{expected} in {output}");
    }
    let position = |needle: &str| output.find(needle).expect(needle);
    assert!(
        position("$ dotnet new classlib") < position("$ dotnet sln")
            && position("$ dotnet sln") < position("$ dotnet restore"),
        "{output}"
    );
    assert!(
        position("Created project Lib2.") > position("$ dotnet restore"),
        "the summary closes the same section: {output}"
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
                Reply::ok("Restored."),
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
                    "src/libs/Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&[
                    "sln",
                    "Demo.slnx",
                    "add",
                    "src/libs/Lib2/Lib2.csproj",
                    "--solution-folder",
                    "src/libs"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&["restore", "src/libs/Lib2/Lib2.csproj"]),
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
                Reply::ok("Restored."),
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
                    "Lib2",
                    "--no-restore"
                ]),
                PathBuf::from("/root")
            ),
            (
                strings(&["sln", "Demo.slnx", "add", "Lib2/Lib2.csproj"]),
                PathBuf::from("/root")
            ),
            (
                strings(&["restore", "Lib2/Lib2.csproj"]),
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
        strings(&["new", "webapi", "-n", "Api", "-o", "Api", "--no-restore"]),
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
            "Api".to_string(),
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
            "Lib2",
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
            "The project exists on disk at Lib2/Lib2.csproj but is not in the solution Demo.slnx."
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
                Reply::ok("Restored."),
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
    assert!(message.starts_with("Created project Lib2."), "{message}");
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
        "Stopped. Lib2 may be partly created and was not added to the solution."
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
async fn with_restore_on_the_dialog_runs_dotnet_restore_and_then_tells_the_language_server(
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
                Reply::ok("Restored."),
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

    assert_eq!(
        harness.calls(),
        vec!["watched created /root/Lib2/Lib2.csproj, changed /root/Demo.slnx".to_string()],
        "the language server hears about the files and is never asked to restore"
    );
    assert_eq!(
        harness
            .commands()
            .last()
            .map(|(arguments, _)| arguments.clone()),
        Some(strings(&["restore", "Lib2/Lib2.csproj"]))
    );
}

#[gpui::test]
async fn without_a_language_server_restore_still_runs_and_nothing_is_said_about_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
                Reply::ok("Restored."),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);

    create(&modal, cx);

    assert_eq!(harness.commands().len(), 3);
    let (message, autohide) = harness.result_toast(cx).expect("a result");
    assert!(autohide, "{message}");
    assert!(
        !message.to_lowercase().contains("language server"),
        "{message}"
    );
    assert!(
        !harness
            .build_output(cx)
            .to_lowercase()
            .contains("language server"),
        "{}",
        harness.build_output(cx)
    );
}

#[gpui::test]
async fn with_restore_off_no_restore_step_runs(cx: &mut TestAppContext) {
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
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    edit(&modal, cx, |modal, _, _| modal.restore = false);

    create(&modal, cx);

    assert_eq!(harness.commands().len(), 2);
    assert!(modal.read_with(cx, |modal, cx| {
        modal
            .plan(cx)
            .expect("a plan")
            .commands
            .iter()
            .all(|command| !command.starts_with("dotnet restore"))
    }));
}

#[gpui::test]
async fn a_failing_restore_says_created_and_added_but_restore_failed(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            roslyn: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
                Reply::exiting(
                    1,
                    "Determining projects to restore...\n/root/Lib2/Lib2.csproj : error NU1101: Unable to find package Nope. No packages exist with this id in source(s): nuget.org\n    1 Warning(s)",
                ),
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
        message.starts_with("Project Lib2 was created and added, but restore failed.\n"),
        "{message}"
    );
    assert!(
        message.contains("error NU1101: Unable to find package Nope"),
        "{message}"
    );
    assert!(!autohide);
    assert_eq!(
        harness.calls(),
        vec!["watched created /root/Lib2/Lib2.csproj, changed /root/Demo.slnx".to_string()],
        "the project still counts as created: the language server hears about it"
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
    assert_eq!(
        field_text(&modal, |modal| modal.location.clone(), cx),
        "/Acme",
        "the directory is proposed under the default location"
    );
    set_location(&modal, "/root/Acme", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![(
            strings(&["new", "sln", "-n", "Acme", "--format", "slnx", "-o", "."]),
            PathBuf::from("/root/Acme")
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
    set_location(&modal, "/root/Acme", cx);
    edit(&modal, cx, |modal, _, _| modal.format = SolutionFormat::Sln);

    create(&modal, cx);

    assert_eq!(
        harness.commands()[0].0,
        strings(&["new", "sln", "-n", "Acme", "--format", "sln", "-o", "."])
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
    set_location(&modal, "/root/Acme", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands(),
        vec![
            (
                strings(&["new", "sln", "-n", "Acme", "--format", "slnx", "-o", "."]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&["new", "classlib", "-n", "Lib", "-o", "Lib"]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&["sln", "Acme.slnx", "add", "Lib/Lib.csproj"]),
                PathBuf::from("/root/Acme")
            ),
        ],
        "dotnet new restores itself here: there is no language server for the new solution yet"
    );
    assert!(cx.has_pending_prompt());
}

#[gpui::test]
async fn an_empty_project_folder_or_a_dot_puts_the_project_in_the_solution_directory(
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
    set_location(&modal, "/root/Acme", cx);
    edit(&modal, cx, |modal, _, _| modal.restore = false);

    for folder in [".", "", " ./ "] {
        set_project_folder(&modal, folder, cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.folder_error.clone()),
            None,
            "{folder:?}"
        );
        let commands = modal
            .read_with(cx, |modal, cx| modal.plan(cx))
            .expect("a plan")
            .commands;
        assert_eq!(
            commands,
            strings(&[
                "dotnet new sln -n Acme --format slnx -o .",
                "dotnet new classlib -n Lib -o . --no-restore",
                "dotnet sln Acme.slnx add Lib.csproj",
            ]),
            "{folder:?}"
        );
    }

    set_project_folder(&modal, ".", cx);
    create(&modal, cx);

    assert_eq!(
        harness.commands()[1..].to_vec(),
        vec![
            (
                strings(&["new", "classlib", "-n", "Lib", "-o", ".", "--no-restore"]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&["sln", "Acme.slnx", "add", "Lib.csproj"]),
                PathBuf::from("/root/Acme")
            ),
        ]
    );
}

#[gpui::test]
async fn a_nested_project_folder_is_created_under_the_solution_directory(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            Reply::ok("sln created").creating("/root/Acme/Acme.slnx"),
            Reply::ok("project created").creating("/root/Acme/src/App/Lib.csproj"),
            Reply::ok(SLN_ADDED),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/Acme", cx);
    set_project_folder(&modal, "src/App", cx);

    create(&modal, cx);

    assert_eq!(
        harness.commands()[1..].to_vec(),
        vec![
            (
                strings(&["new", "classlib", "-n", "Lib", "-o", "src/App"]),
                PathBuf::from("/root/Acme")
            ),
            (
                strings(&["sln", "Acme.slnx", "add", "src/App/Lib.csproj"]),
                PathBuf::from("/root/Acme")
            ),
        ]
    );
}

#[test]
fn a_project_folder_is_relative_with_no_parent_segments_and_valid_names() {
    let ok = |text: &str| project_folder_path(text).expect(text);
    assert_eq!(ok(""), PathBuf::new());
    assert_eq!(ok("."), PathBuf::new());
    assert_eq!(ok("Lib"), PathBuf::from("Lib"));
    assert_eq!(ok("src/MyApp"), PathBuf::from("src").join("MyApp"));
    assert_eq!(ok("src\\MyApp/"), PathBuf::from("src").join("MyApp"));
    assert_eq!(ok("./src/./App"), PathBuf::from("src").join("App"));
    for text in [
        "/abs/Lib",
        "\\abs",
        "..",
        "../Lib",
        "src/../Lib",
        "src/a:b",
        "src/ bad ",
    ] {
        assert!(project_folder_path(text).is_err(), "{text:?}");
    }
}

#[gpui::test]
async fn a_bad_project_folder_shows_an_error_and_blocks_create(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/Acme", cx);

    for folder in ["/abs/Lib", "../Lib", "src/../Lib", "a:b"] {
        set_project_folder(&modal, folder, cx);
        assert!(
            modal.read_with(cx, |modal, _| modal.folder_error.is_some()),
            "{folder:?}"
        );
        assert!(
            modal.read_with(cx, |modal, cx| modal.plan(cx).is_err()),
            "{folder:?}"
        );
        create(&modal, cx);
        assert_eq!(harness.commands(), Vec::new(), "{folder:?}");
    }
    set_project_folder(&modal, "src/Lib", cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.folder_error.clone()),
        None
    );
}

#[gpui::test]
async fn the_solution_directory_follows_the_solution_name_until_it_is_edited(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    let directory = |cx: &mut VisualTestContext| field_text(&modal, |m| m.location.clone(), cx);
    assert_eq!(directory(cx), "/", "the parent of the current worktree");

    set_solution_name(&modal, "Acme", cx);
    assert_eq!(directory(cx), "/Acme");
    set_solution_name(&modal, "Acme2", cx);
    assert_eq!(directory(cx), "/Acme2");

    set_location(&modal, "/work/Mine", cx);
    set_solution_name(&modal, "Acme3", cx);
    assert_eq!(directory(cx), "/work/Mine", "edited by hand: it stays");
}

#[gpui::test]
async fn the_project_folder_follows_the_project_name_until_it_is_edited(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    let folder = |cx: &mut VisualTestContext| field_text(&modal, |m| m.project_folder.clone(), cx);

    set_name(&modal, "Lib", cx);
    assert_eq!(folder(cx), "Lib");
    set_name(&modal, "Lib2", cx);
    assert_eq!(folder(cx), "Lib2");

    set_project_folder(&modal, "src/Lib2", cx);
    set_name(&modal, "Lib3", cx);
    assert_eq!(folder(cx), "src/Lib2", "edited by hand: it stays");

    set_project_folder(&modal, "", cx);
    set_name(&modal, "Lib4", cx);
    assert_eq!(
        folder(cx),
        "",
        "an emptied folder is a choice, not a default"
    );
}

#[gpui::test]
async fn a_missing_solution_directory_is_created_before_dotnet_new_sln_runs(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            // Creates no file: only the run can have made the directories.
            Reply::ok("The template \"Solution File\" was created successfully."),
            Reply::ok("project created"),
            Reply::ok(SLN_ADDED),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/deep/er/Acme", cx);
    let fs = harness
        .project
        .read_with(cx, |project, _| project.fs().clone());
    assert!(!fs.is_dir(std::path::Path::new("/root/deep")).await);

    create(&modal, cx);

    assert!(fs.is_dir(std::path::Path::new("/root/deep/er/Acme")).await);
    assert_eq!(
        harness.commands()[0],
        (
            strings(&["new", "sln", "-n", "Acme", "--format", "slnx", "-o", "."]),
            PathBuf::from("/root/deep/er/Acme")
        )
    );
    assert_eq!(
        harness.commands()[1].0,
        strings(&["new", "classlib", "-n", "Lib", "-o", "Lib"])
    );
    let output = harness.build_output(cx);
    let created = output
        .find("$ mkdir -p /root/deep/er/Acme")
        .expect("the run says it creates the directory");
    assert!(
        created < output.find("$ dotnet new sln").expect("the sln step"),
        "{output}"
    );
}

#[gpui::test]
async fn the_hint_shows_where_the_solution_and_the_project_will_be_created(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    let hint = |cx: &mut VisualTestContext| modal.read_with(cx, |m, cx| m.creation_hint(cx));
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/Acme", cx);
    assert_eq!(
        hint(cx).as_deref(),
        Some("Solution: /root/Acme/Acme.slnx"),
        "Empty Solution: the solution only"
    );

    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_project_folder(&modal, "src/Lib", cx);
    assert_eq!(
        hint(cx).as_deref(),
        Some("Solution: /root/Acme/Acme.slnx · Project: /root/Acme/src/Lib")
    );
    set_project_folder(&modal, ".", cx);
    assert_eq!(
        hint(cx).as_deref(),
        Some("Solution: /root/Acme/Acme.slnx · Project: /root/Acme")
    );
}

#[gpui::test]
async fn an_existing_solution_directory_is_accepted_but_not_an_existing_solution_file(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![Reply::ok("created").creating("/root/Lib/Lib2.slnx")]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_empty_solution(&modal, cx);

    // /root/Lib exists and holds a project, but no solution file.
    set_solution_name(&modal, "Lib2", cx);
    set_location(&modal, "/root/Lib", cx);
    settle(cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.exists_error.clone()),
        None
    );

    // /root holds Demo.slnx.
    set_solution_name(&modal, "Demo", cx);
    set_location(&modal, "/root", cx);
    settle(cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.exists_error.clone()),
        Some("A file named 'Demo.slnx' already exists in the solution directory.".into())
    );
    create(&modal, cx);
    assert_eq!(harness.commands(), Vec::new(), "nothing runs");
    assert!(harness.modal(cx).is_some());

    set_solution_name(&modal, "Lib2", cx);
    set_location(&modal, "/root/Lib", cx);
    settle(cx);
    create(&modal, cx);
    assert_eq!(
        harness.commands(),
        vec![(
            strings(&["new", "sln", "-n", "Lib2", "--format", "slnx", "-o", "."]),
            PathBuf::from("/root/Lib")
        )]
    );
}

#[gpui::test]
async fn a_project_folder_that_exists_and_is_not_empty_is_an_error(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root", cx);

    // /root/Lib holds Lib.csproj.
    settle(cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.folder_exists_error.clone()),
        Some("The folder 'Lib' already exists and is not empty.".into())
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.exists_error.clone()),
        None
    );
    create(&modal, cx);
    assert_eq!(harness.commands(), Vec::new());

    set_project_folder(&modal, "Lib3", cx);
    settle(cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.folder_exists_error.clone()),
        None,
        "a folder that does not exist is fine"
    );

    // The solution directory itself holds a project file.
    set_location(&modal, "/root/Lib", cx);
    set_project_folder(&modal, ".", cx);
    settle(cx);
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.folder_exists_error.clone()),
        Some("The solution directory already contains a project file.".into())
    );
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

/// A key press the way a focused button sees it: the test context only sends the key down, and
/// Enter and Space click on the key up.
fn press(cx: &mut VisualTestContext, key: &'static str) {
    cx.simulate_keystrokes(key);
    let keystroke = gpui::Keystroke::parse(key).expect("a key");
    cx.simulate_event(gpui::KeyUpEvent { keystroke });
}

fn focused_id(cx: &mut VisualTestContext) -> Option<gpui::FocusHandle> {
    cx.update(|window, cx| window.focused(cx))
}

fn tab_order(
    cx: &mut VisualTestContext,
    search: gpui::FocusHandle,
    key: &str,
) -> Vec<gpui::FocusHandle> {
    let mut order = Vec::new();
    for _ in 0..60 {
        cx.simulate_keystrokes(key);
        let focused = focused_id(cx).expect("something stays focused");
        if focused == search {
            return order;
        }
        order.push(focused);
    }
    panic!("Tab never came back to the search box {search:?}: {order:?}");
}

#[gpui::test]
async fn tab_cycles_search_categories_name_location_template_options_advanced_restore_cancel_create(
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
    choose_template(&modal, "webapi", cx);
    cx.run_until_parked();
    let (search, categories, name, location, templates, advanced, restore) =
        modal.read_with(cx, |modal, cx| {
            (
                modal.search.focus_handle(cx),
                modal
                    .focus_handle_named("new-project-categories")
                    .expect("the category list is rendered"),
                modal.name.focus_handle(cx),
                modal.location.focus_handle(cx),
                modal
                    .focus_handle_named("new-project-templates")
                    .expect("the template list is rendered"),
                modal
                    .focus_handle_named("new-project-advanced")
                    .expect("the advanced header is rendered"),
                modal
                    .focus_handle_named("new-project-restore")
                    .expect("the restore checkbox is rendered"),
            )
        });
    assert_eq!(
        focused_id(cx),
        Some(search.clone()),
        "the search box starts focused"
    );

    let order = tab_order(cx, search.clone(), "tab");

    assert_eq!(
        order[0], categories,
        "Tab in the search box goes to the categories"
    );
    assert_eq!(order[1], name, "then the project name");
    assert_eq!(order[2], location);
    let position = |id: &gpui::FocusHandle| {
        order
            .iter()
            .position(|candidate| candidate == id)
            .expect("a stop")
    };
    let (templates_at, advanced_at, restore_at) = (
        position(&templates),
        position(&advanced),
        position(&restore),
    );
    assert!(
        templates_at >= 5,
        "the target framework and the two language buttons sit between the directory and the template list: {templates_at}"
    );
    assert!(
        advanced_at > templates_at,
        "the options come after the template list"
    );
    assert_eq!(
        restore_at,
        advanced_at + 1,
        "the advanced options are closed"
    );
    assert_eq!(
        order.len(),
        restore_at + 3,
        "Restore, then Cancel and Create, then the search box again"
    );
    for (index, stop) in order.iter().enumerate() {
        assert!(
            !order[..index].contains(stop),
            "stop {index} is visited twice"
        );
    }
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected_template_name()),
        Some("ASP.NET Core Web API".to_string()),
        "Tab did not move the template selection"
    );

    let mut backwards = tab_order(cx, search.clone(), "shift-tab");
    backwards.reverse();
    assert_eq!(
        backwards, order,
        "Shift-Tab walks the same stops in reverse"
    );

    edit(&modal, cx, |modal, _, _| modal.advanced_open = true);
    let open_order = tab_order(cx, search, "tab");
    assert!(
        open_order.len() > order.len(),
        "the advanced options are tab stops"
    );
    let open_position = |id: &gpui::FocusHandle| {
        open_order
            .iter()
            .position(|candidate| candidate == id)
            .expect("a stop")
    };
    assert!(open_position(&advanced) < open_position(&restore));
    assert_eq!(open_position(&restore), open_order.len() - 3);
}

#[gpui::test]
async fn new_solution_tabs_from_the_solution_name_to_the_project_name_to_the_directory(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    cx.run_until_parked();
    let (search, solution_name, name, project_folder, location) =
        modal.read_with(cx, |modal, cx| {
            (
                modal.search.focus_handle(cx),
                modal.solution_name.focus_handle(cx),
                modal.name.focus_handle(cx),
                modal.project_folder.focus_handle(cx),
                modal.location.focus_handle(cx),
            )
        });

    let order = tab_order(cx, search, "tab");

    let position = |id: &gpui::FocusHandle| {
        order
            .iter()
            .position(|candidate| candidate == id)
            .expect("a stop")
    };
    assert!(
        position(&solution_name) < position(&name)
            && position(&name) < position(&project_folder)
            && position(&project_folder) < position(&location),
        "solution name (and its format), project name, project folder, then the directory"
    );
}

#[gpui::test]
async fn up_and_down_move_the_category_from_the_search_box_and_tab_does_not(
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
    let selected = |cx: &mut VisualTestContext| modal.read_with(cx, |modal, _| modal.selected);
    let entries = modal.read_with(cx, |modal, _| modal.entries.clone());
    let start = entries
        .iter()
        .position(|entry| Some(*entry) == selected(cx))
        .expect("a category is selected");
    assert!(start >= 1 && start + 1 < entries.len());
    let first = Some(entries[start]);

    cx.simulate_keystrokes("down");
    assert_eq!(selected(cx), Some(entries[start + 1]));
    cx.simulate_keystrokes("up");
    assert_eq!(selected(cx), first);
    cx.simulate_keystrokes("tab");
    assert_eq!(selected(cx), first, "Tab only moves focus");
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("down");
    assert_eq!(
        selected(cx),
        first,
        "Down in the Name field does not change the category"
    );
}

#[gpui::test]
async fn up_and_down_move_within_the_focused_list(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    edit(&modal, cx, |modal, window, cx| {
        modal.put_all_templates_in(TemplateCategory::Console, window, cx);
    });
    let focus = |key: &str, cx: &mut VisualTestContext| {
        let handle = modal
            .read_with(cx, |modal, _| modal.focus_handle_named(key))
            .expect("the list is rendered");
        cx.update(|window, cx| window.focus(&handle, cx));
        cx.run_until_parked();
    };
    let selected_name =
        |cx: &mut VisualTestContext| modal.read_with(cx, |modal, _| modal.selected_template_name());
    assert_eq!(selected_name(cx), Some("ASP.NET Core Web API".to_string()));

    focus("new-project-templates", cx);
    cx.simulate_keystrokes("down");
    assert_eq!(selected_name(cx), Some("Class Library".to_string()));
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    assert_eq!(
        selected_name(cx),
        Some("xUnit Test Project".to_string()),
        "Down stops at the last template"
    );
    cx.simulate_keystrokes("up");
    assert_eq!(selected_name(cx), Some("Class Library".to_string()));

    focus("new-project-categories", cx);
    let category = modal.read_with(cx, |modal, _| modal.selected);
    cx.simulate_keystrokes("down");
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected),
        category,
        "the category list has the single category left"
    );
}

#[gpui::test]
async fn enter_in_a_text_field_creates(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            replies: vec![
                Reply::ok("created").creating("/root/Lib2/Lib2.csproj"),
                Reply::ok(SLN_ADDED),
                Reply::ok("Restored."),
            ],
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib2", cx);
    cx.simulate_keystrokes("tab");

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    assert_eq!(harness.commands().len(), 3);
}

#[gpui::test]
async fn space_toggles_a_focused_checkbox_and_the_whole_advanced_row(cx: &mut TestAppContext) {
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
    cx.run_until_parked();
    let focus = |key: &str, cx: &mut VisualTestContext| {
        let handle = modal
            .read_with(cx, |modal, _| modal.focus_handle_named(key))
            .expect("the control is rendered");
        cx.update(|window, cx| window.focus(&handle, cx));
        cx.run_until_parked();
    };

    focus("new-project-restore", cx);
    press(cx, "space");
    assert!(!modal.read_with(cx, |modal, _| modal.restore));
    press(cx, "space");
    assert!(modal.read_with(cx, |modal, _| modal.restore));

    focus("new-project-advanced", cx);
    press(cx, "space");
    assert!(modal.read_with(cx, |modal, _| modal.advanced_open));
    press(cx, "space");
    assert!(!modal.read_with(cx, |modal, _| modal.advanced_open));
}

#[gpui::test]
async fn escape_closes_the_modal_when_no_dropdown_is_open(cx: &mut TestAppContext) {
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
    let menu = modal
        .read_with(cx, |modal, _| {
            modal.menu_handle_named("new-project-framework")
        })
        .expect("the Target framework dropdown is rendered");
    assert!(!menu.is_deployed());

    cx.simulate_keystrokes("escape");

    assert!(harness.modal(cx).is_none());
}

#[gpui::test]
async fn the_preview_lists_every_command_with_paths_relative_to_the_solution_directory(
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
    set_location(&modal, "/root/src", cx);

    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        plan.commands,
        strings(&[
            "dotnet new classlib -n Lib2 -o src/Lib2 --no-restore",
            "dotnet sln Demo.slnx add src/Lib2/Lib2.csproj --in-root",
            "dotnet restore src/Lib2/Lib2.csproj",
        ])
    );
    assert_eq!(
        plan.project.expect("a project step").arguments,
        strings(&[
            "new",
            "classlib",
            "-n",
            "Lib2",
            "-o",
            "src/Lib2",
            "--no-restore"
        ]),
        "the real command carries the relative path too"
    );
    let tooltip = modal
        .read_with(cx, |modal, cx| modal.preview_tooltip(cx))
        .expect("a tooltip");
    assert!(tooltip.contains("Creates /root/src/Lib2"), "{tooltip}");

    set_location(&modal, "/empty/work", cx);
    let plan = modal
        .read_with(cx, |modal, cx| modal.plan(cx))
        .expect("a plan");
    assert_eq!(
        plan.commands[0], "dotnet new classlib -n Lib2 -o /empty/work/Lib2 --no-restore",
        "outside the solution directory the path stays absolute"
    );
}

#[gpui::test]
async fn new_solution_previews_every_command_including_the_gitignore_and_git_init(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_template(&modal, "classlib", cx);
    set_name(&modal, "Lib", cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/Acme", cx);

    let commands = |cx: &mut VisualTestContext| {
        modal
            .read_with(cx, |modal, cx| modal.plan(cx))
            .expect("a plan")
            .commands
    };
    assert_eq!(
        commands(cx),
        strings(&[
            "dotnet new sln -n Acme --format slnx -o .",
            "dotnet new classlib -n Lib -o Lib",
            "dotnet sln Acme.slnx add Lib/Lib.csproj",
        ])
    );

    edit(&modal, cx, |modal, _, _| modal.create_git = true);
    assert_eq!(
        commands(cx),
        strings(&[
            "dotnet new sln -n Acme --format slnx -o .",
            "dotnet new gitignore",
            "git init",
            "dotnet new classlib -n Lib -o Lib",
            "dotnet sln Acme.slnx add Lib/Lib.csproj",
        ])
    );
}

#[gpui::test]
async fn create_git_repository_writes_a_gitignore_in_the_solution_directory_first(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        solution_mode_options(vec![
            Reply::ok("sln created").creating("/root/Acme/Acme.slnx"),
            Reply::ok("The template \"dotnet gitignore file\" was created successfully."),
        ]),
    )
    .await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");
    choose_empty_solution(&modal, cx);
    set_solution_name(&modal, "Acme", cx);
    set_location(&modal, "/root/Acme", cx);
    edit(&modal, cx, |modal, _, _| modal.create_git = true);

    create(&modal, cx);

    let commands = harness.commands();
    assert_eq!(
        commands[1],
        (strings(&["new", "gitignore"]), PathBuf::from("/root/Acme")),
        "the SDK template, run in the solution directory before git init"
    );
    let output = harness.build_output(cx);
    assert!(output.contains("$ dotnet new gitignore"), "{output}");
    assert!(output.contains("$ git init"), "{output}");
}

fn scroll_form(modal: &Entity<NewProjectModal>, delta_y: f32, cx: &mut VisualTestContext) {
    let position = modal.read_with(cx, |modal, _| modal.form_scroll.bounds().center());
    cx.simulate_event(gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(delta_y))),
        ..Default::default()
    });
    cx.run_until_parked();
}

/// The form scrolls only when the dialog is small: the smallest it can be makes it certain.
fn shrink_to_the_minimum(modal: &Entity<NewProjectModal>, cx: &mut VisualTestContext) {
    let viewport = viewport(cx);
    edit(modal, cx, |modal, _, cx| {
        modal.resize_to(size(px(0.), px(0.)), viewport, cx);
    });
}

#[gpui::test]
async fn selecting_another_category_scrolls_the_form_back_to_the_top(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    shrink_to_the_minimum(&modal, cx);
    choose_template(&modal, "webapi", cx);
    assert!(
        modal.read_with(cx, |modal, _| modal.form_scroll.max_offset().y) > gpui::px(0.),
        "the webapi form is taller than the smallest dialog"
    );

    scroll_form(&modal, -120., cx);
    let scrolled = modal.read_with(cx, |modal, _| modal.form_scroll.offset());
    assert!(
        scrolled.y < gpui::px(0.),
        "the wheel scrolled the laid-out form: {scrolled:?}"
    );

    choose_template(&modal, "classlib", cx);

    assert_eq!(
        modal.read_with(cx, |modal, _| modal.form_scroll.offset()),
        gpui::point(gpui::px(0.), gpui::px(0.))
    );
}

#[gpui::test]
async fn tab_scrolls_the_focused_control_into_view(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    shrink_to_the_minimum(&modal, cx);
    choose_template(&modal, "webapi", cx);
    let overflow = modal.read_with(cx, |modal, _| modal.form_scroll.max_offset().y);
    assert!(overflow > gpui::px(0.), "the form scrolls: {overflow:?}");

    let mut seen_scrolled = false;
    for step in 0..30 {
        cx.simulate_keystrokes("tab");
        let visible = cx.update(|window, cx| modal.read(cx).focused_form_row_visible(window, cx));
        if let Some(visible) = visible {
            assert!(
                visible,
                "after {step} tabs the focused control is out of view"
            );
        }
        seen_scrolled |=
            modal.read_with(cx, |modal, _| modal.form_scroll.offset().y) < gpui::px(0.);
    }
    assert!(seen_scrolled, "Tab reached options below the first screen");

    for step in 0..30 {
        cx.simulate_keystrokes("shift-tab");
        let visible = cx.update(|window, cx| modal.read(cx).focused_form_row_visible(window, cx));
        if let Some(visible) = visible {
            assert!(
                visible,
                "after {step} shift-tabs the focused control is out of view"
            );
        }
    }
}

#[gpui::test]
async fn the_restore_checkbox_and_the_preview_scroll_with_the_form_above_the_footer(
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
    shrink_to_the_minimum(&modal, cx);
    choose_template(&modal, "webapi", cx);

    scroll_form(&modal, -10_000., cx);

    let restore = cx
        .debug_bounds("new-project-restore-row")
        .expect("the form draws the restore checkbox");
    let form = modal.read_with(cx, |modal, _| modal.form_scroll.bounds());
    assert!(
        restore.top() >= form.top() && restore.bottom() <= form.bottom(),
        "restore {restore:?} is inside the scrolling form {form:?}, not in the footer"
    );
}

#[gpui::test]
async fn empty_solution_hides_the_framework_language_template_and_options(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, solution_mode_options(Vec::new())).await;
    let modal = harness.open(NewSolution, cx).expect("the dialog opens");

    assert_eq!(
        modal.read_with(cx, |modal, _| modal.selected),
        Some(Entry::EmptySolution),
        "New Solution starts on Empty Solution"
    );
    modal.read_with(cx, |modal, _| {
        assert!(modal.template_rows.is_empty());
        assert!(modal.language_choices.is_empty());
        assert!(modal.framework_choices.is_empty());
        assert_eq!(modal.language, None);
        assert_eq!(modal.framework, None);
        assert_eq!(modal.template, None);
        assert!(modal.form.shown.is_empty() && modal.form.advanced.is_empty());
        assert!(modal.menu_handle_named("new-project-framework").is_none());
    });
    assert!(cx.debug_bounds("new-project-template-list").is_none());
    assert!(cx.debug_bounds("new-project-restore-row").is_none());

    choose_template(&modal, "classlib", cx);
    assert!(cx.debug_bounds("new-project-template-list").is_some());
    assert!(cx.debug_bounds("new-project-restore-row").is_some());

    choose_empty_solution(&modal, cx);
    assert!(cx.debug_bounds("new-project-template-list").is_none());
    assert!(cx.debug_bounds("new-project-restore-row").is_none());
    modal.read_with(cx, |modal, _| {
        assert!(modal.template_rows.is_empty());
        assert_eq!(modal.template, None);
    });
}

#[gpui::test]
async fn the_dialog_opens_large_and_resizing_is_held_between_the_minimum_and_the_window(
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
    let window = size(px(1600.), px(1000.));

    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(window)),
        size(px(1100.), px(800.)),
        "at most 1100 by 800"
    );
    let small_window = size(px(900.), px(700.));
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(small_window)),
        size(px(820.), px(620.)),
        "80 px less than the window"
    );

    edit(&modal, cx, |modal, _, cx| {
        modal.resize_to(size(px(100.), px(100.)), window, cx);
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(window)),
        size(px(760.), px(520.)),
        "not below the minimum"
    );
    edit(&modal, cx, |modal, _, cx| {
        modal.resize_to(size(px(5000.), px(5000.)), window, cx);
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(window)),
        size(px(1600.), px(920.)),
        "not above the window; the top of the dialog is 80 px below the top of the window"
    );
    edit(&modal, cx, |modal, _, cx| {
        modal.resize_to(size(px(900.), px(600.)), window, cx);
    });
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(window)),
        size(px(900.), px(600.))
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(small_window)),
        size(px(900.), px(600.)),
        "a window that shrinks pulls the dialog in"
    );
    assert_eq!(
        modal.read_with(cx, |modal, _| modal.current_size(size(px(700.), px(500.)))),
        size(px(700.), px(420.)),
        "the window wins over the minimum"
    );
}

#[gpui::test]
async fn the_next_dialog_opens_with_the_size_of_the_last_one(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    let modal = harness.open(solution_row(), cx).expect("the dialog opens");
    let window = viewport(cx);
    edit(&modal, cx, |modal, _, cx| {
        modal.resize_to(size(px(800.), px(560.)), window, cx);
    });
    cx.simulate_keystrokes("escape");
    assert!(harness.modal(cx).is_none());

    let reopened = harness.open(solution_row(), cx).expect("the dialog opens");

    assert_eq!(
        reopened.read_with(cx, |modal, _| modal.current_size(window)),
        size(px(800.), px(560.))
    );
}

#[test]
fn the_requested_size_is_held_between_the_minimum_and_the_window() {
    let window = size(px(1200.), px(900.));
    assert_eq!(
        clamp_size(size(px(1000.), px(700.)), window),
        size(px(1000.), px(700.))
    );
    assert_eq!(
        clamp_size(size(px(10.), px(10.)), window),
        size(px(760.), px(520.))
    );
    assert_eq!(
        clamp_size(size(px(9000.), px(9000.)), window),
        size(px(1200.), px(820.))
    );
    assert_eq!(
        clamp_size(size(px(1000.), px(700.)), size(px(600.), px(400.))),
        size(px(600.), px(320.)),
        "a window smaller than the minimum wins"
    );
}

#[test]
fn dragging_the_corner_grows_the_dialog_around_its_centre_and_down_from_its_top() {
    // A dialog 600 wide whose top-left is (200, 80): its centre is at x = 500.
    let bounds = Bounds::new(point(px(200.), px(80.)), size(px(600.), px(400.)));

    assert_eq!(
        dragged_size(point(px(900.), px(580.)), bounds),
        size(px(800.), px(500.)),
        "the right edge follows the pointer: twice the distance from the centre"
    );
    assert_eq!(
        dragged_size(point(px(500.), px(80.)), bounds),
        size(px(0.), px(0.))
    );
}

#[test]
fn a_long_command_list_collapses_to_the_first_a_count_and_the_last() {
    let lines = |count: usize| -> Vec<String> { (1..=count).map(|n| format!("cmd {n}")).collect() };

    assert_eq!(collapsed_preview(lines(2)), lines(2));
    assert_eq!(collapsed_preview(lines(3)), lines(3));
    assert_eq!(
        collapsed_preview(lines(6)),
        vec![
            "cmd 1".to_string(),
            "... 4 more commands (hover for all)".to_string(),
            "cmd 6".to_string()
        ]
    );
    assert_eq!(collapsed_preview(Vec::new()), Vec::<String>::new());
}

#[gpui::test]
async fn the_palette_names_read_naturally() {
    use gpui::Action as _;
    assert_eq!(NewProject::default().name(), "dotnet::NewProject");
    assert_eq!(NewSolution.name(), "dotnet::NewSolution");
}

/// A scrolling column of rows with tooltips, like the form of the modal; counts the tooltips
/// that were built, which is one per tooltip that was shown.
struct TooltipRows {
    built: Arc<AtomicUsize>,
}

struct EmptyTooltip;

impl gpui::Render for EmptyTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        gpui::div()
    }
}

impl gpui::Render for TooltipRows {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        use gpui::{InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _};
        use ui::Styled as _;
        gpui::div()
            .id("rows")
            .size(gpui::px(200.))
            .overflow_y_scroll()
            .children((0..6usize).map(|index| {
                let built = self.built.clone();
                gpui::div()
                    .id(("row", index))
                    .h(gpui::px(50.))
                    .w_full()
                    .debug_selector(|| format!("row-{index}"))
                    .tooltip(move |_, cx| {
                        built.fetch_add(1, Ordering::SeqCst);
                        cx.new(|_| EmptyTooltip).into()
                    })
            }))
    }
}

#[gpui::test]
async fn a_scroll_cancels_the_tooltip_that_was_about_to_show(cx: &mut TestAppContext) {
    let built = Arc::new(AtomicUsize::new(0));
    let (_, cx) = cx.add_window_view(|_, _| TooltipRows {
        built: built.clone(),
    });
    cx.run_until_parked();
    let advance = |cx: &mut VisualTestContext, milliseconds: u64| {
        cx.executor()
            .advance_clock(Duration::from_millis(milliseconds));
        cx.run_until_parked();
    };
    let first_row = cx.debug_bounds("row-0").expect("the first row");

    cx.simulate_mouse_move(first_row.center(), None, gpui::Modifiers::default());
    advance(cx, 150);
    cx.simulate_event(gpui::ScrollEvent {
        position: first_row.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-40.))),
        ..Default::default()
    });
    advance(cx, 1000);
    assert_eq!(
        built.load(Ordering::SeqCst),
        0,
        "the tooltip of a row that moved away from the pointer was shown"
    );

    cx.simulate_mouse_move(
        first_row.center() + gpui::point(gpui::px(1.), gpui::px(0.)),
        None,
        gpui::Modifiers::default(),
    );
    advance(cx, 1000);
    assert_eq!(
        built.load(Ordering::SeqCst),
        1,
        "moving the pointer shows the tooltip again"
    );

    cx.simulate_event(gpui::ScrollEvent {
        position: first_row.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-40.))),
        ..Default::default()
    });
    advance(cx, 1000);
    cx.simulate_mouse_move(
        first_row.center() + gpui::point(gpui::px(2.), gpui::px(0.)),
        None,
        gpui::Modifiers::default(),
    );
    advance(cx, 1000);
    assert_eq!(built.load(Ordering::SeqCst), 2);
}

#[gpui::test]
async fn the_resize_grip_keeps_a_gap_from_the_create_button(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        Options {
            cache: true,
            ..Options::default()
        },
    )
    .await;
    harness.open(solution_row(), cx).expect("the dialog opens");

    let create = cx
        .debug_bounds("new-project-create")
        .expect("the footer draws Create");
    let grip = cx
        .debug_bounds("new-project-resize-grip")
        .expect("the dialog draws the grip");

    assert!(
        grip.left() >= create.right() + px(12.),
        "grip {grip:?} is less than 12 px right of Create {create:?}"
    );
}

#[gpui::test]
async fn a_dropdown_is_as_wide_as_its_content_not_the_control_column(cx: &mut TestAppContext) {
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

    let trigger = cx
        .debug_bounds("new-project-framework-trigger")
        .expect("the framework dropdown is drawn");
    let form = modal.read_with(cx, |modal, _| modal.form_scroll.bounds());

    assert!(trigger.size.width >= px(130.), "not cramped: {trigger:?}");
    assert!(
        trigger.size.width < (form.size.width - px(150.)) * 0.6,
        "narrower than the control column: {trigger:?} in {form:?}"
    );
}
