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
        CheckState, DetailState, ICON_CACHE_LIMIT, ManageNugetPackages, Note, Notice, NuGetPage,
        NuGetToast, Readme, Row, RowSource, Scope, SourceChoice, Stage, Tab, short_failure,
    },
    test_runner::{DotnetInvocation, ProcessEvent, ProcessLauncher, RunningProcess, TestLauncher},
};

// Real output of `dotnet package ...` on throwaway projects (see crates/dotnet/src/packages.rs for
// the commands).
const ADD_RESTORE_FAILED: &str =
    include_str!("../../dotnet/src/fixtures_packages/add_restore_failed.txt");
const README_SERILOG: &str = include_str!("../../dotnet/src/fixtures_nuget/readme_serilog.md");
const SEARCH_EXACT: &str =
    include_str!("../../dotnet/src/fixtures_packages/search_exact_match.json");
const REAL_PROJECT: &str = include_str!("../../dotnet/src/fixtures_packages/VendorCoreApi.csproj");
const REAL_PROPS: &str =
    include_str!("../../dotnet/src/fixtures_packages/vs_core_api.Directory.Packages.props");
const PROJECT_ASSETS: &str = include_str!("../../dotnet/src/fixtures_packages/project_assets.json");

// Real answers of api.nuget.org (see crates/dotnet/src/nuget_api.rs).
const SERVICE_INDEX: &str = include_str!("../../dotnet/src/fixtures_nuget/service_index.json");
const SEARCH_RESPONSE: &str = include_str!("../../dotnet/src/fixtures_nuget/search.json");
const REGISTRATION_VULNERABLE: &str =
    include_str!("../../dotnet/src/fixtures_nuget/registration_page_vulnerable.json");
const REGISTRATION_DEPRECATED: &str =
    include_str!("../../dotnet/src/fixtures_nuget/registration_page_deprecated.json");
const VULNERABILITY_INDEX: &str =
    include_str!("../../dotnet/src/fixtures_nuget/vulnerability_index.json");
const VULNERABILITY_BASE: &str =
    include_str!("../../dotnet/src/fixtures_nuget/vulnerability_base.json");
const VULNERABILITY_UPDATE: &str =
    include_str!("../../dotnet/src/fixtures_nuget/vulnerability_update.json");

const SECRET: &str = "SENTINEL-SECRET-9f3a71";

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
                if let Some(parent) = std::path::Path::new(&path).parent() {
                    fs.create_dir(parent).await.ok();
                }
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
    /// Requests whose URL contains the fragment wait for the channel before they are answered.
    gates: Mutex<Vec<(String, oneshot::Receiver<()>)>>,
    /// Requests whose URL contains the fragment fail like a dropped connection.
    offline: Mutex<Vec<String>>,
}

impl FakeNuGet {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            routes: Mutex::default(),
            requests: Mutex::default(),
            user_agent: HeaderValue::from_static("fake"),
            gates: Mutex::default(),
            offline: Mutex::default(),
        })
    }

    fn gate(&self, fragment: &str) -> oneshot::Sender<()> {
        let (release, hold) = oneshot::channel();
        self.gates
            .lock()
            .expect("gates")
            .push((fragment.to_string(), hold));
        release
    }

    fn go_offline(&self, fragment: &str) {
        self.offline
            .lock()
            .expect("offline")
            .push(fragment.to_string());
    }

    fn come_online(&self) {
        self.offline.lock().expect("offline").clear();
    }

    /// Answers 200 with `body` for every URL that contains `fragment`; the first route wins.
    fn route(&self, fragment: &str, body: &str) {
        self.route_bytes(fragment, body.as_bytes().to_vec());
    }

    /// Replaces the answer of a route that exists.
    fn reroute(&self, fragment: &str, body: &str) {
        self.routes
            .lock()
            .expect("routes")
            .retain(|(known, _)| known != fragment);
        self.route(fragment, body);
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
        let gate = {
            let mut gates = self.gates.lock().expect("gates");
            gates
                .iter()
                .position(|(fragment, _)| url.contains(fragment.as_str()))
                .map(|position| gates.remove(position).1)
        };
        let unreachable = self
            .offline
            .lock()
            .expect("offline")
            .iter()
            .any(|fragment| url.contains(fragment.as_str()));
        async move {
            if let Some(gate) = gate {
                gate.await.ok();
            }
            if unreachable {
                return Err(anyhow!("connection refused"));
            }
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

/// What every other `dotnet` command (add, update, remove, restore) answers.
fn quiet_responder() -> Responder {
    Box::new(|_| Reply::lines("done"))
}

/// nuget.org as the page asks it: the service index and the vulnerability pages. Packages are
/// added with `route_versions`; one that is not routed answers 404, like an id nuget.org lacks.
fn route_nuget_org(http: &FakeNuGet) {
    http.route("https://api.nuget.org/v3/index.json", SERVICE_INDEX);
    http.route("vulnerabilities/index.json", VULNERABILITY_INDEX);
    http.route("vulnerability.base.json", VULNERABILITY_BASE);
    http.route("vulnerability.update.json", VULNERABILITY_UPDATE);
}

fn route_versions(http: &FakeNuGet, id: &str, versions: &[&str]) {
    http.route(
        &format!("v3-flatcontainer/{}/index.json", id.to_ascii_lowercase()),
        &json!({ "versions": versions }).to_string(),
    );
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
    route_nuget_org(&http);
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
        self.open_package(project, None, cx)
    }

    fn open_package(
        &self,
        project: Option<&str>,
        package: Option<&str>,
        cx: &mut VisualTestContext,
    ) -> Entity<NuGetPage> {
        cx.dispatch_action(ManageNugetPackages {
            project: project.map(PathBuf::from),
            package: package.map(str::to_string),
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

/// The `(id, version)` pairs of a props file.
fn props_versions(props: &str) -> Vec<(String, String)> {
    props
        .split("<PackageVersion ")
        .skip(1)
        .filter_map(|part| {
            let id = part.split("Include=\"").nth(1)?.split('"').next()?;
            let version = part.split("Version=\"").nth(1)?.split('"').next()?;
            Some((id.to_string(), version.to_string()))
        })
        .collect()
}

/// The six packages of the owner's solution that had a newer version when the fixtures were made
/// (`dotnet package list --outdated`): id, installed, latest.
const CENTRAL_UPDATES: [(&str, &str, &str); 6] = [
    ("AWSSDK.Core", "4.1.1.1", "4.1.1.2"),
    ("Dapper", "2.1.89", "2.1.100"),
    ("Npgsql", "10.0.3", "11.0.0"),
    ("PostHog.AspNetCore", "2.10.0", "2.10.1"),
    ("Scalar.AspNetCore", "3.0.2", "3.3.0"),
    ("Serilog.Sinks.OpenTelemetry", "4.2.0", "4.3.0"),
];

/// nuget.org for `central_tree`: every package of its props file at the version the props file
/// asks for, and the six outdated ones with their newer version too.
fn route_central_world(http: &FakeNuGet) {
    for (id, version) in props_versions(REAL_PROPS) {
        match CENTRAL_UPDATES.iter().find(|(known, _, _)| *known == id) {
            Some((_, installed, latest)) => route_versions(http, &id, &[installed, latest]),
            None => route_versions(http, &id, &[&version]),
        }
    }
}

// ----- tests -------------------------------------------------------------------------------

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
    let requests_before = harness.http.urls();
    assert!(
        !requests_before.is_empty(),
        "opening asks nuget.org for the latest versions"
    );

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
    assert_eq!(
        harness.http.urls(),
        requests_before,
        "filtering searches nothing"
    );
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
    cx.dispatch_action(ManageNugetPackages {
        project: None,
        package: None,
    });
    cx.run_until_parked();
    assert!(harness.page(cx).is_none());
    let id = workspace::notifications::NotificationId::unique::<NuGetToast>();
    assert!(
        harness
            .workspace
            .read_with(cx, |workspace, _| workspace.has_notification(&id))
    );
}

// ----- the background status --------------------------------------------------------------

fn urls_containing(http: &FakeNuGet, fragment: &str) -> Vec<String> {
    http.urls()
        .into_iter()
        .filter(|url| url.contains(fragment))
        .collect()
}

/// The version-list requests, one per package id.
fn flat_requests(http: &FakeNuGet) -> Vec<String> {
    urls_containing(http, "v3-flatcontainer/")
        .into_iter()
        .filter(|url| url.ends_with("/index.json"))
        .collect()
}

fn stage_state(page: &Entity<NuGetPage>, stage: Stage, cx: &VisualTestContext) -> CheckState {
    page.read_with(cx, |page, _| page.stages[stage as usize].clone())
}

fn notice_texts(page: &Entity<NuGetPage>, cx: &VisualTestContext) -> Vec<String> {
    page.read_with(cx, |page, _| {
        page.notices().iter().map(Notice::text).collect()
    })
}

#[gpui::test]
async fn installed_packages_come_from_the_files_before_any_status_has_finished(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
    let release = harness.http.gate("https://api.nuget.org/v3/index.json");
    let page = harness.open(None, cx);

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
    // nuget.org has not answered the first request.
    assert_eq!(stage_state(&page, Stage::Updates, cx), CheckState::Pending);
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), None);
    assert!(!row(&page, "Dapper", cx).has_update);

    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(stage_state(&page, Stage::Updates, cx), CheckState::Done);
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(6));
    assert!(row(&page, "Dapper", cx).has_update);
}

#[gpui::test]
async fn the_status_asks_nuget_org_over_http_and_never_runs_dotnet_package_list(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
    let page = harness.open(None, cx);

    assert_eq!(
        harness.commands(),
        Vec::<Vec<String>>::new(),
        "the status needs no dotnet process at all"
    );
    let total = page.read_with(cx, |page, _| page.installed_count());
    let flat = flat_requests(&harness.http);
    assert_eq!(flat.len(), total, "one version list per package id");
    let distinct: std::collections::BTreeSet<&String> = flat.iter().collect();
    assert_eq!(distinct.len(), total);
    assert_eq!(
        urls_containing(&harness.http, "https://api.nuget.org/v3/index.json").len(),
        1,
        "the service index is read once and kept"
    );
    assert_eq!(
        urls_containing(&harness.http, "vulnerabilit").len(),
        3,
        "the vulnerability index and its base and update pages, once"
    );
    assert_eq!(urls_containing(&harness.http, "azuresearch").len(), 0);
    for stage in [Stage::Updates, Stage::Vulnerabilities, Stage::Deprecations] {
        assert_eq!(stage_state(&page, stage, cx), CheckState::Done);
    }
    assert!(page.read_with(cx, |page, _| page.notices().is_empty()));
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(1)],
        "the project has no assets file in this tree"
    );
    assert_eq!(page.read_with(cx, |page, _| page.progress_text()), None);
}

