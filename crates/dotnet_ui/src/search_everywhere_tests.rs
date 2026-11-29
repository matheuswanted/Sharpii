use std::{sync::Arc, time::Duration};

use editor::Editor;
use fs::FakeFs;
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::FakeLanguageServer;
use parking_lot::Mutex;
use picker::{Picker, PickerDelegate as _};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use settings::{KeymapFile, KeymapFileLoadResult};
use util::path;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::search_everywhere::{
    Row, SearchEverywhere, SearchEverywhereDelegate, SearchEverywhereModal, Tab,
};

// Real: zed-dotnet-target/VendorSmart.Core.Vendors/Endpoints/VendorsController.cs (21 endpoints),
// copied from zed-dotnet-plan/design/fixtures/W0/controllers/ into crates/dotnet/fixtures/controllers/.
const VENDORS: &str = include_str!("../../dotnet/fixtures/controllers/VendorsController.cs");
// Real: zed-dotnet-target/VendorCoreApi/Controllers/FilesController.cs (3 endpoints).
const FILES: &str = include_str!("../../dotnet/fixtures/controllers/FilesController.cs");

const GUID: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";

type SearchPicker = Entity<Picker<SearchEverywhereDelegate>>;

/// A symbol the fake language server knows: name, LSP kind, file and zero-based line.
type FakeSymbol = (&'static str, lsp::SymbolKind, &'static str, u32);

struct Harness {
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    server: Option<FakeLanguageServer>,
    _buffer: Option<(
        Entity<language::Buffer>,
        project::lsp_store::OpenLspBufferHandle,
    )>,
}

fn standard_tree() -> serde_json::Value {
    json!({
        "App.slnx": "<Solution><Project Path=\"Api/Api.csproj\" /></Solution>",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "VendorsController.cs": VENDORS,
            "FilesController.cs": FILES,
        },
    })
}

/// Lines of the real fixtures: `VendorsController` is declared on line 20 of VendorsController.cs,
/// `GetVendors` on line 50, `UploadCommand` and its `FileName` on lines 43 and 45 of
/// FilesController.cs, `DownloadFile` on line 34.
fn fixture_symbols() -> Vec<FakeSymbol> {
    let vendors = path!("/root/Api/VendorsController.cs");
    let files = path!("/root/Api/FilesController.cs");
    vec![
        ("VendorsController", lsp::SymbolKind::CLASS, vendors, 19),
        ("GetVendors", lsp::SymbolKind::METHOD, vendors, 49),
        ("FilesController", lsp::SymbolKind::CLASS, files, 9),
        ("UploadCommand", lsp::SymbolKind::CLASS, files, 42),
        ("FileName", lsp::SymbolKind::PROPERTY, files, 44),
        ("DownloadFile", lsp::SymbolKind::METHOD, files, 33),
    ]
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

fn bind_default_keymap(asset: &str, cx: &mut TestAppContext) {
    cx.update(|cx| match KeymapFile::load(asset, cx) {
        KeymapFileLoadResult::Success { key_bindings }
        | KeymapFileLoadResult::SomeFailedToLoad { key_bindings, .. } => cx.bind_keys(key_bindings),
        KeymapFileLoadResult::JsonParseFailure { error } => {
            panic!("keymap does not parse: {error}")
        }
    });
}

/// `capabilities`: what the fake Roslyn says; `None` starts no language server.
async fn setup(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
    capabilities: Option<lsp::ServerCapabilities>,
) -> (Harness, &mut VisualTestContext) {
    let (harness, _, cx) = setup_inner(cx, tree, capabilities, None).await;
    (harness, cx)
}

type NewServers = futures::channel::mpsc::UnboundedReceiver<FakeLanguageServer>;

/// The fake Roslyn is registered but nothing opens a buffer, so it starts only when the picker
/// asks for it. `initialize_after`: how long the fake takes to answer `initialize`.
async fn setup_unstarted(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
    initialize_after: Duration,
) -> (Harness, NewServers, &mut VisualTestContext) {
    let (harness, servers, cx) =
        setup_inner(cx, tree, Some(provides_symbols()), Some(initialize_after)).await;
    (harness, servers.expect("a stream of servers"), cx)
}

/// With `initialize_after` the server is not started here: the stream of new servers is returned.
async fn setup_inner(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
    capabilities: Option<lsp::ServerCapabilities>,
    initialize_after: Option<Duration>,
) -> (Harness, Option<NewServers>, &mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        crate::endpoint_picker::init(cx);
        crate::search_everywhere::init(cx);
    });
    bind_default_keymap(
        include_str!("../../../assets/keymaps/default-macos.json"),
        cx,
    );
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), tree).await;
    let project = Project::test(fs.clone(), [std::path::Path::new(path!("/root"))], cx).await;

    let mut server = None;
    let mut buffer = None;
    let mut unstarted = None;
    if let Some(capabilities) = capabilities {
        let registry = project.read_with(cx, |project, _| project.languages().clone());
        registry.add(csharp_language());
        let slow_capabilities = capabilities.clone();
        let mut servers = registry.register_fake_lsp(
            "CSharp",
            FakeLspAdapter {
                name: "roslyn",
                capabilities,
                initializer: initialize_after.map(|delay| {
                    Box::new(move |server: &mut FakeLanguageServer| {
                        let capabilities = slow_capabilities.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, cx| {
                                let capabilities = capabilities.clone();
                                let executor = cx.background_executor().clone();
                                async move {
                                    executor.timer(delay).await;
                                    Ok(lsp::InitializeResult {
                                        capabilities,
                                        server_info: None,
                                    })
                                }
                            },
                        );
                    }) as Box<dyn Send + Sync + Fn(&mut FakeLanguageServer)>
                }),
                ..FakeLspAdapter::default()
            },
        );
        if initialize_after.is_some() {
            unstarted = Some(servers);
        } else {
            buffer = Some(
                project
                    .update(cx, |project, cx| {
                        project
                            .open_local_buffer_with_lsp(path!("/root/Api/FilesController.cs"), cx)
                    })
                    .await
                    .expect("the buffer opens"),
            );
            use futures::StreamExt as _;
            server = servers.next().await;
        }
    }

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    if let Some(server) = &server {
        server.notify::<ProjectInitializationComplete>(serde_json::Value::Null);
        cx.run_until_parked();
    }
    (
        Harness {
            workspace,
            project,
            server,
            _buffer: buffer,
        },
        unstarted,
        cx,
    )
}

