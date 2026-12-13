use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use dotnet::{
    BuildDiagnostic, DiscoveryFailure, ExplorerRow, ListedTest, NodeKind, ProjectFile,
    ProjectTests, ProjectView, RunFailure, RunFailureKind, RunPlan, Solution, SourceTest, Summary,
    TestBuildMode, TestLocation, TestResult, TestRowKey, TestRunner, TestState, TestTarget,
    TranscriptLeaf, TreeSource, command_line, compiler_errors, effective_solution,
    find_declaration_in_text, format_duration, group_transcript, is_host_abort, is_test_run_start,
    leaf_transcript, merge_results, needs_restore_fallback, no_tests_ran_message, parse_discovery,
    parse_progress_line, parse_trx, process_ids, run_failure, run_output_header, short_test_name,
    sole_test_console_lines, test_debug_environment, test_list_arguments,
    test_run_arguments_with_mode, test_runner, visible_rows,
};
use editor::{Editor, EditorEvent};
use fs::Fs;
use futures::{FutureExt as _, StreamExt as _};
use gpui::{
    Action, AnyElement, AnyWindowHandle, App, AppContext as _, AsyncWindowContext, ClipboardItem,
    Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, MouseDownEvent, Pixels,
    Point, Render, SharedString, Subscription, Task, TextRun, UniformListScrollHandle, WeakEntity,
    Window, actions, anchored, canvas, deferred, px, uniform_list,
};
use project::{Project, WorktreeId, debugger::dap_store::DapStoreEvent};
use settings::{DockSide, IntoGpui, RegisterSetting, Settings, SettingsContent};
use task::TaskContext;
use ui::{
    Callout, CommonAnimationExt as _, ContextMenu, ContextMenuEntry, IconButtonShape, IconName,
    IconSize, ListItem, ListItemSpacing, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotificationId,
};
use worktree::Snapshot;

use source_discovery::{
    SourceDiscovery, SourceState, SourceUnavailable, source_activity, unavailable_reason,
};

use crate::{
    build_problems::show_toast,
    launch_profiles::{FileStamp, fingerprint},
    result_pane::{CopyKind, DetailsTarget, ResultPane},
    solution_view::stored_solution_file,
    test_lens::{attach_scenario, debug_adapter},
    test_marks::{self, MarkInput},
    test_problems::{Failure, TestProblems},
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher, project_environment},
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
        /// Shows only the tests that failed.
        ToggleFailedOnly,
        /// Shows the raw output of the last run of a project.
        ShowOutput,
        /// Dismisses every message the panel shows.
        DismissBanner,
        /// Runs the test the result pane shows again.
        RerunTest,
        /// Debugs the test the result pane shows.
        DebugTest,
        /// Opens the source of the test the result pane shows.
        GoToTestSource,
        /// Copies the failure message of the test the result pane shows.
        CopyFailureMessage,
        /// Copies the stack trace of the test the result pane shows.
        CopyStackTrace,
        /// Copies the output of the test (or of the run) the result pane shows.
        CopyOutput,
        /// Runs the last request that started a run again, debugging included.
        RerunLast,
        /// Keeps the result pane on its test while the Tests panel selection moves, or lets it follow again.
        TogglePinResult,
        /// Shows the result pane in the terminal panel and focuses it.
        FocusResultPane,
        /// Runs the test under the cursor.
        RunTestAtCursor,
        /// Debugs the test under the cursor.
        DebugTestAtCursor,
    ]
);

/// Longest `--filter` value of one `dotnet test`: below the 32,767 characters of a Windows command line.
const MAX_FILTER_LENGTH: usize = 24_000;
/// Lines of `dotnet` output kept per project.
const OUTPUT_LINES: usize = 5_000;
/// Lines of output a banner shows.
const BANNER_TAIL_LINES: usize = 10;
/// Compiler errors a banner lists.
const BANNER_ERRORS: usize = 5;
/// Output lines are written to the result pane and the panel redrawn at most this often while a run goes.
const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
/// How often a debug run on the Testing Platform looks for the test program that waits for it.
const HOST_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a debug run waits for the debugger to attach to the test host it printed the id of.
pub(crate) const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
const PANEL_KEY: &str = "TestExplorer";
const NOT_SET_UP: &str = "the test explorer is not set up";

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

/// What a Run, Run All or Run Failed asked for. It is resolved against the lists when the run
/// starts, so a queued request never holds indices of a list that was read again since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunRequest {
    Row(TestRowKey),
    /// A test or class named by a code lens or by the cursor: it needs no test list, its filter
    /// comes from the target.
    Target {
        project: String,
        target: TestTarget,
    },
    All,
    Failed,
}

impl RunRequest {
    /// The row whose result the result pane shows when the run ends. A `Target` names its row
    /// whether or not the tree has it yet. `All` and `Failed` show the first project they ran.
    pub(crate) fn result_key(&self) -> Option<TestRowKey> {
        match self {
            RunRequest::Row(key) => Some(key.clone()),
            RunRequest::Target { project, target } => Some(TestRowKey::Node {
                project: project.clone(),
                kind: match target {
                    TestTarget::Method { .. } => NodeKind::Method,
                    TestTarget::Class { .. } => NodeKind::Class,
                },
                qualified_name: target.fully_qualified_name().to_string(),
            }),
            RunRequest::All | RunRequest::Failed => None,
        }
    }
}

struct PendingRun {
    request: RunRequest,
    debug: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BannerKind {
    Error,
    Warning,
    Info,
}

/// What stays in the panel until it is dismissed or the next run starts: why nothing ran, why a
/// run failed, or that it was stopped.
struct Banner {
    kind: BannerKind,
    title: SharedString,
    message: SharedString,
    /// Whose output the banner's button opens.
    project: Option<String>,
    command: Option<String>,
    exit_code: Option<i32>,
    errors: Vec<BuildDiagnostic>,
    tail: Vec<String>,
    /// The csproj path of the project whose "Build to discover" button the banner offers.
    build_to_discover: Option<String>,
    /// A later run of `project` replaced the log this banner is about: Show Output would open the
    /// newer run's.
    output_replaced: bool,
}

impl Banner {
    fn new(kind: BannerKind, title: &str, message: impl Into<SharedString>) -> Banner {
        Banner {
            kind,
            title: title.to_string().into(),
            message: message.into(),
            project: None,
            command: None,
            exit_code: None,
            errors: Vec::new(),
            tail: Vec::new(),
            build_to_discover: None,
            output_replaced: false,
        }
    }

    fn is_same_message(&self, other: &Banner) -> bool {
        self.kind == other.kind && self.title == other.title && self.message == other.message
    }
}

/// The raw output of the last `dotnet` a project ran, with the exact command at its top.
pub(crate) struct ProcessLog {
    pub(crate) command: String,
    pub(crate) directory: String,
    /// Exit of the last process: `None` while it runs, `Some(None)` when a signal ended it.
    pub(crate) exit_code: Option<Option<i32>>,
    pub(crate) lines: VecDeque<String>,
    /// Lines dropped from the front by the `OUTPUT_LINES` limit.
    pub(crate) cut: usize,
    /// The one test the run ran, when it ran exactly one: every console line of the output is
    /// that test's.
    pub(crate) sole_test: Option<String>,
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
    log: Option<ProcessLog>,
    /// The tests the language server found in the project's source. `None` until a sweep read the
    /// project (or when the server could not).
    source: Option<Vec<SourceTest>>,
    /// The tests `dotnet test --list-tests` printed, once a listing succeeded.
    listing: Option<Vec<ListedTest>>,
    /// Source tests that were deleted or renamed after the listing was made: the assembly still
    /// has them, the source does not, so the merge gives them no row. A new listing clears it.
    removed: Vec<SourceTest>,
    /// Results of tests that ran before the project had rows (a run asked for from a code lens
    /// while the panel never listed it). They are applied when its rows are first built.
    held_results: std::collections::HashMap<String, TestResult>,
}

/// The command a listing runs and where, as the log and the output view show them.
struct ListingCommand {
    command: String,
    directory: String,
}

/// What a listing's `dotnet` printed and how it exited (`Some(None)`: a signal ended it).
#[derive(Default)]
struct ListingOutput {
    lines: Vec<String>,
    exit_code: Option<Option<i32>>,
}

/// What a row's menu offers for the project the row belongs to.
#[derive(Clone, Copy)]
enum MenuDiscovery {
    Ready,
    /// The project's tests are being listed: Run and Debug are shown but cannot be used yet.
    Listing,
    /// No list to run from: the menu offers to build the project and list it.
    NeedsBuild,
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
    loading: bool,
    _load_task: Option<Task<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunPhase {
    Building,
    Testing,
}

struct ActiveRun {
    label: SharedString,
    request: RunRequest,
    project: String,
    /// Per project, the tests the run marked running: the progress shown is how many of them have finished.
    planned: Vec<(String, Vec<usize>)>,
    /// Row selected when the run began: at run end selection moves only if the user has not moved it.
    selection_at_start: Option<TestRowKey>,
    phase: RunPhase,
    cancelled: bool,
    timed_out: bool,
    kill: Option<futures::channel::mpsc::UnboundedSender<()>>,
    /// Debug sessions that were live when the run started: one that is not among them is the
    /// attach this run asked for.
    sessions_before: HashSet<u32>,
    debug: bool,
    /// The debug session this run attached ended before `dotnet test` did.
    debugger_ended: bool,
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
    window_handle: AnyWindowHandle,
    /// Runs asked for while a run or a listing was going, oldest first.
    pending: VecDeque<PendingRun>,
    banners: Vec<Banner>,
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
    failed_only: bool,
    /// The first project of the last run that was launched: the Output button's fallback.
    last_run_project: Option<String>,
    /// The last request that started a run and whether it debugged.
    last_request: Option<(RunRequest, bool)>,
    /// The tab of the terminal panel that shows a result or a run output.
    result: Option<ResultPane>,
    /// What the tab follows: the selected row, or the live output of the run that goes.
    result_focus: Option<DetailsTarget>,
    /// Set by the Pin button: the tab stays on this target whatever the selection does.
    pinned: Option<DetailsTarget>,
    result_refresh_scheduled: bool,
    /// Where a lens run was asked: (file, row of the test's name) to the row it stands for. It
    /// marks the lens before the tree has a row with a location.
    anchors: HashMap<(PathBuf, u32), (TestRowKey, Option<fs::MTime>)>,
    problems: TestProblems,
    output_dirty: bool,
    flush_task: Option<Task<()>>,
    rows_dirty: bool,
    /// How many times the rows were rebuilt.
    rows_built: usize,
    /// Projects whose compiled test binaries match the workspace sources since their last clean test build.
    built_projects: HashSet<String>,
    /// The files with unsaved edits when the lenses were last decorated: the lenses are decorated
    /// again when this set changes, not on every keystroke.
    dirty_paths: HashSet<PathBuf>,
    #[cfg(test)]
    lens_refreshes: usize,
    /// Per visible row index truncation state so truncated labels show full name tooltips on hover.
    truncated_rows: Rc<RefCell<HashMap<usize, bool>>>,
    source: SourceDiscovery,
    _subscriptions: Vec<Subscription>,
}

pub fn init(cx: &mut App) {
    editor::register_context_menu_contributor(crate::test_lens::context_menu_entries, cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &RunTestAtCursor, window, cx| {
            crate::test_lens::run_test_at_cursor(workspace, false, window, cx);
        });
        workspace.register_action(|workspace, _: &DebugTestAtCursor, window, cx| {
            crate::test_lens::run_test_at_cursor(workspace, true, window, cx);
        });
        workspace.register_action(|workspace, _: &RerunLast, window, cx| {
            with_panel(workspace, cx, |panel, cx| panel.rerun_last(window, cx));
        });
        workspace.register_action(|workspace, _: &RunFailed, window, cx| {
            with_panel(workspace, cx, |panel, cx| {
                panel.start_run(RunRequest::Failed, false, window, cx)
            });
        });
        workspace.register_action(|workspace, _: &FocusResultPane, window, cx| {
            with_panel(workspace, cx, |panel, cx| {
                panel.open_result(true, window, cx)
            });
        });
        workspace.register_action(|workspace, _: &TogglePinResult, window, cx| {
            with_panel(workspace, cx, |panel, cx| panel.toggle_pin(window, cx));
        });
        workspace.register_action(
            |workspace, _: &editor::actions::RevealInTestsPanel, window, cx| {
                crate::test_lens::reveal_in_tests_panel(workspace, window, cx);
            },
        );
    })
    .detach();
}

fn with_panel(
    workspace: &mut Workspace,
    cx: &mut Context<Workspace>,
    act: impl FnOnce(&mut TestPanel, &mut Context<TestPanel>),
) {
    match workspace.panel::<TestPanel>(cx) {
        Some(panel) => panel.update(cx, act),
        None => show_toast(
            &workspace.weak_handle(),
            NotificationId::unique::<TestExplorerMissing>(),
            "The test explorer is not set up.",
            true,
            None,
            cx,
        ),
    }
}

pub(crate) struct TestExplorerMissing;