#[gpui::test]
async fn the_latest_versions_are_asked_eight_at_a_time_and_the_progress_line_counts(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
    let mut releases: Vec<_> = (0..60)
        .map(|_| harness.http.gate("v3-flatcontainer/"))
        .collect();
    let page = harness.open(None, cx);
    let total = page.read_with(cx, |page, _| page.installed_count());

    assert_eq!(flat_requests(&harness.http).len(), 8);
    assert_eq!(
        page.read_with(cx, |page, _| page.progress_text()),
        Some(format!("Checking {total} packages\u{2026}  0/{total}"))
    );
    releases.remove(0).send(()).ok();
    cx.run_until_parked();
    assert_eq!(flat_requests(&harness.http).len(), 9, "a slot was freed");
    assert_eq!(
        page.read_with(cx, |page, _| page.progress_text()),
        Some(format!("Checking {total} packages\u{2026}  1/{total}"))
    );

    for release in releases {
        release.send(()).ok();
    }
    cx.run_until_parked();
    assert_eq!(flat_requests(&harness.http).len(), total);
    assert_eq!(page.read_with(cx, |page, _| page.progress_text()), None);
}

#[gpui::test]
async fn a_new_run_ends_the_one_in_flight(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
    let releases: Vec<_> = (0..80)
        .map(|_| harness.http.gate("v3-flatcontainer/"))
        .collect();
    let page = harness.open(None, cx);
    let total = page.read_with(cx, |page, _| page.installed_count());
    assert_eq!(flat_requests(&harness.http).len(), 8);

    page.update(cx, |page, cx| page.refresh(cx));
    cx.run_until_parked();
    for release in releases {
        release.send(()).ok();
    }
    cx.run_until_parked();
    assert_eq!(
        flat_requests(&harness.http).len(),
        8 + total,
        "the first run asked no further once the second started"
    );
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(6));
}

#[gpui::test]
async fn the_prerelease_checkbox_changes_the_latest_without_asking_nuget_org_again(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.1.0-beta.1"]);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(row_ids(&page, cx), Vec::<String>::new());
    let asked = flat_requests(&harness.http).len();

    page.update(cx, |page, cx| page.set_include_prerelease(true, cx));
    cx.run_until_parked();
    assert_eq!(
        row(&page, "Serilog", cx).subtitle,
        "4.0.0 \u{2192} 4.1.0-beta.1"
    );
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(1));

    page.update(cx, |page, cx| page.set_include_prerelease(false, cx));
    cx.run_until_parked();
    assert_eq!(row_ids(&page, cx), Vec::<String>::new());
    assert_eq!(
        flat_requests(&harness.http).len(),
        asked,
        "cached for the life of the page"
    );
}

fn private_tree() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"App/App.csproj\" /></Solution>",
        "NuGet.Config": CONFIG_WITH_PRIVATE_FEED,
        "App": { "App.csproj": csproj(
            "<PackageReference Include=\"Serilog\" Version=\"4.0.0\" /><PackageReference Include=\"Acme.Core\" Version=\"3.5.8\" /><PackageReference Include=\"Acme.A\" Version=\"1.0.0\" /><PackageReference Include=\"Acme.B\" Version=\"1.0.0\" /><PackageReference Include=\"Acme.C\" Version=\"1.0.0\" /><PackageReference Include=\"Acme.D\" Version=\"1.0.0\" />") },
    })
}

#[gpui::test]
async fn an_id_nuget_org_does_not_have_is_looked_up_on_the_other_sources_three_at_a_time(
    cx: &mut TestAppContext,
) {
    let gates: Arc<Mutex<Vec<oneshot::Sender<()>>>> = Arc::default();
    let responder: Responder = {
        let gates = gates.clone();
        Box::new(move |invocation| {
            let arguments = &invocation.arguments;
            if arguments.get(1).map(String::as_str) == Some("search")
                && arguments.contains(&"--exact-match".to_string())
            {
                let (release, hold) = oneshot::channel();
                gates.lock().expect("gates").push(release);
                let id = arguments.get(2).cloned().unwrap_or_default();
                // The shape of the real exact-match answer, with this package's id.
                return Reply {
                    hold: Some(hold),
                    ..Reply::lines(&SEARCH_EXACT.replace("Newtonsoft.Json", &id))
                };
            }
            Reply::lines("done")
        })
    };
    let (harness, cx) = setup(cx, private_tree(), responder).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    let page = harness.open(None, cx);

    // Five ids are unknown to nuget.org (404): three searches run, the others wait.
    assert_eq!(harness.launched().len(), 3);
    assert_eq!(
        page.read_with(cx, |page, _| page.progress_text()),
        Some("Checking 6 packages\u{2026}  1/6".to_string())
    );
    while let Some(release) = {
        let next = gates.lock().expect("gates").pop();
        next
    } {
        release.send(()).ok();
        cx.run_until_parked();
    }
    cx.run_until_parked();
    let searches: Vec<(DotnetInvocation, bool)> = harness.launched();
    assert_eq!(searches.len(), 5);
    assert!(searches.iter().all(|(_, stdout_only)| *stdout_only));
    let acme = searches
        .iter()
        .find(|(invocation, _)| {
            invocation.arguments.get(2).map(String::as_str) == Some("Acme.Core")
        })
        .expect("Acme.Core was searched for");
    assert_eq!(
        acme.0.arguments,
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
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(
        row(&page, "Acme.Core", cx).subtitle,
        "3.5.8 \u{2192} 4.0.3",
        "the version the private source lists"
    );
    assert_eq!(row(&page, "Serilog", cx).subtitle, "4.0.0 \u{2192} 4.4.0");
    // Only the id nuget.org knows has its icon; the others keep the generic one.
    let icon = page
        .read_with(cx, |page, _| page.icon_of("Serilog"))
        .expect("an icon url");
    assert!(icon.ends_with("/serilog/4.4.0/icon"), "{icon}");
    assert_eq!(
        page.read_with(cx, |page, _| page.icon_of("Acme.Core")),
        None
    );
    let sent = harness.http.urls().join("\n").to_ascii_lowercase();
    assert!(!sent.contains("nuget.pkg.github.com"));
}

#[gpui::test]
async fn offline_shows_one_banner_per_stage_with_retry_and_no_path(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    harness.http.go_offline("api.nuget.org");
    let page = harness.open(None, cx);

    let notices = page.read_with(cx, |page, _| page.notices());
    assert_eq!(notices.len(), 3, "{notices:?}");
    assert!(matches!(
        &notices[0],
        Notice::StageFailed(Stage::Updates, _)
    ));
    assert!(matches!(
        &notices[1],
        Notice::StageFailed(Stage::Vulnerabilities, _)
    ));
    assert!(matches!(
        &notices[2],
        Notice::StageFailed(Stage::Deprecations, _)
    ));
    assert!(page.read_with(cx, |page, _| page.updates_unknown()));
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), None);
    for text in notice_texts(&page, cx) {
        assert!(!text.contains("/root"), "{text}");
    }
    assert!(notice_texts(&page, cx)[0].starts_with("Checking for updates failed"));
    assert_eq!(
        row_ids(&page, cx).len(),
        5,
        "the installed list is untouched"
    );

    harness.http.come_online();
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    page.update(cx, |page, cx| page.start_status(&[Stage::Updates], cx));
    cx.run_until_parked();
    assert_eq!(notice_texts(&page, cx).len(), 1);
    page.update(cx, |page, cx| {
        page.start_status(&[Stage::Vulnerabilities], cx)
    });
    cx.run_until_parked();
    assert!(notice_texts(&page, cx).is_empty());
    assert!(!page.read_with(cx, |page, _| page.updates_unknown()));
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(row_ids(&page, cx), ["Serilog"]);
}

#[gpui::test]
async fn an_unreachable_vulnerability_index_fails_only_its_stage_and_keeps_the_updates(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    harness.http.go_offline("vulnerabilities/index.json");
    let page = harness.open(None, cx);

    let notices = page.read_with(cx, |page, _| page.notices());
    assert_eq!(notices.len(), 1);
    assert!(matches!(
        &notices[0],
        Notice::StageFailed(Stage::Vulnerabilities, _)
    ));
    assert!(!page.read_with(cx, |page, _| page.updates_unknown()));
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(1));
    assert_eq!(row(&page, "Newtonsoft.Json", cx).severity, None);

    harness.http.come_online();
    page.update(cx, |page, cx| {
        page.start_status(&[Stage::Vulnerabilities], cx)
    });
    cx.run_until_parked();
    assert!(notice_texts(&page, cx).is_empty());
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity.as_deref(),
        Some("High")
    );
}

