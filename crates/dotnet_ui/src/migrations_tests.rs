use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use editor::{Editor, MultiBuffer, PathKey};
use fs::FakeFs;
use futures::{StreamExt as _, channel::oneshot};
use gpui::{
    AppContext as _, BorrowAppContext as _, Entity, EntityId, TestAppContext, VisualTestContext,
};
use language::{Capability, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::FakeLanguageServer;
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use text::Point;
use workspace::{AppState, MultiWorkspace, Pane, SplitDirection, Workspace};

use crate::migrations::{MigrationsDirectory, RELOAD_DEBOUNCE, pinned_file_path};

const APP_PROJECT: &str = "/root/App/App.csproj";
const PROGRAM: &str = "/root/App/Program.cs";
const INIT_DESIGNER: &str = "/root/App/Migrations/20240101120000_Init.Designer.cs";
const ADD_USERS_DESIGNER: &str = "/root/App/Migrations/20240201120000_AddUsers.Designer.cs";
const AUTO_DESIGNER: &str = "/root/App/Db/20240301120000_Auto.Designer.cs";
const ORPHAN_DESIGNER: &str = "/root/App/Db/20240302120000_Orphan.Designer.cs";
const WINFORMS_DESIGNER: &str = "/root/App/Forms/Form1.Designer.cs";

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

struct ScratchDirectory(PathBuf);

impl ScratchDirectory {
    fn new(label: &str) -> Self {
        let sequence = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "zed-dotnet-ui-migrations-test-{}-{}-{sequence}",
            std::process::id(),
            label
        ));
        std::fs::create_dir_all(&path).expect("create test migrations scratch directory");
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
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

fn sample_tree() -> serde_json::Value {
    json!({
        "App.slnx": "<Solution><Project Path=\"App/App.csproj\" /></Solution>",
        "App": {
            "App.csproj": "<Project />\n",
            "Program.cs": "class Program {}\n",
            "Migrations": {
                "20240101120000_Init.cs": "partial class Init {}\n",
                "20240101120000_Init.Designer.cs": "partial class Init {}\n",
                "20240201120000_AddUsers.cs": "partial class AddUsers {}\n",
                "20240201120000_AddUsers.Designer.cs": "partial class AddUsers {}\n",
            },
            "Db": {
                "20240301120000_Auto.cs": "partial class Auto {}\n",
                "20240301120000_Auto.Designer.cs": "partial class Auto {}\n",
                "20240302120000_Orphan.Designer.cs": "partial class Orphan {}\n",
            },
            "Forms": {
                "Form1.Designer.cs": "partial class Form1 {}\n",
            },
        },
    })
}

fn record_watched_changes(server: &mut FakeLanguageServer, watched: &Arc<Mutex<Vec<Vec<String>>>>) {
    let watched = watched.clone();
    server.handle_notification::<lsp::notification::DidChangeWatchedFiles, _>(move |params, _| {
        let paths: Vec<String> = params
            .changes
            .iter()
            .filter(|change| change.typ == lsp::FileChangeType::CHANGED)
            .map(|change| {
                change
                    .uri
                    .to_file_path()
                    .expect("a file uri")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        watched
            .lock()
            .expect("watched record is not poisoned")
            .push(paths);
    });
}

fn register_fake_server(
    project: &Entity<Project>,
    name: &'static str,
    watched: Arc<Mutex<Vec<Vec<String>>>>,
    initialize_gate: Option<Arc<Mutex<Option<oneshot::Receiver<()>>>>>,
    cx: &TestAppContext,
) -> futures::channel::mpsc::UnboundedReceiver<FakeLanguageServer> {
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.register_fake_lsp(
        "CSharp",
        FakeLspAdapter {
            name,
            initializer: Some(Box::new(move |server| {
                record_watched_changes(server, &watched);
                if let Some(gate) = &initialize_gate {
                    let gate = gate.clone();
                    server.set_request_handler::<lsp::request::Initialize, _, _>(move |_, _| {
                        let receiver = gate.lock().expect("initialize gate is not poisoned").take();
                        async move {
                            if let Some(receiver) = receiver {
                                receiver.await.ok();
                            }
                            Ok(lsp::InitializeResult {
                                capabilities: lsp::ServerCapabilities::default(),
                                server_info: Some(lsp::ServerInfo {
                                    name: name.to_string(),
                                    version: None,
                                }),
                            })
                        }
                    });
                }
            })),
            ..FakeLspAdapter::default()
        },
    )
}

async fn init_test_app(cx: &mut TestAppContext, migrations_directory: PathBuf) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(MigrationsDirectory(migrations_directory));
        crate::migrations::init(cx);
    });
}

