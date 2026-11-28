use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, anyhow};
use async_compression::futures::bufread::GzipEncoder;
use fs::{FakeFs, Fs as _};
use futures::{
    AsyncReadExt as _, FutureExt as _, StreamExt as _, channel::oneshot, future::BoxFuture,
    io::BufReader,
};
use gpui::{App, AppContext as _, Entity, TestAppContext, VisualTestContext};
use http_client::{AsyncBody, HttpClient, Request, Response, Url, http::HeaderValue};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    build_problems::{ShownToasts, output_for_workspace},
    nuget_page::{
        Check, CheckState, DetailState, ManageNuGetPackages, Notice, NuGetPage, NuGetToast, Row,
        RowSource, Scope, SourceChoice, Tab,
    },
    test_runner::{DotnetInvocation, ProcessEvent, ProcessLauncher, RunningProcess, TestLauncher},
};

// Real output of `dotnet package ...` on throwaway projects (see crates/dotnet/src/packages.rs for
// the commands). The project paths inside are rewritten to the fake tree with `rooted`.
const LIST_OUTDATED: &str =
    include_str!("../../dotnet/src/fixtures_packages/list_outdated_solution.json");
const LIST_DEPRECATED: &str =
    include_str!("../../dotnet/src/fixtures_packages/list_deprecated.json");
const LIST_VULNERABLE: &str =
    include_str!("../../dotnet/src/fixtures_packages/list_vulnerable_transitive.json");
const LIST_NO_RESTORE: &str =
    include_str!("../../dotnet/src/fixtures_packages/list_no_restore.json");
const LIST_PLAIN: &str = include_str!("../../dotnet/src/fixtures_packages/list_plain.json");
const SEARCH_EXACT: &str =
    include_str!("../../dotnet/src/fixtures_packages/search_exact_match.json");
const REAL_PROJECT: &str = include_str!("../../dotnet/src/fixtures_packages/VendorCoreApi.csproj");
const REAL_PROPS: &str =
    include_str!("../../dotnet/src/fixtures_packages/vs_core_api.Directory.Packages.props");

// Real answers of api.nuget.org (see crates/dotnet/src/nuget_api.rs).
const SERVICE_INDEX: &str = include_str!("../../dotnet/src/fixtures_nuget/service_index.json");
const SEARCH_RESPONSE: &str = include_str!("../../dotnet/src/fixtures_nuget/search.json");
const REGISTRATION_VULNERABLE: &str =
    include_str!("../../dotnet/src/fixtures_nuget/registration_page_vulnerable.json");
const REGISTRATION_DEPRECATED: &str =
    include_str!("../../dotnet/src/fixtures_nuget/registration_page_deprecated.json");

const THROWAWAY_ROOT: &str = "/private/tmp/claude-501/-Users-matheussantos-Projects/0aece2e9-dddd-435c-a27e-78608786f9d9/scratchpad";
const SECRET: &str = "SENTINEL-SECRET-9f3a71";

/// Fixture paths point at throwaway projects; the tests keep their projects under /root.
fn rooted(text: &str) -> String {
    text.replace(
        &format!("{THROWAWAY_ROOT}/n0b/p1/p1.csproj"),
        "/root/Lib/Lib.csproj",
    )
    .replace(
        &format!("{THROWAWAY_ROOT}/n0b/p2/p2.csproj"),
        "/root/Lib/Lib.csproj",
    )
    .replace(
        &format!("{THROWAWAY_ROOT}/vsc/VendorCoreApi/VendorCoreApi.csproj"),
        "/root/VendorCoreApi/VendorCoreApi.csproj",
    )
}

// ----- the fake `dotnet` ------------------------------------------------------------------

#[derive(Default)]
struct Reply {
    lines: Vec<String>,
    exit_code: Option<i32>,
    hold: Option<oneshot::Receiver<()>>,
    /// Files the command rewrites, as the real CLI would.
    writes: Vec<(String, String)>,
}

impl Reply {
    fn lines(text: &str) -> Reply {
        Reply {
            lines: text.lines().map(str::to_string).collect(),
            exit_code: Some(0),
            ..Reply::default()
        }
    }

    fn failing(code: i32) -> Reply {
        Reply {
            lines: vec!["error: it failed".to_string()],
            exit_code: Some(code),
            ..Reply::default()
        }
    }
}

type Responder = Box<dyn Fn(&DotnetInvocation) -> Reply + Send + Sync>;

struct FakeDotnet {
    responder: Mutex<Responder>,
    launched: Mutex<Vec<(DotnetInvocation, bool)>>,
    fs: Arc<FakeFs>,
}

impl FakeDotnet {
    fn start(
        &self,
        invocation: DotnetInvocation,
        stdout_only: bool,
        cx: &App,
    ) -> Result<RunningProcess> {
        let reply = {
            let responder = self.responder.lock().map_err(|_| anyhow!("poisoned"))?;
            responder(&invocation)
        };
        self.launched
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push((invocation, stdout_only));
        let (events_sender, events) = futures::channel::mpsc::unbounded();
        let (kill_sender, mut kill_receiver) = futures::channel::mpsc::unbounded::<()>();
        let fs = self.fs.clone();
        cx.background_spawn(async move {
            for (path, text) in reply.writes {
                fs.insert_file(path, text.into_bytes()).await;
            }
            for line in reply.lines {
                events_sender.unbounded_send(ProcessEvent::Line(line)).ok();
            }
            let mut exit_code = reply.exit_code;
            if let Some(release) = reply.hold {
                let released = async {
                    release.await.ok();
                }
                .fuse();
                let killed = async { kill_receiver.next().await.is_some() }.fuse();
                futures::pin_mut!(released, killed);
                futures::select! {
                    () = released => {},
                    was_killed = killed => if was_killed { exit_code = None },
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

impl ProcessLauncher for FakeDotnet {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        self.start(invocation, false, cx)
    }

    fn launch_stdout_only(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        self.start(invocation, true, cx)
    }
}

// ----- the fake nuget.org ------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    url: String,
    headers: Vec<(String, String)>,
}

struct FakeNuGet {
    routes: Mutex<Vec<(String, Vec<u8>)>>,
    requests: Mutex<Vec<Recorded>>,
    user_agent: HeaderValue,
}

impl FakeNuGet {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            routes: Mutex::default(),
            requests: Mutex::default(),
            user_agent: HeaderValue::from_static("fake"),
        })
    }

    /// Answers 200 with `body` for every URL that contains `fragment`; the first route wins.
    fn route(&self, fragment: &str, body: &str) {
        self.route_bytes(fragment, body.as_bytes().to_vec());
    }

    fn route_bytes(&self, fragment: &str, body: Vec<u8>) {
        self.routes
            .lock()
            .expect("routes")
            .push((fragment.to_string(), body));
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests").clone()
    }

    fn urls(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|request| request.url)
            .collect()
    }

    fn searches(&self) -> Vec<String> {
        self.urls()
            .into_iter()
            .filter(|url| url.starts_with("https://azuresearch-usnc.nuget.org/query"))
            .collect()
    }
}

