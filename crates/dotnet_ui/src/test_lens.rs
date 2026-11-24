use std::{path::PathBuf, rc::Rc};

use anyhow::{Context as _, Result, anyhow};
use dap::{DapRegistry, debugger_settings::DebuggerSettings};
use dotnet::{
    SourcePosition, SourceSymbol, SourceSymbolKind, TestTarget, nearest_project,
    test_target_in_syntax_tree, test_target_with_row,
};
use editor::{ClientCommandRequest, ContextMenuRequest, CustomContextMenuEntry, Editor};
use gpui::{Action as _, App, AsyncWindowContext, Context, Entity, SharedString, Window};
use language::{Buffer, SymbolKind};
use project::{DocumentSymbol, Project, WorktreeId};
use settings::{DotnetDebugAdapter, Settings as _};
use task::{DebugScenario, SaveStrategy, ShellKind};
use terminal::{TaskStatus, Terminal};
use text::ToOffset as _;
use util::get_system_shell;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::test_panel::{DebugTestAtCursor, RunRequest, RunTestAtCursor, TestPanel};

const TEST_COMMAND: &str = "dotnet.test.run";

/// The debug adapter that the test lens, the launch profiles and the Tests panel start. The one
/// place the setting is read.
pub(crate) fn debug_adapter(cx: &App) -> &'static str {
    match DebuggerSettings::get_global(cx).dotnet_adapter {
        DotnetDebugAdapter::Sharpdbg => "sharpdbg",
        DotnetDebugAdapter::Netcoredbg => "netcoredbg",
    }
}
/// `debug_adapter`, if the debug adapter registry has it and its binary is available on disk.
pub(crate) fn installed_debug_adapter(cx: &mut App) -> Result<&'static str> {
    let adapter = debug_adapter(cx);
    let Some(registered) = DapRegistry::global(cx).adapter(adapter) else {
        return Err(anyhow!("The {adapter} debug adapter is not installed"));
    };
    if adapter == dap_adapters::SharpDbgDebugAdapter::ADAPTER_NAME
        && std::any::Any::type_id(&*registered)
            == std::any::TypeId::of::<dap_adapters::SharpDbgDebugAdapter>()
    {
        let user_binary = project::project_settings::ProjectSettings::get_global(cx)
            .dap
            .get(adapter)
            .and_then(|settings| match &settings.binary {
                project::project_settings::DapBinary::Custom(path) => Some(PathBuf::from(path)),
                project::project_settings::DapBinary::Default => None,
            });
        dap_adapters::sharpdbg_available(user_binary)?;
    }
    Ok(adapter)
}

pub(crate) struct TestLensError;

pub(crate) fn handle_client_command(
    request: &ClientCommandRequest,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if request.command != TEST_COMMAND {
        return false;
    }
    let debug = request
        .arguments
        .first()
        .and_then(|argument| argument.get("attachDebugger"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // The anchor is read now, together with the symbol request, so both describe the buffer as it
    // is at the click, even when it was edited after the lens was fetched.
    let point = text::ToPointUtf16::to_point_utf16(&request.position, request.buffer.read(cx));
    let position = SourcePosition {
        line: point.row,
        character: point.column,
    };
    let project = request.workspace.read(cx).project().clone();
    run_test_at(
        &request.workspace,
        project,
        &request.buffer,
        position,
        debug,
        window,
        cx,
    );
    true
}

/// Runs (or debugs) the test or class at `position` through the Tests panel: the same engine,
/// queue and state as a run started in the panel. The panel need not be open.
pub(crate) fn run_test_at(
    workspace: &Entity<Workspace>,
    project: Entity<Project>,
    buffer: &Entity<Buffer>,
    position: SourcePosition,
    debug: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = workspace.clone();
    let buffer = buffer.clone();
    let symbols = project.update(cx, |project, cx| project.document_symbols(&buffer, cx));
    window
        .spawn(cx, async move |cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.dismiss_toast(&NotificationId::unique::<TestLensError>(), cx);
            });
            let result = async {
                let symbols = symbols.await?;
                run_or_debug(&workspace, &buffer, position, &symbols, debug, cx).await
            }
            .await;
            if let Err(error) = result {
                show_test_error(&workspace, &error, cx);
            }
        })
        .detach();
}