async fn create_project(cx: &mut TestAppContext, root: &str) -> Entity<Project> {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, sample_tree()).await;
    let project = Project::test(fs, [root.as_ref()], cx).await;
    project
        .read_with(cx, |project, _| project.languages().clone())
        .add(csharp_language());
    project
}

async fn open_tab_in_pane(
    workspace: &Entity<Workspace>,
    project: &Entity<Project>,
    path: &str,
    pane: Option<Entity<Pane>>,
    cx: &mut VisualTestContext,
) -> EntityId {
    let project_path = project.read_with(cx, |project, cx| {
        project
            .find_project_path(path, cx)
            .expect("the path is in the project")
    });
    let item = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                project_path,
                pane.as_ref().map(Entity::downgrade),
                true,
                window,
                cx,
            )
        })
        .await
        .expect("the tab opens");
    cx.run_until_parked();
    item.item_id()
}

fn close_tab_in_pane(pane: &Entity<Pane>, item_id: EntityId, cx: &mut VisualTestContext) {
    pane.update_in(cx, |pane, window, cx| {
        pane.remove_item(item_id, false, false, window, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn env_injected_for_roslyn_only(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("env-roslyn-only");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let roslyn_watched = Arc::new(Mutex::new(Vec::new()));
    let other_watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", roslyn_watched, None, cx);
    let mut other_receiver = register_fake_server(&project, "other", other_watched, None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;

    let roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    let other_server = other_receiver.next().await.expect("other server starts");
    cx.run_until_parked();

    let lsp_store_id = project.read_with(cx, |project, _| project.lsp_store().entity_id());
    let expected_targets = scratch
        .path()
        .join(dotnet::VSLS_MIGRATIONS_TARGETS_FILE_NAME);
    let expected_pinned = pinned_file_path(scratch.path(), lsp_store_id);

    let roslyn_env = roslyn_server
        .binary
        .env
        .as_ref()
        .expect("roslyn receives injected env");
    assert_eq!(
        roslyn_env.get("CustomAfterMicrosoftCommonTargets"),
        Some(&expected_targets.to_string_lossy().into_owned())
    );
    assert_eq!(roslyn_env.get("VsLsAutoDetect"), Some(&"true".to_string()));
    assert_eq!(
        roslyn_env.get("VsLsPinnedFile"),
        Some(&expected_pinned.to_string_lossy().into_owned())
    );
    assert_eq!(
        std::fs::read_to_string(&expected_targets).expect("targets file exists on disk"),
        dotnet::VSLS_MIGRATIONS_TARGETS
    );

    assert!(
        other_server.binary.env.is_none(),
        "non-roslyn servers must not receive migration env vars: {:?}",
        other_server.binary.env
    );
}

fn assert_only_workstation_gc(env: &Option<collections::HashMap<String, String>>) {
    let env = env.as_ref().expect("roslyn always gets the GC variable");
    assert_eq!(
        env.get("DOTNET_gcServer").map(String::as_str),
        Some("0"),
        "{env:?}"
    );
    for migration_variable in [
        "CustomAfterMicrosoftCommonTargets",
        "VsLsAutoDetect",
        "VsLsPinnedFile",
    ] {
        assert!(!env.contains_key(migration_variable), "{env:?}");
    }
    assert_eq!(env.len(), 1, "{env:?}");
}

#[gpui::test]
async fn migration_env_not_injected_when_setting_disabled(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("setting-off");
    init_test_app(cx, scratch.path().clone()).await;

    cx.update(|cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content
                    .dotnet
                    .get_or_insert_default()
                    .exclude_migration_designers = Some(false);
            });
        });
    });

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched.clone(), None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;

    let roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    cx.run_until_parked();
    assert_only_workstation_gc(&roslyn_server.binary.env);

    open_tab_in_pane(&workspace, &project, INIT_DESIGNER, None, cx).await;
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();

    let lsp_store_id = project.read_with(cx, |project, _| project.lsp_store().entity_id());
    assert!(!pinned_file_path(scratch.path(), lsp_store_id).exists());
    assert!(watched.lock().expect("watched lock").is_empty());
}

