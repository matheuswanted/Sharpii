use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use dap::DapRegistry;
use dotnet::{
    DiscoveryFailure, ExplorerRow, ListedTest, NodeKind, ProjectFile, ProjectTests, ProjectView,
    Solution, SourceLocation, TestResult, TestRowKey, TestState, effective_solution,
    find_declaration_in_text, find_solution_files, format_duration, is_test_run_start,
    merge_results, parse_discovery, parse_progress_line, parse_trx, process_ids, run_failure,
    stack_frames, test_list_arguments, test_run_arguments, visible_rows,
};
use editor::{Editor, EditorEvent};
use fs::Fs;
use futures::StreamExt as _;
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClipboardItem, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, MouseDownEvent, Pixels, Point, Render, SharedString,
    Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions, anchored, deferred,
    px, uniform_list,
};
use project::{Project, WorktreeId};
use settings::{DockSide, IntoGpui, RegisterSetting, Settings, SettingsContent};
use task::TaskContext;
use ui::{
    CommonAnimationExt as _, ContextMenu, IconButtonShape, IconName, IconSize, ListItem,
    ListItemSpacing, Tooltip, prelude::*,
};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    Toast, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotificationId,
};
use worktree::Snapshot;

use crate::{
    launch_profiles::{FileStamp, fingerprint},
    solution_view::stored_solution_file,
    test_lens::{attach_scenario, debug_adapter},
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher},
};

actions!(
    test_explorer,
    [
        /// Toggles focus on the test explorer.
        ToggleFocus,
        /// Runs every test of the solution.
        RunAll,
        /// Runs the tests that failed in the last run.
        RunFailed,
        /// Lists the tests of every project again.
        Refresh,
        /// Collapses every node of the tree.
        CollapseAll,
        /// Stops the run that is going.
        Stop,
    ]
);

/// Longest `--filter` value of one `dotnet test`: below the 32,767 characters of a Windows command line.
const MAX_FILTER_LENGTH: usize = 24_000;
/// Lines of `dotnet` output kept per project.
const OUTPUT_LINES: usize = 5_000;
const PANEL_KEY: &str = "TestExplorer";
const NOT_SET_UP: &str = "the test explorer is not set up";

struct TestExplorerError;

#[derive(Debug, Clone, Copy, PartialEq, RegisterSetting)]
pub struct TestExplorerSettings {
    pub dock: DockSide,
    pub default_width: Pixels,
}

impl Settings for TestExplorerSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let panel = content.test_explorer_panel.as_ref().unwrap();
        Self {
            dock: panel.dock.unwrap(),
            default_width: panel.default_width.unwrap().into_gpui(),
        }
    }
}

enum Discovery {
    Loading,
    Ready(Box<ProjectTests>),
    NeedsBuild,
    Failed(SharedString),
}

struct ProjectEntry {
    /// The csproj relative to the worktree root, `/` separators.
    path: String,
    name: String,
    discovery: Discovery,
    output: VecDeque<String>,
}

struct SolutionChoice {
    worktree_id: WorktreeId,
    files: Vec<String>,
    chosen: Option<String>,
}

struct SolutionTests {
    worktree_id: WorktreeId,
    abs_path: Arc<Path>,
    solution_file: String,
    /// Test projects in solution order. Empty while the solution is read.
    projects: Vec<ProjectEntry>,
    watched: Vec<String>,
    stamps: Vec<FileStamp>,
    _load_task: Option<Task<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Building,
    Testing,
}

struct ActiveRun {
    label: SharedString,
    project: String,
    /// Per project, the tests the run marked running: the progress shown is how many of them have finished.
    planned: Vec<(String, Vec<usize>)>,
    phase: RunPhase,
    cancelled: bool,
    kill: Option<futures::channel::mpsc::UnboundedSender<()>>,
    _task: Task<()>,
}

pub struct TestPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    scroll_handle: UniformListScrollHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    solution: Option<SolutionTests>,
    /// The rows of the last render, which the list reads while it paints.
    rows: Vec<ExplorerRow>,
    /// The solution files of the root and the choice stored for them, read from the key-value store
    /// when they change and on Refresh, not on every worktree event.
    solution_choice: Option<SolutionChoice>,
    discovery_started: bool,
    discovery_queue: VecDeque<(String, bool)>,
    discovery_task: Option<Task<()>>,
    /// Stops the listing that `discovery_task` is reading.
    discovery_kill: Option<futures::channel::mpsc::UnboundedSender<()>>,
    /// Stop was pressed on the listing that is going: its result is dropped.
    discovery_cancelled: bool,
    expanded: HashSet<TestRowKey>,
    selected: Option<TestRowKey>,
    run: Option<ActiveRun>,
    /// The text of the last error toast: a toast's message cannot be read back in a test.
    #[cfg(test)]
    last_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });
    })
    .detach();
}

impl TestPanel {
    pub fn load(
        workspace: WeakEntity<Workspace>,
        cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        cx.spawn(async move |cx| {
            workspace.update_in(cx, |workspace, window, cx| Self::new(workspace, window, cx))
        })
    }

