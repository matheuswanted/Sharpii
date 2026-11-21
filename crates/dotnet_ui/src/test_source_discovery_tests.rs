//! Source discovery of the Tests panel against a fake `roslyn` that replays what the real server
//! answered (design R4, fixtures in `crates/dotnet/fixtures/r4`, source `zed-dotnet-plan/design/fixtures/R4`).
//! The projects are SYNTHETIC (`zed-dotnet-plan/fixtures/Frameworks`, `fixtures/TestsDemo` and
//! `design/proof/R4/work/PackageAttr`); the answers in the recordings are REAL.

use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use dotnet::{TestNode, TestOrigin, TreeSource};
use futures::channel::mpsc::UnboundedReceiver;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::FakeLanguageServer;
use pretty_assertions::assert_eq;
use serde_json::Value;

use super::*;

const FRAMEWORKS_EXCHANGE: &str = include_str!("../../dotnet/fixtures/r4/frameworks.exchange.json");
const TESTSDEMO_EXCHANGE: &str = include_str!("../../dotnet/fixtures/r4/testsdemo.exchange.json");
const PACKAGEATTR_EXCHANGE: &str =
    include_str!("../../dotnet/fixtures/r4/packageattr.exchange.json");
const UNRESTORED_DEFINITION: &str =
    include_str!("../../dotnet/fixtures/r4/unrestored.definition.json");
const FRAMEWORKS_EXPECTED_SOURCE: &str =
    include_str!("../../dotnet/fixtures/r4/frameworks.expected-source-tests.json");
const XUNIT_LIST: &str =
    include_str!("../../dotnet/fixtures/r4/frameworks.list-tests.Xunit.stdout.txt");
const NUNIT_LIST: &str =
    include_str!("../../dotnet/fixtures/r4/frameworks.list-tests.NUnit.stdout.txt");
const PACKAGEATTR_LIST: &str =
    include_str!("../../dotnet/fixtures/r4/packageattr.list-tests.Xunit.stdout.txt");

const XUNIT_PROJECT: &str = "Xunit.Shapes/Xunit.Shapes.csproj";
const NUNIT_PROJECT: &str = "NUnit.Shapes/NUnit.Shapes.csproj";
const MSTEST_PROJECT: &str = "MSTest.Shapes/MSTest.Shapes.csproj";
const DEMO_CSPROJ: &str = "Demo.Tests/Demo.Tests.csproj";
const PACKAGE_PROJECT: &str = "Xunit.PackageMixed/Xunit.PackageMixed.csproj";

fn frameworks_files() -> Vec<(&'static str, &'static str)> {
    macro_rules! file {
        ($path:literal) => {
            (
                $path,
                include_str!(concat!(
                    "../../dotnet/fixtures/r4/frameworks.sources/",
                    $path
                )),
            )
        };
    }
    vec![
        file!("Frameworks.slnx"),
        file!("Xunit.Shapes/Xunit.Shapes.csproj"),
        file!("Xunit.Shapes/Attributes.cs"),
        file!("Xunit.Shapes/Derived.cs"),
        file!("Xunit.Shapes/FileScoped.cs"),
        file!("Xunit.Shapes/GlobalNamespace.cs"),
        file!("Xunit.Shapes/Plain.cs"),
        file!("Xunit.Shapes/Split.cs"),
        file!("NUnit.Shapes/NUnit.Shapes.csproj"),
        file!("NUnit.Shapes/NUnitTests.cs"),
        file!("MSTest.Shapes/MSTest.Shapes.csproj"),
        file!("MSTest.Shapes/MSTestTests.cs"),
    ]
}

fn testsdemo_files() -> Vec<(&'static str, &'static str)> {
    macro_rules! file {
        ($path:literal) => {
            (
                $path,
                include_str!(concat!(
                    "../../dotnet/fixtures/r4/testsdemo.sources/",
                    $path
                )),
            )
        };
    }
    vec![
        file!("TestsDemo.slnx"),
        file!("Demo.Tests/Demo.Tests.csproj"),
        file!("Demo.Tests/SampleTests.cs"),
    ]
}

fn packageattr_files() -> Vec<(&'static str, &'static str)> {
    macro_rules! file {
        ($path:literal) => {
            (
                $path,
                include_str!(concat!(
                    "../../dotnet/fixtures/r4/packageattr.sources/",
                    $path
                )),
            )
        };
    }
    vec![
        file!("PackageAttr.slnx"),
        file!("Xunit.PackageMixed/Xunit.PackageMixed.csproj"),
        file!("Xunit.PackageMixed/Tests.cs"),
    ]
}

/// The nested JSON tree `insert_tree` wants for `(path, text)` pairs.
fn tree_of(files: &[(&str, &str)]) -> Value {
    let mut root = serde_json::Map::new();
    for (path, text) in files {
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        let mut level = &mut root;
        for part in parts {
            level = level
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(serde_json::Map::new()))
                .as_object_mut()
                .expect("a directory");
        }
        level.insert(name.to_string(), Value::String(text.to_string()));
    }
    Value::Object(root)
}

/// What the fake `roslyn` answers: the recorded exchange, `ROOT` rewritten to `/root`.
struct Recorded {
    method: String,
    uri: String,
    position: Value,
    /// A `definition` is answered by project and attribute name, not by the exact position: the
    /// recorded usage and the one the panel picks are different places of the same attribute.
    definition_key: Option<(String, String)>,
    result: Value,
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct ReplayState {
    recorded: Vec<Recorded>,
    sources: HashMap<String, String>,
    /// What an unknown `definition` answers (`[]` when the project was never restored).
    unknown_definition: Mutex<Option<Value>>,
    requests: Mutex<Vec<(String, String)>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    failures: Mutex<HashMap<String, usize>>,
    gates: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    queued: Mutex<HashMap<(String, String), VecDeque<Value>>>,
    overrides: Mutex<HashMap<(String, String), Value>>,
}

#[derive(Clone)]
pub(super) struct Replay(Arc<ReplayState>);

impl Replay {
    fn new(exchange: &str, files: &[(&str, &str)]) -> Replay {
        let exchange: Vec<Value> =
            serde_json::from_str(&exchange.replace("ROOT", "/root")).expect("the exchange is JSON");
        let sources: HashMap<String, String> = files
            .iter()
            .map(|(path, text)| (format!("/root/{path}"), text.to_string()))
            .collect();
        let mut state = ReplayState {
            sources,
            ..ReplayState::default()
        };
        for entry in exchange {
            let uri = entry["params"]["textDocument"]["uri"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let position = entry["params"]["position"].clone();
            let method = entry["method"].as_str().unwrap_or_default().to_string();
            let definition_key = (method == "textDocument/definition")
                .then(|| {
                    state.attribute_key(
                        &uri,
                        position["line"].as_u64().unwrap_or_default(),
                        position["character"].as_u64().unwrap_or_default(),
                    )
                })
                .flatten();
            state.recorded.push(Recorded {
                method,
                uri,
                position,
                definition_key,
                result: entry["result"].clone(),
            });
        }
        Replay(Arc::new(state))
    }

    fn frameworks() -> Replay {
        Replay::new(FRAMEWORKS_EXCHANGE, &frameworks_files())
    }

    fn testsdemo() -> Replay {
        Replay::new(TESTSDEMO_EXCHANGE, &testsdemo_files())
    }

    fn requests_of(&self, method: &str) -> usize {
        self.0
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(requested, _)| requested == method)
            .count()
    }

    fn requests_for(&self, method: &str, uri_suffix: &str) -> usize {
        self.0
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(requested, uri)| requested == method && uri.ends_with(uri_suffix))
            .count()
    }

    fn total_requests(&self) -> usize {
        self.0.requests.lock().unwrap().len()
    }

    fn max_in_flight(&self) -> usize {
        self.0.max_in_flight.load(Ordering::SeqCst)
    }

    /// The next `times` requests of `method` fail with a JSON-RPC error.
    fn fail(&self, method: &str, times: usize) {
        self.0
            .failures
            .lock()
            .unwrap()
            .insert(method.to_string(), times);
    }

    /// The next request of `method` waits until the sender is used or dropped.
    fn hold(&self, method: &str) -> oneshot::Sender<()> {
        let (sender, receiver) = oneshot::channel();
        self.0
            .gates
            .lock()
            .unwrap()
            .insert(method.to_string(), receiver);
        sender
    }

    /// The answers the next requests for `uri` get, before the recorded one.
    fn queue_answers(&self, method: &str, uri_suffix: &str, answers: Vec<Value>) {
        self.0
            .queued
            .lock()
            .unwrap()
            .insert((method.to_string(), uri_suffix.to_string()), answers.into());
    }

    /// The answer for `uri` instead of the recorded one, from now on.
    fn override_answer(&self, method: &str, uri_suffix: &str, answer: Value) {
        self.0
            .overrides
            .lock()
            .unwrap()
            .insert((method.to_string(), uri_suffix.to_string()), answer);
    }

    fn recorded_symbols(&self, uri_suffix: &str) -> Value {
        self.0
            .recorded
            .iter()
            .find(|entry| {
                entry.method == "textDocument/documentSymbol" && entry.uri.ends_with(uri_suffix)
            })
            .map(|entry| entry.result.clone())
            .expect("a recorded documentSymbol answer")
    }

    fn install(&self, server: &mut FakeLanguageServer) {
        macro_rules! handle {
            ($request:ty, $method:expr) => {{
                let state = self.0.clone();
                server.set_request_handler::<$request, _, _>(move |params, _| {
                    let state = state.clone();
                    async move {
                        let value = state
                            .answer($method, serde_json::to_value(&params)?)
                            .await?;
                        Ok(serde_json::from_value(value)?)
                    }
                });
            }};
        }
        handle!(lsp::request::GotoDefinition, "textDocument/definition");
        handle!(
            lsp::request::GotoImplementation,
            "textDocument/implementation"
        );
        handle!(lsp::request::References, "textDocument/references");
        handle!(
            lsp::request::DocumentSymbolRequest,
            "textDocument/documentSymbol"
        );
    }
}