#[gpui::test]
async fn a_package_that_cannot_be_looked_up_is_counted_not_bannered(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    harness.http.go_offline("v3-flatcontainer/xunit/");
    harness
        .http
        .go_offline("v3-flatcontainer/system.text.json/");
    let page = harness.open(None, cx);

    assert_eq!(page.read_with(cx, |page, _| page.notices().len()), 0);
    assert!(!page.read_with(cx, |page, _| page.updates_unknown()));
    let notes = page.read_with(cx, |page, _| page.notes());
    assert_eq!(
        notes,
        [
            Note::TransitiveUnchecked(2),
            Note::LookupsFailed(vec!["system.text.json".to_string(), "xunit".to_string()])
        ]
    );
    assert_eq!(notes[1].text(), "2 packages could not be checked");
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(1));

    harness.http.come_online();
    page.update(cx, |page, cx| page.start_status(&[Stage::Updates], cx));
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(2)]
    );
}

#[gpui::test]
async fn the_installed_versions_in_the_files_are_checked_against_the_advisories(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);

    // Newtonsoft.Json 12.0.1 (Lib) is in "(, 13.0.1)"; 13.0.1 (Api) is not. System.Text.Json 8.0.0
    // is in "[7.0.0, 8.0.4)".
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity.as_deref(),
        Some("High")
    );
    assert_eq!(
        row(&page, "System.Text.Json", cx).severity.as_deref(),
        Some("High")
    );
    assert_eq!(row(&page, "Serilog", cx).severity, None);
    assert_eq!(row(&page, "xunit", cx).severity, None);
    page.update(cx, |page, cx| {
        page.set_scope(Scope::Project("/root/Api/Api.csproj".into()), cx)
    });
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity,
        None,
        "the scope decides which versions count"
    );
    assert_eq!(
        urls_containing(&harness.http, "vulnerabilit").len(),
        3,
        "the pages are read once"
    );
}

/// SYNTHETIC: Lib has a restored set (the real assets file of a throwaway project that references
/// Serilog.Sinks.File 5.0.0), Api has none.
fn transitive_tree() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"Api/Api.csproj\" /><Project Path=\"Lib/Lib.csproj\" /></Solution>",
        "Api": { "Api.csproj": csproj("<PackageReference Include=\"xunit\" Version=\"2.9.3\" />") },
        "Lib": {
            "Lib.csproj": csproj("<PackageReference Include=\"Serilog.Sinks.File\" Version=\"5.0.0\" />"),
            "obj": { "project.assets.json": PROJECT_ASSETS },
        },
    })
}

/// SYNTHETIC: the real assets file of the throwaway project, for a project that asks for `direct`
/// at `version` instead of Serilog.Sinks.File: the restore of a project is only trusted while it
/// asks for what the project file lists. A restore writes a plain version as `[version, )`.
fn assets_asking_for(direct: &str, version: &str) -> String {
    let mut assets: serde_json::Value = serde_json::from_str(PROJECT_ASSETS).expect("real assets");
    let dependencies = assets["project"]["frameworks"]["net8.0"]["dependencies"]
        .as_object_mut()
        .expect("the direct dependencies");
    let mut entry = dependencies
        .remove("Serilog.Sinks.File")
        .expect("the throwaway project's reference");
    entry["version"] = json!(format!("[{version}, )"));
    dependencies.insert(direct.to_string(), entry);
    assets.to_string()
}

fn route_serilog_advisory(http: &FakeNuGet) {
    // SYNTHETIC: the real pages have no advisory for Serilog.
    http.reroute(
        "vulnerability.base.json",
        r#"{"serilog":[{"url":"https://github.com/advisories/GHSA-synthetic","severity":3,"versions":"(, 2.10.1)"}]}"#,
    );
}

#[gpui::test]
async fn a_vulnerable_transitive_package_is_a_muted_group_naming_the_project(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);

    let rows = rows(&page, cx);
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        [
            "Serilog.Sinks.File",
            "xunit",
            "Transitive (vulnerable only)",
            "Serilog"
        ]
    );
    assert!(rows[2].header && !rows[2].transitive);
    let transitive = &rows[3];
    assert!(transitive.transitive && !transitive.header);
    assert_eq!(transitive.severity.as_deref(), Some("Critical"));
    assert_eq!(transitive.subtitle, "2.10.0 \u{b7} in Lib");
    assert_eq!(page.read_with(cx, |page, _| page.installed_count()), 2);

    // The heading is not a package.
    page.update(cx, |page, cx| page.select_row(2, cx));
    assert!(page.read_with(cx, |page, _| page.details.is_none()));
    // A transitive package opens its details with the projects that have it checked: adding a
    // newer version as a direct reference is the fix.
    page.update(cx, |page, cx| page.select_row(3, cx));
    assert_eq!(
        page.read_with(cx, |page, _| page.details.as_ref().map(|details| details
            .checked
            .iter()
            .cloned()
            .collect::<Vec<_>>())),
        Some(vec![PathBuf::from("/root/Lib/Lib.csproj")])
    );

    // The query filters the group too, and the scope narrows it.
    set_query(&page, "xun", cx);
    cx.run_until_parked();
    assert_eq!(row_ids(&page, cx), ["xunit"]);
    set_query(&page, "", cx);
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.set_scope(Scope::Project("/root/Api/Api.csproj".into()), cx)
    });
    assert_eq!(row_ids(&page, cx), ["xunit"]);
}

#[gpui::test]
async fn projects_without_an_assets_file_say_so_and_restore_fills_them_in(cx: &mut TestAppContext) {
    let responder: Responder = Box::new(|invocation| {
        if invocation.arguments.first().map(String::as_str) == Some("restore") {
            Reply {
                writes: vec![(
                    "/root/Api/obj/project.assets.json".to_string(),
                    assets_asking_for("xunit", "2.9.3"),
                )],
                ..Reply::lines("Restored")
            }
        } else {
            Reply::lines("done")
        }
    });
    let (harness, cx) = setup(cx, transitive_tree(), responder).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);

    let notes = page.read_with(cx, |page, _| page.notes());
    assert_eq!(notes, [Note::TransitiveUnchecked(1)]);
    assert_eq!(
        notes[0].text(),
        "Transitive packages of 1 project were not checked (restore needed)"
    );
    assert!(
        page.read_with(cx, |page, _| page.notices().is_empty()),
        "a note, not a banner"
    );

    page.update_in(cx, |page, window, cx| page.restore_packages(window, cx));
    cx.run_until_parked();
    let restore = harness
        .launched()
        .into_iter()
        .find(|(invocation, _)| invocation.arguments.first().map(String::as_str) == Some("restore"))
        .expect("the restore ran");
    assert_eq!(restore.0.arguments, ["restore", "/root/Sample.slnx"]);
    assert!(!restore.1, "the output of a restore is shown, not parsed");
    assert!(page.read_with(cx, |page, _| page.notes().is_empty()));
    let transitive: Vec<String> = rows(&page, cx)
        .into_iter()
        .filter(|row| row.transitive)
        .map(|row| row.subtitle)
        .collect();
    assert_eq!(transitive, ["2.10.0 \u{b7} in Api, Lib"]);
}

#[gpui::test]
async fn a_deprecated_package_is_marked_when_its_registration_arrives_and_last(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_package(
        &harness.http,
        "Microsoft.Azure.ServiceBus",
        &["0.0.2-preview"],
        REGISTRATION_DEPRECATED,
    );
    let release = harness
        .http
        .gate("registration5-gz-semver2/microsoft.azure.servicebus/index.json");
    let page = harness.open(None, cx);

    assert!(!row(&page, "Microsoft.Azure.ServiceBus", cx).deprecated);
    assert_eq!(
        stage_state(&page, Stage::Deprecations, cx),
        CheckState::Running
    );
    assert_eq!(
        page.read_with(cx, |page, _| page.progress_text()),
        Some("Checking for deprecated packages\u{2026}".to_string())
    );
    release.send(()).ok();
    cx.run_until_parked();
    assert!(row(&page, "Microsoft.Azure.ServiceBus", cx).deprecated);
    assert!(!row(&page, "Serilog", cx).deprecated);
    assert_eq!(
        stage_state(&page, Stage::Deprecations, cx),
        CheckState::Done
    );

    let urls = harness.http.urls();
    let last_before = urls
        .iter()
        .rposition(|url| {
            (url.contains("v3-flatcontainer/") && url.ends_with("/index.json"))
                || url.contains("vulnerabilit")
        })
        .expect("version and vulnerability requests");
    let first_registration = urls
        .iter()
        .position(|url| url.contains("registration5"))
        .expect("registration requests");
    assert!(
        first_registration > last_before,
        "deprecations come after the versions and the vulnerabilities"
    );
}

async fn write_file(harness: &Harness, path: &str, text: &str) {
    harness.fs.insert_file(path, text.as_bytes().to_vec()).await;
}

