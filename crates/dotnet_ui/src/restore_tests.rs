use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::anyhow;
use fs::FakeFs;
use futures::{StreamExt as _, channel::oneshot};
use gpui::{TestAppContext, VisualTestContext};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::FakeLanguageServer;
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use workspace::{AppState, MultiWorkspace, Workspace, notifications::NotificationId};

use crate::{
    build_problems::{BuildAction, BuildTarget, Restore, RunBuildAction},
    build_problems_tests::recorded_toast,
    restore::{
        RestorableProjects, RestoreProjects, RestoreResult, RestoreResultToast, Restoring,
        UnresolvedDependencies,
    },
    test_support::toast_shown,
};

const APP_PROJECT: &str = "/root/App/App.csproj";
const LIB_PROJECT: &str = "/root/Lib/Lib.csproj";
// Real: the first line of the `window/logMessage` texts Roslyn logs on a cold start; source:
// zed-dotnet-plan/design/fixtures/W7/roslyn-log-messages.window-logMessage.txt, with the sample
// paths rewritten to /root.
const UNRESOLVED: &str = "[initialized] [LanguageServerProjectSystem] Project /root/App/App.csproj has unresolved dependencies";
// Synthetic: the same text about a project of the second worktree.
const UNRESOLVED_OTHER_WORKTREE: &str = "[initialized] [LanguageServerProjectSystem] Project /root2/App/App.csproj has unresolved dependencies";
const RESTORE_COMPLETE: &str = "[initialized] [LanguageServerProjectSystem] Restore complete";

#[derive(Clone)]
enum RestoreBehavior {
    Succeed,
    Fail,
    Error,
    /// Answers only after the sender of the gate is used.
    Hold(Arc<Mutex<Option<oneshot::Receiver<()>>>>),
}

struct Harness {
    workspace: gpui::Entity<Workspace>,
    calls: Arc<Mutex<Vec<String>>>,
    servers: Vec<FakeLanguageServer>,
    _handles: Vec<gpui::Entity<language::Buffer>>,
    _lsp_handles: Vec<project::lsp_store::OpenLspBufferHandle>,
}

/// One fake language server per adapter name and per worktree that has an opened file, started the
/// way the editor starts them: by opening a C# file with the language server. They record every
/// call into `calls`.
async fn setup<'a>(
    cx: &'a mut TestAppContext,
    adapters: &[&'static str],
    files: &[&str],
    behavior: RestoreBehavior,
) -> (Harness, &'a mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        crate::build_problems::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    for root in ["/root", "/root2"] {
        fs.insert_tree(
            root,
            json!({
                "App.slnx": "<Solution />",
                "App": { "App.csproj": "<Project />\n" },
                "Lib": { "Lib.csproj": "<Project />\n", "Greeter.cs": "class Greeter {}\n" },
            }),
        )
        .await;
    }
    let project = Project::test(fs, ["/root".as_ref(), "/root2".as_ref()], cx).await;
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
    let mut receivers = Vec::new();
    for &name in adapters {
        let receiver = language_registry.register_fake_lsp(
            "CSharp",
            FakeLspAdapter {
                name,
                initializer: Some(Box::new({
                    let calls = calls.clone();
                    let behavior = behavior.clone();
                    move |server| install_handlers(server, name, &calls, &behavior)
                })),
                ..FakeLspAdapter::default()
            },
        );
        receivers.push(receiver);
    }
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let mut handles = Vec::new();
    let mut lsp_handles = Vec::new();
    for file in files {
        let (buffer, lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(*file, cx)
            })
            .await
            .expect("the file opens");
        handles.push(buffer);
        lsp_handles.push(lsp_handle);
    }
    let mut running = Vec::new();
    for receiver in &mut receivers {
        running.push(receiver.next().await.expect("the fake server starts"));
        cx.run_until_parked();
        while let Ok(server) = receiver.try_recv() {
            running.push(server);
        }
    }
    cx.run_until_parked();
    (
        Harness {
            workspace,
            calls,
            servers: running,
            _handles: handles,
            _lsp_handles: lsp_handles,
        },
        cx,
    )
}