fn provides_symbols() -> lsp::ServerCapabilities {
    lsp::ServerCapabilities {
        workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
        ..Default::default()
    }
}

/// Answers `workspace/symbol` with the symbols whose name contains the query. Every query is
/// recorded; the one named `slow` is answered only after half a second.
fn answer_symbols(
    server: &FakeLanguageServer,
    symbols: Vec<FakeSymbol>,
    slow: Option<&'static str>,
) -> Arc<Mutex<Vec<String>>> {
    let queries = Arc::new(Mutex::new(Vec::new()));
    server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>({
        let queries = queries.clone();
        move |params, cx| {
            let queries = queries.clone();
            let symbols = symbols.clone();
            let executor = cx.background_executor().clone();
            async move {
                queries.lock().push(params.query.clone());
                if slow == Some(params.query.as_str()) {
                    executor.timer(Duration::from_millis(500)).await;
                }
                let needle = params.query.to_lowercase();
                #[allow(deprecated)]
                let found = symbols
                    .iter()
                    .filter(|(name, ..)| {
                        !needle.is_empty() && name.to_lowercase().contains(&needle)
                    })
                    .map(|(name, kind, file, line)| lsp::SymbolInformation {
                        name: name.to_string(),
                        kind: *kind,
                        tags: None,
                        deprecated: None,
                        container_name: None,
                        location: lsp::Location::new(
                            lsp::Uri::from_file_path(file).expect("an absolute path"),
                            lsp::Range::new(
                                lsp::Position::new(*line, 0),
                                lsp::Position::new(*line, 0),
                            ),
                        ),
                    })
                    .collect();
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(found)))
            }
        }
    });
    queries
}

/// The debounce of the pickers does not run on `run_until_parked` alone.
fn settle(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
}

fn open(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> SearchPicker {
    cx.dispatch_action(SearchEverywhere);
    cx.run_until_parked();
    workspace
        .update(cx, |workspace, cx| {
            workspace.active_modal::<SearchEverywhereModal>(cx)
        })
        .expect("Search Everywhere is open")
        .read_with(cx, |modal, _| modal.picker.clone())
}

fn type_query(picker: &SearchPicker, query: &str, cx: &mut VisualTestContext) {
    picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
    settle(cx);
}

fn query_of(picker: &SearchPicker, cx: &mut VisualTestContext) -> String {
    picker.read_with(cx, |picker, cx| picker.query(cx))
}

fn switch_to(picker: &SearchPicker, tab: Tab, cx: &mut VisualTestContext) {
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.tab = tab;
        picker.refresh_placeholder(window, cx);
        picker.refresh(window, cx);
    });
    settle(cx);
}