#[gpui::test]
async fn the_page_follows_the_files_on_disk(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(row_ids(&page, cx), ["Serilog"]);
    set_tab(&page, Tab::Installed, cx);
    assert!(row_ids(&page, cx).contains(&"Serilog".to_string()));

    // A reference deleted by hand leaves the list, and the update with it.
    write_file(
        &harness,
        "/root/Api/Api.csproj",
        &csproj("<PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.1\" />"),
    )
    .await;
    advance(cx, 400);
    assert!(!row_ids(&page, cx).contains(&"Serilog".to_string()));
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(0));

    // An unreadable project file is a banner by name, and fixing the file drops it.
    write_file(
        &harness,
        "/root/Api/Api.csproj",
        "<Project><ItemGroup></Project>",
    )
    .await;
    advance(cx, 400);
    let notices = notice_texts(&page, cx);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].starts_with("Api has an unreadable project file"),
        "{notices:?}"
    );
    assert!(!notices[0].contains("/root"), "{notices:?}");
    write_file(
        &harness,
        "/root/Api/Api.csproj",
        &csproj("<PackageReference Include=\"Serilog\" Version=\"4.0.0\" />"),
    )
    .await;
    advance(cx, 400);
    assert!(notice_texts(&page, cx).is_empty());
    assert!(row_ids(&page, cx).contains(&"Serilog".to_string()));
}

#[gpui::test]
async fn an_edit_looks_up_only_the_packages_that_are_new_and_refresh_looks_up_all(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    route_versions(&harness.http, "New.Pkg", &["1.0.0", "1.1.0"]);
    let page = harness.open(None, cx);
    assert_eq!(flat_requests(&harness.http).len(), 5);

    write_file(&harness, "/root/Api/Api.csproj", &csproj("<PackageReference Include=\"Serilog\" Version=\"4.0.0\" /><PackageReference Include=\"New.Pkg\" Version=\"1.0.0\" />")).await;
    advance(cx, 400);
    let flat = flat_requests(&harness.http);
    assert_eq!(flat.len(), 6, "{flat:?}");
    assert!(flat[5].contains("new.pkg"));
    assert_eq!(
        urls_containing(&harness.http, "vulnerabilit").len(),
        6,
        "only the advisories of the installed ids are kept, so a new id reads the pages again"
    );
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(row(&page, "New.Pkg", cx).subtitle, "1.0.0 \u{2192} 1.1.0");

    // A version that changes is not looked up again either: the list holds every version.
    write_file(&harness, "/root/Api/Api.csproj", &csproj("<PackageReference Include=\"Serilog\" Version=\"4.4.0\" /><PackageReference Include=\"New.Pkg\" Version=\"1.0.0\" />")).await;
    advance(cx, 400);
    assert_eq!(flat_requests(&harness.http).len(), 6);
    assert_eq!(
        urls_containing(&harness.http, "vulnerabilit").len(),
        6,
        "a version that changes needs no new advisories"
    );
    assert!(!row_ids(&page, cx).contains(&"Serilog".to_string()));

    page.update(cx, |page, cx| page.refresh(cx));
    cx.run_until_parked();
    assert_eq!(
        flat_requests(&harness.http).len(),
        12,
        "Refresh asks everything again"
    );
    assert_eq!(urls_containing(&harness.http, "vulnerabilit").len(), 9);
}

#[gpui::test]
async fn an_assets_file_written_by_a_restore_outside_the_page_fills_in_the_transitive_group(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(1)]
    );

    harness
        .fs
        .create_dir("/root/Api/obj".as_ref())
        .await
        .expect("obj");
    write_file(
        &harness,
        "/root/Api/obj/project.assets.json",
        &assets_asking_for("xunit", "2.9.3"),
    )
    .await;
    advance(cx, 400);

    assert!(page.read_with(cx, |page, _| page.notes().is_empty()));
    let transitive: Vec<String> = rows(&page, cx)
        .into_iter()
        .filter(|row| row.transitive)
        .map(|row| row.subtitle)
        .collect();
    assert_eq!(transitive, ["2.10.0 \u{b7} in Api, Lib"]);
}

#[gpui::test]
async fn a_file_written_again_with_the_same_text_asks_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    let _page = harness.open(None, cx);
    let before = harness.http.urls().len();

    write_file(
        &harness,
        "/root/Api/Api.csproj",
        &csproj(
            "<PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.1\" /><PackageReference Include=\"Serilog\" Version=\"4.0.0\" />",
        ),
    )
    .await;
    advance(cx, 400);

    assert_eq!(harness.http.urls().len(), before);
}

#[gpui::test]
async fn a_change_to_a_file_the_page_does_not_read_is_ignored(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let _page = harness.open(None, cx);
    let before = harness.http.urls().len();

    write_file(&harness, "/root/Api/Program.cs", "class P {}").await;
    advance(cx, 400);
    assert_eq!(harness.http.urls().len(), before);
}

#[gpui::test]
async fn the_central_line_shows_whenever_the_package_has_a_central_version(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_three_projects(), quiet_responder()).await;
    route_versions(&harness.http, "Shared.Pkg", &["2.0.0", "2.5.0"]);
    let page = harness.open(None, cx);
    select(&page, "Shared.Pkg", cx);

    // Straight after selecting, before another version is picked.
    assert!(page.read_with(cx, |page, _| page.central_change().is_none()));
    assert_eq!(
        page.read_with(cx, |page, _| page.central_line()).as_deref(),
        Some(
            "Versions are managed centrally in Directory.Packages.props: changing it applies to all 2 projects that use this package"
        )
    );
    set_tab(&page, Tab::Updates, cx);
    select(&page, "Shared.Pkg", cx);
    assert!(page.read_with(cx, |page, _| page.central_line()).is_some());
}

#[gpui::test]
async fn a_package_without_a_central_version_has_no_central_line(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    assert_eq!(page.read_with(cx, |page, _| page.central_line()), None);
}

/// SYNTHETIC: two projects share one central Newtonsoft.Json.
fn central_newtonsoft() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"A/A.csproj\" /><Project Path=\"B/B.csproj\" /></Solution>",
        "Directory.Packages.props": props_with(&[("Newtonsoft.Json", "12.0.1")]),
        "A": { "A.csproj": csproj("<PackageReference Include=\"Newtonsoft.Json\" />") },
        "B": { "B.csproj": csproj("<PackageReference Include=\"Newtonsoft.Json\" />") },
    })
}