fn install_handlers(
    server: &mut FakeLanguageServer,
    name: &'static str,
    calls: &Arc<Mutex<Vec<String>>>,
    behavior: &RestoreBehavior,
) {
    let recorded = calls.clone();
    server.set_request_handler::<RestorableProjects, _, _>(move |_, _| {
        recorded
            .lock()
            .expect("the call record is not poisoned")
            .push(format!("{name}: restorableProjects"));
        async { Ok(vec![APP_PROJECT.to_string(), LIB_PROJECT.to_string()]) }
    });
    let recorded = calls.clone();
    let behavior = behavior.clone();
    server.set_request_handler::<RestoreProjects, _, _>(move |params, _| {
        recorded
            .lock()
            .expect("the call record is not poisoned")
            .push(format!(
                "{name}: restore {}",
                serde_json::to_string(&params).expect("the params serialize")
            ));
        let behavior = behavior.clone();
        async move {
            match behavior {
                RestoreBehavior::Succeed => Ok(RestoreResult { success: true }),
                RestoreBehavior::Fail => Ok(RestoreResult { success: false }),
                RestoreBehavior::Error => Err(anyhow!("the restore crashed")),
                RestoreBehavior::Hold(gate) => {
                    let receiver = gate.lock().expect("the gate is not poisoned").take();
                    if let Some(receiver) = receiver {
                        receiver.await.ok();
                    }
                    Ok(RestoreResult { success: true })
                }
            }
        }
    });
    let recorded = calls.clone();
    server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>(move |params, _| {
        let changes: Vec<String> = params
            .changes
            .iter()
            .map(|change| {
                let kind = if change.typ == lsp::FileChangeType::CHANGED {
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
            .push(format!("{name}: watched {}", changes.join(", ")));
    });
}

impl Harness {
    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("the call record is not poisoned")
            .clone()
    }

    fn restore(&self, cx: &mut VisualTestContext) {
        cx.dispatch_action(Restore);
        cx.run_until_parked();
    }

    fn restore_target(&self, target: BuildTarget, cx: &mut VisualTestContext) {
        cx.dispatch_action(RunBuildAction {
            action: BuildAction::Restore,
            target,
        });
        cx.run_until_parked();
    }

    fn toast(&self, id: &NotificationId, cx: &mut VisualTestContext) -> Option<String> {
        if !toast_shown(&self.workspace, id, cx) {
            return None;
        }
        recorded_toast(id, cx).map(|toast| toast.0)
    }

    fn result(&self, cx: &mut VisualTestContext) -> Option<String> {
        self.toast(&NotificationId::unique::<RestoreResultToast>(), cx)
    }

    fn log(&self, server: usize, message: &str, cx: &mut VisualTestContext) {
        self.servers[server].notify::<lsp::notification::LogMessage>(lsp::LogMessageParams {
            typ: lsp::MessageType::LOG,
            message: message.to_string(),
        });
        cx.run_until_parked();
    }

    /// How many times a toast with the offer was shown.
    fn offers(&self, cx: &VisualTestContext) -> usize {
        let id = NotificationId::unique::<UnresolvedDependencies>();
        cx.read(|cx| {
            cx.try_global::<crate::build_problems::ShownToasts>()
                .map_or(0, |toasts| {
                    toasts.0.iter().filter(|toast| toast.id == id).count()
                })
        })
    }

    fn click_offer(&self, cx: &mut VisualTestContext) {
        let id = NotificationId::unique::<UnresolvedDependencies>();
        let (_, _, button) = recorded_toast(&id, cx).expect("the offer was shown");
        let (label, action) = button.expect("the offer has a button");
        assert_eq!(label, "Restore");
        cx.update(|window, cx| action(window, cx));
        cx.run_until_parked();
    }
}

fn expected_restore(name: &str) -> String {
    format!("{name}: restore {{\"projectFilePaths\":[\"{APP_PROJECT}\",\"{LIB_PROJECT}\"]}}")
}

const GREETER: &str = "/root/Lib/Greeter.cs";

#[gpui::test]
async fn restore_asks_for_projects_restores_them_and_then_notifies_the_project_files(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;

    harness.restore(cx);

    assert_eq!(
        harness.calls(),
        vec![
            "roslyn: restorableProjects".to_string(),
            expected_restore("roslyn"),
            format!("roslyn: watched changed {APP_PROJECT}, changed {LIB_PROJECT}"),
        ]
    );
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("Restore finished. The language server is reloading the projects.")
    );
    assert_eq!(
        harness.toast(&NotificationId::unique::<Restoring>(), cx),
        None,
        "the progress toast is gone"
    );
}

#[gpui::test]
async fn a_failed_restore_does_not_notify_and_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Fail).await;

    harness.restore(cx);

    assert_eq!(
        harness.calls(),
        vec![
            "roslyn: restorableProjects".to_string(),
            expected_restore("roslyn")
        ],
        "no notification after a failed restore"
    );
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("Restore failed. The language server log has the details.")
    );
}

