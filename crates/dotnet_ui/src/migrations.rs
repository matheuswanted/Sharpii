use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use collections::{HashMap, HashSet};
use editor::Editor;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, Subscription, Task, WeakEntity,
};
use language::Buffer;
use lsp::{LanguageServer, LanguageServerId, LanguageServerName, LanguageServerSelector};
use project::{
    LanguageServerEnvContext, Project, buffer_store::BufferStoreEvent, lsp_store::LspStoreEvent,
};
use settings::{RegisterSetting, Settings, SettingsContent, SettingsStore};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::Workspace;

use crate::restore::{ROSLYN_SERVER_NAME, roslyn_servers};

pub(crate) const RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq, RegisterSetting)]
pub struct DotnetSettings {
    pub exclude_migration_designers: bool,
}

impl Settings for DotnetSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let exclude_migration_designers = content
            .dotnet
            .as_ref()
            .and_then(|dotnet| dotnet.exclude_migration_designers)
            .unwrap_or(true);
        Self {
            exclude_migration_designers,
        }
    }
}

/// Where `vsls-migrations.targets` and per-workspace pin files are written. Production uses the
/// application data directory; tests point it at an isolated scratch directory.
#[derive(Clone)]
pub(crate) struct MigrationsDirectory(pub(crate) PathBuf);

impl Global for MigrationsDirectory {}

pub(crate) fn migrations_directory(cx: &App) -> PathBuf {
    cx.try_global::<MigrationsDirectory>()
        .map(|directory| directory.0.clone())
        .unwrap_or_else(|| paths::data_dir().join("dotnet-migrations"))
}

pub(crate) fn pinned_file_path(directory: &Path, lsp_store_id: EntityId) -> PathBuf {
    directory.join(format!(
        "pinned-{}-{}.txt",
        std::process::id(),
        lsp_store_id.as_u64()
    ))
}

#[derive(Default)]
struct StorePinState {
    written: u64,
    project_written: HashMap<PathBuf, u64>,
    server_launch_generation: HashMap<LanguageServerId, u64>,
}

/// Tracks pin-file write generations per `LspStore` against each Roslyn launch so files already
/// pinned before Roslyn spawned do not trigger a redundant project reload, while files opened
/// mid-startup still reload once `LanguageServerAdded` arrives.
#[derive(Default)]
struct PinGenerations(RefCell<HashMap<EntityId, StorePinState>>);

impl Global for PinGenerations {}

impl PinGenerations {
    fn record_write(&self, lsp_store_id: EntityId, affected_projects: &BTreeSet<PathBuf>) -> u64 {
        let mut stores = self.0.borrow_mut();
        let state = stores.entry(lsp_store_id).or_default();
        state.written += 1;
        let generation = state.written;
        for project in affected_projects {
            state.project_written.insert(project.clone(), generation);
        }
        generation
    }

    fn record_launch(&self, lsp_store_id: EntityId, server_id: LanguageServerId) {
        let mut stores = self.0.borrow_mut();
        let state = stores.entry(lsp_store_id).or_default();
        let current = state.written;
        state.server_launch_generation.insert(server_id, current);
    }

    fn launch_generation(&self, lsp_store_id: EntityId, server_id: LanguageServerId) -> u64 {
        self.0
            .borrow()
            .get(&lsp_store_id)
            .and_then(|state| state.server_launch_generation.get(&server_id).copied())
            .unwrap_or(0)
    }

    fn missed_projects_for_server(
        &self,
        lsp_store_id: EntityId,
        server_id: LanguageServerId,
    ) -> BTreeSet<PathBuf> {
        let stores = self.0.borrow();
        let Some(state) = stores.get(&lsp_store_id) else {
            return BTreeSet::new();
        };
        let launch_generation = state
            .server_launch_generation
            .get(&server_id)
            .copied()
            .unwrap_or(0);
        state
            .project_written
            .iter()
            .filter_map(|(project, generation)| {
                (*generation > launch_generation).then(|| project.clone())
            })
            .collect()
    }

    fn remove_server(&self, lsp_store_id: EntityId, server_id: LanguageServerId) {
        if let Some(state) = self.0.borrow_mut().get_mut(&lsp_store_id) {
            state.server_launch_generation.remove(&server_id);
        }
    }

    fn remove_store(&self, lsp_store_id: EntityId) {
        self.0.borrow_mut().remove(&lsp_store_id);
    }
}