impl HttpClient for FakeNuGet {
    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(&self, request: Request<AsyncBody>) -> BoxFuture<'static, Result<Response<AsyncBody>>> {
        let url = request.uri().to_string();
        let headers = request
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        self.requests.lock().expect("requests").push(Recorded {
            url: url.clone(),
            headers,
        });
        let body = self
            .routes
            .lock()
            .expect("routes")
            .iter()
            .find(|(fragment, _)| url.contains(fragment.as_str()))
            .map(|(_, body)| body.clone());
        async move {
            Ok(match body {
                Some(body) => Response::builder()
                    .status(200)
                    .body(AsyncBody::from(body))?,
                None => Response::builder().status(404).body(AsyncBody::default())?,
            })
        }
        .boxed()
    }
}

// ----- the harness -------------------------------------------------------------------------

struct Harness {
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
    dotnet: Arc<FakeDotnet>,
    http: Arc<FakeNuGet>,
}

fn list_responder(outdated: String, deprecated: String, vulnerable: String) -> Responder {
    Box::new(move |invocation| {
        let arguments = &invocation.arguments;
        if arguments.iter().any(|argument| argument == "--outdated") {
            Reply::lines(&outdated)
        } else if arguments.iter().any(|argument| argument == "--deprecated") {
            Reply::lines(&deprecated)
        } else if arguments.iter().any(|argument| argument == "--vulnerable") {
            Reply::lines(&vulnerable)
        } else {
            Reply::lines("done")
        }
    })
}

fn quiet_responder() -> Responder {
    list_responder(
        LIST_PLAIN.to_string(),
        LIST_PLAIN.to_string(),
        LIST_PLAIN.to_string(),
    )
}

async fn setup(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
    responder: Responder,
) -> (Harness, &mut VisualTestContext) {
    let fs = FakeFs::new(cx.executor());
    let dotnet = Arc::new(FakeDotnet {
        responder: Mutex::new(responder),
        launched: Mutex::default(),
        fs: fs.clone(),
    });
    let http = FakeNuGet::new();
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(TestLauncher(dotnet.clone()));
        cx.set_http_client(http.clone());
        crate::build_problems::init(cx);
        crate::nuget_page::init(cx);
    });
    fs.insert_tree("/root", tree).await;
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
            fs,
            dotnet,
            http,
        },
        cx,
    )
}

impl Harness {
    fn open(&self, project: Option<&str>, cx: &mut VisualTestContext) -> Entity<NuGetPage> {
        cx.dispatch_action(ManageNuGetPackages {
            project: project.map(PathBuf::from),
        });
        cx.run_until_parked();
        self.page(cx).expect("the NuGet page is open")
    }

    fn page(&self, cx: &VisualTestContext) -> Option<Entity<NuGetPage>> {
        self.workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<NuGetPage>(cx).next()
        })
    }

    fn launched(&self) -> Vec<(DotnetInvocation, bool)> {
        self.dotnet.launched.lock().expect("launched").clone()
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.launched()
            .into_iter()
            .map(|(invocation, _)| invocation.arguments)
            .collect()
    }

    /// The commands that change packages, as the argument vectors the CLI received.
    fn changes(&self) -> Vec<Vec<String>> {
        self.commands()
            .into_iter()
            .filter(|arguments| {
                matches!(
                    arguments.get(1).map(String::as_str),
                    Some("add" | "update" | "remove")
                ) && arguments.first().map(String::as_str) == Some("package")
            })
            .collect()
    }

    fn toasts(&self, cx: &VisualTestContext) -> Vec<String> {
        cx.read(|cx| {
            cx.try_global::<ShownToasts>()
                .map(|toasts| toasts.0.iter().map(|toast| toast.message.clone()).collect())
                .unwrap_or_default()
        })
    }

    fn output(&self, cx: &VisualTestContext) -> String {
        let output = cx.read(|cx| output_for_workspace(&self.workspace.downgrade(), cx));
        output.map_or_else(String::new, |output| {
            output.read_with(cx, |output, _| output.history_text())
        })
    }
}

fn rows(page: &Entity<NuGetPage>, cx: &VisualTestContext) -> Vec<Row> {
    page.read_with(cx, |page, _| page.rows.clone())
}

fn row_ids(page: &Entity<NuGetPage>, cx: &VisualTestContext) -> Vec<String> {
    rows(page, cx).into_iter().map(|row| row.id).collect()
}

fn row(page: &Entity<NuGetPage>, id: &str, cx: &VisualTestContext) -> Row {
    rows(page, cx)
        .into_iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("no row {id}"))
}

fn set_query(page: &Entity<NuGetPage>, text: &str, cx: &mut VisualTestContext) {
    page.update_in(cx, |page, window, cx| {
        page.query_editor
            .update(cx, |editor, cx| editor.set_text(text, window, cx))
    });
}

fn set_tab(page: &Entity<NuGetPage>, tab: Tab, cx: &mut VisualTestContext) {
    page.update(cx, |page, cx| page.set_tab(tab, cx));
    cx.run_until_parked();
}

fn advance(cx: &mut VisualTestContext, milliseconds: u64) {
    cx.executor()
        .advance_clock(Duration::from_millis(milliseconds));
    cx.run_until_parked();
}

fn select(page: &Entity<NuGetPage>, id: &str, cx: &mut VisualTestContext) {
    let index = rows(page, cx)
        .iter()
        .position(|row| row.id == id)
        .unwrap_or_else(|| panic!("no row {id}"));
    page.update(cx, |page, cx| page.select_row(index, cx));
    cx.run_until_parked();
}

// ----- trees -------------------------------------------------------------------------------

fn csproj(references: &str) -> String {
    format!(
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup><ItemGroup>{references}</ItemGroup></Project>"
    )
}

/// SYNTHETIC: two projects without central versions. Newtonsoft.Json differs between them.
fn plain_tree() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"Api/Api.csproj\" /><Project Path=\"Lib/Lib.csproj\" /></Solution>",
        "Api": { "Api.csproj": csproj(
            "<PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.1\" /><PackageReference Include=\"Serilog\" Version=\"4.0.0\" />") },
        "Lib": { "Lib.csproj": csproj(
            "<PackageReference Include=\"Newtonsoft.Json\" Version=\"12.0.1\" /><PackageReference Include=\"System.Text.Json\" Version=\"8.0.0\" /><PackageReference Include=\"xunit\" Version=\"2.9.3\" /><PackageReference Include=\"Microsoft.Azure.ServiceBus\" Version=\"0.0.2-preview\" />") },
    })
}

/// The real core-api project and central props of the owner's solution (one project of it).
fn central_tree() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"VendorCoreApi/VendorCoreApi.csproj\" /></Solution>",
        "Directory.Packages.props": REAL_PROPS,
        "VendorCoreApi": { "VendorCoreApi.csproj": REAL_PROJECT },
    })
}

fn plain_responder() -> Responder {
    list_responder(
        rooted(LIST_OUTDATED),
        rooted(LIST_DEPRECATED),
        rooted(LIST_VULNERABLE),
    )
}

// ----- tests -------------------------------------------------------------------------------