impl ReplayState {
    /// Project directory and attribute name (without `Attribute`) written at a position of a
    /// source file of the fake file system.
    fn attribute_key(&self, uri: &str, line: u64, character: u64) -> Option<(String, String)> {
        let path = uri.strip_prefix("file://")?;
        let project = path.strip_prefix("/root/")?.split('/').next()?.to_string();
        let text = self.sources.get(path)?;
        let line_text = text.lines().nth(line as usize)?;
        let name: String = line_text
            .chars()
            .skip(character as usize)
            .take_while(|character| character.is_alphanumeric() || *character == '_')
            .collect();
        let base = name
            .strip_suffix("Attribute")
            .filter(|base| !base.is_empty())
            .unwrap_or(&name)
            .to_string();
        Some((project, base))
    }

    async fn answer(&self, method: &'static str, params: Value) -> anyhow::Result<Value> {
        let uri = params["textDocument"]["uri"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let position = params["position"].clone();
        self.requests
            .lock()
            .unwrap()
            .push((method.to_string(), uri.clone()));
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(in_flight, Ordering::SeqCst);
        let _guard = InFlight(&self.in_flight);

        let failed = {
            let mut failures = self.failures.lock().unwrap();
            match failures.get_mut(method) {
                Some(remaining) if *remaining > 0 => {
                    *remaining -= 1;
                    true
                }
                _ => false,
            }
        };
        if failed {
            anyhow::bail!("simulated failure of {method}");
        }
        let gate = self.gates.lock().unwrap().remove(method);
        if let Some(gate) = gate {
            gate.await.ok();
        }
        let queued = {
            let mut queued = self.queued.lock().unwrap();
            queued
                .iter_mut()
                .find(|((queued_method, suffix), _)| {
                    queued_method == method && uri.ends_with(suffix)
                })
                .and_then(|(_, answers)| answers.pop_front())
        };
        if let Some(answer) = queued {
            return Ok(answer);
        }
        let overridden = self
            .overrides
            .lock()
            .unwrap()
            .iter()
            .find(|((overridden_method, suffix), _)| {
                overridden_method == method && uri.ends_with(suffix)
            })
            .map(|(_, answer)| answer.clone());
        if let Some(answer) = overridden {
            return Ok(answer);
        }

        let found = if method == "textDocument/definition" {
            let key = self.attribute_key(
                &uri,
                position["line"].as_u64().unwrap_or_default(),
                position["character"].as_u64().unwrap_or_default(),
            );
            self.recorded.iter().find(|entry| {
                entry.method == method && key.is_some() && entry.definition_key == key
            })
        } else {
            self.recorded.iter().find(|entry| {
                entry.method == method
                    && entry.uri == uri
                    && (method == "textDocument/documentSymbol" || entry.position == position)
            })
        };
        if let Some(entry) = found {
            return Ok(entry.result.clone());
        }
        if method == "textDocument/definition"
            && let Some(unknown) = self.unknown_definition.lock().unwrap().clone()
        {
            return Ok(unknown);
        }
        Ok(Value::Null)
    }
}

/// What a test registers for C#.
pub(super) enum CSharp {
    /// Nothing: the setup of every other test of the panel.
    None,
    /// The language, and no server that could start.
    LanguageOnly,
    /// The language and a fake `roslyn` that replays recordings.
    Server(Replay),
    /// The same, registered later by the test (`Harness::register_csharp`).
    ServerLater(Replay),
}

pub(super) struct CSharpHandle {
    later: Option<Replay>,
    replay: Option<Replay>,
    servers: Option<UnboundedReceiver<FakeLanguageServer>>,
}

fn csharp_language() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        },
        None,
    ))
}

fn add_server(
    project: &Entity<Project>,
    replay: &Replay,
    cx: &mut TestAppContext,
) -> UnboundedReceiver<FakeLanguageServer> {
    let registry = project.read_with(cx, |project, _| project.languages().clone());
    registry.add(csharp_language());
    let replay = replay.clone();
    registry.register_fake_lsp(
        "CSharp",
        FakeLspAdapter {
            name: "roslyn",
            initializer: Some(Box::new(move |server| replay.install(server))),
            ..FakeLspAdapter::default()
        },
    )
}

pub(super) fn register_csharp(
    project: &Entity<Project>,
    csharp: CSharp,
    cx: &mut TestAppContext,
) -> CSharpHandle {
    let mut handle = CSharpHandle {
        later: None,
        replay: None,
        servers: None,
    };
    match csharp {
        CSharp::None => {}
        CSharp::LanguageOnly => {
            let registry = project.read_with(cx, |project, _| project.languages().clone());
            registry.add(csharp_language());
        }
        CSharp::Server(replay) => {
            handle.servers = Some(add_server(project, &replay, cx));
            handle.replay = Some(replay);
        }
        CSharp::ServerLater(replay) => {
            handle.replay = Some(replay.clone());
            handle.later = Some(replay);
        }
    }
    handle
}

impl Harness {
    fn register_csharp(&mut self, cx: &mut VisualTestContext) {
        let replay = self.csharp.later.take().expect("a later registration");
        self.csharp.servers = Some(add_server(&self.project, &replay, cx));
        cx.run_until_parked();
    }

    fn source_state(&self, cx: &VisualTestContext) -> &'static str {
        self.panel
            .read_with(cx, |panel, _| match &panel.source.state {
                SourceState::Idle => "idle",
                SourceState::WaitingForLanguage => "waiting for language",
                SourceState::WaitingForServer => "waiting for server",
                SourceState::Discovering => "discovering",
                SourceState::Done => "done",
                SourceState::Unavailable(SourceUnavailable::NoServer) => "no server",
                SourceState::Unavailable(SourceUnavailable::Failed(_)) => "failed",
                SourceState::Unavailable(SourceUnavailable::NothingResolved) => "nothing resolved",
            })
    }

    fn generation(&self, cx: &VisualTestContext) -> u64 {
        self.panel.read_with(cx, |panel, _| panel.source.generation)
    }

    fn rows_of(&self, project: &str, cx: &VisualTestContext) -> Vec<String> {
        self.panel.read_with(cx, |panel, _| {
            match panel.discovery_of(project).map(|entry| &entry.discovery) {
                Some(Discovery::Ready(tests)) => tests
                    .tests()
                    .iter()
                    .map(|test| test.display_name.clone())
                    .collect(),
                _ => Vec::new(),
            }
        })
    }

    fn origin_of(
        &self,
        project: &str,
        display_name: &str,
        cx: &VisualTestContext,
    ) -> Option<TestOrigin> {
        self.panel.read_with(cx, |panel, _| {
            let Discovery::Ready(tests) = &panel.discovery_of(project)?.discovery else {
                return None;
            };
            let index = tests
                .tests()
                .iter()
                .position(|test| test.display_name == display_name)?;
            Some(tests.origin(index))
        })
    }

    fn tree_source(&self, project: &str, cx: &VisualTestContext) -> Option<TreeSource> {
        self.panel.read_with(cx, |panel, _| {
            match &panel.discovery_of(project)?.discovery {
                Discovery::Ready(tests) => Some(tests.tree_source()),
                _ => None,
            }
        })
    }

    fn source_label(&self, cx: &VisualTestContext) -> Option<String> {
        self.panel.read_with(cx, |panel, _| panel.source_label())
    }

    fn is_loading(&self, project: &str, cx: &VisualTestContext) -> bool {
        self.panel.read_with(cx, |panel, _| {
            panel
                .discovery_of(project)
                .is_some_and(|entry| panel.is_loading(entry))
        })
    }

    fn buffer_count(&self, cx: &VisualTestContext) -> usize {
        self.project
            .read_with(cx, |project, cx| project.opened_buffers(cx).len())
    }

    fn server_count(&self, cx: &VisualTestContext) -> usize {
        self.project.read_with(cx, |project, cx| {
            project
                .lsp_store()
                .read(cx)
                .language_server_statuses()
                .count()
        })
    }

    fn advance(&self, duration: Duration, cx: &mut VisualTestContext) {
        cx.executor().advance_clock(duration);
        cx.run_until_parked();
    }

    fn refresh(&self, cx: &mut VisualTestContext) {
        self.panel
            .update_in(cx, |panel, window, cx| panel.refresh(&Refresh, window, cx));
        cx.run_until_parked();
    }
}

fn unbuilt() -> Script {
    Script::printing(UNBUILT_STDOUT).exiting_with(1)
}

fn unbuilt_scripts(count: usize) -> Vec<Script> {
    (0..count).map(|_| unbuilt()).collect()
}

fn frameworks_setup(scripts: Vec<Script>, csharp: CSharp) -> Setup {
    Setup::new(scripts)
        .tree(tree_of(&frameworks_files()))
        .csharp(csharp)
}

fn demo_source_setup(scripts: Vec<Script>, csharp: CSharp) -> Setup {
    Setup::new(scripts)
        .tree(tree_of(&testsdemo_files()))
        .csharp(csharp)
}

fn demo_row(name: &str) -> TestRowKey {
    TestRowKey::Node {
        project: DEMO_CSPROJ.to_string(),
        kind: NodeKind::Method,
        qualified_name: format!("Demo.Tests.SampleTests.{name}"),
    }
}

fn demo_project_key() -> TestRowKey {
    TestRowKey::Project(DEMO_CSPROJ.to_string())
}