fn show_test_error(
    workspace: &Entity<Workspace>,
    error: &anyhow::Error,
    cx: &mut AsyncWindowContext,
) {
    log::error!("dotnet test lens: {error:#}");
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<TestLensError>(),
                format!("{error:#}"),
            )
            .autohide(),
            cx,
        );
    });
}

/// The `RunTestAtCursor` and `DebugTestAtCursor` actions: the test the cursor of the active editor
/// is in. Called inside an update of the workspace.
pub(crate) fn run_test_at_cursor(
    workspace: &mut Workspace,
    debug: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some((buffer, position)) = cursor_of_active_editor(workspace, cx) else {
        return show_lens_toast(workspace, "There is no test under the cursor", cx);
    };
    let project = workspace.project().clone();
    run_test_at(&cx.entity(), project, &buffer, position, debug, window, cx);
}

/// The `RevealInTestsPanel` action: selects the test under the cursor in the tree.
pub(crate) fn reveal_in_tests_panel(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some((buffer, position)) = cursor_of_active_editor(workspace, cx) else {
        return show_lens_toast(workspace, "There is no test under the cursor", cx);
    };
    let project = workspace.project().clone();
    let symbols = project.update(cx, |project, cx| project.document_symbols(&buffer, cx));
    cx.spawn_in(window, async move |workspace, cx| {
        let result = async {
            let symbols = symbols.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let resolved =
                    resolve_test_run(workspace, buffer.read(cx), position, &symbols, cx)?;
                let should_switch = workspace.project().read(cx).active_worktree_id(cx)
                    != Some(resolved.worktree_id);
                if should_switch {
                    workspace.project().update(cx, |project, cx| {
                        project.set_active_worktree(resolved.worktree_id, cx);
                    });
                }
                let panel = workspace
                    .panel::<TestPanel>(cx)
                    .context("The test explorer is not set up")?;
                let key = resolved.key();
                let found = panel.update(cx, |panel, cx| {
                    if should_switch {
                        panel.sync_active_solution(cx);
                    }
                    panel.reveal(&key, window, cx)
                });
                if found {
                    workspace.focus_panel::<TestPanel>(window, cx);
                } else {
                    show_lens_toast(workspace, "That test is not in the Tests panel yet", cx);
                }
                anyhow::Ok(())
            })?
        }
        .await;
        if let Err(error) = result {
            workspace
                .update(cx, |workspace, cx| {
                    show_lens_toast(workspace, &format!("{error:#}"), cx)
                })
                .ok();
        }
    })
    .detach();
}

fn show_lens_toast(workspace: &mut Workspace, message: &str, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<TestLensError>(),
            message.to_string(),
        )
        .autohide(),
        cx,
    );
}

/// The singleton buffer of the active editor and where its cursor is.
fn cursor_of_active_editor(
    workspace: &Workspace,
    cx: &mut Context<Workspace>,
) -> Option<(Entity<Buffer>, SourcePosition)> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
    let point = editor.update(cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        editor
            .selections
            .newest::<text::PointUtf16>(&snapshot)
            .head()
    });
    Some((
        buffer,
        SourcePosition {
            line: point.row,
            character: point.column,
        },
    ))
}

async fn execute_resolved_test(
    workspace: &Entity<Workspace>,
    resolved: ResolvedTest,
    debug: bool,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    if debug {
        cx.update(|_, cx| installed_debug_adapter(cx))??;
    }
    Workspace::save_for_task(&workspace.downgrade(), SaveStrategy::All, cx).await;
    workspace.update(cx, |workspace, cx| {
        if workspace.project().read(cx).active_worktree_id(cx) != Some(resolved.worktree_id) {
            workspace.project().update(cx, |project, cx| {
                project.set_active_worktree(resolved.worktree_id, cx);
            });
        }
    });
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<TestPanel>(cx))
        .context("The test explorer is not set up")?;
    panel.update_in(cx, |panel, window, cx| {
        panel.sync_active_solution(cx);
        let key = resolved.key();
        panel.note_anchor(resolved.file, resolved.row, key, cx);
        panel.start_run(
            RunRequest::Target {
                project: resolved.project,
                target: resolved.target,
            },
            debug,
            window,
            cx,
        );
    })?;
    Ok(())
}