#[gpui::test]
async fn installed_packages_come_from_the_files_before_any_check_has_finished(
    cx: &mut TestAppContext,
) {
    let (release, hold) = oneshot::channel();
    let hold = Mutex::new(Some(hold));
    let responder: Responder = Box::new(move |_| Reply {
        hold: hold.lock().expect("hold").take(),
        ..Reply::lines(LIST_PLAIN)
    });
    let (harness, cx) = setup(cx, central_tree(), responder).await;
    let page = harness.open(None, cx);

    // The first check is still running, the second has not started.
    assert_eq!(harness.launched().len(), 1);
    let expected: std::collections::BTreeSet<String> = REAL_PROJECT
        .split("<PackageReference Include=\"")
        .skip(1)
        .filter_map(|part| part.split('"').next())
        .map(str::to_string)
        .collect();
    let shown = row_ids(&page, cx);
    assert_eq!(shown.len(), expected.len());
    assert!(
        expected
            .iter()
            .all(|id| shown.iter().any(|shown| shown.eq_ignore_ascii_case(id)))
    );
    // Dapper has no Version in the project file: it comes from Directory.Packages.props.
    assert_eq!(row(&page, "Dapper", cx).subtitle, "2.1.89");
    assert_eq!(
        page.read_with(cx, |page, _| page.running_check()),
        Some(Check::Outdated)
    );
    drop(release);
}

#[gpui::test]
async fn installed_packages_without_central_versions_and_the_scope_switch(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);

    assert_eq!(
        row_ids(&page, cx),
        [
            "Microsoft.Azure.ServiceBus",
            "Newtonsoft.Json",
            "Serilog",
            "System.Text.Json",
            "xunit"
        ]
    );
    let newtonsoft = row(&page, "Newtonsoft.Json", cx);
    assert_eq!(newtonsoft.subtitle, "multiple versions");
    assert!(newtonsoft.versions_differ);
    assert_eq!(newtonsoft.projects_using, Some(2));
    assert_eq!(row(&page, "Serilog", cx).projects_using, Some(1));
    assert_eq!(page.read_with(cx, |page, _| page.installed_count()), 5);

    page.update(cx, |page, cx| {
        page.set_scope(Scope::Project("/root/Lib/Lib.csproj".into()), cx)
    });
    let in_lib = row(&page, "Newtonsoft.Json", cx);
    assert_eq!(in_lib.subtitle, "12.0.1");
    assert_eq!(in_lib.projects_using, None);
    assert!(!row_ids(&page, cx).contains(&"Serilog".to_string()));

    page.update(cx, |page, cx| page.set_scope(Scope::Solution, cx));
    assert_eq!(row_ids(&page, cx).len(), 5);
}

#[gpui::test]
async fn the_search_box_filters_the_installed_list_locally(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    let launched_before = harness.launched().len();

    set_query(&page, "json", cx);
    cx.run_until_parked();
    assert_eq!(row_ids(&page, cx), ["Newtonsoft.Json", "System.Text.Json"]);
    set_query(&page, "zzz", cx);
    cx.run_until_parked();
    assert!(row_ids(&page, cx).is_empty());
    set_query(&page, "", cx);
    cx.run_until_parked();
    assert_eq!(row_ids(&page, cx).len(), 5);

    assert_eq!(harness.launched().len(), launched_before);
    assert!(harness.http.urls().is_empty());
}

#[gpui::test]
async fn the_action_opens_one_page_per_solution_and_honours_the_project(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.scope.clone()),
        Scope::Solution
    );
    assert_eq!(page.read_with(cx, |page, _| page.tab), Tab::Installed);

    let again = harness.open(Some("/root/Api/Api.csproj"), cx);
    assert_eq!(again.entity_id(), page.entity_id());
    assert_eq!(
        page.read_with(cx, |page, _| page.scope.clone()),
        Scope::Project("/root/Api/Api.csproj".into())
    );
    let count = harness.workspace.read_with(cx, |workspace, cx| {
        workspace.items_of_type::<NuGetPage>(cx).count()
    });
    assert_eq!(count, 1);
}

#[gpui::test]
async fn the_action_starts_on_the_project_it_was_given(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(Some("/root/Lib/Lib.csproj"), cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.scope.clone()),
        Scope::Project("/root/Lib/Lib.csproj".into())
    );
    assert!(row_ids(&page, cx).contains(&"xunit".to_string()));
    assert!(!row_ids(&page, cx).contains(&"Serilog".to_string()));
}

#[gpui::test]
async fn without_a_solution_the_action_says_so_and_opens_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        json!({ "notes.txt": "nothing here" }),
        quiet_responder(),
    )
    .await;
    cx.dispatch_action(ManageNuGetPackages { project: None });
    cx.run_until_parked();
    assert!(harness.page(cx).is_none());
    let id = workspace::notifications::NotificationId::unique::<NuGetToast>();
    assert!(
        harness
            .workspace
            .read_with(cx, |workspace, _| workspace.has_notification(&id))
    );
}

#[gpui::test]
async fn the_checks_run_one_at_a_time_and_fill_the_marks_in(cx: &mut TestAppContext) {
    let gates: Arc<Mutex<Vec<oneshot::Sender<()>>>> = Arc::default();
    let responder: Responder = {
        let gates = gates.clone();
        let inner = plain_responder();
        Box::new(move |invocation| {
            let (release, hold) = oneshot::channel();
            gates.lock().expect("gates").push(release);
            Reply {
                hold: Some(hold),
                ..inner(invocation)
            }
        })
    };
    let (harness, cx) = setup(cx, plain_tree(), responder).await;
    let page = harness.open(None, cx);
    let state = |page: &Entity<NuGetPage>, cx: &VisualTestContext| {
        page.read_with(cx, |page, _| page.checks.clone())
    };

    assert_eq!(harness.launched().len(), 1);
    assert_eq!(state(&page, cx)[0], CheckState::Running);
    assert_eq!(state(&page, cx)[1], CheckState::Pending);
    assert_eq!(
        harness.commands()[0]
            .iter()
            .any(|argument| argument == "--outdated"),
        true
    );
    assert!(
        harness
            .launched()
            .iter()
            .all(|(_, stdout_only)| *stdout_only)
    );

    gates.lock().expect("gates").remove(0).send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 2);
    assert!(harness.commands()[1].contains(&"--deprecated".to_string()));
    assert_eq!(state(&page, cx)[0], CheckState::Done);

    gates.lock().expect("gates").remove(0).send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 3);
    let vulnerable = harness.commands()[2].clone();
    assert!(vulnerable.contains(&"--vulnerable".to_string()));
    assert!(vulnerable.contains(&"--include-transitive".to_string()));
    // The marks that exist so far.
    assert!(row(&page, "xunit", cx).deprecated);
    assert_eq!(row(&page, "Newtonsoft.Json", cx).severity, None);

    gates.lock().expect("gates").remove(0).send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity.as_deref(),
        Some("High")
    );
    assert_eq!(
        row(&page, "System.Text.Json", cx).severity.as_deref(),
        Some("High")
    );
    assert!(page.read_with(cx, |page, _| page.running_check()).is_none());
    // Every check is a solution-wide run in the solution directory, one `dotnet package list`.
    for (invocation, _) in harness.launched() {
        assert_eq!(invocation.directory, PathBuf::from("/root"));
        assert_eq!(
            invocation
                .environment
                .get("DOTNET_CLI_UI_LANGUAGE")
                .map(String::as_str),
            Some("en")
        );
        assert_eq!(invocation.arguments[..2], ["package", "list"]);
        assert!(
            invocation
                .arguments
                .contains(&"/root/Sample.slnx".to_string())
        );
    }
}