    fn new(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let weak_workspace = workspace.weak_handle();
        cx.new(|cx| {
            let filter_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Filter tests…", window, cx);
                editor
            });
            let subscriptions = vec![
                cx.subscribe_in(&filter_editor, window, |_: &mut Self, _, event, _, cx| {
                    if let EditorEvent::BufferEdited = event {
                        cx.notify();
                    }
                }),
                cx.subscribe(&project, |this, _, event, cx| match event {
                    project::Event::WorktreeAdded(_)
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreeUpdatedEntries(..) => {
                        this.refresh_solution(false, cx)
                    }
                    _ => {}
                }),
            ];
            let mut panel = Self {
                workspace: weak_workspace,
                fs: project.read(cx).fs().clone(),
                project,
                focus_handle: cx.focus_handle(),
                filter_editor,
                scroll_handle: UniformListScrollHandle::new(),
                context_menu: None,
                solution: None,
                rows: Vec::new(),
                solution_choice: None,
                discovery_started: false,
                discovery_queue: VecDeque::new(),
                discovery_task: None,
                discovery_kill: None,
                discovery_cancelled: false,
                expanded: HashSet::default(),
                selected: None,
                run: None,
                #[cfg(test)]
                last_error: None,
                _subscriptions: subscriptions,
            };
            panel.refresh_solution(true, cx);
            panel
        })
    }

    fn has_test_projects(&self) -> bool {
        self.solution
            .as_ref()
            .is_some_and(|solution| !solution.projects.is_empty())
    }

    fn is_running(&self) -> bool {
        self.run.is_some()
    }

    fn has_failed_tests(&self) -> bool {
        !self
            .selections_where(ProjectTests::failed_indices)
            .is_empty()
    }

    fn is_cancelled(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.cancelled)
    }

    /// There is something Stop can end: a run, or a listing that a process is reading.
    fn can_stop(&self) -> bool {
        self.is_running() || self.discovery_task.is_some()
    }

    /// Run and Debug are offered only when nothing runs and no listing is queued or running.
    fn can_start_run(&self) -> bool {
        !self.is_running() && !self.is_discovering()
    }

    /// A listing is queued or running. It reads the DLL that a run's build rewrites, so a run waits.
    fn is_discovering(&self) -> bool {
        self.discovery_task.is_some() || !self.discovery_queue.is_empty()
    }

    fn start_discovery(&mut self, cx: &mut Context<Self>) {
        self.discovery_started = true;
        let paths: Vec<String> = self
            .solution
            .iter()
            .flat_map(|solution| solution.projects.iter().map(|entry| entry.path.clone()))
            .collect();
        for path in paths {
            self.discover(&path, false, cx);
        }
    }

    /// The first visible worktree with a solution file, its chosen (or first) solution, and the
    /// test projects of it. Starts a load only when the watched files changed. The stored choice of
    /// the project panel is read when `reread_choice` is set or the solution files changed.
    fn refresh_solution(&mut self, reread_choice: bool, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let project = project.read(cx);
        if !project.is_local() {
            return self.forget_solution(cx);
        }
        let found = project.visible_worktrees(cx).find_map(|worktree| {
            let worktree = worktree.read(cx);
            let snapshot = worktree.snapshot();
            let names: Vec<&str> = snapshot
                .child_entries(RelPath::empty())
                .filter(|entry| entry.is_file())
                .filter_map(|entry| entry.path.file_name())
                .collect();
            let files: Vec<String> = find_solution_files(&names)
                .into_iter()
                .map(str::to_string)
                .collect();
            (!files.is_empty()).then(|| (worktree.id(), snapshot, files))
        });
        let Some((worktree_id, snapshot, files)) = found else {
            return self.forget_solution(cx);
        };
        let known = self
            .solution_choice
            .as_ref()
            .is_some_and(|choice| choice.worktree_id == worktree_id && choice.files == files);
        if reread_choice || !known {
            self.solution_choice = Some(SolutionChoice {
                worktree_id,
                chosen: stored_solution_file(snapshot.abs_path(), cx),
                files: files.clone(),
            });
        }
        let chosen = self
            .solution_choice
            .as_ref()
            .and_then(|choice| choice.chosen.as_deref());
        let Some(solution_file) = effective_solution(&files, chosen).map(str::to_string) else {
            return self.forget_solution(cx);
        };

        let same = self.solution.as_ref().is_some_and(|solution| {
            solution.worktree_id == worktree_id && solution.solution_file == solution_file
        });
        if !same {
            self.solution = Some(SolutionTests {
                worktree_id,
                abs_path: snapshot.abs_path().clone(),
                watched: vec![solution_file.clone()],
                solution_file: solution_file.clone(),
                projects: Vec::new(),
                stamps: Vec::new(),
                _load_task: None,
            });
            self.expanded.clear();
            self.selected = None;
            self.discovery_queue.clear();
            self.discovery_task = None;
            self.discovery_kill = None;
            self.discovery_cancelled = false;
        }
        let Some(solution) = self.solution.as_mut() else {
            return;
        };
        let stamps = fingerprint(&snapshot, &solution.watched);
        if stamps == solution.stamps {
            return;
        }
        solution.stamps = stamps;
        let fs = self.fs.clone();
        solution._load_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(read_test_projects(snapshot, fs, solution_file))
                .await;
            this.update(cx, |this, cx| {
                this.apply_loaded_projects(worktree_id, loaded, cx)
            })
            .log_err();
        }));
    }

    fn forget_solution(&mut self, cx: &mut Context<Self>) {
        self.solution_choice = None;
        if self.solution.take().is_some() {
            self.selected = None;
            cx.notify();
        }
    }

    fn apply_loaded_projects(
        &mut self,
        worktree_id: WorktreeId,
        loaded: (Vec<TestProject>, Vec<String>, Vec<FileStamp>),
        cx: &mut Context<Self>,
    ) {
        let (projects, watched, stamps) = loaded;
        let Some(solution) = self.solution.as_mut() else {
            return;
        };
        if solution.worktree_id != worktree_id {
            return;
        }
        solution.watched = watched;
        solution.stamps = stamps;
        let mut previous: HashMap<String, ProjectEntry> = solution
            .projects
            .drain(..)
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        let mut to_discover = Vec::new();
        for project in projects {
            match previous.remove(&project.path) {
                Some(entry) => solution.projects.push(entry),
                None => {
                    to_discover.push(project.path.clone());
                    solution.projects.push(ProjectEntry {
                        path: project.path,
                        name: project.name,
                        discovery: Discovery::Loading,
                        output: VecDeque::new(),
                    });
                }
            }
        }
        if self.discovery_started {
            for path in to_discover {
                self.discover(&path, false, cx);
            }
        }
        cx.notify();
    }

    fn project_mut(&mut self, path: &str) -> Option<&mut ProjectEntry> {
        self.solution
            .as_mut()?
            .projects
            .iter_mut()
            .find(|entry| entry.path == path)
    }

    fn absolute_project_path(&self, path: &str) -> Option<PathBuf> {
        Some(self.solution.as_ref()?.abs_path.join(path))
    }

    /// Queues the listing of one project's tests, one `dotnet` at a time. With `build` the project
    /// is restored and built first (the "Build to discover" action); without it the existing
    /// binaries are read. A project that already has a list keeps it while the new one is read.
    fn discover(&mut self, path: &str, build: bool, cx: &mut Context<Self>) {
        if let Some(entry) = self.project_mut(path) {
            if !matches!(entry.discovery, Discovery::Ready(_)) {
                entry.discovery = Discovery::Loading;
            }
        }
        self.discovery_queue.retain(|(queued, _)| queued != path);
        self.discovery_queue.push_back((path.to_string(), build));
        self.next_discovery(cx);
        cx.notify();
    }

    /// Starts the next queued listing. A listing waits while a run is going: both read the DLL that
    /// the run's build rewrites.
    fn next_discovery(&mut self, cx: &mut Context<Self>) {
        if self.discovery_task.is_some() || self.is_running() {
            return;
        }
        let Some((path, build)) = self.discovery_queue.pop_front() else {
            return;
        };
        let is_listed = self.project_mut(&path).is_some();
        let Some(absolute) = self.absolute_project_path(&path).filter(|_| is_listed) else {
            return self.next_discovery(cx);
        };
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            self.finish_discovery(&path, build, Err(anyhow!(NOT_SET_UP)), cx);
            return self.next_discovery(cx);
        };
        let environment = self.environment(&absolute, cx);
        self.discovery_task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let directory = absolute
                    .parent()
                    .map(Path::to_path_buf)
                    .context("the project file has no directory")?;
                let environment = environment.await;
                if this.read_with(cx, |this, _| this.discovery_cancelled)? {
                    return anyhow::Ok(Vec::new());
                }
                let invocation = DotnetInvocation {
                    arguments: test_list_arguments(&absolute.to_string_lossy(), build),
                    directory,
                    environment,
                };
                let mut process = cx.update(|cx| launcher.0.launch(invocation, cx))?;
                let killer = process.killer();
                this.update(cx, |this, _| {
                    if this.discovery_cancelled {
                        killer.unbounded_send(()).ok();
                    }
                    this.discovery_kill = Some(killer);
                })?;
                let mut lines = Vec::new();
                while let Some(event) = process.events.next().await {
                    match event {
                        ProcessEvent::Line(line) => lines.push(line),
                        ProcessEvent::Exited(_) => break,
                    }
                }
                Ok(lines)
            }
            .await;
            this.update(cx, |this, cx| {
                this.discovery_task = None;
                this.discovery_kill = None;
                if std::mem::take(&mut this.discovery_cancelled) {
                    this.stop_loading(&path);
                } else {
                    this.finish_discovery(&path, build, result, cx);
                }
                this.next_discovery(cx);
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Ends the listing that is going and drops the queued ones. A project that has no list yet goes
    /// back to "Build to discover".
    fn cancel_discovery(&mut self, cx: &mut Context<Self>) {
        for (path, _) in std::mem::take(&mut self.discovery_queue) {
            self.stop_loading(&path);
        }
        if self.discovery_task.is_some() {
            self.discovery_cancelled = true;
            if let Some(kill) = &self.discovery_kill {
                kill.unbounded_send(()).ok();
            }
        }
        cx.notify();
    }

    fn stop_loading(&mut self, path: &str) {
        if let Some(entry) = self.project_mut(path)
            && matches!(entry.discovery, Discovery::Loading)
        {
            entry.discovery = Discovery::NeedsBuild;
        }
    }

    fn finish_discovery(
        &mut self,
        path: &str,
        built_first: bool,
        result: Result<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let (failure, lines) = match result {
            Err(error) => (DiscoveryFailure::Failed(format!("{error:#}")), Vec::new()),
            Ok(lines) => match parse_discovery(&lines, built_first) {
                Ok(tests) => return self.apply_listing(path, tests, lines, cx),
                Err(failure) => (failure, lines),
            },
        };
        self.apply_listing_failure(path, failure, lines, cx);
    }

    /// A project that already has a list keeps its tree, states, results and output: a run's output
    /// is not replaced by the list that is read after it.
    fn apply_listing(
        &mut self,
        path: &str,
        tests: Vec<ListedTest>,
        lines: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.project_mut(path) else {
            return;
        };
        let previous = std::mem::replace(&mut entry.discovery, Discovery::Loading);
        let first_listing = !matches!(previous, Discovery::Ready(_));
        entry.discovery = Discovery::Ready(Box::new(match previous {
            Discovery::Ready(previous) => previous.replaced_by(tests),
            _ => ProjectTests::new(tests),
        }));
        if first_listing {
            entry.output = output_tail(lines);
            self.expanded.insert(TestRowKey::Project(path.to_string()));
        }
        cx.notify();
    }

    /// A project that has a list keeps it and the failure goes to a toast; one that has none shows
    /// the failure on its row and its output in the details.
    fn apply_listing_failure(
        &mut self,
        path: &str,
        failure: DiscoveryFailure,
        lines: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.project_mut(path) else {
            return;
        };
        if matches!(entry.discovery, Discovery::Ready(_)) {
            let reason = match &failure {
                DiscoveryFailure::NeedsBuild => "the project is not built",
                DiscoveryFailure::Failed(message) => message.lines().next().unwrap_or_default(),
            };
            let message = format!("Could not list the tests of {} again: {reason}", entry.name);
            return self.show_error(message, cx);
        }
        entry.discovery = match failure {
            DiscoveryFailure::NeedsBuild => Discovery::NeedsBuild,
            DiscoveryFailure::Failed(message) => Discovery::Failed(message.into()),
        };
        if !lines.is_empty() {
            entry.output = output_tail(lines);
        }
        cx.notify();
    }

    fn environment(
        &self,
        directory: &Path,
        cx: &mut Context<Self>,
    ) -> futures::future::Shared<Task<HashMap<String, String>>> {
        use futures::FutureExt as _;
        let task = self.project.update(cx, |project, cx| {
            project.environment().update(cx, |environment, cx| {
                environment
                    .directory_environment(directory.parent().unwrap_or(directory).into(), cx)
            })
        });
        cx.background_spawn(async move { task.await.unwrap_or_default().into_iter().collect() })
            .shared()
    }

    fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        self.discovery_started = true;
        self.refresh_solution(true, cx);
        self.start_discovery(cx);
    }

    fn collapse_all(&mut self, _: &CollapseAll, _: &mut Window, cx: &mut Context<Self>) {
        self.expanded.clear();
        cx.notify();
    }

    fn stop(&mut self, _: &Stop, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut() {
            run.cancelled = true;
            if let Some(kill) = &run.kill {
                kill.unbounded_send(()).ok();
            }
            cx.notify();
        } else if self.is_discovering() {
            self.cancel_discovery(cx);
        }
    }

    fn run_all(&mut self, _: &RunAll, window: &mut Window, cx: &mut Context<Self>) {
        let selections = self.selections_where(|tests| tests.all_indices());
        self.start_run(selections, false, window, cx);
    }

    fn run_failed(&mut self, _: &RunFailed, window: &mut Window, cx: &mut Context<Self>) {
        let selections = self.selections_where(ProjectTests::failed_indices);
        self.start_run(selections, false, window, cx);
    }

    /// `(csproj path, selected indices)` for every ready project with at least one selected test.
    fn selections_where(
        &self,
        select: impl Fn(&ProjectTests) -> Vec<usize>,
    ) -> Vec<(String, Vec<usize>)> {
        self.solution
            .iter()
            .flat_map(|solution| solution.projects.iter())
            .filter_map(|entry| match &entry.discovery {
                Discovery::Ready(tests) => {
                    let selected = select(tests);
                    (!selected.is_empty()).then(|| (entry.path.clone(), selected))
                }
                _ => None,
            })
            .collect()
    }

    fn selection_of(&self, key: &TestRowKey) -> Vec<(String, Vec<usize>)> {
        let project_path = match key {
            TestRowKey::Project(path) => path,
            TestRowKey::Node { project, .. } => project,
        };
        let Some(entry) = self
            .solution
            .iter()
            .flat_map(|solution| solution.projects.iter())
            .find(|entry| &entry.path == project_path)
        else {
            return Vec::new();
        };
        let Discovery::Ready(tests) = &entry.discovery else {
            return Vec::new();
        };
        let indices = match key {
            TestRowKey::Project(_) => tests.all_indices(),
            TestRowKey::Node {
                kind,
                qualified_name,
                ..
            } => tests
                .find_node(*kind, qualified_name)
                .map(|node| node.test_indices.clone())
                .unwrap_or_default(),
        };
        vec![(project_path.clone(), indices)]
    }

    /// Runs the selections one project at a time. Refused while a run is going or a listing is queued
    /// or running: the toolbar and the menus offer Stop or nothing instead.
    fn start_run(
        &mut self,
        selections: Vec<(String, Vec<usize>)>,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_start_run() {
            return;
        }
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            return self.show_error(NOT_SET_UP.to_string(), cx);
        };
        let adapter = debug_adapter(cx);
        if debug && DapRegistry::global(cx).adapter(adapter).is_none() {
            return self.show_error(format!("The {adapter} debug adapter is not installed"), cx);
        }
        let mut steps = Vec::new();
        let mut planned = Vec::new();
        for (path, selected) in selections {
            let Some(entry) = self.project_mut(&path) else {
                continue;
            };
            let Discovery::Ready(tests) = &mut entry.discovery else {
                continue;
            };
            let Some(plan) = tests.plan(&selected, MAX_FILTER_LENGTH) else {
                continue;
            };
            tests.start_run(&plan.running);
            entry.output.clear();
            let running = plan.running;
            let filters: Vec<Option<String>> = if plan.filters.is_empty() {
                vec![None]
            } else {
                plan.filters.into_iter().map(Some).collect()
            };
            planned.push((path.clone(), running));
            steps.push((path, filters));
        }
        let Some((first_project, _)) = steps.first().cloned() else {
            return;
        };
        let Some(worktree_id) = self.solution.as_ref().map(|solution| solution.worktree_id) else {
            return;
        };
        let workspace = self.workspace.clone();
        let fs = self.fs.clone();
        let environments: Vec<_> = steps
            .iter()
            .filter_map(|(path, _)| {
                let absolute = self.absolute_project_path(path)?;
                Some((
                    path.clone(),
                    absolute.clone(),
                    self.environment(&absolute, cx),
                ))
            })
            .collect();
        let label: SharedString = if debug { "Debugging" } else { "Running" }.into();
        let projects_run: Vec<String> = steps.iter().map(|(path, _)| path.clone()).collect();
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut result = Ok(());
            for ((path, filters), (_, absolute, environment)) in steps.into_iter().zip(environments)
            {
                if this
                    .update(cx, |this, _| this.is_cancelled())
                    .unwrap_or(true)
                {
                    break;
                }
                let environment = environment.await;
                let project_run = ProjectRun {
                    panel: this.clone(),
                    workspace: workspace.clone(),
                    launcher: launcher.clone(),
                    fs: fs.clone(),
                    worktree_id,
                    path,
                    absolute,
                    debug,
                    adapter,
                };
                result = project_run.run(filters, environment, cx).await;
                let cancelled = this
                    .update(cx, |this, _| this.is_cancelled())
                    .unwrap_or(true);
                if result.is_err() || cancelled {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                let cancelled = this.is_cancelled();
                this.run = None;
                for entry in this
                    .solution
                    .iter_mut()
                    .flat_map(|solution| solution.projects.iter_mut())
                {
                    if let Discovery::Ready(tests) = &mut entry.discovery {
                        tests.finish_run();
                    }
                }
                match result {
                    Err(error) => this.show_error(format!("{error:#}"), cx),
                    // The build may have changed which tests exist: list them again.
                    Ok(()) if !cancelled => {
                        for path in &projects_run {
                            this.discover(path, false, cx);
                        }
                    }
                    Ok(()) => {}
                }
                // Listings that were queued while the run went start now.
                this.next_discovery(cx);
                cx.notify();
            })
            .log_err();
        });
        self.run = Some(ActiveRun {
            label,
            project: first_project,
            planned,
            phase: RunPhase::Building,
            cancelled: false,
            kill: None,
            _task: task,
        });
        cx.notify();
    }

    fn show_error(&mut self, message: String, cx: &mut Context<Self>) {
        log::error!("dotnet test explorer: {message}");
        #[cfg(test)]
        {
            self.last_error = Some(message.clone());
        }
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(
                    Toast::new(NotificationId::unique::<TestExplorerError>(), message).autohide(),
                    cx,
                );
            })
            .log_err();
    }

    fn on_output(&mut self, path: &str, line: String, cx: &mut Context<Self>) {
        let progress = parse_progress_line(&line);
        if (progress.is_some() || is_test_run_start(&line))
            && let Some(run) = self.run.as_mut()
        {
            run.phase = RunPhase::Testing;
        }
        if let Some(entry) = self.project_mut(path) {
            if let (Some(progress), Discovery::Ready(tests)) = (progress, &mut entry.discovery) {
                tests.apply_progress(&progress);
            }
            if entry.output.len() == OUTPUT_LINES {
                entry.output.pop_front();
            }
            entry.output.push_back(line);
        }
        cx.notify();
    }

    fn apply_results(&mut self, path: &str, results: Vec<TestResult>, cx: &mut Context<Self>) {
        let merged = merge_results(results);
        if let Some(entry) = self.project_mut(path)
            && let Discovery::Ready(tests) = &mut entry.discovery
        {
            tests.apply_results(&merged);
        }
        cx.notify();
    }

    fn visible_rows(&self, cx: &App) -> Vec<ExplorerRow> {
        let Some(solution) = &self.solution else {
            return Vec::new();
        };
        let projects: Vec<ProjectView<'_>> = solution
            .projects
            .iter()
            .map(|entry| ProjectView {
                path: &entry.path,
                name: &entry.name,
                tests: match &entry.discovery {
                    Discovery::Ready(tests) => Some(tests.as_ref()),
                    _ => None,
                },
            })
            .collect();
        visible_rows(
            &projects,
            &self.expanded,
            &self.filter_editor.read(cx).text(cx),
        )
    }

    fn toggle(&mut self, key: &TestRowKey, cx: &mut Context<Self>) {
        if !self.expanded.remove(key) {
            self.expanded.insert(key.clone());
        }
        cx.notify();
    }

    fn select(&mut self, key: TestRowKey, cx: &mut Context<Self>) {
        self.selected = Some(key);
        cx.notify();
    }

    fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        key: TestRowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(key.clone(), cx);
        let panel = cx.entity().downgrade();
        let can_run = self.can_start_run()
            && self
                .selection_of(&key)
                .iter()
                .any(|(_, indices)| !indices.is_empty());
        let has_source = !matches!(
            &key,
            TestRowKey::Node {
                kind: NodeKind::Namespace,
                ..
            }
        );
        let focus_handle = self.focus_handle.clone();
        let name = match &key {
            TestRowKey::Project(path) => path.clone(),
            TestRowKey::Node { qualified_name, .. } => qualified_name.clone(),
        };
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            let run_key = key.clone();
            let debug_key = key.clone();
            let source_key = key.clone();
            let run_panel = panel.clone();
            let debug_panel = panel.clone();
            let source_panel = panel.clone();
            menu.context(focus_handle)
                .when(can_run, |menu| {
                    menu.entry("Run", None, move |window, cx| {
                        run_panel
                            .update(cx, |panel, cx| {
                                let selection = panel.selection_of(&run_key);
                                panel.start_run(selection, false, window, cx);
                            })
                            .log_err();
                    })
                    .entry("Debug", None, move |window, cx| {
                        debug_panel
                            .update(cx, |panel, cx| {
                                let selection = panel.selection_of(&debug_key);
                                panel.start_run(selection, true, window, cx);
                            })
                            .log_err();
                    })
                    .separator()
                })
                .when(has_source, |menu| {
                    menu.entry("Go to Source", None, move |window, cx| {
                        source_panel
                            .update(cx, |panel, cx| panel.go_to_source(&source_key, window, cx))
                            .log_err();
                    })
                })
                .entry("Copy Fully Qualified Name", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                })
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&context_menu, |panel, _, _: &DismissEvent, cx| {
            panel.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    /// Opens the declaration of a class or method (the csproj for a project row). The files that
    /// can hold it are the `.cs` files of the project, those named like the class first; the first
    /// whose text declares it wins.
    fn go_to_source(&mut self, key: &TestRowKey, window: &mut Window, cx: &mut Context<Self>) {
        let (project_path, kind, name) = match key {
            TestRowKey::Project(path) => {
                if let Some(absolute) = self.absolute_project_path(path) {
                    self.open_file(absolute, None, window, cx);
                }
                return;
            }
            TestRowKey::Node {
                project,
                kind,
                qualified_name,
            } => (project.clone(), *kind, qualified_name.clone()),
        };
        let Some((name, is_method)) = self.declaring_name(&project_path, kind, &name) else {
            return;
        };
        let Some(solution) = &self.solution else {
            return;
        };
        let snapshot = self
            .project
            .read(cx)
            .worktree_for_id(solution.worktree_id, cx)
            .map(|worktree| worktree.read(cx).snapshot());
        let Some(snapshot) = snapshot else {
            return;
        };
        let directory = project_path
            .rsplit_once('/')
            .map_or(String::new(), |(directory, _)| format!("{directory}/"));
        let class_name = name
            .rsplit_once('.')
            .filter(|_| is_method)
            .map_or(name.as_str(), |(class, _)| class)
            .rsplit(['.', '+'])
            .next()
            .unwrap_or_default()
            .split('`')
            .next()
            .unwrap_or_default()
            .to_string();
        let files = candidate_files(&snapshot, &directory, &class_name);
        let fs = self.fs.clone();
        let root = snapshot.abs_path().clone();
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    for file in files {
                        let absolute = root.join(&file);
                        let Ok(text) = fs.load(&absolute).await else {
                            continue;
                        };
                        if let Some(position) = find_declaration_in_text(&text, &name, is_method) {
                            return Some((absolute, position));
                        }
                    }
                    None
                })
                .await;
            this.update_in(cx, |this, window, cx| match found {
                Some((absolute, position)) => this.open_file(
                    absolute,
                    Some(text::PointUtf16::new(position.line, position.character)),
                    window,
                    cx,
                ),
                None => this.show_error("The source of this test was not found.".to_string(), cx),
            })
            .log_err();
        })
        .detach();
    }

    /// The name `find_declaration_in_text` looks for, and whether it is a method. A theory row is
    /// its method, whose name the listed test knows.
    fn declaring_name(&self, project: &str, kind: NodeKind, name: &str) -> Option<(String, bool)> {
        match kind {
            NodeKind::Class => Some((name.to_string(), false)),
            NodeKind::Method => Some((name.to_string(), true)),
            NodeKind::Row => {
                let entry = self
                    .solution
                    .as_ref()?
                    .projects
                    .iter()
                    .find(|entry| entry.path == project)?;
                let Discovery::Ready(tests) = &entry.discovery else {
                    return None;
                };
                let test = tests
                    .tests()
                    .iter()
                    .find(|test| test.display_name == name)?;
                Some((test.fully_qualified_name()?, true))
            }
            NodeKind::Namespace => None,
        }
    }

    fn open_file(
        &mut self,
        absolute: PathBuf,
        position: Option<text::PointUtf16>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = open_location(self.workspace.clone(), absolute, position, window, cx);
        cx.spawn(async move |this, cx| {
            if let Err(error) = open.await {
                this.update(cx, |this, cx| this.show_error(format!("{error:#}"), cx))
                    .log_err();
            }
        })
        .detach();
    }
}