async fn run_or_debug(
    workspace: &Entity<Workspace>,
    buffer: &Entity<Buffer>,
    position: SourcePosition,
    symbols: &[DocumentSymbol],
    debug: bool,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let resolved = workspace.read_with(cx, |workspace, cx| {
        resolve_test_run(workspace, buffer.read(cx), position, symbols, cx)
    })?;
    execute_resolved_test(workspace, resolved, debug, cx).await
}

fn launch_resolved(
    workspace: &Entity<Workspace>,
    resolved: ResolvedTest,
    debug: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = workspace.clone();
    window
        .spawn(cx, async move |cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.dismiss_toast(&NotificationId::unique::<TestLensError>(), cx);
            });
            if let Err(error) = execute_resolved_test(&workspace, resolved, debug, cx).await {
                show_test_error(&workspace, &error, cx);
            }
        })
        .detach();
}

/// The test a lens stands for and where it is.
#[derive(Debug, Clone)]
struct ResolvedTest {
    target: TestTarget,
    /// The project file relative to the worktree, `/` separators: how the Tests panel names it.
    project: String,
    worktree_id: WorktreeId,
    /// The file the lens is in and the row of the test's name in it.
    file: PathBuf,
    row: u32,
}

impl ResolvedTest {
    /// The row of the Tests panel's tree this test is.
    fn key(&self) -> dotnet::TestRowKey {
        dotnet::TestRowKey::Node {
            project: self.project.clone(),
            kind: match self.target {
                TestTarget::Method { .. } => dotnet::NodeKind::Method,
                TestTarget::Class { .. } => dotnet::NodeKind::Class,
            },
            qualified_name: self.target.fully_qualified_name().to_string(),
        }
    }
}

fn find_project_for_buffer(
    project: &Entity<Project>,
    buffer: &Buffer,
    cx: &App,
) -> Result<(String, WorktreeId, PathBuf)> {
    let file = buffer.file().context("The buffer has no file")?;
    let worktree_id = file.worktree_id(cx);
    let worktree = project
        .read(cx)
        .worktree_for_id(worktree_id, cx)
        .context("The file is outside every worktree")?;
    let snapshot = worktree.read(cx).snapshot();
    let project_paths: Vec<&str> = snapshot
        .entries(false, 0)
        .filter(|entry| entry.is_file() && entry.path.extension() == Some("csproj"))
        .map(|entry| entry.path.as_unix_str())
        .collect();
    let file_path = file.path().as_unix_str();
    let project_path = nearest_project(file_path, &project_paths)
        .with_context(|| format!("No .csproj found above {file_path}"))?;
    Ok((
        project_path.to_string(),
        worktree_id,
        snapshot.abs_path().join(file_path),
    ))
}

fn resolve_test_run(
    workspace: &Workspace,
    buffer: &Buffer,
    position: SourcePosition,
    symbols: &[DocumentSymbol],
    cx: &App,
) -> Result<ResolvedTest> {
    let symbols: Vec<SourceSymbol> = symbols.iter().map(source_symbol).collect();
    let (target, row) =
        test_target_with_row(&symbols, position).context("No test found at this code lens")?;
    let (project, worktree_id, file) = find_project_for_buffer(workspace.project(), buffer, cx)?;
    Ok(ResolvedTest {
        target,
        project,
        worktree_id,
        file,
        row,
    })
}