#[gpui::test]
async fn a_failing_check_shows_a_banner_and_does_not_stop_the_others(cx: &mut TestAppContext) {
    let inner = plain_responder();
    let responder: Responder = Box::new(move |invocation| {
        if invocation
            .arguments
            .iter()
            .any(|argument| argument == "--deprecated")
        {
            Reply::failing(1)
        } else {
            inner(invocation)
        }
    });
    let (harness, cx) = setup(cx, plain_tree(), responder).await;
    let page = harness.open(None, cx);

    assert_eq!(harness.launched().len(), 3);
    let notices = page.read_with(cx, |page, _| page.notices());
    assert_eq!(notices.len(), 1);
    assert!(matches!(
        &notices[0],
        Notice::CheckFailed(Check::Deprecated, _)
    ));
    assert!(notices[0].text().contains("deprecated"));
    assert!(!row(&page, "xunit", cx).deprecated);
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity.as_deref(),
        Some("High")
    );
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(0));

    // Retry runs only what has not finished.
    page.update(cx, |page, cx| page.start_status(&[Check::Deprecated], cx));
    cx.run_until_parked();
    assert_eq!(harness.launched().len(), 4);
    assert!(harness.commands()[3].contains(&"--deprecated".to_string()));
}

#[gpui::test]
async fn projects_that_were_never_restored_show_restore_needed_not_an_empty_list(
    cx: &mut TestAppContext,
) {
    let no_restore = rooted(LIST_NO_RESTORE);
    let responder: Responder = Box::new(move |invocation| {
        if invocation.arguments.first().map(String::as_str) == Some("restore") {
            Reply::lines("Restored")
        } else {
            Reply::lines(&no_restore)
        }
    });
    let (harness, cx) = setup(cx, plain_tree(), responder).await;
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);

    assert_eq!(
        page.read_with(cx, |page, _| page.restore_needed.clone()),
        ["Lib"]
    );
    let notices = page.read_with(cx, |page, _| page.notices());
    assert_eq!(notices, [Notice::RestoreNeeded(vec!["Lib".to_string()])]);
    assert!(notices[0].text().starts_with("Restore needed"));
    assert_eq!(
        page.read_with(cx, |page, cx| page.visible_text(cx))
            .contains("Every package is up to date."),
        false
    );

    let checks_before = harness.launched().len();
    page.update_in(cx, |page, window, cx| page.restore_packages(window, cx));
    cx.run_until_parked();
    let restore = harness
        .launched()
        .into_iter()
        .find(|(invocation, _)| invocation.arguments.first().map(String::as_str) == Some("restore"))
        .expect("the restore ran");
    assert_eq!(restore.0.arguments, ["restore", "/root/Sample.slnx"]);
    assert!(!restore.1, "the output of a restore is shown, not parsed");
    // The checks run again once the restore is done.
    assert!(harness.launched().len() >= checks_before + 1 + 3);
}

// ----- browse ------------------------------------------------------------------------------

fn nuget_org_routes(http: &FakeNuGet) {
    http.route("https://api.nuget.org/v3/index.json", SERVICE_INDEX);
    http.route("azuresearch-usnc.nuget.org/query", SEARCH_RESPONSE);
}

#[gpui::test]
async fn browse_searches_nuget_org_over_http_and_shows_popular_packages_for_an_empty_query(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Browse, cx);

    let searches = harness.http.searches();
    assert_eq!(searches.len(), 1);
    assert!(
        searches[0].contains("q=&"),
        "an empty query asks for the default results"
    );
    assert!(searches[0].contains("take=20"));
    assert!(searches[0].contains("skip=0"));
    let serilog = row(&page, "Serilog", cx);
    assert_eq!(serilog.subtitle, "4.4.0");
    assert!(serilog.verified);
    assert_eq!(serilog.source, RowSource::NugetOrg);
    assert!(serilog.downloads.is_some());
    // Serilog is installed in Api.
    assert!(serilog.installed);
    // Nothing went through the CLI for a browse of nuget.org alone, apart from the checks.
    assert!(
        harness
            .commands()
            .iter()
            .all(|arguments| arguments[..2] == ["package", "list"])
    );
}

fn search_page(prefix: &str, from: usize, count: usize) -> String {
    let data: Vec<serde_json::Value> = (from..from + count)
        .map(|index| {
            json!({
                "id": format!("{prefix}.{index:02}"),
                "version": "1.0.0",
                "description": "SYNTHETIC",
                "authors": ["someone"],
                "totalDownloads": 10,
                "verified": false,
                "versions": [{ "version": "1.0.0", "downloads": 10 }],
            })
        })
        .collect();
    json!({ "totalHits": 25, "data": data }).to_string()
}

#[gpui::test]
async fn browse_loads_twenty_at_a_time_and_load_more_asks_for_the_next_page(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    harness
        .http
        .route("https://api.nuget.org/v3/index.json", SERVICE_INDEX);
    harness.http.route("skip=20", &search_page("Pkg", 20, 5));
    harness.http.route(
        "azuresearch-usnc.nuget.org/query",
        &search_page("Pkg", 0, 20),
    );
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Browse, cx);

    assert_eq!(row_ids(&page, cx).len(), 20);
    assert!(page.read_with(cx, |page, _| page.browse.has_more()));
    page.update(cx, |page, cx| page.fetch_browse(true, false, cx));
    cx.run_until_parked();
    let ids = row_ids(&page, cx);
    assert_eq!(ids.len(), 25);
    assert_eq!(ids.first().map(String::as_str), Some("Pkg.00"));
    assert_eq!(ids.last().map(String::as_str), Some("Pkg.24"));
    assert!(!page.read_with(cx, |page, _| page.browse.has_more()));
    let searches = harness.http.searches();
    assert_eq!(searches.len(), 2);
    assert!(searches[1].contains("skip=20"));
}

#[gpui::test]
async fn typing_is_debounced_and_a_new_search_replaces_the_pending_one(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Browse, cx);
    assert_eq!(harness.http.searches().len(), 1);

    set_query(&page, "ser", cx);
    advance(cx, 100);
    set_query(&page, "seri", cx);
    advance(cx, 100);
    assert_eq!(
        harness.http.searches().len(),
        1,
        "still waiting for the typing to stop"
    );
    advance(cx, 300);
    let searches = harness.http.searches();
    assert_eq!(searches.len(), 2);
    assert!(searches[1].contains("q=seri&"));
    assert!(searches.iter().all(|url| !url.contains("q=ser&")));
}

const CONFIG_WITH_PRIVATE_FEED: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" protocolVersion="3" />
    <add key="github" value="https://nuget.pkg.github.com/Acme/index.json" />
  </packageSources>
  <packageSourceCredentials>
    <github>
      <add key="Username" value="SENTINEL-SECRET-9f3a71" />
      <add key="ClearTextPassword" value="SENTINEL-SECRET-9f3a71" />
    </github>
  </packageSourceCredentials>
  <apikeys>
    <add key="https://nuget.pkg.github.com/Acme/index.json" value="SENTINEL-SECRET-9f3a71" />
  </apikeys>