/// Opens `absolute` in the workspace (through its project path when the project has one) and moves
/// the cursor to `position`. Resolves to `Ok` at once when the workspace is gone.
pub(crate) fn open_location(
    workspace: WeakEntity<Workspace>,
    absolute: PathBuf,
    position: Option<text::PointUtf16>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    let open = workspace.update(cx, |workspace, cx| {
        let project_path = workspace
            .project()
            .read(cx)
            .find_project_path(&absolute, cx);
        match project_path {
            Some(project_path) => workspace.open_path(project_path, None, true, window, cx),
            None => workspace.open_abs_path(absolute, Default::default(), window, cx),
        }
    });
    let Ok(open) = open else {
        return Task::ready(Ok(()));
    };
    window.spawn(cx, async move |cx| {
        let item = open.await?;
        let Some(position) = position else {
            return Ok(());
        };
        let editor = cx
            .update(|_, cx| item.act_as::<Editor>(cx))?
            .context("expected an editor")?;
        editor.update_in(cx, |editor, window, cx| {
            let point = editor
                .buffer()
                .read(cx)
                .as_singleton()
                .map(|buffer| buffer.read(cx).snapshot().point_utf16_to_point(position));
            if let Some(point) = point {
                editor.go_to_singleton_buffer_point(point, window, cx);
            }
        })?;
        Ok(())
    })
}

