use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use dap::{DapRegistry, debugger_settings::DebuggerSettings};
use dotnet::{
    SourcePosition, SourceSymbol, SourceSymbolKind, TestTarget, nearest_project, process_ids,
    test_arguments, test_target_at,
};
use editor::ClientCommandRequest;
use gpui::{App, AsyncWindowContext, Entity, SharedString, Window};
use language::{Buffer, SymbolKind};
use project::{DocumentSymbol, TaskSourceKind, WorktreeId};
use settings::{DotnetDebugAdapter, Settings as _};
use task::{DebugScenario, SaveStrategy, ShellKind, TaskContext, TaskTemplate};
use terminal::{TaskStatus, Terminal};
use terminal_view::terminal_panel::TerminalPanel;
use util::get_system_shell;
use workspace::{Toast, Workspace, notifications::NotificationId};

const TEST_COMMAND: &str = "dotnet.test.run";

/// The debug adapter that the test lens, the launch profiles and the Tests panel start. The one
/// place the setting is read.
pub(crate) fn debug_adapter(cx: &App) -> &'static str {
    match DebuggerSettings::get_global(cx).dotnet_adapter {
        DotnetDebugAdapter::Sharpdbg => "sharpdbg",
        DotnetDebugAdapter::Netcoredbg => "netcoredbg",
    }
}
/// `debug_adapter`, if the debug adapter registry has it.
fn installed_debug_adapter(cx: &mut App) -> Result<&'static str> {
    let adapter = debug_adapter(cx);
    if DapRegistry::global(cx).adapter(adapter).is_none() {
        return Err(anyhow!("The {adapter} debug adapter is not installed"));
    }
    Ok(adapter)
}

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const SESSION_ENDED_GRACE: Duration = Duration::from_secs(1);
const RECENT_LINES: usize = 100;

struct TestLensError;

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
    let workspace = request.workspace.clone();
    let buffer = request.buffer.clone();
    // The anchor is read now, together with the symbol request, so both describe the buffer as it
    // is at the click, even when it was edited after the lens was fetched.
    let point = text::ToPointUtf16::to_point_utf16(&request.position, buffer.read(cx));
    let position = SourcePosition {
        line: point.row,
        character: point.column,
    };
    let project = workspace.read(cx).project().clone();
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
        })
        .detach();
    true
}

async fn run_or_debug(
    workspace: &Entity<Workspace>,
    buffer: &Entity<Buffer>,
    position: SourcePosition,
    symbols: &[DocumentSymbol],
    debug: bool,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let (target, project_file, worktree_id) = workspace.read_with(cx, |workspace, cx| {
        resolve_test_run(workspace, buffer.read(cx), position, symbols, cx)
    })?;
    let shell_kind = workspace.read_with(cx, |workspace, cx| task_shell_kind(workspace, cx));

    let template = test_task_template(&target, &project_file, debug, shell_kind);
    let source_kind = TaskSourceKind::AbsPath {
        id_base: "dotnet-test-lens".into(),
        abs_path: project_file,
    };
    let resolved = template
        .resolve_task(&source_kind.to_id_base(), &TaskContext::default())
        .context("Could not resolve the test task")?;

    if !debug {
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(source_kind, resolved, false, window, cx);
        })?;
        return Ok(());
    }

    let adapter = cx.update(|_, cx| installed_debug_adapter(cx))??;
    Workspace::save_for_task(&workspace.downgrade(), SaveStrategy::All, cx).await;
    let terminal_panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))
        .context("The terminal panel is not available")?;
    let terminal = terminal_panel
        .update_in(cx, |panel, window, cx| {
            panel.spawn_task(&resolved.resolved, window, cx)
        })?
        .await?;
    attach_to_test_hosts(
        adapter,
        &terminal,
        workspace,
        &target.short_name(),
        buffer,
        worktree_id,
        cx,
    )
    .await
}