</configuration>"#;

fn private_feed_tree() -> serde_json::Value {
    let mut tree = plain_tree();
    tree["NuGet.Config"] = json!(CONFIG_WITH_PRIVATE_FEED);
    tree
}

fn private_feed_responder() -> Responder {
    let inner = quiet_responder();
    Box::new(move |invocation| {
        let arguments = &invocation.arguments;
        if arguments.get(1).map(String::as_str) == Some("search") {
            if arguments.contains(&"--exact-match".to_string()) {
                // The shape of the real exact-match answer, with this package's id.
                return Reply::lines(&SEARCH_EXACT.replace("Newtonsoft.Json", "Acme.Core"));
            }
            return Reply::lines(
                r#"{"version":2,"problems":[],"searchResult":[{"sourceName":"github","packages":[{"id":"Acme.Core","latestVersion":"3.1.0","totalDownloads":42,"owners":"acme"}]}]}"#,
            );
        }
        inner(invocation)
    })
}

#[gpui::test]
async fn a_private_source_goes_through_the_cli_with_source_and_never_through_http(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, private_feed_tree(), private_feed_responder()).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    let sources: Vec<String> = page.read_with(cx, |page, _| {
        page.sources
            .iter()
            .map(|source| source.name.clone())
            .collect()
    });
    assert_eq!(sources, ["nuget.org", "github"]);

    // Only the private source: no HTTP request of any kind.
    page.update(cx, |page, cx| {
        page.set_source_choice(SourceChoice::One(1), cx)
    });
    set_tab(&page, Tab::Browse, cx);
    set_query(&page, "Acme.Core", cx);
    advance(cx, 300);
    assert_eq!(harness.http.urls(), Vec::<String>::new());
    let search = harness
        .launched()
        .into_iter()
        .find(|(invocation, _)| invocation.arguments.get(1).map(String::as_str) == Some("search"))
        .expect("the CLI searched");
    assert_eq!(
        search.0.arguments,
        [
            "package",
            "search",
            "Acme.Core",
            "--source",
            "github",
            "--take",
            "20",
            "--skip",
            "0",
            "--format",
            "json"
        ]
    );
    assert!(search.1, "a json command reads stdout only");
    let acme = row(&page, "Acme.Core", cx);
    assert_eq!(acme.subtitle, "3.1.0");
    assert_eq!(acme.source, RowSource::Cli("github".to_string()));
    assert_eq!(acme.downloads, Some(42));

    // Its details come from the CLI too, with the explicit exact-match listing.
    select(&page, "Acme.Core", cx);
    assert_eq!(harness.http.urls(), Vec::<String>::new());
    let exact = harness
        .commands()
        .into_iter()
        .find(|arguments| arguments.contains(&"--exact-match".to_string()))
        .expect("the versions were asked for");
    assert_eq!(
        exact,
        [
            "package",
            "search",
            "Acme.Core",
            "--source",
            "github",
            "--exact-match",
            "--format",
            "json"
        ]
    );
    let versions = page.read_with(cx, |page, _| page.visible_versions());
    assert_eq!(versions, ["4.0.3", "4.0.2", "4.0.1", "3.5.8"]);
    page.read_with(cx, |page, _| {
        let details = page.details.as_ref().expect("details");
        assert_eq!(details.source, RowSource::Cli("github".to_string()));
        assert!(matches!(details.state, DetailState::Loaded));
    });

    // All sources: nuget.org over HTTP, the private feed over the CLI.
    page.update(cx, |page, cx| page.set_source_choice(SourceChoice::All, cx));
    advance(cx, 300);
    assert_eq!(harness.http.searches().len(), 1);
    let ids = row_ids(&page, cx);
    assert!(ids.contains(&"Serilog".to_string()));
    assert!(ids.contains(&"Acme.Core".to_string()));
}

// ----- details -----------------------------------------------------------------------------

fn gzip(text: &str) -> Vec<u8> {
    let mut compressed = Vec::new();
    futures::executor::block_on(
        GzipEncoder::new(BufReader::new(text.as_bytes())).read_to_end(&mut compressed),
    )
    .expect("gzip");
    compressed
}

fn registration_url(lower: &str, tail: &str) -> String {
    format!("https://api.nuget.org/v3/registration5-gz-semver2/{lower}/{tail}")
}

fn registration_index(lower: &str, pages: &[(&str, &str, &str)]) -> String {
    let items: Vec<_> = pages
        .iter()
        .map(|(name, first, last)| {
            json!({
                "@id": registration_url(lower, &format!("page/{name}.json")),
                "count": 1,
                "lower": first,
                "upper": last,
            })
        })
        .collect();
    json!({ "count": items.len(), "items": items }).to_string()
}

/// The registration of a package whose page is the given fixture, in plain JSON.
fn route_package(http: &FakeNuGet, id: &str, versions: &[&str], page: &str) {
    let lower = id.to_ascii_lowercase();
    http.route(
        &format!("v3-flatcontainer/{lower}/index.json"),
        &json!({ "versions": versions }).to_string(),
    );
    http.route(
        &format!("registration5-gz-semver2/{lower}/index.json"),
        &registration_index(
            &lower,
            &[(
                "1",
                versions.first().copied().unwrap_or_default(),
                versions.last().copied().unwrap_or_default(),
            )],
        ),
    );
    http.route(
        &format!("registration5-gz-semver2/{lower}/page/1.json"),
        page,
    );
}

/// A registration page with one version per `(version, description)`.
fn page_of(versions: &[(&str, &str)]) -> String {
    let items: Vec<_> = versions
        .iter()
        .map(|(version, description)| {
            json!({ "catalogEntry": { "version": version, "description": description } })
        })
        .collect();
    json!({ "count": items.len(), "items": items }).to_string()
}

fn chosen_description(page: &Entity<NuGetPage>, cx: &VisualTestContext) -> Option<String> {
    page.read_with(cx, |page, _| {
        page.details
            .as_ref()
            .and_then(|details| details.chosen_entry())
            .and_then(|entry| entry.description.clone())
    })
}

#[gpui::test]
async fn the_details_of_a_vulnerable_package_carry_severity_and_advisory(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), plain_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "System.Text.Json",
        &["5.0.0", "6.0.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    select(&page, "System.Text.Json", cx);

    page.read_with(cx, |page, _| {
        let details = page.details.as_ref().expect("details");
        assert!(matches!(details.state, DetailState::Loaded));
        assert_eq!(details.chosen.as_deref(), Some("6.0.0"));
        assert_eq!(page.visible_versions(), ["6.0.0", "5.0.0"]);
        let notes = page.vulnerability_notes();
        assert!(notes.contains(&(
            "High".to_string(),
            "https://github.com/advisories/GHSA-8g4q-xg66-9fp4".to_string()
        )));
        // The check of the CLI names the advisories of the installed version too.
        assert!(
            notes
                .iter()
                .any(|(_, url)| url.ends_with("GHSA-hh2w-p6rv-4g7w"))
        );
        // The installed projects are checked: Lib has it, Api does not.
        assert_eq!(
            details.checked.iter().cloned().collect::<Vec<_>>(),
            [PathBuf::from("/root/Lib/Lib.csproj")]
        );
    });
}