fn tab_of(picker: &SearchPicker, cx: &mut VisualTestContext) -> Tab {
    picker.read_with(cx, |picker, _| picker.delegate.tab)
}

fn describe(row: &Row) -> String {
    match row {
        Row::Header(title) => format!("# {title}"),
        Row::Endpoint { found, snapshot } => {
            let endpoint = &snapshot.endpoints[found.endpoint].endpoint;
            format!("endpoint {} {}", endpoint.verb, endpoint.route_template)
        }
        Row::Symbol { symbol, .. } => format!("symbol {}", symbol.label.text),
        Row::File(found) => format!("file {}", found.path.as_unix_str()),
        Row::More { tab, count } => format!("more {tab:?} {count}"),
        Row::Notice(text) => format!("notice {text}"),
    }
}

fn rows(picker: &SearchPicker, cx: &mut VisualTestContext) -> Vec<String> {
    picker.read_with(cx, |picker, _| {
        picker.delegate.rows.iter().map(describe).collect()
    })
}

fn headers(picker: &SearchPicker, cx: &mut VisualTestContext) -> Vec<String> {
    rows(picker, cx)
        .into_iter()
        .filter_map(|row| row.strip_prefix("# ").map(str::to_string))
        .collect()
}

fn selected(picker: &SearchPicker, cx: &mut VisualTestContext) -> Option<String> {
    picker.read_with(cx, |picker, _| {
        picker
            .delegate
            .rows
            .get(picker.delegate.selected_index())
            .map(describe)
    })
}

fn labels_of_tabs(picker: &SearchPicker, cx: &mut VisualTestContext) -> Vec<Tab> {
    picker.read_with(cx, |picker, _| picker.delegate.tabs().to_vec())
}

fn active_editor_cursor(
    harness: &Harness,
    cx: &mut VisualTestContext,
) -> Option<(std::path::PathBuf, u32, u32)> {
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

fn modal_is_open(harness: &Harness, cx: &mut VisualTestContext) -> bool {
    harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<SearchEverywhereModal>(cx)
            .is_some()
    })
}

#[gpui::test]
async fn the_action_opens_a_modal_on_the_all_tab_with_every_tab(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    assert_eq!(tab_of(&picker, cx), Tab::All);
    assert_eq!(
        labels_of_tabs(&picker, cx),
        vec![
            Tab::All,
            Tab::Types,
            Tab::Symbols,
            Tab::Files,
            Tab::Endpoints
        ]
    );

    cx.dispatch_action(SearchEverywhere);
    cx.run_until_parked();
    assert!(!modal_is_open(&harness, cx));
}

#[gpui::test]
async fn the_endpoints_tab_is_hidden_without_a_dotnet_root(cx: &mut TestAppContext) {
    let tree = json!({ "notes.txt": "plain workspace", "a.cs": FILES });
    let (harness, cx) = setup(cx, tree, None).await;
    let picker = open(&harness.workspace, cx);
    assert_eq!(
        labels_of_tabs(&picker, cx),
        vec![Tab::All, Tab::Types, Tab::Symbols, Tab::Files]
    );

    // Tab goes around the four tabs and never reaches Endpoints.
    for expected in [Tab::Types, Tab::Symbols, Tab::Files, Tab::All] {
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(tab_of(&picker, cx), expected);
    }
}

#[gpui::test]
async fn tab_and_shift_tab_cycle_the_tabs_and_keep_the_query(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    type_query(&picker, "vendor", cx);

    for expected in [
        Tab::Types,
        Tab::Symbols,
        Tab::Files,
        Tab::Endpoints,
        Tab::All,
    ] {
        cx.simulate_keystrokes("tab");
        settle(cx);
        assert_eq!(tab_of(&picker, cx), expected);
        assert_eq!(query_of(&picker, cx), "vendor");
    }
    cx.simulate_keystrokes("shift-tab");
    settle(cx);
    assert_eq!(tab_of(&picker, cx), Tab::Endpoints);
    assert_eq!(query_of(&picker, cx), "vendor");
    assert!(modal_is_open(&harness, cx));

    // The focus stays in the query box: typing goes there.
    cx.simulate_input("s");
    settle(cx);
    assert_eq!(query_of(&picker, cx), "vendors");
}