/// `.cs` files under `directory` (worktree-relative, with a trailing `/`), outside `bin` and `obj`;
/// those whose file name is `<class_name>.cs` first.
fn candidate_files(snapshot: &Snapshot, directory: &str, class_name: &str) -> Vec<String> {
    let (mut named, mut others): (Vec<String>, Vec<String>) = snapshot
        .entries(false, 0)
        .filter(|entry| entry.is_file() && entry.path.extension() == Some("cs"))
        .map(|entry| entry.path.as_unix_str().to_string())
        .filter(|path| path.starts_with(directory))
        .filter(|path| !path.contains("/bin/") && !path.contains("/obj/"))
        .partition(|path| {
            path.rsplit('/')
                .next()
                .is_some_and(|name| name == format!("{class_name}.cs"))
        });
    named.append(&mut others);
    named
}

fn output_tail(lines: Vec<String>) -> VecDeque<String> {
    lines.into_iter().rev().take(OUTPUT_LINES).rev().collect()
}

struct TestProject {
    path: String,
    name: String,
}

/// The test projects of a solution, the worktree-relative paths read (for the fingerprint), and
/// their stamps. A project that cannot be read is skipped.
async fn read_test_projects(
    snapshot: Snapshot,
    fs: Arc<dyn Fs>,
    solution_file: String,
) -> (Vec<TestProject>, Vec<String>, Vec<FileStamp>) {
    let mut watched = vec![solution_file.clone()];
    let projects = read_test_projects_inner(&snapshot, fs.as_ref(), &solution_file, &mut watched)
        .await
        .log_err()
        .unwrap_or_default();
    let stamps = fingerprint(&snapshot, &watched);
    (projects, watched, stamps)
}