#[gpui::test]
async fn user_env_overrides_are_preserved(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("user-overrides");
    init_test_app(cx, scratch.path().clone()).await;

    // Case 1: explicit CustomAfterMicrosoftCommonTargets skips all injection.
    {
        cx.update(|cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    let mut env = BTreeMap::new();
                    env.insert(
                        "CustomAfterMicrosoftCommonTargets".to_string(),
                        "/user/custom.targets".to_string(),
                    );
                    content.project.lsp.0.insert(
                        "roslyn".into(),
                        settings::LspSettings {
                            binary: Some(settings::BinarySettings {
                                path: Some("/fake/roslyn".to_string()),
                                env: Some(env),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    );
                });
            });
        });

        let project = create_project(cx, "/root").await;
        let mut receiver = register_fake_server(
            &project,
            "roslyn",
            Arc::new(Mutex::new(Vec::new())),
            None,
            cx,
        );
        let (_buffer, _lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(PROGRAM, cx)
            })
            .await
            .expect("open Program.cs");
        let server = receiver.next().await.expect("roslyn starts");
        let env = server.binary.env.as_ref().expect("env present");
        assert_eq!(
            env.get("CustomAfterMicrosoftCommonTargets"),
            Some(&"/user/custom.targets".to_string())
        );
        assert_eq!(env.get("VsLsAutoDetect"), None);
        assert_eq!(env.get("VsLsPinnedFile"), None);
    }

    // Case 2: VsLsKeepMigrations=true skips all injection.
    {
        cx.update(|cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    let mut env = BTreeMap::new();
                    env.insert("VsLsKeepMigrations".to_string(), "true".to_string());
                    content.project.lsp.0.insert(
                        "roslyn".into(),
                        settings::LspSettings {
                            binary: Some(settings::BinarySettings {
                                path: Some("/fake/roslyn".to_string()),
                                env: Some(env),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    );
                });
            });
        });

        let project = create_project(cx, "/root").await;
        let mut receiver = register_fake_server(
            &project,
            "roslyn",
            Arc::new(Mutex::new(Vec::new())),
            None,
            cx,
        );
        let (_buffer, _lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(PROGRAM, cx)
            })
            .await
            .expect("open Program.cs");
        let server = receiver.next().await.expect("roslyn starts");
        let env = server.binary.env.as_ref().expect("env present");
        assert_eq!(env.get("VsLsKeepMigrations"), Some(&"true".to_string()));
        assert_eq!(env.get("CustomAfterMicrosoftCommonTargets"), None);
        assert_eq!(env.get("VsLsAutoDetect"), None);
        assert_eq!(env.get("VsLsPinnedFile"), None);
    }

    // Case 3: overriding an individual knob (VsLsAutoDetect=false) preserves it while still
    // injecting targets and pinned file.
    {
        cx.update(|cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    let mut env = BTreeMap::new();
                    env.insert("VsLsAutoDetect".to_string(), "false".to_string());
                    content.project.lsp.0.insert(
                        "roslyn".into(),
                        settings::LspSettings {
                            binary: Some(settings::BinarySettings {
                                path: Some("/fake/roslyn".to_string()),
                                env: Some(env),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    );
                });
            });
        });

        let project = create_project(cx, "/root").await;
        let mut receiver = register_fake_server(
            &project,
            "roslyn",
            Arc::new(Mutex::new(Vec::new())),
            None,
            cx,
        );
        let (_buffer, _lsp_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(PROGRAM, cx)
            })
            .await
            .expect("open Program.cs");
        let server = receiver.next().await.expect("roslyn starts");
        let env = server.binary.env.as_ref().expect("env present");
        assert_eq!(env.get("VsLsAutoDetect"), Some(&"false".to_string()));
        assert!(env.contains_key("CustomAfterMicrosoftCommonTargets"));
        assert!(env.contains_key("VsLsPinnedFile"));
    }
}