fn expected_location(fully_qualified_name: &str) -> (String, u32, u32) {
    let expected: Value = serde_json::from_str(FRAMEWORKS_EXPECTED_SOURCE).unwrap();
    let test = expected
        .as_array()
        .unwrap()
        .iter()
        .find(|test| test["fqn"] == fully_qualified_name)
        .unwrap_or_else(|| panic!("no recorded test {fully_qualified_name}"));
    (
        format!("/root/{}", test["path"].as_str().unwrap()),
        test["line"].as_u64().unwrap() as u32,
        test["character"].as_u64().unwrap() as u32,
    )
}

fn method_key(project: &str, fully_qualified_name: &str) -> TestRowKey {
    TestRowKey::Node {
        project: project.to_string(),
        kind: NodeKind::Method,
        qualified_name: fully_qualified_name.to_string(),
    }
}

fn without_line(list: &str, ending: &str) -> String {
    list.lines()
        .filter(|line| !line.ends_with(ending))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[gpui::test]
async fn testsdemo_shows_six_methods_from_source_and_seven_rows_after_the_listing(
    cx: &mut TestAppContext,
) {
    let run = Script::printing(DEMO_RUN)
        .with_trx(DEMO_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![unbuilt(), run, Script::printing(DEMO_LIST)],
            CSharp::Server(Replay::testsdemo()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "ready");
    let rows = harness.rows_of(DEMO_CSPROJ, cx);
    assert_eq!(rows.len(), 6, "{rows:?}");
    assert_eq!(
        harness.tree_source(DEMO_CSPROJ, cx),
        Some(TreeSource::Source)
    );
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from source (not built yet)")
    );

    harness.run_all(cx);
    let launched = harness.launched();
    let run = launched
        .iter()
        .find(|invocation| is_run(invocation))
        .expect("a run was launched");
    assert!(
        !run.arguments.contains(&"--no-build".to_string()),
        "a run builds first"
    );
    assert_eq!(
        harness.launch_count(),
        3,
        "listing, run, the listing after the run"
    );
    let summary = harness.summary_of(DEMO_CSPROJ, cx);
    assert_eq!(summary.total, 7, "the theory rows joined the six methods");
    assert_eq!((summary.passed, summary.failed, summary.skipped), (3, 3, 1));
    assert_eq!(
        harness.origin_of(
            DEMO_CSPROJ,
            "Demo.Tests.SampleTests.Theory_OneFails(a: 2, b: 3)",
            cx
        ),
        Some(TestOrigin::Both)
    );
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from source and build")
    );
}

#[gpui::test]
async fn source_discovery_starts_when_the_panel_is_first_opened_and_not_before(
    cx: &mut TestAppContext,
) {
    let replay = Replay::testsdemo();
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay.clone())),
    )
    .await;
    assert_eq!(replay.total_requests(), 0);
    assert_eq!(harness.source_state(cx), "idle");
    assert_eq!(harness.server_count(cx), 0);

    harness.open_panel(cx);
    let after_open = replay.total_requests();
    assert!(after_open > 0);
    assert_eq!(
        replay.requests_of("textDocument/references"),
        2,
        "Fact and Theory"
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
    cx.run_until_parked();
    assert_eq!(
        replay.total_requests(),
        after_open,
        "a second activation sweeps nothing"
    );
}

#[gpui::test]
async fn no_language_registered_keeps_the_panel_exactly_as_after_r1(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![Script::printing(DEMO_LIST)], CSharp::None),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "waiting for language");
    assert_eq!(harness.buffer_count(cx), 0);
    assert_eq!(harness.status_label(cx), None);
    harness.advance(Duration::from_secs(120), cx);
    assert_eq!(
        harness.source_state(cx),
        "waiting for language",
        "no timer runs"
    );
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "ready");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 7);
    assert_eq!(
        harness.tree_source(DEMO_CSPROJ, cx),
        Some(TreeSource::Listing)
    );
    assert_eq!(harness.source_label(cx).as_deref(), Some("from build"));
}

#[gpui::test]
async fn a_language_registered_after_the_panel_opens_starts_discovery(cx: &mut TestAppContext) {
    let (mut harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::ServerLater(Replay::testsdemo())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "waiting for language");
    assert_eq!(harness.buffer_count(cx), 0);
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "needs build");

    harness.register_csharp(cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 6);
    assert_eq!(harness.server_count(cx), 1);
}

#[gpui::test]
async fn a_hidden_buffer_starts_roslyn_when_none_runs(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(Replay::testsdemo())),
    )
    .await;
    assert_eq!(
        harness.server_count(cx),
        0,
        "the panel alone starts nothing"
    );
    harness.open_panel(cx);
    assert_eq!(harness.server_count(cx), 1);
    assert_eq!(harness.source_state(cx), "done");
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.source.bootstrap.is_none()),
        "the hidden buffer is dropped when the sweep ends"
    );
    cx.run_until_parked();
    assert_eq!(harness.server_count(cx), 1, "the server stays");
}

#[gpui::test]
async fn a_running_roslyn_is_used_without_opening_anything(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay.clone())),
    )
    .await;
    let (_buffer, _handle) = harness
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/Demo.Tests/SampleTests.cs"), cx)
        })
        .await
        .expect("the file opens");
    cx.run_until_parked();
    let buffers = harness.buffer_count(cx);
    assert_eq!(harness.server_count(cx), 1);

    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.buffer_count(cx), buffers, "no second buffer");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 6);
}

#[gpui::test]
async fn the_tree_comes_from_source_before_any_listing(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(unbuilt_scripts(3), CSharp::Server(Replay::frameworks())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
    assert_eq!(harness.rows_of(NUNIT_PROJECT, cx).len(), 11);
    assert_eq!(harness.rows_of(MSTEST_PROJECT, cx).len(), 8);
    for project in [XUNIT_PROJECT, NUNIT_PROJECT, MSTEST_PROJECT] {
        assert_eq!(harness.tree_source(project, cx), Some(TreeSource::Source));
        assert_eq!(harness.discovery_state(project, cx), "ready");
    }
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from source (not built yet)")
    );
    let labels = harness.labels(cx);
    assert!(
        labels.contains(&"  Xunit.Shapes".to_string()),
        "the project rows are there: {labels:?}"
    );
    assert_eq!(harness.status_label(cx), None);
}

#[gpui::test]
async fn the_listing_after_a_build_adds_theory_rows_and_keeps_results(cx: &mut TestAppContext) {
    let run = Script::printing(DEMO_RUN)
        .with_trx(DEMO_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![unbuilt(), run, Script::printing(DEMO_LIST)],
            CSharp::Server(Replay::testsdemo()),
        ),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&demo_row("Passes_AndWritesOutput"), false, cx);
    let launched = harness.launched();
    let run = launched
        .iter()
        .find(|invocation| is_run(invocation))
        .expect("a run was launched");
    assert!(!run.arguments.contains(&"--no-build".to_string()));
    assert_eq!(
        filter_of(run).as_deref(),
        Some("FullyQualifiedName=Demo.Tests.SampleTests.Passes_AndWritesOutput")
    );
    let rows = harness.rows_of(DEMO_CSPROJ, cx);
    assert_eq!(rows.len(), 7, "the listing added the theory rows: {rows:?}");
    assert_eq!(
        harness.state_of(
            DEMO_CSPROJ,
            "Demo.Tests.SampleTests.Passes_AndWritesOutput",
            cx
        ),
        TestState::Passed
    );
    assert_eq!(
        harness.state_of(
            DEMO_CSPROJ,
            "Demo.Tests.SampleTests.Theory_OneFails(a: 1, b: 1)",
            cx
        ),
        TestState::Passed,
        "the result of a row that was not listed yet landed when the row appeared"
    );
}

#[gpui::test]
async fn a_test_only_in_source_is_marked_not_built_once_a_listing_exists(cx: &mut TestAppContext) {
    let listing = without_line(XUNIT_LIST, "PlainTests.Plain_Fact");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                Script::printing(&listing),
                unbuilt(),
                unbuilt(),
                Script::printing(""),
                Script::printing(&listing),
            ],
            CSharp::Server(Replay::frameworks()),
        ),
    )
    .await;
    harness.open_panel(cx);
    let plain = "Xunit.Shapes.Plain.PlainTests.Plain_Fact";
    assert_eq!(
        harness.origin_of(XUNIT_PROJECT, plain, cx),
        Some(TestOrigin::SourceNotBuilt)
    );
    assert_eq!(
        harness.origin_of(
            XUNIT_PROJECT,
            "Xunit.Shapes.Plain.PlainTests.Skipped_Fact",
            cx
        ),
        Some(TestOrigin::Both)
    );
    assert_eq!(
        harness.rows_of(XUNIT_PROJECT, cx).len(),
        27 + 1 - 1 + 1 - 1 + 1 - 1 + 1
    );
    harness.run_selection(&method_key(XUNIT_PROJECT, plain), false, cx);
    let runs: Vec<_> = harness.launched().into_iter().filter(is_run).collect();
    assert_eq!(
        filter_of(&runs[0]).as_deref(),
        Some("FullyQualifiedName=Xunit.Shapes.Plain.PlainTests.Plain_Fact")
    );
}

#[gpui::test]
async fn a_listed_test_missing_from_source_is_still_shown(cx: &mut TestAppContext) {
    let listing = format!("{XUNIT_LIST}    Xunit.Shapes.Gone.GoneTests.Removed\n");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![Script::printing(&listing), unbuilt(), unbuilt()],
            CSharp::Server(Replay::frameworks()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(
        harness.origin_of(XUNIT_PROJECT, "Xunit.Shapes.Gone.GoneTests.Removed", cx),
        Some(TestOrigin::Listed)
    );
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 29);
    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    let mut unique = rows.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), rows.len(), "no row twice");
}