/// The test a lens stands for, the project file that builds it, and the worktree of the file.
fn resolve_test_run(
    workspace: &Workspace,
    buffer: &Buffer,
    position: SourcePosition,
    symbols: &[DocumentSymbol],
    cx: &App,
) -> Result<(TestTarget, PathBuf, WorktreeId)> {
    let symbols: Vec<SourceSymbol> = symbols.iter().map(source_symbol).collect();
    let target = test_target_at(&symbols, position).context("No test found at this code lens")?;

    let file = buffer.file().context("The buffer has no file")?;
    let worktree_id = file.worktree_id(cx);
    let worktree = workspace
        .project()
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
    Ok((target, snapshot.abs_path().join(project_path), worktree_id))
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

fn test_task_template(
    target: &TestTarget,
    project_file: &Path,
    debug: bool,
    shell_kind: ShellKind,
) -> TaskTemplate {
    let arguments = quote_arguments(
        test_arguments(&project_file.to_string_lossy(), target, debug),
        shell_kind,
    );
    TaskTemplate {
        label: format!(
            "{} {}",
            if debug { "Debug" } else { "Run" },
            target.short_name()
        ),
        command: "dotnet".to_string(),
        args: arguments,
        env: if debug {
            HashMap::from_iter([("VSTEST_HOST_DEBUG".to_string(), "1".to_string())])
        } else {
            HashMap::default()
        },
        cwd: project_file
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned()),
        save: SaveStrategy::All,
        ..TaskTemplate::default()
    }
}

/// `VSTEST_HOST_DEBUG=1` makes each test host print its process id and wait. This reads the end of
/// the terminal's text until the task ends and starts one attach session per id. If every session
/// it started has ended while the task still runs, the host is left waiting: that is reported.
async fn attach_to_test_hosts(
    adapter: &'static str,
    terminal: &gpui::WeakEntity<Terminal>,
    workspace: &Entity<Workspace>,
    label: &str,
    buffer: &Entity<Buffer>,
    worktree_id: WorktreeId,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let mut attached: Vec<u32> = Vec::new();
    let sessions_before = live_debug_sessions(workspace, cx);
    let mut sessions_started: Vec<u32> = Vec::new();
    loop {
        let Some(terminal) = terminal.upgrade() else {
            return Ok(());
        };
        let (recent_output, running) = terminal.read_with(cx, |terminal, _| {
            (
                terminal.last_n_non_empty_lines(RECENT_LINES).join("\n"),
                task_is_running(terminal),
            )
        });
        for process_id in process_ids(&recent_output) {
            if attached.contains(&process_id) {
                continue;
            }
            attached.push(process_id);
            let scenario = attach_scenario(adapter, label, process_id);
            let buffer = buffer.clone();
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.start_debug_session(
                    scenario,
                    TaskContext::default().into(),
                    Some(buffer),
                    Some(worktree_id),
                    window,
                    cx,
                );
            })?;
        }
        if !running {
            break;
        }
        if !attached.is_empty() {
            let live = live_debug_sessions(workspace, cx);
            if debug_sessions_ended(&sessions_before, &mut sessions_started, &live) {
                cx.background_executor().timer(SESSION_ENDED_GRACE).await;
                if terminal.read_with(cx, |terminal, _| task_is_running(terminal)) {
                    return Err(anyhow!(
                        "The debug session ended, but the test host may still be waiting for a debugger. Check the terminal tab, stop the run and try Debug again."
                    ));
                }
                break;
            }
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    if attached.is_empty() {
        return Err(anyhow!(
            "No debugger was attached: the test run ended before a test host started. See the terminal for the build or test output."
        ));
    }
    Ok(())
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

/// Ids of the debug sessions of the workspace's project that have not terminated.
fn live_debug_sessions(workspace: &Entity<Workspace>, cx: &AsyncWindowContext) -> HashSet<u32> {
    workspace.read_with(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .dap_store()
            .read(cx)
            .sessions()
            .map(|session| session.read(cx))
            .filter(|session| !session.is_terminated())
            .map(|session| session.session_id().0)
            .collect::<HashSet<u32>>()
    })
}