#[gpui::test]
async fn pin_and_unpin_with_split_pane_refcount_and_debounce(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("pin-unpin-split");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched.clone(), None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let pane_one = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
    let lsp_store_id = project.read_with(cx, |project, _| project.lsp_store().entity_id());
    let pin_file = pinned_file_path(scratch.path(), lsp_store_id);

    open_tab_in_pane(&workspace, &project, PROGRAM, Some(pane_one.clone()), cx).await;
    let _roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    cx.run_until_parked();
    assert!(
        !pin_file.exists(),
        "normal C# files never create a pin file"
    );
    assert!(watched.lock().expect("watched lock").is_empty());

    // Open two Designer files within the 150 ms debounce window: pin file updates immediately,
    // while Roslyn receives a single coalesced reload after 150 ms.
    let init_tab_pane_one = open_tab_in_pane(
        &workspace,
        &project,
        INIT_DESIGNER,
        Some(pane_one.clone()),
        cx,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("pin file written immediately"),
        format!("{INIT_DESIGNER}\n")
    );
    assert!(
        watched.lock().expect("watched lock").is_empty(),
        "debounce has not elapsed yet"
    );

    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    let add_users_tab = open_tab_in_pane(
        &workspace,
        &project,
        ADD_USERS_DESIGNER,
        Some(pane_one.clone()),
        cx,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("pin file updated immediately"),
        format!("{INIT_DESIGNER}\n{ADD_USERS_DESIGNER}\n")
    );
    assert!(
        watched.lock().expect("watched lock").is_empty(),
        "debounce reset on second open"
    );

    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(
        *watched.lock().expect("watched lock"),
        vec![vec![APP_PROJECT.to_string()]]
    );

    // Open Init.Designer.cs in a second split pane: already pinned, so no extra reload.
    let pane_two = workspace.update_in(cx, |workspace, window, cx| {
        workspace.split_pane(pane_one.clone(), SplitDirection::Right, window, cx)
    });
    let init_tab_pane_two = open_tab_in_pane(
        &workspace,
        &project,
        INIT_DESIGNER,
        Some(pane_two.clone()),
        cx,
    )
    .await;
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(watched.lock().expect("watched lock").len(), 1);

    // Close Init.Designer.cs in pane 1 only: pane 2 still holds it, so it stays pinned.
    close_tab_in_pane(&pane_one, init_tab_pane_one, cx);
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("still pinned by pane 2"),
        format!("{INIT_DESIGNER}\n{ADD_USERS_DESIGNER}\n")
    );
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(watched.lock().expect("watched lock").len(), 1);

    // Close Init.Designer.cs in pane 2: now unpinned immediately, reloads after 150 ms.
    close_tab_in_pane(&pane_two, init_tab_pane_two, cx);
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("Init removed from pin file"),
        format!("{ADD_USERS_DESIGNER}\n")
    );
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(
        *watched.lock().expect("watched lock"),
        vec![vec![APP_PROJECT.to_string()], vec![APP_PROJECT.to_string()],]
    );

    // Close last Designer tab: pin file becomes empty and reloads project once more.
    close_tab_in_pane(&pane_one, add_users_tab, cx);
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("pin file emptied"),
        ""
    );
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(watched.lock().expect("watched lock").len(), 3);
}

#[gpui::test]
async fn auto_detect_pins_only_when_sibling_exists(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("auto-detect");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched.clone(), None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let lsp_store_id = project.read_with(cx, |project, _| project.lsp_store().entity_id());
    let pin_file = pinned_file_path(scratch.path(), lsp_store_id);

    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;
    let _roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    cx.run_until_parked();

    // Orphan timestamped Designer without sibling .cs and WinForms Designer must NOT pin.
    open_tab_in_pane(&workspace, &project, ORPHAN_DESIGNER, None, cx).await;
    open_tab_in_pane(&workspace, &project, WINFORMS_DESIGNER, None, cx).await;
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert!(!pin_file.exists());
    assert!(watched.lock().expect("watched lock").is_empty());

    // Timestamped Designer outside Migrations/ WITH sibling .cs MUST pin.
    open_tab_in_pane(&workspace, &project, AUTO_DESIGNER, None, cx).await;
    assert_eq!(
        std::fs::read_to_string(&pin_file).expect("auto-detected designer pinned"),
        format!("{AUTO_DESIGNER}\n")
    );
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(
        *watched.lock().expect("watched lock"),
        vec![vec![APP_PROJECT.to_string()]]
    );
}