#[gpui::test]
async fn the_all_tab_lists_sections_in_order_and_headers_are_not_selectable(
    cx: &mut TestAppContext,
) {
    let (mut harness, cx) = setup(cx, standard_tree(), Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    answer_symbols(&server, fixture_symbols(), None);
    let picker = open(&harness.workspace, cx);
    // The index of endpoints is ready before the query is typed.
    settle(cx);
    type_query(&picker, "vendor", cx);

    assert_eq!(
        headers(&picker, cx),
        vec!["Endpoints", "Types", "Symbols", "Files"]
    );
    let all_rows = rows(&picker, cx);
    // Endpoints are capped at five, with the number of the rest.
    assert_eq!(
        all_rows
            .iter()
            .filter(|row| row.starts_with("endpoint "))
            .count(),
        5
    );
    assert!(
        all_rows
            .iter()
            .any(|row| row.starts_with("more Endpoints "))
    );
    assert!(all_rows.contains(&"symbol VendorsController".to_string()));
    assert!(all_rows.contains(&"symbol GetVendors".to_string()));
    assert!(all_rows.contains(&"file Api/VendorsController.cs".to_string()));
    let position = |prefix: &str| {
        all_rows
            .iter()
            .position(|row| row.starts_with(prefix))
            .expect(prefix)
    };
    assert!(position("# Endpoints") < position("# Types"));
    assert!(position("# Types") < position("# Symbols"));
    assert!(position("# Symbols") < position("# Files"));

    picker.update_in(cx, |picker, window, cx| {
        for (ix, row) in picker.delegate.rows.iter().enumerate() {
            let selectable = !matches!(row, Row::Header(_) | Row::Notice(_));
            assert_eq!(picker.delegate.can_select(ix, window, cx), selectable);
        }
    });
    assert_eq!(
        selected(&picker, cx)
            .as_deref()
            .map(|row| row.split(' ').next().unwrap()),
        Some("endpoint"),
        "{all_rows:?}"
    );
    // Down from the last row of Endpoints skips the "N more" row's neighbours' headers.
    for _ in 0..40 {
        cx.simulate_keystrokes("down");
        let current = selected(&picker, cx).unwrap();
        assert!(!current.starts_with("# "), "{current}");
        assert!(!current.starts_with("notice "), "{current}");
    }
    for _ in 0..40 {
        cx.simulate_keystrokes("up");
        assert!(!selected(&picker, cx).unwrap().starts_with("# "));
    }
}

#[gpui::test]
async fn a_capped_section_ends_with_a_row_that_switches_to_its_tab(cx: &mut TestAppContext) {
    // synthetic: twelve empty C# files and seven classes only to pass the caps.
    let mut tree = standard_tree();
    for number in 1..=12 {
        tree["Api"][format!("Service{number:02}.cs")] = json!("");
    }
    let (mut harness, cx) = setup(cx, tree, Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    let services = path!("/root/Api/Service01.cs");
    let classes: Vec<FakeSymbol> = vec![
        ("ServiceA", lsp::SymbolKind::CLASS, services, 0),
        ("ServiceB", lsp::SymbolKind::CLASS, services, 0),
        ("ServiceC", lsp::SymbolKind::STRUCT, services, 0),
        ("ServiceD", lsp::SymbolKind::INTERFACE, services, 0),
        ("ServiceE", lsp::SymbolKind::ENUM, services, 0),
        ("ServiceF", lsp::SymbolKind::CLASS, services, 0),
        ("ServiceG", lsp::SymbolKind::CLASS, services, 0),
    ];
    answer_symbols(&server, classes, None);
    let picker = open(&harness.workspace, cx);
    type_query(&picker, "service", cx);

    let all_rows = rows(&picker, cx);
    assert_eq!(
        all_rows
            .iter()
            .filter(|row| row.starts_with("symbol "))
            .count(),
        5
    );
    assert_eq!(
        all_rows
            .iter()
            .filter(|row| row.starts_with("file "))
            .count(),
        10
    );
    assert!(all_rows.contains(&"more Types 2".to_string()));
    assert!(all_rows.contains(&"more Files 2".to_string()));

    // Confirming "2 more" on Types switches to the Types tab with the query kept and every row.
    let more_ix = all_rows
        .iter()
        .position(|row| row == "more Types 2")
        .unwrap();
    picker.update_in(cx, |picker, window, cx| {
        picker.set_selected_index(more_ix, None, true, window, cx);
        picker.delegate.confirm(false, window, cx);
    });
    settle(cx);
    assert_eq!(tab_of(&picker, cx), Tab::Types);
    assert_eq!(query_of(&picker, cx), "service");
    let types = rows(&picker, cx);
    assert_eq!(types.len(), 7);
    assert!(types.iter().all(|row| row.starts_with("symbol ")));
}

#[gpui::test]
async fn the_files_tab_matches_and_opens_a_file(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Files, cx);
    type_query(&picker, "filesctrl", cx);

    assert_eq!(rows(&picker, cx), vec!["file Api/FilesController.cs"]);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        active_editor_cursor(&harness, cx).map(|(path, ..)| path),
        Some(std::path::PathBuf::from(path!(
            "/root/Api/FilesController.cs"
        )))
    );
    assert!(!modal_is_open(&harness, cx));
}