/// Remembers in `started` the sessions that appeared since `before`; true once there is at least
/// one and none of them is live any more.
fn debug_sessions_ended(
    before: &HashSet<u32>,
    started: &mut Vec<u32>,
    live: &HashSet<u32>,
) -> bool {
    for id in live {
        if !before.contains(id) && !started.contains(id) {
            started.push(*id);
        }
    }
    !started.is_empty() && started.iter().all(|id| !live.contains(id))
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
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Arc, Mutex},
    };

    use futures::StreamExt as _;
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::{FakeFs, Project};
    use serde_json::json;
    use task::{DebugScenario, SpawnInTerminal};
    use util::{path, paths::PathStyle};
    use workspace::{AppState, MultiWorkspace};

    use super::*;
    use crate::test_support::{
        AdapterStandIn, RecordingDebuggerProvider, RecordingTerminalProvider, argv_through_shell,
        select_dotnet_adapter,
    };

    // Real: Roslyn LS 5.14 answers for VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs
    // (tests code lens on) and the file itself. The two JSON files are the copies in
    // crates/dotnet/fixtures (source: zed-dotnet-plan/design/fixtures/W1/); the .cs is
    // zed-dotnet-plan/design/fixtures/W1/sources/PhoneNumberUtilsTest.cs.
    const PHONE_SOURCE: &str = include_str!("../fixtures/PhoneNumberUtilsTest.cs");
    const PHONE_SYMBOLS: &str =
        include_str!("../../dotnet/fixtures/symbols.PhoneNumberUtilsTest.json");
    const PHONE_LENSES: &str =
        include_str!("../../dotnet/fixtures/codelens.PhoneNumberUtilsTest.json");
    // Real: `VSTEST_HOST_DEBUG=1 dotnet test ...` stdout through a pipe; the copy in
    // crates/dotnet/fixtures, source zed-dotnet-plan/design/fixtures/W1/vstest-host-debug.nobuild.pipe.txt
    const PIPE_OUTPUT: &str =
        include_str!("../../dotnet/fixtures/vstest-host-debug.nobuild.pipe.txt");

    const FILE_PREFIX: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest";
    const IDEMPOTENT_TEST: &str = "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue";

    struct Harness {
        workspace: Entity<Workspace>,
        buffer: Entity<Buffer>,
        spawned: Rc<RefCell<Vec<SpawnInTerminal>>>,
        debug_scenarios: Rc<RefCell<Vec<DebugScenario>>>,
        symbols: Arc<Mutex<String>>,
    }

    /// A worktree with a test project, an unrelated project and a loose file; `opened` is the file
    /// shown, `symbols` what the language server answers to `documentSymbol`.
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
        let spawned = Rc::new(RefCell::new(Vec::new()));
        let debug_scenarios = Rc::new(RefCell::new(Vec::new()));
        workspace.update(cx, |workspace, _| {
            workspace.set_terminal_provider(RecordingTerminalProvider(spawned.clone()));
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
                spawned,
                debug_scenarios,
                symbols,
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

    #[cfg(unix)]
    fn resolved_task(
        target: &TestTarget,
        project_file: &Path,
        debug: bool,
        shell: &str,
    ) -> SpawnInTerminal {
        test_task_template(target, project_file, debug, ShellKind::new(shell, false))
            .resolve_task("dotnet-test-lens", &TaskContext::default())
            .expect("the template resolves")
            .resolved
    }

    #[cfg(unix)]
    fn installed_posix_shells() -> Vec<&'static str> {
        ["/bin/sh", "/bin/bash", "/bin/zsh"]
            .into_iter()
            .filter(|shell| Path::new(shell).exists())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn class_and_method_filters_reach_dotnet_as_one_argument_through_a_posix_shell() {
        let project_file = PathBuf::from("/root/Tests/Tests.csproj");
        let class = TestTarget::Class {
            fully_qualified_name: FILE_PREFIX.to_string(),
        };
        let method = TestTarget::Method {
            fully_qualified_name: format!("{FILE_PREFIX}.{IDEMPOTENT_TEST}"),
        };
        let shells = installed_posix_shells();
        assert!(!shells.is_empty());
        for shell in shells {
            for debug in [false, true] {
                for target in [&class, &method] {
                    let task = resolved_task(target, &project_file, debug, shell);
                    assert_eq!(
                        argv_through_shell(&task, shell),
                        test_arguments(&project_file.to_string_lossy(), target, debug),
                        "{shell}, debug {debug}, {target:?}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_generic_class_and_a_project_path_with_a_space_survive_the_shell() {
        // Synthetic: `Synthetic.Block.GenericTests`1` is the FQN the design's synthetic fixture
        // expects (a backtick); the project path is made up to hold a space.
        let project_file = PathBuf::from("/Users/me/My Tests/My Tests.csproj");
        let method = TestTarget::Method {
            fully_qualified_name: "Synthetic.Block.GenericTests`1.GenericClassMethod".to_string(),
        };
        let class = TestTarget::Class {
            fully_qualified_name: "Synthetic.Block.GenericTests`1".to_string(),
        };
        for shell in installed_posix_shells() {
            for debug in [false, true] {
                for target in [&class, &method] {
                    let task = resolved_task(target, &project_file, debug, shell);
                    assert_eq!(
                        argv_through_shell(&task, shell),
                        test_arguments(&project_file.to_string_lossy(), target, debug),
                        "{shell}, debug {debug}, {target:?}"
                    );
                }
            }
        }
    }

    #[gpui::test]
    async fn unrelated_commands_are_not_claimed(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (_, point) = lens("Run Test", 0);

        let claimed = click(&harness, "editor.action.showReferences", &[], point, cx);

        assert!(!claimed);
        assert!(harness.spawned.borrow().is_empty());
        assert!(!toast_shown(&harness, cx));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_test_schedules_a_dotnet_test_task(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 3);

        let claimed = click(&harness, TEST_COMMAND, &arguments, point, cx);

        assert!(claimed);
        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        let task = &spawned[0];
        assert_eq!(task.command.as_deref(), Some("dotnet"));
        assert_eq!(
            argv_through_shell(task, &get_system_shell()),
            [
                "test".to_string(),
                path!("/root/Tests/Tests.csproj").to_string(),
                "--filter".to_string(),
                format!("FullyQualifiedName={FILE_PREFIX}.{IDEMPOTENT_TEST}"),
            ]
        );
        assert_eq!(task.cwd, Some(PathBuf::from(path!("/root/Tests"))));
        assert!(!task.env.contains_key("VSTEST_HOST_DEBUG"));
        assert!(!toast_shown(&harness, cx));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_all_tests_reaches_dotnet_with_the_class_filter_as_one_argument(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run All Tests", 0);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "test".to_string(),
                path!("/root/Tests/Tests.csproj").to_string(),
                "--filter".to_string(),
                format!("FullyQualifiedName~{FILE_PREFIX}.|FullyQualifiedName~{FILE_PREFIX}+"),
            ]
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn lens_position_follows_edits(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 3);
        let position = harness
            .buffer
            .read_with(cx, |buffer, _| buffer.anchor_before(point));

        const INSERTED_LINES: u32 = 30;
        harness.buffer.update(cx, |buffer, cx| {
            buffer.edit(
                [(0..0, "// inserted\n".repeat(INSERTED_LINES as usize))],
                None,
                cx,
            );
        });
        let mut shifted: serde_json::Value =
            serde_json::from_str(PHONE_SYMBOLS).expect("the fixture is JSON");
        shift_lines(&mut shifted, INSERTED_LINES);
        *harness.symbols.lock().expect("the lock is not poisoned") = shifted.to_string();

        let request = ClientCommandRequest {
            command: TEST_COMMAND,
            arguments: &arguments,
            buffer: harness.buffer.clone(),
            position,
            workspace: harness.workspace.clone(),
        };
        assert!(cx.update(|window, cx| handle_client_command(&request, window, cx)));
        cx.run_until_parked();

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1, "the moved lens still finds its test");
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()).last(),
            Some(&format!(
                "FullyQualifiedName={FILE_PREFIX}.{IDEMPOTENT_TEST}"
            ))
        );
    }

    fn shift_lines(value: &mut serde_json::Value, lines: u32) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if key == "line" {
                        if let Some(line) = child.as_u64() {
                            *child = json!(line + u64::from(lines));
                        }
                    } else {
                        shift_lines(child, lines);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    shift_lines(item, lines);
                }
            }
            _ => {}
        }
    }

    #[gpui::test]
    async fn no_project_file_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Loose/Loose.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Run Test", 0);

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(harness.spawned.borrow().is_empty());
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

        assert!(harness.spawned.borrow().is_empty());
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

        assert!(harness.spawned.borrow().is_empty());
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
        cx.executor().advance_clock(Duration::from_secs(6));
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
        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));
        assert!(
            !toast_shown(&harness, cx),
            "a successful click dismisses the toast of the failed one"
        );
        assert_eq!(harness.spawned.borrow().len(), 1);
    }

    #[gpui::test]
    async fn debug_without_the_adapter_shows_a_toast(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (arguments, point) = lens("Debug Test", 3);
        assert_eq!(arguments[0]["attachDebugger"], json!(true));

        assert!(click(&harness, TEST_COMMAND, &arguments, point, cx));

        assert!(harness.spawned.borrow().is_empty());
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
    async fn attach_to_test_hosts_starts_one_session_per_process_id(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                terminal::terminal_settings::CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(PIPE_OUTPUT.as_bytes(), cx);
            terminal.write_output(PIPE_OUTPUT.as_bytes(), cx);
            terminal.write_output(b"Process Id: 99, Name: dotnet\n", cx);
        });
        let weak_terminal = terminal.downgrade();
        let workspace = harness.workspace.clone();
        let buffer = harness.buffer.clone();
        let worktree_id = harness
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .map(|worktree| worktree.read(cx).id())
            })
            .expect("a worktree");

        let attaching = cx.update(|window, cx| {
            window.spawn(cx, async move |cx| {
                attach_to_test_hosts(
                    "sharpdbg",
                    &weak_terminal,
                    &workspace,
                    "PhoneNumberUtilsTest.Test",
                    &buffer,
                    worktree_id,
                    cx,
                )
                .await
            })
        });
        let result = attaching.await;
        cx.run_until_parked();

        result.expect("process ids were found");
        let scenarios = harness.debug_scenarios.borrow();
        assert_eq!(scenarios.len(), 2);
        assert!(
            scenarios
                .iter()
                .all(|scenario| scenario.adapter == "sharpdbg")
        );
        assert_eq!(
            scenarios[0].config,
            json!({ "request": "attach", "processId": 77965 })
        );
        assert_eq!(
            scenarios[1].config,
            json!({ "request": "attach", "processId": 99 })
        );
    }

    #[test]
    fn sessions_ended_needs_a_started_session_that_is_gone() {
        let before = HashSet::from([1]);
        let mut started = Vec::new();

        assert!(!debug_sessions_ended(
            &before,
            &mut started,
            &HashSet::from([1])
        ));
        assert!(started.is_empty(), "no new session yet");

        assert!(!debug_sessions_ended(
            &before,
            &mut started,
            &HashSet::from([1, 2])
        ));
        assert_eq!(started, [2]);

        assert!(!debug_sessions_ended(
            &before,
            &mut started,
            &HashSet::from([1, 2, 3])
        ));
        assert_eq!(started, [2, 3], "a second host's session is tracked too");

        assert!(!debug_sessions_ended(
            &before,
            &mut started,
            &HashSet::from([1, 3])
        ));
        assert!(debug_sessions_ended(
            &before,
            &mut started,
            &HashSet::from([1])
        ));
    }

    #[test]
    fn debug_task_sets_the_host_debug_environment() {
        let target = TestTarget::Method {
            fully_qualified_name: format!("{FILE_PREFIX}.{IDEMPOTENT_TEST}"),
        };
        let project_file = PathBuf::from(path!("/root/Tests/Tests.csproj"));

        let debug = test_task_template(&target, &project_file, true, ShellKind::Posix);
        assert_eq!(
            debug.env,
            HashMap::from_iter([("VSTEST_HOST_DEBUG".to_string(), "1".to_string())])
        );
        assert_eq!(debug.args.last().map(String::as_str), Some("--tl:off"));
        assert_eq!(
            debug.label,
            format!("Debug PhoneNumberUtilsTest.{IDEMPOTENT_TEST}")
        );

        let run = test_task_template(&target, &project_file, false, ShellKind::Posix);
        assert!(run.env.is_empty());
        assert!(!run.args.contains(&"--tl:off".to_string()));
        assert_eq!(
            run.label,
            format!("Run PhoneNumberUtilsTest.{IDEMPOTENT_TEST}")
        );
        assert_eq!(run.cwd.as_deref(), Some(path!("/root/Tests")));
        assert_eq!(run.save, SaveStrategy::All);
    }

    #[gpui::test]
    async fn missing_or_malformed_arguments_run_without_debugging(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let (_, point) = lens("Run Test", 3);

        assert!(click(&harness, TEST_COMMAND, &[], point, cx));
        assert!(click(
            &harness,
            TEST_COMMAND,
            &[json!({ "attachDebugger": "yes" })],
            point,
            cx
        ));
        assert!(click(&harness, TEST_COMMAND, &[json!(null)], point, cx));

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 3);
        for task in spawned.iter() {
            assert!(!task.env.contains_key("VSTEST_HOST_DEBUG"));
            assert!(!task.args.contains(&"--tl:off".to_string()));
        }
        assert!(harness.debug_scenarios.borrow().is_empty());
        assert!(!toast_shown(&harness, cx));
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

        assert!(harness.spawned.borrow().is_empty());
        assert!(toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn attaching_without_a_process_id_reports_it(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, "Tests/Utils/PhoneNumberUtilsTest.cs", PHONE_SYMBOLS).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                terminal::terminal_settings::CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"Build succeeded.\r\nHost debugging is enabled.\r\n", cx);
        });
        let weak_terminal = terminal.downgrade();
        let workspace = harness.workspace.clone();
        let buffer = harness.buffer.clone();
        let worktree_id = harness
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .map(|worktree| worktree.read(cx).id())
            })
            .expect("a worktree");

        let attaching = cx.update(|window, cx| {
            window.spawn(cx, async move |cx| {
                attach_to_test_hosts(
                    "sharpdbg",
                    &weak_terminal,
                    &workspace,
                    "T.M",
                    &buffer,
                    worktree_id,
                    cx,
                )
                .await
            })
        });
        let result = attaching.await;
        cx.run_until_parked();

        let error = result.expect_err("no process id was printed");
        assert!(error.to_string().contains("No debugger was attached"));
        assert!(harness.debug_scenarios.borrow().is_empty());
    }
}