#[gpui::test]
async fn the_details_of_a_deprecated_package_carry_reasons_and_the_alternative(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Microsoft.Azure.ServiceBus",
        &["0.0.2-preview"],
        REGISTRATION_DEPRECATED,
    );
    let page = harness.open(None, cx);
    select(&page, "Microsoft.Azure.ServiceBus", cx);

    let note = page
        .read_with(cx, |page, _| page.deprecation_note())
        .expect("a deprecation");
    assert_eq!(note.reasons, ["Legacy"]);
    assert_eq!(
        note.alternative.as_deref(),
        Some("Azure.Messaging.ServiceBus")
    );
    assert!(
        note.message
            .is_some_and(|message| message.contains("obsolete"))
    );
    // Prerelease versions only appear with the checkbox on; the installed one is still chosen.
    assert_eq!(
        page.read_with(cx, |page, _| page
            .details
            .as_ref()
            .and_then(|details| details.chosen.clone())),
        Some("0.0.2-preview".to_string())
    );
}

#[gpui::test]
async fn gzip_compressed_registrations_are_decompressed(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), plain_responder()).await;
    nuget_org_routes(&harness.http);
    let lower = "system.text.json";
    harness.http.route(
        &format!("v3-flatcontainer/{lower}/index.json"),
        &json!({ "versions": ["5.0.0", "6.0.0"] }).to_string(),
    );
    harness.http.route_bytes(
        &format!("registration5-gz-semver2/{lower}/index.json"),
        gzip(&registration_index(lower, &[("1", "5.0.0", "6.0.0")])),
    );
    harness.http.route_bytes(
        &format!("registration5-gz-semver2/{lower}/page/1.json"),
        gzip(REGISTRATION_VULNERABLE),
    );
    let page = harness.open(None, cx);
    select(&page, "System.Text.Json", cx);

    page.read_with(cx, |page, _| {
        let details = page.details.as_ref().expect("details");
        assert!(matches!(details.state, DetailState::Loaded));
        assert_eq!(details.chosen.as_deref(), Some("6.0.0"));
        assert!(page.vulnerability_notes().contains(&(
            "High".to_string(),
            "https://github.com/advisories/GHSA-8g4q-xg66-9fp4".to_string()
        )));
    });
}

#[gpui::test]
async fn the_semver2_registration_hive_is_asked_for_not_the_semver1_one(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["3.0.0", "4.0.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);

    let urls = harness.http.urls();
    assert!(
        urls.iter()
            .any(|url| url.contains("registration5-gz-semver2/serilog/"))
    );
    assert!(
        urls.iter()
            .all(|url| !url.contains("registration5-semver1"))
    );
}

#[gpui::test]
async fn a_semver2_version_gets_its_metadata(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["3.0.0", "4.0.0-rc.1.5", "4.0.0+build.7"],
        &page_of(&[
            ("3.0.0", "plain"),
            ("4.0.0-rc.1.5", "dotted prerelease"),
            ("4.0.0+build.7", "build metadata"),
        ]),
    );
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    assert_eq!(
        chosen_description(&page, cx).as_deref(),
        Some("build metadata")
    );

    page.update(cx, |page, cx| page.set_include_prerelease(true, cx));
    page.update(cx, |page, cx| {
        page.choose_version("4.0.0-rc.1.5".to_string(), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        chosen_description(&page, cx).as_deref(),
        Some("dotted prerelease")
    );
}

#[gpui::test]
async fn older_registration_pages_are_fetched_only_when_a_version_in_them_is_chosen(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    let lower = "serilog";
    harness.http.route(
        &format!("v3-flatcontainer/{lower}/index.json"),
        &json!({ "versions": ["1.0.0", "1.5.0", "2.0.0", "3.0.0"] }).to_string(),
    );
    harness.http.route_bytes(
        &format!("registration5-gz-semver2/{lower}/index.json"),
        gzip(&registration_index(
            lower,
            &[("old", "1.0.0", "1.5.0"), ("new", "2.0.0", "3.0.0")],
        )),
    );
    harness.http.route_bytes(
        &format!("registration5-gz-semver2/{lower}/page/old.json"),
        gzip(&page_of(&[("1.0.0", "first"), ("1.5.0", "second")])),
    );
    harness.http.route(
        &format!("registration5-gz-semver2/{lower}/page/new.json"),
        &page_of(&[("2.0.0", "third"), ("3.0.0", "fourth")]),
    );
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);

    assert_eq!(chosen_description(&page, cx).as_deref(), Some("fourth"));
    let fetched = |harness: &Harness, name: &str| {
        harness
            .http
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("page/{name}.json")))
    };
    assert!(fetched(&harness, "new"));
    assert!(!fetched(&harness, "old"));

    page.update(cx, |page, cx| page.choose_version("1.5.0".to_string(), cx));
    cx.run_until_parked();
    assert!(fetched(&harness, "old"));
    assert_eq!(chosen_description(&page, cx).as_deref(), Some("second"));
}

#[gpui::test]
async fn the_version_list_hides_prereleases_until_the_checkbox_is_on(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["3.0.0", "4.0.0", "4.1.0-beta.1", "4.1.0-alpha.3", "3.1.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.visible_versions()),
        ["4.0.0", "3.1.0", "3.0.0"]
    );
    page.update(cx, |page, cx| page.set_include_prerelease(true, cx));
    assert_eq!(
        page.read_with(cx, |page, _| page.visible_versions()),
        ["4.0.0", "3.1.0", "3.0.0", "4.1.0-beta.1", "4.1.0-alpha.3"]
    );
}

// ----- writes ------------------------------------------------------------------------------

fn select_newtonsoft(harness: &Harness, page: &Entity<NuGetPage>, cx: &mut VisualTestContext) {
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Newtonsoft.Json",
        &["12.0.1", "13.0.1", "13.0.3"],
        REGISTRATION_VULNERABLE,
    );
    select(page, "Newtonsoft.Json", cx);
}

fn toggle(page: &Entity<NuGetPage>, project: &str, cx: &mut VisualTestContext) {
    page.update(cx, |page, cx| page.toggle_checked(project.into(), cx));
}