#[gpui::test]
async fn an_empty_query_lists_recent_files_on_the_files_and_all_tabs(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let project_path = harness
        .project
        .read_with(cx, |project, cx| {
            project.find_project_path(path!("/root/Api/VendorsController.cs"), cx)
        })
        .expect("inside the project");
    harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        })
        .await
        .expect("the file opens");
    cx.run_until_parked();

    let picker = open(&harness.workspace, cx);
    assert_eq!(
        rows(&picker, cx),
        vec!["# Recent files", "file Api/VendorsController.cs"]
    );
    switch_to(&picker, Tab::Files, cx);
    assert_eq!(rows(&picker, cx), vec!["file Api/VendorsController.cs"]);
    switch_to(&picker, Tab::Symbols, cx);
    assert!(
        rows(&picker, cx)
            .iter()
            .all(|row| row.starts_with("notice "))
    );
}

#[gpui::test]
async fn the_symbols_and_types_tabs_show_what_the_language_server_answers(cx: &mut TestAppContext) {
    let (mut harness, cx) = setup(cx, standard_tree(), Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    answer_symbols(&server, fixture_symbols(), None);
    let picker = open(&harness.workspace, cx);

    switch_to(&picker, Tab::Symbols, cx);
    // Roslyn answers nothing to an empty query.
    assert!(rows(&picker, cx).is_empty());
    type_query(&picker, "file", cx);
    let mut found = rows(&picker, cx);
    found.sort();
    assert_eq!(
        found,
        vec![
            "symbol DownloadFile",
            "symbol FileName",
            "symbol FilesController"
        ]
    );

    switch_to(&picker, Tab::Types, cx);
    assert_eq!(rows(&picker, cx), vec!["symbol FilesController"]);

    // Opening a symbol puts the cursor at it.
    switch_to(&picker, Tab::Symbols, cx);
    type_query(&picker, "getvendors", cx);
    assert_eq!(rows(&picker, cx), vec!["symbol GetVendors"]);
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(
        active_editor_cursor(&harness, cx),
        Some((
            std::path::PathBuf::from(path!("/root/Api/VendorsController.cs")),
            49,
            0
        ))
    );
}

#[gpui::test]
async fn a_late_answer_for_an_old_query_is_dropped_and_typing_sends_one_request(
    cx: &mut TestAppContext,
) {
    let (mut harness, cx) = setup(cx, standard_tree(), Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    let queries = answer_symbols(&server, fixture_symbols(), Some("vendor"));
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Symbols, cx);

    // Keystrokes inside the debounce send nothing.
    for query in ["v", "ve", "ven", "vend", "vendo"] {
        picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert!(queries.lock().is_empty());

    // "vendor" is answered after 500 ms; "file" is typed meanwhile and answered at once.
    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("vendor", window, cx)
    });
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(*queries.lock(), vec!["vendor"]);
    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("file", window, cx)
    });
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(rows(&picker, cx).len(), 3);

    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    let mut found = rows(&picker, cx);
    found.sort();
    assert_eq!(
        found,
        vec![
            "symbol DownloadFile",
            "symbol FileName",
            "symbol FilesController"
        ]
    );
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.symbols_for.as_deref(), Some("file"));
        assert_eq!(picker.delegate.symbol_request, None);
    });
}