#[gpui::test]
async fn multibuffer_containing_designer_does_not_pin(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("multibuffer");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched.clone(), None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let lsp_store_id = project.read_with(cx, |project, _| project.lsp_store().entity_id());
    let pin_file = pinned_file_path(scratch.path(), lsp_store_id);

    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;
    let _roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    cx.run_until_parked();

    let designer_buffer = project
        .update(cx, |project, cx| {
            let project_path = project
                .find_project_path(INIT_DESIGNER, cx)
                .expect("designer in project");
            project.open_buffer(project_path, cx)
        })
        .await
        .expect("open designer buffer");

    workspace.update_in(cx, |workspace, window, cx| {
        let multi_buffer = cx.new(|cx| {
            let mut multi_buffer = MultiBuffer::new(Capability::ReadWrite);
            multi_buffer.set_excerpts_for_path(
                PathKey::for_buffer(&designer_buffer, cx),
                designer_buffer,
                [Point::new(0, 0)..Point::new(0, 0)],
                2,
                cx,
            );
            multi_buffer
        });
        let editor =
            cx.new(|cx| Editor::for_multibuffer(multi_buffer, Some(project.clone()), window, cx));
        workspace.add_item_to_center(Box::new(editor), window, cx);
    });
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();

    assert!(
        !pin_file.exists(),
        "multibuffer editors must never pin migration designers"
    );
    assert!(watched.lock().expect("watched lock").is_empty());
}

#[gpui::test]
async fn multi_workspace_isolation_and_drop_cleanup(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("multi-workspace");
    init_test_app(cx, scratch.path().clone()).await;

    let project_a = create_project(cx, "/root").await;
    let project_b = create_project(cx, "/root").await;
    let watched_a = Arc::new(Mutex::new(Vec::new()));
    let watched_b = Arc::new(Mutex::new(Vec::new()));
    let mut receiver_a = register_fake_server(&project_a, "roslyn", watched_a.clone(), None, cx);
    let mut receiver_b = register_fake_server(&project_b, "roslyn", watched_b.clone(), None, cx);

    let window_a =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let workspace_a = window_a
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace A");
    let window_b =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_b.clone(), window, cx));
    let workspace_b = window_b
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace B");

    let server_a = {
        let mut cx_a = VisualTestContext::from_window(window_a.into(), cx);
        open_tab_in_pane(&workspace_a, &project_a, PROGRAM, None, &mut cx_a).await;
        let server = receiver_a.next().await.expect("roslyn A starts");
        cx_a.run_until_parked();
        server
    };
    let server_b = {
        let mut cx_b = VisualTestContext::from_window(window_b.into(), cx);
        open_tab_in_pane(&workspace_b, &project_b, PROGRAM, None, &mut cx_b).await;
        let server = receiver_b.next().await.expect("roslyn B starts");
        cx_b.run_until_parked();
        server
    };

    let pin_a = PathBuf::from(
        server_a
            .binary
            .env
            .as_ref()
            .and_then(|env| env.get("VsLsPinnedFile"))
            .expect("workspace A pinned file env"),
    );
    let pin_b = PathBuf::from(
        server_b
            .binary
            .env
            .as_ref()
            .and_then(|env| env.get("VsLsPinnedFile"))
            .expect("workspace B pinned file env"),
    );
    assert_ne!(pin_a, pin_b, "each workspace has its own pin file");

    {
        let mut cx_a = VisualTestContext::from_window(window_a.into(), cx);
        open_tab_in_pane(&workspace_a, &project_a, INIT_DESIGNER, None, &mut cx_a).await;
        cx_a.executor().advance_clock(RELOAD_DEBOUNCE);
        cx_a.run_until_parked();
    }

    assert_eq!(
        std::fs::read_to_string(&pin_a).expect("pin A written"),
        format!("{INIT_DESIGNER}\n")
    );
    assert!(!pin_b.exists(), "workspace B pin file stays untouched");
    assert_eq!(
        *watched_a.lock().expect("watched A"),
        vec![vec![APP_PROJECT.to_string()]]
    );
    assert!(watched_b.lock().expect("watched B").is_empty());

    // Closing workspace A drops its MigrationPinner and removes its pin file.
    drop(workspace_a);
    window_a
        .update(cx, |_, window, _| window.remove_window())
        .expect("remove window A");
    cx.run_until_parked();
    assert!(
        !pin_a.exists(),
        "closing workspace removes its pin file on drop"
    );
}