/// Contributes `Run Test` / `Debug Test` (inside a test method) or `Run All Tests` / `Debug All
/// Tests` (inside a test class outside any test method) to C# editor right-click menus.
pub(crate) fn context_menu_entries(
    request: &ContextMenuRequest<'_>,
    cx: &App,
) -> Vec<CustomContextMenuEntry> {
    let Some(workspace) = request.workspace else {
        return Vec::new();
    };
    let buffer = request.buffer.read(cx);
    if !buffer
        .language()
        .is_some_and(|language| language.name().as_ref() == editor::CSHARP_LANGUAGE_NAME)
    {
        return Vec::new();
    }
    let snapshot = buffer.snapshot();
    if snapshot.is_empty() {
        return Vec::new();
    }
    let offset = request.position.to_offset(&snapshot);
    let lookup_offset = offset.min(snapshot.len().saturating_sub(1));
    let Some(layer) = snapshot.syntax_layer_at(lookup_offset) else {
        return Vec::new();
    };
    if layer.language.name().as_ref() != editor::CSHARP_LANGUAGE_NAME {
        return Vec::new();
    }

    let extra_test_rows: Vec<u32> = request
        .code_lens_commands
        .iter()
        .filter(|(command, _)| command.as_ref() == TEST_COMMAND)
        .map(|(_, row)| *row)
        .collect();
    let panel = workspace.read(cx).panel::<TestPanel>(cx);
    let discovered_spellings = panel
        .as_ref()
        .map(|panel| panel.read(cx).discovered_attribute_spellings().to_vec())
        .unwrap_or_default();
    let extra_attributes: Vec<&str> = discovered_spellings.iter().map(String::as_str).collect();

    let source = snapshot.text();
    let Some(source_target) = test_target_in_syntax_tree(
        layer.node(),
        &source,
        offset,
        &extra_attributes,
        &extra_test_rows,
    ) else {
        return Vec::new();
    };
    let Ok((project, worktree_id, file)) = find_project_for_buffer(request.project, buffer, cx)
    else {
        return Vec::new();
    };

    let (run_label, debug_label) = match source_target.target {
        TestTarget::Method { .. } => ("Run Test", "Debug Test"),
        TestTarget::Class { .. } => ("Run All Tests", "Debug All Tests"),
    };
    let resolved = ResolvedTest {
        target: source_target.target,
        project,
        worktree_id,
        file,
        row: source_target.row,
    };

    let make_entry = |label: &'static str, action: Box<dyn gpui::Action>, debug: bool| {
        let workspace = workspace.clone();
        let resolved = resolved.clone();
        CustomContextMenuEntry {
            label: label.into(),
            action: Some(action),
            handler: Rc::new(move |window, cx| {
                launch_resolved(&workspace, resolved.clone(), debug, window, cx);
            }),
        }
    };

    vec![
        make_entry(run_label, RunTestAtCursor.boxed_clone(), false),
        make_entry(debug_label, DebugTestAtCursor.boxed_clone(), true),
    ]
}

/// The kind of the shell that will run a task: the remote shell for a remote project, else the
/// system shell, as `TerminalPanel::spawn_task` picks it for a task with `Shell::System`.
pub(crate) fn task_shell_kind(workspace: &Workspace, cx: &App) -> ShellKind {
    let project = workspace.project().read(cx);
    let shell = project
        .remote_client()
        .and_then(|remote_client| remote_client.read(cx).shell())
        .unwrap_or_else(get_system_shell);
    ShellKind::new(&shell, project.path_style(cx).is_windows())
}

/// Tasks are run as `<shell> -c "<args joined with spaces>"`, so each argument is quoted for that
/// shell here; the filter holds `|` and a generic class name holds a backtick.
pub(crate) fn quote_arguments(arguments: Vec<String>, shell_kind: ShellKind) -> Vec<String> {
    arguments
        .into_iter()
        .map(|argument| match shell_kind.try_quote(&argument) {
            Some(quoted) => quoted.into_owned(),
            None => argument,
        })
        .collect()
}

/// Attaches `adapter` to a running test host.
pub(crate) fn attach_scenario(
    adapter: &'static str,
    label: &str,
    process_id: u32,
) -> DebugScenario {
    DebugScenario {
        adapter: SharedString::new_static(adapter),
        label: format!("{label} (pid {process_id})").into(),
        build: None,
        config: serde_json::json!({ "request": "attach", "processId": process_id }),
        tcp_connection: None,
    }
}

pub(crate) fn task_is_running(terminal: &Terminal) -> bool {
    terminal
        .task()
        .is_some_and(|task| task.status == TaskStatus::Running)
}

