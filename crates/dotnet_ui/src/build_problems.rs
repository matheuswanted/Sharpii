use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Result;
use collections::{HashMap, HashSet};
use dotnet::{
    BuildCommand, BuildDiagnostic, BuildOutcome, BuildPosition, BuildReport, BuildSeverity,
    FileProblems, build_command_arguments, build_report, build_summary, classify_output,
    clean_summary, effective_solution, is_dotnet_directory, is_project_file, merge_incremental,
    nearest_project, parse_build_output, parse_built_outputs,
};
use fs::{Fs, MTime};
use futures::StreamExt as _;
use gpui::{
    Action as _, App, AppContext as _, Context, Entity, EventEmitter, Global,
    InteractiveElement as _, Subscription, Task, WeakEntity, Window, actions,
};
use language::{BufferSnapshot, DiagnosticSourceKind};
use lsp::LanguageServerId;
use project::{Project, ProjectPath, WorktreeId, lsp_store::DocumentDiagnosticsUpdate};
use text::{Bias, PointUtf16, Unclipped};
use ui::ContextMenu;
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{Toast, Workspace, notifications::NotificationId};
use worktree::{PathChange, UpdatedEntriesSet};

use crate::{
    build_output_pane::{BuildOutputPane, ShowBuildOutput},
    build_problems_panel::{BuildProblemsPanel, ToggleBuildProblemsFocus},
    restore::{Restorer, restore_paths},
    solution_view::{
        active_dotnet_worktree, active_solution_worktree, root_file_names, stored_solution_file,
    },
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher, project_environment},
};