#[gpui::test]
async fn after_a_central_update_both_tabs_are_right_without_waiting_for_a_restore(
    cx: &mut TestAppContext,
) {
    // What `dotnet package update Newtonsoft.Json@13.0.4 --project A` does under central versions.
    let responder: Responder = Box::new(|invocation| {
        if invocation.arguments.get(1).map(String::as_str) == Some("update") {
            Reply {
                writes: vec![(
                    "/root/Directory.Packages.props".to_string(),
                    props_with(&[("Newtonsoft.Json", "13.0.4")]),
                )],
                ..Reply::lines("Updated")
            }
        } else {
            Reply::lines("done")
        }
    });
    let (harness, cx) = setup(cx, central_newtonsoft(), responder).await;
    route_versions(
        &harness.http,
        "Newtonsoft.Json",
        &["12.0.1", "13.0.1", "13.0.4"],
    );
    let page = harness.open(None, cx);

    let before = row(&page, "Newtonsoft.Json", cx);
    assert_eq!(before.severity.as_deref(), Some("High"));
    assert!(before.has_update);
    set_tab(&page, Tab::Updates, cx);
    let updates = row(&page, "Newtonsoft.Json", cx);
    assert_eq!(updates.subtitle, "12.0.1 \u{2192} 13.0.4");
    assert_eq!(updates.projects_using, Some(2));
    assert_eq!(
        page.read_with(cx, |page, _| page.upgrade_all_label()),
        "Upgrade all (1)"
    );

    page.update_in(cx, |page, window, cx| page.upgrade_all(window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Upgrade");
    cx.run_until_parked();

    assert_eq!(
        harness.changes(),
        [[
            "package",
            "update",
            "Newtonsoft.Json@13.0.4",
            "--project",
            "/root/A/A.csproj"
        ]],
        "one update changes the version for both projects"
    );
    assert_eq!(
        row_ids(&page, cx),
        Vec::<String>::new(),
        "no update for either project"
    );
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(0));
    assert_eq!(
        page.read_with(cx, |page, _| page.upgrade_all_label()),
        "Upgrade all (0)"
    );
    set_tab(&page, Tab::Installed, cx);
    let after = row(&page, "Newtonsoft.Json", cx);
    assert_eq!(after.severity, None, "13.0.4 is not in any advisory range");
    assert!(!after.has_update);
    assert_eq!(after.subtitle, "13.0.4");
    assert!(
        harness
            .commands()
            .iter()
            .all(|arguments| arguments.get(1).map(String::as_str) != Some("list"))
    );
}

#[gpui::test]
async fn the_action_can_name_a_package_to_select(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open_package(Some("/root/Api/Api.csproj"), Some("Serilog"), cx);

    assert_eq!(page.read_with(cx, |page, _| page.tab), Tab::Installed);
    assert_eq!(
        page.read_with(cx, |page, _| page.scope.clone()),
        Scope::Project("/root/Api/Api.csproj".into())
    );
    let selected = page.read_with(cx, |page, _| {
        (
            page.selected
                .and_then(|index| page.rows.get(index))
                .map(|row| row.id.clone()),
            page.details.as_ref().map(|details| details.id.clone()),
        )
    });
    assert_eq!(
        selected,
        (Some("Serilog".to_string()), Some("Serilog".to_string()))
    );

    // Again, on the page that is open: another project and package, from the Updates tab.
    set_tab(&page, Tab::Updates, cx);
    let again = harness.open_package(Some("/root/Lib/Lib.csproj"), Some("xunit"), cx);
    assert_eq!(again.entity_id(), page.entity_id());
    assert_eq!(page.read_with(cx, |page, _| page.tab), Tab::Installed);
    assert_eq!(
        page.read_with(cx, |page, _| page
            .details
            .as_ref()
            .map(|details| details.id.clone())),
        Some("xunit".to_string())
    );

    // A package the project does not have selects nothing.
    harness.open_package(None, Some("Missing.Pkg"), cx);
    assert_eq!(
        page.read_with(cx, |page, _| page
            .details
            .as_ref()
            .map(|details| details.id.clone())),
        Some("xunit".to_string())
    );
}

#[test]
fn the_action_reads_a_package_and_defaults_to_none() {
    let with: ManageNugetPackages =
        serde_json::from_str(r#"{"project":"/r/A.csproj","package":"Serilog"}"#).expect("parses");
    assert_eq!(with.package.as_deref(), Some("Serilog"));
    let without: ManageNugetPackages = serde_json::from_str("{}").expect("parses");
    assert_eq!(without, ManageNugetPackages::default());
}

/// SYNTHETIC: 20 projects that between them reference 66 packages.
fn twenty_projects() -> (serde_json::Value, Vec<String>) {
    let ids: Vec<String> = (0..66).map(|index| format!("Pkg.{index:02}")).collect();
    let mut tree = serde_json::Map::new();
    let mut solution = String::from("<Solution>");
    for project in 0..20 {
        let references: String = ids
            .iter()
            .skip(project * 3)
            .take(9)
            .chain(ids.iter().take(1 + project % 3))
            .map(|id| format!("<PackageReference Include=\"{id}\" Version=\"1.0.0\" />"))
            .collect();
        solution.push_str(&format!(
            "<Project Path=\"P{project}/P{project}.csproj\" />"
        ));
        let mut files = serde_json::Map::new();
        files.insert(format!("P{project}.csproj"), json!(csproj(&references)));
        tree.insert(format!("P{project}"), serde_json::Value::Object(files));
    }
    solution.push_str("</Solution>");
    tree.insert("Sample.slnx".to_string(), json!(solution));
    (serde_json::Value::Object(tree), ids)
}

#[gpui::test]
async fn a_twenty_project_solution_costs_one_request_per_package_and_a_handful_more(
    cx: &mut TestAppContext,
) {
    let (tree, ids) = twenty_projects();
    let (harness, cx) = setup(cx, tree, quiet_responder()).await;
    for id in &ids {
        route_versions(&harness.http, id, &["1.0.0", "1.1.0"]);
    }
    let page = harness.open(None, cx);

    assert_eq!(page.read_with(cx, |page, _| page.installed_count()), 66);
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(66));
    assert_eq!(flat_requests(&harness.http).len(), 66);
    // 1 service index + 66 version lists + 3 vulnerability + 66 registrations (404 here, so one
    // request each; nuget.org answers with an index and a page, two each).
    let others: Vec<String> = harness
        .http
        .urls()
        .into_iter()
        .filter(|url| !url.contains("v3-flatcontainer/") && !url.contains("registration5"))
        .collect();
    assert_eq!(others.len(), 4, "{others:?}");
    assert_eq!(urls_containing(&harness.http, "registration5").len(), 66);
    assert!(harness.commands().is_empty());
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
    // Nothing went through the CLI for a browse of nuget.org alone.
    assert!(harness.commands().is_empty());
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

    // Only the private source: no HTTP request of any kind for the search.
    let requests_before = harness.http.urls().len();
    page.update(cx, |page, cx| {
        page.set_source_choice(SourceChoice::One(1), cx)
    });
    set_tab(&page, Tab::Browse, cx);
    set_query(&page, "Acme.Core", cx);
    advance(cx, 300);
    assert_eq!(harness.http.urls().len(), requests_before);
    let search = harness
        .launched()
        .into_iter()
        .find(|(invocation, _)| {
            invocation.arguments.get(1).map(String::as_str) == Some("search")
                && !invocation.arguments.contains(&"--exact-match".to_string())
        })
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
    assert_eq!(harness.http.urls().len(), requests_before);
    let exact = harness
        .commands()
        .into_iter()
        .rfind(|arguments| arguments.contains(&"--exact-match".to_string()))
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
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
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
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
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
        harness.toasts(cx).iter().any(|message| message
            == "Newtonsoft.Json was updated to 13.0.3 in Api. Newtonsoft.Json was updated to 13.0.3 in Lib."),
        "the toast names the package and each project: {:?}",
        harness.toasts(cx)
    );
    // After a success the files are read again, and no `dotnet package list` is started.
    assert!(
        harness
            .commands()
            .iter()
            .all(|arguments| arguments[..2] != ["package", "list"])
    );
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
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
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
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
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
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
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

// ----- fixes of the live review ------------------------------------------------------------

/// SYNTHETIC: one project with a plain version, a pin and an old plain version.
fn pinned_tree() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"App/App.csproj\" /></Solution>",
        "App": { "App.csproj": csproj(
            "<PackageReference Include=\"Newtonsoft.Json\" Version=\"12.0.1\" /><PackageReference Include=\"Serilog\" Version=\"[3.0.0]\" /><PackageReference Include=\"Dapper\" Version=\"2.1.35\" />") },
    })
}

fn route_pinned_world(http: &FakeNuGet) {
    route_versions(http, "Newtonsoft.Json", &["12.0.1", "13.0.4"]);
    route_versions(http, "Serilog", &["3.0.0", "4.4.0"]);
    route_versions(http, "Dapper", &["2.1.35", "2.1.100"]);
}

#[gpui::test]
async fn a_pinned_package_is_marked_unticked_and_left_out_of_upgrade_all(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, pinned_tree(), quiet_responder()).await;
    route_pinned_world(&harness.http);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);

    assert_eq!(row_ids(&page, cx), ["Dapper", "Newtonsoft.Json", "Serilog"]);
    let serilog = row(&page, "Serilog", cx);
    assert_eq!(serilog.pinned.as_deref(), Some("[3.0.0]"));
    assert_eq!(serilog.subtitle, "3.0.0 \u{2192} 4.4.0", "no brackets");
    assert_eq!(row(&page, "Dapper", cx).pinned, None);
    assert_eq!(page.read_with(cx, |page, _| page.updates_count()), Some(3));
    assert_eq!(
        page.read_with(cx, |page, _| page.upgrade_all_label()),
        "Upgrade all (2)"
    );

    // A pinned row cannot be ticked, and Update selected never takes it.
    page.update(cx, |page, cx| {
        for id in ["dapper", "newtonsoft.json", "serilog"] {
            page.update_selection.insert(id.to_string());
        }
        page.rebuild(cx);
    });
    assert_eq!(
        page.read_with(cx, |page, _| page.update_selected_label()),
        "Update selected (2)"
    );
    page.update(cx, |page, cx| {
        page.update_selection.clear();
        cx.notify();
    });

    page.update_in(cx, |page, window, cx| page.upgrade_all(window, cx));
    cx.run_until_parked();
    let (_, detail) = cx.pending_prompt().expect("the confirmation");
    assert!(detail.contains("2 packages will move"), "{detail}");
    assert!(
        detail.contains("1 pinned package is skipped: Serilog [3.0.0]"),
        "{detail}"
    );
    cx.simulate_prompt_answer("Upgrade");
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [[
            "package",
            "update",
            "Dapper@2.1.100",
            "Newtonsoft.Json@13.0.4",
            "--project",
            "/root/App/App.csproj"
        ]]
    );
}

#[gpui::test]
async fn replacing_a_pin_from_the_details_asks_first(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, pinned_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_pinned_world(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["3.0.0", "4.4.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    select(&page, "Serilog", cx);

    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    let (message, _) = cx.pending_prompt().expect("the pin question");
    assert_eq!(
        message,
        "Serilog is pinned to [3.0.0]. Replace the pin with 4.4.0?"
    );
    assert!(harness.changes().is_empty());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(harness.changes().is_empty());

    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Replace");
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [[
            "package",
            "update",
            "Serilog@4.4.0",
            "--project",
            "/root/App/App.csproj"
        ]]
    );
}

#[gpui::test]
async fn pins_and_build_metadata_are_shown_without_brackets_and_metadata(cx: &mut TestAppContext) {
    // The owner's real pin, and the version shape of the live review ("8.4.0+build.694").
    let tree = json!({
        "Sample.slnx": "<Solution><Project Path=\"A/A.csproj\" /></Solution>",
        "A": { "A.csproj": csproj(
            "<PackageReference Include=\"FluentAssertions\" Version=\"[7.2.2]\" /><PackageReference Include=\"Some.Pkg\" Version=\"8.4.0+build.694\" /><PackageReference Include=\"Ranged.Pkg\" Version=\"[1.0,2.0)\" />") },
    });
    let (harness, cx) = setup(cx, tree, quiet_responder()).await;
    let page = harness.open(None, cx);

    let fluent = row(&page, "FluentAssertions", cx);
    assert_eq!(fluent.subtitle, "7.2.2");
    assert_eq!(fluent.pinned.as_deref(), Some("[7.2.2]"));
    assert_eq!(fluent.version_hint.as_deref(), Some("[7.2.2]"));
    let metadata = row(&page, "Some.Pkg", cx);
    assert_eq!(metadata.subtitle, "8.4.0");
    assert_eq!(metadata.pinned, None);
    assert_eq!(metadata.version_hint.as_deref(), Some("8.4.0+build.694"));
    let ranged = row(&page, "Ranged.Pkg", cx);
    assert_eq!(ranged.subtitle, "[1.0,2.0)");
    assert_eq!(ranged.pinned.as_deref(), Some("[1.0,2.0)"));
}

#[gpui::test]
async fn every_dotnet_the_page_starts_keeps_msbuild_from_leaving_processes_behind(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, private_feed_tree(), private_feed_responder()).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.restore_packages(window, cx));
    cx.run_until_parked();

    // The searches on the private source, the update and the restore.
    let launched = harness.launched();
    assert!(launched.len() > 5);
    for (invocation, _) in launched {
        for (name, value) in [
            ("MSBUILDDISABLENODEREUSE", "1"),
            ("DOTNET_CLI_USE_MSBUILD_SERVER", "0"),
        ] {
            assert_eq!(
                invocation.environment.get(name).map(String::as_str),
                Some(value),
                "{name} for {:?}",
                invocation.arguments
            );
        }
    }
}