async fn read_test_projects_inner(
    snapshot: &Snapshot,
    fs: &dyn Fs,
    solution_file: &str,
    watched: &mut Vec<String>,
) -> Result<Vec<TestProject>> {
    let root = snapshot.abs_path();
    let text = fs
        .load(&root.join(solution_file))
        .await
        .with_context(|| format!("Could not read {solution_file}"))?;
    let solution = Solution::parse(solution_file, &text)?;
    let mut projects = Vec::new();
    for solution_project in solution.projects() {
        watched.push(solution_project.path.clone());
        let Ok(text) = fs.load(&root.join(&solution_project.path)).await else {
            continue;
        };
        let Some(project_file) = ProjectFile::parse(&text).log_err() else {
            continue;
        };
        if project_file.is_test_project {
            projects.push(TestProject {
                path: solution_project.path.clone(),
                name: solution_project.name.clone(),
            });
        }
    }
    Ok(projects)
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What one project's run needs besides its filters and environment.
struct ProjectRun {
    panel: WeakEntity<TestPanel>,
    workspace: WeakEntity<Workspace>,
    launcher: TestLauncher,
    fs: Arc<dyn Fs>,
    worktree_id: WorktreeId,
    path: String,
    absolute: PathBuf,
    debug: bool,
    adapter: &'static str,
}

impl ProjectRun {
    /// Runs the project's steps (one `dotnet test` per filter): the first builds, the others reuse
    /// it. Nothing is launched once the run is cancelled, and a process launched just before Stop
    /// was pressed is killed at once.
    async fn run(
        &self,
        filters: Vec<Option<String>>,
        mut environment: HashMap<String, String>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        if self.debug {
            environment.insert("VSTEST_HOST_DEBUG".to_string(), "1".to_string());
        }
        let directory = self
            .absolute
            .parent()
            .map(Path::to_path_buf)
            .context("the project file has no directory")?;
        let results_directory = paths::data_dir().join("dotnet-tests").join(format!(
            "{}-{}",
            std::process::id(),
            RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        self.fs.create_dir(&results_directory).await?;
        let mut attached: Vec<u32> = Vec::new();
        let result = async {
            for (step, filter) in filters.into_iter().enumerate() {
                if self.panel.update(cx, |panel, _| panel.is_cancelled())? {
                    break;
                }
                let invocation = DotnetInvocation {
                    arguments: test_run_arguments(
                        &self.absolute.to_string_lossy(),
                        filter.as_deref(),
                        step == 0,
                        &results_directory.to_string_lossy(),
                    ),
                    directory: directory.clone(),
                    environment: environment.clone(),
                };
                let mut process = cx.update(|_, cx| self.launcher.0.launch(invocation, cx))??;
                let killer = process.killer();
                self.panel.update(cx, |panel, _| {
                    if let Some(run) = panel.run.as_mut() {
                        if run.cancelled {
                            killer.unbounded_send(()).ok();
                        }
                        run.kill = Some(killer);
                        run.project = self.path.clone();
                        run.phase = RunPhase::Building;
                    }
                })?;
                let mut output: Vec<String> = Vec::new();
                let mut tests_started = false;
                let mut exit_code = None;
                while let Some(event) = process.events.next().await {
                    let line = match event {
                        ProcessEvent::Line(line) => line,
                        ProcessEvent::Exited(code) => {
                            exit_code = code;
                            break;
                        }
                    };
                    tests_started |=
                        is_test_run_start(&line) || parse_progress_line(&line).is_some();
                    if self.debug {
                        for process_id in process_ids(&line) {
                            if attached.contains(&process_id) {
                                continue;
                            }
                            attached.push(process_id);
                            start_attach_session(
                                self.adapter,
                                &self.workspace,
                                self.worktree_id,
                                &self.path,
                                process_id,
                                cx,
                            )?;
                        }
                    }
                    if output.len() < OUTPUT_LINES {
                        output.push(line.clone());
                    }
                    self.panel
                        .update(cx, |panel, cx| panel.on_output(&self.path, line, cx))?;
                }
                let results =
                    read_results(&self.panel, &self.fs, &self.path, &results_directory, cx).await;
                let cancelled = self.panel.update(cx, |panel, _| {
                    if let Some(run) = panel.run.as_mut() {
                        run.kill = None;
                    }
                    panel.is_cancelled()
                })?;
                if cancelled {
                    // A killed run may leave a TRX that is cut short: a cancelled run reports nothing.
                    results.log_err();
                    break;
                }
                let result_count = results?;
                if let Some(message) = run_failure(&output, tests_started, exit_code, result_count)
                {
                    bail!(message);
                }
            }
            anyhow::Ok(())
        }
        .await;
        self.fs
            .remove_dir(
                &results_directory,
                fs::RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: true,
                },
            )
            .await
            .log_err();
        result
    }
}

fn start_attach_session(
    adapter: &'static str,
    workspace: &WeakEntity<Workspace>,
    worktree_id: WorktreeId,
    project: &str,
    process_id: u32,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let scenario = attach_scenario(adapter, project, process_id);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.start_debug_session(
            scenario,
            TaskContext::default().into(),
            None,
            Some(worktree_id),
            window,
            cx,
        );
    })?;
    Ok(())
}