#[gpui::test]
async fn startup_race_pre_opened_designer_does_not_double_reload(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("startup-pre-opened");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

    // Open Designer tab before Roslyn is registered/started.
    open_tab_in_pane(&workspace, &project, INIT_DESIGNER, None, cx).await;
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();

    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched.clone(), None, cx);
    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;
    let _roslyn_server = roslyn_receiver.next().await.expect("roslyn starts");
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();

    assert!(
        watched.lock().expect("watched lock").is_empty(),
        "designer pinned before Roslyn launch must not trigger a redundant reload"
    );
}

#[gpui::test]
async fn startup_race_mid_startup_open_triggers_catch_up_reload(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("startup-mid-open");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let (gate_tx, gate_rx) = oneshot::channel();
    let gate = Arc::new(Mutex::new(Some(gate_rx)));
    let mut roslyn_receiver =
        register_fake_server(&project, "roslyn", watched.clone(), Some(gate), cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

    // Trigger Roslyn launch; it pauses inside Initialize before LanguageServerAdded fires.
    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;
    let _roslyn_server = roslyn_receiver.next().await.expect("roslyn spawned");
    cx.run_until_parked();

    // Open Designer while Roslyn is still mid-startup and let the 150 ms debounce fire.
    open_tab_in_pane(&workspace, &project, INIT_DESIGNER, None, cx).await;
    cx.executor().advance_clock(RELOAD_DEBOUNCE);
    cx.run_until_parked();
    assert!(
        watched.lock().expect("watched lock").is_empty(),
        "Roslyn is not yet initialized"
    );

    // Finish Roslyn initialization -> LanguageServerAdded triggers catch-up reload.
    gate_tx.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        *watched.lock().expect("watched lock"),
        vec![vec![APP_PROJECT.to_string()]]
    );
}

#[gpui::test]
async fn toggling_setting_at_runtime_restarts_roslyn(cx: &mut TestAppContext) {
    let scratch = ScratchDirectory::new("runtime-toggle");
    init_test_app(cx, scratch.path().clone()).await;

    let project = create_project(cx, "/root").await;
    let watched = Arc::new(Mutex::new(Vec::new()));
    let mut roslyn_receiver = register_fake_server(&project, "roslyn", watched, None, cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    open_tab_in_pane(&workspace, &project, PROGRAM, None, cx).await;

    let first_server = roslyn_receiver.next().await.expect("initial roslyn starts");
    cx.run_until_parked();
    assert!(
        first_server
            .binary
            .env
            .as_ref()
            .is_some_and(|env| env.contains_key("CustomAfterMicrosoftCommonTargets"))
    );

    // Turning the setting off restarts Roslyn without migration env vars.
    cx.update(|_, cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content
                    .dotnet
                    .get_or_insert_default()
                    .exclude_migration_designers = Some(false);
            });
        });
    });
    let second_server = roslyn_receiver
        .next()
        .await
        .expect("roslyn restarts when setting turned off");
    cx.run_until_parked();
    assert_only_workstation_gc(&second_server.binary.env);

    // Turning it back on restarts Roslyn with migration env vars restored.
    cx.update(|_, cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content
                    .dotnet
                    .get_or_insert_default()
                    .exclude_migration_designers = Some(true);
            });
        });
    });
    let third_server = roslyn_receiver
        .next()
        .await
        .expect("roslyn restarts when setting turned back on");
    cx.run_until_parked();
    assert!(
        third_server
            .binary
            .env
            .as_ref()
            .is_some_and(|env| env.contains_key("CustomAfterMicrosoftCommonTargets"))
    );
}

#[test]
fn roslyn_gets_the_workstation_gc_unless_the_environment_already_chooses() {
    use collections::HashMap;

    use crate::migrations::roslyn_gc_environment;

    let workstation: HashMap<String, String> =
        HashMap::from_iter([("DOTNET_gcServer".to_string(), "0".to_string())]);
    assert_eq!(roslyn_gc_environment("roslyn", None), workstation);
    assert_eq!(
        roslyn_gc_environment("roslyn", Some(&HashMap::default())),
        workstation
    );
    let chosen: HashMap<String, String> =
        HashMap::from_iter([("DOTNET_GCSERVER".to_string(), "1".to_string())]);
    assert!(roslyn_gc_environment("roslyn", Some(&chosen)).is_empty());
    assert!(roslyn_gc_environment("omnisharp", None).is_empty());
}