fn source_symbol(symbol: &DocumentSymbol) -> SourceSymbol {
    SourceSymbol {
        name: symbol.name.clone(),
        kind: source_symbol_kind(symbol.kind),
        start: source_position(symbol.range.start.0),
        end: source_position(symbol.range.end.0),
        selection_start: source_position(symbol.selection_range.start.0),
        children: symbol.children.iter().map(source_symbol).collect(),
    }
}

pub(crate) fn source_symbol_kind(kind: SymbolKind) -> SourceSymbolKind {
    match kind {
        SymbolKind::Namespace => SourceSymbolKind::Namespace,
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::Interface => SourceSymbolKind::Type,
        SymbolKind::Method => SourceSymbolKind::Method,
        _ => SourceSymbolKind::Other,
    }
}

fn source_position(point: text::PointUtf16) -> SourcePosition {
    SourcePosition {
        line: point.row,
        character: point.column,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures::StreamExt as _;
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::{FakeFs, Project};
    use serde_json::json;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    use super::*;
    use crate::test_support::{AdapterStandIn, RecordingDebuggerProvider, select_dotnet_adapter};

    // Real: Roslyn LS 5.14 answers for VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs
    // (tests code lens on) and the file itself. The two JSON files are the copies in
    // crates/dotnet/fixtures (source: zed-dotnet-plan/design/fixtures/W1/); the .cs is
    // zed-dotnet-plan/design/fixtures/W1/sources/PhoneNumberUtilsTest.cs.
    const PHONE_SOURCE: &str = include_str!("../fixtures/PhoneNumberUtilsTest.cs");
    const PHONE_SYMBOLS: &str =
        include_str!("../../dotnet/fixtures/symbols.PhoneNumberUtilsTest.json");
    const PHONE_LENSES: &str =
        include_str!("../../dotnet/fixtures/codelens.PhoneNumberUtilsTest.json");

    struct Harness {
        workspace: Entity<Workspace>,
        buffer: Entity<Buffer>,
        debug_scenarios: std::rc::Rc<std::cell::RefCell<Vec<DebugScenario>>>,
    }

    /// A worktree with a test project, an unrelated project and a loose file; `opened` is the file
    /// shown, `symbols` what the language server answers to `documentSymbol`. There is no Tests
    /// panel: only what the lens does before it reaches the panel is exercised here.
    async fn setup<'a>(
        cx: &'a mut TestAppContext,
        opened: &str,
        symbols: &str,
    ) -> (Harness, &'a mut VisualTestContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "Tests": {
                    "Tests.csproj": "<Project />",
                    "Utils": { "PhoneNumberUtilsTest.cs": PHONE_SOURCE },
                },
                "Other": { "Other.csproj": "<Project />" },
                "Loose": { "Loose.cs": PHONE_SOURCE },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let symbols = Arc::new(Mutex::new(symbols.to_string()));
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
        let mut fake_servers = language_registry.register_fake_lsp(
            "CSharp",
            FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    document_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                initializer: Some(Box::new({
                    let symbols = symbols.clone();
                    move |server| {
                        let symbols = symbols.clone();
                        server.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(
                            move |_, _| {
                                let symbols = symbols
                                    .lock()
                                    .expect("the symbols lock is not poisoned")
                                    .clone();
                                async move {
                                    let nested: Vec<lsp::DocumentSymbol> =
                                        serde_json::from_str(&symbols)?;
                                    Ok(Some(lsp::DocumentSymbolResponse::Nested(nested)))
                                }
                            },
                        );
                    }
                })),
                ..FakeLspAdapter::default()
            },
        );

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let debug_scenarios = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        workspace.update(cx, |workspace, _| {
            workspace.set_debugger_provider(RecordingDebuggerProvider {
                scenarios: debug_scenarios.clone(),
                ..RecordingDebuggerProvider::default()
            });
        });

        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(
                    std::path::Path::new(path!("/root")).join(opened),
                    cx,
                )
            })
            .await
            .expect("the file opens");
        fake_servers.next().await;
        cx.run_until_parked();

        (
            Harness {
                workspace,
                buffer,
                debug_scenarios,
            },
            cx,
        )
    }

    /// The `arguments` and the position of the `nth` lens with `title` in the real answer.
    fn lens(title: &str, nth: usize) -> (Vec<serde_json::Value>, text::PointUtf16) {
        let lenses: serde_json::Value =
            serde_json::from_str(PHONE_LENSES).expect("the fixture is JSON");
        let lens = lenses
            .as_array()
            .and_then(|lenses| {
                lenses
                    .iter()
                    .filter(|lens| lens["command"]["title"] == title)
                    .nth(nth)
            })
            .expect("the fixture has the lens");
        let arguments = lens["command"]["arguments"]
            .as_array()
            .cloned()
            .expect("arguments");
        let start = &lens["range"]["start"];
        let point = text::PointUtf16::new(
            start["line"].as_u64().expect("line") as u32,
            start["character"].as_u64().expect("character") as u32,
        );
        (arguments, point)
    }

    fn click(
        harness: &Harness,
        command: &str,
        arguments: &[serde_json::Value],
        point: text::PointUtf16,
        cx: &mut VisualTestContext,
    ) -> bool {
        let position = harness
            .buffer
            .read_with(cx, |buffer, _| buffer.anchor_before(point));
        let request = ClientCommandRequest {
            command,
            arguments,
            buffer: harness.buffer.clone(),
            position,
            workspace: harness.workspace.clone(),
        };
        let claimed = cx.update(|window, cx| handle_client_command(&request, window, cx));
        cx.run_until_parked();
        claimed
    }

    fn toast_shown(harness: &Harness, cx: &mut VisualTestContext) -> bool {
        crate::test_support::toast_shown(
            &harness.workspace,
            &NotificationId::unique::<TestLensError>(),
            cx,
        )
    }

    #[gpui::test]
    async fn unrelated_commands_are_not_claimed(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (_, point) = lens("Run Test", 0);

        let claimed = click(&harness, "editor.action.showReferences", &[], point, cx);

        assert!(!claimed);
        assert!(!toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn the_lens_resolves_its_test_project_file_and_row(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (_, point) = lens("Run Test", 3);
        let symbols = document_symbols(&harness, cx).await;

        let resolved = harness.workspace.read_with(cx, |workspace, cx| {
            resolve_test_run(
                workspace,
                harness.buffer.read(cx),
                SourcePosition {
                    line: point.row,
                    character: point.column,
                },
                &symbols,
                cx,
            )
            .expect("the lens is a test")
        });

        assert_eq!(resolved.project, "Tests/Tests.csproj");
        assert_eq!(
            resolved.file,
            PathBuf::from(path!("/root/Tests/Utils/PhoneNumberUtilsTest.cs"))
        );
        assert_eq!(
            resolved.row, point.row,
            "the lens sits on the row of the test's name"
        );
        assert_eq!(
            resolved.target,
            TestTarget::Method {
                fully_qualified_name: "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue".to_string()
            }
        );
        let class_key = {
            let (_, class_point) = lens("Run All Tests", 0);
            harness.workspace.read_with(cx, |workspace, cx| {
                resolve_test_run(
                    workspace,
                    harness.buffer.read(cx),
                    SourcePosition {
                        line: class_point.row,
                        character: class_point.column,
                    },
                    &symbols,
                    cx,
                )
                .expect("the class lens")
                .key()
            })
        };
        assert!(matches!(
            class_key,
            dotnet::TestRowKey::Node {
                kind: dotnet::NodeKind::Class,
                ..
            }
        ));
    }

    #[gpui::test]
    async fn no_project_file_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Loose/Loose.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 0);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(toast_shown(&harness, cx));
        let symbols = document_symbols(&harness, cx).await;
        let error = harness.workspace.read_with(cx, |workspace, cx| {
            resolve_test_run(
                workspace,
                harness.buffer.read(cx),
                SourcePosition {
                    line: 15,
                    character: 16,
                },
                &symbols,
                cx,
            )
            .expect_err("no project file above the file")
        });
        assert_eq!(error.to_string(), "No .csproj found above Loose/Loose.cs");
    }

    async fn document_symbols(
        harness: &Harness,
        cx: &mut VisualTestContext,
    ) -> Vec<DocumentSymbol> {
        let project = harness
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        project
            .update(cx, |project, cx| {
                project.document_symbols(&harness.buffer, cx)
            })
            .await
            .expect("the server answers")
    }

    #[gpui::test]
    async fn no_symbol_at_the_lens_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", "[]").await;
        let (arguments, point) = lens("Run Test", 0);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(toast_shown(&harness, cx));
        let symbols = document_symbols(&harness, cx).await;
        assert!(symbols.is_empty());
        let error = harness.workspace.read_with(cx, |workspace, cx| {
            resolve_test_run(
                workspace,
                harness.buffer.read(cx),
                SourcePosition {
                    line: 15,
                    character: 16,
                },
                &symbols,
                cx,
            )
            .expect_err("no symbols")
        });
        assert_eq!(error.to_string(), "No test found at this code lens");
    }

    // The server answers documentSymbol with something that is not a symbol
    // list (a failed request), for a real lens of the real file.
    #[gpui::test]
    async fn a_failing_symbol_request_shows_a_toast_and_runs_nothing(cx: &mut TestAppContext) {
        let (harness, cx) = setup(
            cx,
            "Tests/Utils/PhoneNumberUtilsTest.cs",
            "this is not a symbol list",
        )
        .await;
        let (arguments, point) = lens("Run All Tests", 0);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(harness.debug_scenarios.borrow().is_empty());
        assert!(toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn the_error_toast_hides_itself_and_a_new_click_dismisses_it(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 3);
        let outside_every_type = text::PointUtf16::new(0, 3);

        assert!(click(
            &harness,
            TEST_COMMAND,
            &arguments,
            outside_every_type,
            cx
        ));
        assert!(toast_shown(&harness, cx));
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(6));
        cx.run_until_parked();
        assert!(!toast_shown(&harness, cx), "the toast hides itself");

        assert!(click(
            &harness,
            TEST_COMMAND,
            &arguments,
            outside_every_type,
            cx
        ));
        assert!(toast_shown(&harness, cx));
        // This workspace has no Tests panel, so the click that finds its test ends in the toast
        // about the panel; the toast of the failed click was dismissed first.
        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));
        assert!(toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn a_lens_without_a_tests_panel_says_so(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 3);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(toast_shown(&harness, cx));
        assert!(harness.debug_scenarios.borrow().is_empty());
    }

    #[gpui::test]
    async fn debug_without_the_adapter_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Debug Test", 3);
        assert_eq!(arguments[0]["attachDebugger"], json!(true));

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(harness.debug_scenarios.borrow().is_empty());
        assert!(toast_shown(&harness, cx));
    }

    fn install_both_adapters(cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
            DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("netcoredbg")));
        });
    }

    #[gpui::test]
    async fn debug_uses_sharpdbg_by_default(cx: &mut TestAppContext) {
        let (_harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        install_both_adapters(cx);

        let adapter = cx.update(|_, cx| installed_debug_adapter(cx));

        assert_eq!(adapter.expect("an adapter is installed"), "sharpdbg");
    }

    #[gpui::test]
    async fn debug_uses_netcoredbg_when_the_setting_selects_it(cx: &mut TestAppContext) {
        let (_harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        install_both_adapters(cx);
        cx.update(|_, cx| select_dotnet_adapter(DotnetDebugAdapter::Netcoredbg, cx));

        let adapter = cx.update(|_, cx| installed_debug_adapter(cx));

        assert_eq!(adapter.expect("an adapter is installed"), "netcoredbg");
    }

    #[gpui::test]
    async fn the_selected_adapter_must_be_installed(cx: &mut TestAppContext) {
        let (_harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        cx.update(|_, cx| {
            DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("netcoredbg")))
        });

        let error = cx.update(|_, cx| installed_debug_adapter(cx));

        let message = error
            .expect_err("sharpdbg is selected and missing")
            .to_string();
        assert!(message.contains("sharpdbg"), "{message}");
    }

    #[gpui::test]
    async fn a_lens_outside_every_type_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;

        assert!(click(
            &harness,
            TEST_COMMAND,
            &[json!({ "attachDebugger": false })],
            text::PointUtf16::new(0, 3),
            cx
        ));

        assert!(toast_shown(&harness, cx));
    }
}