actions!(
    dotnet,
    [
        /// Builds the solution and shows its errors and warnings in the diagnostics panel.
        BuildSolution,
        /// Builds the project of the active file and shows its errors and warnings in the
        /// diagnostics panel.
        BuildProject,
        /// Removes the errors and warnings of the last build from the diagnostics panel.
        ClearBuildProblems,
        /// Restores the NuGet packages and makes the C# language server reload the projects.
        Restore,
        /// Cleans and rebuilds the solution and shows its errors and warnings in the diagnostics
        /// panel.
        RebuildSolution,
        /// Cleans and rebuilds the project of the active file (and the projects it references).
        RebuildProject,
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildAction {
    Build,
    Rebuild,
    Clean,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildTarget {
    /// The absolute solution file.
    Solution(PathBuf),
    /// The absolute project file.
    Project(PathBuf),
    /// The projects below a solution folder, relative to the solution, as
    /// `Solution::projects_in_folder` lists them.
    Folder {
        solution: PathBuf,
        projects: Vec<String>,
        name: String,
    },
}

const MAX_BUILD_OUTPUT_LINES: usize = 50_000;

/// Not in the palette: the context menus of the project panel dispatch it.
#[derive(Debug, Clone, PartialEq, gpui::Action)]
#[action(namespace = dotnet, no_json, no_register)]
pub struct RunBuildAction {
    pub action: BuildAction,
    pub target: BuildTarget,
}

/// The group at the top of a row's context menu: Build, Rebuild, Clean and Restore, followed by a
/// separator.
pub(crate) fn build_menu_group(menu: ContextMenu, target: &BuildTarget) -> ContextMenu {
    let suffix = if matches!(target, BuildTarget::Solution(_)) {
        " Solution"
    } else {
        ""
    };
    let mut menu = menu;
    for (label, action) in [
        ("Build", BuildAction::Build),
        ("Rebuild", BuildAction::Rebuild),
        ("Clean", BuildAction::Clean),
        ("Restore", BuildAction::Restore),
    ] {
        menu = menu.action(
            format!("{label}{suffix}"),
            Box::new(RunBuildAction {
                action,
                target: target.clone(),
            }),
        );
    }
    menu
}

/// Where the temporary solution filters of folder builds are written. Production uses the data
/// directory; a test points it at its own.
#[derive(Clone)]
pub(crate) struct FilterDirectory(pub(crate) PathBuf);

impl gpui::Global for FilterDirectory {}

fn filter_directory(cx: &App) -> PathBuf {
    cx.try_global::<FilterDirectory>()
        .map(|directory| directory.0.clone())
        .unwrap_or_else(|| paths::data_dir().join("dotnet-build"))
}

static FILTER_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Never handed out by the language server registry, which counts up from 0, so it cannot collide
/// with a real server and `remove_language_server` never clears it.
pub(crate) const BUILD_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX);

pub(crate) struct BuildProgress;
pub(crate) struct BuildResult;

pub(crate) type ToastAction = Arc<dyn Fn(&mut Window, &mut App)>;

/// What a test reads back about a toast, since the notification view keeps its text private.
#[cfg(test)]
pub(crate) struct ShownToast {
    pub id: NotificationId,
    pub message: String,
    pub autohide: bool,
    pub button: Option<(&'static str, ToastAction)>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct ShownToasts(pub Vec<ShownToast>);

#[cfg(test)]
impl gpui::Global for ShownToasts {}

/// The `BuildProblems` entity of every workspace `init` set up, in creation order.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestProblems(pub Vec<Entity<BuildProblems>>);

#[cfg(test)]
impl gpui::Global for TestProblems {}

/// The workspace is usually mid-update when an action reaches this code, so the toast is shown
/// after the current update ends.
pub(crate) fn show_toast(
    workspace: &WeakEntity<Workspace>,
    id: NotificationId,
    message: impl Into<String>,
    autohide: bool,
    button: Option<(&'static str, ToastAction)>,
    cx: &mut App,
) {
    let message = message.into();
    #[cfg(test)]
    cx.default_global::<ShownToasts>().0.push(ShownToast {
        id: id.clone(),
        message: message.clone(),
        autohide,
        button: button.clone(),
    });
    let workspace = workspace.clone();
    cx.defer(move |cx| {
        workspace
            .update(cx, |workspace, cx| {
                let mut toast = Toast::new(id, message);
                if autohide {
                    toast = toast.autohide();
                }
                if let Some((label, action)) = button {
                    toast = toast.on_click(label, move |window, cx| action(window, cx));
                }
                workspace.show_toast(toast, cx);
            })
            .log_err();
    });
}

pub(crate) fn dismiss_toast(workspace: &WeakEntity<Workspace>, id: NotificationId, cx: &mut App) {
    let workspace = workspace.clone();
    cx.defer(move |cx| {
        workspace
            .update(cx, |workspace, cx| workspace.dismiss_toast(&id, cx))
            .log_err();
    });
}

#[derive(Default)]
struct WorkspaceBuildProblems(Vec<(WeakEntity<Workspace>, Entity<BuildProblems>)>);

impl Global for WorkspaceBuildProblems {}

pub(crate) fn problems_for_workspace(
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Option<Entity<BuildProblems>> {
    cx.try_global::<WorkspaceBuildProblems>()?
        .0
        .iter()
        .find(|(candidate, _)| candidate == workspace)
        .map(|(_, problems)| problems.clone())
}

pub(crate) fn output_for_workspace(
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Option<Entity<BuildOutputPane>> {
    problems_for_workspace(workspace, cx).map(|problems| problems.read(cx).output().clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildProblemsEvent {
    Updated,
}

/// Local projects only: the diagnostics are merged into the language server store of this process.
pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let project = workspace.project().clone();
        if !project.read(cx).is_local() {
            return;
        }
        let weak_workspace = cx.entity().downgrade();
        let problems = cx.new(|cx| BuildProblems::new(weak_workspace.clone(), project.clone(), cx));
        let entries = &mut cx.default_global::<WorkspaceBuildProblems>().0;
        entries.retain(|(existing, _)| existing.upgrade().is_some());
        entries.push((weak_workspace.clone(), problems.clone()));
        let restorer = cx.new(|cx| Restorer::new(weak_workspace, project, cx));
        #[cfg(test)]
        cx.default_global::<TestProblems>().0.push(problems.clone());
        cx.observe(&problems, |_, _, cx| cx.notify()).detach();
        workspace.register_action_renderer(move |div, _, _, cx| {
            if !problems.read(cx).has_dotnet_root {
                return div;
            }
            div.on_action(cx.listener({
                let problems = problems.clone();
                move |_, _: &BuildSolution, window, cx| {
                    problems.update(cx, |problems, cx| {
                        problems.build_solution(BuildCommand::Build, Some(window), cx)
                    })
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                move |_, _: &RebuildSolution, window, cx| {
                    problems.update(cx, |problems, cx| {
                        problems.build_solution(BuildCommand::Rebuild, Some(window), cx)
                    })
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                move |workspace, _: &BuildProject, window, cx| {
                    let active = workspace
                        .active_item(cx)
                        .and_then(|item| item.project_path(cx));
                    problems.update(cx, |problems, cx| {
                        problems.build_project(BuildCommand::Build, active, Some(window), cx)
                    })
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                move |workspace, _: &RebuildProject, window, cx| {
                    let active = workspace
                        .active_item(cx)
                        .and_then(|item| item.project_path(cx));
                    problems.update(cx, |problems, cx| {
                        problems.build_project(BuildCommand::Rebuild, active, Some(window), cx)
                    })
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                let restorer = restorer.clone();
                move |_, action: &RunBuildAction, window, cx| {
                    let command = match action.action {
                        BuildAction::Restore => {
                            let only = restore_paths(&action.target);
                            return restorer
                                .update(cx, |restorer, cx| restorer.run(only, Some(window), cx));
                        }
                        BuildAction::Build => BuildCommand::Build,
                        BuildAction::Rebuild => BuildCommand::Rebuild,
                        BuildAction::Clean => BuildCommand::Clean,
                    };
                    problems.update(cx, |problems, cx| {
                        problems.start(command, action.target.clone(), Some(window), cx)
                    })
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                move |_, _: &ClearBuildProblems, _, cx| {
                    problems.update(cx, |problems, cx| problems.clear(cx))
                }
            }))
            .on_action(cx.listener({
                let problems = problems.clone();
                move |_, _: &ShowBuildOutput, window, cx| {
                    let output = problems.read(cx).output().clone();
                    output.update(cx, |output, cx| output.reveal(true, window, cx));
                }
            }))
            .on_action(cx.listener({
                let restorer = restorer.clone();
                move |_, _: &Restore, window, cx| {
                    restorer.update(cx, |restorer, cx| restorer.run(None, Some(window), cx))
                }
            }))
        });
    })
    .detach();
}

/// Whether a visible worktree root holds a solution file or a `.csproj`.
pub fn has_dotnet_root(project: &Project, cx: &App) -> bool {
    project.visible_worktrees(cx).any(|worktree| {
        let snapshot = worktree.read(cx).snapshot();
        is_dotnet_directory(&root_file_names(&snapshot))
    })
}

pub(crate) struct BuildProblems {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    output: Entity<BuildOutputPane>,
    pub(crate) has_dotnet_root: bool,
    state: BuildState,
    /// Absolute path -> what the build diagnostics hold for it right now (after the duplicates of
    /// the language server were retired). Only paths with at least one diagnostic.
    published: HashMap<PathBuf, Vec<lsp::Diagnostic>>,
    /// The modification time each file had when the build that produced `published` began. A
    /// rescan of the worktree reports every entry as updated, so only a file whose time differs
    /// from this one has really changed.
    stamps: HashMap<PathBuf, MTime>,
    /// The raw diagnostics of the last publish, pruned like `published`: the input of the next
    /// merge. An incremental build only prints the diagnostics of the projects it compiled, so
    /// what the others had stays here.
    known: Vec<BuildDiagnostic>,
    known_files: HashSet<PathBuf>,
    /// Unattached errors without a project suffix per root, kept so the Build Problems panel shows them too.
    unattached_errors_by_root: HashMap<PathBuf, Vec<BuildDiagnostic>>,
    /// Open buffers with unsaved edits hidden until saved or rebuilt.
    hidden_files: HashSet<PathBuf>,
    last_target_by_root: HashMap<PathBuf, BuildTarget>,
    last_directory_by_root: HashMap<PathBuf, String>,
    last_summary_by_root: HashMap<PathBuf, String>,
    last_started_root: Option<PathBuf>,
    last_fallback_root: Option<PathBuf>,
    last_succeeded: Option<bool>,
    /// Output assembly -> its modification time at the end of the last build that named it. The
    /// keys are looked at when the next build starts; the values are what `classify_output`
    /// compares with. Never cleared: after a Clean the files are absent, which reads as compiled.
    output_stamps: HashMap<PathBuf, MTime>,
    /// Files reported as `PathChange::Removed` whose on-disk existence is awaiting verification.
    pending_removed_paths: HashSet<PathBuf>,
    pending_removed_task: Option<Task<()>>,
    _subscription: Subscription,
}

impl EventEmitter<BuildProblemsEvent> for BuildProblems {}

fn diagnostic_belongs_to_root(diagnostic: &BuildDiagnostic, root: &Path) -> bool {
    Path::new(&diagnostic.file).starts_with(root)
        || diagnostic
            .project
            .as_deref()
            .is_some_and(|project| Path::new(project).starts_with(root))
}

/// Everything `finish` needs from a run.
struct FinishedBuild {
    command: BuildCommand,
    target: BuildTarget,
    target_root: PathBuf,
    current: Vec<BuildDiagnostic>,
    outputs: Vec<dotnet::BuiltOutput>,
    exit_code: Option<i32>,
    /// Stat at the start, for the keys of `output_stamps` (an absent file has no entry).
    before: HashMap<PathBuf, MTime>,
    /// Stat at the end, for the paths of the `->` lines.
    after: HashMap<PathBuf, MTime>,
    /// File modification times at the start of the build.
    baseline: HashMap<PathBuf, MTime>,
    /// On-disk modification times of source files named in the build or previous `known` set.
    current_file_stamps: HashMap<PathBuf, MTime>,
    /// Every path stat'd in `current_file_stamps` (so deletions appear as missing from the map).
    checked_source_paths: Vec<PathBuf>,
    /// The absolute project files of every visible worktree, to map outputs to projects.
    project_files: Vec<String>,
}

enum BuildState {
    Idle,
    Running {
        kill: Option<futures::channel::mpsc::UnboundedSender<()>>,
        cancelled: bool,
        _task: Task<()>,
    },
}

impl BuildProblems {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&project, Self::on_project_event);
        let has_dotnet_root = has_dotnet_root(project.read(cx), cx);
        let output = cx.new(|_| BuildOutputPane::new(workspace.clone()));
        Self {
            project,
            workspace,
            output,
            has_dotnet_root,
            state: BuildState::Idle,
            published: HashMap::default(),
            stamps: HashMap::default(),
            known: Vec::new(),
            known_files: HashSet::default(),
            unattached_errors_by_root: HashMap::default(),
            hidden_files: HashSet::default(),
            last_target_by_root: HashMap::default(),
            last_directory_by_root: HashMap::default(),
            last_summary_by_root: HashMap::default(),
            last_started_root: None,
            last_fallback_root: None,
            last_succeeded: None,
            output_stamps: HashMap::default(),
            pending_removed_paths: HashSet::default(),
            pending_removed_task: None,
            _subscription: subscription,
        }
    }

    pub(crate) fn output(&self) -> &Entity<BuildOutputPane> {
        &self.output
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state, BuildState::Running { .. })
    }

    pub(crate) fn last_summary(&self) -> Option<&str> {
        self.last_fallback_root
            .as_ref()
            .and_then(|root| self.last_summary_by_root.get(root))
            .map(String::as_str)
    }

    pub(crate) fn last_summary_for_root(&self, root: Option<&Path>) -> Option<&str> {
        match root {
            Some(root) => self.last_summary_by_root.get(root).map(String::as_str),
            None => self.last_summary(),
        }
    }

    pub(crate) fn panel_diagnostics_for_root(&self, root: Option<&Path>) -> Vec<BuildDiagnostic> {
        let base = self
            .known
            .iter()
            .filter(|diagnostic| {
                !self.hidden_files.contains(Path::new(&diagnostic.file))
                    && root.is_none_or(|root| diagnostic_belongs_to_root(diagnostic, root))
            })
            .cloned();
        match root {
            Some(root) => base
                .chain(
                    self.unattached_errors_by_root
                        .get(root)
                        .into_iter()
                        .flatten()
                        .cloned(),
                )
                .collect(),
            None => base
                .chain(self.unattached_errors_by_root.values().flatten().cloned())
                .collect(),
        }
    }

    pub(crate) fn panel_base_directory(&self) -> Option<&str> {
        self.last_fallback_root
            .as_ref()
            .and_then(|root| self.last_directory_by_root.get(root))
            .map(String::as_str)
    }

    pub(crate) fn panel_base_directory_for_root(&self, root: Option<&Path>) -> Option<&str> {
        match root {
            Some(root) => self.last_directory_by_root.get(root).map(String::as_str),
            None => self.panel_base_directory(),
        }
    }

    fn root_for_directory(&self, directory: &Path, cx: &App) -> PathBuf {
        self.project
            .read(cx)
            .find_worktree(directory, cx)
            .map(|(worktree, _)| worktree.read(cx).abs_path().to_path_buf())
            .unwrap_or_else(|| directory.to_path_buf())
    }

    fn active_root(&self, cx: &App) -> Option<PathBuf> {
        let project = self.project.read(cx);
        let active_worktree = project.active_worktree(cx);
        if let Some(worktree) = active_worktree {
            let root = worktree.read(cx).abs_path().to_path_buf();
            let snapshot = worktree.read(cx).snapshot();
            if is_dotnet_directory(&root_file_names(&snapshot))
                || self.last_summary_by_root.contains_key(&root)
                || self.last_directory_by_root.contains_key(&root)
                || self.last_target_by_root.contains_key(&root)
            {
                return Some(root);
            }
        }
        active_dotnet_worktree(project, cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .or_else(|| self.last_fallback_root.clone())
    }

    pub(crate) fn rebuild_last_or_solution(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(root) = self.active_root(cx)
            && let Some(target) = self.last_target_by_root.get(&root).cloned()
        {
            self.start(BuildCommand::Rebuild, target, window, cx);
        } else {
            self.build_solution(BuildCommand::Rebuild, window, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn known(&self) -> &[BuildDiagnostic] {
        &self.known
    }

    fn on_project_event(
        &mut self,
        _: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                self.refresh_root_flag(cx);
            }
            project::Event::ActiveWorktreeChanged(_) => {
                cx.emit(BuildProblemsEvent::Updated);
            }
            project::Event::WorktreeUpdatedEntries(worktree_id, changes) => {
                self.on_entries_changed(*worktree_id, changes, cx);
            }
            project::Event::BufferEdited { .. } => self.on_buffer_edited(cx),
            project::Event::DiagnosticsUpdated {
                language_server_id,
                paths,
            } if *language_server_id != BUILD_SERVER_ID
                && *language_server_id != crate::test_problems::TEST_SERVER_ID =>
            {
                self.retire_after_update(paths, cx);
            }
            _ => {}
        }
    }

    fn refresh_root_flag(&mut self, cx: &mut Context<Self>) {
        let found = has_dotnet_root(self.project.read(cx), cx);
        if found != self.has_dotnet_root {
            self.has_dotnet_root = found;
            cx.notify();
        }
    }

    /// A change on disk makes the build's diagnostics of that file untrue. The initial scan of a
    /// worktree (`Loaded`) is not a change. A watcher-forced subtree rescan can also emit transient
    /// `Removed` + `Added` pairs while the underlying file on disk did not change, so `Removed`
    /// events for tracked diagnostic files are verified against the filesystem before dropping.
    pub(crate) fn on_entries_changed(
        &mut self,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        if changes
            .iter()
            .any(|(path, _, _)| path.parent().is_none_or(RelPath::is_empty))
        {
            self.refresh_root_flag(cx);
        }
        if self.published.is_empty() && self.known.is_empty() {
            return;
        }
        let Some(worktree) = self.project.read(cx).worktree_for_id(worktree_id, cx) else {
            return;
        };
        let worktree = worktree.read(cx);
        let mut since_publish = Vec::new();
        let mut suspect_removed = Vec::new();
        for (path, _, change) in changes.iter() {
            match change {
                PathChange::Loaded => continue,
                PathChange::Removed => {
                    let absolute = worktree.absolutize(path);
                    if self.published.contains_key(&absolute)
                        || self.known_files.contains(absolute.as_path())
                    {
                        suspect_removed.push(absolute);
                    }
                }
                PathChange::Added | PathChange::Updated | PathChange::AddedOrUpdated => {
                    let current = match worktree.entry_for_path(path) {
                        Some(entry) if entry.is_ignored || !entry.is_file() => continue,
                        Some(entry) => entry.mtime,
                        None => None,
                    };
                    let absolute = worktree.absolutize(path);
                    let unchanged =
                        current.is_some() && self.stamps.get(&absolute).copied() == current;
                    if !unchanged
                        && (self.published.contains_key(&absolute)
                            || self.known_files.contains(absolute.as_path()))
                    {
                        since_publish.push(absolute);
                    }
                }
            }
        }
        self.drop_files(since_publish, cx);
        if !suspect_removed.is_empty() {
            self.verify_removed_files(suspect_removed, cx);
        }
    }

    fn take_known(&mut self) -> Vec<BuildDiagnostic> {
        self.known_files.clear();
        std::mem::take(&mut self.known)
    }

    fn set_known(&mut self, known: Vec<BuildDiagnostic>) {
        self.known_files = known
            .iter()
            .map(|diagnostic| PathBuf::from(&diagnostic.file))
            .collect();
        self.known = known;
    }

    fn retain_known(&mut self, keep: impl Fn(&BuildDiagnostic) -> bool) {
        self.known.retain(|diagnostic| keep(diagnostic));
        self.known_files = self
            .known
            .iter()
            .map(|diagnostic| PathBuf::from(&diagnostic.file))
            .collect();
    }

    fn verify_removed_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.pending_removed_paths.extend(paths);
        if self.pending_removed_task.is_some() {
            return;
        }
        let filesystem = self.project.read(cx).fs().clone();
        self.pending_removed_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let batch = this
                    .update(cx, |this, _| {
                        if this.pending_removed_paths.is_empty() {
                            this.pending_removed_task = None;
                            None
                        } else {
                            Some(this.pending_removed_paths.drain().collect::<Vec<_>>())
                        }
                    })
                    .ok()
                    .flatten();
                let Some(batch) = batch else {
                    break;
                };
                let on_disk = stat_paths(filesystem.as_ref(), batch.clone()).await;
                let still_running = this
                    .update(cx, |this, cx| {
                        let truly_changed_or_removed: Vec<PathBuf> = batch
                            .into_iter()
                            .filter(|path| {
                                let unchanged_on_disk =
                                    on_disk.get(path).zip(this.stamps.get(path)).is_some_and(
                                        |(disk_mtime, known_mtime)| disk_mtime == known_mtime,
                                    );
                                !unchanged_on_disk
                            })
                            .collect();
                        this.drop_files(truly_changed_or_removed, cx);
                        !this.pending_removed_paths.is_empty()
                    })
                    .unwrap_or(false);
                if !still_running {
                    this.update(cx, |this, _| {
                        if this.pending_removed_paths.is_empty() {
                            this.pending_removed_task = None;
                        }
                    })
                    .ok();
                    break;
                }
            }
        }));
    }

    /// The event carries no buffer, so every open buffer with unsaved edits is looked at.
    fn on_buffer_edited(&mut self, cx: &mut Context<Self>) {
        if self.published.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = self
            .project
            .read(cx)
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|buffer| {
                let buffer = buffer.read(cx);
                if !buffer.is_dirty() {
                    return None;
                }
                let path = buffer.file()?.as_local()?.abs_path(cx);
                self.published.contains_key(&path).then_some(path)
            })
            .collect();
        if paths.is_empty() {
            return;
        }
        // The file on disk is what `known` describes, and it did not change: the entries only go
        // from view, so an edit that is undone gets them back with the next build.
        self.hide_files(paths, cx);
    }

    /// Another language server reported on a path the build also reports: the build's copy of the
    /// same diagnostic is removed, not hidden.
    fn retire_after_update(&mut self, paths: &[ProjectPath], cx: &mut Context<Self>) {
        if self.published.is_empty() {
            return;
        }
        let mut updates = Vec::new();
        for project_path in paths {
            let Some(path) = self.project.read(cx).absolute_path(project_path, cx) else {
                continue;
            };
            let Some(current) = self.published.get(&path) else {
                continue;
            };
            let remaining = self.retire_duplicates(&path, current.clone(), cx);
            if remaining.len() == current.len() {
                continue;
            }
            if remaining.is_empty() {
                self.published.remove(&path);
            } else {
                self.published.insert(path.clone(), remaining.clone());
            }
            updates.push((path, remaining));
        }
        self.merge(updates, cx);
    }

    fn build_solution(
        &mut self,
        command: BuildCommand,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let found = active_solution_worktree(self.project.read(cx), cx)
            .map(|(_, snapshot, files)| (snapshot.abs_path().to_path_buf(), files));
        let Some((root, files)) = found else {
            return self.say("No solution file found in this project.", cx);
        };
        let chosen = stored_solution_file(&root, cx);
        let Some(file) = effective_solution(&files, chosen.as_deref()) else {
            return self.say("No solution file found in this project.", cx);
        };
        self.start(command, BuildTarget::Solution(root.join(file)), window, cx);
    }

    fn build_project(
        &mut self,
        command: BuildCommand,
        active: Option<ProjectPath>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = active else {
            return self.say("Open a file of the project to build first.", cx);
        };
        let Some(worktree) = self
            .project
            .read(cx)
            .worktree_for_id(active.worktree_id, cx)
        else {
            return self.say("This file is not in a .NET project.", cx);
        };
        let snapshot = worktree.read(cx).snapshot();
        let project_files: Vec<String> = snapshot
            .files(false, 0)
            .map(|entry| entry.path.as_unix_str().to_string())
            .filter(|path| is_project_file(path))
            .collect();
        let project_files: Vec<&str> = project_files.iter().map(String::as_str).collect();
        let Some(project_file) = nearest_project(active.path.as_unix_str(), &project_files) else {
            return self.say("This file is not in a .NET project.", cx);
        };
        self.start(
            command,
            BuildTarget::Project(snapshot.abs_path().join(project_file)),
            window,
            cx,
        );
    }

    fn say(&self, message: &str, cx: &mut Context<Self>) {
        show_toast(
            &self.workspace,
            NotificationId::unique::<BuildResult>(),
            message,
            true,
            None,
            cx,
        );
    }

    /// The state of every visible worktree, to be read off the foreground.
    fn snapshots(&self, cx: &App) -> Vec<worktree::Snapshot> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).snapshot())
            .collect()
    }

    fn start(
        &mut self,
        command: BuildCommand,
        target: BuildTarget,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state, BuildState::Idle) {
            return self.say("A build is already running.", cx);
        }
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            return self.say(".NET support is not set up.", cx);
        };
        let (label, environment_file, directory) = match &target {
            BuildTarget::Solution(file) | BuildTarget::Project(file) => (
                file.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                file.clone(),
                file.parent().map(Path::to_path_buf),
            ),
            BuildTarget::Folder { solution, name, .. } => (
                name.clone(),
                solution.clone(),
                solution.parent().map(Path::to_path_buf),
            ),
        };
        let filter_file = matches!(target, BuildTarget::Folder { .. })
            .then(|| filter_path(&filter_directory(cx)));
        let build_file = match (&filter_file, &target) {
            (Some(filter), _) => filter.clone(),
            (None, BuildTarget::Solution(file) | BuildTarget::Project(file)) => file.clone(),
            (None, BuildTarget::Folder { solution, .. }) => solution.clone(),
        };
        let environment = project_environment(&self.project, &environment_file, cx);
        let (progress, output_title) = match command {
            BuildCommand::Build => (format!("Building {label}..."), format!("Build {label}")),
            BuildCommand::Rebuild => (format!("Rebuilding {label}..."), format!("Rebuild {label}")),
            BuildCommand::Clean => (format!("Cleaning {label}..."), format!("Clean {label}")),
        };
        let arguments = build_command_arguments(command, &build_file.to_string_lossy());
        let command_text = dotnet::command_line("dotnet", &[], &arguments);
        let target_dir = build_directory(&target);
        let target_root = self.root_for_directory(&target_dir, cx);
        self.last_target_by_root
            .insert(target_root.clone(), target.clone());
        self.last_started_root = Some(target_root.clone());
        self.last_fallback_root = Some(target_root.clone());
        self.output.update(cx, |output, cx| {
            output.begin_run(&output_title, &command_text, window, cx);
        });
        let initial_snapshots = self.snapshots(cx);
        let remembered: Vec<PathBuf> = self.output_stamps.keys().cloned().collect();
        let filesystem = self.project.read(cx).fs().clone();
        let weak_problems = cx.weak_entity();
        show_toast(
            &self.workspace,
            NotificationId::unique::<BuildProgress>(),
            progress,
            false,
            Some((
                "Stop",
                Arc::new(move |_, cx| {
                    weak_problems
                        .update(cx, |problems, cx| problems.stop(cx))
                        .log_err();
                }),
            )),
            cx,
        );
        let report_directory = target_dir.to_string_lossy().into_owned();
        let known_files: Vec<PathBuf> = self
            .known
            .iter()
            .map(|diagnostic| PathBuf::from(&diagnostic.file))
            .collect();
        let output_pane = self.output.clone();
        let task = cx.spawn(async move |this, cx| {
            let baseline = cx
                .background_spawn(async move { collect_stamps(&initial_snapshots) })
                .await;
            let result = async {
                if let (
                    Some(file),
                    BuildTarget::Folder {
                        solution, projects, ..
                    },
                ) = (&filter_file, &target)
                {
                    let (file, solution, projects) =
                        (file.clone(), solution.clone(), projects.clone());
                    cx.background_spawn(async move {
                        write_solution_filter(&file, &solution, &projects)
                    })
                    .await?;
                }
                let environment = environment.await;
                if this.read_with(cx, |this, _| this.is_cancelled())? {
                    return anyhow::Ok(None);
                }
                let directory = directory
                    .ok_or_else(|| anyhow::anyhow!("the build target has no directory"))?;
                let invocation = DotnetInvocation {
                    arguments,
                    directory,
                    environment,
                };
                // The start stat precedes the launch: whatever the process rewrites is then seen
                // as changed by this build.
                let before = stat_paths(filesystem.as_ref(), remembered).await;
                let mut process = cx.update(|cx| launcher.0.launch(invocation, cx))?;
                let killer = process.killer();
                this.update(cx, |this, _| this.set_killer(killer))?;
                let mut lines = Vec::new();
                let mut exit_code = None;
                while let Some(event) = process.events.next().await {
                    match event {
                        ProcessEvent::Line(line) => {
                            let _ = cx.update(|cx| {
                                output_pane.update(cx, |output, cx| output.append_line(&line, cx));
                            });
                            if lines.len() < MAX_BUILD_OUTPUT_LINES {
                                lines.push(line);
                            }
                        }
                        ProcessEvent::Exited(code) => {
                            exit_code = code;
                            break;
                        }
                    }
                }
                let snapshots = this.read_with(cx, |this, cx| this.snapshots(cx))?;
                let (current, outputs, project_files, checked_source_paths) = cx
                    .background_spawn(async move {
                        let current = parse_build_output(&lines);
                        let outputs = parse_built_outputs(&lines);
                        let project_files = project_files(&snapshots);
                        let preliminary = build_report(current.clone(), &report_directory);
                        let mut unique_paths: HashSet<PathBuf> = preliminary
                            .files
                            .into_iter()
                            .map(|file| PathBuf::from(file.path))
                            .collect();
                        unique_paths.extend(known_files);
                        let checked_source_paths: Vec<PathBuf> = unique_paths.into_iter().collect();
                        (current, outputs, project_files, checked_source_paths)
                    })
                    .await;
                let output_paths: Vec<PathBuf> = outputs
                    .iter()
                    .map(|output| PathBuf::from(&output.path))
                    .collect();
                let after = stat_paths(filesystem.as_ref(), output_paths).await;
                let current_file_stamps =
                    stat_paths(filesystem.as_ref(), checked_source_paths.clone()).await;
                anyhow::Ok(Some(FinishedBuild {
                    command,
                    target,
                    target_root,
                    current,
                    outputs,
                    exit_code,
                    before,
                    after,
                    baseline,
                    current_file_stamps,
                    checked_source_paths,
                    project_files,
                }))
            }
            .await;
            if let Some(file) = filter_file {
                cx.background_spawn(async move { remove_filter(&file) })
                    .await;
            }
            this.update(cx, |this, cx| match result {
                Ok(run) => this.finish(run, cx),
                Err(error) => this.fail_to_start(&error, cx),
            })
            .log_err();
        });
        self.state = BuildState::Running {
            kill: None,
            cancelled: false,
            _task: task,
        };
        cx.emit(BuildProblemsEvent::Updated);
    }

    fn is_cancelled(&self) -> bool {
        matches!(
            self.state,
            BuildState::Running {
                cancelled: true,
                ..
            }
        )
    }

    fn set_killer(&mut self, killer: futures::channel::mpsc::UnboundedSender<()>) {
        if let BuildState::Running {
            kill, cancelled, ..
        } = &mut self.state
        {
            if *cancelled {
                killer.unbounded_send(()).ok();
            }
            *kill = Some(killer);
        }
    }

    fn stop(&mut self, _cx: &mut Context<Self>) {
        if let BuildState::Running {
            kill, cancelled, ..
        } = &mut self.state
        {
            *cancelled = true;
            if let Some(kill) = kill {
                kill.unbounded_send(()).ok();
            }
        }
    }

    fn fail_to_start(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.state = BuildState::Idle;
        dismiss_toast(
            &self.workspace,
            NotificationId::unique::<BuildProgress>(),
            cx,
        );
        log::error!("dotnet build problems: {error:#}");
        let message = format!("Could not start dotnet: {}", error.root_cause());
        if let Some(root) = self
            .last_started_root
            .take()
            .or_else(|| self.last_fallback_root.clone())
        {
            self.last_summary_by_root.insert(root, message.clone());
        }
        self.last_succeeded = Some(false);
        self.output
            .update(cx, |output, cx| output.finish_run(&message, false, cx));
        cx.emit(BuildProblemsEvent::Updated);
        self.say(&message, cx);
    }

    /// `run` is `None` when the build was stopped before it started.
    fn finish(&mut self, run: Option<FinishedBuild>, cx: &mut Context<Self>) {
        let BuildState::Running { cancelled, .. } =
            std::mem::replace(&mut self.state, BuildState::Idle)
        else {
            return;
        };
        let started_root = self.last_started_root.take();
        self.pending_removed_paths.clear();
        self.pending_removed_task = None;
        dismiss_toast(
            &self.workspace,
            NotificationId::unique::<BuildProgress>(),
            cx,
        );
        if cancelled {
            let message = "Build stopped.".to_string();
            if let Some(root) = started_root.or_else(|| self.last_fallback_root.clone()) {
                self.last_summary_by_root.insert(root, message.clone());
            }
            self.last_succeeded = Some(false);
            self.output
                .update(cx, |output, cx| output.finish_run(&message, false, cx));
            cx.emit(BuildProblemsEvent::Updated);
            return self.say("Build stopped.", cx);
        }
        let Some(FinishedBuild {
            command,
            target,
            target_root,
            current,
            outputs,
            exit_code,
            before,
            after,
            baseline,
            current_file_stamps,
            checked_source_paths,
            project_files,
        }) = run
        else {
            cx.emit(BuildProblemsEvent::Updated);
            return;
        };
        self.last_fallback_root = Some(target_root.clone());
        if command == BuildCommand::Clean {
            let summary = clean_summary(exit_code);
            let succeeded = exit_code == Some(0);
            self.last_summary_by_root
                .insert(target_root, summary.clone());
            self.last_succeeded = Some(succeeded);
            self.output
                .update(cx, |output, cx| output.finish_run(&summary, succeeded, cx));
            cx.emit(BuildProblemsEvent::Updated);
            return show_toast(
                &self.workspace,
                NotificationId::unique::<BuildResult>(),
                summary,
                succeeded,
                None,
                cx,
            );
        }
        let changed: HashSet<PathBuf> = checked_source_paths
            .into_iter()
            .filter(|path| match baseline.get(path) {
                Some(before_mtime) => current_file_stamps.get(path) != Some(before_mtime),
                None => !current_file_stamps.contains_key(path),
            })
            .collect();
        let directory = build_directory(&target);
        let directory = directory.to_string_lossy();
        self.last_directory_by_root
            .insert(target_root.clone(), directory.to_string());
        let current_report = build_report(current.clone(), &directory);
        let kept_previous = exit_code != Some(0)
            && current_report.files.is_empty()
            && !current_report
                .unattached
                .iter()
                .any(|diagnostic| diagnostic.severity == BuildSeverity::Error);
        let mut unknown_projects = 0;
        let outcome = if kept_previous {
            BuildOutcome {
                exit_code,
                kept_previous: true,
                ..BuildOutcome::default()
            }
        } else {
            let states = outputs
                .iter()
                .map(|output| {
                    let path = PathBuf::from(&output.path);
                    (
                        output.path.clone(),
                        classify_output(
                            self.output_stamps.get(&path),
                            before.get(&path),
                            after.get(&path),
                        ),
                    )
                })
                .collect();
            let previous: Vec<BuildDiagnostic> =
                if command == BuildCommand::Rebuild && matches!(target, BuildTarget::Solution(_)) {
                    self.take_known()
                        .into_iter()
                        .filter(|diagnostic| !diagnostic_belongs_to_root(diagnostic, &target_root))
                        .collect()
                } else {
                    self.take_known()
                };
            let (merged, unknown) = merge_incremental(
                previous,
                current,
                &outputs,
                &states,
                &project_files,
                command == BuildCommand::Rebuild,
            );
            unknown_projects = unknown.len();
            let report = build_report(merged, &directory);
            self.publish(
                &report,
                &target_root,
                exit_code,
                &changed,
                &baseline,
                &current_file_stamps,
                cx,
            )
        };
        let mut outcome = outcome;
        outcome.unknown_projects = unknown_projects;
        // A failed build also names the outputs it did not touch.
        self.output_stamps.extend(after);
        if !outcome.kept_previous {
            let mut next_stamps = baseline;
            next_stamps.extend(current_file_stamps);
            self.stamps = next_stamps;
        }
        log::info!(
            "dotnet build problems: {} errors, {} warnings, {} hidden, {} unknown projects, exit {:?}",
            outcome.errors,
            outcome.warnings,
            outcome.hidden,
            outcome.unknown_projects,
            exit_code
        );
        let summary = build_summary(&outcome);
        let succeeded = exit_code == Some(0);
        self.last_summary_by_root
            .insert(target_root, summary.clone());
        self.last_succeeded = Some(succeeded);
        self.output
            .update(cx, |output, cx| output.finish_run(&summary, succeeded, cx));
        cx.emit(BuildProblemsEvent::Updated);
        let workspace_for_toast = self.workspace.clone();
        let show_problems: Option<(&'static str, ToastAction)> = (outcome.errors > 0).then(|| {
            let action: ToastAction = Arc::new(move |window, cx| {
                let has_panel = workspace_for_toast
                    .read_with(cx, |workspace, cx| {
                        workspace.panel::<BuildProblemsPanel>(cx).is_some()
                    })
                    .unwrap_or(false);
                if has_panel {
                    window.dispatch_action(ToggleBuildProblemsFocus.boxed_clone(), cx);
                } else {
                    window.dispatch_action(diagnostics::Deploy.boxed_clone(), cx);
                }
            });
            ("Show problems", action)
        });
        show_toast(
            &self.workspace,
            NotificationId::unique::<BuildResult>(),
            summary,
            succeeded,
            show_problems,
            cx,
        );
    }

    /// Replaces everything the previous build published with the merged diagnostics of the
    /// problem list.
    fn publish(
        &mut self,
        report: &BuildReport,
        target_root: &Path,
        exit_code: Option<i32>,
        changed: &HashSet<PathBuf>,
        baseline: &HashMap<PathBuf, MTime>,
        current_file_stamps: &HashMap<PathBuf, MTime>,
        cx: &mut Context<Self>,
    ) -> BuildOutcome {
        let mut outcome = BuildOutcome {
            exit_code,
            first_unattached_error: report
                .unattached
                .iter()
                .find(|diagnostic| diagnostic.severity == BuildSeverity::Error)
                .map(unattached_message),
            ..BuildOutcome::default()
        };
        // An unattached warning is shown nowhere, so it is not counted either.
        count(
            &mut outcome,
            report
                .unattached
                .iter()
                .filter(|diagnostic| diagnostic.severity == BuildSeverity::Error),
        );

        let mut shown: HashMap<PathBuf, Vec<lsp::Diagnostic>> = HashMap::default();
        let mut updates: Vec<(PathBuf, Vec<lsp::Diagnostic>)> = Vec::new();
        for file in self.list_files(
            &report.files,
            &mut outcome,
            baseline,
            current_file_stamps,
            cx,
        ) {
            let path = PathBuf::from(&file.path);
            if self.is_edited(&path, changed, cx) {
                outcome.hidden += file.diagnostics.len();
                continue;
            }
            count(&mut outcome, &file.diagnostics);
            let diagnostics = file.diagnostics.iter().map(to_lsp_diagnostic).collect();
            let remaining = self.retire_duplicates(&path, diagnostics, cx);
            updates.push((path.clone(), remaining.clone()));
            if !remaining.is_empty() {
                shown.insert(path, remaining);
            }
        }
        for path in self.published.keys() {
            if path.starts_with(target_root) && !updates.iter().any(|(updated, _)| updated == path)
            {
                updates.push((path.clone(), Vec::new()));
            }
        }
        self.merge(updates, cx);
        self.published
            .retain(|path, _| !path.starts_with(target_root));
        self.published.extend(shown);
        // A file that changed on disk since the build began is left out: the build read another
        // text. A file with unsaved edits stays, hidden above: the disk still holds what the build
        // read, and the entries return when the edits are undone. An unattached diagnostic stays
        // when its project is known.
        self.hidden_files
            .retain(|path| !path.starts_with(target_root));
        let mut known = Vec::new();
        for file in &report.files {
            if !changed.contains(Path::new(&file.path)) {
                if self.is_edited(Path::new(&file.path), changed, cx) {
                    self.hidden_files.insert(PathBuf::from(&file.path));
                }
                known.extend(file.diagnostics.iter().cloned());
            }
        }
        known.extend(
            report
                .unattached
                .iter()
                .filter(|diagnostic| diagnostic.project.is_some())
                .cloned(),
        );
        self.set_known(known);
        let unattached = report
            .unattached
            .iter()
            .filter(|diagnostic| {
                diagnostic.severity == BuildSeverity::Error && diagnostic.project.is_none()
            })
            .cloned()
            .collect::<Vec<_>>();
        self.unattached_errors_by_root
            .insert(target_root.to_path_buf(), unattached);
        outcome
    }

    /// Keeps the files the status bar would count (a visible, non-ignored worktree entry). The
    /// others are generated files or files outside every worktree, such as the SDK's `.targets`
    /// files, whose errors say why a build failed. An error there moves to the project file named
    /// in its `[project]` suffix, at line 1 like any project-level diagnostic. With no such project
    /// it is counted and the toast names it. Warnings there are counted as not shown.
    fn list_files(
        &self,
        files: &[FileProblems],
        outcome: &mut BuildOutcome,
        baseline: &HashMap<PathBuf, MTime>,
        current_file_stamps: &HashMap<PathBuf, MTime>,
        cx: &App,
    ) -> Vec<FileProblems> {
        let mut listed = Vec::new();
        let mut moved: Vec<(String, BuildDiagnostic)> = Vec::new();
        for file in files {
            if self.is_listed(Path::new(&file.path), baseline, current_file_stamps, cx) {
                listed.push(file.clone());
                continue;
            }
            for diagnostic in &file.diagnostics {
                if diagnostic.severity == BuildSeverity::Warning {
                    outcome.hidden += 1;
                    continue;
                }
                let project = diagnostic.project.as_ref().filter(|project| {
                    self.is_listed(Path::new(project), baseline, current_file_stamps, cx)
                });
                match project {
                    Some(project) => moved.push((project.clone(), diagnostic.clone())),
                    None => {
                        outcome.errors += 1;
                        outcome
                            .first_unattached_error
                            .get_or_insert_with(|| unattached_message(diagnostic));
                    }
                }
            }
        }
        for (project, mut diagnostic) in moved {
            diagnostic.position = Some(BuildPosition {
                line: 1,
                column: 1,
                end: None,
            });
            match listed.iter_mut().find(|file| file.path == project) {
                Some(file) => file.diagnostics.push(diagnostic),
                None => listed.push(FileProblems {
                    path: project,
                    diagnostics: vec![diagnostic],
                }),
            }
        }
        listed
    }

    fn is_listed(
        &self,
        path: &Path,
        baseline: &HashMap<PathBuf, MTime>,
        current_file_stamps: &HashMap<PathBuf, MTime>,
        cx: &App,
    ) -> bool {
        let Some((worktree, relative)) = self.project.read(cx).find_worktree(path, cx) else {
            return false;
        };
        let worktree = worktree.read(cx);
        if !worktree.is_visible() {
            return false;
        }
        if let Some(entry) = worktree.entry_for_path(&relative) {
            return !entry.is_ignored;
        }
        // Transient mid-rescan eviction: the file was part of the worktree when the build started
        // and is still present on disk.
        baseline.contains_key(path) && current_file_stamps.contains_key(path)
    }

    /// The build no longer describes the file: it has unsaved edits, or it changed since the build
    /// began.
    fn is_edited(&self, path: &Path, changed: &HashSet<PathBuf>, cx: &App) -> bool {
        if changed.contains(path) {
            return true;
        }
        let project = self.project.read(cx);
        let Some((worktree, relative)) = project.find_worktree(path, cx) else {
            return false;
        };
        let project_path = ProjectPath {
            worktree_id: worktree.read(cx).id(),
            path: relative,
        };
        project
            .get_open_buffer(&project_path, cx)
            .is_some_and(|buffer| buffer.read(cx).is_dirty())
    }

    /// Removes the diagnostics another server reports in the open, unedited buffer of `path`: the
    /// same code at the same start row and column, both as Zed stores them. A closed file has no
    /// buffer to compare with.
    fn retire_duplicates(
        &self,
        path: &Path,
        mut diagnostics: Vec<lsp::Diagnostic>,
        cx: &App,
    ) -> Vec<lsp::Diagnostic> {
        let project = self.project.read(cx);
        let Some((worktree, relative)) = project.find_worktree(path, cx) else {
            return diagnostics;
        };
        let project_path = ProjectPath {
            worktree_id: worktree.read(cx).id(),
            path: relative,
        };
        let Some(buffer) = project.get_open_buffer(&project_path, cx) else {
            return diagnostics;
        };
        let buffer = buffer.read(cx);
        if buffer.is_dirty() {
            return diagnostics;
        }
        let snapshot = buffer.snapshot();
        let reported_elsewhere: Vec<(String, u32, u32)> = snapshot
            .diagnostic_groups(None)
            .into_iter()
            .filter(|(server_id, _)| {
                *server_id != BUILD_SERVER_ID && *server_id != crate::test_problems::TEST_SERVER_ID
            })
            .filter_map(|(_, group)| {
                let group = group.resolve::<PointUtf16>(&snapshot);
                let entry = group.entries.get(group.primary_ix)?;
                Some((
                    code_text(entry.diagnostic.code.as_ref()?),
                    entry.range.start.row,
                    entry.range.start.column,
                ))
            })
            .collect();
        diagnostics.retain(|diagnostic| {
            let Some(code) = diagnostic.code.as_ref().map(code_text) else {
                return true;
            };
            let start = stored_start(&snapshot, &diagnostic.range);
            !reported_elsewhere.contains(&(code, start.row, start.column))
        });
        diagnostics
    }

    /// The files changed on disk: what the build said about them is untrue, here and in the next
    /// merge.
    fn drop_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let dropped: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        self.retain_known(|diagnostic| !dropped.contains(Path::new(&diagnostic.file)));
        self.hidden_files
            .retain(|path| !dropped.contains(path.as_path()));
        self.hide_files(paths, cx);
    }

    /// One empty update per path that was published.
    fn hide_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut hidden_any = false;
        for path in &paths {
            if self.hidden_files.insert(path.clone()) {
                hidden_any = true;
            }
        }
        let updates: Vec<_> = paths
            .into_iter()
            .filter(|path| self.published.remove(path).is_some())
            .map(|path| (path, Vec::new()))
            .collect();
        let emitted = !updates.is_empty() || hidden_any;
        self.merge(updates, cx);
        if emitted {
            cx.emit(BuildProblemsEvent::Updated);
        }
    }

    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        let multi_worktree = self.project.read(cx).visible_worktrees(cx).count() > 1;
        let scoped_root = if multi_worktree {
            self.active_root(cx)
        } else {
            None
        };
        if let Some(root) = scoped_root {
            let had_known = self
                .known
                .iter()
                .any(|diagnostic| diagnostic_belongs_to_root(diagnostic, &root));
            let had_unattached = self
                .unattached_errors_by_root
                .get(&root)
                .is_some_and(|errors| !errors.is_empty());
            let paths: Vec<PathBuf> = self
                .published
                .keys()
                .filter(|path| path.starts_with(&root))
                .cloned()
                .collect();
            let had_any = had_known || had_unattached || !paths.is_empty();
            self.retain_known(|diagnostic| !diagnostic_belongs_to_root(diagnostic, &root));
            self.unattached_errors_by_root.remove(&root);
            self.hidden_files.retain(|path| !path.starts_with(&root));
            if paths.is_empty() {
                if had_any {
                    cx.emit(BuildProblemsEvent::Updated);
                }
                return;
            }
            self.drop_files(paths, cx);
            cx.emit(BuildProblemsEvent::Updated);
            self.say("Build problems cleared.", cx);
            return;
        }
        let had_any = !self.known.is_empty()
            || !self.unattached_errors_by_root.is_empty()
            || !self.published.is_empty();
        self.set_known(Vec::new());
        self.unattached_errors_by_root.clear();
        self.hidden_files.clear();
        if self.published.is_empty() {
            if had_any {
                cx.emit(BuildProblemsEvent::Updated);
            }
            return;
        }
        let paths = self.published.keys().cloned().collect();
        self.drop_files(paths, cx);
        cx.emit(BuildProblemsEvent::Updated);
        self.say("Build problems cleared.", cx);
    }

    /// One `merge_lsp_diagnostics` call that replaces, per path, whatever the build server id held.
    fn merge(&self, updates: Vec<(PathBuf, Vec<lsp::Diagnostic>)>, cx: &mut Context<Self>) {
        merge_server_diagnostics(&self.project, BUILD_SERVER_ID, updates, cx);
    }
}