#[gpui::test]
async fn an_unrestored_project_falls_back_to_the_listing(cx: &mut TestAppContext) {
    let replay = Replay::new("[]", &testsdemo_files());
    let unknown: Value = serde_json::from_str(UNRESTORED_DEFINITION).unwrap();
    *replay.0.unknown_definition.lock().unwrap() = Some(unknown["result"].clone());
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![unbuilt(), Script::printing(DEMO_LIST)],
            CSharp::Server(replay.clone()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "nothing resolved");
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "needs build");
    assert_eq!(replay.requests_of("textDocument/references"), 0);

    harness
        .panel
        .update(cx, |panel, cx| panel.discover(DEMO_CSPROJ, true, cx));
    cx.run_until_parked();
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "ready");
    assert_eq!(
        harness.tree_source(DEMO_CSPROJ, cx),
        Some(TreeSource::Listing)
    );
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from build (restore the packages so the language server can read the tests)")
    );
}

#[gpui::test]
async fn a_failing_server_falls_back_after_two_retries(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    replay.fail("textDocument/references", 100);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![Script::printing(DEMO_LIST)],
            CSharp::Server(replay.clone()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering", "waiting to retry");
    assert_eq!(replay.requests_of("textDocument/references"), 1);
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(replay.requests_of("textDocument/references"), 2);
    assert_eq!(harness.source_state(cx), "discovering");
    harness.advance(Duration::from_secs(3), cx);
    assert_eq!(replay.requests_of("textDocument/references"), 3);
    assert_eq!(harness.source_state(cx), "failed");
    assert_eq!(
        harness.tree_source(DEMO_CSPROJ, cx),
        Some(TreeSource::Listing)
    );
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from build (language server error)")
    );
}

#[gpui::test]
async fn a_server_that_fails_once_is_retried(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    replay.fail("textDocument/references", 1);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 6);
    assert_eq!(
        harness.tree_source(DEMO_CSPROJ, cx),
        Some(TreeSource::Source)
    );
}

#[gpui::test]
async fn no_language_server_after_the_timeout_falls_back(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![Script::printing(DEMO_LIST), Script::printing(DEMO_LIST)],
            CSharp::LanguageOnly,
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "waiting for server");
    assert_eq!(
        harness.status_label(cx).as_deref(),
        Some("Starting the C# language server…")
    );
    let blocks = harness.panel.read_with(cx, |panel, _| {
        panel.waits_for_listings(&RunRequest::All)
            || panel
                .discovery_of(DEMO_CSPROJ)
                .is_some_and(|entry| panel.is_loading(entry))
    });
    assert!(!blocks, "waiting for the server holds nothing back");

    harness.advance(Duration::from_secs(61), cx);
    assert_eq!(harness.source_state(cx), "no server");
    assert_eq!(harness.status_label(cx), None);
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from build (no C# language server)")
    );
}

#[gpui::test]
async fn source_discovery_does_not_block_queued_runs_while_waiting_for_the_server(
    cx: &mut TestAppContext,
) {
    let run = Script::printing(DEMO_RUN)
        .with_trx(DEMO_TRX)
        .exiting_with(1);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![
                Script::printing(DEMO_LIST),
                run,
                Script::printing(DEMO_LIST),
            ],
            CSharp::LanguageOnly,
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "waiting for server");
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(runs_of(&harness).len(), 1, "the run started at once");
}

#[gpui::test]
async fn a_server_restart_rebuilds_the_tree(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(unbuilt_scripts(3), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    let references = replay.requests_of("textDocument/references");
    let generation = harness.generation(cx);

    let (_buffer, _handle) = harness
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/Demo.Tests/SampleTests.cs"), cx)
        })
        .await
        .expect("the file opens");
    cx.run_until_parked();
    // The sweep of the restarted server answers what the next recording says: one test fewer.
    let mut symbols = replay.recorded_symbols("Demo.Tests/SampleTests.cs");
    let namespace_children = symbols[0]["children"][0]["children"]
        .as_array_mut()
        .unwrap();
    let removed = namespace_children.remove(0);
    assert_eq!(removed["kind"], 6);
    replay.override_answer(
        "textDocument/documentSymbol",
        "Demo.Tests/SampleTests.cs",
        symbols,
    );
    harness.project.update(cx, |project, cx| {
        project
            .lsp_store()
            .update(cx, |store, cx| store.restart_all_language_servers(cx))
    });
    cx.run_until_parked();
    assert!(harness.generation(cx) > generation, "a new sweep started");
    assert_eq!(harness.source_state(cx), "done");
    assert!(replay.requests_of("textDocument/references") > references);
    assert_eq!(
        harness.rows_of(DEMO_CSPROJ, cx).len(),
        5,
        "the new answers are shown"
    );
}

#[gpui::test]
async fn a_stale_sweep_result_is_dropped(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(unbuilt_scripts(3), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    let first_generation = harness.generation(cx);
    // The second sweep (Refresh) answers different symbols than the held first one would.
    let mut symbols = replay.recorded_symbols("Demo.Tests/SampleTests.cs");
    symbols[0]["children"][0]["children"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    replay.override_answer(
        "textDocument/documentSymbol",
        "Demo.Tests/SampleTests.cs",
        symbols,
    );
    harness.refresh(cx);
    assert!(harness.generation(cx) > first_generation);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 5);
    gate.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        harness.rows_of(DEMO_CSPROJ, cx).len(),
        5,
        "the held sweep does not replace the newer one"
    );
    assert_eq!(harness.source_state(cx), "done");
}

#[gpui::test]
async fn a_solution_switch_resets_source_discovery(cx: &mut TestAppContext) {
    let mut files = frameworks_files();
    files.retain(|(path, _)| *path != "Frameworks.slnx");
    let mut tree = tree_of(&files);
    let solutions = serde_json::json!({
        "A.slnx": frameworks_files()[0].1,
        "B.slnx": "<Solution>\n  <Project Path=\"NUnit.Shapes/NUnit.Shapes.csproj\" />\n</Solution>",
    });
    for (name, text) in solutions.as_object().unwrap() {
        tree[name] = text.clone();
    }
    let replay = Replay::frameworks();
    let (harness, cx) = setup_with(
        cx,
        Setup::new(unbuilt_scripts(8))
            .tree(tree)
            .csharp(CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
    let generation = harness.generation(cx);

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
    harness.refresh(cx);
    assert!(harness.generation(cx) > generation);
    let chosen = harness.panel.read_with(cx, |panel, _| {
        panel
            .solution
            .as_ref()
            .map(|solution| solution.solution_file.clone())
    });
    assert_eq!(chosen.as_deref(), Some("B.slnx"));
    assert_eq!(harness.discovery_state(XUNIT_PROJECT, cx), "missing");
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(NUNIT_PROJECT, cx).len(), 11);
}

#[gpui::test]
async fn refresh_runs_the_full_sweep_again(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(unbuilt_scripts(3), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    let references = replay.requests_of("textDocument/references");
    harness.refresh(cx);
    assert_eq!(
        replay.requests_of("textDocument/references"),
        references * 2
    );
    assert_eq!(harness.source_state(cx), "done");
}

fn plain_uri() -> &'static str {
    "Xunit.Shapes/Plain.cs"
}

/// A frameworks panel with the three projects read from source and nothing listed.
async fn frameworks_from_source<'a>(
    cx: &'a mut TestAppContext,
    replay: &Replay,
) -> (Harness, &'a mut VisualTestContext) {
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(unbuilt_scripts(6), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    (harness, cx)
}

#[gpui::test]
async fn a_changed_file_is_re_read_with_one_symbol_request_and_no_references(
    cx: &mut TestAppContext,
) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let references = replay.requests_of("textDocument/references");
    let symbols_before = replay.requests_for("textDocument/documentSymbol", plain_uri());
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);

    // The method `Plain_Fact` is renamed: the server's answer for the file changes.
    let mut symbols = replay.recorded_symbols(plain_uri());
    let text = serde_json::to_string(&symbols)
        .unwrap()
        .replace("Plain_Fact()", "Renamed_Fact()");
    symbols = serde_json::from_str(&text).unwrap();
    replay.override_answer("textDocument/documentSymbol", plain_uri(), symbols);
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Plain.cs"),
            format!("{plain}\n").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        symbols_before + 1,
        "exactly one symbol request"
    );
    assert_eq!(replay.requests_of("textDocument/references"), references);
    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(rows.contains(&"Xunit.Shapes.Plain.PlainTests.Renamed_Fact".to_string()));
    assert!(!rows.contains(&"Xunit.Shapes.Plain.PlainTests.Plain_Fact".to_string()));
    assert_eq!(rows.len(), 26);
}

#[gpui::test]
async fn a_removed_file_drops_its_tests_without_a_request(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let requests = replay.total_requests();
    harness
        .fs
        .remove_file(
            path!("/root/Xunit.Shapes/Plain.cs").as_ref(),
            Default::default(),
        )
        .await
        .unwrap();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(
        replay.total_requests(),
        requests,
        "no request for a file that is gone"
    );
    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(
        rows.iter().all(|row| !row.contains("PlainTests")),
        "{rows:?}"
    );
    assert!(!rows.is_empty());
}

#[gpui::test]
async fn stale_symbols_are_retried_once(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let before = replay.requests_for("textDocument/documentSymbol", plain_uri());
    // The first answer is older than the text (no symbols at all), the second is right.
    let recorded = replay.recorded_symbols(plain_uri());
    replay.queue_answers(
        "textDocument/documentSymbol",
        plain_uri(),
        vec![Value::Array(Vec::new()), recorded],
    );
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Plain.cs"),
            format!("{plain}\n").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        before + 2,
        "the stale answer is asked for again once"
    );
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
}

