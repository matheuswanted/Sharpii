use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use dap::client::SessionId;
use db::kvp::KeyValueStore;
use dotnet::{
    LaunchEntry, LaunchSelection, ProjectFile, RunnableProject, Solution, parse_launch_settings,
};
use fs::{Fs, MTime};
use gpui::{
    AnyElement, App, AppContext as _, AsyncApp, BoxShadow, Context, Entity, Global, SharedString,
    Task, WeakEntity, Window, actions, px,
};
use project::{TaskSourceKind, WorktreeId, debugger::session::OutputToken};
use task::{
    BuildTaskDefinition, DebugScenario, ResolvedTask, SaveStrategy, SpawnInTerminal, TaskContext,
    TaskTemplate,
};
use terminal::Terminal;
use terminal_view::terminal_panel::TerminalPanel;
use ui::{
    ContextMenu, ContextMenuEntry, IconPosition, PopoverMenu, PopoverMenuHandle, Tooltip,
    prelude::*,
};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{Toast, Workspace, notifications::NotificationId};
use worktree::Snapshot;

use crate::test_lens::{
    debug_adapter, installed_debug_adapter, quote_arguments, task_is_running, task_shell_kind,
};

actions!(
    dotnet,
    [
        /// Runs the selected launch profile of the active .NET project.
        RunProfile,
        /// Debugs the selected launch profile of the active .NET project.
        DebugProfile,
        /// Opens the launch profile menu of the project panel.
        SelectLaunchProfile,
        /// Switches the project panel between the file system and the solution view.
        ToggleSolutionView,
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Run,
    Watch,
}

/// How often the browser watcher looks at the output of a run.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How many of the last output lines a poll looks at.
const RECENT_LINES: usize = 100;
/// How long the Debug watcher waits for the debug session to appear.
const SESSION_WAIT: Duration = Duration::from_secs(60);

/// What the watcher sees of a run: the recent output lines and whether it still runs.
pub(crate) struct OutputSnapshot {
    pub recent_lines: Vec<String>,
    pub running: bool,
}

/// Polls `read` every `POLL_INTERVAL` and returns the URL of the first `Now listening on:` line
/// seen while the run is still going; `None` when the run ends first or `read` has nothing to
/// read.
pub(crate) async fn wait_for_listening(
    mut read: impl FnMut(&mut AsyncApp) -> Option<OutputSnapshot>,
    cx: &mut AsyncApp,
) -> Option<String> {
    loop {
        let snapshot = read(cx)?;
        if !snapshot.running {
            return None;
        }
        if let Some(url) = snapshot
            .recent_lines
            .iter()
            .find_map(|line| dotnet::listening_url(line))
        {
            return Some(url);
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

type SpawnTerminal =
    Rc<dyn Fn(&SpawnInTerminal, &mut Window, &mut App) -> Task<Result<WeakEntity<Terminal>>>>;

/// How a launcher run reaches a terminal. Production uses the workspace's terminal panel; a test
/// sets this global to hand out a terminal it can read and feed.
#[derive(Clone)]
pub(crate) struct TerminalSpawner(pub(crate) SpawnTerminal);

impl Global for TerminalSpawner {}

/// The test platform keeps only the last URL it was asked to open, so a test that counts the
/// openings reads them here.
#[cfg(test)]
pub(crate) struct RecordedUrls(pub(crate) Rc<std::cell::RefCell<Vec<String>>>);

#[cfg(test)]
impl Global for RecordedUrls {}

fn open_browser(cx: &mut App, url: &str) {
    #[cfg(test)]
    if let Some(recorded) = cx.try_global::<RecordedUrls>() {
        recorded.0.borrow_mut().push(url.to_string());
    }
    cx.open_url(url);
}

fn spawn_in_terminal(
    workspace: &WeakEntity<Workspace>,
    task: &SpawnInTerminal,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<WeakEntity<Terminal>>> {
    if let Some(spawner) = cx.try_global::<TerminalSpawner>().cloned() {
        return (spawner.0)(task, window, cx);
    }
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))
        .ok()
        .flatten();
    let Some(panel) = panel else {
        return Task::ready(Err(anyhow!("The terminal panel is not available")));
    };
    panel.update(cx, |panel, cx| panel.spawn_task(task, window, cx))
}

const STORE_NAMESPACE: &str = "dotnet_launch_profile";
const LAUNCH_SETTINGS_PATH: &str = "Properties/launchSettings.json";

struct LaunchProfilesError;

/// Panel field (an `Entity` because loads finish in the background and must update the panel).
/// Per visible worktree that has a solution: the loaded launch targets, the stored selection, the
/// in-flight load.
pub struct LaunchProfiles {
    workspace: WeakEntity<Workspace>,
    worktrees: HashMap<WorktreeId, WorktreeLaunch>,
    #[cfg(test)]
    loads_started: usize,
}

struct WorktreeLaunch {
    abs_path: Arc<Path>,
    solution_file: String,
    /// `None` until the first load finishes: nothing is rendered then.
    loaded: Option<Loaded>,
    /// Worktree-relative paths the fingerprint covers: the solution file, every project of the
    /// solution, and each project's `Properties/launchSettings.json`.
    watched: Vec<String>,
    /// Fingerprint of the load that is running or finished last; a refresh with the same value
    /// does nothing.
    requested: Vec<FileStamp>,
    stored: Option<LaunchSelection>,
    task: Option<Task<()>>,
    /// The chevron's menu, so that a palette action can open it.
    menu: PopoverMenuHandle<ContextMenu>,
    /// Waits for the app of the last Run or Debug to listen, then opens the browser. A new Run
    /// replaces it: a dropped task is cancelled.
    browser: Option<Task<()>>,
}

enum Loaded {
    Ready(Arc<[RunnableProject]>),
    /// The solution could not be read or parsed: the control is shown disabled with this as
    /// tooltip.
    Failed(SharedString),
}

/// `(path, (mtime, size))` of one watched file; `None` when it has no worktree entry.
pub(crate) type FileStamp = (String, Option<(MTime, u64)>);

impl WorktreeLaunch {
    fn new(
        abs_path: Arc<Path>,
        solution_file: &str,
        stored: Option<LaunchSelection>,
    ) -> WorktreeLaunch {
        WorktreeLaunch {
            abs_path,
            solution_file: solution_file.to_string(),
            loaded: None,
            watched: vec![solution_file.to_string()],
            requested: Vec::new(),
            stored,
            task: None,
            menu: PopoverMenuHandle::default(),
            browser: None,
        }
    }

    fn projects(&self) -> Option<&[RunnableProject]> {
        match self.loaded.as_ref()? {
            Loaded::Ready(projects) => Some(projects),
            Loaded::Failed(_) => None,
        }
    }
}

impl LaunchProfiles {
    pub fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self {
            workspace,
            worktrees: HashMap::default(),
            #[cfg(test)]
            loads_started: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn loads_started(&self) -> usize {
        self.loads_started
    }

    /// Foreground, cheap. Called from `update_visible_entries` for every visible worktree that has
    /// solution files. Picks the solution with `dotnet::effective_solution`, reads the stored
    /// selection the first time the worktree is seen, computes the fingerprint from `snapshot`,
    /// and when it differs from `requested` starts a background load that replaces `task` (a
    /// dropped task is cancelled, so the last request wins).
    pub fn refresh(
        &mut self,
        worktree_id: WorktreeId,
        snapshot: &Snapshot,
        fs: Arc<dyn Fs>,
        solution_files: &[String],
        chosen_solution: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(solution_file) = dotnet::effective_solution(solution_files, chosen_solution)
        else {
            self.forget(worktree_id, cx);
            return;
        };
        let abs_path = snapshot.abs_path().clone();
        let launch = self.worktrees.entry(worktree_id).or_insert_with(|| {
            let stored = read_stored_selection(&abs_path, cx);
            WorktreeLaunch::new(abs_path.clone(), solution_file, stored)
        });
        if launch.solution_file != solution_file {
            // The old files may be unchanged, so the fingerprint alone would never trigger the
            // load of the other solution.
            let stored = launch.stored.take();
            *launch = WorktreeLaunch::new(abs_path, solution_file, stored);
        }

        let stamps = fingerprint(snapshot, &launch.watched);
        if stamps == launch.requested {
            return;
        }
        launch.requested = stamps;
        #[cfg(test)]
        {
            self.loads_started += 1;
        }
        let snapshot = snapshot.clone();
        let solution_file = solution_file.to_string();
        launch.task = Some(cx.spawn(async move |this, cx| {
            let (loaded, watched, stamps) =
                cx.background_spawn(load(snapshot, fs, solution_file)).await;
            this.update(cx, |this, cx| {
                if let Some(launch) = this.worktrees.get_mut(&worktree_id) {
                    launch.loaded = Some(loaded);
                    launch.watched = watched;
                    launch.requested = stamps;
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    /// A worktree that lost its solution (or hides its root, or is remote). Drops its state, so no
    /// control renders.
    pub fn forget(&mut self, worktree_id: WorktreeId, cx: &mut Context<Self>) {
        if self.worktrees.remove(&worktree_id).is_some() {
            cx.notify();
        }
    }

    /// Stores and persists the selection (key = worktree absolute path, value
    /// `{"project": "<csproj path>", "profile": "<name>" | null}`, written like
    /// `SolutionView::set_choice`).
    pub fn select(
        &mut self,
        worktree_id: WorktreeId,
        selection: LaunchSelection,
        cx: &mut Context<Self>,
    ) {
        let Some(launch) = self.worktrees.get_mut(&worktree_id) else {
            return;
        };
        let key = store_key(&launch.abs_path);
        let value = stored_selection(&selection);
        launch.stored = Some(selection);
        // Spawned on the foreground so the writes reach the store in the order of the calls.
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_, _| {
            store
                .scoped(STORE_NAMESPACE)
                .write(key, value)
                .await
                .log_err();
        })
        .detach();
        cx.notify();
    }

    pub fn run(&mut self, worktree_id: WorktreeId, window: &mut Window, cx: &mut Context<Self>) {
        self.start_run(worktree_id, RunKind::Run, window, cx);
    }

    /// `dotnet watch run` with the selected profile.
    pub fn run_with_watch(
        &mut self,
        worktree_id: WorktreeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_run(worktree_id, RunKind::Watch, window, cx);
    }

    fn start_run(
        &mut self,
        worktree_id: WorktreeId,
        kind: RunKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (source_kind, resolved, entry) = match self.run_task(worktree_id, kind, cx) {
            Ok(run) => run,
            Err(error) => return self.show_error(format!("{error:#}"), cx),
        };
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.dismiss_toast(&error_toast_id(), cx)
            })
            .log_err();
        if let Some(launch) = self.worktrees.get_mut(&worktree_id) {
            launch.browser = None;
        }
        let workspace = self.workspace.clone();
        let launch = cx.weak_entity();
        window
            .spawn(cx, async move |cx| {
                Workspace::save_for_task(&workspace, SaveStrategy::All, cx).await;
                // The two things `schedule_resolved_task` records, so that the launcher's run
                // stays the task `task: rerun` repeats.
                workspace
                    .update(cx, |workspace, cx| {
                        if let Some(provider) = workspace.debugger_provider() {
                            provider.task_scheduled(cx);
                        }
                        let inventory = workspace
                            .project()
                            .read(cx)
                            .task_store()
                            .read(cx)
                            .task_inventory()
                            .cloned();
                        if let Some(inventory) = inventory {
                            inventory.update(cx, |inventory, _| {
                                inventory.task_scheduled(source_kind, resolved.clone())
                            });
                        }
                    })
                    .log_err();
                let spawned = cx.update(|window, cx| {
                    spawn_in_terminal(&workspace, &resolved.resolved, window, cx)
                })?;
                let terminal = spawned.await;
                let terminal = match terminal {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        launch
                            .update(cx, |launch, cx| launch.show_error(format!("{error:#}"), cx))
                            .log_err();
                        return Ok(());
                    }
                };
                if dotnet::wants_browser(&entry) {
                    let watcher = cx.update(|_, cx| {
                        cx.spawn(async move |cx| {
                            let listening = wait_for_listening(
                                |cx| {
                                    terminal
                                        .read_with(cx, |terminal, _| OutputSnapshot {
                                            recent_lines: terminal
                                                .last_n_non_empty_lines(RECENT_LINES),
                                            // A spawned task always has its state; a terminal
                                            // without one has nothing that could end.
                                            running: terminal.task().is_none()
                                                || task_is_running(terminal),
                                        })
                                        .ok()
                                },
                                cx,
                            )
                            .await;
                            if let Some(url) = listening
                                .and_then(|listening| dotnet::browser_url(&entry, Some(&listening)))
                            {
                                cx.update(|cx| open_browser(cx, &url));
                            }
                        })
                    })?;
                    launch
                        .update(cx, |launch, _| {
                            if let Some(state) = launch.worktrees.get_mut(&worktree_id) {
                                state.browser = Some(watcher);
                            }
                        })
                        .log_err();
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    pub fn debug(&mut self, worktree_id: WorktreeId, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = installed_debug_adapter(cx) {
            self.show_error(format!("{error:#}"), cx);
            return;
        }
        let eligible = self
            .selected(worktree_id)
            .map(|(_, entry)| entry.clone())
            .filter(|entry| dotnet::wants_browser(entry));
        let sessions_before = session_ids(&self.workspace, cx);
        if !self.start_debug_scenario(worktree_id, window, cx) {
            return;
        }
        if let Some(entry) = eligible {
            self.watch_debug_session(worktree_id, entry, sessions_before, cx);
        }
    }

    /// Opens the browser once the output of the new debug session says the app listens.
    fn watch_debug_session(
        &mut self,
        worktree_id: WorktreeId,
        entry: LaunchEntry,
        sessions_before: HashSet<u32>,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let watcher = cx.spawn(async move |_, cx| {
            let mut session_id: Option<u32> = None;
            let mut polls_without_session = 0usize;
            let mut output_token = OutputToken(0);
            let listening = wait_for_listening(
                |cx| {
                    let snapshot = workspace
                        .read_with(cx, |workspace, cx| {
                            let dap_store = workspace.project().read(cx).dap_store().read(cx);
                            let followed = session_to_follow(
                                session_id,
                                dap_store.sessions().map(|session| {
                                    let session = session.read(cx);
                                    (session.session_id().0, session.is_terminated())
                                }),
                                &sessions_before,
                            )?;
                            let found = dap_store.session_by_id(SessionId(followed))?.read(cx);
                            session_id = Some(followed);
                            // Only what arrived since the last poll: the lines read before
                            // held no URL, or the watcher would have stopped.
                            let (events, next_token) = found.output(output_token);
                            let lines: Vec<String> = events
                                .flat_map(|event| event.output.lines().map(str::to_string))
                                .collect();
                            output_token = next_token;
                            Some(OutputSnapshot {
                                recent_lines: lines,
                                running: !found.is_terminated(),
                            })
                        })
                        .ok()?;
                    match snapshot {
                        Some(snapshot) => Some(snapshot),
                        None => {
                            polls_without_session += 1;
                            (POLL_INTERVAL * polls_without_session as u32 <= SESSION_WAIT)
                                .then_some(OutputSnapshot {
                                    recent_lines: Vec::new(),
                                    running: true,
                                })
                        }
                    }
                },
                cx,
            )
            .await;
            if let Some(url) =
                listening.and_then(|listening| dotnet::browser_url(&entry, Some(&listening)))
            {
                cx.update(|cx| open_browser(cx, &url));
            }
        });
        if let Some(state) = self.worktrees.get_mut(&worktree_id) {
            state.browser = Some(watcher);
        }
    }

    /// Opens the chevron's menu; nothing happens until the control has been drawn once.
    pub fn show_menu(&self, worktree_id: WorktreeId, window: &mut Window, cx: &mut App) {
        if let Some(launch) = self.worktrees.get(&worktree_id) {
            launch.menu.show(window, cx);
        }
    }

    /// Whether the chevron's menu is open.
    #[cfg(any(test, feature = "test-support"))]
    pub fn menu_is_deployed(&self, worktree_id: WorktreeId) -> bool {
        self.worktrees
            .get(&worktree_id)
            .is_some_and(|launch| launch.menu.is_deployed())
    }

    /// Builds the scenario of the selection and hands it to the debugger; a failure is a toast.
    fn start_debug_scenario(
        &mut self,
        worktree_id: WorktreeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.debug_scenario(debug_adapter(cx), worktree_id) {
            Ok(scenario) => self
                .workspace
                .update(cx, |workspace, cx| {
                    workspace.dismiss_toast(&error_toast_id(), cx);
                    workspace.start_debug_session(
                        scenario,
                        TaskContext::default().into(),
                        None,
                        Some(worktree_id),
                        window,
                        cx,
                    );
                })
                .is_ok(),
            Err(error) => {
                self.show_error(format!("{error:#}"), cx);
                false
            }
        }
    }

    /// `project › profile` of the selection, `None` while loading or when nothing is available.
    pub fn selected_label(&self, worktree_id: WorktreeId) -> Option<String> {
        self.selected(worktree_id)
            .map(|(project, entry)| label(project, entry))
    }

    fn selected(&self, worktree_id: WorktreeId) -> Option<(&RunnableProject, &LaunchEntry)> {
        let launch = self.worktrees.get(&worktree_id)?;
        selected_entry(launch.projects()?, launch.stored.as_ref())
    }

    /// The selection and the absolute path of its project file; an unavailable entry gives its
    /// reason as the error.
    fn selection(
        &self,
        worktree_id: WorktreeId,
    ) -> Result<(&RunnableProject, &LaunchEntry, PathBuf)> {
        let (project, entry) = self
            .selected(worktree_id)
            .context("No launch profile is selected.")?;
        if let Some(reason) = &entry.unavailable {
            bail!("{reason}");
        }
        let launch = self
            .worktrees
            .get(&worktree_id)
            .context("No launch profile is selected.")?;
        Ok((project, entry, launch.abs_path.join(&project.project_path)))
    }

    fn run_task(
        &self,
        worktree_id: WorktreeId,
        kind: RunKind,
        cx: &App,
    ) -> Result<(TaskSourceKind, ResolvedTask, LaunchEntry)> {
        let (project, entry, project_file) = self.selection(worktree_id)?;
        let project_directory = parent_directory(&project_file)?;
        let shell_kind = self
            .workspace
            .read_with(cx, |workspace, cx| task_shell_kind(workspace, cx))?;

        let project_file_text = project_file.to_string_lossy();
        let arguments = match kind {
            RunKind::Run => dotnet::run_arguments(project, entry, &project_file_text),
            RunKind::Watch => dotnet::watch_arguments(project, entry, &project_file_text),
        }
        .iter()
        .map(|argument| literal(argument))
        .collect();
        let label_text = match kind {
            RunKind::Run => format!("Run {}", label(project, entry)),
            RunKind::Watch => format!("Run {} (watch)", label(project, entry)),
        };
        // The launcher opens the browser itself, once, so `dotnet watch` must not open a second one.
        let env = match kind {
            RunKind::Run => HashMap::default(),
            RunKind::Watch => HashMap::from_iter([(
                "DOTNET_WATCH_SUPPRESS_LAUNCH_BROWSER".to_string(),
                "1".to_string(),
            )]),
        };
        let template = TaskTemplate {
            label: literal(&label_text),
            env,
            command: "dotnet".to_string(),
            args: quote_arguments(arguments, shell_kind),
            // `dotnet run` ignores `workingDirectory`, and a directory that does not exist would
            // make the terminal fail to start.
            cwd: Some(literal(&project_directory)),
            use_new_terminal: false,
            allow_concurrent_runs: true,
            show_summary: true,
            show_command: true,
            save: SaveStrategy::All,
            ..TaskTemplate::default()
        };
        let source_kind = TaskSourceKind::AbsPath {
            id_base: "dotnet-launch-profile".into(),
            abs_path: project_file,
        };
        let resolved = template
            .resolve_task(&source_kind.to_id_base(), &TaskContext::default())
            .context("Could not resolve the run task")?;
        Ok((source_kind, resolved, entry.clone()))
    }

    fn debug_scenario(
        &self,
        adapter: &'static str,
        worktree_id: WorktreeId,
    ) -> Result<DebugScenario> {
        let (project, entry, project_file) = self.selection(worktree_id)?;
        let project_directory = parent_directory(&project_file)?;
        let launch = dotnet::debug_launch(project, entry, &project_directory, &|name| {
            std::env::var(name).ok()
        })
        .map_err(|reason| anyhow!(reason))?;

        let build_template = TaskTemplate {
            label: literal(&format!("Build {}", project.name)),
            command: "dotnet".to_string(),
            // The debug panel's build step quotes the arguments itself.
            args: dotnet::build_arguments(project, &project_file.to_string_lossy())
                .iter()
                .map(|argument| literal(argument))
                .collect(),
            cwd: Some(literal(&project_directory)),
            save: SaveStrategy::All,
            show_summary: true,
            show_command: true,
            ..TaskTemplate::default()
        };
        let environment: serde_json::Map<String, serde_json::Value> = launch
            .env
            .iter()
            .map(|(name, value)| (name.clone(), literal(value).into()))
            .collect();
        let arguments: Vec<String> = launch
            .args
            .iter()
            .map(|argument| literal(argument))
            .collect();
        // Zed substitutes `program` and `cwd` twice: once when it makes them relative to the
        // worktree, once with every other string.
        let config = serde_json::json!({
            "request": "launch",
            "program": literal(&literal(&launch.program)),
            "args": arguments,
            "cwd": literal(&literal(&launch.cwd)),
            "env": environment,
        });
        Ok(DebugScenario {
            adapter: SharedString::new_static(adapter),
            label: format!("Debug {}", label(project, entry)).into(),
            build: Some(BuildTaskDefinition::Template {
                task_template: build_template,
                locator_name: None,
            }),
            config,
            tcp_connection: None,
        })
    }

    fn show_error(&self, message: String, cx: &mut Context<Self>) {
        log::error!("dotnet launch profiles: {message}");
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(Toast::new(error_toast_id(), message).autohide(), cx);
            })
            .log_err();
    }
}

/// Ids of every debug session of the workspace's project, terminated ones included: a session
/// that ended but whose tab is still open must not pass for the one a Debug starts.
fn session_ids(workspace: &WeakEntity<Workspace>, cx: &App) -> HashSet<u32> {
    workspace
        .read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .dap_store()
                .read(cx)
                .sessions()
                .map(|session| session.read(cx).session_id().0)
                .collect()
        })
        .unwrap_or_default()
}

/// The session the Debug watcher reads: the one it already follows, else the lowest-numbered
/// live session that did not exist when the Debug started.
fn session_to_follow(
    followed: Option<u32>,
    sessions: impl IntoIterator<Item = (u32, bool)>,
    sessions_before: &HashSet<u32>,
) -> Option<u32> {
    match followed {
        Some(followed) => sessions
            .into_iter()
            .map(|(id, _)| id)
            .find(|id| *id == followed),
        None => sessions
            .into_iter()
            .filter(|(id, terminated)| !terminated && !sessions_before.contains(id))
            .map(|(id, _)| id)
            .min(),
    }
}

/// The stored selection when it is available, else the first available entry; when nothing is
/// available the first entry, so that its reason can be shown.
fn selected_entry<'a>(
    projects: &'a [RunnableProject],
    stored: Option<&LaunchSelection>,
) -> Option<(&'a RunnableProject, &'a LaunchEntry)> {
    dotnet::select(projects, stored).or_else(|| {
        let project = projects.first()?;
        Some((project, project.entries.first()?))
    })
}

fn error_toast_id() -> NotificationId {
    NotificationId::unique::<LaunchProfilesError>()
}

fn parent_directory(project_file: &Path) -> Result<String> {
    Ok(project_file
        .parent()
        .context("The project file has no directory")?
        .to_string_lossy()
        .into_owned())
}

/// The text of a dropdown entry and of the trigger: `project › profile`.
fn label(project: &RunnableProject, entry: &LaunchEntry) -> String {
    format!("{} › {}", project.name, entry.name)
}

/// Zed treats `$` in task templates and debug configs as a variable; `$$` is a literal one.
fn literal(value: &str) -> String {
    value.replace('$', "$$")
}

fn store_key(worktree_abs_path: &Path) -> String {
    worktree_abs_path.to_string_lossy().into_owned()
}

fn stored_selection(selection: &LaunchSelection) -> String {
    serde_json::json!({ "project": selection.project_path, "profile": selection.profile })
        .to_string()
}

fn parse_stored_selection(text: &str) -> Option<LaunchSelection> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let project_path = value.get("project")?.as_str()?.to_string();
    let profile = match value.get("profile")? {
        serde_json::Value::Null => None,
        serde_json::Value::String(profile) => Some(profile.clone()),
        _ => return None,
    };
    Some(LaunchSelection {
        project_path,
        profile,
    })
}

/// An unreadable or ill-formed value is no selection.
fn read_stored_selection(worktree_abs_path: &Path, cx: &App) -> Option<LaunchSelection> {
    KeyValueStore::global(cx)
        .scoped(STORE_NAMESPACE)
        .read(&store_key(worktree_abs_path))
        .log_err()
        .flatten()
        .as_deref()
        .and_then(parse_stored_selection)
}

pub(crate) fn fingerprint(snapshot: &Snapshot, watched: &[String]) -> Vec<FileStamp> {
    watched
        .iter()
        .map(|path| {
            let stamp = RelPath::from_unix_str(path)
                .ok()
                .and_then(|path| snapshot.entry_for_path(path))
                .and_then(|entry| entry.mtime.map(|mtime| (mtime, entry.size)));
            (path.clone(), stamp)
        })
        .collect()
}

/// Reads the solution, its projects and their launch settings. Returns what the control shows, the
/// worktree-relative paths it depends on, and the fingerprint of those paths in `snapshot`.
async fn load(
    snapshot: Snapshot,
    fs: Arc<dyn Fs>,
    solution_file: String,
) -> (Loaded, Vec<String>, Vec<FileStamp>) {
    let mut watched = vec![solution_file.clone()];
    let loaded =
        match read_runnable_projects(&snapshot, fs.as_ref(), &solution_file, &mut watched).await {
            Ok(projects) => Loaded::Ready(projects.into()),
            Err(error) => Loaded::Failed(format!("{error:#}").into()),
        };
    let stamps = fingerprint(&snapshot, &watched);
    (loaded, watched, stamps)
}

async fn read_runnable_projects(
    snapshot: &Snapshot,
    fs: &dyn Fs,
    solution_file: &str,
    watched: &mut Vec<String>,
) -> Result<Vec<RunnableProject>> {
    let root = snapshot.abs_path();
    // A root that holds only a project file has no solution to read: the project is the solution.
    let solution = if dotnet::is_root_project_file_name(solution_file) {
        Solution::single_project(solution_file)
    } else {
        let text = fs
            .load(&root.join(solution_file))
            .await
            .with_context(|| format!("Could not read {solution_file}"))?;
        Solution::parse(solution_file, &text)?
    };

    let mut runnable = Vec::new();
    for solution_project in solution.projects() {
        let directory = solution_project
            .path
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory);
        let settings_path = if directory.is_empty() {
            LAUNCH_SETTINGS_PATH.to_string()
        } else {
            format!("{directory}/{LAUNCH_SETTINGS_PATH}")
        };
        watched.push(solution_project.path.clone());
        watched.push(settings_path.clone());

        let project_text = match fs.load(&root.join(&solution_project.path)).await {
            Ok(text) => text,
            Err(error) => {
                log::warn!(
                    "dotnet launch profiles: {}: {error:#}",
                    solution_project.path
                );
                continue;
            }
        };
        let project_file = match ProjectFile::parse(&project_text) {
            Ok(project_file) => project_file,
            Err(error) => {
                log::warn!(
                    "dotnet launch profiles: {}: {error:#}",
                    solution_project.path
                );
                continue;
            }
        };
        // Only a runnable project is worth reading its launch settings for.
        if dotnet::runnable_project(
            &solution_project.name,
            &solution_project.path,
            &project_file,
            None,
        )
        .is_none()
        {
            continue;
        }
        let launch_settings = read_launch_settings(fs, &root.join(&settings_path)).await;
        runnable.extend(dotnet::runnable_project(
            &solution_project.name,
            &solution_project.path,
            &project_file,
            launch_settings,
        ));
    }
    Ok(runnable)
}

async fn read_launch_settings(
    fs: &dyn Fs,
    path: &Path,
) -> Option<Result<Vec<dotnet::LaunchProfile>, String>> {
    if !fs.is_file(path).await {
        return None;
    }
    Some(match fs.load(path).await {
        Ok(text) => parse_launch_settings(&text).map_err(|error| format!("{error:#}")),
        Err(error) => Err(format!("{error:#}")),
    })
}

/// What the Run and Debug buttons say on hover: the reason one is disabled, else what it launches.
fn launch_tooltips(project: &RunnableProject, entry: &LaunchEntry) -> (String, String) {
    let selected_label = label(project, entry);
    (
        entry
            .unavailable
            .clone()
            .unwrap_or_else(|| format!("Run {selected_label}")),
        dotnet::debug_blocker(project, entry).unwrap_or_else(|| format!("Debug {selected_label}")),
    )
}

/// The control for the root row's end slot, or `None` (state missing, still loading, or no
/// runnable project): Run, Debug and a profile dropdown chevron on one dim background. Tagged
/// `debug_selector` "launch-profile-control", "launch-run", "launch-debug" and "launch-profile-chevron".
pub fn render_launch_control(
    launch: &Entity<LaunchProfiles>,
    worktree_id: WorktreeId,
    cx: &App,
) -> Option<AnyElement> {
    let state = launch.read(cx).worktrees.get(&worktree_id)?;
    // The dim background and rounded corners of a button group are copied from the unpushed-commit
    // badge in git_ui/src/git_panel.rs:8331-8336 (`rounded_sm` + `element_background`); the
    // trailing chevron is the split button's (git_ui/src/git_ui.rs:1345-1348, XSmall `ChevronDown`).
    let group = h_flex()
        .id("launch-profile-control")
        .relative()
        .flex_none()
        .rounded_sm()
        .bg(cx.theme().colors().element_background)
        .debug_selector(|| "launch-profile-control".into())
        // dotnet-fork:
        .occlude()
        .on_click(|_, _, cx| cx.stop_propagation());
    // The inset outline of `SplitButton` (ui/src/components/button/split_button.rs): in some
    // themes `element_background` equals the panel background, so the fill alone cannot show.
    let outline = div()
        .absolute()
        .inset_0()
        .rounded_sm()
        .shadow(vec![
            BoxShadow::new(px(0.), px(0.), cx.theme().colors().border.opacity(0.8))
                .spread_radius(px(1.))
                .inset(),
        ])
        .debug_selector(|| "launch-profile-outline".into());
    let button =
        |id: &'static str, icon: IconName| IconButton::new(id, icon).icon_size(IconSize::Small);
    let chevron =
        |id: &'static str| IconButton::new(id, IconName::ChevronDown).icon_size(IconSize::XSmall);

    let projects = match state.loaded.as_ref()? {
        Loaded::Failed(message) => {
            let reason = format!("Solution failed to load: {message}");
            return Some(
                group
                    .child(
                        button("launch-run", IconName::PlayFilled)
                            .disabled(true)
                            .tooltip(Tooltip::text(reason.clone())),
                    )
                    .child(
                        button("launch-debug", IconName::Debug)
                            .disabled(true)
                            .tooltip(Tooltip::text(reason.clone())),
                    )
                    .child(
                        chevron("launch-profile-chevron")
                            .disabled(true)
                            .tooltip(Tooltip::text(reason)),
                    )
                    .child(outline)
                    .into_any_element(),
            );
        }
        Loaded::Ready(projects) => projects,
    };
    let (project, entry) = selected_entry(projects, state.stored.as_ref())?;

    let (run_tooltip, debug_tooltip) = launch_tooltips(project, entry);

    let run_button = {
        let launch = launch.downgrade();
        button("launch-run", IconName::PlayFilled)
            .disabled(entry.unavailable.is_some())
            .tooltip(Tooltip::text(run_tooltip))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                launch
                    .update(cx, |launch, cx| launch.run(worktree_id, window, cx))
                    .log_err();
            })
    };
    let debug_button = {
        let launch = launch.downgrade();
        button("launch-debug", IconName::Debug)
            .disabled(dotnet::debug_blocker(project, entry).is_some())
            .tooltip(Tooltip::text(debug_tooltip))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                launch
                    .update(cx, |launch, cx| launch.debug(worktree_id, window, cx))
                    .log_err();
            })
    };

    let selected_path = project.project_path.clone();
    let selected_profile = entry.profile.as_ref().map(|profile| profile.name.clone());
    let projects = Arc::clone(projects);
    let launch = launch.downgrade();
    let menu = PopoverMenu::new("launch-profile-menu")
        .with_handle(state.menu.clone())
        .trigger_with_tooltip(
            chevron("launch-profile-chevron"),
            Tooltip::text("Select launch profile"),
        )
        .menu(move |window, cx| {
            Some(launch_menu(
                window,
                cx,
                Arc::clone(&projects),
                (selected_path.clone(), selected_profile.clone()),
                launch.clone(),
                worktree_id,
            ))
        });

    Some(
        group
            .child(
                div()
                    .debug_selector(|| "launch-run".into())
                    .child(run_button),
            )
            .child(
                div()
                    .debug_selector(|| "launch-debug".into())
                    .child(debug_button),
            )
            .child(
                div()
                    .debug_selector(|| "launch-profile-chevron".into())
                    .child(menu),
            )
            .child(outline)
            .into_any_element(),
    )
}