async fn read_results(
    panel: &WeakEntity<TestPanel>,
    fs: &Arc<dyn Fs>,
    path: &str,
    results_directory: &Path,
    cx: &mut AsyncWindowContext,
) -> Result<usize> {
    let mut entries = fs.read_dir(results_directory).await?;
    let mut results = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry?;
        if entry
            .extension()
            .is_some_and(|extension| extension == "trx")
        {
            let text = fs.load(&entry).await?;
            results.extend(parse_trx(&text).with_context(|| format!("reading {entry:?}"))?);
            fs.remove_file(&entry, Default::default()).await.log_err();
        }
    }
    let result_count = results.len();
    panel.update(cx, |panel, cx| panel.apply_results(path, results, cx))?;
    Ok(result_count)
}

impl EventEmitter<PanelEvent> for TestPanel {}

impl Focusable for TestPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for TestPanel {
    fn persistent_name() -> &'static str {
        "Test Explorer"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        match TestExplorerSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left | DockPosition::Bottom => DockSide::Left,
                DockPosition::Right => DockSide::Right,
            };
            settings.test_explorer_panel.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        TestExplorerSettings::get_global(cx).default_width
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        self.has_test_projects().then_some(IconName::TodoComplete)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Test Explorer")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        8
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if active && !self.discovery_started {
            self.start_discovery(cx);
        }
    }
}