#[gpui::test]
async fn a_file_saved_during_the_sweep_is_re_read_when_the_sweep_ends(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(unbuilt_scripts(3), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Plain.cs"),
            format!("{plain}\n").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        0
    );

    gate.send(()).ok();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        2,
        "the sweep read it once and the refresh read it again"
    );
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
}

#[gpui::test]
async fn a_path_changed_while_nothing_is_discovering_is_not_collected(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(cx, demo_source_setup(vec![unbuilt()], CSharp::None)).await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "waiting for language");
    harness
        .fs
        .insert_file(
            path!("/root/Demo.Tests/SampleTests.cs"),
            b"// edited\n".to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert!(
        harness
            .panel
            .read_with(cx, |panel, _| panel.source.changed.is_empty())
    );
}

#[gpui::test]
async fn go_to_source_opens_the_recorded_location(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let name = "Xunit.Shapes.Plain.PlainTests.Plain_Fact";
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.go_to_source(&method_key(XUNIT_PROJECT, name), window, cx)
    });
    cx.run_until_parked();
    let (path, line, character) = expected_location(name);
    let cursor = cursor_of_active_editor(&harness, cx).expect("an editor is open");
    assert_eq!(cursor, (PathBuf::from(path), line, character));
}

#[gpui::test]
async fn go_to_source_of_a_class_still_uses_the_text_scan(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.go_to_source(
            &TestRowKey::Node {
                project: XUNIT_PROJECT.to_string(),
                kind: NodeKind::Class,
                qualified_name: "Xunit.Shapes.Plain.PlainTests".to_string(),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    let line = plain
        .lines()
        .position(|line| line.contains("public class PlainTests"))
        .expect("the class is declared") as u32;
    let (path, row, _) = cursor_of_active_editor(&harness, cx).expect("an editor is open");
    assert_eq!(path, PathBuf::from(path!("/root/Xunit.Shapes/Plain.cs")));
    assert_eq!(row, line);
}

#[gpui::test]
async fn requests_are_sequential_and_one_at_a_time(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (_harness, _cx) = frameworks_from_source(cx, &replay).await;
    assert!(replay.total_requests() > 20);
    assert_eq!(replay.max_in_flight(), 1);
}

#[gpui::test]
async fn start_source_discovery_does_nothing_without_a_solution(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let (harness, cx) = setup_with(
        cx,
        Setup::new(Vec::new())
            .tree(serde_json::json!({ "Loose.cs": "class Loose {}\n" }))
            .csharp(CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    harness
        .panel
        .update(cx, |panel, cx| panel.start_source_discovery(cx));
    cx.run_until_parked();
    assert_eq!(replay.total_requests(), 0);
    assert_eq!(harness.buffer_count(cx), 0);
    assert_eq!(harness.server_count(cx), 0);
    assert_eq!(harness.source_state(cx), "idle");
}

#[gpui::test]
async fn a_run_queued_during_the_sweep_starts_when_the_sweep_result_is_applied(
    cx: &mut TestAppContext,
) {
    let replay = Replay::testsdemo();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(
            vec![unbuilt(), demo_run(), Script::printing(DEMO_LIST)],
            CSharp::Server(replay),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    assert_eq!(harness.discovery_state(DEMO_CSPROJ, cx), "needs build");
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(RunRequest::Row(demo_project_key()), false, window, cx);
        assert!(!panel.is_discovering(), "no listing process is going");
    });
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 1);
    assert_eq!(runs_of(&harness).len(), 0, "nothing launched yet");

    gate.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(runs_of(&harness).len(), 1, "the run started by itself");
    assert_eq!(harness.summary_of(DEMO_CSPROJ, cx).total, 7);
}

#[gpui::test]
async fn a_run_queued_during_the_sweep_starts_when_the_sweep_fails(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    replay.fail("textDocument/references", 100);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay)),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&demo_project_key(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    harness.advance(Duration::from_secs(1), cx);
    harness.advance(Duration::from_secs(3), cx);
    assert_eq!(harness.source_state(cx), "failed");
    assert_eq!(harness.queued(cx), 0);
    let banner = harness
        .banner_text(cx)
        .expect("the run says why it did not run");
    assert!(
        banner.contains("Demo.Tests has no test list yet: use Build to discover"),
        "{banner}"
    );
    assert_eq!(runs_of(&harness).len(), 0);
}

#[gpui::test]
async fn a_run_queued_during_the_sweep_starts_when_the_server_is_removed(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let _gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay)),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&demo_project_key(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    harness.project.update(cx, |project, cx| {
        project
            .lsp_store()
            .update(cx, |store, cx| store.stop_all_language_servers(cx))
    });
    cx.run_until_parked();
    assert_eq!(harness.source_state(cx), "idle");
    assert_eq!(harness.queued(cx), 0);
    let banner = harness
        .banner_text(cx)
        .expect("the run says why it did not run");
    assert!(banner.contains("has no test list yet"), "{banner}");
}

#[gpui::test]
async fn run_all_waits_for_the_sweep_for_projects_without_a_list(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                Script::printing(XUNIT_LIST),
                unbuilt(),
                unbuilt(),
                Script::printing(""),
                Script::printing(XUNIT_LIST),
                unbuilt(),
                unbuilt(),
            ],
            CSharp::Server(replay),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.discovery_state(XUNIT_PROJECT, cx), "ready");
    assert_eq!(harness.discovery_state(NUNIT_PROJECT, cx), "needs build");
    harness.run_all(cx);
    assert_eq!(harness.queued(cx), 1, "NUnit and MSTest may still get rows");
    assert_eq!(runs_of(&harness).len(), 0);

    gate.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.queued(cx), 0);
    assert!(
        !runs_of(&harness).is_empty(),
        "the run started after the sweep"
    );
}

#[gpui::test]
async fn a_ready_project_does_not_make_a_row_run_wait_for_the_sweep(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let _gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                Script::printing(XUNIT_LIST),
                unbuilt(),
                unbuilt(),
                Script::printing(""),
            ],
            CSharp::Server(replay),
        ),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&TestRowKey::Project(XUNIT_PROJECT.to_string()), false, cx);
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(runs_of(&harness).len(), 1);
}

#[gpui::test]
async fn stop_during_the_sweep_drops_the_queued_run_and_leaves_the_sweep_alone(
    cx: &mut TestAppContext,
) {
    let replay = Replay::testsdemo();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay)),
    )
    .await;
    harness.open_panel(cx);
    harness.run_selection(&demo_project_key(), false, cx);
    assert_eq!(harness.queued(cx), 1);
    assert!(harness.panel.read_with(cx, |panel, _| panel.can_stop()));
    harness.stop(cx);
    assert_eq!(harness.queued(cx), 0);
    assert_eq!(harness.source_state(cx), "discovering", "the sweep goes on");

    gate.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 6);
    assert_eq!(runs_of(&harness).len(), 0, "no run starts");
}

#[gpui::test]
async fn the_menu_and_the_row_end_show_loading_while_the_sweep_waits_for_a_project(
    cx: &mut TestAppContext,
) {
    let replay = Replay::testsdemo();
    replay.fail("textDocument/references", 100);
    let (harness, cx) = setup_with(
        cx,
        demo_source_setup(vec![unbuilt()], CSharp::Server(replay)),
    )
    .await;
    harness.open_panel(cx);
    assert!(
        harness.is_loading(DEMO_CSPROJ, cx),
        "the sweep may still give rows"
    );
    assert_eq!(
        harness.status_label(cx).as_deref(),
        Some("Discovering tests from source…")
    );
    deploy_menu(&harness, &demo_project_key(), cx);
    let during = menu_entry_count(&harness, cx);

    harness.advance(Duration::from_secs(1), cx);
    harness.advance(Duration::from_secs(3), cx);
    assert_eq!(harness.source_state(cx), "failed");
    assert!(!harness.is_loading(DEMO_CSPROJ, cx));
    deploy_menu(&harness, &demo_project_key(), cx);
    let after = menu_entry_count(&harness, cx);
    assert!(
        during < after,
        "Run and Debug are disabled while loading, Build to Discover is offered after: {during} {after}"
    );
}

#[gpui::test]
async fn a_listed_test_with_a_package_attribute_shows_next_to_the_source_rows(
    cx: &mut TestAppContext,
) {
    let files = packageattr_files();
    let replay = Replay::new(PACKAGEATTR_EXCHANGE, &files);
    let (harness, cx) = setup_with(
        cx,
        Setup::new(vec![unbuilt(), Script::printing(PACKAGEATTR_LIST)])
            .tree(tree_of(&files))
            .csharp(CSharp::Server(replay)),
    )
    .await;
    harness.open_panel(cx);
    let rows = harness.rows_of(PACKAGE_PROJECT, cx);
    assert_eq!(
        rows.len(),
        1,
        "source discovery finds the [Fact] only: {rows:?}"
    );

    harness
        .panel
        .update(cx, |panel, cx| panel.discover(PACKAGE_PROJECT, true, cx));
    cx.run_until_parked();
    let rows = harness.rows_of(PACKAGE_PROJECT, cx);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let origins: Vec<_> = rows
        .iter()
        .map(|row| harness.origin_of(PACKAGE_PROJECT, row, cx).unwrap())
        .collect();
    assert_eq!(
        origins.iter().filter(|o| **o == TestOrigin::Both).count(),
        1
    );
    assert_eq!(
        origins.iter().filter(|o| **o == TestOrigin::Listed).count(),
        1
    );
}