/// One header per project and one entry per profile; the selection is checked and an unavailable
/// entry is disabled with its reason in the label.
fn launch_menu(
    window: &mut Window,
    cx: &mut App,
    projects: Arc<[RunnableProject]>,
    selected: (String, Option<String>),
    launch: WeakEntity<LaunchProfiles>,
    worktree_id: WorktreeId,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, move |mut menu, _, _| {
        menu = menu
            .entry("Run with Watch", None, {
                let launch = launch.clone();
                move |window, cx| {
                    launch
                        .update(cx, |launch, cx| {
                            launch.run_with_watch(worktree_id, window, cx)
                        })
                        .log_err();
                }
            })
            .separator();
        for project in projects.iter() {
            menu = menu.header(project.name.clone());
            for entry in &project.entries {
                let profile = entry.profile.as_ref().map(|profile| profile.name.clone());
                let toggled = project.project_path == selected.0 && profile == selected.1;
                let text = match &entry.unavailable {
                    Some(reason) => format!("{} ({reason})", entry.name),
                    None => entry.name.clone(),
                };
                let selection = LaunchSelection {
                    project_path: project.project_path.clone(),
                    profile,
                };
                let launch = launch.clone();
                menu = menu.item(
                    ContextMenuEntry::new(text)
                        .toggleable(IconPosition::Start, toggled)
                        .disabled(entry.unavailable.is_some())
                        .handler(move |_, cx| {
                            launch
                                .update(cx, |launch, cx| {
                                    launch.select(worktree_id, selection.clone(), cx)
                                })
                                .log_err();
                        }),
                );
            }
        }
        menu
    })
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use pretty_assertions::assert_eq;
    use project::Project;
    use serde_json::json;
    use task::{Shell, ShellBuilder, SpawnInTerminal, substitute_variables_in_str};
    use util::{get_system_shell, path};
    use workspace::{AppState, MultiWorkspace};

    use super::*;
    use crate::test_support::{
        RecordingDebuggerProvider, argv_of_command_line, argv_through_shell, toast_shown,
    };

    // Real: the files of zed-dotnet-target (copies in crates/dotnet/fixtures, source
    // zed-dotnet-plan/design/fixtures/W3/): the solution, the csproj of the two runnable projects
    // and of the unit test project, and the two launchSettings files.
    const REAL_SLNX: &str = include_str!("../../dotnet/fixtures/VendorSmart.Core.Api.slnx");
    const VENDOR_CORE_API_CSPROJ: &str =
        include_str!("../../dotnet/fixtures/csproj.VendorCoreApi.csproj");
    const VENDOR_CORE_API_SETTINGS: &str =
        include_str!("../../dotnet/fixtures/launchSettings.VendorCoreApi.json");
    const APP_HOST_CSPROJ: &str =
        include_str!("../../dotnet/fixtures/csproj.VendorSmart.Core.Api.AppHost.csproj");
    const APP_HOST_SETTINGS: &str =
        include_str!("../../dotnet/fixtures/launchSettings.AppHost.json");
    const UNIT_TEST_CSPROJ: &str =
        include_str!("../../dotnet/fixtures/csproj.VendorSmart.Core.Api.UnitTest.csproj");

    // synthetic
    const TOOL_SLNX: &str = r#"<Solution><Project Path="Tool/Tool.csproj" /></Solution>"#;
    // synthetic
    const TOOL_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup>