#[gpui::test]
async fn a_row_says_the_symbols_are_loading_and_the_selection_stays_when_they_arrive(
    cx: &mut TestAppContext,
) {
    let (mut harness, cx) = setup(cx, standard_tree(), Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    answer_symbols(&server, fixture_symbols(), None);
    let picker = open(&harness.workspace, cx);

    // Files and endpoints are there before the debounce ends; symbols are announced.
    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("vendor", window, cx)
    });
    cx.run_until_parked();
    let before = rows(&picker, cx);
    assert!(before.contains(&"notice Searching symbols...".to_string()));
    assert!(before.contains(&"file Api/VendorsController.cs".to_string()));
    assert!(!before.iter().any(|row| row.starts_with("symbol ")));

    // Select the file row, then let the language server answer.
    let file_ix = before
        .iter()
        .position(|row| row == "file Api/VendorsController.cs")
        .unwrap();
    picker.update_in(cx, |picker, window, cx| {
        picker.set_selected_index(file_ix, None, true, window, cx)
    });
    settle(cx);
    let after = rows(&picker, cx);
    assert!(after.contains(&"symbol VendorsController".to_string()));
    assert!(!after.iter().any(|row| row.starts_with("notice ")));
    assert_ne!(after, before);
    assert_eq!(
        selected(&picker, cx),
        Some("file Api/VendorsController.cs".to_string())
    );
}

#[gpui::test]
async fn the_symbol_tabs_say_when_no_language_server_provides_symbols(cx: &mut TestAppContext) {
    // A server that does not announce workspace symbols, then no server at all.
    let (harness, cx) = setup(
        cx,
        standard_tree(),
        Some(lsp::ServerCapabilities::default()),
    )
    .await;
    let picker = open(&harness.workspace, cx);
    for tab in [Tab::Types, Tab::Symbols] {
        switch_to(&picker, tab, cx);
        assert_eq!(
            rows(&picker, cx),
            vec!["notice No language server in this project provides symbols."]
        );
        type_query(&picker, "vendor", cx);
        assert_eq!(rows(&picker, cx).len(), 1);
        type_query(&picker, "", cx);
    }
    // The All tab stays quiet about it.
    switch_to(&picker, Tab::All, cx);
    type_query(&picker, "vendor", cx);
    assert!(
        !rows(&picker, cx)
            .iter()
            .any(|row| row.starts_with("notice "))
    );
}

#[gpui::test]
async fn no_language_server_at_all_gives_the_same_line(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Symbols, cx);
    assert_eq!(
        rows(&picker, cx),
        vec!["notice No language server in this project provides symbols."]
    );
}

#[gpui::test]
async fn the_endpoints_tab_uses_the_endpoint_matcher_and_opens_the_action(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Endpoints, cx);
    assert_eq!(rows(&picker, cx).len(), 24);

    type_query(
        &picker,
        &format!("GET /api/v1/vendors/{GUID}/management-companies"),
        cx,
    );
    assert_eq!(
        selected(&picker, cx).unwrap().split(' ').nth(1),
        Some("GET")
    );
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    // Line 169 of VendorsController.cs is `GetVendorManagementCompanies`.
    assert_eq!(
        active_editor_cursor(&harness, cx),
        Some((
            std::path::PathBuf::from(path!("/root/Api/VendorsController.cs")),
            168,
            0
        ))
    );
    assert!(!modal_is_open(&harness, cx));
}

#[gpui::test]
async fn escape_closes_the_modal(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let _picker = open(&harness.workspace, cx);
    assert!(modal_is_open(&harness, cx));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!modal_is_open(&harness, cx));
}

#[gpui::test]
async fn shift_twice_opens_it_and_a_capital_letter_does_not(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };

    // Shift pressed, a letter typed with it, shift released: no key was tapped.
    cx.simulate_modifiers_change(shift);
    cx.simulate_keystrokes("shift-a");
    cx.simulate_modifiers_change(Modifiers::default());
    cx.run_until_parked();
    assert!(!modal_is_open(&harness, cx));

    // Shift tapped twice.
    for _ in 0..2 {
        cx.simulate_modifiers_change(shift);
        cx.simulate_modifiers_change(Modifiers::default());
    }
    cx.run_until_parked();
    assert!(modal_is_open(&harness, cx));

    // A single tap followed by a letter types the letter: the pending Shift swallows nothing.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.simulate_modifiers_change(shift);
    cx.simulate_modifiers_change(Modifiers::default());
    cx.simulate_keystrokes("a");
    cx.run_until_parked();
    assert!(!modal_is_open(&harness, cx));
}

#[gpui::test]
async fn capitals_typed_in_the_query_box_reach_it(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let picker = open(&harness.workspace, cx);
    cx.simulate_keystrokes("shift-v");
    cx.simulate_input("endors");
    settle(cx);
    assert_eq!(query_of(&picker, cx), "Vendors");
    assert!(modal_is_open(&harness, cx));
}