fn nunit_trx(names: &[&str]) -> String {
    let results: String = names
        .iter()
        .map(|name| {
            format!(
                "<UnitTestResult executionId=\"{id}\" testId=\"{id}\" testName=\"{name}\" duration=\"00:00:00.0010000\" startTime=\"2026-11-20T10:00:00.0000000-03:00\" outcome=\"Passed\" />",
                id = format!("00000000-0000-0000-0000-{:012}", name.len())
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<TestRun id=\"1\" xmlns=\"http://microsoft.com/schemas/VisualStudio/TeamTest/2010\"><Results>{results}</Results></TestRun>"
    )
}

#[gpui::test]
async fn a_nunit_style_run_result_lands_when_the_listing_after_the_run_merges(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC TRX with the bare names the NUnit adapter uses; the listing is the REAL one.
    let run = Script::printing("Passed Plain_Test [1 ms]").with_trx(&nunit_trx(&["Plain_Test"]));
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                unbuilt(),
                unbuilt(),
                unbuilt(),
                run,
                Script::printing(NUNIT_LIST),
            ],
            CSharp::Server(Replay::frameworks()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert!(
        harness
            .rows_of(NUNIT_PROJECT, cx)
            .contains(&"NUnit.Shapes.NUnitTests.Plain_Test".to_string())
    );
    harness.run_selection(&TestRowKey::Project(NUNIT_PROJECT.to_string()), false, cx);
    assert_eq!(
        harness.state_of(NUNIT_PROJECT, "Plain_Test", cx),
        TestState::Passed,
        "the result waited for the row the listing made"
    );
    let history = harness.panel.read_with(cx, |panel, _| {
        let Discovery::Ready(tests) = &panel.discovery_of(NUNIT_PROJECT).unwrap().discovery else {
            panic!("ready");
        };
        let index = tests
            .tests()
            .iter()
            .position(|test| test.display_name == "Plain_Test")
            .unwrap();
        tests.history(index).len()
    });
    assert_eq!(history, 1);
}

fn nunit_labels(harness: &Harness, cx: &mut VisualTestContext) -> Vec<String> {
    harness.labels(cx)
}

#[gpui::test]
async fn nunit_rows_listed_first_move_into_their_class_once_when_the_source_arrives(
    cx: &mut TestAppContext,
) {
    let replay = Replay::frameworks();
    let gate = replay.hold("textDocument/definition");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                unbuilt(),
                Script::printing(NUNIT_LIST),
                unbuilt(),
                unbuilt(),
                Script::printing(NUNIT_LIST),
                unbuilt(),
            ],
            CSharp::Server(replay),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    assert_eq!(harness.discovery_state(NUNIT_PROJECT, cx), "ready");
    assert_eq!(
        harness.tree_source(NUNIT_PROJECT, cx),
        Some(TreeSource::Listing)
    );
    harness.panel.update(cx, |panel, cx| {
        panel
            .expanded
            .insert(TestRowKey::Project(NUNIT_PROJECT.to_string()));
        cx.notify();
    });
    let flat = nunit_labels(&harness, cx);
    assert!(
        flat.contains(&"  Plain_Test".to_string()),
        "flat unqualified rows: {flat:?}"
    );

    gate.send(()).ok();
    cx.run_until_parked();
    assert_eq!(harness.source_state(cx), "done");
    let grouped = nunit_labels(&harness, cx);
    assert!(
        !grouped.contains(&"  Plain_Test".to_string()),
        "the rows moved into their namespace and class: {grouped:?}"
    );
    assert!(
        grouped.iter().any(|label| label.trim() == "NUnit.Shapes"),
        "{grouped:?}"
    );
    harness.refresh(cx);
    assert_eq!(
        nunit_labels(&harness, cx),
        grouped,
        "a second sweep changes nothing"
    );
}

#[gpui::test]
async fn the_first_listing_keeps_nunit_rows_where_they_were(cx: &mut TestAppContext) {
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![
                unbuilt(),
                unbuilt(),
                unbuilt(),
                Script::printing(""),
                Script::printing(NUNIT_LIST),
            ],
            CSharp::Server(Replay::frameworks()),
        ),
    )
    .await;
    harness.open_panel(cx);
    let plain = method_key(NUNIT_PROJECT, "NUnit.Shapes.NUnitTests.Plain_Test");
    let before: HashSet<TestRowKey> = harness.panel.read_with(cx, |panel, _| {
        let Discovery::Ready(tests) = &panel.discovery_of(NUNIT_PROJECT).unwrap().discovery else {
            panic!("ready");
        };
        let mut keys = HashSet::new();
        for node in flatten_nodes(tests.tree()) {
            keys.insert(TestRowKey::Node {
                project: NUNIT_PROJECT.to_string(),
                kind: node.kind,
                qualified_name: node.qualified_name.clone(),
            });
        }
        keys
    });
    harness.run_selection(&plain, false, cx);
    let first_filter = runs_of(&harness).first().and_then(filter_of);
    assert_eq!(
        first_filter.as_deref(),
        Some("FullyQualifiedName=NUnit.Shapes.NUnitTests.Plain_Test")
    );
    harness
        .panel
        .update(cx, |panel, cx| panel.discover(NUNIT_PROJECT, false, cx));
    cx.run_until_parked();
    let after: HashSet<TestRowKey> = harness.panel.read_with(cx, |panel, _| {
        let Discovery::Ready(tests) = &panel.discovery_of(NUNIT_PROJECT).unwrap().discovery else {
            panic!("ready");
        };
        flatten_nodes(tests.tree())
            .into_iter()
            .filter(|node| node.kind != NodeKind::Row)
            .map(|node| TestRowKey::Node {
                project: NUNIT_PROJECT.to_string(),
                kind: node.kind,
                qualified_name: node.qualified_name.clone(),
            })
            .collect()
    });
    let before: HashSet<TestRowKey> = before
        .into_iter()
        .filter(|key| {
            !matches!(
                key,
                TestRowKey::Node {
                    kind: NodeKind::Row,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(
        before, after,
        "the keys of expansion and selection do not change"
    );

    harness.run_selection(&plain, false, cx);
    let filters: Vec<Option<String>> = runs_of(&harness).iter().map(filter_of).collect();
    assert_eq!(filters.len(), 2);
    assert_eq!(
        filters[0], filters[1],
        "the plan is the same before and after the listing"
    );
}

fn flatten_nodes(nodes: &[TestNode]) -> Vec<&TestNode> {
    let mut all = Vec::new();
    for node in nodes {
        all.push(node);
        all.extend(flatten_nodes(&node.children));
    }
    all
}

#[test]
fn lsp_symbols_convert_like_the_recorded_answer() {
    // REAL documentSymbol answer of Roslyn for Plain.cs (frameworks.exchange.json).
    let replay = Replay::frameworks();
    let answer = replay.recorded_symbols(plain_uri());
    let response: Option<lsp::DocumentSymbolResponse> = serde_json::from_value(answer).unwrap();
    let Some(lsp::DocumentSymbolResponse::Nested(symbols)) = response else {
        panic!("the recorded answer is hierarchical");
    };
    let converted: Vec<dotnet::SourceSymbol> = symbols
        .iter()
        .map(super::super::source_discovery::source_symbol_from_lsp)
        .collect();
    let namespace = &converted[0];
    assert_eq!(namespace.kind, dotnet::SourceSymbolKind::Namespace);
    let class = &namespace.children[0];
    assert_eq!(class.kind, dotnet::SourceSymbolKind::Type);
    let method = class
        .children
        .iter()
        .find(|child| child.name.starts_with("Plain_Fact"))
        .expect("the first test method");
    assert_eq!(method.kind, dotnet::SourceSymbolKind::Method);
    let (_, line, character) = expected_location("Xunit.Shapes.Plain.PlainTests.Plain_Fact");
    assert_eq!(
        (
            method.selection_start.line,
            method.selection_start.character
        ),
        (line, character)
    );
    assert_eq!(
        method.start.line + 1,
        method.selection_start.line,
        "the attribute line is first"
    );
}

/// Starts the real Roslyn server on `root` and runs the panel's own `find_probes` and `sweep`
/// over the `.cs` files of `projects` through the real file system; shuts the server down.
async fn real_sweep(
    cx: &mut TestAppContext,
    root: &Path,
    projects: &[&str],
) -> super::super::source_discovery::SweepOutcome {
    use lsp::{LanguageServer, LanguageServerBinary, LanguageServerId, LanguageServerName};

    fn cs_files(directory: &Path, root: &Path, into: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if name == "obj" || name == "bin" {
                continue;
            }
            if path.is_dir() {
                cs_files(&path, root, into);
            } else if path.extension().is_some_and(|extension| extension == "cs") {
                if let Ok(relative) = path.strip_prefix(root) {
                    into.push(relative.to_string_lossy().into_owned());
                }
            }
        }
    }

    cx.executor().allow_parking();
    // Roslyn matches documents by path: a `..` in the root would never equal the project's own.
    let root = &std::fs::canonicalize(root).expect("the root exists");
    let binary = std::env::var("ROSLYN_LS").expect("ROSLYN_LS is the Roslyn language server");
    let mut async_cx = cx.to_async();
    let server = LanguageServer::new(
        Arc::new(parking_lot::Mutex::new(None)),
        LanguageServerId(0),
        LanguageServerName("roslyn".into()),
        LanguageServerBinary {
            path: binary.into(),
            arguments: vec!["--stdio".into(), "--autoLoadProjects".into()],
            env: None,
        },
        root,
        None,
        None,
        &mut async_cx,
    )
    .expect("roslyn starts");
    server
        .on_request::<lsp::request::RegisterCapability, _, _>(|_, _| async { Ok(()) })
        .detach();
    server
        .on_request::<lsp::request::UnregisterCapability, _, _>(|_, _| async { Ok(()) })
        .detach();
    server
        .on_request::<lsp::request::WorkspaceConfiguration, _, _>(|params, _| async move {
            Ok(params.items.iter().map(|_| Value::Null).collect::<Vec<_>>())
        })
        .detach();
    server
        .on_request::<lsp::request::WorkDoneProgressCreate, _, _>(|_, _| async { Ok(()) })
        .detach();
    let params = cx.update(|cx| server.default_initialize_params(true, false, cx));
    let server = cx
        .update(|cx| {
            server.initialize(
                params,
                Arc::new(lsp::DidChangeConfigurationParams {
                    settings: Value::Null,
                }),
                Duration::from_secs(60),
                cx,
            )
        })
        .await
        .expect("roslyn initializes");

    let inputs: Vec<(String, Vec<String>)> = projects
        .iter()
        .map(|project| {
            let directory = root.join(Path::new(project).parent().unwrap_or(Path::new("")));
            let mut files = Vec::new();
            cs_files(&directory, root, &mut files);
            files.sort();
            ((*project).to_string(), files)
        })
        .collect();
    let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
    let probes =
        super::super::source_discovery::find_probes(fs.clone(), root.to_path_buf(), inputs).await;
    let started = std::time::Instant::now();
    let outcome = super::super::source_discovery::sweep(&server, &probes, root, fs.as_ref())
        .await
        .expect("the sweep answers");
    println!(
        "sweep of {} probes: {} tests in {:?}",
        probes.len(),
        outcome.tests.len(),
        started.elapsed()
    );
    if let Some(shutdown) = server.shutdown() {
        shutdown.await;
    }
    outcome
}

fn copy_without_bin(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("read the fixture") {
        let entry = entry.expect("a directory entry");
        if entry.file_name() == "bin" {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a file type").is_dir() {
            copy_without_bin(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy a file");
        }
    }
}

fn names_of(tests: &[dotnet::SourceTest]) -> Vec<String> {
    let mut names: Vec<String> = tests
        .iter()
        .map(|test| test.fully_qualified_name.clone())
        .collect();
    names.sort();
    names
}

fn expected_names(text: &str) -> Vec<String> {
    let expected: Value = serde_json::from_str(text).unwrap();
    let mut names: Vec<String> = expected
        .as_array()
        .unwrap()
        .iter()
        .map(|test| test["fqn"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

/// Run with `ROSLYN_LS=<Microsoft.CodeAnalysis.LanguageServer> dn test dotnet_ui real_roslyn --ignored`.
/// A copy of `zed-dotnet-plan/fixtures/Frameworks` WITH its `obj` folders (a project that was never
/// restored answers nothing) and without `bin`.
#[gpui::test]
#[ignore = "starts the real Roslyn language server; needs ROSLYN_LS"]
async fn real_roslyn_discovers_the_frameworks_fixture(cx: &mut TestAppContext) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!("dotnet-ui-frameworks-{}", std::process::id()));
    copy_without_bin(
        Path::new("/Users/matheussantos/Projects/zed-dotnet-plan/fixtures/Frameworks"),
        &root,
    );
    let outcome = real_sweep(cx, &root, &[XUNIT_PROJECT, NUNIT_PROJECT, MSTEST_PROJECT]).await;
    std::fs::remove_dir_all(&root).ok();
    assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
    assert_eq!(
        names_of(&outcome.tests),
        expected_names(FRAMEWORKS_EXPECTED_SOURCE)
    );
}

#[gpui::test]
#[ignore = "starts the real Roslyn language server; needs ROSLYN_LS"]
async fn real_roslyn_discovers_the_testsdemo_fixture(cx: &mut TestAppContext) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!("dotnet-ui-testsdemo-{}", std::process::id()));
    copy_without_bin(
        Path::new("/Users/matheussantos/Projects/zed-dotnet-plan/fixtures/TestsDemo"),
        &root,
    );
    let outcome = real_sweep(cx, &root, &[DEMO_CSPROJ]).await;
    std::fs::remove_dir_all(&root).ok();
    assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
    assert_eq!(
        names_of(&outcome.tests),
        expected_names(include_str!(
            "../../dotnet/fixtures/r4/testsdemo.expected-source-tests.json"
        ))
    );
    assert_eq!(outcome.tests.len(), 6);
}

/// Reads `R4_TARGET` (`/Users/matheussantos/Projects/zed-dotnet-target`) without writing to it.
#[gpui::test]
#[ignore = "starts the real Roslyn language server on the target; needs ROSLYN_LS and R4_TARGET"]
async fn real_roslyn_target_matches_the_listings(cx: &mut TestAppContext) {
    let target = PathBuf::from(std::env::var("R4_TARGET").expect("R4_TARGET is the target"));
    let outcome = real_sweep(
        cx,
        &target,
        &[
            "VendorSmart.Core.Api.UnitTest/VendorSmart.Core.Api.UnitTest.csproj",
            "VendorSmart.Core.Api.IntegrationTest/VendorSmart.Core.Api.IntegrationTest.csproj",
        ],
    )
    .await;
    assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
    let mut listed = std::collections::BTreeSet::new();
    for list in [UNIT_LIST, INTEGRATION_LIST] {
        for test in dotnet::parse_list_tests(list).expect("a real listing") {
            listed.insert(test.fully_qualified_name().expect("every row is qualified"));
        }
    }
    let found: std::collections::BTreeSet<String> = names_of(&outcome.tests).into_iter().collect();
    let only_source: Vec<&String> = found.difference(&listed).collect();
    let only_listed: Vec<&String> = listed.difference(&found).collect();
    println!(
        "discovered {} methods, listed {}; source only: {only_source:?}; listed only: {only_listed:?}",
        found.len(),
        listed.len()
    );
    assert!(only_source.is_empty() && only_listed.is_empty());
    assert_eq!(found.len(), 3490);
}

#[gpui::test]
async fn a_file_removed_during_the_sweep_drops_its_tests(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(unbuilt_scripts(3), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    harness
        .fs
        .remove_file(
            path!("/root/Xunit.Shapes/Plain.cs").as_ref(),
            Default::default(),
        )
        .await
        .unwrap();
    cx.run_until_parked();

    gate.send(()).ok();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);
    assert_eq!(harness.source_state(cx), "done");
    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(
        rows.iter().all(|row| !row.contains("PlainTests")),
        "{rows:?}"
    );
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        1,
        "the sweep asked once, the refresh asks for nothing"
    );
}

#[gpui::test]
async fn the_source_label_and_the_not_built_label_are_drawn(cx: &mut TestAppContext) {
    let listing = without_line(XUNIT_LIST, "PlainTests.Plain_Fact");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![Script::printing(&listing), unbuilt(), unbuilt()],
            CSharp::Server(Replay::frameworks()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(
        harness.source_label(cx).as_deref(),
        Some("from source and build")
    );
    assert!(
        cx.debug_bounds("source-label").is_some(),
        "the label is in the summary strip"
    );
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.filter_editor.update(cx, |editor, cx| {
            editor.set_text("Plain_Fact", window, cx);
        });
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("not-built").is_some(),
        "the leaf row of a test the listing lacks says so"
    );
}

// TEST stage, round 1. The sources and answers below are SYNTHETIC (hand written in the shape of
// the real documentSymbol answers in `frameworks.exchange.json`).

const ADDED_SOURCE: &str = "namespace Xunit.Shapes.Added;\n\npublic class AddedTests\n{\n    [Fact]\n    public void Brand_New() { }\n}\n";

fn added_symbols() -> Value {
    serde_json::json!([{
        "name": "Xunit.Shapes.Added", "kind": 3,
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 6, "character": 1}},
        "selectionRange": {"start": {"line": 0, "character": 10}, "end": {"line": 0, "character": 28}},
        "children": [{
            "name": "AddedTests", "kind": 5,
            "range": {"start": {"line": 2, "character": 0}, "end": {"line": 6, "character": 1}},
            "selectionRange": {"start": {"line": 2, "character": 13}, "end": {"line": 2, "character": 23}},
            "children": [{
                "name": "Brand_New() : void", "kind": 6,
                "range": {"start": {"line": 4, "character": 4}, "end": {"line": 5, "character": 31}},
                "selectionRange": {"start": {"line": 5, "character": 16}, "end": {"line": 5, "character": 25}},
                "children": []
            }]
        }]
    }])
}