/// Runs (or debugs) the tests of the projects in `project_files` through the Tests panel: focuses
/// it, which starts its listing, then asks the panel's own runner for each project in order. The
/// second and later runs queue behind the first.
pub fn run_project_tests(
    workspace: &mut Workspace,
    project_files: &[String],
    debug: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<TestPanel>(cx) else {
        return show_toast(
            &workspace.weak_handle(),
            NotificationId::unique::<TestExplorerMissing>(),
            "The test explorer is not set up.",
            true,
            None,
            cx,
        );
    };
    workspace.focus_panel::<TestPanel>(window, cx);
    panel.update(cx, |panel, cx| {
        panel.refresh_solution(false, cx);
        for project_file in project_files {
            panel.start_run(
                RunRequest::Row(TestRowKey::Project(project_file.clone())),
                debug,
                window,
                cx,
            );
        }
    });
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
                cx.subscribe_in(
                    &filter_editor,
                    window,
                    |this: &mut Self, _, event, _, cx| {
                        if let EditorEvent::BufferEdited = event {
                            this.changed(cx);
                        }
                    },
                ),
                cx.subscribe(
                    &project.read(cx).dap_store(),
                    |this, _, event: &DapStoreEvent, cx| {
                        if let DapStoreEvent::DebugClientShutdown(session_id) = event {
                            this.on_debug_session_ended(session_id.0, cx);
                        }
                    },
                ),
                cx.subscribe(&project, |this, _, event, cx| match event {
                    project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                        this.refresh_solution(false, cx)
                    }
                    project::Event::ActiveWorktreeChanged(_) => this.refresh_solution(true, cx),
                    project::Event::WorktreeUpdatedEntries(worktree_id, updates) => {
                        this.refresh_solution(false, cx);
                        this.on_worktree_entries_updated(*worktree_id, updates, cx);
                        this.on_files_changed(*worktree_id, updates, cx);
                    }
                    project::Event::BufferEdited { .. } => this.on_buffer_edited(cx),
                    project::Event::LanguageServerAdded(_, name, worktree) => {
                        this.on_language_server_added(name.0.as_ref(), *worktree, cx)
                    }
                    project::Event::LanguageServerRemoved(id) => {
                        this.on_language_server_removed(*id, cx)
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
                window_handle: window.window_handle(),
                pending: VecDeque::new(),
                banners: Vec::new(),
                discovery_started: false,
                discovery_queue: VecDeque::new(),
                discovery_task: None,
                discovery_kill: None,
                discovery_cancelled: false,
                expanded: HashSet::default(),
                selected: None,
                run: None,
                failed_only: false,
                last_run_project: None,
                last_request: None,
                result: None,
                result_focus: None,
                pinned: None,
                result_refresh_scheduled: false,
                anchors: HashMap::default(),
                problems: TestProblems::default(),
                output_dirty: false,
                flush_task: None,
                rows_dirty: true,
                rows_built: 0,
                built_projects: HashSet::default(),
                dirty_paths: HashSet::default(),
                #[cfg(test)]
                lens_refreshes: 0,
                truncated_rows: Rc::new(RefCell::new(HashMap::default())),
                source: SourceDiscovery::default(),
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

    pub(crate) fn discovered_attribute_spellings(&self) -> &[String] {
        &self.source.spellings
    }

    fn is_running(&self) -> bool {
        self.run.is_some()
    }

    fn has_failed_tests(&self) -> bool {
        !self
            .selections_where(ProjectTests::failed_indices)
            .is_empty()
    }

    fn on_debug_session_ended(&mut self, session_id: u32, _: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut()
            && run.debug
            && !run.sessions_before.contains(&session_id)
        {
            run.debugger_ended = true;
        }
    }

    fn debugger_ended(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.debugger_ended)
    }

    fn is_cancelled(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.cancelled)
    }

    /// There is something Stop can end: a run, or a listing that a process is reading.
    fn can_stop(&self) -> bool {
        self.is_running() || self.discovery_task.is_some() || !self.pending.is_empty()
    }

    /// A run can start when nothing runs and no listing process is going. Listings that are queued
    /// but have not started wait for it: a run that is asked for goes first.
    fn can_start_run(&self) -> bool {
        !self.is_running() && self.discovery_task.is_none()
    }

    /// Run All and Run Failed name projects whose list is still being read: they wait for it, so
    /// that every project they were asked for runs. A run of one row waits for the listing of its
    /// own project (the project panel's Run Tests can ask before the list exists), and is not held
    /// back by listings of other projects.
    fn waits_for_listings(&self, request: &RunRequest) -> bool {
        if self
            .solution
            .as_ref()
            .is_some_and(|solution| solution.loading)
        {
            return true;
        }
        match request {
            RunRequest::Row(TestRowKey::Project(path))
            | RunRequest::Row(TestRowKey::Node { project: path, .. }) => self
                .discovery_of(path)
                .is_some_and(|entry| self.is_loading(entry)),
            // A panel that was never opened has projects that are loading but no listing queued:
            // nothing waits for it, the run needs no list. When a listing is queued for another
            // project, this project's lens run is not held back behind it.
            RunRequest::Target { project, .. } => {
                self.discovery_queue
                    .iter()
                    .any(|(queued, _)| queued == project)
                    && self
                        .discovery_of(project)
                        .is_some_and(|entry| matches!(entry.discovery, Discovery::Loading))
            }
            RunRequest::All | RunRequest::Failed => {
                let mut entries = self
                    .solution
                    .iter()
                    .flat_map(|solution| solution.projects.iter());
                (self.is_discovering()
                    && entries
                        .clone()
                        .any(|entry| matches!(entry.discovery, Discovery::Loading)))
                    || entries.any(|entry| self.waits_for_sweep(entry))
            }
        }
    }

    fn can_start(&self, request: &RunRequest) -> bool {
        self.can_start_run() && !self.waits_for_listings(request)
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
        self.start_source_discovery(cx);
    }

    pub(crate) fn sync_active_solution(&mut self, cx: &mut Context<Self>) {
        self.refresh_solution(false, cx);
    }

    /// The selected worktree, its chosen (or first) solution, and the test projects of it; nothing
    /// when the selected worktree has no solution file. Starts a load only when the
    /// watched files changed. The stored choice of the project panel is read when `reread_choice`
    /// is set or the solution files changed.
    fn refresh_solution(&mut self, reread_choice: bool, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let project = project.read(cx);
        if !project.is_local() {
            return self.forget_solution(cx);
        }
        let found = crate::solution_view::selected_solution_worktree(project, cx);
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
                loading: true,
                _load_task: None,
            });
            self.expanded.clear();
            self.selected = None;
            self.result_focus = None;
            self.pinned = None;
            self.anchors.clear();
            self.last_run_project = None;
            self.discovery_queue.clear();
            self.discovery_task = None;
            self.discovery_kill = None;
            self.discovery_cancelled = false;
            self.built_projects.clear();
            self.truncated_rows.borrow_mut().clear();
            self.reset_source_discovery();
            self.drop_queued_runs(cx);
        }
        let Some(solution) = self.solution.as_mut() else {
            return;
        };
        let stamps = fingerprint(&snapshot, &solution.watched);
        if stamps == solution.stamps {
            return;
        }
        solution.stamps = stamps;
        solution.loading = true;
        let fs = self.fs.clone();
        solution._load_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(read_test_projects(snapshot, fs, solution_file))
                .await;
            this.update(cx, |this, cx| {
                this.apply_loaded_projects(worktree_id, loaded, cx)
            })
            .log_err();
            Self::start_queued_in_window(&this, cx);
        }));
    }

    fn forget_solution(&mut self, cx: &mut Context<Self>) {
        self.solution_choice = None;
        if self.solution.take().is_some() {
            self.built_projects.clear();
            self.truncated_rows.borrow_mut().clear();
            self.reset_source_discovery();
            self.selected = None;
            self.result_focus = None;
            self.pinned = None;
            self.anchors.clear();
            self.last_run_project = None;
            self.drop_queued_runs(cx);
            self.changed(cx);
        }
    }

    /// The solution the queued runs were asked for is gone: they would run against another one.
    fn drop_queued_runs(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_empty() {
            return;
        }
        self.pending.clear();
        self.set_banner(
            Banner::new(
                BannerKind::Info,
                "The solution changed",
                "queued runs were dropped",
            ),
            cx,
        );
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
        solution.loading = false;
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
                        log: None,
                        source: None,
                        listing: None,
                        removed: Vec::new(),
                        held_results: std::collections::HashMap::new(),
                    });
                }
            }
        }
        for path in &to_discover {
            if let Some(absolute) = self.absolute_project_path(path) {
                // Pre-warm the shell environment so test runs do not stall waiting on a shell.
                drop(self.environment(&absolute, cx));
            }
        }
        if self.discovery_started {
            let changed = !previous.is_empty() || !to_discover.is_empty();
            for path in to_discover {
                self.discover(&path, false, cx);
            }
            if changed {
                self.start_source_discovery(cx);
            }
        }
        self.changed(cx);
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
        self.changed(cx);
    }

    /// Starts the next queued listing. A listing waits while a run is going (both read the DLL that
    /// the run's build rewrites) and while a queued run that can start is about to; a queued run
    /// that waits for listings does not hold them back.
    fn next_discovery(&mut self, cx: &mut Context<Self>) {
        if self.discovery_task.is_some()
            || self.is_running()
            || self
                .pending
                .iter()
                .any(|queued| !self.waits_for_listings(&queued.request))
        {
            return;
        }
        let Some((path, build)) = self.discovery_queue.pop_front() else {
            return;
        };
        let is_listed = self.project_mut(&path).is_some();
        let Some(absolute) = self.absolute_project_path(&path).filter(|_| is_listed) else {
            return self.next_discovery(cx);
        };
        let arguments = test_list_arguments(&absolute.to_string_lossy(), build);
        let command = command_line("dotnet", &[], &arguments);
        let directory_text = absolute
            .parent()
            .map(|directory| directory.to_string_lossy().to_string())
            .unwrap_or_default();
        let listing = ListingCommand {
            command,
            directory: directory_text,
        };
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            self.finish_discovery(&path, build, Err(anyhow!(NOT_SET_UP)), &listing, cx);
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
                    return anyhow::Ok(ListingOutput::default());
                }
                let invocation = DotnetInvocation {
                    arguments,
                    directory,
                    environment,
                };
                log::info!(
                    "dotnet test: {} (in {})",
                    listing.command,
                    listing.directory
                );
                let mut process = cx.update(|cx| launcher.0.launch(invocation, cx))?;
                let killer = process.killer();
                this.update(cx, |this, _| {
                    if this.discovery_cancelled {
                        killer.unbounded_send(()).ok();
                    }
                    this.discovery_kill = Some(killer);
                })?;
                let mut output = ListingOutput::default();
                while let Some(event) = process.events.next().await {
                    match event {
                        ProcessEvent::Line(line) => output.lines.push(line),
                        ProcessEvent::Exited(code) => {
                            output.exit_code = Some(code);
                            break;
                        }
                    }
                }
                log::info!(
                    "dotnet test exited with {:?}: {}",
                    output.exit_code.flatten(),
                    listing.command
                );
                Ok(output)
            }
            .await;
            let result = match result {
                Ok(output) => Ok(cx
                    .background_spawn(async move {
                        let tests = parse_discovery(&output.lines, build);
                        (output, tests)
                    })
                    .await),
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                this.discovery_task = None;
                this.discovery_kill = None;
                if std::mem::take(&mut this.discovery_cancelled) {
                    this.stop_loading(&path);
                } else {
                    this.finish_discovery(&path, build, result, &listing, cx);
                }
                this.next_discovery(cx);
                this.changed(cx);
            })
            .log_err();
            Self::start_queued_in_window(&this, cx);
        }));
    }

    /// The end of a listing has no window of its own: start the queued runs in the panel's.
    fn start_queued_in_window(this: &WeakEntity<Self>, cx: &mut gpui::AsyncApp) {
        let Ok(window_handle) = this.read_with(cx, |this, _| this.window_handle) else {
            return;
        };
        cx.update_window(window_handle, |_, window, cx| {
            this.update(cx, |this, cx| this.start_queued(window, cx))
                .log_err();
        })
        .log_err();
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
        self.changed(cx);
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
        result: Result<(ListingOutput, Result<Vec<ListedTest>, DiscoveryFailure>)>,
        listing: &ListingCommand,
        cx: &mut Context<Self>,
    ) {
        let (output, parsed) = match result {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = format!("{error:#}");
                let output = ListingOutput {
                    lines: vec![message.clone()],
                    exit_code: None,
                };
                return self.apply_listing_failure(
                    path,
                    DiscoveryFailure::Failed(message),
                    output,
                    built_first,
                    listing,
                    cx,
                );
            }
        };
        match parsed {
            Ok(tests) => self.apply_listing(path, tests, cx),
            Err(failure) => {
                self.apply_listing_failure(path, failure, output, built_first, listing, cx)
            }
        }
    }

    /// A project that already has a list keeps its tree, states, results and output: a run's output
    /// is not replaced by the list that is read after it.
    fn apply_listing(&mut self, path: &str, tests: Vec<ListedTest>, cx: &mut Context<Self>) {
        let Some(entry) = self.project_mut(path) else {
            return;
        };
        entry.listing = Some(tests);
        entry.removed.clear();
        self.rebuild_entry(path, cx);
    }

    /// A project that has a list keeps it and its last run's output, and the failure is a warning;
    /// one that has none shows the failure on its row, keeps the output of the listing, and, when
    /// the listing built the project first, says so in an error banner with the compiler errors.
    fn apply_listing_failure(
        &mut self,
        path: &str,
        failure: DiscoveryFailure,
        output: ListingOutput,
        built_first: bool,
        listing: &ListingCommand,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.project_mut(path) else {
            return;
        };
        let name = entry.name.clone();
        let source_only = entry.listing.is_none()
            && entry
                .source
                .as_ref()
                .is_some_and(|source| !source.is_empty());
        if source_only && matches!(failure, DiscoveryFailure::NeedsBuild) {
            // The listing is just not available yet: the rows from source stand.
            return self.changed(cx);
        }
        if matches!(entry.discovery, Discovery::Ready(_)) {
            let reason = match &failure {
                DiscoveryFailure::NeedsBuild => "the project is not built",
                DiscoveryFailure::Failed(message) => message.lines().next().unwrap_or_default(),
            };
            let mut banner = Banner::new(
                BannerKind::Warning,
                &format!("Could not list the tests of {name} again"),
                reason.to_string(),
            );
            // No project: Show Output would open the last run's log, not this listing's.
            banner.command = Some(listing.command.clone());
            banner.exit_code = output.exit_code.flatten();
            banner.tail = tail_of(&output.lines);
            return self.set_banner(banner, cx);
        }
        entry.log = Some(ProcessLog {
            command: listing.command.clone(),
            directory: listing.directory.clone(),
            exit_code: output.exit_code,
            lines: output_tail(output.lines.clone()),
            cut: output.lines.len().saturating_sub(OUTPUT_LINES),
            sole_test: None,
        });
        let message = match &failure {
            DiscoveryFailure::NeedsBuild => None,
            DiscoveryFailure::Failed(message) => Some(message.clone()),
        };
        entry.discovery = match failure {
            DiscoveryFailure::NeedsBuild => Discovery::NeedsBuild,
            DiscoveryFailure::Failed(message) => Discovery::Failed(message.into()),
        };
        if let (true, Some(message)) = (built_first, message) {
            let mut banner = Banner::new(
                BannerKind::Error,
                &format!("Could not list the tests of {name}"),
                message.lines().next().unwrap_or_default().to_string(),
            );
            banner.project = Some(path.to_string());
            banner.command = Some(listing.command.clone());
            banner.exit_code = output.exit_code.flatten();
            banner.errors = compiler_errors(&output.lines);
            banner.tail = tail_of(&output.lines);
            self.set_banner(banner, cx);
        }
        self.changed(cx);
    }

    fn environment(
        &self,
        directory: &Path,
        cx: &mut Context<Self>,
    ) -> futures::future::Shared<Task<HashMap<String, String>>> {
        project_environment(&self.project, directory, cx)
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
        self.changed(cx);
    }

    fn stop(&mut self, _: &Stop, _: &mut Window, cx: &mut Context<Self>) {
        self.stop_run(cx);
    }

    fn stop_run(&mut self, cx: &mut Context<Self>) {
        self.pending.clear();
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
        self.start_run(RunRequest::All, false, window, cx);
    }

    fn run_failed(&mut self, _: &RunFailed, window: &mut Window, cx: &mut Context<Self>) {
        self.start_run(RunRequest::Failed, false, window, cx);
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

    /// Runs what `request` names, one project at a time. While a run is going or a listing is
    /// queued or running the request waits in `pending` and starts when they end.
    pub(crate) fn start_run(
        &mut self,
        request: RunRequest,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_start(&request) {
            if !self
                .pending
                .iter()
                .any(|queued| queued.request == request && queued.debug == debug)
            {
                self.pending.push_back(PendingRun { request, debug });
                self.schedule_result_refresh(cx);
            }
            cx.notify();
            return;
        }
        self.banners.clear();
        self.begin_run(request, debug, false, window, cx);
    }

    /// Starts the queued runs, oldest first, while nothing blocks them. A request that has nothing
    /// to run explains itself in the banner and the next one is tried.
    fn start_queued(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(position) = self
            .pending
            .iter()
            .position(|queued| self.can_start(&queued.request))
        {
            let Some(PendingRun { request, debug }) = self.pending.remove(position) else {
                break;
            };
            self.begin_run(request, debug, true, window, cx);
        }
        self.next_discovery(cx);
    }

    /// Resolves `request` against the lists: what to run per project, and why a project that was
    /// asked for cannot run.
    fn resolve(&self, request: &RunRequest) -> (Vec<(String, Vec<usize>)>, Vec<String>) {
        let selections = match request {
            RunRequest::Row(key) => self.selection_of(key),
            RunRequest::Target { project, .. } => self
                .discovery_of(project)
                .map(|entry| vec![(entry.path.clone(), Vec::new())])
                .unwrap_or_default(),
            RunRequest::All => self.selections_where(ProjectTests::all_indices),
            RunRequest::Failed => self.selections_where(ProjectTests::failed_indices),
        };
        if let RunRequest::Target { project, .. } = request {
            let reasons = if self.discovery_of(project).is_none() {
                vec![format!("{project} is not in the solution this panel shows")]
            } else {
                Vec::new()
            };
            return (selections, reasons);
        }
        let wanted: Vec<&ProjectEntry> = match request {
            RunRequest::Row(TestRowKey::Project(path))
            | RunRequest::Row(TestRowKey::Node { project: path, .. }) => {
                self.discovery_of(path).into_iter().collect()
            }
            RunRequest::Target { .. } => Vec::new(),
            RunRequest::All | RunRequest::Failed => self
                .solution
                .iter()
                .flat_map(|solution| solution.projects.iter())
                .collect(),
        };
        let reasons = wanted
            .into_iter()
            .filter_map(|entry| {
                let problem = match &entry.discovery {
                    Discovery::Ready(_) => return None,
                    Discovery::Loading => "is still listing its tests".to_string(),
                    Discovery::NeedsBuild => {
                        "has no test list yet: use Build to discover".to_string()
                    }
                    Discovery::Failed(message) => format!(
                        "could not list its tests: {}",
                        message.lines().next().unwrap_or_default()
                    ),
                };
                Some(format!("{} {problem}", entry.name))
            })
            .collect();
        (selections, reasons)
    }

    /// `queued` is set when the request comes out of the queue: the `Nothing to run` message then
    /// starts with the request, so that the user knows which of the requests it is about.
    fn begin_run(
        &mut self,
        request: RunRequest,
        debug: bool,
        queued: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (selections, skipped) = self.resolve(&request);
        let reason = match (&request, skipped.is_empty()) {
            (RunRequest::Failed, true) => "No test failed in the last run.".to_string(),
            (_, true) => "There is nothing to run here.".to_string(),
            (_, false) => skipped.join("; "),
        };
        let nothing_to_run = if queued {
            format!("{}: {reason}", self.request_name(&request, debug, true))
        } else {
            reason
        };
        let build_to_discover = self.project_needing_build(&request);
        self.launch_run(
            request,
            selections,
            skipped,
            nothing_to_run,
            build_to_discover,
            debug,
            window,
            cx,
        );
    }

    /// The first project `request` names that has to be built before its tests can be listed.
    fn project_needing_build(&self, request: &RunRequest) -> Option<String> {
        let needs_build = |entry: &&ProjectEntry| matches!(entry.discovery, Discovery::NeedsBuild);
        match request {
            RunRequest::Row(TestRowKey::Project(path))
            | RunRequest::Row(TestRowKey::Node { project: path, .. }) => self
                .discovery_of(path)
                .filter(needs_build)
                .map(|entry| entry.path.clone()),
            RunRequest::All => self
                .solution
                .iter()
                .flat_map(|solution| solution.projects.iter())
                .find(needs_build)
                .map(|entry| entry.path.clone()),
            RunRequest::Target { .. } | RunRequest::Failed => None,
        }
    }

    /// `Run PhoneNumberUtilsTest`, `Debug all tests`: what a request asked for, in the words of the
    /// toolbar and of the messages about it. With `qualified` a test is named whole: a message about
    /// a request that could not run must tell apart two classes that share a short name.
    fn request_name(&self, request: &RunRequest, debug: bool, qualified: bool) -> String {
        let what = match request {
            RunRequest::Row(TestRowKey::Project(path)) => self
                .discovery_of(path)
                .map_or(path.clone(), |entry| entry.name.clone()),
            RunRequest::Row(TestRowKey::Node { qualified_name, .. }) if qualified => {
                qualified_name.clone()
            }
            RunRequest::Row(TestRowKey::Node { qualified_name, .. }) => {
                short_test_name(qualified_name)
            }
            RunRequest::Target { target, .. } if qualified => {
                target.fully_qualified_name().to_string()
            }
            RunRequest::Target { target, .. } => target.short_name(),
            RunRequest::All => "all tests".to_string(),
            RunRequest::Failed => "failed tests".to_string(),
        };
        let verb = if debug { "Debug" } else { "Run" };
        format!("{verb} {what}")
    }

    /// Starts the run of `selections` (one project and its test indices each). `skipped` are the
    /// projects the request named that cannot run; `nothing_to_run` is what the banner says when no
    /// project can.
    fn launch_run(
        &mut self,
        request: RunRequest,
        selections: Vec<(String, Vec<usize>)>,
        skipped: Vec<String>,
        nothing_to_run: String,
        build_to_discover: Option<String>,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree_id) = self.solution.as_ref().map(|solution| solution.worktree_id) else {
            return self.set_banner(
                Banner::new(
                    BannerKind::Warning,
                    "Nothing to run",
                    "No solution with test projects was found in this folder.",
                ),
                cx,
            );
        };
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            return self.set_banner(
                Banner::new(
                    BannerKind::Error,
                    "Could not start dotnet",
                    NOT_SET_UP.to_string(),
                ),
                cx,
            );
        };
        let adapter = match debug {
            true => match crate::test_lens::installed_debug_adapter(cx) {
                Ok(adapter) => adapter,
                Err(error) => {
                    return self.set_banner(
                        Banner::new(BannerKind::Error, "Cannot debug", format!("{error:#}")),
                        cx,
                    );
                }
            },
            false => debug_adapter(cx),
        };
        let target = match &request {
            RunRequest::Target { target, .. } => Some(target.clone()),
            _ => None,
        };
        let mut steps = Vec::new();
        let mut planned = Vec::new();
        let mut replaced_logs = Vec::new();
        let mut started_names: Vec<String> = Vec::new();
        for (path, selected) in selections {
            let Some(entry) = self.project_mut(&path) else {
                continue;
            };
            let plan = match (&mut entry.discovery, &target) {
                (Discovery::Ready(tests), Some(target)) => {
                    let plan = tests.plan_target(target);
                    tests.start_run(&plan.running);
                    plan
                }
                (_, Some(target)) => RunPlan {
                    filters: vec![target.filter()],
                    running: Vec::new(),
                },
                (Discovery::Ready(tests), None) => {
                    let Some(plan) = tests.plan(&selected, MAX_FILTER_LENGTH) else {
                        continue;
                    };
                    tests.start_run(&plan.running);
                    plan
                }
                (_, None) => continue,
            };
            if let Discovery::Ready(tests) = &entry.discovery {
                started_names.extend(
                    plan.running
                        .iter()
                        .filter_map(|index| tests.tests().get(*index))
                        .map(|test| test.display_name.clone()),
                );
            }
            replaced_logs.push(path.clone());
            let running = plan.running;
            let filters: Vec<Option<String>> = if plan.filters.is_empty() {
                vec![None]
            } else {
                plan.filters.into_iter().map(Some).collect()
            };
            planned.push((path.clone(), running));
            steps.push((path, filters));
        }
        for banner in &mut self.banners {
            if banner
                .project
                .as_ref()
                .is_some_and(|project| replaced_logs.contains(project))
            {
                banner.output_replaced = true;
            }
        }
        if steps.is_empty() {
            let mut banner = Banner::new(BannerKind::Warning, "Nothing to run", nothing_to_run);
            banner.build_to_discover = build_to_discover;
            self.set_banner(banner, cx);
            return;
        }
        if !skipped.is_empty() {
            let mut banner = Banner::new(
                BannerKind::Warning,
                "Some projects were skipped",
                skipped.join("; "),
            );
            banner.build_to_discover = build_to_discover;
            self.set_banner(banner, cx);
        }
        let Some((first_project, _)) = steps.first().cloned() else {
            return;
        };
        self.last_run_project = Some(first_project.clone());
        self.last_request = Some((request.clone(), debug));
        let project = self.project.clone();
        match &target {
            Some(target) => {
                let name = target.fully_qualified_name().to_string();
                let is_class = matches!(target, TestTarget::Class { .. });
                self.problems.clear_where(
                    &project,
                    move |test| belongs_to_target(test, &name, is_class),
                    cx,
                );
            }
            None => self.problems.clear_where(
                &project,
                |test| {
                    started_names
                        .iter()
                        .any(|name| test == name || is_data_row_of(test, name))
                },
                cx,
            ),
        }
        let sessions_before = self.live_debug_sessions(cx);
        let workspace = self.workspace.clone();
        let fs = self.fs.clone();
        let has_dirty_buffer = self.has_dirty_buffer(cx);
        let worktree_root = self
            .solution
            .as_ref()
            .map(|solution| solution.abs_path.to_path_buf());
        let steps_with_env: Vec<_> = steps
            .into_iter()
            .filter_map(|(path, filters)| {
                let absolute = self.absolute_project_path(&path)?;
                let environment = self.environment(&absolute, cx);
                let skip_build = !has_dirty_buffer
                    && self.built_projects.contains(&path)
                    && matches!(
                        self.discovery_of(&path).map(|entry| &entry.discovery),
                        Some(Discovery::Ready(_)) | None
                    );
                Some((path, filters, absolute, environment, skip_build))
            })
            .collect();
        let label: SharedString = if debug { "Debugging" } else { "Running" }.into();
        let projects_run: Vec<String> = steps_with_env
            .iter()
            .map(|(path, _, _, _, _)| path.clone())
            .collect();
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut result = Ok(true);
            for (path, filters, absolute, environment, skip_build) in steps_with_env {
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
                    worktree_root: worktree_root.clone(),
                    path: path.clone(),
                    absolute,
                    debug,
                    adapter,
                    skip_build,
                };
                result = project_run.run(filters, environment, cx).await;
                let cancelled = this
                    .update(cx, |this, _| this.is_cancelled())
                    .unwrap_or(true);
                if !matches!(result, Ok(true)) || cancelled {
                    break;
                }
            }
            this.update_in(cx, |this, window, cx| {
                let cancelled = this.is_cancelled();
                let timed_out = this.run.as_ref().is_some_and(|run| run.timed_out);
                if cancelled && !timed_out {
                    this.set_banner_for_stop(cx);
                }
                let finished = this.run.take();
                this.flush_output(window, cx);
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
                    Err(error) => this.set_banner(
                        Banner::new(BannerKind::Error, "The run failed", format!("{error:#}")),
                        cx,
                    ),
                    // The build may have changed which tests exist: list them again.
                    Ok(true) if !cancelled => {
                        for path in &projects_run {
                            this.discover(path, false, cx);
                        }
                    }
                    Ok(_) => {}
                }
                if let Some(finished) = finished {
                    this.show_result_of_finished_run(&finished, cx);
                }
                this.refresh_marks(cx);
                // A queued run that can start goes first: `next_discovery` does nothing while one
                // is queued, so the listings (the re-list of this run's projects too) wait behind it.
                this.next_discovery(cx);
                this.start_queued(window, cx);
                this.changed(cx);
            })
            .log_err();
        });
        let initial_directory = self
            .absolute_project_path(&first_project)
            .and_then(|absolute| {
                absolute
                    .parent()
                    .map(|directory| directory.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        if let Some(entry) = self.project_mut(&first_project)
            && entry.log.is_none()
        {
            entry.log = Some(ProcessLog {
                command: "dotnet test …".to_string(),
                directory: initial_directory,
                exit_code: None,
                lines: VecDeque::from(["Starting test run…".to_string()]),
                cut: 0,
                sole_test: None,
            });
        }
        self.run = Some(ActiveRun {
            label,
            request,
            project: first_project.clone(),
            planned,
            selection_at_start: self.selected.clone(),
            phase: RunPhase::Building,
            cancelled: false,
            timed_out: false,
            kill: None,
            sessions_before,
            debug,
            debugger_ended: false,
            _task: task,
        });
        self.result_focus = Some(DetailsTarget::Output(first_project));
        self.open_result(false, window, cx);
        self.refresh_marks(cx);
        self.changed(cx);
    }

    /// Ids of the debug sessions of the project that have not terminated.
    fn live_debug_sessions(&self, cx: &App) -> HashSet<u32> {
        self.project
            .read(cx)
            .dap_store()
            .read(cx)
            .sessions()
            .map(|session| session.read(cx))
            .filter(|session| !session.is_terminated())
            .map(|session| session.session_id().0)
            .collect()
    }

    /// The run asked for a debugger and the test host printed its id, but no session attached in
    /// `ATTACH_TIMEOUT`: the host is waiting for ever, so the run is stopped.
    fn attach_timed_out(
        &mut self,
        path: &str,
        process_id: u32,
        adapter: &str,
        cx: &mut Context<Self>,
    ) {
        let live = self.live_debug_sessions(cx);
        let Some(run) = self.run.as_ref() else {
            return;
        };
        if run.cancelled
            || run.project != path
            || live
                .iter()
                .any(|session| !run.sessions_before.contains(session))
        {
            return;
        }
        let mut banner = Banner::new(
            BannerKind::Error,
            "The debugger did not attach",
            format!(
                "The test host (process {process_id}) was waiting for the {adapter} debug adapter. Check that it is installed (Debug panel)."
            ),
        );
        banner.project = Some(path.to_string());
        if let Some(run) = self.run.as_mut() {
            run.timed_out = true;
        }
        self.stop_run(cx);
        self.set_banner(banner, cx);
    }

    fn set_banner(&mut self, banner: Banner, cx: &mut Context<Self>) {
        log::warn!("dotnet test explorer: {}: {}", banner.title, banner.message);
        // The same failure again replaces the earlier banner, which may be about an older run.
        self.banners.retain(|shown| !shown.is_same_message(&banner));
        if banner.kind == BannerKind::Error
            && let Some(project) = banner.project.as_deref()
        {
            self.banners.retain(|shown| {
                !(shown.kind == BannerKind::Warning
                    && (shown.project.as_deref() == Some(project)
                        || shown.build_to_discover.as_deref() == Some(project)))
            });
        }
        self.banners.push(banner);
        cx.notify();
    }

    /// Removes the banner with this kind, title and message.
    fn dismiss_banner(&mut self, banner: &Banner, cx: &mut Context<Self>) {
        self.banners.retain(|shown| !shown.is_same_message(banner));
        cx.notify();
    }

    fn dismiss_all_banners(&mut self, _: &DismissBanner, _: &mut Window, cx: &mut Context<Self>) {
        self.banners.clear();
        cx.notify();
    }

    /// Stop was pressed: what finished, kept in the panel until the next run.
    fn set_banner_for_stop(&mut self, cx: &mut Context<Self>) {
        let progress = self
            .run_progress()
            .map(|(done, total)| format!("{done} of {total} tests had finished."))
            .unwrap_or_default();
        let project = self.run.as_ref().map(|run| run.project.clone());
        let mut banner = Banner::new(BannerKind::Info, "Run stopped", progress);
        banner.project = project;
        self.set_banner(banner, cx);
    }

    pub(crate) fn row_title(&self, key: &TestRowKey) -> String {
        match key {
            TestRowKey::Project(path) => format!("Tests: {}", self.project_name(path)),
            TestRowKey::Node {
                kind: NodeKind::Method | NodeKind::Row,
                qualified_name,
                ..
            } => format!("Test: {}", short_test_name(qualified_name)),
            TestRowKey::Node {
                kind: NodeKind::Class,
                qualified_name,
                ..
            } => format!(
                "Tests: {}",
                qualified_name
                    .rsplit(['.', '+'])
                    .next()
                    .unwrap_or(qualified_name)
            ),
            TestRowKey::Node { qualified_name, .. } => format!("Tests: {qualified_name}"),
        }
    }

    /// The title of the result tab.
    pub(crate) fn target_title(&self, target: &DetailsTarget) -> String {
        match target {
            DetailsTarget::Row(key) => self.row_title(key),
            DetailsTarget::Output(project) => format!("Run: {}", self.project_name(project)),
        }
    }

    fn project_name<'a>(&'a self, path: &'a str) -> &'a str {
        self.discovery_of(path)
            .map_or(path, |entry| entry.name.as_str())
    }

    pub(crate) fn has_project(&self, path: &str) -> bool {
        self.discovery_of(path).is_some()
    }

    pub(crate) fn log_of(&self, project: &str) -> Option<&ProcessLog> {
        self.discovery_of(project)?.log.as_ref()
    }

    /// The raw output of a project's last run as one text: its command, directory and lines.
    pub(crate) fn log_text(&self, project: &str) -> Option<String> {
        let log = self.log_of(project)?;
        let mut text = format!("$ {}\nin {}\n", log.command, log.directory);
        for line in &log.lines {
            text.push_str(line);
            text.push('\n');
        }
        Some(text)
    }

    /// The project whose output the toolbar's Output button opens: the selected row's when it has
    /// a log, else the first project of the last run.
    pub(crate) fn output_project(&self) -> Option<String> {
        let selected = self.selected.as_ref().map(|key| match key {
            TestRowKey::Project(path) => path,
            TestRowKey::Node { project, .. } => project,
        });
        selected
            .into_iter()
            .chain(self.last_run_project.as_ref())
            .find(|project| self.log_of(project).is_some())
            .cloned()
    }

    /// Shows the raw output of `project` in the result pane.
    fn show_output_of(&mut self, project: String, window: &mut Window, cx: &mut Context<Self>) {
        self.result_focus = Some(DetailsTarget::Output(project));
        self.open_result(false, window, cx);
    }

    fn show_output(&mut self, _: &ShowOutput, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project) = self.output_project() {
            self.show_output_of(project, window, cx);
        }
    }

    /// What the result pane shows: the pinned target, else the one it follows.
    pub(crate) fn result_target(&self) -> Option<DetailsTarget> {
        self.pinned.clone().or_else(|| self.result_focus.clone())
    }

    /// Makes sure the result tab exists and shows the current target, and shows the tab (the
    /// terminal panel's dock opens when it is closed; with `focus` the tab takes focus). The work
    /// is deferred: the panel may be called from inside an update of the workspace, which the tab
    /// must update too.
    pub(crate) fn open_result(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        cx.defer_in(window, move |this, window, cx| {
            let existing = this.result.take();
            let opened = this.workspace.update(cx, |workspace, workspace_cx| {
                let existing = existing.filter(|pane| pane.is_in_a_pane(workspace, workspace_cx));
                let pane = match existing {
                    Some(pane) => Some(pane),
                    None => ResultPane::open(workspace, window, workspace_cx),
                };
                if let Some(pane) = &pane {
                    pane.reveal(workspace, focus, window, workspace_cx);
                }
                pane
            });
            if let Ok(pane) = opened {
                this.result = pane;
            }
            this.refresh_result(window, cx);
        });
    }

    /// Updates the tab with the text of the current target; does nothing when there is no tab.
    pub(crate) fn refresh_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.result_target() else {
            return;
        };
        if !self.result.as_ref().is_some_and(|pane| pane.is_open(cx)) {
            return;
        }
        let Some((title, text, appended)) = self.transcript_of(&target, cx) else {
            return;
        };
        let title = if self.pinned.is_some() {
            format!("{title} (pinned)")
        } else {
            title
        };
        if let Some(pane) = self.result.as_mut() {
            pane.show(&target, &title, &text, appended, window, cx);
        }
    }

    /// `refresh_result` at the end of the current update cycle, once however often it is asked.
    fn schedule_result_refresh(&mut self, cx: &mut Context<Self>) {
        if self.result_refresh_scheduled || self.result.is_none() {
            return;
        }
        self.result_refresh_scheduled = true;
        cx.spawn(async move |this, cx| {
            Self::update_in_window(&this, cx, |this, window, cx| {
                this.result_refresh_scheduled = false;
                this.refresh_result(window, cx);
            });
        })
        .detach();
    }

    pub(crate) fn toggle_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pinned = match self.pinned {
            Some(_) => None,
            None => self.result_target(),
        };
        self.refresh_result(window, cx);
        cx.notify();
    }

    /// The text of what the result pane shows for `target`, its tab title and, for a run output, how
    /// many lines of the log it holds. `None` when there is nothing to say (no solution).
    pub(crate) fn transcript_of(
        &self,
        target: &DetailsTarget,
        cx: &App,
    ) -> Option<(String, String, usize)> {
        let title = self.target_title(target);
        match target {
            DetailsTarget::Output(project) => {
                let (text, lines) = self.output_text(project);
                Some((title, text, lines))
            }
            DetailsTarget::Row(key) => Some((title, self.row_transcript(key, cx)?, 0)),
        }
    }

    /// The command, directory and exit code of a project's last run, and its lines. The second
    /// value counts the lines of the log from its first line (the cut ones too).
    fn output_text(&self, project: &str) -> (String, usize) {
        if !self.has_project(project) {
            return ("This project is no longer listed.\n".to_string(), 0);
        }
        let Some(log) = self.log_of(project) else {
            return ("This project has not run anything yet.\n".to_string(), 0);
        };
        let mut text = run_output_header(&log.command, &log.directory, log.exit_code);
        for line in &log.lines {
            text.push_str(line);
            text.push('\n');
        }
        (text, log.cut + log.lines.len())
    }

    /// The transcript of a row: a test, a group, a project, or a test the tree does not have yet.
    fn row_transcript(&self, key: &TestRowKey, cx: &App) -> Option<String> {
        let paths = self.path_display(cx);
        let paths: &dyn Fn(&str) -> Option<String> = &paths;
        let title = self.row_title(key);
        let title = title
            .split_once(": ")
            .map_or(title.as_str(), |(_, name)| name);
        match key {
            TestRowKey::Project(path) => {
                let entry = self.discovery_of(path)?;
                let text = match &entry.discovery {
                    Discovery::Ready(tests) => {
                        let leaves = self.leaves_of(entry, tests, &tests.all_indices());
                        group_transcript(&entry.name, &leaves, paths)
                    }
                    Discovery::Failed(message) => format!("{message}\n"),
                    Discovery::Loading => {
                        format!("The tests of {} are being listed.\n", entry.name)
                    }
                    Discovery::NeedsBuild => format!(
                        "{} has no test list yet: use Build to discover.\n",
                        entry.name
                    ),
                };
                Some(text)
            }
            TestRowKey::Node {
                project,
                kind,
                qualified_name,
            } => {
                let entry = self.discovery_of(project)?;
                if let Discovery::Ready(tests) = &entry.discovery
                    && let Some(node) = tests.find_node(*kind, qualified_name)
                {
                    if let ([], Some(index)) = (node.children.as_slice(), node.test_indices.first())
                    {
                        let mut leaf = self.leaf_of(entry, tests, *index);
                        let console = sole_console(entry, leaf.name);
                        leaf.run_output = console.as_deref();
                        return Some(leaf_transcript(&leaf, paths));
                    }
                    let leaves = self.leaves_of(entry, tests, &node.test_indices);
                    return Some(group_transcript(title, &leaves, paths));
                }
                Some(self.missing_row_transcript(entry, key, qualified_name, paths))
            }
        }
    }

    /// A test the tree has no row for: what its run reported, else what it waits for.
    fn missing_row_transcript(
        &self,
        entry: &ProjectEntry,
        key: &TestRowKey,
        name: &str,
        paths: &dyn Fn(&str) -> Option<String>,
    ) -> String {
        let is_class = matches!(
            key,
            TestRowKey::Node {
                kind: NodeKind::Class,
                ..
            }
        );
        let held: Vec<TestResult> = match &entry.discovery {
            Discovery::Ready(tests) => tests
                .unmatched_for_target(name, is_class)
                .into_iter()
                .cloned()
                .collect(),
            _ => {
                let mut held: Vec<TestResult> = entry
                    .held_results
                    .iter()
                    .filter(|(held_name, _)| belongs_to_target(held_name, name, is_class))
                    .map(|(_, result)| result.clone())
                    .collect();
                held.sort_by(|left, right| left.test_name.cmp(&right.test_name));
                held
            }
        };
        if is_class && !held.is_empty() {
            let leaves: Vec<TranscriptLeaf<'_>> = held
                .iter()
                .map(|result| {
                    let mut leaf = TranscriptLeaf::new(&result.test_name, result_state(result));
                    leaf.result = Some(result);
                    leaf
                })
                .collect();
            return group_transcript(name, &leaves, paths);
        }
        let anchor = self.anchor_of(key);
        let location = anchor.as_ref().map(|(path, line)| (path.as_str(), *line));
        let exact = held.iter().find(|result| result.test_name == name);
        let mut leaf = TranscriptLeaf::new(name, TestState::NotRun);
        leaf.location = location;
        leaf.queued = self.is_queued_key(key);
        let console = sole_console(entry, name);
        leaf.run_output = console.as_deref();
        match (exact, held.is_empty()) {
            (Some(result), _) => {
                leaf.state = result_state(result);
                leaf.result = Some(result);
            }
            (None, false) => {
                leaf.data_rows = &held;
                leaf.state = worst_state(&held);
                leaf.result = held
                    .iter()
                    .find(|result| result.outcome == dotnet::Outcome::Failed)
                    .or(held.first());
            }
            (None, true) => {
                if self.runs_key(key) {
                    leaf.state = TestState::Running;
                } else if !leaf.queued && !matches!(entry.discovery, Discovery::Ready(_)) {
                    leaf.awaiting_list = Some(entry.name.as_str());
                }
            }
        }
        leaf_transcript(&leaf, paths)
    }

    /// The absolute path and row a lens run of `key` was asked at.
    fn anchor_of(&self, key: &TestRowKey) -> Option<(String, u32)> {
        self.anchors
            .iter()
            .find(|(_, (anchored, _))| anchored == key)
            .map(|((path, line), _)| (path.to_string_lossy().into_owned(), *line))
    }

    /// Borrowed anchor path and row for a leaf test when source discovery has not recorded one.
    fn anchor_location(&self, project: &str, test_name: &str) -> Option<(&str, u32)> {
        self.anchors
            .iter()
            .find_map(|((path, line), (anchored, _))| {
                let TestRowKey::Node {
                    project: anchored_project,
                    kind: NodeKind::Method,
                    qualified_name,
                } = anchored
                else {
                    return None;
                };
                if anchored_project == project
                    && belongs_to_target(test_name, qualified_name, false)
                {
                    Some((path.to_str()?, *line))
                } else {
                    None
                }
            })
    }

    /// The request that is going runs the test `key` names.
    fn runs_key(&self, key: &TestRowKey) -> bool {
        self.run
            .as_ref()
            .and_then(|run| run.request.result_key())
            .is_some_and(|running| &running == key)
    }

    /// A request in `pending` will run the test `key` names.
    fn is_queued_key(&self, key: &TestRowKey) -> bool {
        self.pending.iter().any(|queued| {
            queued
                .request
                .result_key()
                .is_some_and(|queued_key| &queued_key == key)
        })
    }

    fn is_queued_index(&self, project: &str, index: usize) -> bool {
        self.pending.iter().any(|queued| {
            self.resolve(&queued.request).0.iter().any(|(path, indices)| {
                path == project
                    && (indices.contains(&index)
                        || matches!(&queued.request, RunRequest::Target { target, .. }
                            if matches!(self.discovery_of(project).map(|entry| &entry.discovery),
                                Some(Discovery::Ready(tests)) if tests.target_indices(target).contains(&index))))
            })
        })
    }

    fn leaf_of<'a>(
        &'a self,
        entry: &'a ProjectEntry,
        tests: &'a ProjectTests,
        index: usize,
    ) -> TranscriptLeaf<'a> {
        let test = &tests.tests()[index];
        let name = test.display_name.as_str();
        let mut leaf = TranscriptLeaf::new(name, tests.state(index));
        leaf.result = tests.result(index);
        leaf.data_rows = tests.data_rows(index);
        leaf.location = tests
            .location(index)
            .map(|location| (location.path.as_str(), location.line))
            .or_else(|| self.anchor_location(&entry.path, name));
        leaf.history = tests.history(index);
        leaf.queued = leaf.result.is_none() && self.is_queued_index(&entry.path, index);
        leaf.run_output = None;
        leaf
    }

    fn leaves_of<'a>(
        &'a self,
        entry: &'a ProjectEntry,
        tests: &'a ProjectTests,
        indices: &[usize],
    ) -> Vec<TranscriptLeaf<'a>> {
        indices
            .iter()
            .map(|index| self.leaf_of(entry, tests, *index))
            .collect()
    }

    /// Absolute path to the path the project shows for it (relative to its worktree), `None` for a
    /// file the project cannot open.
    fn path_display(&self, cx: &App) -> impl Fn(&str) -> Option<String> {
        let project = self.project.clone();
        let project = project.read(cx);
        let found: Vec<(PathBuf, WorktreeId)> = project
            .visible_worktrees(cx)
            .map(|worktree| {
                (
                    worktree.read(cx).abs_path().to_path_buf(),
                    worktree.read(cx).id(),
                )
            })
            .collect();
        let snapshots: Vec<(PathBuf, Snapshot)> = found
            .iter()
            .filter_map(|(root, id)| {
                Some((
                    root.clone(),
                    project.worktree_for_id(*id, cx)?.read(cx).snapshot(),
                ))
            })
            .collect();
        move |absolute: &str| {
            let absolute = Path::new(absolute);
            snapshots.iter().find_map(|(root, snapshot)| {
                let relative = absolute.strip_prefix(root).ok()?;
                let relative =
                    util::rel_path::RelPath::new(relative, util::paths::PathStyle::local()).ok()?;
                snapshot.entry_for_path(&relative)?;
                Some(relative.as_unix_str().to_string())
            })
        }
    }

    /// The row's result pane text after a run ended with this request, unless the user chose
    /// something else to read meanwhile or the run failed (its output explains why).
    fn show_result_of_finished_run(&mut self, finished: &ActiveRun, cx: &mut Context<Self>) {
        if !matches!(self.result_focus, Some(DetailsTarget::Output(_))) {
            return;
        }
        let failed = self.banners.iter().any(|banner| {
            banner.kind != BannerKind::Info
                && banner.project.as_deref().is_some_and(|project| {
                    project == finished.project
                        || finished
                            .planned
                            .iter()
                            .any(|(planned, _)| planned == project)
                })
        });
        if failed {
            return;
        }
        let key = finished.request.result_key().or_else(|| {
            finished
                .planned
                .first()
                .map(|(path, _)| TestRowKey::Project(path.clone()))
        });
        let Some(key) = key else {
            return;
        };
        if self.row_exists(&key) && self.selected == finished.selection_at_start {
            self.selected = Some(key.clone());
        }
        self.result_focus = Some(DetailsTarget::Row(key));
        self.schedule_result_refresh(cx);
    }

    fn row_exists(&self, key: &TestRowKey) -> bool {
        match key {
            TestRowKey::Project(path) => self.discovery_of(path).is_some(),
            TestRowKey::Node {
                project,
                kind,
                qualified_name,
            } => matches!(
                self.discovery_of(project).map(|entry| &entry.discovery),
                Some(Discovery::Ready(tests)) if tests.find_node(*kind, qualified_name).is_some()
            ),
        }
    }

    /// Runs `update` on the panel in its own window, from a task that has no window of its own.
    fn update_in_window(
        this: &WeakEntity<Self>,
        cx: &mut gpui::AsyncApp,
        update: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        let Ok(window_handle) = this.read_with(cx, |this, _| this.window_handle) else {
            return;
        };
        cx.update_window(window_handle, |_, window, cx| {
            this.update(cx, |this, cx| update(this, window, cx))
                .log_err();
        })
        .log_err();
    }

    fn log_start(
        &mut self,
        path: &str,
        command: &str,
        directory: &str,
        first_step: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(entry) = self.project_mut(path) {
            match entry.log.as_mut() {
                Some(log) if !first_step => {
                    log.exit_code = None;
                    log.lines.push_back(format!("$ {command}"));
                }
                _ => {
                    entry.log = Some(ProcessLog {
                        command: command.to_string(),
                        directory: directory.to_string(),
                        exit_code: None,
                        lines: VecDeque::new(),
                        cut: 0,
                        sole_test: None,
                    })
                }
            }
        }
        self.schedule_result_refresh(cx);
        cx.notify();
    }

    fn log_exit(&mut self, path: &str, exit_code: Option<i32>, cx: &mut Context<Self>) {
        if let Some(log) = self.project_mut(path).and_then(|entry| entry.log.as_mut()) {
            log.exit_code = Some(exit_code);
            self.schedule_result_refresh(cx);
        }
    }

    /// The run of `path` ran exactly one test: its console lines are that test's.
    fn set_sole_test(&mut self, path: &str, name: String, cx: &mut Context<Self>) {
        if let Some(log) = self.project_mut(path).and_then(|entry| entry.log.as_mut()) {
            log.sole_test = Some(name);
            self.schedule_result_refresh(cx);
        }
    }

    fn set_run_failure(
        &mut self,
        path: &str,
        failure: RunFailure,
        command: &str,
        exit_code: Option<i32>,
        cx: &mut Context<Self>,
    ) {
        let mut banner = self.run_banner(
            BannerKind::Error,
            failure.kind.title(),
            failure.message,
            path,
            command,
            exit_code,
        );
        banner.errors = failure.errors;
        self.set_banner(banner, cx);
    }

    /// A run that ended without error and reported no test result.
    fn set_no_tests_ran(
        &mut self,
        path: &str,
        message: String,
        command: &str,
        exit_code: Option<i32>,
        cx: &mut Context<Self>,
    ) {
        let banner = self.run_banner(
            BannerKind::Warning,
            "No tests ran",
            message,
            path,
            command,
            exit_code,
        );
        self.set_banner(banner, cx);
    }

    /// A banner about a run of `path`: its command, exit code and the last lines of its output.
    fn run_banner(
        &self,
        kind: BannerKind,
        title: &str,
        message: String,
        path: &str,
        command: &str,
        exit_code: Option<i32>,
    ) -> Banner {
        let mut banner = Banner::new(kind, title, message);
        banner.project = Some(path.to_string());
        banner.command = Some(command.to_string());
        banner.exit_code = exit_code;
        banner.tail = self
            .discovery_of(path)
            .and_then(|entry| entry.log.as_ref())
            .map(|log| {
                let skip = log.lines.len().saturating_sub(BANNER_TAIL_LINES);
                log.lines.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default();
        banner
    }

    /// A line of the run's output. It is kept and counted at once; the panel is redrawn and the
    /// result pane written by `flush_output`, at most every `OUTPUT_FLUSH_INTERVAL`.
    fn on_output(&mut self, path: &str, line: String, cx: &mut Context<Self>) {
        let progress = parse_progress_line(&line);
        if (progress.is_some() || is_test_run_start(&line))
            && let Some(run) = self.run.as_mut()
        {
            run.phase = RunPhase::Testing;
        }
        let has_progress = progress.is_some();
        if let Some(entry) = self.project_mut(path) {
            if let (Some(progress), Discovery::Ready(tests)) = (progress, &mut entry.discovery) {
                tests.apply_progress(&progress);
            }
            if let Some(log) = entry.log.as_mut() {
                if log.lines.len() == OUTPUT_LINES {
                    log.lines.pop_front();
                    log.cut += 1;
                }
                log.lines.push_back(line);
            }
        }
        self.output_dirty = true;
        if has_progress {
            self.rows_dirty = true;
        }
        if self.flush_task.is_none() {
            self.flush_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(OUTPUT_FLUSH_INTERVAL).await;
                Self::update_in_window(&this, cx, |this, window, cx| this.flush_output(window, cx));
            }));
        }
    }

    /// Redraws the panel once for the lines that arrived since the last flush and writes them to
    /// the result pane with one write.
    fn flush_output(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_task = None;
        if !std::mem::take(&mut self.output_dirty) {
            return;
        }
        cx.notify();
        let Some(DetailsTarget::Output(project)) = self.result_target() else {
            return;
        };
        let Some(pane) = self.result.as_ref().filter(|pane| pane.is_open(cx)) else {
            return;
        };
        let Some(written) = pane.appended_lines() else {
            return;
        };
        let Some(log) = self.log_of(&project) else {
            return;
        };
        if pane.current_target() != Some(&DetailsTarget::Output(project.clone()))
            || written < log.cut
            || written > log.cut + log.lines.len()
        {
            return self.refresh_result(window, cx);
        }
        let new_lines: Vec<String> = log.lines.iter().skip(written - log.cut).cloned().collect();
        if let Some(pane) = self.result.as_mut() {
            pane.append_run_lines(&new_lines, cx);
        }
    }

    fn apply_results(&mut self, path: &str, results: Vec<TestResult>, cx: &mut Context<Self>) {
        let failures: Vec<Failure> = results.iter().filter_map(Failure::of).collect();
        let merged = merge_results(results);
        if let Some(entry) = self.project_mut(path) {
            match &mut entry.discovery {
                Discovery::Ready(tests) => tests.apply_results(&merged),
                _ => entry.held_results.extend(merged),
            }
        }
        let project = self.project.clone();
        self.problems.publish_failures(&project, &failures, cx);
        self.refresh_marks(cx);
        self.schedule_result_refresh(cx);
        self.changed(cx);
    }

    /// Where a lens run was asked: `row` is the row of the test's name in `path`, the row the lens
    /// sits on. The lens shows the outcome of `key` before the tree has a row with a location.
    pub(crate) fn note_anchor(&mut self, path: PathBuf, row: u32, key: TestRowKey, cx: &App) {
        let stamp = crate::test_problems::file_stamp(&self.project, &path, cx);
        self.anchors.insert((path, row), (key, stamp));
    }

    /// The outcome of each test on a row of a file, for the lenses: from the rows that know where
    /// they are declared, and from the places a lens run was asked.
    fn mark_inputs(&self) -> HashMap<PathBuf, Vec<MarkInput>> {
        let mut states: HashMap<(PathBuf, u32), Vec<TestState>> = HashMap::default();
        for entry in self
            .solution
            .iter()
            .flat_map(|solution| solution.projects.iter())
        {
            let Discovery::Ready(tests) = &entry.discovery else {
                continue;
            };
            for index in 0..tests.tests().len() {
                if let Some(location) = tests.location(index) {
                    states
                        .entry((PathBuf::from(&location.path), location.line))
                        .or_default()
                        .push(tests.state(index));
                }
            }
        }
        for ((path, line), (key, _)) in &self.anchors {
            let state = self.state_of_key(key);
            let slot = states.entry((path.clone(), *line)).or_default();
            // The row's own tests, when the tree has them, are what the lens shows.
            if slot.is_empty() {
                slot.extend(state);
            }
        }
        let mut inputs: HashMap<PathBuf, Vec<MarkInput>> = HashMap::default();
        for ((path, line), states) in states {
            if let Some(state) = test_marks::lens_state(&states) {
                inputs
                    .entry(path)
                    .or_default()
                    .push(MarkInput { line, state });
            }
        }
        inputs
    }

    /// The state a row has, else what its held result says, else running while its request runs.
    fn state_of_key(&self, key: &TestRowKey) -> Option<TestState> {
        let (project, kind, name) = match key {
            TestRowKey::Project(_) => return None,
            TestRowKey::Node {
                project,
                kind,
                qualified_name,
            } => (project, *kind, qualified_name),
        };
        let entry = self.discovery_of(project)?;
        let is_class = kind == NodeKind::Class;
        if let Discovery::Ready(tests) = &entry.discovery {
            if let Some(node) = tests.find_node(kind, name) {
                let states: Vec<TestState> = node
                    .test_indices
                    .iter()
                    .map(|index| tests.state(*index))
                    .collect();
                return test_marks::lens_state(&states);
            }
            let held: Vec<TestResult> = tests
                .unmatched_for_target(name, is_class)
                .into_iter()
                .cloned()
                .collect();
            if !held.is_empty() {
                return Some(worst_state(&held));
            }
        } else {
            let held: Vec<TestResult> = entry
                .held_results
                .values()
                .filter(|result| belongs_to_target(&result.test_name, name, is_class))
                .cloned()
                .collect();
            if !held.is_empty() {
                return Some(worst_state(&held));
            }
        }
        self.runs_key(key).then_some(TestState::Running)
    }

    fn refresh_marks(&self, cx: &mut Context<Self>) {
        let inputs = self.mark_inputs();
        test_marks::publish(
            cx.entity_id(),
            inputs,
            &self.project,
            self.workspace.clone(),
            cx,
        );
    }

    fn has_dirty_buffer(&self, cx: &App) -> bool {
        self.project
            .read(cx)
            .opened_buffers(cx)
            .into_iter()
            .any(|buffer| buffer.read(cx).is_dirty())
    }

    /// An unsaved edit ends what a test said about its file, and where a lens was clicked.
    fn on_buffer_edited(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        self.problems.clear_edited(&project, cx);
        let edited: HashSet<PathBuf> = project
            .read(cx)
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|buffer| {
                let buffer = buffer.read(cx);
                if !buffer.is_dirty() {
                    return None;
                }
                Some(buffer.file()?.as_local()?.abs_path(cx))
            })
            .collect();
        if !edited.is_empty() {
            self.built_projects.clear();
        }
        if !self.anchors.is_empty() {
            self.anchors.retain(|(path, _), _| !edited.contains(path));
        }
        if edited != self.dirty_paths {
            self.dirty_paths = edited;
            #[cfg(test)]
            {
                self.lens_refreshes += 1;
            }
            let workspace = self.workspace.clone();
            cx.defer(move |cx| test_marks::refresh_editors(&workspace, cx));
        }
    }

    /// Files changed on disk: what a test said about them, and where a lens was clicked, is dropped
    /// unless the file is as it was (a rescan reports files that did not change).
    fn on_files_changed(
        &mut self,
        worktree_id: WorktreeId,
        changes: &worktree::UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self.project.read(cx).worktree_for_id(worktree_id, cx) else {
            return;
        };
        let mut source_changed = false;
        let changed: Vec<PathBuf> = changes
            .iter()
            .filter(|(_, _, change)| !matches!(change, worktree::PathChange::Loaded))
            .map(|(path, _, _)| {
                if !is_build_artifact_path(path.as_unix_str()) {
                    source_changed = true;
                }
                worktree.read(cx).absolutize(path)
            })
            .collect();
        if changed.is_empty() {
            return;
        }
        if source_changed {
            self.built_projects.clear();
        }
        let project = self.project.clone();
        if !self.problems.is_empty() {
            self.problems.clear_changed(&project, changed.clone(), cx);
        }
        if !self.anchors.is_empty() {
            let stale: Vec<(PathBuf, u32)> = self
                .anchors
                .iter()
                .filter(|((path, _), (_, stamp))| {
                    changed.contains(path)
                        && crate::test_problems::file_stamp(&project, path, cx) != *stamp
                })
                .map(|(place, _)| place.clone())
                .collect();
            for place in stale {
                self.anchors.remove(&place);
            }
        }
        let workspace = self.workspace.clone();
        cx.defer(move |cx| test_marks::refresh_editors(&workspace, cx));
    }

    /// The tree changed (rows, states, expansion, filter): the cached rows are built again at the
    /// next draw.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.rows_dirty = true;
        self.truncated_rows.borrow_mut().clear();
        cx.notify();
    }

    fn ensure_rows(&mut self, cx: &App) {
        if self.rows_dirty {
            self.rows = self.visible_rows(cx);
            self.rows_dirty = false;
            self.rows_built += 1;
        }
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
            self.failed_only,
        )
    }

    fn toggle(&mut self, key: &TestRowKey, cx: &mut Context<Self>) {
        if !self.expanded.remove(key) {
            self.expanded.insert(key.clone());
        }
        self.changed(cx);
    }

    /// Selecting a row makes the result pane follow it, unless the pane is pinned. It never opens
    /// the pane or the dock.
    pub(crate) fn select(&mut self, key: TestRowKey, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(key.clone());
        self.result_focus = Some(DetailsTarget::Row(key));
        self.refresh_result(window, cx);
        cx.notify();
    }

    fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        key: TestRowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(key.clone(), window, cx);
        let panel = cx.entity().downgrade();
        let project_path = match &key {
            TestRowKey::Project(path) => path.clone(),
            TestRowKey::Node { project, .. } => project.clone(),
        };
        let discovery = match self.discovery_of(&project_path) {
            Some(ProjectEntry {
                discovery: Discovery::Ready(_),
                ..
            }) => MenuDiscovery::Ready,
            Some(entry) if self.is_loading(entry) => MenuDiscovery::Listing,
            _ => MenuDiscovery::NeedsBuild,
        };
        let can_run = self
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
            let build_panel = panel.clone();
            let build_path = project_path.clone();
            menu.context(focus_handle)
                .map(|menu| match discovery {
                    MenuDiscovery::Ready if can_run => menu
                        .entry("Run", None, move |window, cx| {
                            run_panel
                                .update(cx, |panel, cx| {
                                    panel.start_run(
                                        RunRequest::Row(run_key.clone()),
                                        false,
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        })
                        .entry("Debug", None, move |window, cx| {
                            debug_panel
                                .update(cx, |panel, cx| {
                                    panel.start_run(
                                        RunRequest::Row(debug_key.clone()),
                                        true,
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        })
                        .separator(),
                    MenuDiscovery::Ready => menu,
                    MenuDiscovery::Listing => menu
                        .item(ContextMenuEntry::new("Run").disabled(true))
                        .item(ContextMenuEntry::new("Debug").disabled(true))
                        .separator(),
                    MenuDiscovery::NeedsBuild => menu
                        .entry("Build to Discover", None, move |_, cx| {
                            build_panel
                                .update(cx, |panel, cx| panel.discover(&build_path, true, cx))
                                .log_err();
                        })
                        .separator(),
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
    pub(crate) fn go_to_source(
        &mut self,
        key: &TestRowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        if let Some(location) = self.recorded_location(&project_path, kind, &name) {
            self.open_file(
                PathBuf::from(&location.path),
                Some(text::PointUtf16::new(location.line, location.character)),
                window,
                cx,
            );
            return;
        }
        if let Some((path, line)) = self.anchor_of(key) {
            self.open_file(
                PathBuf::from(path),
                Some(text::PointUtf16::new(line, 0)),
                window,
                cx,
            );
            return;
        }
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
                None => this.set_banner(
                    Banner::new(
                        BannerKind::Error,
                        "Go to Source",
                        "The source of this test was not found.",
                    ),
                    cx,
                ),
            })
            .log_err();
        })
        .detach();
    }

    /// Where source discovery saw a method or a theory row declared.
    fn recorded_location(&self, project: &str, kind: NodeKind, name: &str) -> Option<TestLocation> {
        let Discovery::Ready(tests) = &self.discovery_of(project)?.discovery else {
            return None;
        };
        tests.location_of(kind, name).cloned()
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
                this.update(cx, |this, cx| {
                    this.set_banner(
                        Banner::new(
                            BannerKind::Error,
                            "Could not open the file",
                            format!("{error:#}"),
                        ),
                        cx,
                    )
                })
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

/// The last `BANNER_TAIL_LINES` lines of an output.
fn tail_of(lines: &[String]) -> Vec<String> {
    let skip = lines.len().saturating_sub(BANNER_TAIL_LINES);
    lines.iter().skip(skip).cloned().collect()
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

enum StepOutcome {
    Passed,
    Cancelled,
    NeedsRetry(TestBuildMode),
    Failed(Option<RunFailure>, String, Option<i32>),
}

/// What one project's run needs besides its filters and environment.
struct ProjectRun {
    panel: WeakEntity<TestPanel>,
    workspace: WeakEntity<Workspace>,
    launcher: TestLauncher,
    fs: Arc<dyn Fs>,
    worktree_id: WorktreeId,
    worktree_root: Option<PathBuf>,
    path: String,
    absolute: PathBuf,
    debug: bool,
    adapter: &'static str,
    skip_build: bool,
}

impl ProjectRun {
    /// Runs the project's steps (one `dotnet test` per filter): the first builds when needed,
    /// using `--no-restore` when `obj/project.assets.json` is fresh and `--no-build` on repeat runs
    /// with unchanged sources. Nothing is launched once the run is cancelled, and a process
    /// launched just before Stop was pressed is killed at once.
    async fn run(
        &self,
        filters: Vec<Option<String>>,
        mut environment: HashMap<String, String>,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        let directory = self
            .absolute
            .parent()
            .map(Path::to_path_buf)
            .context("the project file has no directory")?;
        let runner = runner_of(self.fs.as_ref(), &directory).await;
        let extra_environment: &[(&str, &str)] = if self.debug {
            test_debug_environment(runner)
        } else {
            &[]
        };
        for (name, value) in extra_environment {
            environment.insert(name.to_string(), value.to_string());
        }
        let results_directory = paths::data_dir().join("dotnet-tests").join(format!(
            "{}-{}",
            std::process::id(),
            RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        self.fs.create_dir(&results_directory).await?;
        let mut attached: Vec<u32> = Vec::new();
        let mut watchdogs: Vec<Task<()>> = Vec::new();
        let result = async {
            let filter_count = filters.len();
            let restore_fresh = can_skip_restore(
                self.fs.as_ref(),
                &self.absolute,
                self.worktree_root.as_deref(),
            )
            .await;
            let initial_build_mode = if self.skip_build {
                TestBuildMode::NoBuild
            } else if restore_fresh {
                TestBuildMode::BuildNoRestore
            } else {
                TestBuildMode::Build
            };
            for (step, filter) in filters.into_iter().enumerate() {
                let mut mode = if step == 0 {
                    initial_build_mode
                } else {
                    TestBuildMode::NoBuild
                };
                loop {
                    if self.panel.update(cx, |panel, _| panel.is_cancelled())? {
                        return anyhow::Ok(true);
                    }
                    let outcome = self
                        .run_step(
                            step,
                            filter.as_deref(),
                            filter_count,
                            mode,
                            runner,
                            restore_fresh,
                            &directory,
                            &results_directory,
                            extra_environment,
                            &environment,
                            &mut attached,
                            &mut watchdogs,
                            cx,
                        )
                        .await?;
                    match outcome {
                        StepOutcome::Passed => break,
                        StepOutcome::Cancelled => return anyhow::Ok(true),
                        StepOutcome::NeedsRetry(next_mode) => {
                            mode = next_mode;
                        }
                        StepOutcome::Failed(Some(failure), command, exit_code) => {
                            if failure.kind == RunFailureKind::BuildFailed {
                                self.panel.update(cx, |panel, _| {
                                    panel.built_projects.remove(&self.path);
                                })?;
                            }
                            self.panel.update(cx, |panel, cx| {
                                panel.set_run_failure(&self.path, failure, &command, exit_code, cx)
                            })?;
                            return anyhow::Ok(false);
                        }
                        StepOutcome::Failed(None, _, _) => return anyhow::Ok(false),
                    }
                }
            }
            anyhow::Ok(true)
        }
        .await;
        drop(watchdogs);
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

    /// Attaches the debugger to a test program that waits for it, once.
    fn attach(
        &self,
        process_id: u32,
        attached: &mut Vec<u32>,
        watchdogs: &mut Vec<Task<()>>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        if attached.contains(&process_id) {
            return Ok(());
        }
        attached.push(process_id);
        self.panel
            .update(cx, |panel, cx| {
                let sessions = panel.live_debug_sessions(cx);
                if let Some(run) = panel.run.as_mut() {
                    run.sessions_before = sessions;
                }
            })
            .log_err();
        start_attach_session(
            self.adapter,
            &self.workspace,
            self.worktree_id,
            &self.path,
            process_id,
            cx,
        )?;
        let panel = self.panel.clone();
        let path = self.path.clone();
        let adapter = self.adapter;
        watchdogs.push(cx.spawn(async move |cx| {
            cx.background_executor().timer(ATTACH_TIMEOUT).await;
            panel
                .update(cx, |panel, cx| {
                    panel.attach_timed_out(&path, process_id, adapter, cx)
                })
                .log_err();
        }));
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    async fn run_step(
        &self,
        step: usize,
        filter: Option<&str>,
        filter_count: usize,
        mode: TestBuildMode,
        runner: TestRunner,
        restore_fresh: bool,
        directory: &Path,
        results_directory: &Path,
        extra_environment: &[(&str, &str)],
        environment: &HashMap<String, String>,
        attached: &mut Vec<u32>,
        watchdogs: &mut Vec<Task<()>>,
        cx: &mut AsyncWindowContext,
    ) -> Result<StepOutcome> {
        let arguments = test_run_arguments_with_mode(
            &self.absolute.to_string_lossy(),
            filter,
            mode,
            &results_directory.to_string_lossy(),
            runner,
            self.debug,
        );
        let command = command_line("dotnet", extra_environment, &arguments);
        let directory_text = directory.to_string_lossy().to_string();
        log::info!("dotnet test: {command} (in {directory_text})");
        self.panel.update(cx, |panel, cx| {
            panel.log_start(&self.path, &command, &directory_text, step == 0, cx)
        })?;
        let invocation = DotnetInvocation {
            arguments,
            directory: directory.to_path_buf(),
            environment: environment.clone(),
        };
        let launched = cx.update(|_, cx| self.launcher.0.launch(invocation, cx))?;
        let mut process = match launched {
            Ok(process) => process,
            Err(error) => {
                let mut banner = Banner::new(
                    BannerKind::Error,
                    "Could not start dotnet",
                    format!("{error:#}\nIn {directory_text}"),
                );
                banner.command = Some(command);
                banner.project = Some(self.path.clone());
                self.panel
                    .update(cx, |panel, cx| panel.set_banner(banner, cx))?;
                return Ok(StepOutcome::Failed(None, String::new(), None));
            }
        };
        let killer = process.killer();
        self.panel.update(cx, |panel, _| {
            if let Some(run) = panel.run.as_mut() {
                if run.cancelled {
                    killer.unbounded_send(()).ok();
                }
                run.kill = Some(killer);
                run.project = self.path.clone();
                run.phase = if mode == TestBuildMode::NoBuild {
                    RunPhase::Testing
                } else {
                    RunPhase::Building
                };
            }
        })?;
        let mut output: Vec<String> = Vec::new();
        let mut tests_started = false;
        let mut exit_code = None;
        let waits_unseen = self.debug && runner == TestRunner::TestingPlatform;
        let hosts_before = attached.len();
        loop {
            let event = if waits_unseen && attached.len() == hosts_before {
                let mut poll = cx.background_executor().timer(HOST_POLL_INTERVAL).fuse();
                futures::select_biased! {
                    event = process.events.next() => event,
                    _ = poll => {
                        let launcher = self.launcher.0.clone();
                        let results_directory = results_directory.to_path_buf();
                        let host = cx
                            .background_spawn(async move {
                                launcher.testing_platform_host(&results_directory)
                            })
                            .await;
                        if let Some(process_id) = host {
                            self.attach(process_id, attached, watchdogs, cx)?;
                        }
                        continue;
                    }
                }
            } else {
                process.events.next().await
            };
            let Some(event) = event else {
                break;
            };
            let line = match event {
                ProcessEvent::Line(line) => line,
                ProcessEvent::Exited(code) => {
                    exit_code = code;
                    break;
                }
            };
            tests_started |= is_test_run_start(&line) || parse_progress_line(&line).is_some();
            if self.debug {
                for process_id in process_ids(&line) {
                    self.attach(process_id, attached, watchdogs, cx)?;
                }
            }
            if output.len() < OUTPUT_LINES || is_host_abort(&line) {
                output.push(line.clone());
            }
            self.panel
                .update(cx, |panel, cx| panel.on_output(&self.path, line, cx))?;
        }
        log::info!("dotnet test exited with {exit_code:?}: {command}");
        let results = read_results(&self.panel, &self.fs, &self.path, results_directory, cx).await;
        let ran_one_test = filter_count == 1 && matches!(results, Ok((1, _)));
        let cancelled = self.panel.update(cx, |panel, cx| {
            if let Some(run) = panel.run.as_mut() {
                run.kill = None;
            }
            panel.log_exit(&self.path, exit_code, cx);
            panel.is_cancelled()
        })?;
        if cancelled {
            // A killed run may leave a TRX that is cut short: a cancelled run reports nothing.
            results.log_err();
            return Ok(StepOutcome::Cancelled);
        }
        let mut ran_nothing = false;
        let failure = match results {
            Ok((result_count, _)) => {
                ran_nothing = result_count == 0;
                run_failure(&output, tests_started, exit_code, result_count)
            }
            // What the output says about the run explains it better than the unreadable file.
            Err(ref error) => Some(
                run_failure(&output, tests_started, exit_code, 0)
                    .filter(|failure| {
                        matches!(
                            failure.kind,
                            RunFailureKind::BuildFailed | RunFailureKind::HostCrashed
                        )
                    })
                    .unwrap_or_else(|| RunFailure {
                        kind: RunFailureKind::ResultsUnreadable,
                        message: format!("{error:#}"),
                        errors: Vec::new(),
                    }),
            ),
        };
        if failure
            .as_ref()
            .is_some_and(|failure| failure.kind == RunFailureKind::HostCrashed)
            && self.panel.update(cx, |panel, _| panel.debugger_ended())?
        {
            self.panel.update(cx, |panel, cx| panel.stop_run(cx))?;
            return Ok(StepOutcome::Cancelled);
        }
        if step == 0
            && mode == TestBuildMode::NoBuild
            && !tests_started
            && matches!(
                failure.as_ref().map(|failure| failure.kind),
                Some(RunFailureKind::BuildFailed | RunFailureKind::NotStarted)
            )
        {
            self.panel.update(cx, |panel, _| {
                panel.built_projects.remove(&self.path);
            })?;
            let retry_mode = if restore_fresh {
                TestBuildMode::BuildNoRestore
            } else {
                TestBuildMode::Build
            };
            return Ok(StepOutcome::NeedsRetry(retry_mode));
        }
        if step == 0
            && mode == TestBuildMode::BuildNoRestore
            && failure.is_some()
            && needs_restore_fallback(&output)
        {
            return Ok(StepOutcome::NeedsRetry(TestBuildMode::Build));
        }
        if let (true, Ok((_, Some(name)))) = (ran_one_test, &results) {
            self.panel.update(cx, |panel, cx| {
                panel.set_sole_test(&self.path, name.clone(), cx)
            })?;
        }
        if let Some(failure) = failure {
            return Ok(StepOutcome::Failed(Some(failure), command, exit_code));
        }
        if mode != TestBuildMode::NoBuild && (tests_started || exit_code == Some(0)) {
            self.panel.update(cx, |panel, _| {
                panel.built_projects.insert(self.path.clone());
            })?;
        }
        if ran_nothing {
            let message = no_tests_ran_message(&output, exit_code);
            self.panel.update(cx, |panel, cx| {
                panel.set_no_tests_ran(&self.path, message, &command, exit_code, cx)
            })?;
        }
        Ok(StepOutcome::Passed)
    }
}

fn is_build_artifact_path(path: &str) -> bool {
    path.split('/').any(|component| {
        component.eq_ignore_ascii_case("bin")
            || component.eq_ignore_ascii_case("obj")
            || component == ".git"
            || component == ".vs"
            || component == ".idea"
    })
}

/// The runner `dotnet test` uses in `directory`: the one the nearest `global.json` at or above it
/// selects, which is the file `dotnet` itself reads.
async fn runner_of(fs: &dyn Fs, directory: &Path) -> TestRunner {
    for ancestor in directory.ancestors() {
        if let Ok(text) = fs.load(&ancestor.join("global.json")).await {
            return test_runner(Some(&text));
        }
    }
    test_runner(None)
}

async fn can_skip_restore(
    fs: &dyn Fs,
    project_abs_path: &Path,
    worktree_root: Option<&Path>,
) -> bool {
    let Some(project_dir) = project_abs_path.parent() else {
        return false;
    };
    let assets_path = project_dir.join("obj").join("project.assets.json");
    let Ok(Some(assets_meta)) = fs.metadata(&assets_path).await else {
        return false;
    };
    let Some(assets_time) = assets_meta.mtime.to_seconds_and_nanos_for_persistence() else {
        return false;
    };
    if let Ok(Some(csproj_meta)) = fs.metadata(project_abs_path).await
        && csproj_meta
            .mtime
            .to_seconds_and_nanos_for_persistence()
            .is_some_and(|time| time > assets_time)
    {
        return false;
    }
    let mut current = Some(project_dir);
    while let Some(dir) = current {
        for filename in [
            "Directory.Packages.props",
            "Directory.Build.props",
            "Directory.Build.targets",
            "global.json",
            "nuget.config",
            "NuGet.Config",
        ] {
            let candidate = dir.join(filename);
            if let Ok(Some(meta)) = fs.metadata(&candidate).await
                && meta
                    .mtime
                    .to_seconds_and_nanos_for_persistence()
                    .is_some_and(|time| time > assets_time)
            {
                return false;
            }
        }
        if worktree_root.is_some_and(|root| dir == root) {
            break;
        }
        current = dir.parent();
    }
    true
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
) -> Result<(usize, Option<String>)> {
    let mut entries = fs.read_dir(results_directory).await?;
    let mut results = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry?;
        if entry
            .extension()
            .is_some_and(|extension| extension == "trx")
        {
            let text = fs.load(&entry).await?;
            let parsed = cx.background_spawn(async move { parse_trx(&text) }).await;
            results.extend(parsed.with_context(|| format!("reading {entry:?}"))?);
            fs.remove_file(&entry, Default::default()).await.log_err();
        }
    }
    let result_count = results.len();
    let sole_name = match results.as_slice() {
        [only] => Some(only.test_name.clone()),
        _ => None,
    };
    panel.update(cx, |panel, cx| panel.apply_results(path, results, cx))?;
    Ok((result_count, sole_name))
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
        self.ensure_rows(cx);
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
            .on_action(cx.listener(Self::toggle_failed_only))
            .on_action(cx.listener(Self::show_output))
            .on_action(cx.listener(Self::dismiss_all_banners))
            .on_action(cx.listener(|this, _: &RerunLast, window, cx| this.rerun_last(window, cx)))
            .on_action(
                cx.listener(|this, _: &TogglePinResult, window, cx| this.toggle_pin(window, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusResultPane, window, cx| {
                this.open_result(true, window, cx)
            }))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|this, _: &RerunTest, window, cx| {
                this.act_on_test(|panel, target| panel.rerun_target(target, false, window, cx))
            }))
            .on_action(cx.listener(|this, _: &DebugTest, window, cx| {
                this.act_on_test(|panel, target| panel.rerun_target(target, true, window, cx))
            }))
            .on_action(cx.listener(|this, _: &GoToTestSource, window, cx| {
                this.act_on_test(|panel, target| panel.go_to_target_source(target, window, cx))
            }))
            .on_action(cx.listener(|this, _: &CopyFailureMessage, _, cx| {
                this.act_on_result(|panel, target| panel.copy_target(target, CopyKind::Message, cx))
            }))
            .on_action(cx.listener(|this, _: &CopyStackTrace, _, cx| {
                this.act_on_result(|panel, target| panel.copy_target(target, CopyKind::Stack, cx))
            }))
            .on_action(cx.listener(|this, _: &CopyOutput, _, cx| {
                this.act_on_result(|panel, target| panel.copy_target(target, CopyKind::Output, cx))
            }))
            .child(self.render_toolbar(cx))
            .children(self.render_banners(cx))
            .children(self.render_summary_strip(cx))
            .child(self.render_filter(cx))
            .child(self.render_list(window, cx))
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
    /// Copy acts on what the result pane shows. While it shows a raw output there is no test to
    /// act on, so Re-run, Debug and Go to Source act on the selected row; Copy copies the output.
    fn act_on_result(&mut self, act: impl FnOnce(&mut Self, &DetailsTarget)) {
        if let Some(target) = self.result_target() {
            act(self, &target);
        }
    }

    fn act_on_test(&mut self, act: impl FnOnce(&mut Self, &DetailsTarget)) {
        let target = match self.result_target() {
            Some(target @ DetailsTarget::Row(_)) => target,
            _ => match &self.selected {
                Some(key) => DetailsTarget::Row(key.clone()),
                None => return,
            },
        };
        act(self, &target);
    }

    pub(crate) fn rerun_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((request, debug)) = self.last_request.clone() {
            self.start_run(request, debug, window, cx);
        }
    }

    pub(crate) fn rerun_target(
        &mut self,
        target: &DetailsTarget,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let DetailsTarget::Row(key) = target {
            self.start_run(RunRequest::Row(key.clone()), debug, window, cx);
        }
    }

    pub(crate) fn go_to_target_source(
        &mut self,
        target: &DetailsTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let DetailsTarget::Row(key) = target {
            self.go_to_source(key, window, cx);
        }
    }

    /// The text of what a Copy action puts on the clipboard, `None` when there is none.
    pub(crate) fn copy_text(&self, target: &DetailsTarget, kind: CopyKind) -> Option<String> {
        match (target, kind) {
            (DetailsTarget::Output(project), CopyKind::Output) => self.log_text(project),
            (DetailsTarget::Output(_), _) => None,
            (DetailsTarget::Row(key), kind) => {
                let result = self.leaf_result(key)?;
                let text = match kind {
                    CopyKind::Message => result.message.clone()?,
                    CopyKind::Stack => result.stack_trace.clone()?,
                    CopyKind::Output => [result.stdout.as_deref(), result.stderr.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                (!text.is_empty()).then_some(text)
            }
        }
    }

    fn copy_target(&mut self, target: &DetailsTarget, kind: CopyKind, cx: &mut Context<Self>) {
        if let Some(text) = self.copy_text(target, kind) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn toggle_failed_only(&mut self, _: &ToggleFailedOnly, _: &mut Window, cx: &mut Context<Self>) {
        self.failed_only = !self.failed_only;
        self.changed(cx);
    }

    fn select_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        if let Some(key) = self.rows.get(index).map(|row| row.key.clone()) {
            self.select(key, window, cx);
            self.scroll_handle
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let next = match self.selected_index(&self.rows) {
            Some(index) => (index + 1).min(self.rows.len().saturating_sub(1)),
            None => 0,
        };
        self.select_index(next, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_rows(cx);
        let previous = self
            .selected_index(&self.rows)
            .map_or(self.rows.len().saturating_sub(1), |index| {
                index.saturating_sub(1)
            });
        self.select_index(previous, window, cx);
    }

    fn select_first(&mut self, _: &menu::SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.select_index(0, window, cx);
    }

    fn select_last(&mut self, _: &menu::SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let last = self.rows.len().saturating_sub(1);
        self.select_index(last, window, cx);
    }

    /// Enter on a group opens or closes it; on a test it opens its result in the terminal panel.
    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let Some(row) = self
            .selected_index(&self.rows)
            .and_then(|index| self.rows.get(index))
        else {
            return;
        };
        if row.expandable {
            let key = row.key.clone();
            self.toggle(&key, cx);
        } else {
            self.open_result(false, window, cx);
        }
    }

    /// Expands everything above a row, selects it and scrolls it into view. `false` when the tree
    /// has no such row.
    pub(crate) fn reveal(
        &mut self,
        key: &TestRowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let TestRowKey::Node {
            project,
            kind,
            qualified_name,
        } = key
        else {
            return false;
        };
        let Some(Discovery::Ready(tests)) =
            self.discovery_of(project).map(|entry| &entry.discovery)
        else {
            return false;
        };
        let Some(ancestors) = node_ancestors(tests.tree(), *kind, qualified_name) else {
            return false;
        };
        self.expanded.insert(TestRowKey::Project(project.clone()));
        for (ancestor_kind, ancestor_name) in ancestors {
            self.expanded.insert(TestRowKey::Node {
                project: project.clone(),
                kind: ancestor_kind,
                qualified_name: ancestor_name,
            });
        }
        self.failed_only = false;
        self.rows_dirty = true;
        self.ensure_rows(cx);
        if let Some(index) = self.rows.iter().position(|row| &row.key == key) {
            self.scroll_handle
                .scroll_to_item(index, gpui::ScrollStrategy::Center);
        }
        self.select(key.clone(), window, cx);
        self.changed(cx);
        true
    }

    fn selected_index(&self, rows: &[ExplorerRow]) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        rows.iter().position(|row| &row.key == selected)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let has_failed = self.has_failed_tests();
        let output_tooltip = if self.output_project().is_some() {
            "Show Output"
        } else {
            "No run output yet"
        };
        h_flex()
            .p_2()
            .gap_1()
            .h(ui::Tab::container_height(cx))
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                div().debug_selector(|| "run-all".into()).child(
                    IconButton::new("run-all", IconName::PlayFilled)
                        .shape(IconButtonShape::Square)
                        .tooltip(Tooltip::text("Run All"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.run_all(&RunAll, window, cx)),
                        ),
                ),
            )
            .child(
                div().debug_selector(|| "run-failed".into()).child(
                    IconButton::new("run-failed", IconName::HistoryRerun)
                        .shape(IconButtonShape::Square)
                        .disabled(!has_failed && self.can_start_run())
                        .tooltip(Tooltip::text(if has_failed || !self.can_start_run() {
                            "Run Failed"
                        } else {
                            "No failed tests"
                        }))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.run_failed(&RunFailed, window, cx)
                        })),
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
            .child(
                div().debug_selector(|| "output".into()).child(
                    IconButton::new("output", IconName::Terminal)
                        .shape(IconButtonShape::Square)
                        .disabled(self.output_project().is_none())
                        .tooltip(Tooltip::text(output_tooltip))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_output(&ShowOutput, window, cx)
                        })),
                ),
            )
            .child(
                div().debug_selector(|| "result".into()).child(
                    IconButton::new("result", IconName::ArrowUpRight)
                        .shape(IconButtonShape::Square)
                        .tooltip(Tooltip::text("Open Result"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_result(false, window, cx)),
                        ),
                ),
            )
            .child(
                div().debug_selector(|| "pin".into()).child(
                    IconButton::new("pin-result", IconName::Pin)
                        .shape(IconButtonShape::Square)
                        .toggle_state(self.pinned.is_some())
                        .tooltip(Tooltip::text(if self.pinned.is_some() {
                            "Unpin Result"
                        } else {
                            "Pin Result"
                        }))
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_pin(window, cx))),
                ),
            )
            .children(self.can_stop().then(|| {
                div().debug_selector(|| "stop".into()).child(
                    IconButton::new("stop", IconName::Stop)
                        .shape(IconButtonShape::Square)
                        .tooltip(Tooltip::text("Stop"))
                        .on_click(cx.listener(|this, _, window, cx| this.stop(&Stop, window, cx))),
                )
            }))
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
        let label = self.activity_label();
        match (label, self.queued_label()) {
            (Some(label), Some(queued)) => Some(format!("{label} · {queued}")),
            (label, queued) => label.or(queued),
        }
    }

    /// `Queued: Run PhoneNumberUtilsTest (+1 more)`: what waits for the run or the listing.
    fn queued_label(&self) -> Option<String> {
        let first = self.pending.front()?;
        let more = match self.pending.len() {
            1 => String::new(),
            count => format!(" (+{} more)", count - 1),
        };
        Some(format!(
            "Queued: {}{more}",
            self.request_name(&first.request, first.debug, false)
        ))
    }

    fn activity_label(&self) -> Option<String> {
        let Some(run) = self.run.as_ref() else {
            let listing_going = if self.source.state == SourceState::Discovering {
                self.is_discovering()
            } else {
                self.discovery_task.is_some()
            };
            return source_activity(&self.source.state, listing_going).map(str::to_string);
        };
        let name = self.project_name(&run.project);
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

    /// Every banner, newest first, each with its own dismiss button.
    fn render_banners(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.banners.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("test-banners")
                .flex_shrink_0()
                .max_h(px(280.))
                .overflow_y_scroll()
                .children(
                    self.banners
                        .iter()
                        .rev()
                        .enumerate()
                        .map(|(index, banner)| self.render_banner(index, banner, cx)),
                )
                .into_any_element(),
        )
    }

    fn render_banner(&self, index: usize, banner: &Banner, cx: &mut Context<Self>) -> AnyElement {
        let (severity, icon) = match banner.kind {
            BannerKind::Error => (Severity::Error, IconName::XCircle),
            BannerKind::Warning => (Severity::Warning, IconName::Warning),
            BannerKind::Info => (Severity::Info, IconName::Info),
        };
        let mut details = v_flex()
            .gap_1()
            .child(Label::new(banner.message.clone()).size(LabelSize::Small));
        if let Some(code) = banner.exit_code {
            details = details.child(
                Label::new(format!("Exit code {code}"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        let project_directory = banner
            .project
            .as_ref()
            .and_then(|path| self.absolute_project_path(path))
            .and_then(|path| path.parent().map(Path::to_path_buf));
        for (error_index, error) in banner.errors.iter().take(BANNER_ERRORS).enumerate() {
            let file = project_directory.as_ref().map_or_else(
                || PathBuf::from(&error.file),
                |directory| directory.join(&error.file),
            );
            let position = error.position.map(|position| {
                text::PointUtf16::new(
                    position.line.saturating_sub(1),
                    position.column.saturating_sub(1),
                )
            });
            let text = format!(
                "{}{} {}: {}",
                Path::new(&error.file)
                    .file_name()
                    .map_or(String::new(), |name| name.to_string_lossy().to_string()),
                error
                    .position
                    .map_or(String::new(), |position| format!(":{}", position.line)),
                error.code,
                error.message
            );
            details = details.child(
                div()
                    .id(("banner-error", index * 100 + error_index))
                    .debug_selector(|| format!("banner-error-{index}-{error_index}"))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_file(file.clone(), position, window, cx)
                    }))
                    .child(Label::new(text).size(LabelSize::Small).color(Color::Accent)),
            );
        }
        if banner.errors.len() > BANNER_ERRORS {
            details = details.child(
                Label::new(format!("and {} more", banner.errors.len() - BANNER_ERRORS))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        // Below the errors: a long command wraps and would push them out of view.
        if let Some(command) = banner.command.clone() {
            details = details.child(
                div()
                    .id(("banner-command", index))
                    .debug_selector(|| format!("banner-command-{index}"))
                    .cursor_pointer()
                    .tooltip(Tooltip::text("Copy command"))
                    .on_click({
                        let command = command.clone();
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(command.clone()))
                        }
                    })
                    .child(
                        Label::new(command)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .buffer_font(cx),
                    ),
            );
        }
        if !banner.tail.is_empty() {
            details = details.child(
                v_flex()
                    .id(("banner-tail", index))
                    .max_h(px(120.))
                    .overflow_y_scroll()
                    .children(banner.tail.iter().map(|line| {
                        Label::new(line.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .buffer_font(cx)
                    })),
            );
        }
        let dismissed = Banner::new(banner.kind, &banner.title, banner.message.clone());
        let mut callout = Callout::new()
            .severity(severity)
            .icon(icon)
            .title(banner.title.clone())
            .description_slot(details)
            .dismiss_action(
                div()
                    .debug_selector(|| format!("banner-dismiss-{index}"))
                    .child(
                        IconButton::new(("dismiss-banner", index), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Dismiss"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_banner(&dismissed, cx);
                            })),
                    ),
            );
        let output_project = banner
            .project
            .clone()
            .filter(|project| !banner.output_replaced && self.log_of(project).is_some());
        let build_project = banner.build_to_discover.clone();
        if output_project.is_some() || build_project.is_some() {
            callout = callout.actions_slot(
                h_flex()
                    .gap_1()
                    .children(build_project.map(|project| {
                        div()
                            .debug_selector(|| format!("banner-build-to-discover-{index}"))
                            .child(
                                Button::new(
                                    ("banner-build-to-discover", index),
                                    "Build to discover",
                                )
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.discover(&project, true, cx),
                                )),
                            )
                    }))
                    .children(output_project.map(|project| {
                        div()
                            .debug_selector(|| format!("banner-show-output-{index}"))
                            .child(
                                Button::new(("banner-show-output", index), "Show Output")
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.show_output_of(project.clone(), window, cx)
                                    })),
                            )
                    })),
            );
        }
        callout.into_any_element()
    }

    /// The counts of the whole solution: an icon and a number per outcome.
    fn total_summary(&self) -> Option<Summary> {
        let mut ready = self
            .solution
            .iter()
            .flat_map(|solution| solution.projects.iter())
            .filter_map(|entry| match &entry.discovery {
                Discovery::Ready(tests) => Some(tests.total_summary()),
                _ => None,
            })
            .peekable();
        ready.peek()?;
        Some(ready.fold(Summary::default(), |total, summary| Summary {
            total: total.total + summary.total,
            passed: total.passed + summary.passed,
            failed: total.failed + summary.failed,
            skipped: total.skipped + summary.skipped,
            running: total.running + summary.running,
        }))
    }

    fn render_summary_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let summary = self.total_summary()?;
        let source_label = self.source_label();
        let failure = match &self.source.state {
            SourceState::Unavailable(SourceUnavailable::Failed(message)) => Some(message.clone()),
            _ => None,
        };
        Some(
            h_flex()
                .id("test-summary")
                .px_2()
                .py_1()
                .gap_2()
                .flex_shrink_0()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .tooltip(Tooltip::text(summary.describe()))
                .child(counts(&summary))
                .children(source_label.map(|label| {
                    div()
                        .id("test-source")
                        .debug_selector(|| "source-label".into())
                        .when_some(failure, |this, message| {
                            this.tooltip(Tooltip::text(message))
                        })
                        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                }))
                .into_any_element(),
        )
    }

    /// Where the trees of the ready projects came from; the reason when the language server could
    /// not give them.
    fn source_label(&self) -> Option<String> {
        let sources: Vec<TreeSource> = self
            .solution
            .iter()
            .flat_map(|solution| solution.projects.iter())
            .filter_map(|entry| match &entry.discovery {
                Discovery::Ready(tests) => Some(tests.tree_source()),
                _ => None,
            })
            .collect();
        if sources.is_empty() {
            return None;
        }
        if sources.iter().all(|source| *source == TreeSource::Source) {
            return Some("from source (not built yet)".to_string());
        }
        if sources.iter().all(|source| *source == TreeSource::Listing) {
            let reason = match &self.source.state {
                SourceState::Unavailable(unavailable) => unavailable_reason(unavailable),
                _ => "",
            };
            return Some(format!("from build{reason}"));
        }
        Some("from source and build".to_string())
    }

    fn render_filter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .debug_selector(|| "filter-row".into())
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
            .child(div().min_w_0().flex_1().child(self.filter_editor.clone()))
            .child(
                div().debug_selector(|| "failed-only".into()).child(
                    IconButton::new("failed-only", IconName::Filter)
                        .shape(IconButtonShape::Square)
                        .toggle_state(self.failed_only)
                        .tooltip(Tooltip::text("Show only failed tests"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_failed_only(&ToggleFailedOnly, window, cx)
                        })),
                ),
            )
    }

    /// What the list says when the selected worktree has no solution file.
    fn no_solution_text(&self, cx: &App) -> String {
        let selected = crate::solution_view::ordered_visible_worktrees(self.project.read(cx), cx)
            .into_iter()
            .next()
            .map(|worktree| worktree.read(cx).root_name_str().to_string());
        match selected {
            Some(name) => format!("No solution in {name}"),
            None => "No tests".to_string(),
        }
    }

    fn render_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.rows.is_empty() {
            let text = if self.solution.is_none() {
                self.no_solution_text(cx)
            } else if self.failed_only {
                "No failed tests".to_string()
            } else {
                "No tests".to_string()
            };
            return v_flex()
                .flex_1()
                .p_4()
                .child(Label::new(text).color(Color::Muted))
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
        .min_h(px(96.))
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
            .debug_selector(|| format!("test-row-{index}"))
            .border_1()
            .border_r_2()
            .rounded_none()
            .pl(px(row.depth as f32 * 20.))
            .when(focused, |row| {
                row.border_color(cx.theme().colors().panel_focused_border)
            })
            .child(
                ListItem::new(("test-row-item", index))
                    .spacing(ListItemSpacing::Dense)
                    .toggle_state(selected)
                    .toggle(expandable.then_some(row.expanded))
                    .on_toggle(cx.listener(move |this, _, _, cx| this.toggle(&toggle_key, cx)))
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if event.is_right_click() {
                                return;
                            }
                            window.focus(&this.focus_handle, cx);
                            if event.click_count() >= 2 {
                                if expandable {
                                    this.toggle(&click_key, cx);
                                }
                                this.select(click_key.clone(), window, cx);
                                this.go_to_source(&click_key, window, cx);
                            } else {
                                this.select(click_key.clone(), window, cx);
                                this.open_result(false, window, cx);
                                if expandable {
                                    this.toggle(&click_key, cx);
                                }
                            }
                        }),
                    )
                    .on_secondary_mouse_down(cx.listener(
                        move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_context_menu(event.position, menu_key.clone(), window, cx);
                        },
                    ))
                    .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                    .child({
                        let label_text: SharedString = row.label.clone().into();
                        let truncated = self
                            .truncated_rows
                            .borrow()
                            .get(&index)
                            .copied()
                            .unwrap_or(false);
                        let truncated_rows = self.truncated_rows.clone();
                        let measured_label = label_text.clone();
                        let panel_entity = cx.weak_entity();
                        div()
                            .id(("test-row-label", index))
                            .relative()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .when(truncated, |this| {
                                this.tooltip(Tooltip::text(label_text.clone()))
                            })
                            .child(Label::new(label_text).single_line().truncate())
                            .child(
                                canvas(
                                    move |bounds, window, cx| {
                                        let font = window.text_style().font();
                                        let font_size = ui::TextSize::Default
                                            .rems(cx)
                                            .to_pixels(window.rem_size());
                                        let shaped = window.text_system().shape_line(
                                            measured_label.clone(),
                                            font_size,
                                            &[TextRun {
                                                len: measured_label.len(),
                                                font,
                                                ..Default::default()
                                            }],
                                            None,
                                        );
                                        let is_truncated = bounds.size.width > px(0.)
                                            && shaped.width > bounds.size.width + px(0.5);
                                        let mut cache = truncated_rows.borrow_mut();
                                        if cache.get(&index).copied() != Some(is_truncated) {
                                            cache.insert(index, is_truncated);
                                            let panel_entity = panel_entity.clone();
                                            cx.defer(move |cx| {
                                                let _ = panel_entity.update(cx, |_, cx| {
                                                    cx.notify();
                                                });
                                            });
                                        }
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                    })
                    .end_slot(self.render_row_end(index, row, cx)),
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

    /// How many tests below a row exist in source only, with a listing that does not have them.
    fn not_built_count(&self, key: &TestRowKey) -> usize {
        let TestRowKey::Node {
            project,
            kind,
            qualified_name,
        } = key
        else {
            return 0;
        };
        let Some(Discovery::Ready(tests)) =
            self.discovery_of(project).map(|entry| &entry.discovery)
        else {
            return 0;
        };
        tests
            .find_node(*kind, qualified_name)
            .map_or(0, |node| tests.not_built_count(&node.test_indices))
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
    fn render_row_end(
        &self,
        index: usize,
        row: &ExplorerRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let not_built = self.not_built_count(&row.key);
        let row_counts = |row: &ExplorerRow| {
            let mut tooltip = row.summary.describe();
            if not_built > 0 && row.summary.total > 1 {
                tooltip.push_str(&format!(" ({not_built} not built)"));
            }
            div()
                .id(("row-counts", index))
                .tooltip(Tooltip::text(tooltip))
                .child(counts(&row.summary))
                .into_any_element()
        };
        let TestRowKey::Project(path) = &row.key else {
            return match self.leaf_result(&row.key) {
                Some(result) if row.summary.total == 1 => div()
                    .debug_selector(|| format!("test-duration-{index}"))
                    .flex_shrink_0()
                    .child(duration_label(result.duration))
                    .into_any_element(),
                None if row.summary.total == 1 && not_built == 1 => div()
                    .debug_selector(|| "not-built".into())
                    .child(
                        Label::new("not built")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
                _ => row_counts(row),
            };
        };
        let Some(entry) = self.discovery_of(path) else {
            return row_counts(row);
        };
        match &entry.discovery {
            Discovery::Ready(_) => row_counts(row),
            Discovery::NeedsBuild if !self.is_loading(entry) => {
                let path = path.clone();
                Button::new("build-to-discover", "Build to discover")
                    .label_size(LabelSize::Small)
                    .disabled(self.is_running())
                    .on_click(cx.listener(move |this, _, _, cx| this.discover(&path, true, cx)))
                    .into_any_element()
            }
            Discovery::Loading | Discovery::NeedsBuild => Icon::new(IconName::LoadCircle)
                .size(IconSize::Small)
                .color(Color::Muted)
                .with_rotate_animation(2)
                .into_any_element(),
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
}

/// An icon and a number per outcome that has tests; the total alone when nothing ran.
fn counts(summary: &Summary) -> AnyElement {
    let segments = summary.segments();
    if segments.is_empty() {
        return Label::new(summary.total.to_string())
            .color(Color::Muted)
            .size(LabelSize::Small)
            .into_any_element();
    }
    h_flex()
        .gap_1p5()
        .children(segments.into_iter().map(|(state, count)| {
            let (icon, color) = state_icon(state);
            h_flex()
                .gap_0p5()
                .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                .child(
                    Label::new(count.to_string())
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
        }))
        .child(
            Label::new(format!("of {}", summary.total))
                .color(Color::Muted)
                .size(LabelSize::Small),
        )
        .into_any_element()
}

fn duration_label(duration: Duration) -> AnyElement {
    Label::new(format_duration(duration))
        .color(Color::Muted)
        .size(LabelSize::Small)
        .into_any_element()
}

/// The console lines of the last run of `entry` when that run ran `name` alone.
fn sole_console(entry: &ProjectEntry, name: &str) -> Option<Vec<String>> {
    let log = entry
        .log
        .as_ref()
        .filter(|log| log.sole_test.as_deref() == Some(name))?;
    let lines: Vec<String> = log.lines.iter().cloned().collect();
    Some(sole_test_console_lines(&lines))
}

fn result_state(result: &TestResult) -> TestState {
    match result.outcome {
        dotnet::Outcome::Passed => TestState::Passed,
        dotnet::Outcome::Failed => TestState::Failed,
        dotnet::Outcome::Skipped | dotnet::Outcome::Other(_) => TestState::Skipped,
    }
}

/// Failed when any row failed, else passed when any passed, else skipped.
fn worst_state(results: &[TestResult]) -> TestState {
    [TestState::Failed, TestState::Passed, TestState::Skipped]
        .into_iter()
        .find(|state| results.iter().any(|result| result_state(result) == *state))
        .unwrap_or(TestState::NotRun)
}

/// `Ns.C.M(args)` is a data row of `Ns.C.M`.
fn is_data_row_of(test: &str, name: &str) -> bool {
    test.strip_prefix(name)
        .is_some_and(|rest| rest.starts_with('('))
}

/// Whether the TRX name `test` is run by a lens target: the method with its data rows and
/// overloads, or every test of a class and its nested classes.
fn belongs_to_target(test: &str, name: &str, is_class: bool) -> bool {
    match test.strip_prefix(name) {
        Some(rest) if is_class => rest.starts_with(['.', '+']),
        Some(rest) => rest.is_empty() || rest.starts_with(['(', '<']),
        None => false,
    }
}

/// The nodes above `kind`/`name` in a tree, outermost first.
fn node_ancestors(
    nodes: &[dotnet::TestNode],
    kind: NodeKind,
    name: &str,
) -> Option<Vec<(NodeKind, String)>> {
    for node in nodes {
        if node.kind == kind && node.qualified_name == name {
            return Some(Vec::new());
        }
        if let Some(mut found) = node_ancestors(&node.children, kind, name) {
            found.insert(0, (node.kind, node.qualified_name.clone()));
            return Some(found);
        }
    }
    None
}

pub(crate) fn state_icon(state: TestState) -> (IconName, Color) {
    match state {
        TestState::NotRun => (IconName::Circle, Color::Muted),
        TestState::Running => (IconName::LoadCircle, Color::Accent),
        TestState::Passed => (IconName::Check, Color::Success),
        TestState::Failed => (IconName::XCircle, Color::Error),
        TestState::Skipped => (IconName::Dash, Color::Muted),
    }
}

#[path = "test_source_discovery.rs"]
mod source_discovery;

#[cfg(test)]
#[path = "test_panel_tests.rs"]
mod tests;