#[gpui::test]
fn every_default_keymap_binds_shift_shift_to_the_action(_cx: &mut TestAppContext) {
    for (name, asset) in [
        (
            "macos",
            include_str!("../../../assets/keymaps/default-macos.json"),
        ),
        (
            "linux",
            include_str!("../../../assets/keymaps/default-linux.json"),
        ),
        (
            "windows",
            include_str!("../../../assets/keymaps/default-windows.json"),
        ),
    ] {
        let keymap = KeymapFile::parse(asset).expect("the keymap parses");
        let bound = |context: &str, keystrokes: &str| {
            keymap
                .sections()
                .filter(|section| section.context == context)
                .flat_map(|section| section.bindings())
                .find(|(keys, _)| keys.as_str() == keystrokes)
                .map(|(_, action)| action.to_string())
        };
        assert_eq!(
            bound("Workspace", "shift shift").as_deref(),
            Some("dotnet::SearchEverywhere"),
            "{name}"
        );
        assert_eq!(
            bound("SearchEverywhere > Picker > Editor", "tab").as_deref(),
            Some("dotnet::SearchEverywhereNextTab"),
            "{name}"
        );
        assert_eq!(
            bound("SearchEverywhere > Picker > Editor", "shift-tab").as_deref(),
            Some("dotnet::SearchEverywherePreviousTab"),
            "{name}"
        );
    }
}

#[gpui::test]
async fn the_action_does_nothing_while_another_dialog_is_open(cx: &mut TestAppContext) {
    use crate::solution_edit::{NewSolutionFolderModal, new_solution_folder};

    let (harness, cx) = setup(cx, standard_tree(), None).await;
    let weak_workspace = harness.workspace.downgrade();
    cx.update(|window, cx| {
        new_solution_folder(
            weak_workspace,
            std::path::PathBuf::from("/root/Demo.slnx"),
            None,
            window,
            cx,
        )
    });
    cx.run_until_parked();

    cx.dispatch_action(SearchEverywhere);
    cx.run_until_parked();

    harness.workspace.update(cx, |workspace, cx| {
        assert!(
            workspace
                .active_modal::<NewSolutionFolderModal>(cx)
                .is_some()
        );
        assert!(
            workspace
                .active_modal::<SearchEverywhereModal>(cx)
                .is_none()
        );
    });
}

#[gpui::test]
async fn types_are_not_crowded_out_by_the_members_that_outrank_them(cx: &mut TestAppContext) {
    let (mut harness, cx) = setup(cx, standard_tree(), Some(provides_symbols())).await;
    let server = harness.server.take().expect("a server");
    let vendors = path!("/root/Api/VendorsController.cs");
    let mut symbols = fixture_symbols();
    symbols.push(("VendorInviteService", lsp::SymbolKind::CLASS, vendors, 60));
    // A short exact name outranks the longer type names; the server answers with far more of
    // them than the list keeps.
    symbols.extend((0..150).map(|line| ("Vendor", lsp::SymbolKind::PROPERTY, vendors, 100 + line)));
    answer_symbols(&server, symbols, None);
    let picker = open(&harness.workspace, cx);

    switch_to(&picker, Tab::Types, cx);
    type_query(&picker, "vendor", cx);
    let mut found = rows(&picker, cx);
    found.sort();
    assert_eq!(
        found,
        vec!["symbol VendorInviteService", "symbol VendorsController"]
    );

    switch_to(&picker, Tab::All, cx);
    let all = rows(&picker, cx);
    assert!(
        all.contains(&"symbol VendorInviteService".to_string()),
        "{all:?}"
    );
}

struct ProjectInitializationComplete;

impl lsp::notification::Notification for ProjectInitializationComplete {
    type Params = serde_json::Value;
    const METHOD: &'static str = "workspace/projectInitializationComplete";
}

fn running_servers(harness: &Harness, cx: &mut VisualTestContext) -> usize {
    harness.project.read_with(cx, |project, cx| {
        crate::restore::roslyn_servers(project, cx).len()
    })
}