fn change_failing_with(output: &str, verb: &'static str) -> Responder {
    let inner = quiet_responder();
    let lines = output.to_string();
    Box::new(move |invocation| {
        if invocation.arguments.first().map(String::as_str) == Some("package")
            && invocation.arguments.get(1).map(String::as_str) == Some(verb)
        {
            Reply {
                exit_code: Some(0),
                ..Reply::lines(&lines)
            }
        } else {
            inner(invocation)
        }
    })
}

#[gpui::test]
async fn an_install_whose_restore_failed_is_not_reported_as_finished(cx: &mut TestAppContext) {
    // Real: `dotnet package add` printed this with exit code 0 and had written the reference.
    let (harness, cx) = setup(
        cx,
        plain_tree(),
        change_failing_with(ADD_RESTORE_FAILED, "add"),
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
    select(&page, "Serilog", cx);
    toggle(&page, "/root/Lib/Lib.csproj", cx);
    page.update_in(cx, |page, window, cx| page.install(window, cx));
    cx.run_until_parked();

    let toasts = harness.toasts(cx);
    let failure = toasts
        .iter()
        .find(|message| message.contains("restore failed"))
        .unwrap_or_else(|| panic!("{toasts:?}"));
    assert!(
        failure.starts_with(
            "Serilog 4.4.0 was added to Lib, but restore failed: NU1605: Warning As Error"
        ),
        "{failure}"
    );
    assert!(!toasts.iter().any(|message| message.contains("finished")));
    let shown = cx.read(|cx| {
        cx.try_global::<ShownToasts>()
            .and_then(|toasts| {
                toasts
                    .0
                    .iter()
                    .find(|toast| toast.message.contains("restore failed"))
                    .map(|toast| toast.button.as_ref().map(|(label, _)| *label))
            })
            .flatten()
    });
    assert_eq!(shown, Some("Show output"));
    assert!(harness.output(cx).contains("error: NU1605"));
}

#[gpui::test]
async fn update_and_remove_judge_their_output_the_same_way(cx: &mut TestAppContext) {
    let errors = "error: NU1101: Unable to find package Nope in /root/Lib/Lib.csproj\nlog  : Failed to restore /root/Lib/Lib.csproj (in 5 ms).";
    let (harness, cx) = setup(cx, plain_tree(), change_failing_with(errors, "update")).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    let toasts = harness.toasts(cx);
    let failure = toasts
        .iter()
        .find(|message| message.contains("restore failed"))
        .unwrap_or_else(|| panic!("{toasts:?}"));
    assert_eq!(
        failure,
        "Newtonsoft.Json was updated to 13.0.3 in Api, but restore failed: NU1101: Unable to find package Nope in Lib"
    );
    assert!(
        !failure.contains("/root"),
        "project names, not paths: {failure}"
    );

    let (harness, cx) = setup(cx, plain_tree(), change_failing_with(errors, "remove")).await;
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Installed, cx);
    select(&page, "Serilog", cx);
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message.starts_with("Serilog was removed from Api, but restore failed:"))
    );
}

#[gpui::test]
async fn a_finished_change_names_the_package_and_the_project(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    page.update_in(cx, |page, window, cx| page.remove(window, cx));
    cx.run_until_parked();
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message == "Serilog was removed from Api.")
    );
}

#[gpui::test]
async fn a_package_change_does_not_restore_through_the_build_actions_or_wipe_build_output(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    select_newtonsoft(&harness, &page, cx);
    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();

    assert!(
        harness
            .commands()
            .iter()
            .all(|arguments| arguments.first().map(String::as_str) != Some("restore")),
        "`dotnet package update` already restores: {:?}",
        harness.commands()
    );
    let output = harness.output(cx);
    assert!(
        output.contains("NuGet: Update Newtonsoft.Json to 13.0.3"),
        "{output}"
    );
    assert!(output.contains("$ dotnet package update"), "{output}");
    assert!(
        harness
            .toasts(cx)
            .iter()
            .all(|message| !message.contains("language server")),
        "{:?}",
        harness.toasts(cx)
    );

    // The page's own Restore button is the one that runs `dotnet restore`.
    page.update_in(cx, |page, window, cx| page.restore_packages(window, cx));
    cx.run_until_parked();
    assert!(
        harness
            .commands()
            .iter()
            .any(|arguments| arguments == &["restore", "/root/Sample.slnx"])
    );
}

#[gpui::test]
async fn counts_read_in_the_singular_and_the_buttons_carry_their_numbers(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_tree(), quiet_responder()).await;
    route_central_world(&harness.http);
    let page = harness.open(None, cx);
    set_tab(&page, Tab::Updates, cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.upgrade_all_label()),
        "Upgrade all (6)"
    );
    assert_eq!(
        page.read_with(cx, |page, _| page.update_selected_label()),
        "Update selected (0)"
    );
    page.update(cx, |page, cx| {
        page.update_selection.insert("dapper".to_string());
        cx.notify();
    });
    page.update_in(cx, |page, window, cx| page.update_selected(window, cx));
    cx.run_until_parked();
    let output = harness.output(cx);
    assert!(output.contains("NuGet: Update 1 package"), "{output}");
    assert!(!output.contains("1 packages"), "{output}");
}

/// SYNTHETIC: two projects share a central version, a third has none of it.
fn central_three_projects() -> serde_json::Value {
    json!({
        "Sample.slnx": "<Solution><Project Path=\"A/A.csproj\" /><Project Path=\"B/B.csproj\" /><Project Path=\"C/C.csproj\" /></Solution>",
        "Directory.Packages.props": props_with(&[("Shared.Pkg", "2.0.0"), ("Unused.Pkg", "1.0.0")]),
        "A": { "A.csproj": csproj("<PackageReference Include=\"Shared.Pkg\" />") },
        "B": { "B.csproj": csproj("<PackageReference Include=\"Shared.Pkg\" />") },
        "C": { "C.csproj": csproj("") },
    })
}

#[gpui::test]
async fn under_central_versions_one_update_changes_all_projects_and_says_so(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_three_projects(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Shared.Pkg",
        &["2.0.0", "2.5.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    select(&page, "Shared.Pkg", cx);

    // The central version is the default, so nothing changes until another is chosen.
    let chosen = page.read_with(cx, |page, _| {
        page.details.as_ref().and_then(|d| d.chosen.clone())
    });
    assert_eq!(chosen.as_deref(), Some("2.0.0"));
    assert!(
        page.read_with(cx, |page, _| page.central_change())
            .is_none()
    );
    assert!(
        page.read_with(cx, |page, _| page.plan_update().expect("plan"))
            .is_empty()
    );

    page.update(cx, |page, cx| page.choose_version("2.5.0".to_string(), cx));
    let (info, _) = page
        .read_with(cx, |page, _| page.central_change())
        .expect("the choice changes the central version");
    assert_eq!(info.file, "Directory.Packages.props");
    assert_eq!(info.projects, 2);
    let steps = page.read_with(cx, |page, _| page.plan_update().expect("plan"));
    assert_eq!(steps.len(), 1, "one update for the whole solution");
    assert_eq!(
        steps[0].arguments,
        [
            "package",
            "update",
            "Shared.Pkg@2.5.0",
            "--project",
            "/root/A/A.csproj"
        ]
    );

    page.update_in(cx, |page, window, cx| page.update_package(window, cx));
    cx.run_until_parked();
    assert_eq!(harness.changes().len(), 1);
    assert!(
        harness.toasts(cx).iter().any(|message| message.contains(
            "The central version of Shared.Pkg changed from 2.0.0 to 2.5.0 for 2 projects."
        )),
        "{:?}",
        harness.toasts(cx)
    );
}

#[gpui::test]
async fn installing_into_another_project_only_adds_the_reference_unless_the_version_changes(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, central_three_projects(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Shared.Pkg",
        &["2.0.0", "2.5.0"],
        REGISTRATION_VULNERABLE,
    );
    let page = harness.open(None, cx);
    select(&page, "Shared.Pkg", cx);
    toggle(&page, "/root/C/C.csproj", cx);

    page.update_in(cx, |page, window, cx| page.install(window, cx));
    cx.run_until_parked();
    assert_eq!(
        harness.changes(),
        [[
            "package",
            "add",
            "Shared.Pkg",
            "--project",
            "/root/C/C.csproj",
            "--version",
            "2.0.0"
        ]],
        "the central version, so the other projects are left alone"
    );
    assert!(
        harness
            .toasts(cx)
            .iter()
            .all(|message| !message.contains("central version")),
        "{:?}",
        harness.toasts(cx)
    );
    assert_eq!(
        page.read_with(cx, |page, _| page
            .central_info("Shared.Pkg")
            .map(|info| info.projects)),
        Some(2)
    );

    page.update(cx, |page, cx| page.choose_version("2.5.0".to_string(), cx));
    toggle(&page, "/root/C/C.csproj", cx);
    page.update(cx, |page, cx| {
        page.toggle_checked("/root/C/C.csproj".into(), cx)
    });
    page.update_in(cx, |page, window, cx| page.install(window, cx));
    cx.run_until_parked();
    assert!(
        harness
            .toasts(cx)
            .iter()
            .any(|message| message.contains("changed from 2.0.0 to 2.5.0 for 2 projects")),
        "{:?}",
        harness.toasts(cx)
    );
}

#[gpui::test]
async fn the_solution_list_says_how_many_central_versions_nothing_uses(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, central_three_projects(), quiet_responder()).await;
    let page = harness.open(None, cx);
    assert_eq!(
        page.read_with(cx, |page, _| page.list_footer()).as_deref(),
        Some("1 central version is not used by any project in this solution")
    );
    page.update(cx, |page, cx| {
        page.set_scope(Scope::Project("/root/A/A.csproj".into()), cx)
    });
    assert_eq!(page.read_with(cx, |page, _| page.list_footer()), None);
    set_tab(&page, Tab::Updates, cx);
    page.update(cx, |page, cx| page.set_scope(Scope::Solution, cx));
    assert_eq!(page.read_with(cx, |page, _| page.list_footer()), None);
}

#[gpui::test]
async fn the_readme_is_shown_without_images_and_badges(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    route_package(
        &harness.http,
        "Serilog",
        &["4.0.0", "4.4.0"],
        REGISTRATION_VULNERABLE,
    );
    harness
        .http
        .route("v3-flatcontainer/serilog/4.4.0/readme", README_SERILOG);
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);

    let source = page.read_with(cx, |page, cx| {
        match &page.details.as_ref().expect("details").readme {
            Readme::Ready(markdown) => markdown.read(cx).source().to_string(),
            _ => panic!("the readme is not ready"),
        }
    });
    assert_eq!(source.lines().next(), Some("# Serilog"));
    assert!(!source.contains("!["));
    assert!(source.contains("Serilog is a diagnostic logging library"));
}