</Project>"#;

    /// The real solution with the real runnable projects; the other 17 projects of the solution
    /// are absent from the tree, as they would be after a half checkout.
    fn real_tree() -> serde_json::Value {
        json!({
            "VendorSmart.Core.Api.slnx": REAL_SLNX,
            "VendorCoreApi": {
                "VendorCoreApi.csproj": VENDOR_CORE_API_CSPROJ,
                "Program.cs": "var builder = 1;",
                "Properties": { "launchSettings.json": VENDOR_CORE_API_SETTINGS },
            },
            "VendorSmart.Core.Api.AppHost": {
                "VendorSmart.Core.Api.AppHost.csproj": APP_HOST_CSPROJ,
                "Properties": { "launchSettings.json": APP_HOST_SETTINGS },
            },
            "VendorSmart.Core.Api.UnitTest": {
                "VendorSmart.Core.Api.UnitTest.csproj": UNIT_TEST_CSPROJ,
            },
        })
    }

    /// One console project `Tool` under `directory`, with the given launch settings text.
    fn tool_tree(directory: &str, settings: Option<&str>, csproj: &str) -> serde_json::Value {
        let slnx = TOOL_SLNX.replace("Tool/Tool.csproj", &format!("{directory}/Tool.csproj"));
        let mut project = json!({ "Tool.csproj": csproj });
        if let Some(settings) = settings {
            project["Properties"] = json!({ "launchSettings.json": settings });
        }
        json!({ "Tool.slnx": slnx, directory: project })
    }

    struct Harness {
        fs: Arc<FakeFs>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        launch: Entity<LaunchProfiles>,
        worktree_id: WorktreeId,
        spawned: Rc<RefCell<Vec<SpawnInTerminal>>>,
        /// The terminal of every launcher run, in order; the test writes the app's output here.
        terminals: Rc<RefCell<Vec<Entity<Terminal>>>>,
        opened_urls: Rc<RefCell<Vec<String>>>,
        scenarios: Rc<RefCell<Vec<DebugScenario>>>,
        scenario_worktrees: Rc<RefCell<Vec<Option<WorktreeId>>>>,
    }

    async fn setup(
        cx: &mut TestAppContext,
        tree: serde_json::Value,
    ) -> (Harness, &mut VisualTestContext) {
        cx.update(|cx| {
            AppState::test(cx);
            // The stored selections live in the key-value store; a database per test keeps tests
            // apart.
            cx.set_global(db::AppDatabase::test_new());
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), tree).await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let spawned = Rc::new(RefCell::new(Vec::new()));
        let terminals: Rc<RefCell<Vec<Entity<Terminal>>>> = Rc::default();
        let opened_urls: Rc<RefCell<Vec<String>>> = Rc::default();
        cx.update(|_, cx| {
            let recorded = spawned.clone();
            let terminals = terminals.clone();
            cx.set_global(TerminalSpawner(Rc::new(move |task, _, cx| {
                recorded.borrow_mut().push(task.clone());
                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        terminal::terminal_settings::CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        util::paths::PathStyle::local(),
                    )
                    .subscribe(cx)
                });
                let weak = terminal.downgrade();
                terminals.borrow_mut().push(terminal);
                Task::ready(Ok(weak))
            })));
            cx.set_global(RecordedUrls(opened_urls.clone()));
        });
        let debugger = RecordingDebuggerProvider::default();
        let scenarios = debugger.scenarios.clone();
        let scenario_worktrees = debugger.worktree_ids.clone();
        workspace.update(cx, |workspace, _| {
            workspace.set_debugger_provider(debugger);
        });
        let launch = cx.new(|_| LaunchProfiles::new(workspace.downgrade()));
        let worktree_id = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .expect("the project has a worktree")
                .read(cx)
                .id()
        });
        (
            Harness {
                fs,
                project,
                workspace,
                launch,
                worktree_id,
                spawned,
                terminals,
                opened_urls,
                scenarios,
                scenario_worktrees,
            },
            cx,
        )
    }

    fn refresh_with(
        harness: &Harness,
        launch: &Entity<LaunchProfiles>,
        solution_files: &[&str],
        chosen: Option<&str>,
        cx: &mut VisualTestContext,
    ) {
        let snapshot = harness.project.read_with(cx, |project, cx| {
            project
                .worktree_for_id(harness.worktree_id, cx)
                .expect("the worktree exists")
                .read(cx)
                .snapshot()
        });
        let solution_files: Vec<String> =
            solution_files.iter().map(|file| file.to_string()).collect();
        let fs: Arc<dyn Fs> = harness.fs.clone();
        launch.update(cx, |launch, cx| {
            launch.refresh(
                harness.worktree_id,
                &snapshot,
                fs,
                &solution_files,
                chosen,
                cx,
            )
        });
        cx.run_until_parked();
    }

    fn refresh(harness: &Harness, solution_file: &str, cx: &mut VisualTestContext) {
        refresh_with(harness, &harness.launch, &[solution_file], None, cx);
    }

    fn project_names(harness: &Harness, cx: &mut VisualTestContext) -> Vec<String> {
        harness.launch.read_with(cx, |launch, _| {
            launch
                .worktrees
                .get(&harness.worktree_id)
                .and_then(WorktreeLaunch::projects)
                .map(|projects| {
                    projects
                        .iter()
                        .map(|project| project.name.clone())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn selected_label(
        launch: &Entity<LaunchProfiles>,
        worktree_id: WorktreeId,
        cx: &mut VisualTestContext,
    ) -> Option<String> {
        launch.read_with(cx, |launch, _| launch.selected_label(worktree_id))
    }

    fn select(
        harness: &Harness,
        project_path: &str,
        profile: Option<&str>,
        cx: &mut VisualTestContext,
    ) {
        harness.launch.update(cx, |launch, cx| {
            launch.select(
                harness.worktree_id,
                LaunchSelection {
                    project_path: project_path.to_string(),
                    profile: profile.map(str::to_string),
                },
                cx,
            )
        });
        cx.run_until_parked();
    }

    fn run(harness: &Harness, cx: &mut VisualTestContext) {
        harness.launch.update_in(cx, |launch, window, cx| {
            launch.run(harness.worktree_id, window, cx)
        });
        cx.run_until_parked();
    }

    fn debug_scenario_started(harness: &Harness, cx: &mut VisualTestContext) {
        harness.launch.update_in(cx, |launch, window, cx| {
            launch.start_debug_scenario(harness.worktree_id, window, cx)
        });
        cx.run_until_parked();
    }

    fn error_toast_shown(harness: &Harness, cx: &mut VisualTestContext) -> bool {
        toast_shown(&harness.workspace, &error_toast_id(), cx)
    }

    #[gpui::test]
    async fn refresh_loads_the_runnable_projects_of_the_solution_in_order(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        assert_eq!(project_names(&harness, cx), Vec::<String>::new());

        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        assert_eq!(
            project_names(&harness, cx),
            ["VendorCoreApi", "VendorSmart.Core.Api.AppHost"]
        );
    }

    #[gpui::test]
    async fn the_label_shows_project_and_profile_of_the_default_selection(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;

        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("VendorCoreApi › VendorCoreApi".to_string())
        );
    }

    fn tooltips(harness: &Harness, cx: &mut VisualTestContext) -> Option<(String, String)> {
        harness.launch.read_with(cx, |launch, _| {
            launch
                .selected(harness.worktree_id)
                .map(|(project, entry)| launch_tooltips(project, entry))
        })
    }

    #[gpui::test]
    async fn the_run_and_debug_tooltips_name_what_they_launch(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        assert_eq!(
            tooltips(&harness, cx),
            Some((
                "Run VendorCoreApi › VendorCoreApi".to_string(),
                "Debug VendorCoreApi › VendorCoreApi".to_string()
            ))
        );

        select(
            &harness,
            "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj",
            Some("http"),
            cx,
        );

        assert_eq!(
            tooltips(&harness, cx),
            Some((
                "Run VendorSmart.Core.Api.AppHost › http".to_string(),
                "Debug VendorSmart.Core.Api.AppHost › http".to_string()
            ))
        );
    }

    #[gpui::test]
    async fn the_tooltips_of_a_blocked_entry_give_the_reason_instead(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", Some("{ not json"), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        let (run, debug) = tooltips(&harness, cx).expect("the entry is selected");

        assert!(
            run.starts_with("Properties/launchSettings.json is not valid"),
            "{run}"
        );
        assert_eq!(debug, run);
    }

    #[gpui::test]
    async fn choosing_an_entry_persists_per_worktree_and_a_new_instance_restores_it(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        select(
            &harness,
            "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj",
            Some("http"),
            cx,
        );

        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("VendorSmart.Core.Api.AppHost › http".to_string())
        );
        let restored = cx.new(|_| LaunchProfiles::new(harness.workspace.downgrade()));
        refresh_with(
            &harness,
            &restored,
            &["VendorSmart.Core.Api.slnx"],
            None,
            cx,
        );
        assert_eq!(
            selected_label(&restored, harness.worktree_id, cx),
            Some("VendorSmart.Core.Api.AppHost › http".to_string())
        );
        let other_worktree = cx.update(|_, cx| read_stored_selection(Path::new("/elsewhere"), cx));
        assert_eq!(other_worktree, None);
    }

    #[gpui::test]
    async fn the_default_entry_selection_is_stored_and_restored(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        select(&harness, "Tool/Tool.csproj", None, cx);

        let restored = cx.new(|_| LaunchProfiles::new(harness.workspace.downgrade()));
        refresh_with(&harness, &restored, &["Tool.slnx"], None, cx);

        assert_eq!(
            restored.read_with(cx, |launch, _| launch
                .worktrees
                .get(&harness.worktree_id)
                .and_then(|state| state.stored.clone())),
            Some(LaunchSelection {
                project_path: "Tool/Tool.csproj".to_string(),
                profile: None
            })
        );
    }

    #[gpui::test]
    async fn a_stored_selection_that_no_longer_exists_falls_back_to_the_first_available(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        select(
            &harness,
            "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj",
            Some("http"),
            cx,
        );

        // synthetic: AppHost's file now has only the `https` profile
        harness
            .fs
            .write(
                Path::new(path!(
                    "/root/VendorSmart.Core.Api.AppHost/Properties/launchSettings.json"
                )),
                r#"{ "profiles": { "https": { "commandName": "Project" } } }"#.as_bytes(),
            )
            .await
            .expect("the file is written");
        cx.run_until_parked();
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("VendorCoreApi › VendorCoreApi".to_string())
        );
    }

    #[gpui::test]
    async fn a_refresh_without_file_changes_does_not_reload_and_a_changed_launch_settings_does(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;
        let loads = |harness: &Harness, cx: &mut VisualTestContext| {
            harness
                .launch
                .read_with(cx, |launch, _| launch.loads_started())
        };
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        assert_eq!(loads(&harness, cx), 1);

        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        assert_eq!(loads(&harness, cx), 1, "nothing changed");

        // synthetic: a second profile appears
        harness
            .fs
            .write(Path::new(path!("/root/VendorCoreApi/Properties/launchSettings.json")), r#"{ "profiles": { "One": { "commandName": "Project" }, "Two": { "commandName": "Project" } } }"#.as_bytes())
            .await
            .expect("the file is written");
        cx.run_until_parked();
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        assert_eq!(loads(&harness, cx), 2);
        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("VendorCoreApi › One".to_string())
        );
    }

    #[gpui::test]
    async fn switching_the_solution_loads_the_other_one(cx: &mut TestAppContext) {
        // synthetic: two solutions over the same tree
        let mut tree = tool_tree("Tool", None, TOOL_CSPROJ);
        tree["Empty.slnx"] = json!("<Solution />");
        let (harness, cx) = setup(cx, tree).await;

        refresh_with(
            &harness,
            &harness.launch,
            &["Empty.slnx", "Tool.slnx"],
            None,
            cx,
        );
        assert_eq!(project_names(&harness, cx), Vec::<String>::new());
        refresh_with(
            &harness,
            &harness.launch,
            &["Empty.slnx", "Tool.slnx"],
            Some("Tool.slnx"),
            cx,
        );

        assert_eq!(project_names(&harness, cx), ["Tool"]);
    }

    #[gpui::test]
    async fn a_missing_launch_settings_gives_the_default_entry(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", None, TOOL_CSPROJ)).await;

        refresh(&harness, "Tool.slnx", cx);

        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("Tool › Default".to_string())
        );
    }

    #[gpui::test]
    async fn an_invalid_launch_settings_gives_a_disabled_entry(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", Some("{ not json"), TOOL_CSPROJ)).await;

        refresh(&harness, "Tool.slnx", cx);

        let entries = harness.launch.read_with(cx, |launch, _| {
            launch
                .worktrees
                .get(&harness.worktree_id)
                .and_then(WorktreeLaunch::projects)
                .map(|projects| projects[0].entries.clone())
                .unwrap_or_default()
        });
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "launchSettings.json");
        assert!(entries[0].unavailable.as_deref().is_some_and(|reason| {
            reason.starts_with("Properties/launchSettings.json is not valid")
        }));
        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("Tool › launchSettings.json".to_string())
        );
        assert!(cx.update(|_, cx| {
            render_launch_control(&harness.launch, harness.worktree_id, cx).is_some()
        }));
        let reason = harness.launch.read_with(cx, |launch, _| {
            launch
                .selection(harness.worktree_id)
                .err()
                .map(|error| error.to_string())
        });
        assert!(
            reason.is_some_and(|reason| reason.starts_with("Properties/launchSettings.json")),
            "run and debug report the reason of the only entry"
        );
    }

    #[gpui::test]
    async fn a_failing_solution_load_shows_the_disabled_state(cx: &mut TestAppContext) {
        let mut tree = tool_tree("Tool", None, TOOL_CSPROJ);
        // synthetic
        tree["Tool.slnx"] = json!("<Solution><Project Path=");
        let (harness, cx) = setup(cx, tree).await;

        refresh(&harness, "Tool.slnx", cx);

        assert!(harness.launch.read_with(cx, |launch, _| matches!(
            launch
                .worktrees
                .get(&harness.worktree_id)
                .and_then(|state| state.loaded.as_ref()),
            Some(Loaded::Failed(_))
        )));
        assert!(cx.update(|_, cx| {
            render_launch_control(&harness.launch, harness.worktree_id, cx).is_some()
        }));
    }

    #[gpui::test]
    async fn a_solution_without_a_runnable_project_renders_nothing(cx: &mut TestAppContext) {
        // synthetic: a library only
        let library = TOOL_CSPROJ.replace("<OutputType>Exe</OutputType>", "");
        let (harness, cx) = setup(cx, tool_tree("Tool", None, &library)).await;

        refresh(&harness, "Tool.slnx", cx);

        assert_eq!(project_names(&harness, cx), Vec::<String>::new());
        assert!(cx.update(|_, cx| {
            render_launch_control(&harness.launch, harness.worktree_id, cx).is_none()
        }));
    }

    #[gpui::test]
    async fn nothing_renders_before_the_first_load_and_after_forget(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        let rendered = |harness: &Harness, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                render_launch_control(&harness.launch, harness.worktree_id, cx).is_some()
            })
        };
        assert!(!rendered(&harness, cx));

        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        assert!(rendered(&harness, cx));
        harness
            .launch
            .update(cx, |launch, cx| launch.forget(harness.worktree_id, cx));

        assert!(!rendered(&harness, cx));
    }

    #[gpui::test]
    async fn refresh_without_solution_files_forgets_the_worktree(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        refresh_with(&harness, &harness.launch, &[], None, cx);

        assert_eq!(project_names(&harness, cx), Vec::<String>::new());
        assert!(cx.update(|_, cx| {
            render_launch_control(&harness.launch, harness.worktree_id, cx).is_none()
        }));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_schedules_dotnet_run_with_the_project_and_profile(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        run(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        let task = &spawned[0];
        assert_eq!(task.command.as_deref(), Some("dotnet"));
        assert_eq!(
            argv_through_shell(task, &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                path!("/root/VendorCoreApi/VendorCoreApi.csproj").to_string(),
                "--launch-profile".to_string(),
                "VendorCoreApi".to_string(),
            ]
        );
        assert_eq!(task.cwd, Some(PathBuf::from(path!("/root/VendorCoreApi"))));
        assert_eq!(task.full_label, "Run VendorCoreApi › VendorCoreApi");
        assert!(task.allow_concurrent_runs);
        assert!(!task.use_new_terminal);
        assert!(task.show_summary && task.show_command);
        assert!(!error_toast_shown(&harness, cx));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_of_the_default_entry_passes_no_launch_profile(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                path!("/root/Tool/Tool.csproj").to_string(),
                "--no-launch-profile".to_string(),
            ]
        );
        assert_eq!(spawned[0].full_label, "Run Tool › Default");
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_quotes_a_path_with_spaces_and_a_profile_name_with_dollars_and_quotes(
        cx: &mut TestAppContext,
    ) {
        // synthetic: the profile name is `My $$app "x"`
        let settings = r#"{ "profiles": { "My $$app \"x\"": { "commandName": "Project" } } }"#;
        let (harness, cx) = setup(cx, tool_tree("with space", Some(settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                path!("/root/with space/Tool.csproj").to_string(),
                "--launch-profile".to_string(),
                "My $$app \"x\"".to_string(),
            ]
        );
        assert_eq!(
            spawned[0].cwd,
            Some(PathBuf::from(path!("/root/with space")))
        );
        assert_eq!(spawned[0].full_label, "Run Tool › My $$app \"x\"");
    }

    #[gpui::test]
    async fn run_without_an_available_entry_runs_nothing_and_shows_a_toast(
        cx: &mut TestAppContext,
    ) {
        // synthetic: the only profile is an IISExpress one
        let settings = r#"{ "profiles": { "IIS": { "commandName": "IISExpress" } } }"#;
        let (harness, cx) = setup(cx, tool_tree("Tool", Some(settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);

        assert!(harness.spawned.borrow().is_empty());
        assert!(error_toast_shown(&harness, cx));
    }

    async fn adapter_of_a_debug_scenario(
        cx: &mut TestAppContext,
        selected: Option<settings::DotnetDebugAdapter>,
    ) -> String {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        if let Some(adapter) = selected {
            cx.update(|_, cx| crate::test_support::select_dotnet_adapter(adapter, cx));
        }

        debug_scenario_started(&harness, cx);

        let scenarios = harness.scenarios.borrow();
        assert_eq!(scenarios.len(), 1);
        scenarios[0].adapter.to_string()
    }

    #[gpui::test]
    async fn debug_uses_sharpdbg_by_default(cx: &mut TestAppContext) {
        assert_eq!(adapter_of_a_debug_scenario(cx, None).await, "sharpdbg");
    }

    #[gpui::test]
    async fn debug_uses_netcoredbg_when_the_setting_selects_it(cx: &mut TestAppContext) {
        let selected = Some(settings::DotnetDebugAdapter::Netcoredbg);
        assert_eq!(
            adapter_of_a_debug_scenario(cx, selected).await,
            "netcoredbg"
        );
    }

    #[gpui::test]
    async fn debug_builds_the_scenario_with_a_build_template_and_a_launch_config(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        debug_scenario_started(&harness, cx);

        let scenarios = harness.scenarios.borrow();
        assert_eq!(scenarios.len(), 1);
        let scenario = &scenarios[0];
        assert_eq!(scenario.adapter.as_ref(), "sharpdbg");
        assert_eq!(
            scenario.label.as_ref(),
            "Debug VendorCoreApi › VendorCoreApi"
        );
        assert_eq!(
            scenario.config,
            json!({
                "request": "launch",
                "program": path!("/root/VendorCoreApi/bin/Debug/net11.0/VendorCoreApi.dll"),
                "args": [],
                "cwd": path!("/root/VendorCoreApi"),
                "env": {
                    "ASPNETCORE_ENVIRONMENT": "Development",
                    "ASPNETCORE_URLS": "http://localhost:5000",
                    "DOTNET_LAUNCH_PROFILE": "VendorCoreApi",
                },
            })
        );
        let Some(BuildTaskDefinition::Template {
            task_template,
            locator_name,
        }) = &scenario.build
        else {
            panic!("the scenario has a build template");
        };
        assert_eq!(*locator_name, None);
        assert_eq!(task_template.label, "Build VendorCoreApi");
        assert_eq!(task_template.command, "dotnet");
        assert_eq!(
            task_template.args,
            ["build", path!("/root/VendorCoreApi/VendorCoreApi.csproj")]
        );
        assert_eq!(
            task_template.cwd.as_deref(),
            Some(path!("/root/VendorCoreApi"))
        );
        assert_eq!(task_template.save, SaveStrategy::All);
        assert!(task_template.show_summary && task_template.show_command);
        assert_eq!(
            *harness.scenario_worktrees.borrow(),
            [Some(harness.worktree_id)]
        );
        assert!(!error_toast_shown(&harness, cx));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn the_debug_build_template_survives_zed_s_shell_builder_without_double_quoting(
        cx: &mut TestAppContext,
    ) {
        // synthetic: a project directory with a space
        let (harness, cx) = setup(cx, tool_tree("with space", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        debug_scenario_started(&harness, cx);
        let scenarios = harness.scenarios.borrow();
        let Some(BuildTaskDefinition::Template { task_template, .. }) = &scenarios[0].build else {
            panic!("the scenario has a build template");
        };
        let resolved = task_template
            .resolve_task("dotnet-launch-profile", &TaskContext::default())
            .expect("the template resolves")
            .resolved;
        let shell = get_system_shell();

        // What `running.rs` does with the resolved build task.
        let (_, args) = ShellBuilder::new(&Shell::Program(shell.clone()), false)
            .build(resolved.command.clone(), &resolved.args);

        let command_line = args.last().expect("the shell gets a command line");
        assert_eq!(
            argv_of_command_line(command_line, &shell),
            [
                "build".to_string(),
                path!("/root/with space/Tool.csproj").to_string()
            ]
        );
    }

    #[gpui::test]
    async fn dollar_signs_in_env_and_args_reach_the_program_intact(cx: &mut TestAppContext) {
        // synthetic: a connection string and an argument that look like Zed variables
        let settings = r#"{ "profiles": { "P": {
            "commandName": "Project",
            "commandLineArgs": "--x=$HOME --y=${ZED_WORKTREE_ROOT} 100%",
            "environmentVariables": { "Db": "Password=pa$$word;Other=$(Y)" }
        } } }"#;
        let (harness, cx) = setup(cx, tool_tree("Tool", Some(settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        debug_scenario_started(&harness, cx);
        let scenarios = harness.scenarios.borrow();
        let config = &scenarios[0].config;
        let substituted = |value: &serde_json::Value, times: usize| {
            let mut text = value.as_str().expect("a string").to_string();
            for _ in 0..times {
                text = substitute_variables_in_str(&text, &TaskContext::default())
                    .expect("the substitution succeeds");
            }
            text
        };

        assert_eq!(
            substituted(&config["env"]["Db"], 1),
            "Password=pa$$word;Other=$(Y)"
        );
        assert_eq!(
            config["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|argument| substituted(argument, 1))
                .collect::<Vec<_>>(),
            ["--x=$HOME", "--y=${ZED_WORKTREE_ROOT}", "100%"]
        );
        assert_eq!(substituted(&config["cwd"], 2), path!("/root/Tool"));
    }

    #[gpui::test]
    async fn a_dollar_sign_in_the_project_path_reaches_the_program_intact(cx: &mut TestAppContext) {
        // synthetic: a project directory named `a$$b` (a single `$` would survive one substitution)
        let (harness, cx) = setup(cx, tool_tree("a$$b", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        debug_scenario_started(&harness, cx);
        let scenarios = harness.scenarios.borrow();
        let config = &scenarios[0].config;

        let mut program = config["program"].as_str().expect("program").to_string();
        for _ in 0..2 {
            program = substitute_variables_in_str(&program, &TaskContext::default())
                .expect("the substitution succeeds");
        }

        assert_eq!(program, path!("/root/a$$b/bin/Debug/net11.0/Tool.dll"));
    }

    #[gpui::test]
    async fn debug_without_the_adapter_shows_a_toast_and_starts_nothing(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);

        harness.launch.update_in(cx, |launch, window, cx| {
            launch.debug(harness.worktree_id, window, cx)
        });
        cx.run_until_parked();

        assert!(harness.scenarios.borrow().is_empty());
        assert!(error_toast_shown(&harness, cx));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn debug_is_unavailable_when_the_program_cannot_be_derived_while_run_still_works(
        cx: &mut TestAppContext,
    ) {
        // synthetic: the project moves its output
        let moved = TOOL_CSPROJ.replace(
            "</PropertyGroup>",
            "<OutputPath>out/</OutputPath></PropertyGroup>",
        );
        let (harness, cx) = setup(cx, tool_tree("Tool", None, &moved)).await;
        refresh(&harness, "Tool.slnx", cx);

        debug_scenario_started(&harness, cx);
        assert!(harness.scenarios.borrow().is_empty());
        assert!(error_toast_shown(&harness, cx));
        let debug_button_reason = harness.launch.read_with(cx, |launch, _| {
            launch
                .selected(harness.worktree_id)
                .and_then(|(project, entry)| dotnet::debug_blocker(project, entry))
        });
        assert_eq!(
            debug_button_reason.as_deref(),
            Some("The project sets OutputPath, so the path of the built dll is not known.")
        );

        run(&harness, cx);

        assert_eq!(harness.spawned.borrow().len(), 1);
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn a_classic_sln_with_backslash_project_paths_loads_runs_and_debugs(
        cx: &mut TestAppContext,
    ) {
        // synthetic: the shape of the real crates/dotnet/fixtures/Sample.generated.sln (backslash
        // paths, a space in the directory), with one console project
        let sln = "Microsoft Visual Studio Solution File, Format Version 12.00\n\
            Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Tool\", \"src\\My Tool\\Tool.csproj\", \"{18DE9AA1-9CD3-48C3-AAFA-2B57CDD024AE}\"\n\
            EndProject\n";
        let settings = r#"{ "profiles": { "Dev": { "commandName": "Project" } } }"#;
        let (harness, cx) = setup(
            cx,
            json!({
                "All.sln": sln,
                "src": { "My Tool": {
                    "Tool.csproj": TOOL_CSPROJ,
                    "Properties": { "launchSettings.json": settings },
                } },
            }),
        )
        .await;

        refresh(&harness, "All.sln", cx);
        run(&harness, cx);
        debug_scenario_started(&harness, cx);

        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("Tool › Dev".to_string())
        );
        let spawned = harness.spawned.borrow();
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                path!("/root/src/My Tool/Tool.csproj").to_string(),
                "--launch-profile".to_string(),
                "Dev".to_string(),
            ]
        );
        let scenarios = harness.scenarios.borrow();
        assert_eq!(
            scenarios[0].config["program"],
            json!(path!("/root/src/My Tool/bin/Debug/net11.0/Tool.dll"))
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn a_profile_working_directory_is_used_by_debug_and_run_starts_in_the_project_directory(
        cx: &mut TestAppContext,
    ) {
        // synthetic
        let settings = r#"{ "profiles": { "P": { "commandName": "Project", "workingDirectory": "sub dir" } } }"#;
        let (harness, cx) = setup(cx, tool_tree("Tool", Some(settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);
        debug_scenario_started(&harness, cx);

        // `dotnet run` ignores `workingDirectory`, and the terminal fails to start in a missing one.
        assert_eq!(
            harness.spawned.borrow()[0].cwd,
            Some(PathBuf::from(path!("/root/Tool")))
        );
        let scenarios = harness.scenarios.borrow();
        assert_eq!(
            scenarios[0].config["cwd"],
            json!(path!("/root/Tool/sub dir"))
        );
        let Some(BuildTaskDefinition::Template { task_template, .. }) = &scenarios[0].build else {
            panic!("the scenario has a build template");
        };
        assert_eq!(
            task_template.cwd.as_deref(),
            Some(path!("/root/Tool")),
            "the build runs in the project directory, not the profile's directory"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn debug_expands_percent_references_from_the_process_environment_like_dotnet_run(
        cx: &mut TestAppContext,
    ) {
        // synthetic: any variable of the test process whose value `split_command_line` keeps whole
        let (name, path) = std::env::vars()
            .find(|(name, value)| {
                !name.is_empty()
                    && !name.contains('%')
                    && !value.is_empty()
                    && !value.contains(|character: char| {
                        character.is_whitespace() || matches!(character, '"' | '\\' | '%')
                    })
            })
            .expect("the test process has a plain environment variable");
        let settings = format!(
            r#"{{ "profiles": {{ "P": {{ "commandName": "Project",
            "commandLineArgs": "--p=%{name}% %DOTNET_LAUNCH_PROFILE_UNSET%",
            "environmentVariables": {{ "V": "%{name}%/y" }} }} }} }}"#
        );
        let (harness, cx) = setup(cx, tool_tree("Tool", Some(&settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        debug_scenario_started(&harness, cx);

        let scenarios = harness.scenarios.borrow();
        assert_eq!(
            scenarios[0].config["args"],
            json!([
                literal(&format!("--p={path}")),
                "%DOTNET_LAUNCH_PROFILE_UNSET%"
            ])
        );
        assert_eq!(
            scenarios[0].config["env"]["V"],
            json!(literal(&format!("{path}/y")))
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn a_multi_target_project_runs_and_builds_with_the_first_framework(
        cx: &mut TestAppContext,
    ) {
        // synthetic = crates/dotnet/fixtures/csproj.Multi1.synthetic.csproj
        let multi = include_str!("../../dotnet/fixtures/csproj.Multi1.synthetic.csproj");
        let (harness, cx) = setup(cx, tool_tree("Tool", None, multi)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);
        debug_scenario_started(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                path!("/root/Tool/Tool.csproj").to_string(),
                "--framework".to_string(),
                "net11.0".to_string(),
                "--no-launch-profile".to_string(),
            ]
        );
        let scenarios = harness.scenarios.borrow();
        let Some(BuildTaskDefinition::Template { task_template, .. }) = &scenarios[0].build else {
            panic!("the scenario has a build template");
        };
        assert_eq!(
            task_template.args,
            [
                "build",
                path!("/root/Tool/Tool.csproj"),
                "--framework",
                "net11.0"
            ]
        );
        assert_eq!(
            scenarios[0].config["program"],
            json!(path!("/root/Tool/bin/Debug/net11.0/multi.renamed.dll"))
        );
    }

    #[gpui::test]
    async fn a_solution_project_outside_the_worktree_or_missing_is_skipped_without_failing(
        cx: &mut TestAppContext,
    ) {
        // synthetic: one project above the worktree root, one that does not exist, one real
        let slnx = r#"<Solution>
            <Project Path="../Outside/Outside.csproj" />
            <Project Path="Ghost/Ghost.csproj" />
            <Project Path="Tool/Tool.csproj" />
        </Solution>"#;
        let (harness, cx) = setup(
            cx,
            json!({ "All.slnx": slnx, "Tool": { "Tool.csproj": TOOL_CSPROJ } }),
        )
        .await;

        refresh(&harness, "All.slnx", cx);

        assert_eq!(project_names(&harness, cx), ["Tool"]);
        assert!(!error_toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn run_and_debug_without_any_loaded_solution_show_a_toast_and_start_nothing(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;

        run(&harness, cx);
        debug_scenario_started(&harness, cx);

        assert!(harness.spawned.borrow().is_empty());
        assert!(harness.scenarios.borrow().is_empty());
        assert!(error_toast_shown(&harness, cx));
    }

    #[gpui::test]
    async fn a_malformed_stored_selection_is_ignored(cx: &mut TestAppContext) {
        // synthetic values in the store
        for value in [
            "",
            "not json",
            "[]",
            r#"{"project": 3, "profile": null}"#,
            r#"{"project": "Tool/Tool.csproj"}"#,
            r#"{"project": "Tool/Tool.csproj", "profile": 7}"#,
        ] {
            assert_eq!(parse_stored_selection(value), None, "{value:?}");
        }
        assert_eq!(
            parse_stored_selection(r#"{"project": "Tool/Tool.csproj", "profile": null}"#),
            Some(LaunchSelection {
                project_path: "Tool/Tool.csproj".to_string(),
                profile: None
            })
        );
        let (harness, cx) = setup(cx, tool_tree("Tool", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        assert_eq!(
            selected_label(&harness.launch, harness.worktree_id, cx),
            Some("Tool › Default".to_string())
        );
    }

    // TEST stage, round 2.
    #[cfg(unix)]
    #[gpui::test]
    async fn tester_run_survives_single_quotes_backticks_and_backslashes_in_the_path_and_profile(
        cx: &mut TestAppContext,
    ) {
        // synthetic: the profile name is `it's `x` \ y`
        let settings = r#"{ "profiles": { "it's `x` \\ y": { "commandName": "Project" } } }"#;
        let directory = "Bob's `app` x";
        let (harness, cx) = setup(cx, tool_tree(directory, Some(settings), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "run".to_string(),
                "--project".to_string(),
                format!("{}/{directory}/Tool.csproj", path!("/root")),
                "--launch-profile".to_string(),
                "it's `x` \\ y".to_string(),
            ]
        );
    }

    #[gpui::test]
    async fn tester_debug_of_the_real_apphost_https_profile_carries_the_real_variables(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, real_tree()).await;
        refresh(&harness, "VendorSmart.Core.Api.slnx", cx);
        select(
            &harness,
            "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj",
            Some("https"),
            cx,
        );

        debug_scenario_started(&harness, cx);

        let scenarios = harness.scenarios.borrow();
        assert_eq!(scenarios.len(), 1);
        let config = &scenarios[0].config;
        assert_eq!(
            config["program"],
            path!(
                "/root/VendorSmart.Core.Api.AppHost/bin/Debug/net11.0/VendorSmart.Core.Api.AppHost.dll"
            )
        );
        assert_eq!(
            config["env"]["ASPNETCORE_URLS"],
            "https://localhost:17162;http://localhost:15299"
        );
        assert_eq!(config["env"]["DOTNET_LAUNCH_PROFILE"], "https");
        assert_eq!(config["env"].as_object().map(|env| env.len()), Some(7));
        assert_eq!(config["args"], json!([]));
        assert_eq!(
            scenarios[0].label.as_ref(),
            "Debug VendorSmart.Core.Api.AppHost › https"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn tester_debug_paths_with_quotes_and_backticks_reach_the_program_intact(
        cx: &mut TestAppContext,
    ) {
        // synthetic
        let directory = "Bob's `app` x";
        let (harness, cx) = setup(cx, tool_tree(directory, None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        debug_scenario_started(&harness, cx);

        let scenarios = harness.scenarios.borrow();
        let config = &scenarios[0].config;
        let mut program = config["program"].as_str().expect("program").to_string();
        for _ in 0..2 {
            program = substitute_variables_in_str(&program, &TaskContext::default())
                .expect("the substitution succeeds");
        }
        assert_eq!(
            program,
            format!("{}/{directory}/bin/Debug/net11.0/Tool.dll", path!("/root"))
        );
        let Some(BuildTaskDefinition::Template { task_template, .. }) = &scenarios[0].build else {
            panic!("the scenario has a build template");
        };
        let resolved = task_template
            .resolve_task("dotnet-launch-profile", &TaskContext::default())
            .expect("the template resolves")
            .resolved;
        let shell = get_system_shell();
        let (_, args) = ShellBuilder::new(&Shell::Program(shell.clone()), false)
            .build(resolved.command.clone(), &resolved.args);
        assert_eq!(
            argv_of_command_line(args.last().expect("a command line"), &shell),
            [
                "build".to_string(),
                format!("{}/{directory}/Tool.csproj", path!("/root"))
            ]
        );
    }

    // R3: watch, the browser and the record of a run.

    // synthetic: a web-like profile with `launchBrowser`, one without, and the plain default
    const WEB_SETTINGS: &str = r#"{ "profiles": {
        "browser": { "commandName": "Project", "launchBrowser": true, "launchUrl": "hello", "applicationUrl": "http://localhost:5100" },
        "quiet": { "commandName": "Project", "applicationUrl": "http://localhost:5100" }
    } }"#;
    // Real: the lines `dotnet run` prints (zed-dotnet-plan/design/fixtures/R3/webdemo-run.browser.stdout.txt)
    const LISTENING_LINES: &str = "info: Microsoft.Hosting.Lifetime[14]\n      Now listening on: http://localhost:5100\ninfo: Microsoft.Hosting.Lifetime[0]\n      Application started. Press Ctrl+C to shut down.\n";

    fn run_with_watch(harness: &Harness, cx: &mut VisualTestContext) {
        harness.launch.update_in(cx, |launch, window, cx| {
            launch.run_with_watch(harness.worktree_id, window, cx)
        });
        cx.run_until_parked();
    }

    fn feed(harness: &Harness, terminal: usize, text: &str, cx: &mut VisualTestContext) {
        let terminal = harness.terminals.borrow()[terminal].clone();
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(text.as_bytes(), cx)
        });
    }

    fn wait_polls(polls: u32, cx: &mut VisualTestContext) {
        for _ in 0..polls {
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_with_watch_schedules_dotnet_watch_run_with_the_profile(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run_with_watch(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1);
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "watch".to_string(),
                "run".to_string(),
                "--project".to_string(),
                path!("/root/App/Tool.csproj").to_string(),
                "--launch-profile".to_string(),
                "browser".to_string(),
            ]
        );
        assert_eq!(spawned[0].full_label, "Run Tool › browser (watch)");
        assert_eq!(
            spawned[0]
                .env
                .get("DOTNET_WATCH_SUPPRESS_LAUNCH_BROWSER")
                .map(String::as_str),
            Some("1")
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn run_with_watch_of_the_default_entry_passes_no_launch_profile(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("Tool", None, TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);

        run_with_watch(&harness, cx);

        let spawned = harness.spawned.borrow();
        assert_eq!(
            argv_through_shell(&spawned[0], &get_system_shell()),
            [
                "watch".to_string(),
                "run".to_string(),
                "--project".to_string(),
                path!("/root/Tool/Tool.csproj").to_string(),
                "--no-launch-profile".to_string(),
            ]
        );
    }

    #[gpui::test]
    async fn the_menu_starts_with_run_with_watch(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        let projects = harness.launch.read_with(cx, |launch, _| {
            launch
                .worktrees
                .get(&harness.worktree_id)
                .and_then(WorktreeLaunch::projects)
                .map(|projects| projects.to_vec())
                .unwrap_or_default()
        });

        let menu = cx.update(|window, cx| {
            launch_menu(
                window,
                cx,
                projects.into(),
                ("App/Tool.csproj".to_string(), Some("browser".to_string())),
                harness.launch.downgrade(),
                harness.worktree_id,
            )
        });

        // The menu has no text accessor: the first entry is found by pressing it.
        menu.update_in(cx, |menu, window, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            menu.confirm(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();
        let spawned = harness.spawned.borrow();
        assert_eq!(spawned.len(), 1, "the first entry started a run");
        assert_eq!(spawned[0].full_label, "Run Tool › browser (watch)");
    }

    // The scripted reader of `wait_for_listening`: a line list per poll and whether it still runs.
    async fn wait_scripted(
        cx: &mut TestAppContext,
        script: Vec<(Vec<&'static str>, bool)>,
    ) -> (Option<String>, usize) {
        let polls = Rc::new(RefCell::new(0usize));
        let seen = polls.clone();
        let mut script = script.into_iter();
        let result = cx.spawn(async move |cx| {
            let mut cx = cx.clone();
            wait_for_listening(
                move |_| {
                    *seen.borrow_mut() += 1;
                    script.next().map(|(lines, running)| OutputSnapshot {
                        recent_lines: lines.into_iter().map(str::to_string).collect(),
                        running,
                    })
                },
                &mut cx,
            )
            .await
        });
        for _ in 0..10 {
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
        let result = result.await;
        let polls = *polls.borrow();
        (result, polls)
    }

    #[gpui::test]
    async fn wait_for_listening_returns_the_url_when_the_line_appears_after_three_polls(
        cx: &mut TestAppContext,
    ) {
        let (url, polls) = wait_scripted(
            cx,
            vec![
                (vec![], true),
                (vec!["info: starting"], true),
                (vec!["info: starting"], true),
                (vec!["Now listening on: http://localhost:5100"], true),
            ],
        )
        .await;

        assert_eq!(url.as_deref(), Some("http://localhost:5100"));
        assert_eq!(polls, 4);
    }

    #[gpui::test]
    async fn wait_for_listening_never_opens_when_the_process_ends_first(cx: &mut TestAppContext) {
        let (url, _) = wait_scripted(
            cx,
            vec![
                (vec!["info: starting"], true),
                (vec!["info: crashed"], false),
                (vec!["Now listening on: http://localhost:5100"], true),
            ],
        )
        .await;
        assert_eq!(url, None);

        let (url, _) = wait_scripted(
            cx,
            vec![(vec!["Now listening on: http://localhost:5100"], false)],
        )
        .await;
        assert_eq!(
            url, None,
            "a line seen after the process ended does not count"
        );
    }

    #[gpui::test]
    async fn wait_for_listening_ignores_a_second_listening_line(cx: &mut TestAppContext) {
        let (url, polls) = wait_scripted(
            cx,
            vec![(
                vec![
                    "Now listening on: http://localhost:5100",
                    "Now listening on: https://localhost:7100",
                ],
                true,
            )],
        )
        .await;

        assert_eq!(url.as_deref(), Some("http://localhost:5100"));
        assert_eq!(polls, 1);
    }

    #[gpui::test]
    async fn wait_for_listening_ignores_lines_before_the_marker(cx: &mut TestAppContext) {
        let (url, _) = wait_scripted(
            cx,
            vec![
                (
                    vec!["Application started. Press Ctrl+C to shut down."],
                    true,
                ),
                (vec!["Hosting environment: Development"], true),
                (vec!["      Now listening on: http://localhost:5100"], true),
            ],
        )
        .await;

        assert_eq!(url.as_deref(), Some("http://localhost:5100"));
    }

    #[gpui::test]
    async fn run_opens_the_browser_once_for_a_profile_with_launch_browser(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        select(&harness, "App/Tool.csproj", Some("browser"), cx);

        run(&harness, cx);
        wait_polls(3, cx);
        assert_eq!(
            *harness.opened_urls.borrow(),
            Vec::<String>::new(),
            "never before the line"
        );

        // The app restarts: the watcher of the first run is replaced.
        run(&harness, cx);
        feed(&harness, 0, LISTENING_LINES, cx);
        wait_polls(2, cx);
        assert_eq!(
            *harness.opened_urls.borrow(),
            Vec::<String>::new(),
            "the old terminal's line belongs to a cancelled watcher"
        );

        feed(&harness, 1, LISTENING_LINES, cx);
        wait_polls(2, cx);
        assert_eq!(
            *harness.opened_urls.borrow(),
            vec!["http://localhost:5100/hello".to_string()]
        );
        feed(
            &harness,
            1,
            "      Now listening on: http://localhost:5100\n",
            cx,
        );
        wait_polls(3, cx);
        assert_eq!(harness.opened_urls.borrow().len(), 1, "once per run");
    }

    #[gpui::test]
    async fn run_never_opens_the_browser_without_launch_browser(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        select(&harness, "App/Tool.csproj", Some("quiet"), cx);

        run(&harness, cx);
        feed(&harness, 0, LISTENING_LINES, cx);
        wait_polls(4, cx);

        assert_eq!(*harness.opened_urls.borrow(), Vec::<String>::new());
    }

    // The profile has `launchBrowser: true` and no `applicationUrl`; the URL then comes from the
    // first `Now listening on:` line (D13), so the watcher starts from the profile switch.
    #[gpui::test]
    async fn run_opens_the_browser_for_a_launch_browser_profile_without_application_url(
        cx: &mut TestAppContext,
    ) {
        // synthetic
        const NO_URL_SETTINGS: &str = r#"{ "profiles": {
            "browser": { "commandName": "Project", "launchBrowser": true, "launchUrl": "hello" }
        } }"#;
        let (harness, cx) = setup(cx, tool_tree("App", Some(NO_URL_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        select(&harness, "App/Tool.csproj", Some("browser"), cx);

        run(&harness, cx);
        feed(&harness, 0, LISTENING_LINES, cx);
        wait_polls(3, cx);

        assert_eq!(
            *harness.opened_urls.borrow(),
            vec!["http://localhost:5100/hello".to_string()],
            "the listening URL stands in for the missing applicationUrl"
        );
    }

    #[gpui::test]
    async fn a_launcher_run_is_recorded_as_the_last_task(cx: &mut TestAppContext) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        refresh(&harness, "Tool.slnx", cx);
        select(&harness, "App/Tool.csproj", Some("quiet"), cx);

        run(&harness, cx);

        let last = harness.project.read_with(cx, |project, cx| {
            project
                .task_store()
                .read(cx)
                .task_inventory()
                .and_then(|inventory| inventory.read(cx).last_scheduled_task(None))
        });
        let (kind, resolved) = last.expect("the run was recorded");
        assert_eq!(resolved.resolved.full_label, "Run Tool › quiet");
        assert!(matches!(kind, TaskSourceKind::AbsPath { .. }));
        assert_eq!(
            harness.spawned.borrow()[0].full_label,
            resolved.resolved.full_label,
            "the recorded task is the one that ran"
        );
    }

    #[test]
    fn the_debug_watcher_follows_the_new_live_session_whatever_the_order() {
        let before: HashSet<u32> = [1, 2].into_iter().collect();

        // Synthetic: session 1 ended but its tab is open, 2 is live, 3 is the new one.
        for sessions in [
            vec![(1, true), (2, false), (3, false)],
            vec![(3, false), (2, false), (1, true)],
        ] {
            assert_eq!(session_to_follow(None, sessions, &before), Some(3));
        }
    }

    #[test]
    fn the_debug_watcher_skips_an_ended_session_even_when_it_is_not_in_the_snapshot() {
        let before = HashSet::new();

        assert_eq!(
            session_to_follow(None, vec![(1, true), (2, false)], &before),
            Some(2)
        );
        assert_eq!(session_to_follow(None, vec![(1, true)], &before), None);
        assert_eq!(session_to_follow(None, Vec::new(), &before), None);
    }

    #[test]
    fn the_debug_watcher_keeps_its_session_once_it_has_one() {
        let before: HashSet<u32> = [1].into_iter().collect();

        assert_eq!(
            session_to_follow(Some(3), vec![(3, true), (4, false)], &before),
            Some(3),
            "an ended session is still the one followed, so that the watcher stops"
        );
        assert_eq!(
            session_to_follow(Some(3), vec![(4, false)], &before),
            None,
            "a vanished session is not replaced by another one"
        );
    }

    #[gpui::test]
    async fn the_snapshot_lists_every_real_session_and_the_watcher_follows_the_new_one(
        cx: &mut TestAppContext,
    ) {
        let (harness, cx) = setup(cx, tool_tree("App", Some(WEB_SETTINGS), TOOL_CSPROJ)).await;
        let dap_store = harness
            .project
            .read_with(cx, |project, _| project.dap_store());
        let new_session = |label: &'static str, cx: &mut VisualTestContext| {
            dap_store.update(cx, |dap_store, cx| {
                dap_store.new_session(
                    Some(label.into()),
                    dap::adapters::DebugAdapterName("netcoredbg".into()),
                    task::SharedTaskContext::default(),
                    None,
                    project::debugger::session::SessionQuirks {
                        compact: false,
                        prefer_thread_name: false,
                        keep_session_on_last_child_exit: false,
                    },
                    cx,
                )
            })
        };
        let old = new_session("old", cx);
        let old_id = old.read_with(cx, |session, _| session.session_id().0);
        let weak_workspace = harness.workspace.downgrade();
        let before = cx.update(|_, cx| session_ids(&weak_workspace, cx));
        assert_eq!(before, [old_id].into_iter().collect::<HashSet<u32>>());

        let new = new_session("new", cx);
        let new_id = new.read_with(cx, |session, _| session.session_id().0);

        let followed = dap_store.read_with(cx, |dap_store, cx| {
            session_to_follow(
                None,
                dap_store.sessions().map(|session| {
                    let session = session.read(cx);
                    (session.session_id().0, session.is_terminated())
                }),
                &before,
            )
        });
        assert_eq!(followed, Some(new_id));
    }
}