/// One `merge_lsp_diagnostics` call that replaces, per path, whatever `server_id` held there: the
/// build and the failed tests each publish under a server id of their own.
pub(crate) fn merge_server_diagnostics(
    project: &Entity<Project>,
    server_id: LanguageServerId,
    updates: Vec<(PathBuf, Vec<lsp::Diagnostic>)>,
    cx: &mut App,
) {
    if updates.is_empty() {
        return;
    }
    let updates: Vec<DocumentDiagnosticsUpdate<lsp::PublishDiagnosticsParams>> = updates
        .into_iter()
        .filter_map(|(path, diagnostics)| {
            let uri = lsp::Uri::from_file_path(&path)
                .map_err(|()| log::warn!("not a file path: {}", path.display()))
                .ok()?;
            Some(DocumentDiagnosticsUpdate {
                diagnostics: lsp::PublishDiagnosticsParams {
                    uri,
                    diagnostics,
                    version: None,
                },
                result_id: None,
                registration_id: None,
                server_id,
                disk_based_sources: Cow::Borrowed(&[]),
            })
        })
        .collect();
    project
        .update(cx, |project, cx| {
            project.lsp_store().update(cx, |store, cx| -> Result<()> {
                store.merge_lsp_diagnostics(
                    DiagnosticSourceKind::Other,
                    updates,
                    |_, _, _| false,
                    cx,
                )
            })
        })
        .log_err();
}