async fn rename_plain_fact(harness: &Harness, replay: &Replay) {
    let text = serde_json::to_string(&replay.recorded_symbols(plain_uri()))
        .unwrap()
        .replace("Plain_Fact()", "Renamed_Fact()");
    replay.override_answer(
        "textDocument/documentSymbol",
        plain_uri(),
        serde_json::from_str(&text).unwrap(),
    );
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Plain.cs"),
            format!("{plain}\n").into_bytes(),
        )
        .await;
}

async fn add_new_file(harness: &Harness, replay: &Replay) {
    replay.override_answer(
        "textDocument/documentSymbol",
        "Xunit.Shapes/Added.cs",
        added_symbols(),
    );
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Added.cs"),
            ADDED_SOURCE.as_bytes().to_vec(),
        )
        .await;
}

#[gpui::test]
async fn a_new_test_file_adds_its_tests_after_the_save(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let references = replay.requests_of("textDocument/references");
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);

    add_new_file(&harness, &replay).await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert_eq!(rows.len(), 27, "{rows:?}");
    assert!(rows.contains(&"Xunit.Shapes.Added.AddedTests.Brand_New".to_string()));
    assert_eq!(
        harness.origin_of(XUNIT_PROJECT, "Xunit.Shapes.Added.AddedTests.Brand_New", cx),
        Some(TestOrigin::Source)
    );
    assert_eq!(
        replay.requests_of("textDocument/references"),
        references,
        "the whole sweep is not redone"
    );
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", "Xunit.Shapes/Added.cs"),
        1
    );
}