#[gpui::test]
async fn install_update_and_remove_build_explicit_commands_for_the_checked_projects(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);

    // Both projects reference it, so both are checked.
    let (install, update, remove) = page.read_with(cx, |page, _| {
        (
            page.plan_install().expect("plan"),
            page.plan_update().expect("plan"),
            page.plan_remove().expect("plan"),
        )
    });
    assert!(install.is_empty(), "it is installed everywhere");
    assert_eq!(
        update
            .iter()
            .map(|step| step.arguments.clone())
            .collect::<Vec<_>>(),
        [
            vec![
                "package",
                "update",
                "Newtonsoft.Json@13.0.3",
                "--project",
                "/root/Api/Api.csproj"
            ],
            vec![
                "package",
                "update",
                "Newtonsoft.Json@13.0.3",
                "--project",
                "/root/Lib/Lib.csproj"
            ],
        ]
    );
    assert_eq!(update[0].project, "Api");
    assert_eq!(remove.len(), 2);

    // One project only.
    toggle(&page, "/root/Api/Api.csproj", cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [[
            "package",
            "update",
            "Newtonsoft.Json@13.0.3",
            "--project",
            "/root/Lib/Lib.csproj"
        ]]
    );
    let (invocation, stdout_only) = harness
        .launched()
        .into_iter()
        .find(|(invocation, _)| invocation.arguments.get(1).map(String::as_str) == Some("update"))
        .expect("the update ran");
    assert!(!stdout_only, "the output of a change is shown to the user");
    assert_eq!(invocation.directory, PathBuf::from("/root"));
    assert_eq!(
        invocation
            .environment
            .get("DOTNET_CLI_UI_LANGUAGE")
            .map(String::as_str),
        Some("en")
    );
    assert!(
        harness
            .output(cx)
            .contains("Update Newtonsoft.Json to 13.0.3")
    );
    assert!(
        harness.output(cx).contains(
            "$ dotnet package update Newtonsoft.Json@13.0.3 --project /root/Lib/Lib.csproj"
        )
    );

    // Several projects, one after the other: Api does not have Serilog... it has; Lib has not.
    set_tab(&page, Tab::Installed, cx);
    route_package(
        &harness.http,
        "Serilog",
        &["4.0.0", "4.4.0"],
        REGISTRATION_VULNERABLE,
    );
    select(&page, "Serilog", cx);
    toggle(&page, "/root/Lib/Lib.csproj", cx);
    page.update_in(cx, |page, window, cx| page.install(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes().last().cloned(),
        Some(
            [
                "package",
                "add",
                "Serilog",
                "--project",
                "/root/Lib/Lib.csproj",
                "--version",
                "4.4.0"
            ]
            .map(str::to_string)
            .to_vec()
        )
    );
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes().last().cloned(),
        Some(
            [
                "package",
                "remove",
                "Serilog",
                "--project",
                "/root/Api/Api.csproj"
            ]
            .map(str::to_string)
            .to_vec()
        )
    );
}

#[gpui::test]
async fn a_change_that_spans_projects_runs_them_one_after_another_in_order(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [
            [
                "package",
                "update",
                "Newtonsoft.Json@13.0.3",
                "--project",
                "/root/Api/Api.csproj"
            ],
            [
                "package",
                "update",
                "Newtonsoft.Json@13.0.3",
                "--project",
                "/root/Lib/Lib.csproj"
            ],
        ]
    );
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message == "Update Newtonsoft.Json to 13.0.3 finished.")
    );
    // After a success the checks run again.
    let lists = harness
        .commands()
        .iter()
        .filter(|arguments| arguments[..2] == ["package", "list"])
        .count();
    assert_eq!(lists, 6);
}

#[gpui::test]
async fn a_failure_on_the_second_project_names_it_and_stops(cx: &mut TestAppContext) {
    let inner = quiet_responder();
    let responder: Responder = Box::new(move |invocation| {
        let arguments = &invocation.arguments;
        if arguments.get(1).map(String::as_str) == Some("remove")
            && arguments.contains(&"/root/Lib/Lib.csproj".to_string())
        {
            Reply::failing(1)
        } else {
            inner(invocation)
        }
    });
    let tree = json!({
        "Sample.slnx": "<Solution><Project Path=\"A/A.csproj\" /><Project Path=\"Lib/Lib.csproj\" /><Project Path=\"Z/Z.csproj\" /></Solution>",
        "A": { "A.csproj": csproj("<PackageReference Include=\"Serilog\" Version=\"4.0.0\" />") },
        "Lib": { "Lib.csproj": csproj("<PackageReference Include=\"Serilog\" Version=\"4.0.0\" />") },
        "Z": { "Z.csproj": csproj("<PackageReference Include=\"Serilog\" Version=\"4.0.0\" />") },
    });
    let (harness, cx) = setup(cx, tree, responder).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();

    assert_eq!(
        harness.changes(),
        [
            [
                "package",
                "remove",
                "Serilog",
                "--project",
                "/root/A/A.csproj"
            ],
            [
                "package",
                "remove",
                "Serilog",
                "--project",
                "/root/Lib/Lib.csproj"
            ],
        ],
        "the third project is never touched"
    );
    let message = harness
        .toasts(cx)
        .into_iter()
        .find(|message| message.contains("failed"))
        .expect("a failure was announced");
    assert!(message.contains("Lib"), "{message}");
    assert!(!message.contains("finished"));
    assert!(harness.output(cx).contains("failed on Lib"));
    assert!(!page.read_with(cx, |page, _| page.is_busy()));
}

#[gpui::test]
async fn stop_kills_the_running_command_and_skips_the_rest(cx: &mut TestAppContext) {
    let (release, hold) = oneshot::channel::<()>();
    let hold = Mutex::new(Some(hold));
    let inner = quiet_responder();
    let responder: Responder = Box::new(move |invocation| {
        if invocation.arguments.get(1).map(String::as_str) == Some("update") {
            Reply {
                hold: hold.lock().expect("hold").take(),
                lines: vec!["Restoring".to_string()],
                exit_code: Some(0),
                writes: Vec::new(),
            }
        } else {
            inner(invocation)
        }
    });
    let (harness, cx) = setup(cx, plain_tree(), responder).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.is_busy()));
    assert_eq!(harness.changes().len(), 1);

    page.update(cx, |page, _| page.stop_operation());
    cx.run_until_parked();
    assert_eq!(harness.changes().len(), 1);
    assert!(!page.read_with(cx, |page, _| page.is_busy()));
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message.contains("was stopped"))
    );
    drop(release);
}

#[gpui::test]
async fn upgrade_all_asks_first_and_issues_only_explicit_versions(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_tree(), plain_responder()).await;
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);

    let ids = row_ids(&page, cx);
    assert_eq!(
        ids,
        [
            "AWSSDK.Core",
            "Dapper",
            "Npgsql",
            "PostHog.AspNetCore",
            "Scalar.AspNetCore",
            "Serilog.Sinks.OpenTelemetry"
        ]
    );
    assert_eq!(row(&page, "Npgsql", cx).subtitle, "10.0.3 \u{2192} 11.0.0");
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(6));
    let updates = page.read_with(cx, |page, _| page.planned_updates(None));
    assert_eq!(
        page.read_with(cx, |page, _| page.major_jumps(&updates)),
        ["Npgsql 10.0.3 \u{2192} 11.0.0"]
    );

    page.update_in(cx, |page, window, cx| page.upgrade_all(window, cx));
    cx.run_until_parked();
    assert!(
        harness.changes().is_empty(),
        "nothing runs before the prompt is answered"
    );
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Upgrade");
    cx.run_until_parked();

    let changes = harness.changes();
    assert_eq!(changes.len(), 1, "one command per project");
    let command = &changes[0];
    assert_eq!(command[..2], ["package", "update"]);
    let project_flag = command
        .iter()
        .position(|argument| argument == "--project")
        .expect("--project");
    let packages = &command[2..project_flag];
    assert_eq!(packages.len(), 6);
    assert!(
        packages.iter().all(|package| package.contains('@')),
        "{packages:?}"
    );
    assert!(packages.contains(&"Npgsql@11.0.0".to_string()));
    assert_eq!(
        command[project_flag + 1],
        "/root/VendorCoreApi/VendorCoreApi.csproj"
    );
}