pub fn init(cx: &mut App) {
    cx.set_global(PinGenerations::default());
    project::register_language_server_env_hook(roslyn_env_hook, cx);
    project::register_language_server_env_hook(
        |context, _| roslyn_gc_environment(context.server_name.0.as_ref(), context.existing_env),
        cx,
    );
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let project = workspace.project().clone();
        if !project.read(cx).is_local() {
            return;
        }
        let workspace_entity = cx.entity();
        let lsp_store_id = project.read(cx).lsp_store().entity_id();
        let pinner = cx.new(|cx| MigrationPinner::new(workspace_entity, project, cx));
        cx.on_release(move |_, cx| {
            if let Some(generations) = cx.try_global::<PinGenerations>() {
                generations.remove_store(lsp_store_id);
            }
            drop(pinner);
        })
        .detach();
    })
    .detach();
}

fn exclude_migration_designers_enabled(cx: &App) -> bool {
    cx.try_global::<SettingsStore>().map_or(true, |_| {
        DotnetSettings::get_global(cx).exclude_migration_designers
    })
}

const GC_SERVER_VARIABLE: &str = "DOTNET_gcServer";

/// Roslyn's own runtime configuration turns server GC on, which keeps far more memory than the
/// workstation GC for the same work. An environment that already sets the variable is left alone.
pub(crate) fn roslyn_gc_environment(
    server_name: &str,
    existing_env: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let mut env = HashMap::default();
    let already_set = existing_env.is_some_and(|existing| {
        existing
            .keys()
            .any(|name| name.eq_ignore_ascii_case(GC_SERVER_VARIABLE))
    });
    if server_name == ROSLYN_SERVER_NAME && !already_set {
        env.insert(GC_SERVER_VARIABLE.to_string(), "0".to_string());
    }
    env
}

fn roslyn_env_hook(context: &LanguageServerEnvContext, cx: &App) -> HashMap<String, String> {
    if context.server_name.0.as_ref() != ROSLYN_SERVER_NAME {
        return HashMap::default();
    }
    if !exclude_migration_designers_enabled(cx) {
        return HashMap::default();
    }
    if let Some(existing_env) = context.existing_env {
        if existing_env
            .get("CustomAfterMicrosoftCommonTargets")
            .is_some_and(|value| !value.is_empty())
        {
            return HashMap::default();
        }
        if existing_env
            .get("VsLsKeepMigrations")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            return HashMap::default();
        }
    }

    let directory = migrations_directory(cx);
    let Some(targets_path) = dotnet::ensure_targets_file(&directory).log_err() else {
        return HashMap::default();
    };
    let pinned_path = pinned_file_path(&directory, context.lsp_store_id);

    if let Some(generations) = cx.try_global::<PinGenerations>() {
        generations.record_launch(context.lsp_store_id, context.server_id);
    }

    let mut env = HashMap::default();
    env.insert(
        "CustomAfterMicrosoftCommonTargets".to_string(),
        targets_path.to_string_lossy().into_owned(),
    );
    env.insert("VsLsAutoDetect".to_string(), "true".to_string());
    env.insert(
        "VsLsPinnedFile".to_string(),
        pinned_path.to_string_lossy().into_owned(),
    );
    env
}