#[gpui::test]
async fn a_request_error_is_shown(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Error).await;

    harness.restore(cx);

    let message = harness.result(cx).expect("a result toast");
    assert!(message.starts_with("Restore failed:"), "{message}");
    assert!(message.contains("the restore crashed"), "{message}");
    assert_eq!(harness.calls().len(), 2, "no notification after an error");
}

#[gpui::test]
async fn restore_without_a_running_roslyn_says_so(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &[], &[], RestoreBehavior::Succeed).await;

    harness.restore(cx);

    assert_eq!(
        harness.result(cx).as_deref(),
        Some("The C# language server (roslyn) is not running.")
    );
}

#[gpui::test]
async fn a_server_that_is_not_roslyn_is_never_asked(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["other"], &[GREETER], RestoreBehavior::Succeed).await;

    harness.restore(cx);

    assert_eq!(harness.calls(), Vec::<String>::new());
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("The C# language server (roslyn) is not running.")
    );
}

#[gpui::test]
async fn restore_runs_for_every_roslyn_server(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        &["roslyn"],
        &[GREETER, "/root2/Lib/Greeter.cs"],
        RestoreBehavior::Succeed,
    )
    .await;
    assert_eq!(harness.servers.len(), 2, "one server per worktree");

    harness.restore(cx);

    let calls = harness.calls();
    for step in ["restorableProjects", "restore ", "watched "] {
        assert_eq!(
            calls.iter().filter(|call| call.contains(step)).count(),
            2,
            "{step}: {calls:?}"
        );
    }
}

#[gpui::test]
async fn the_unresolved_dependencies_offer_appears_once_per_worktree_per_session(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;

    for _ in 0..3 {
        harness.log(0, UNRESOLVED, cx);
    }

    assert_eq!(
        harness.offers(cx),
        1,
        "one toast for the messages of a cold start"
    );
    assert_eq!(
        harness
            .toast(&NotificationId::unique::<UnresolvedDependencies>(), cx)
            .as_deref(),
        Some("The C# language server found projects with unresolved dependencies.")
    );
    assert_eq!(harness.calls(), Vec::<String>::new());

    harness.click_offer(cx);

    assert_eq!(harness.calls().len(), 3, "the click ran the restore");
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("Restore finished. The language server is reloading the projects.")
    );

    harness.log(0, UNRESOLVED, cx);
    assert_eq!(
        harness.offers(cx),
        1,
        "a finished restore does not offer again in the same session"
    );

    harness.log(0, UNRESOLVED_OTHER_WORKTREE, cx);
    assert_eq!(
        harness.offers(cx),
        2,
        "a message about another worktree is offered once"
    );
    harness.log(0, UNRESOLVED_OTHER_WORKTREE, cx);
    assert_eq!(harness.offers(cx), 2);
}

#[gpui::test]
async fn restore_of_one_project_asks_the_server_about_that_project_only(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;

    harness.restore_target(BuildTarget::Project(PathBuf::from(LIB_PROJECT)), cx);

    let calls = harness.calls();
    assert_eq!(
        calls[1],
        format!("roslyn: restore {{\"projectFilePaths\":[\"{LIB_PROJECT}\"]}}")
    );
    assert_eq!(calls[2], format!("roslyn: watched changed {LIB_PROJECT}"));
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("Restore finished. The language server is reloading the projects.")
    );

    harness.restore_target(
        BuildTarget::Project(PathBuf::from("/root/Unknown/Unknown.csproj")),
        cx,
    );
    assert_eq!(harness.result(cx).as_deref(), Some("Nothing to restore."));
    assert_eq!(harness.calls().len(), 4, "only the listing was asked");
}