#[gpui::test]
async fn installed_rows_get_the_nuget_org_icon_of_ids_nuget_org_knows(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    let page = harness.open(None, cx);

    let icon = page
        .read_with(cx, |page, _| page.icon_of("Serilog"))
        .expect("an icon url");
    assert!(icon.ends_with("/serilog/4.4.0/icon"), "{icon}");
    assert!(icon.starts_with("https://api.nuget.org/"), "{icon}");
    assert_eq!(
        page.read_with(cx, |page, _| page.icon_of("xunit")),
        None,
        "nuget.org answered 404: the generic icon"
    );
}

#[gpui::test]
async fn a_private_feed_solution_sends_its_ids_to_nuget_org_like_a_restore_does(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, private_feed_tree(), private_feed_responder()).await;
    let page = harness.open(None, cx);
    cx.run_until_parked();

    let flat = flat_requests(&harness.http).join("\n");
    for id in [
        "serilog",
        "newtonsoft.json",
        "xunit",
        "microsoft.azure.servicebus",
    ] {
        assert!(flat.contains(id), "{id} was not asked for: {flat}");
    }
    assert_eq!(page.read_with(cx, |page, _| page.icon_of("Serilog")), None);
    // The ids nuget.org answered 404 for went to the private source, one search each.
    let searches = harness
        .commands()
        .into_iter()
        .filter(|arguments| arguments.contains(&"--exact-match".to_string()))
        .count();
    assert_eq!(searches, 5);
}

#[test]
fn the_action_reads_manage_nuget_packages_in_the_palette() {
    use gpui::Action as _;
    assert_eq!(
        ManageNugetPackages::name_for_type(),
        "dotnet::ManageNugetPackages"
    );
}

// ----- failures, stale restores and what the page keeps ----------------------------------

#[test]
fn a_failure_is_one_short_line_with_the_host_and_the_innermost_cause() {
    // The text the live page showed with nuget.org unreachable.
    let live = "could not reach https://api.nuget.org/v3/index.json: error sending request for url (https://api.nuget.org/v3/index.json): client error (Connect): tcp connect error: Connection refused (os error 61)";
    assert_eq!(
        short_failure(live),
        "could not reach nuget.org (connection refused)"
    );
    assert_eq!(
        Notice::StageFailed(Stage::Updates, live.to_string()).text(),
        "Checking for updates failed: could not reach nuget.org (connection refused)."
    );
    assert_eq!(
        Notice::StageFailed(Stage::Updates, live.to_string())
            .full_text()
            .as_deref(),
        Some(format!("Checking for updates failed: {live}").as_str())
    );

    // SYNTHETIC: other hosts keep their host, a failure without a chain keeps its words.
    assert_eq!(
        short_failure("could not reach https://feed.example.com:8443/v3/index.json: timed out"),
        "could not reach feed.example.com (timed out)"
    );
    assert_eq!(
        short_failure(
            "https://api.nuget.org/v3/vulnerabilities/index.json answered 503 Service Unavailable"
        ),
        "nuget.org answered 503 Service Unavailable"
    );
}

#[gpui::test]
async fn offline_the_banner_is_short_and_its_tooltip_has_the_whole_text(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    harness.http.go_offline("api.nuget.org");
    let page = harness.open(None, cx);

    assert_eq!(
        notice_texts(&page, cx),
        [
            "Checking for updates failed: could not reach nuget.org (connection refused).",
            "Checking for vulnerabilities failed: could not reach nuget.org (connection refused).",
            "Checking for deprecated packages failed: could not reach nuget.org (connection refused).",
        ]
    );
    let full = page.read_with(cx, |page, _| page.notices()[2].full_text());
    assert_eq!(
        full.as_deref(),
        Some(
            "Checking for deprecated packages failed: could not reach https://api.nuget.org/v3/index.json: connection refused"
        )
    );
}

#[gpui::test]
async fn retrying_the_deprecation_check_asks_for_the_updates_it_needs_first(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_package(
        &harness.http,
        "Microsoft.Azure.ServiceBus",
        &["0.0.2-preview"],
        REGISTRATION_DEPRECATED,
    );
    harness.http.go_offline("api.nuget.org");
    let page = harness.open(None, cx);
    assert_eq!(
        stage_state(&page, Stage::Deprecations, cx),
        CheckState::Failed(
            "could not reach https://api.nuget.org/v3/index.json: connection refused".to_string()
        )
    );

    harness.http.come_online();
    page.update(cx, |page, cx| page.start_status(&[Stage::Deprecations], cx));
    cx.run_until_parked();

    assert_eq!(
        stage_state(&page, Stage::Deprecations, cx),
        CheckState::Done
    );
    assert_eq!(stage_state(&page, Stage::Updates, cx), CheckState::Done);
    assert!(row(&page, "Microsoft.Azure.ServiceBus", cx).deprecated);
    assert_eq!(
        stage_state(&page, Stage::Vulnerabilities, cx),
        CheckState::Failed(
            "could not reach https://api.nuget.org/v3/index.json: connection refused".to_string()
        ),
        "only the stages asked for run again"
    );
}

#[gpui::test]
async fn deprecation_lookups_that_all_fail_are_a_banner_with_retry(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_package(
        &harness.http,
        "Microsoft.Azure.ServiceBus",
        &["0.0.2-preview"],
        REGISTRATION_DEPRECATED,
    );
    harness.http.go_offline("registration5-gz-semver2/");
    let page = harness.open(None, cx);

    assert_eq!(
        notice_texts(&page, cx),
        [
            "Checking for deprecated packages failed: could not reach nuget.org (connection refused)."
        ]
    );
    assert!(
        page.read_with(cx, |page, _| page
            .notes()
            .iter()
            .all(|note| !matches!(note, Note::LookupsFailed(_)))),
        "a stage that failed whole is a banner, not a count"
    );

    harness.http.come_online();
    page.update(cx, |page, cx| page.start_status(&[Stage::Deprecations], cx));
    cx.run_until_parked();
    assert!(notice_texts(&page, cx).is_empty());
    assert!(row(&page, "Microsoft.Azure.ServiceBus", cx).deprecated);
}

#[gpui::test]
async fn deprecation_lookups_that_fail_one_by_one_are_a_muted_note_with_the_ids(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_package(
        &harness.http,
        "Microsoft.Azure.ServiceBus",
        &["0.0.2-preview"],
        REGISTRATION_DEPRECATED,
    );
    route_versions(&harness.http, "xunit", &["2.9.3"]);
    harness.http.go_offline("registration5-gz-semver2/xunit/");
    let page = harness.open(None, cx);

    assert!(notice_texts(&page, cx).is_empty());
    assert!(row(&page, "Microsoft.Azure.ServiceBus", cx).deprecated);
    let notes = page.read_with(cx, |page, _| page.notes());
    assert!(
        notes.contains(&Note::LookupsFailed(vec!["xunit".to_string()])),
        "{notes:?}"
    );
    assert_eq!(
        Note::LookupsFailed(vec!["xunit".to_string()]).text(),
        "1 package could not be checked"
    );

    harness.http.come_online();
    route_package(
        &harness.http,
        "xunit",
        &["2.9.3"],
        &page_of(&[("2.9.3", "xunit")]),
    );
    page.update(cx, |page, cx| page.start_status(&[Stage::Deprecations], cx));
    cx.run_until_parked();
    assert!(
        page.read_with(cx, |page, _| page
            .notes()
            .iter()
            .all(|note| !matches!(note, Note::LookupsFailed(_)))),
        "the lookup that works now is not counted any more"
    );
}