impl Render for TestPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rows = self.visible_rows(cx);
        let busy = !self.can_start_run();
        v_flex()
            .id("test-explorer")
            .key_context("TestExplorer")
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::collapse_all))
            .on_action(cx.listener(Self::stop))
            .on_action(cx.listener(Self::run_all))
            .on_action(cx.listener(Self::run_failed))
            .child(self.render_toolbar(busy, cx))
            .child(self.render_filter(cx))
            .child(self.render_list(window, cx))
            .children(self.render_details(cx))
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl TestPanel {
    fn render_toolbar(&self, busy: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let has_failed = self.has_failed_tests();
        h_flex()
            .p_2()
            .gap_1()
            .h(ui::Tab::container_height(cx))
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(if self.can_stop() {
                IconButton::new("stop", IconName::Stop)
                    .shape(IconButtonShape::Square)
                    .tooltip(Tooltip::text("Stop"))
                    .on_click(cx.listener(|this, _, window, cx| this.stop(&Stop, window, cx)))
                    .into_any_element()
            } else {
                IconButton::new("run-all", IconName::PlayFilled)
                    .shape(IconButtonShape::Square)
                    .disabled(busy)
                    .tooltip(Tooltip::text("Run All"))
                    .on_click(cx.listener(|this, _, window, cx| this.run_all(&RunAll, window, cx)))
                    .into_any_element()
            })
            .child(
                IconButton::new("run-failed", IconName::HistoryRerun)
                    .shape(IconButtonShape::Square)
                    .disabled(busy || !has_failed)
                    .tooltip(Tooltip::text("Run Failed"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run_failed(&RunFailed, window, cx)),
                    ),
            )
            .child(
                IconButton::new("refresh", IconName::RotateCw)
                    .shape(IconButtonShape::Square)
                    .disabled(running)
                    .tooltip(Tooltip::text("Refresh"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.refresh(&Refresh, window, cx)),
                    ),
            )
            .child(
                IconButton::new("collapse-all", IconName::ListCollapse)
                    .shape(IconButtonShape::Square)
                    .tooltip(Tooltip::text("Collapse All"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.collapse_all(&CollapseAll, window, cx)
                    })),
            )
            .children(self.status_label().map(|label| {
                h_flex()
                    .min_w_0()
                    .gap_1()
                    .child(
                        Icon::new(IconName::LoadCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .with_rotate_animation(2),
                    )
                    .child(
                        div().min_w_0().overflow_hidden().child(
                            Label::new(label)
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
            }))
    }

    /// What the toolbar says while something runs: the run and how far it is, or the listing.
    fn status_label(&self) -> Option<String> {
        let Some(run) = self.run.as_ref() else {
            return self
                .discovery_task
                .is_some()
                .then(|| "Listing tests…".to_string());
        };
        let name = self
            .discovery_of(&run.project)
            .map_or(run.project.as_str(), |entry| entry.name.as_str());
        let building = if run.phase == RunPhase::Building {
            " (building)"
        } else {
            ""
        };
        let progress = self
            .run_progress()
            .map(|(done, total)| format!(" {done}/{total}"))
            .unwrap_or_default();
        Some(format!("{} {name}{building}{progress}…", run.label))
    }

    fn render_filter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .p_2()
            .gap_1p5()
            .h(ui::Tab::container_height(cx))
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(self.filter_editor.clone())
    }

    fn render_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.rows.is_empty() {
            return v_flex()
                .p_4()
                .child(Label::new("No tests").color(Color::Muted))
                .into_any_element();
        }
        uniform_list(
            "tests",
            self.rows.len(),
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let first = range.start;
                let rows: Vec<ExplorerRow> = this
                    .rows
                    .get(range)
                    .map(<[ExplorerRow]>::to_vec)
                    .unwrap_or_default();
                rows.iter()
                    .enumerate()
                    .map(|(offset, row)| this.render_row(first + offset, row, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll_handle)
        .flex_1()
        .into_any_element()
    }

    fn render_row(
        &self,
        index: usize,
        row: &ExplorerRow,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = row.key.clone();
        let selected = self.selected.as_ref() == Some(&row.key);
        let focused = selected && self.focus_handle.contains_focused(window, cx);
        let state = row.summary.state();
        let (icon, color) = state_icon(state);
        let toggle_key = key.clone();
        let click_key = key.clone();
        let menu_key = key;
        let expandable = row.expandable;
        div()
            .id(("test-row", index))
            .border_1()
            .border_r_2()
            .rounded_none()
            .when(focused, |row| {
                row.border_color(cx.theme().colors().panel_focused_border)
            })
            .child(
                ListItem::new(("test-row-item", index))
                    .indent_level(row.depth)
                    .indent_step_size(px(20.))
                    .spacing(ListItemSpacing::Dense)
                    .toggle_state(selected)
                    .toggle(expandable.then_some(row.expanded))
                    .on_toggle(cx.listener(move |this, _, _, cx| this.toggle(&toggle_key, cx)))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                        if event.is_right_click() {
                            return;
                        }
                        this.select(click_key.clone(), cx);
                        if expandable {
                            this.toggle(&click_key, cx);
                        }
                    }))
                    .on_secondary_mouse_down(cx.listener(
                        move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_context_menu(event.position, menu_key.clone(), window, cx);
                        },
                    ))
                    .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(Label::new(row.label.clone()))
                    .end_slot(self.render_row_end(row, cx)),
            )
            .into_any_element()
    }
}