#[gpui::test]
async fn restore_of_a_folder_restores_its_projects(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;

    harness.restore_target(
        BuildTarget::Folder {
            solution: PathBuf::from("/root/App.slnx"),
            projects: vec!["App/App.csproj".to_string(), "Lib/Lib.csproj".to_string()],
            name: "Src".to_string(),
        },
        cx,
    );

    assert_eq!(
        harness.calls()[1],
        format!("roslyn: restore {{\"projectFilePaths\":[\"{APP_PROJECT}\",\"{LIB_PROJECT}\"]}}")
    );
}

#[gpui::test]
async fn a_log_message_of_another_server_or_another_text_does_not_offer_restore(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup(
        cx,
        &["roslyn", "other"],
        &[GREETER],
        RestoreBehavior::Succeed,
    )
    .await;

    harness.log(1, UNRESOLVED, cx);
    harness.log(0, RESTORE_COMPLETE, cx);
    harness.log(0, "Successfully completed load of /root/App/App.csproj", cx);

    assert_eq!(harness.offers(cx), 0);
}

#[gpui::test]
async fn restore_is_refused_while_one_runs(cx: &mut TestAppContext) {
    let (sender, receiver) = oneshot::channel();
    let gate = Arc::new(Mutex::new(Some(receiver)));
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Hold(gate)).await;

    harness.restore(cx);
    assert_eq!(
        harness
            .toast(&NotificationId::unique::<Restoring>(), cx)
            .as_deref(),
        Some("Restoring packages...")
    );
    harness.restore(cx);

    assert_eq!(
        harness.result(cx).as_deref(),
        Some("A restore is already running.")
    );
    assert_eq!(
        harness
            .calls()
            .iter()
            .filter(|call| call.contains("restore "))
            .count(),
        1
    );
    sender.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        harness.result(cx).as_deref(),
        Some("Restore finished. The language server is reloading the projects.")
    );
}