/// The directory relative diagnostics are resolved against: where the build ran.
fn build_directory(target: &BuildTarget) -> PathBuf {
    let file = match target {
        BuildTarget::Solution(file) | BuildTarget::Project(file) => file,
        BuildTarget::Folder { solution, .. } => solution,
    };
    file.parent().unwrap_or(file).to_path_buf()
}

/// The modification time of each path that exists; a missing file or an error is absent.
async fn stat_paths(filesystem: &dyn Fs, paths: Vec<PathBuf>) -> HashMap<PathBuf, MTime> {
    let mut stamps = HashMap::default();
    for path in paths {
        if let Ok(Some(metadata)) = filesystem.metadata(&path).await {
            stamps.insert(path, metadata.mtime);
        }
    }
    stamps
}

/// Where the next solution filter goes in `directory`.
fn filter_path(directory: &Path) -> PathBuf {
    directory.join(format!(
        "{}-{}.slnf",
        std::process::id(),
        FILTER_COUNTER.fetch_add(1, Ordering::SeqCst)
    ))
}

/// Writes the solution filter `file`, which lists `projects` of `solution`.
fn write_solution_filter(file: &Path, solution: &Path, projects: &[String]) -> Result<()> {
    if let Some(directory) = file.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let filter = serde_json::json!({
        "solution": { "path": solution.to_string_lossy(), "projects": projects }
    });
    std::fs::write(file, serde_json::to_vec(&filter)?)?;
    Ok(())
}