impl TestPanel {
    /// Tests of the project being run that have finished, over the tests the run marked running.
    fn run_progress(&self) -> Option<(usize, usize)> {
        let run = self.run.as_ref()?;
        let (_, planned) = run.planned.iter().find(|(path, _)| *path == run.project)?;
        let Discovery::Ready(tests) = &self.discovery_of(&run.project)?.discovery else {
            return None;
        };
        let summary = tests.summary(planned);
        Some((summary.total - summary.running, summary.total))
    }

    /// The result of a row that is one test (a method without theory rows, or a theory row).
    fn leaf_result(&self, key: &TestRowKey) -> Option<&TestResult> {
        let TestRowKey::Node {
            project,
            kind,
            qualified_name,
        } = key
        else {
            return None;
        };
        let Discovery::Ready(tests) = &self.discovery_of(project)?.discovery else {
            return None;
        };
        let [index] = tests
            .find_node(*kind, qualified_name)?
            .test_indices
            .as_slice()
        else {
            return None;
        };
        tests.result(*index)
    }

    fn discovery_of(&self, path: &str) -> Option<&ProjectEntry> {
        self.solution
            .as_ref()?
            .projects
            .iter()
            .find(|entry| entry.path == path)
    }

    /// The count of a row; for a project that has no list yet, its state instead: a spinner while
    /// loading, a "Build to discover" button when nothing is built, a warning when it failed.
    fn render_row_end(&self, row: &ExplorerRow, cx: &mut Context<Self>) -> AnyElement {
        let TestRowKey::Project(path) = &row.key else {
            return match self.leaf_result(&row.key) {
                Some(result) if row.summary.total == 1 => duration_label(result.duration),
                _ => count_label(row),
            };
        };
        let Some(entry) = self.discovery_of(path) else {
            return count_label(row);
        };
        match &entry.discovery {
            Discovery::Ready(_) => count_label(row),
            Discovery::Loading => Icon::new(IconName::LoadCircle)
                .size(IconSize::Small)
                .color(Color::Muted)
                .with_rotate_animation(2)
                .into_any_element(),
            Discovery::NeedsBuild => {
                let path = path.clone();
                Button::new("build-to-discover", "Build to discover")
                    .label_size(LabelSize::Small)
                    .disabled(self.is_running())
                    .on_click(cx.listener(move |this, _, _, cx| this.discover(&path, true, cx)))
                    .into_any_element()
            }
            Discovery::Failed(message) => {
                let message = message.clone();
                div()
                    .id("discovery-failed")
                    .tooltip(Tooltip::text(message))
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .into_any_element()
            }
        }
    }

    /// What the details area shows: the message, stack trace and output of the selected test, or
    /// what the selected project printed.
    fn details_lines(&self) -> Vec<DetailLine> {
        let Some(key) = self.selected.as_ref() else {
            return Vec::new();
        };
        let line = |text: String, color: Color| DetailLine {
            text,
            color,
            location: None,
        };
        let mut lines = Vec::new();
        match key {
            TestRowKey::Project(path) => {
                let Some(entry) = self.discovery_of(path) else {
                    return lines;
                };
                if let Discovery::Failed(message) = &entry.discovery {
                    lines.push(line(message.to_string(), Color::Error));
                }
                for output in entry.output.iter().rev().take(200).rev() {
                    lines.push(line(output.clone(), Color::Muted));
                }
            }
            TestRowKey::Node { .. } => {
                let Some(result) = self.leaf_result(key) else {
                    return lines;
                };
                lines.push(line(
                    format!("Duration: {}", format_duration(result.duration)),
                    Color::Muted,
                ));
                if let Some(message) = &result.message {
                    lines.push(line(message.clone(), Color::Default));
                }
                for frame in stack_frames(result.stack_trace.as_deref().unwrap_or("")) {
                    lines.push(match frame.location {
                        Some(location) => DetailLine {
                            text: frame.text,
                            color: Color::Accent,
                            location: Some(location),
                        },
                        None => line(frame.text, Color::Muted),
                    });
                }
                for output in [&result.stdout, &result.stderr].into_iter().flatten() {
                    lines.push(line(output.clone(), Color::Default));
                }
            }
        }
        lines
    }

    /// Below the list, for the selected row.
    fn render_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let lines = self.details_lines();
        if lines.is_empty() {
            return None;
        }
        let elements: Vec<AnyElement> = lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let label = Label::new(line.text)
                    .color(line.color)
                    .size(LabelSize::Small);
                match line.location {
                    Some(location) => div()
                        .id(("frame", index))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_location(&location, window, cx);
                        }))
                        .child(label)
                        .into_any_element(),
                    None => label.into_any_element(),
                }
            })
            .collect();
        Some(
            v_flex()
                .id("test-details")
                .max_h(px(240.))
                .p_2()
                .gap_0p5()
                .overflow_y_scroll()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .children(elements)
                .into_any_element(),
        )
    }

    /// Opens the file of a stack frame at its line (`SourceLocation::line` is 1-based).
    fn open_location(
        &mut self,
        location: &SourceLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = text::PointUtf16::new(location.line.saturating_sub(1), 0);
        self.open_file(PathBuf::from(&location.path), Some(position), window, cx);
    }
}

struct DetailLine {
    text: String,
    color: Color,
    /// Set for a stack frame that points at a source line.
    location: Option<SourceLocation>,
}

fn count_label(row: &ExplorerRow) -> AnyElement {
    Label::new(row.summary.label())
        .color(Color::Muted)
        .size(LabelSize::Small)
        .into_any_element()
}

fn duration_label(duration: Duration) -> AnyElement {
    Label::new(format_duration(duration))
        .color(Color::Muted)
        .size(LabelSize::Small)
        .into_any_element()
}

fn state_icon(state: TestState) -> (IconName, Color) {
    match state {
        TestState::NotRun => (IconName::Circle, Color::Muted),
        TestState::Running => (IconName::LoadCircle, Color::Accent),
        TestState::Passed => (IconName::Check, Color::Success),
        TestState::Failed => (IconName::XCircle, Color::Error),
        TestState::Skipped => (IconName::Dash, Color::Muted),
    }
}

#[cfg(test)]
#[path = "test_panel_tests.rs"]
mod tests;