#[gpui::test]
async fn opening_the_picker_starts_the_server_and_the_query_runs_when_it_loaded(
    cx: &mut TestAppContext,
) {
    use futures::StreamExt as _;
    let (harness, mut servers, cx) =
        setup_unstarted(cx, standard_tree(), Duration::from_secs(2)).await;
    assert_eq!(running_servers(&harness, cx), 0, "no buffer is open");
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Types, cx);
    type_query(&picker, "vendor", cx);
    // The fake has not answered `initialize` yet.
    assert_eq!(
        rows(&picker, cx),
        vec!["notice Starting the C# language server…"]
    );

    let server = servers.next().await.expect("the picker started a server");
    answer_symbols(&server, fixture_symbols(), None);
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(running_servers(&harness, cx), 1);
    assert_eq!(rows(&picker, cx), vec!["notice Loading the solution…"]);
    assert_eq!(query_of(&picker, cx), "vendor");

    server.notify::<ProjectInitializationComplete>(serde_json::Value::Null);
    settle(cx);
    assert_eq!(rows(&picker, cx), vec!["symbol VendorsController"]);
}

#[gpui::test]
async fn the_file_that_started_the_server_closes_once_the_solution_loaded(cx: &mut TestAppContext) {
    use futures::StreamExt as _;
    let (harness, mut servers, cx) =
        setup_unstarted(cx, standard_tree(), Duration::from_secs(2)).await;
    open(&harness.workspace, cx);
    let server = servers.next().await.expect("the picker started a server");
    let opened = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(Mutex::new(Vec::new()));
    server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
        let opened = opened.clone();
        move |params, _| opened.lock().push(params.text_document.uri)
    });
    server.handle_notification::<lsp::notification::DidCloseTextDocument, _>({
        let closed = closed.clone();
        move |params, _| closed.lock().push(params.text_document.uri)
    });
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(opened.lock().len(), 1);
    assert!(closed.lock().is_empty(), "open while the solution loads");

    server.notify::<ProjectInitializationComplete>(serde_json::Value::Null);
    settle(cx);
    assert_eq!(*closed.lock(), *opened.lock());
    assert_eq!(running_servers(&harness, cx), 1, "the server keeps running");
}

#[gpui::test]
async fn the_all_tab_says_what_the_symbol_sections_wait_for(cx: &mut TestAppContext) {
    use futures::StreamExt as _;
    let (harness, mut servers, cx) =
        setup_unstarted(cx, standard_tree(), Duration::from_secs(2)).await;
    let picker = open(&harness.workspace, cx);
    type_query(&picker, "vendor", cx);
    assert!(
        rows(&picker, cx).contains(&"notice Starting the C# language server…".to_string()),
        "{:?}",
        rows(&picker, cx)
    );

    let server = servers.next().await.expect("the picker started a server");
    let queries = answer_symbols(&server, fixture_symbols(), None);
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    assert!(rows(&picker, cx).contains(&"notice Loading the solution…".to_string()));
    assert_eq!(
        *queries.lock(),
        Vec::<String>::new(),
        "an empty answer from a server that is still loading would look final"
    );

    server.notify::<ProjectInitializationComplete>(serde_json::Value::Null);
    settle(cx);
    let after = rows(&picker, cx);
    assert!(
        after.contains(&"symbol VendorsController".to_string()),
        "{after:?}"
    );
    assert!(!after.iter().any(|row| row.starts_with("notice ")));
    assert_eq!(*queries.lock(), vec!["vendor"], "asked once, after loading");
}

#[gpui::test]
async fn a_project_without_a_dotnet_root_starts_nothing(cx: &mut TestAppContext) {
    let tree = json!({ "notes.txt": "plain workspace", "a.cs": FILES });
    let (harness, mut servers, cx) = setup_unstarted(cx, tree, Duration::from_secs(2)).await;
    let picker = open(&harness.workspace, cx);
    switch_to(&picker, Tab::Types, cx);
    assert_eq!(
        rows(&picker, cx),
        vec!["notice No language server in this project provides symbols."]
    );
    assert_eq!(running_servers(&harness, cx), 0);
    assert!(servers.try_recv().is_err(), "no server was started");
}

#[gpui::test]
async fn reopening_the_picker_does_not_start_a_second_server(cx: &mut TestAppContext) {
    use futures::StreamExt as _;
    let (harness, mut servers, cx) =
        setup_unstarted(cx, standard_tree(), Duration::from_secs(2)).await;
    open(&harness.workspace, cx);
    let server = servers.next().await.expect("the picker started a server");
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    server.notify::<ProjectInitializationComplete>(serde_json::Value::Null);
    settle(cx);

    cx.dispatch_action(SearchEverywhere);
    cx.run_until_parked();
    assert!(!modal_is_open(&harness, cx));
    open(&harness.workspace, cx);
    settle(cx);
    assert_eq!(running_servers(&harness, cx), 1);
    assert!(servers.try_recv().is_err(), "no second server was started");
}