#[gpui::test]
async fn a_new_method_in_a_known_file_is_added_and_a_deleted_one_is_removed(
    cx: &mut TestAppContext,
) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    // Plain.cs gets one more method and loses another: the text and the answer change together.
    let text = serde_json::to_string(&replay.recorded_symbols(plain_uri())).unwrap();
    let symbols: Value = serde_json::from_str(&text).unwrap();
    let mut symbols = symbols;
    let class = symbols[0]["children"][0]["children"]
        .as_array_mut()
        .expect("the class has members");
    let removed = class.remove(0);
    let removed_name = removed["name"].as_str().unwrap().to_string();
    let mut extra = removed.clone();
    extra["name"] = Value::String("Added_Later() : void".into());
    class.push(extra);
    replay.override_answer("textDocument/documentSymbol", plain_uri(), symbols);
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Xunit.Shapes/Plain.cs"),
            format!("{plain}\n").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(rows.contains(&"Xunit.Shapes.Plain.PlainTests.Added_Later".to_string()));
    let removed_row = format!(
        "Xunit.Shapes.Plain.PlainTests.{}",
        removed_name.split('(').next().unwrap()
    );
    assert!(!rows.contains(&removed_row), "{removed_row} is still there");
    assert_eq!(rows.len(), 26);
}

// Two saves of two different files less than one server round trip apart (a branch switch or a
// save-all): the refresh task is replaced while it waits for the first file's answer, and that
// file must not be lost.
#[gpui::test]
async fn a_save_of_another_file_while_a_file_is_being_read_loses_neither(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;

    rename_plain_fact(&harness, &replay).await;
    let gate = replay.hold("textDocument/documentSymbol");
    cx.run_until_parked();
    // Past the debounce: the refresh has taken Plain.cs and waits for the server's answer.
    harness.advance(Duration::from_millis(800), cx);
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        2,
        "the refresh of Plain.cs is in flight"
    );

    add_new_file(&harness, &replay).await;
    cx.run_until_parked();
    gate.send(()).ok();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(2), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(
        rows.contains(&"Xunit.Shapes.Added.AddedTests.Brand_New".to_string()),
        "the second file is read"
    );
    assert!(
        rows.contains(&"Xunit.Shapes.Plain.PlainTests.Renamed_Fact".to_string()),
        "the first file's rename must not be lost: {rows:?}"
    );
}

#[gpui::test]
async fn refresh_during_the_sweep_replaces_it_and_one_result_applies(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let gate = replay.hold("textDocument/references");
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(unbuilt_scripts(6), CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "discovering");
    let before = harness.generation(cx);

    harness.refresh(cx);
    harness.refresh(cx);
    gate.send(()).ok();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    assert_eq!(harness.source_state(cx), "done");
    assert!(
        harness.generation(cx) > before,
        "each refresh is a new sweep"
    );
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
    assert_eq!(replay.max_in_flight(), 1);
}

// A test project with no test attribute yet (a new project) ends its first sweep `Done` with no
// server; the first test file the user writes starts a sweep.
#[gpui::test]
async fn the_first_test_of_an_empty_test_project_is_picked_up(cx: &mut TestAppContext) {
    let replay = Replay::testsdemo();
    let mut files = testsdemo_files();
    for file in files.iter_mut() {
        if file.0 == "Demo.Tests/SampleTests.cs" {
            file.1 = "namespace Demo.Tests;\n";
        }
    }
    let (harness, cx) = setup_with(
        cx,
        Setup::new(unbuilt_scripts(3))
            .tree(tree_of(&files))
            .csharp(CSharp::Server(replay.clone())),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 0);

    let real = testsdemo_files()
        .into_iter()
        .find(|(path, _)| *path == "Demo.Tests/SampleTests.cs")
        .unwrap()
        .1;
    harness
        .fs
        .insert_file(
            path!("/root/Demo.Tests/SampleTests.cs"),
            real.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(2), cx);
    assert_eq!(harness.rows_of(DEMO_CSPROJ, cx).len(), 6);
}

/// A built xunit project whose listing has every test, read from source too.
async fn frameworks_built_from_source<'a>(
    cx: &'a mut TestAppContext,
    replay: &Replay,
) -> (Harness, &'a mut VisualTestContext) {
    let (harness, cx) = setup_with(
        cx,
        frameworks_setup(
            vec![Script::printing(XUNIT_LIST), unbuilt(), unbuilt()],
            CSharp::Server(replay.clone()),
        ),
    )
    .await;
    harness.open_panel(cx);
    assert_eq!(harness.source_state(cx), "done");
    (harness, cx)
}

#[gpui::test]
async fn a_rename_in_a_built_project_replaces_the_old_row_after_the_save(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_built_from_source(cx, &replay).await;
    let old = "Xunit.Shapes.Plain.PlainTests.Plain_Fact";
    assert_eq!(
        harness.origin_of(XUNIT_PROJECT, old, cx),
        Some(TestOrigin::Both)
    );
    let rows_before = harness.rows_of(XUNIT_PROJECT, cx).len();

    rename_plain_fact(&harness, &replay).await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(
        !rows.contains(&old.to_string()),
        "the old name is gone: {rows:?}"
    );
    assert_eq!(
        harness.origin_of(
            XUNIT_PROJECT,
            "Xunit.Shapes.Plain.PlainTests.Renamed_Fact",
            cx
        ),
        Some(TestOrigin::SourceNotBuilt)
    );
    assert_eq!(rows.len(), rows_before);
}

#[gpui::test]
async fn a_deleted_test_in_a_built_project_leaves_no_row_after_the_save(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_built_from_source(cx, &replay).await;
    let rows_before = harness.rows_of(XUNIT_PROJECT, cx).len();
    harness
        .fs
        .remove_file(
            path!("/root/Xunit.Shapes/Plain.cs").as_ref(),
            Default::default(),
        )
        .await
        .unwrap();
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(
        rows.iter().all(|row| !row.contains("PlainTests.")),
        "{rows:?}"
    );
    assert!(rows.len() < rows_before);
}

#[gpui::test]
async fn a_file_that_is_not_utf8_is_still_read_after_the_save(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    rename_plain_fact(&harness, &replay).await;
    // A Windows-1252 byte in a comment: the file is not valid UTF-8.
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    let mut bytes = format!("{plain}\n// caf").into_bytes();
    bytes.push(0xe9);
    bytes.push(b'\n');
    harness
        .fs
        .insert_file(path!("/root/Xunit.Shapes/Plain.cs"), bytes)
        .await;
    cx.run_until_parked();
    harness.advance(Duration::from_secs(1), cx);

    let rows = harness.rows_of(XUNIT_PROJECT, cx);
    assert!(rows.contains(&"Xunit.Shapes.Plain.PlainTests.Renamed_Fact".to_string()));
}

#[gpui::test]
async fn a_read_that_fails_is_tried_again_and_then_given_up(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let before = replay.requests_for("textDocument/documentSymbol", plain_uri());

    replay.fail("textDocument/documentSymbol", 1);
    rename_plain_fact(&harness, &replay).await;
    cx.run_until_parked();
    for _ in 0..4 {
        harness.advance(Duration::from_secs(1), cx);
    }
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        before + 2,
        "the failed read is repeated once"
    );
    assert!(
        harness
            .rows_of(XUNIT_PROJECT, cx)
            .contains(&"Xunit.Shapes.Plain.PlainTests.Renamed_Fact".to_string())
    );

    replay.fail("textDocument/documentSymbol", 10);
    add_new_file(&harness, &replay).await;
    cx.run_until_parked();
    for _ in 0..10 {
        harness.advance(Duration::from_secs(1), cx);
    }
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", "Xunit.Shapes/Added.cs"),
        3,
        "a read that keeps failing is tried three times and no more"
    );
}

// TEST stage (R4 round 2). SYNTHETIC scenario over the REAL recordings: the NUnit project's
// attribute cannot be resolved (never restored) while the other two projects can.
#[gpui::test]
async fn one_unrestored_project_among_three_leaves_the_others_from_source(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    replay.override_answer(
        "textDocument/definition",
        "NUnit.Shapes/NUnitTests.cs",
        serde_json::json!([]),
    );
    let (harness, cx) = frameworks_from_source(cx, &replay).await;

    assert_eq!(harness.discovery_state(NUNIT_PROJECT, cx), "needs build");
    assert_eq!(harness.discovery_state(XUNIT_PROJECT, cx), "ready");
    assert_eq!(harness.discovery_state(MSTEST_PROJECT, cx), "ready");
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
    assert!(!harness.is_loading(NUNIT_PROJECT, cx));
    assert_eq!(
        harness.tree_source(XUNIT_PROJECT, cx),
        Some(TreeSource::Source)
    );
}

// SYNTHETIC: three saves of one file inside the debounce window are one read of that file.
#[gpui::test]
async fn rapid_saves_of_one_file_are_read_once(cx: &mut TestAppContext) {
    let replay = Replay::frameworks();
    let (harness, cx) = frameworks_from_source(cx, &replay).await;
    let before = replay.requests_for("textDocument/documentSymbol", plain_uri());
    let plain = frameworks_files()
        .into_iter()
        .find(|(path, _)| *path == plain_uri())
        .unwrap()
        .1;
    for extra in 1..=3 {
        harness
            .fs
            .insert_file(
                path!("/root/Xunit.Shapes/Plain.cs"),
                format!("{plain}{}", "\n".repeat(extra)).into_bytes(),
            )
            .await;
        cx.run_until_parked();
        harness.advance(Duration::from_millis(100), cx);
    }
    harness.advance(Duration::from_secs(3), cx);
    assert_eq!(
        replay.requests_for("textDocument/documentSymbol", plain_uri()),
        before + 1,
        "the debounce turns three saves into one read"
    );
    assert_eq!(harness.rows_of(XUNIT_PROJECT, cx).len(), 26);
}