/// The modification time of every listed file, which is what the build is about to read.
fn collect_stamps(snapshots: &[worktree::Snapshot]) -> HashMap<PathBuf, MTime> {
    let mut stamps = HashMap::default();
    for snapshot in snapshots {
        for entry in snapshot.files(false, 0) {
            if let Some(mtime) = entry.mtime {
                stamps.insert(snapshot.absolutize(&entry.path), mtime);
            }
        }
    }
    stamps
}

/// The absolute project files of the worktrees.
fn project_files(snapshots: &[worktree::Snapshot]) -> Vec<String> {
    let mut files = Vec::new();
    for snapshot in snapshots {
        for entry in snapshot.files(false, 0) {
            if is_project_file(entry.path.as_unix_str()) {
                files.push(
                    snapshot
                        .absolutize(&entry.path)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    files
}

fn remove_filter(file: &Path) {
    std::fs::remove_file(file).log_err();
}

fn count<'a>(
    outcome: &mut BuildOutcome,
    diagnostics: impl IntoIterator<Item = &'a BuildDiagnostic>,
) {
    for diagnostic in diagnostics {
        match diagnostic.severity {
            BuildSeverity::Error => outcome.errors += 1,
            BuildSeverity::Warning => outcome.warnings += 1,
        }
    }
}

fn unattached_message(diagnostic: &BuildDiagnostic) -> String {
    format!("{}: {}", diagnostic.code, diagnostic.message)
}

/// Where Zed keeps the start of `range` in `snapshot`: clipped to the text, and a zero-width range
/// at the end of a line moved back one column (`LspStore::update_buffer_diagnostics`). The other
/// server's entries are read back from the buffer in that form, so the build's are compared in it.
fn stored_start(snapshot: &BufferSnapshot, range: &lsp::Range) -> PointUtf16 {
    let clip = |position: lsp::Position, bias| {
        snapshot.clip_point_utf16(
            Unclipped(PointUtf16::new(position.line, position.character)),
            bias,
        )
    };
    let start = clip(range.start, Bias::Left);
    let end = clip(range.end, Bias::Right);
    if start != end {
        return start;
    }
    let widened = clip(lsp::Position::new(end.row, end.column + 1), Bias::Right);
    if start == widened && start.column > 0 {
        clip(lsp::Position::new(start.row, start.column - 1), Bias::Left)
    } else {
        start
    }
}

fn code_text(code: &lsp::NumberOrString) -> String {
    match code {
        lsp::NumberOrString::String(code) => code.clone(),
        lsp::NumberOrString::Number(number) => number.to_string(),
    }
}

/// A position-less diagnostic stays at (0, 0), the start of the file.
fn to_lsp_diagnostic(diagnostic: &BuildDiagnostic) -> lsp::Diagnostic {
    let ((start_line, start_column), (end_line, end_column)) = diagnostic
        .position
        .map(|position| position.zero_based())
        .unwrap_or_default();
    lsp::Diagnostic {
        range: lsp::Range::new(
            lsp::Position::new(start_line, start_column),
            lsp::Position::new(end_line, end_column),
        ),
        severity: Some(match diagnostic.severity {
            BuildSeverity::Error => lsp::DiagnosticSeverity::ERROR,
            BuildSeverity::Warning => lsp::DiagnosticSeverity::WARNING,
        }),
        code: Some(lsp::NumberOrString::String(diagnostic.code.clone())),
        source: Some("dotnet build".to_string()),
        message: lsp::DiagnosticMessage::String(diagnostic.message.clone()),
        ..lsp::Diagnostic::default()
    }
}