fn transitive_rows(page: &Entity<NuGetPage>, cx: &VisualTestContext) -> Vec<String> {
    rows(page, cx)
        .into_iter()
        .filter(|row| row.transitive)
        .map(|row| row.id)
        .collect()
}

/// SYNTHETIC: advisories for Serilog and for Serilog.Sinks.File, so both are vulnerable
/// wherever the page puts them.
fn route_serilog_family_advisories(http: &FakeNuGet) {
    http.reroute(
        "vulnerability.base.json",
        r#"{"serilog":[{"url":"https://github.com/advisories/GHSA-synthetic","severity":3,"versions":"(, 2.10.1)"}],"serilog.sinks.file":[{"url":"https://github.com/advisories/GHSA-synthetic-2","severity":2,"versions":"(, 9.0.0)"}]}"#,
    );
}

#[gpui::test]
async fn a_reference_removed_by_hand_takes_the_transitive_packages_of_its_restore_with_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);

    write_file(&harness, "/root/Lib/Lib.csproj", &csproj("")).await;
    advance(cx, 400);

    assert_eq!(
        transitive_rows(&page, cx),
        Vec::<String>::new(),
        "obj/project.assets.json still has the package the project no longer asks for"
    );
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(2)],
        "Api has no assets file and Lib's is out of date"
    );
}

#[gpui::test]
async fn a_project_file_saved_again_with_the_same_references_keeps_its_transitive_data(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);

    write_file(
        &harness,
        "/root/Lib/Lib.csproj",
        &format!(
            "{}<!-- edited -->",
            csproj("<PackageReference Include=\"Serilog.Sinks.File\" Version=\"5.0.0\" />")
        ),
    )
    .await;
    advance(cx, 400);

    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);
    assert!(
        page.read_with(cx, |page, _| page.notes())
            .iter()
            .all(|note| *note != Note::TransitiveUnchecked(2))
    );
}

#[gpui::test]
async fn a_changed_version_makes_the_transitive_data_stale_until_a_restore_records_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);

    write_file(
        &harness,
        "/root/Lib/Lib.csproj",
        &csproj("<PackageReference Include=\"Serilog.Sinks.File\" Version=\"5.0.1\" />"),
    )
    .await;
    advance(cx, 400);

    assert_eq!(transitive_rows(&page, cx), Vec::<String>::new());
    assert!(
        page.read_with(cx, |page, _| page.notes())
            .contains(&Note::TransitiveUnchecked(2))
    );

    // SYNTHETIC: the assets file a restore of 5.0.1 would write.
    write_file(
        &harness,
        "/root/Lib/obj/project.assets.json",
        &PROJECT_ASSETS.replace("[5.0.0, )", "[5.0.1, )"),
    )
    .await;
    advance(cx, 400);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);
}

#[gpui::test]
async fn a_central_version_changed_in_the_props_file_is_stale_until_a_restore_records_it(
    cx: &mut TestAppContext,
) {
    let props = |version: &str| {
        format!(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageVersion Include=\"Serilog.Sinks.File\" Version=\"{version}\" /></ItemGroup></Project>"
        )
    };
    let tree = json!({
        "Sample.slnx": "<Solution><Project Path=\"Lib/Lib.csproj\" /></Solution>",
        "Directory.Packages.props": props("5.0.0"),
        "Lib": {
            "Lib.csproj": csproj("<PackageReference Include=\"Serilog.Sinks.File\" />"),
            "obj": { "project.assets.json": PROJECT_ASSETS },
        },
    });
    let (harness, cx) = setup(cx, tree, quiet_responder()).await;
    route_serilog_advisory(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);
    assert!(page.read_with(cx, |page, _| page.notes().is_empty()));

    // Saving the props file again with the same content changes nothing.
    write_file(&harness, "/root/Directory.Packages.props", &props("5.0.0")).await;
    advance(cx, 400);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);
    assert!(page.read_with(cx, |page, _| page.notes().is_empty()));

    write_file(&harness, "/root/Directory.Packages.props", &props("5.0.1")).await;
    advance(cx, 400);
    assert_eq!(transitive_rows(&page, cx), Vec::<String>::new());
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(1)]
    );

    // SYNTHETIC: the assets file a restore of 5.0.1 would write.
    write_file(
        &harness,
        "/root/Lib/obj/project.assets.json",
        &PROJECT_ASSETS.replace("[5.0.0, )", "[5.0.1, )"),
    )
    .await;
    advance(cx, 400);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);
    assert!(page.read_with(cx, |page, _| page.notes().is_empty()));
}

#[gpui::test]
async fn an_unreadable_project_file_contributes_nothing_to_the_transitive_group(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, transitive_tree(), quiet_responder()).await;
    route_serilog_family_advisories(&harness.http);
    let page = harness.open(None, cx);
    assert_eq!(transitive_rows(&page, cx), ["Serilog"]);

    write_file(
        &harness,
        "/root/Lib/Lib.csproj",
        "<Project><ItemGroup></Project>",
    )
    .await;
    advance(cx, 400);

    assert_eq!(
        transitive_rows(&page, cx),
        Vec::<String>::new(),
        "Serilog.Sinks.File is not transitive because its project cannot be read"
    );
    assert_eq!(
        page.read_with(cx, |page, _| page.notes()),
        [Note::TransitiveUnchecked(1)],
        "only Api, which has no assets file, is counted"
    );
}

#[gpui::test]
async fn the_details_keep_only_the_chosen_versions_entry(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    nuget_org_routes(&harness.http);
    let lower = "serilog";
    harness.http.route(
        &format!("v3-flatcontainer/{lower}/index.json"),
        &json!({ "versions": ["1.0.0", "1.5.0", "2.0.0", "3.0.0"] }).to_string(),
    );
    harness.http.route(
        &format!("registration5-gz-semver2/{lower}/index.json"),
        &registration_index(
            lower,
            &[("old", "1.0.0", "1.5.0"), ("new", "2.0.0", "3.0.0")],
        ),
    );
    harness.http.route(
        &format!("registration5-gz-semver2/{lower}/page/old.json"),
        &page_of(&[("1.0.0", "first"), ("1.5.0", "second")]),
    );
    harness.http.route(
        &format!("registration5-gz-semver2/{lower}/page/new.json"),
        &page_of(&[("2.0.0", "third"), ("3.0.0", "fourth")]),
    );
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    let entries = |page: &Entity<NuGetPage>, cx: &VisualTestContext| {
        page.read_with(cx, |page, _| {
            page.details.as_ref().map(|details| details.entries.len())
        })
    };

    assert_eq!(chosen_description(&page, cx).as_deref(), Some("fourth"));
    assert_eq!(entries(&page, cx), Some(1), "the newest page held two");

    page.update(cx, |page, cx| page.choose_version("1.5.0".to_string(), cx));
    cx.run_until_parked();
    assert_eq!(chosen_description(&page, cx).as_deref(), Some("second"));
    assert_eq!(entries(&page, cx), Some(1));

    page.update(cx, |page, cx| page.choose_version("3.0.0".to_string(), cx));
    cx.run_until_parked();
    assert_eq!(
        chosen_description(&page, cx).as_deref(),
        Some("fourth"),
        "a version whose entry was dropped is read again"
    );
    assert_eq!(entries(&page, cx), Some(1));
}

#[gpui::test]
async fn the_advisories_kept_are_those_of_the_installed_and_restored_ids(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);

    // The real pages list many more packages than the five of this solution.
    let kept = page.read_with(cx, |page, _| page.advisory_package_count());
    assert!(
        (1..=5).contains(&kept),
        "{kept} packages have advisories kept"
    );
    assert_eq!(
        row(&page, "Newtonsoft.Json", cx).severity.as_deref(),
        Some("High")
    );
}

#[gpui::test]
async fn closing_the_tab_drops_the_page_and_everything_it_holds(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    route_versions(&harness.http, "Serilog", &["4.0.0", "4.4.0"]);
    let release = harness.http.gate("v3-flatcontainer/xunit/");
    let page = harness.open(None, cx);
    select(&page, "Serilog", cx);
    let weak = page.downgrade();
    drop(page);

    harness.workspace.update_in(cx, |workspace, window, cx| {
        let item_ids: Vec<_> = workspace
            .active_pane()
            .read(cx)
            .items()
            .map(|item| item.item_id())
            .collect();
        for item_id in item_ids {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.close_item_by_id(item_id, workspace::SaveIntent::Skip, window, cx)
                    .detach();
            });
        }
    });
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();

    assert!(
        weak.upgrade().is_none(),
        "something still holds the NuGet page after its tab was closed"
    );
}

#[gpui::test]
async fn the_icon_cache_keeps_a_bounded_number_of_decoded_icons(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, plain_tree(), quiet_responder()).await;
    let page = harness.open(None, cx);
    let cache = page.read_with(cx, |page, _| page.icon_cache().clone());

    for number in 0..ICON_CACHE_LIMIT + 30 {
        let resource = gpui::Resource::Uri(gpui::SharedUri::from(format!(
            "https://api.nuget.org/v3-flatcontainer/package-{number}/1.0.0/icon"
        )));
        cx.update(|window, cx| {
            cache.update(cx, |cache, cx| {
                cache.entry(&resource, window, cx);
            });
        });
        cx.run_until_parked();
    }

    assert_eq!(
        cache.read_with(cx, |cache, _| cache.len()),
        ICON_CACHE_LIMIT
    );
}