#[gpui::test]
async fn declining_the_upgrade_all_prompt_runs_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_tree(), plain_responder()).await;
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    page.update_in(cx, |page, window, cx| page.upgrade_all(window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(harness.changes().is_empty());
}

#[gpui::test]
async fn update_selected_updates_only_the_checked_packages(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_tree(), plain_responder()).await;
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    page.update(cx, |page, cx| {
        page.update_selection.insert("dapper".to_string());
        page.update_selection.insert("npgsql".to_string());
        cx.notify();
    });
    page.update_in(cx, |page, window, cx| page.update_selected(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [[
            "package",
            "update",
            "Dapper@2.1.100",
            "Npgsql@11.0.0",
            "--project",
            "/root/VendorCoreApi/VendorCoreApi.csproj"
        ]]
    );
}

fn props_with(packages: &[(&str, &str)]) -> String {
    let versions: String = packages
        .iter()
        .map(|(id, version)| format!("<PackageVersion Include=\"{id}\" Version=\"{version}\" />\n"))
        .collect();
    format!(
        "<Project>\n<PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>\n<ItemGroup>\n{versions}</ItemGroup>\n</Project>\n"
    )
}

fn central_two_projects() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"A/A.csproj\" /><Project Path=\"B/B.csproj\" /></Solution>",
        "Directory.Packages.props": props_with(&[("Orphan.Pkg", "1.0.0"), ("Shared.Pkg", "2.0.0"), ("Kept.Pkg", "3.0.0")]),
        "A": { "A.csproj": csproj("<PackageReference Include=\"Orphan.Pkg\" /><PackageReference Include=\"Shared.Pkg\" />") },
        "B": { "B.csproj": csproj("<PackageReference Include=\"Shared.Pkg\" /><PackageReference Include=\"Kept.Pkg\" />") },
    })
}

#[gpui::test]
async fn removing_the_last_use_under_central_versions_removes_its_props_line(
    cx: &mut TestAppContext,
) {
    let inner = quiet_responder();
    let responder: Responder = Box::new(move |invocation| {
        // What `dotnet package remove Orphan.Pkg --project A` does to the project file.
        if invocation.arguments.get(1).map(String::as_str) == Some("remove") {
            Reply {
                writes: vec![(
                    "/root/A/A.csproj".to_string(),
                    csproj("<PackageReference Include=\"Shared.Pkg\" />"),
                )],
                ..Reply::lines("removed")
            }
        } else {
            inner(invocation)
        }
    });
    let (harness, cx) = setup(cx, central_two_projects(), responder).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    select(&page, "Orphan.Pkg", cx);
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();

    let props = harness
        .fs
        .load("/root/Directory.Packages.props".as_ref())
        .await
        .expect("props");
    assert!(!props.contains("Orphan.Pkg"), "{props}");
    assert!(props.contains("Shared.Pkg") && props.contains("Kept.Pkg"));
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message.contains("removed from Directory.Packages.props"))
    );
    assert_eq!(row_ids(&page, cx), ["Kept.Pkg", "Shared.Pkg"]);
}

#[gpui::test]
async fn a_central_version_another_project_still_uses_is_kept(cx: &mut TestAppContext) {
    let inner = quiet_responder();
    let responder: Responder = Box::new(move |invocation| {
        if invocation.arguments.get(1).map(String::as_str) == Some("remove") {
            Reply {
                writes: vec![(
                    "/root/A/A.csproj".to_string(),
                    csproj("<PackageReference Include=\"Orphan.Pkg\" />"),
                )],
                ..Reply::lines("removed")
            }
        } else {
            inner(invocation)
        }
    });
    let (harness, cx) = setup(cx, central_two_projects(), responder).await;
    nuget_org_routes(&harness.http);
    let page = harness.open(None, cx);
    select(&page, "Shared.Pkg", cx);
    toggle(&page, "/root/B/B.csproj", cx);
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();

    assert_eq!(
        harness.changes(),
        [[
            "package",
            "remove",
            "Shared.Pkg",
            "--project",
            "/root/A/A.csproj"
        ]]
    );
    let props = harness
        .fs
        .load("/root/Directory.Packages.props".as_ref())
        .await
        .expect("props");
    assert!(props.contains("Shared.Pkg"), "B still uses it");
}

// ----- credentials -------------------------------------------------------------------------

#[gpui::test]
async fn no_credential_text_reaches_a_request_a_command_or_the_screen(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, private_feed_tree(), private_feed_responder()).await;
    // The user-level config holds credentials too.
    harness
        .fs
        .create_dir(&paths::home_dir().join(".nuget/NuGet"))
        .await
        .expect("home directory");
    harness
        .fs
        .insert_file(
            paths::home_dir().join(".nuget/NuGet/NuGet.Config"),
            format!(
                "<configuration><packageSourceCredentials><x><add key=\"ClearTextPassword\" value=\"{SECRET}\"/></x></packageSourceCredentials></configuration>"
            )
            .into_bytes(),
        )
        .await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["4.0.0", "4.4.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Browse, cx);
    set_query(&page, "Acme.Core", cx);
    advance(cx, 300);
    select(&page, "Acme.Core", cx);
    select(&page, "Serilog", cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    set_query(&page, "", cx);
    set_tab(&page, Tab::Installed, cx);
    select(&page, "Serilog", cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();

    assert!(!harness.http.urls().is_empty());
    for request in harness.http.requests() {
        assert!(!request.url.contains(SECRET), "{}", request.url);
        for (name, value) in &request.headers {
            assert!(
                !name.contains(SECRET) && !value.contains(SECRET),
                "{name}: {value}"
            );
        }
        assert!(
            !request.url.contains("nuget.pkg.github.com"),
            "the private feed is never reached over HTTP: {}",
            request.url
        );
        assert!(
            !request
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        );
    }
    assert!(harness.launched().len() > 3);
    for (invocation, _) in harness.launched() {
        assert!(
            !invocation
                .arguments
                .iter()
                .any(|argument| argument.contains(SECRET))
        );
        assert!(
            !invocation
                .environment
                .iter()
                .any(|(name, value)| name.contains(SECRET) || value.contains(SECRET))
        );
        assert!(!invocation.directory.to_string_lossy().contains(SECRET));
    }
    let shown = page.read_with(cx, |page, cx| page.visible_text(cx));
    assert!(shown.contains("github https://nuget.pkg.github.com/Acme/index.json"));
    assert!(!shown.contains(SECRET));
    assert!(!harness.output(cx).contains(SECRET));
    assert!(
        harness
            .toasts(cx)
            .iter()
            .all(|message| !message.contains(SECRET))
    );
    // The page itself holds no credential in any source it keeps.
    page.read_with(cx, |page, _| {
        assert!(
            page.sources
                .iter()
                .all(|source| !format!("{source:?}").contains(SECRET))
        );
    });
}