struct MigrationPinner {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    lsp_store_id: EntityId,
    pinned_file_path: PathBuf,
    pinned_file_written: bool,
    enabled: bool,
    /// Open migration designer absolute paths mapped to their owning `.csproj` absolute path.
    pinned: HashMap<PathBuf, PathBuf>,
    /// Projects awaiting debounced `workspace/didChangeWatchedFiles` mapped to the latest pin
    /// generation that dirtied them.
    pending_reloads: HashMap<PathBuf, u64>,
    reload_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl MigrationPinner {
    fn new(workspace: Entity<Workspace>, project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let lsp_store = project.read(cx).lsp_store();
        let lsp_store_id = lsp_store.entity_id();
        let buffer_store = project.read(cx).buffer_store().clone();
        let pinned_file_path = pinned_file_path(&migrations_directory(cx), lsp_store_id);
        let enabled = exclude_migration_designers_enabled(cx);

        let subscriptions = vec![
            cx.subscribe(&workspace, Self::on_workspace_event),
            cx.subscribe(&buffer_store, Self::on_buffer_store_event),
            cx.subscribe(&lsp_store, Self::on_lsp_store_event),
            cx.observe_global::<SettingsStore>(Self::on_settings_changed),
        ];

        let pinner = cx.entity().downgrade();
        cx.defer(move |cx| {
            pinner.update(cx, |this, cx| this.reconcile(cx)).ok();
        });

        Self {
            workspace: workspace.downgrade(),
            project,
            lsp_store_id,
            pinned_file_path,
            pinned_file_written: false,
            enabled,
            pinned: HashMap::default(),
            pending_reloads: HashMap::default(),
            reload_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn on_workspace_event(
        &mut self,
        _: Entity<Workspace>,
        event: &workspace::Event,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            workspace::Event::ItemAdded { .. }
                | workspace::Event::ItemRemoved { .. }
                | workspace::Event::PaneRemoved
        ) {
            self.reconcile(cx);
        }
    }

    fn on_buffer_store_event(
        &mut self,
        _: Entity<project::buffer_store::BufferStore>,
        event: &BufferStoreEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, BufferStoreEvent::BufferChangedFilePath { .. }) {
            self.reconcile(cx);
        }
    }

    fn on_lsp_store_event(
        &mut self,
        lsp_store: Entity<project::lsp_store::LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::LanguageServerAdded(server_id, name, _)
                if name.0.as_ref() == ROSLYN_SERVER_NAME =>
            {
                if !self.enabled {
                    return;
                }
                let Some(generations) = cx.try_global::<PinGenerations>() else {
                    return;
                };
                let mut missed =
                    generations.missed_projects_for_server(self.lsp_store_id, *server_id);
                // Any project still sitting in `pending_reloads` will be delivered when the active
                // debounce timer fires, so skip it here to avoid notifying twice.
                missed.retain(|project| !self.pending_reloads.contains_key(project));
                if missed.is_empty() {
                    return;
                }
                if let Some(server) = lsp_store.read(cx).language_server_for_id(*server_id) {
                    notify_projects_changed(&server, &missed);
                }
            }
            LspStoreEvent::LanguageServerRemoved(server_id) => {
                if let Some(generations) = cx.try_global::<PinGenerations>() {
                    generations.remove_server(self.lsp_store_id, *server_id);
                }
            }
            _ => {}
        }
    }

    fn on_settings_changed(&mut self, cx: &mut Context<Self>) {
        let new_enabled = exclude_migration_designers_enabled(cx);
        if new_enabled == self.enabled {
            return;
        }
        self.enabled = new_enabled;
        self.pending_reloads.clear();
        self.reload_task = None;

        if new_enabled {
            self.reconcile(cx);
            // Roslyn is about to restart and read the freshly written pin file directly.
            self.pending_reloads.clear();
            self.reload_task = None;
        } else {
            self.pinned.clear();
        }

        if roslyn_servers(self.project.read(cx), cx).is_empty() {
            return;
        }
        let buffers: Vec<Entity<Buffer>> = self
            .project
            .read(cx)
            .buffer_store()
            .read(cx)
            .buffers()
            .collect();
        let only_roslyn = HashSet::from_iter([LanguageServerSelector::Name(LanguageServerName(
            ROSLYN_SERVER_NAME.into(),
        ))]);
        self.project.update(cx, |project, cx| {
            project.restart_language_servers_for_buffers(buffers, only_roslyn, cx);
        });
    }

    fn reconcile(&mut self, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let desired = collect_open_migration_designers(&workspace, &self.project, cx);
        if desired == self.pinned {
            return;
        }

        let mut affected_projects = BTreeSet::new();
        for (file, project) in &desired {
            if self.pinned.get(file) != Some(project) {
                affected_projects.insert(project.clone());
            }
        }
        for (file, project) in &self.pinned {
            if desired.get(file) != Some(project) {
                affected_projects.insert(project.clone());
            }
        }

        self.pinned = desired;
        let content = dotnet::format_pinned_file(self.pinned.keys().map(PathBuf::as_path));
        if dotnet::write_pinned_file_atomic(&self.pinned_file_path, &content)
            .log_err()
            .is_none()
        {
            return;
        }
        self.pinned_file_written = true;

        let generation = cx.try_global::<PinGenerations>().map_or(0, |generations| {
            generations.record_write(self.lsp_store_id, &affected_projects)
        });

        for project in affected_projects {
            self.pending_reloads.insert(project, generation);
        }

        self.reload_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELOAD_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                this.flush_pending_reloads(cx);
            })
            .log_err();
        }));
    }

    fn flush_pending_reloads(&mut self, cx: &mut Context<Self>) {
        self.reload_task = None;
        let pending = std::mem::take(&mut self.pending_reloads);
        if pending.is_empty() || !self.enabled {
            return;
        }

        let servers = roslyn_servers_with_ids(self.project.read(cx), cx);
        if servers.is_empty() {
            return;
        }

        for (server_id, server) in servers {
            let launch_generation = cx.try_global::<PinGenerations>().map_or(0, |generations| {
                generations.launch_generation(self.lsp_store_id, server_id)
            });
            let projects: BTreeSet<PathBuf> = pending
                .iter()
                .filter_map(|(project, generation)| {
                    (*generation > launch_generation).then(|| project.clone())
                })
                .collect();
            if !projects.is_empty() {
                notify_projects_changed(&server, &projects);
            }
        }
    }
}