/// Run with `ROSLYN_LS=<language server binary> dn test dotnet_ui real_roslyn -- --ignored`. A copy
/// of `design/proof/W7/restore-sample` without `obj` and `bin` stands for a fresh clone.
#[gpui::test]
#[ignore = "starts the real Roslyn language server; needs ROSLYN_LS"]
async fn real_roslyn_restore_reloads_projects(cx: &mut TestAppContext) {
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };

    use lsp::{LanguageServer, LanguageServerBinary, LanguageServerId, LanguageServerName};

    // Real: the sample solution of zed-dotnet-plan/design/proof/W7/restore-sample (copied).
    const SAMPLE: &str =
        "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/W7/restore-sample";

    fn copy_without_build_output(from: &Path, to: &Path) {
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

    #[allow(clippy::disallowed_methods)]
    fn wait(cx: &TestAppContext, until: impl Fn() -> bool, seconds: u64) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(seconds) {
            cx.run_until_parked();
            if until() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    struct ProjectInitializationComplete;
    impl lsp::notification::Notification for ProjectInitializationComplete {
        type Params = serde_json::Value;
        const METHOD: &'static str = "workspace/projectInitializationComplete";
    }

    cx.executor().allow_parking();
    let binary = std::env::var("ROSLYN_LS").expect("ROSLYN_LS is the Roslyn language server");
    let root: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!("dotnet-ui-restore-sample-{}", std::process::id()));
    copy_without_build_output(Path::new(SAMPLE), &root);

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
        &root,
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
            Ok(params
                .items
                .iter()
                .map(|_| serde_json::Value::Null)
                .collect::<Vec<_>>())
        })
        .detach();
    server
        .on_request::<lsp::request::WorkDoneProgressCreate, _, _>(|_, _| async { Ok(()) })
        .detach();
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    server
        .on_notification::<lsp::notification::LogMessage, _>({
            let logs = logs.clone();
            move |params, _| {
                logs.lock()
                    .expect("the log is not poisoned")
                    .push(params.message)
            }
        })
        .detach();
    let ready = Arc::new(AtomicBool::new(false));
    server
        .on_notification::<ProjectInitializationComplete, _>({
            let ready = ready.clone();
            move |_, _| ready.store(true, Ordering::SeqCst)
        })
        .detach();
    let params = cx.update(|cx| server.default_initialize_params(true, false, cx));
    let server = cx
        .update(|cx| {
            server.initialize(
                params,
                Arc::new(lsp::DidChangeConfigurationParams {
                    settings: serde_json::Value::Null,
                }),
                Duration::from_secs(60),
                cx,
            )
        })
        .await
        .expect("roslyn initializes");
    assert!(
        wait(cx, || ready.load(Ordering::SeqCst), 60),
        "the projects were not initialized"
    );

    let projects = server
        .request::<RestorableProjects>((), Duration::from_secs(60))
        .await
        .into_response()
        .expect("the restorable projects");
    assert_eq!(projects.len(), 2, "{projects:?}");
    let result = server
        .request::<RestoreProjects>(
            crate::restore::RestoreParams {
                project_file_paths: projects.clone(),
            },
            Duration::from_secs(120),
        )
        .await
        .into_response()
        .expect("the restore answers");
    assert!(result.success);
    let reloads_before = count_reloads(&logs);
    server
        .notify::<lsp::notification::DidChangeWatchedFiles>(lsp::DidChangeWatchedFilesParams {
            changes: projects
                .iter()
                .map(|path| {
                    lsp::FileEvent::new(
                        lsp::Uri::from_file_path(path).expect("a file uri"),
                        lsp::FileChangeType::CHANGED,
                    )
                })
                .collect(),
        })
        .expect("the notification is sent");
    let reloaded = wait(cx, || count_reloads(&logs) > reloads_before, 60);
    if let Some(shutdown) = server.shutdown() {
        shutdown.await;
    }
    std::fs::remove_dir_all(&root).ok();
    assert!(reloaded, "no `Completed (re)load` after the notification");

    fn count_reloads(logs: &Mutex<Vec<String>>) -> usize {
        logs.lock()
            .expect("the log is not poisoned")
            .iter()
            .filter(|message| message.contains("Completed (re)load"))
            .count()
    }
}

// TEST stage additions (W7 round 1).

#[gpui::test]
async fn a_project_path_with_a_space_reaches_the_server_unchanged_in_the_notification(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: the server answers with a project folder that has a space in its name; the paths go
    // back to it as `file://` URIs in `workspace/didChangeWatchedFiles`.
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;
    harness.servers[0].set_request_handler::<RestorableProjects, _, _>(|_, _| async {
        Ok(vec!["/root/My App/Ünï #1/App.csproj".to_string()])
    });

    harness.restore(cx);

    let calls = harness.calls();
    assert_eq!(
        calls.last().map(String::as_str),
        Some("roslyn: watched changed /root/My App/Ünï #1/App.csproj"),
        "{calls:?}"
    );
}

#[gpui::test]
async fn nothing_to_restore_sends_no_restore_and_no_notification(cx: &mut TestAppContext) {
    // SYNTHETIC: Roslyn lists no restorable project (nothing is loaded yet, or all are restored).
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;
    harness.servers[0]
        .set_request_handler::<RestorableProjects, _, _>(|_, _| async { Ok(Vec::new()) });

    harness.restore(cx);

    assert_eq!(
        harness.calls(),
        Vec::<String>::new(),
        "the overriding handler records nothing; neither restore nor watched files may follow"
    );
    assert_eq!(harness.result(cx).as_deref(), Some("Nothing to restore."));
}

#[gpui::test]
async fn a_restore_from_the_palette_takes_the_offer_down(cx: &mut TestAppContext) {
    let (harness, cx) = setup(cx, &["roslyn"], &[GREETER], RestoreBehavior::Succeed).await;
    let offer = NotificationId::unique::<UnresolvedDependencies>();
    harness.log(0, UNRESOLVED, cx);
    assert!(
        harness.toast(&offer, cx).is_some(),
        "the offer is on screen"
    );

    harness.restore(cx);

    assert_eq!(harness.toast(&offer, cx), None);
}