impl Drop for MigrationPinner {
    fn drop(&mut self) {
        if self.pinned_file_written
            && let Err(error) = std::fs::remove_file(&self.pinned_file_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "failed to remove migration pin file {}: {error}",
                self.pinned_file_path.display()
            );
        }
    }
}

fn collect_open_migration_designers(
    workspace: &Entity<Workspace>,
    project: &Entity<Project>,
    cx: &App,
) -> HashMap<PathBuf, PathBuf> {
    let project_ref = project.read(cx);
    let mut pins = HashMap::default();
    for editor in workspace.read(cx).items_of_type::<Editor>(cx) {
        if let Some((designer_path, owning_project)) =
            classify_open_editor(&editor, project_ref, cx)
        {
            pins.insert(designer_path, owning_project);
        }
    }
    pins
}

fn classify_open_editor(
    editor: &Entity<Editor>,
    project: &Project,
    cx: &App,
) -> Option<(PathBuf, PathBuf)> {
    // Only singleton file editors pin migration designers — never multibuffers such as Project
    // Search, Diagnostics, or Git Diff.
    let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
    let file = buffer.read(cx).file()?;
    let relative_path = file.path();
    if !relative_path
        .file_name()
        .is_some_and(|name| name.ends_with(".Designer.cs"))
    {
        return None;
    }
    let absolute_path = file.as_local()?.abs_path(cx);
    let worktree = project.worktree_for_id(file.worktree_id(cx), cx)?;
    let snapshot = worktree.read(cx).snapshot();
    let project_paths: Vec<&str> = snapshot
        .files(false, 0)
        .map(|entry| entry.path.as_unix_str())
        .filter(|path| dotnet::is_project_file(path))
        .collect();
    let relative_unix = relative_path.as_unix_str();
    let owning_project_relative = dotnet::nearest_project(relative_unix, &project_paths)?;
    let project_directory = owning_project_relative
        .rsplit_once('/')
        .map(|(directory, _)| directory)
        .unwrap_or_default();
    let project_relative_path = if project_directory.is_empty() {
        relative_unix
    } else {
        relative_unix
            .strip_prefix(project_directory)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(relative_unix)
    };
    dotnet::classify_migration_designer(
        Path::new(project_relative_path),
        |sibling_project_relative| {
            let sibling_unix = sibling_project_relative
                .to_string_lossy()
                .replace('\\', "/");
            let worktree_relative = if project_directory.is_empty() {
                sibling_unix
            } else {
                format!("{project_directory}/{sibling_unix}")
            };
            RelPath::from_unix_str(&worktree_relative)
                .ok()
                .is_some_and(|path| {
                    snapshot
                        .entry_for_path(path)
                        .is_some_and(|entry| entry.is_file())
                })
        },
    )?;
    let owning_project_absolute = snapshot.abs_path().join(owning_project_relative);
    Some((absolute_path, owning_project_absolute))
}

fn roslyn_servers_with_ids(
    project: &Project,
    cx: &App,
) -> Vec<(LanguageServerId, Arc<LanguageServer>)> {
    let store = project.lsp_store().read(cx);
    store
        .language_server_statuses()
        .filter(|(_, status)| status.name.0.as_ref() == ROSLYN_SERVER_NAME)
        .filter_map(|(id, _)| store.language_server_for_id(id).map(|server| (id, server)))
        .collect()
}

fn notify_projects_changed(server: &Arc<LanguageServer>, projects: &BTreeSet<PathBuf>) {
    let changes: Vec<lsp::FileEvent> = projects
        .iter()
        .filter_map(|project_path| {
            let uri = lsp::Uri::from_file_path(project_path).ok()?;
            Some(lsp::FileEvent::new(uri, lsp::FileChangeType::CHANGED))
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    server
        .notify::<lsp::notification::DidChangeWatchedFiles>(lsp::DidChangeWatchedFilesParams {
            changes,
        })
        .log_err();
}
