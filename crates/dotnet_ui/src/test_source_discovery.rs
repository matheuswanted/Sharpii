use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use dotnet::{
    AttributeUse, ProjectTests, SourceFile, SourcePosition, SourceSymbol, SourceTest,
    TEST_ATTRIBUTES, assign_to_projects, attribute_spelling, merge_tests_after_edits,
    nearest_project, scan_attribute_uses, source_tests, source_tests_per_project,
    without_attribute_suffix,
};
use fs::Fs;
use futures::{FutureExt as _, StreamExt as _, channel::oneshot, select_biased};
use gpui::{AppContext as _, AsyncApp, Context, Entity, SharedString, Task, WeakEntity};
use language::Buffer;
use lsp::{LanguageServer, LanguageServerId};
use project::{Project, WorktreeId, lsp_store::OpenLspBufferHandle};
use worktree::{PathChange, UpdatedEntriesSet};

use super::{Discovery, TestPanel, TestRowKey, candidate_files};
use crate::{restore::ROSLYN_SERVER_NAME, test_lens::source_symbol_kind};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const SYMBOL_TIMEOUT: Duration = Duration::from_secs(60);
const SERVER_WAIT: Duration = Duration::from_secs(60);
/// Usages of one attribute name that are tried as the place to ask for the attribute's type: one
/// can sit in inactive `#if` code, where the server answers nothing.
const PROBE_CANDIDATES: usize = 3;
/// Guard for the walk over attribute types derived from one another.
const MAX_ATTRIBUTE_TYPES: usize = 32;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(700);
const STALE_SYMBOLS_DELAY: Duration = Duration::from_secs(1);
/// Reads of one changed file that may fail (server error) before the tree keeps what it had.
const MAX_REFRESH_ATTEMPTS: u8 = 3;

/// First uses of one attribute name in one test project, found by the text scan.
pub(super) struct Probe {
    project: String,
    candidates: Vec<(PathBuf, SourcePosition)>,
}

#[derive(Default)]
pub(super) struct SweepOutcome {
    pub(super) tests: Vec<SourceTest>,
    pub(super) spellings: BTreeSet<String>,
    /// The csproj paths whose probes never resolved: the language server cannot read them yet.
    pub(super) unresolved: Vec<String>,
    /// How many projects had a probe that resolved.
    pub(super) resolved_projects: usize,
}

/// `WaitingForLanguage`: `.cs` files exist but no language covers them yet; quiet (no text, no
/// timer, holds nothing back). `WaitingForServer`: the hidden buffer is registered and the panel
/// waits for the server to start (shows a status text, holds nothing back). `Discovering`: the
/// sweep is running; the only state a run waits for.
#[derive(Default, Clone, PartialEq)]
pub(super) enum SourceState {
    #[default]
    Idle,
    WaitingForLanguage,
    WaitingForServer,
    Discovering,
    Done,
    Unavailable(SourceUnavailable),
}

#[derive(Clone, PartialEq)]
pub(super) enum SourceUnavailable {
    NoServer,
    Failed(SharedString),
    NothingResolved,
}

#[derive(Default)]
pub(super) struct SourceDiscovery {
    pub(super) state: SourceState,
    /// Bumped by every start and every reset: what an older sweep reports is dropped.
    pub(super) generation: u64,
    pub(super) task: Option<Task<()>>,
    /// The server the last sweep used.
    pub(super) server: Option<LanguageServerId>,
    /// Set while the task waits for the server to start.
    pub(super) server_ready: Option<oneshot::Sender<()>>,
    /// The hidden buffer that starts the server, dropped when the sweep ends.
    pub(super) bootstrap: Option<(Entity<Buffer>, OpenLspBufferHandle)>,
    /// Attribute names the per-file refresh scans for, beside `TEST_ATTRIBUTES`.
    pub(super) spellings: Vec<String>,
    /// Paths saved while the sweep ran or after it: the refresh re-reads them.
    pub(super) changed: BTreeSet<PathBuf>,
    pub(super) refresh: Option<Task<()>>,
    /// The path the refresh task took out of `changed` and has not finished: it goes back when the
    /// task is replaced, so a save of another file never drops it.
    in_flight: Option<PathBuf>,
    /// Failed reads per path, so a server error is retried a few times and then given up.
    failures: HashMap<PathBuf, u8>,
}

/// What the refresh task does with the next changed path.
enum NextRead {
    File {
        path: PathBuf,
        server: Arc<LanguageServer>,
        names: Vec<String>,
    },
    FirstTests {
        path: PathBuf,
    },
}

/// Adds the `previous` tests that `current` no longer has to `removed`.
fn remember_removed(
    removed: &mut Vec<SourceTest>,
    previous: Vec<SourceTest>,
    current: &[SourceTest],
) {
    let mut known: HashSet<String> = current
        .iter()
        .map(|test| test.fully_qualified_name.clone())
        .chain(removed.iter().map(|test| test.fully_qualified_name.clone()))
        .collect();
    for test in previous {
        if known.insert(test.fully_qualified_name.clone()) {
            removed.push(test);
        }
    }
}

fn roslyn_server_for_worktree(
    project: &Project,
    worktree: WorktreeId,
    cx: &gpui::App,
) -> Option<(LanguageServerId, Arc<LanguageServer>)> {
    let store = project.lsp_store().read(cx);
    store
        .language_server_statuses()
        .filter(|(_, status)| {
            status.name.0.as_ref() == ROSLYN_SERVER_NAME && status.worktree == Some(worktree)
        })
        .find_map(|(id, _)| Some((id, store.language_server_for_id(id)?)))
}

/// Runs `update` on the panel when `generation` is still the current sweep. `None` when the panel
/// is gone or a newer sweep replaced this one.
fn update_current<R>(
    this: &WeakEntity<TestPanel>,
    generation: u64,
    cx: &mut AsyncApp,
    update: impl FnOnce(&mut TestPanel, &mut Context<TestPanel>) -> R,
) -> Option<R> {
    this.update(cx, |this, cx| {
        if this.source.generation == generation {
            Some(update(this, cx))
        } else {
            None
        }
    })
    .ok()
    .flatten()
}

impl TestPanel {
    /// Reads the tests from the C# language server: a sweep over the test attributes. Does nothing
    /// until the panel has been opened and a solution with test projects exists. A sweep that is
    /// going is replaced.
    pub(super) fn start_source_discovery(&mut self, cx: &mut Context<Self>) {
        if !self.discovery_started {
            return;
        }
        let Some(solution) = self
            .solution
            .as_ref()
            .filter(|solution| !solution.projects.is_empty())
        else {
            return;
        };
        let worktree_id = solution.worktree_id;
        let Some(snapshot) = self
            .project
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .map(|worktree| worktree.read(cx).snapshot())
        else {
            return;
        };
        let root = snapshot.abs_path().to_path_buf();
        let projects: Vec<(String, Vec<String>)> = solution
            .projects
            .iter()
            .map(|entry| {
                let directory = entry
                    .path
                    .rsplit_once('/')
                    .map_or(String::new(), |(directory, _)| format!("{directory}/"));
                (
                    entry.path.clone(),
                    candidate_files(&snapshot, &directory, ""),
                )
            })
            .collect();

        self.source.generation += 1;
        let generation = self.source.generation;
        self.source.task = None;
        self.source.refresh = None;
        self.source.bootstrap = None;
        self.source.server_ready = None;
        self.source.changed.clear();
        self.source.in_flight = None;
        self.source.failures.clear();
        let fs = self.fs.clone();
        self.source.task = Some(cx.spawn(async move |this, cx| {
            drive(this, generation, worktree_id, root, fs, projects, cx).await;
        }));
    }

    /// The solution changed: everything source discovery knew is dropped, the task with it. The
    /// generation keeps counting, so nothing of the old solution can ever match a new sweep.
    pub(super) fn reset_source_discovery(&mut self) {
        self.source = SourceDiscovery {
            generation: self.source.generation + 1,
            ..SourceDiscovery::default()
        };
    }

    /// The one place `source.state` changes. A run that waited for the sweep is started again the
    /// moment the sweep stops being `Discovering`, whichever way it ends.
    pub(super) fn set_source_state(&mut self, state: SourceState, cx: &mut Context<Self>) {
        let was_discovering = self.source.state == SourceState::Discovering;
        if matches!(
            state,
            SourceState::Done | SourceState::Unavailable(_) | SourceState::Idle
        ) {
            self.source.bootstrap = None;
            self.source.server_ready = None;
        }
        let leaves_discovering = was_discovering && state != SourceState::Discovering;
        self.source.state = state;
        self.changed(cx);
        if leaves_discovering {
            cx.spawn(async move |this, cx| Self::start_queued_in_window(&this, cx))
                .detach();
        }
    }

    /// The listing found nothing to read and the sweep is running: it may still give the project
    /// rows to run.
    pub(super) fn waits_for_sweep(&self, entry: &super::ProjectEntry) -> bool {
        self.source.state == SourceState::Discovering
            && matches!(entry.discovery, Discovery::NeedsBuild)
    }

    pub(super) fn is_loading(&self, entry: &super::ProjectEntry) -> bool {
        matches!(entry.discovery, Discovery::Loading) || self.waits_for_sweep(entry)
    }

    /// Source, listing or both made the rows of this entry: merge them and keep what the rows
    /// already know (states, results, history).
    pub(super) fn rebuild_entry(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.project_mut(path) else {
            return;
        };
        let source = entry.source.as_deref().unwrap_or_default();
        let has_listing = entry.listing.is_some();
        let merged = merge_tests_after_edits(source, entry.listing.as_deref(), &entry.removed);
        if merged.is_empty() && !has_listing {
            // A project that was ready from source alone and has nothing now needs a build again.
            if matches!(entry.discovery, Discovery::Ready(_)) {
                entry.discovery = Discovery::NeedsBuild;
            }
            self.changed(cx);
            return;
        }
        let previous = std::mem::replace(&mut entry.discovery, Discovery::Loading);
        let first_time = !matches!(previous, Discovery::Ready(_));
        let held = std::mem::take(&mut entry.held_results);
        entry.discovery = Discovery::Ready(Box::new(match previous {
            Discovery::Ready(previous) => previous.replaced_by_merged(merged, has_listing),
            _ => {
                let mut tests = ProjectTests::from_merged(merged, has_listing);
                tests.apply_results(&held);
                tests
            }
        }));
        if first_time {
            self.expanded.insert(TestRowKey::Project(path.to_string()));
        }
        self.refresh_marks(cx);
        self.schedule_result_refresh(cx);
        self.changed(cx);
    }

    /// The sweep's answer: the source tests of every project. Runs in the same update as the state
    /// change that follows, before the queue is woken, so a run that waited finds the rows.
    fn apply_source_results(&mut self, outcome: SweepOutcome, cx: &mut Context<Self>) {
        let Some(solution) = self.solution.as_ref() else {
            return;
        };
        let root = solution.abs_path.to_string_lossy().into_owned();
        let project_paths: Vec<String> = solution
            .projects
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let project_refs: Vec<&str> = project_paths.iter().map(String::as_str).collect();
        let mut assigned = assign_to_projects(&outcome.tests, &root, &project_refs);
        let nothing_resolved = !outcome.unresolved.is_empty() && outcome.resolved_projects == 0;
        for path in &project_paths {
            let tests = if outcome.unresolved.contains(path) {
                None
            } else {
                Some(assigned.remove(path).unwrap_or_default())
            };
            if let Some(entry) = self.project_mut(path) {
                let previous = std::mem::replace(&mut entry.source, tests);
                if let (Some(previous), Some(current)) = (previous, entry.source.as_deref()) {
                    remember_removed(&mut entry.removed, previous, current);
                }
            }
            self.rebuild_entry(path, cx);
        }
        self.source.spellings = outcome.spellings.into_iter().collect();
        self.set_source_state(
            if nothing_resolved {
                SourceState::Unavailable(SourceUnavailable::NothingResolved)
            } else {
                SourceState::Done
            },
            cx,
        );
        if !self.source.changed.is_empty() {
            self.schedule_refresh(false, cx);
        }
    }

    /// A worktree event: the `.cs` files of test projects that changed are re-read, after the sweep
    /// when it is still running.
    pub(super) fn on_worktree_entries_updated(
        &mut self,
        worktree_id: WorktreeId,
        updates: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            self.source.state,
            SourceState::Discovering | SourceState::Done
        ) {
            return;
        }
        let Some(solution) = self
            .solution
            .as_ref()
            .filter(|solution| solution.worktree_id == worktree_id)
        else {
            return;
        };
        let project_paths: Vec<&str> = solution
            .projects
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        let mut any = false;
        for (path, _, change) in updates.iter() {
            let relative = path.as_unix_str();
            if *change == PathChange::Loaded
                || !relative.ends_with(".cs")
                || relative.starts_with("bin/")
                || relative.starts_with("obj/")
                || relative.contains("/bin/")
                || relative.contains("/obj/")
                || nearest_project(relative, &project_paths).is_none()
            {
                continue;
            }
            self.source.changed.insert(solution.abs_path.join(relative));
            any = true;
        }
        if any && self.source.state == SourceState::Done {
            self.schedule_refresh(true, cx);
        }
    }

    pub(super) fn on_language_server_added(
        &mut self,
        name: &str,
        worktree: Option<WorktreeId>,
        cx: &mut Context<Self>,
    ) {
        let solution_worktree = self.solution.as_ref().map(|solution| solution.worktree_id);
        if name != ROSLYN_SERVER_NAME || worktree != solution_worktree {
            return;
        }
        if let Some(ready) = self.source.server_ready.take() {
            ready.send(()).ok();
        } else if self.discovery_started && self.has_test_projects() {
            self.start_source_discovery(cx);
        }
    }

    pub(super) fn on_language_server_removed(
        &mut self,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        if self.source.server != Some(id) {
            return;
        }
        self.source.generation += 1;
        self.source.task = None;
        self.source.refresh = None;
        self.source.server = None;
        self.source.changed.clear();
        self.source.in_flight = None;
        self.source.failures.clear();
        self.set_source_state(SourceState::Idle, cx);
    }

    /// Re-reads the changed files, one after the other, once the debounce has passed.
    fn schedule_refresh(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if let Some(path) = self.source.in_flight.take() {
            self.source.changed.insert(path);
        }
        let generation = self.source.generation;
        let fs = self.fs.clone();
        self.source.refresh = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(REFRESH_DEBOUNCE).await;
            }
            loop {
                let Some(Some(next)) =
                    update_current(&this, generation, cx, |this, cx| this.next_changed_path(cx))
                else {
                    break;
                };
                match next {
                    NextRead::File {
                        path,
                        server,
                        names,
                    } => {
                        let tests = refresh_path(&server, &path, names, fs.clone(), cx).await;
                        let retry = tests.is_none();
                        let Some(()) = update_current(&this, generation, cx, |this, cx| {
                            this.finish_refresh(&path, tests, cx)
                        }) else {
                            break;
                        };
                        if retry {
                            cx.background_executor().timer(STALE_SYMBOLS_DELAY).await;
                        }
                    }
                    NextRead::FirstTests { path } => {
                        let holds_tests = holds_test_attribute(fs.as_ref(), &path).await;
                        let started = update_current(&this, generation, cx, |this, cx| {
                            this.source.in_flight = None;
                            if holds_tests {
                                this.start_source_discovery(cx);
                            }
                        });
                        if started.is_none() || holds_tests {
                            break;
                        }
                    }
                }
            }
        }));
    }

    /// The next changed path and what reads it. The state must be `Done`. With no server (the
    /// first sweep found no test attribute in any project, so it never looked for one) a saved
    /// file only matters if it now holds a test attribute: then a full sweep starts the server.
    fn next_changed_path(&mut self, cx: &mut Context<Self>) -> Option<NextRead> {
        if self.source.state != SourceState::Done {
            return None;
        }
        let server = match self.source.server {
            Some(id) => Some(
                self.project
                    .read(cx)
                    .lsp_store()
                    .read(cx)
                    .language_server_for_id(id)?,
            ),
            None => None,
        };
        let path = self.source.changed.pop_first()?;
        self.source.in_flight = Some(path.clone());
        let Some(server) = server else {
            return Some(NextRead::FirstTests { path });
        };
        let names = TEST_ATTRIBUTES
            .iter()
            .map(|name| name.to_string())
            .chain(self.source.spellings.iter().cloned())
            .collect();
        Some(NextRead::File {
            path,
            server,
            names,
        })
    }

    /// A read of a changed file ended. A failed one puts the path back, a few times.
    fn finish_refresh(
        &mut self,
        path: &Path,
        tests: Option<Vec<SourceTest>>,
        cx: &mut Context<Self>,
    ) {
        self.source.in_flight = None;
        let Some(tests) = tests else {
            let attempts = self.source.failures.entry(path.to_path_buf()).or_default();
            *attempts += 1;
            if *attempts < MAX_REFRESH_ATTEMPTS {
                self.source.changed.insert(path.to_path_buf());
            } else {
                log::warn!(
                    "dotnet test explorer: gave up reading {}; its tests may be out of date until it is saved again",
                    path.display()
                );
                self.source.failures.remove(path);
            }
            return;
        };
        self.source.failures.remove(path);
        self.replace_file_tests(path, tests, cx);
    }

    /// The tests of one file replace what the entry had for it.
    fn replace_file_tests(&mut self, path: &Path, tests: Vec<SourceTest>, cx: &mut Context<Self>) {
        let Some(solution) = self.solution.as_ref() else {
            return;
        };
        let Some(relative) = path
            .strip_prefix(&solution.abs_path)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        else {
            return;
        };
        let project_paths: Vec<&str> = solution
            .projects
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        let Some(project) = nearest_project(&relative, &project_paths).map(str::to_string) else {
            return;
        };
        let file = path.to_string_lossy().into_owned();
        let Some(entry) = self.project_mut(&project) else {
            return;
        };
        let Some(source) = entry.source.as_mut() else {
            return;
        };
        let (previous, mut kept): (Vec<SourceTest>, Vec<SourceTest>) = std::mem::take(source)
            .into_iter()
            .partition(|test| test.location.path == file);
        kept.extend(tests);
        kept.sort_by(|left, right| {
            (
                &left.location.path,
                left.location.line,
                left.location.character,
            )
                .cmp(&(
                    &right.location.path,
                    right.location.line,
                    right.location.character,
                ))
        });
        remember_removed(&mut entry.removed, previous, &kept);
        *source = kept;
        self.rebuild_entry(&project, cx);
    }
}

/// The whole of one sweep, as one task. Every step that touches the panel goes through
/// `update_current`, so a sweep that was replaced stops at its next step.
async fn drive(
    this: WeakEntity<TestPanel>,
    generation: u64,
    worktree_id: WorktreeId,
    root: PathBuf,
    fs: Arc<dyn Fs>,
    projects: Vec<(String, Vec<String>)>,
    cx: &mut AsyncApp,
) {
    let probes = cx
        .background_spawn(find_probes(fs.clone(), root.clone(), projects))
        .await;
    let Some(first_probe) = probes
        .iter()
        .find_map(|probe| probe.candidates.first().map(|(path, _)| path.clone()))
    else {
        update_current(&this, generation, cx, |this, cx| {
            this.apply_source_results(SweepOutcome::default(), cx)
        });
        return;
    };
    let Some((id, mut server)) =
        acquire_server(&this, generation, worktree_id, &first_probe, cx).await
    else {
        return;
    };
    if update_current(&this, generation, cx, |this, cx| {
        this.source.server = Some(id);
        this.set_source_state(SourceState::Discovering, cx);
    })
    .is_none()
    {
        return;
    }

    let mut attempt = 0;
    let outcome = loop {
        match sweep(&server, &probes, &root, fs.as_ref()).await {
            Ok(outcome) => break outcome,
            Err(error) => {
                log::warn!("dotnet test explorer: source discovery failed: {error:#}");
                let Some(delay) = RETRY_DELAYS.get(attempt) else {
                    let message: SharedString = error
                        .to_string()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string()
                        .into();
                    update_current(&this, generation, cx, |this, cx| {
                        this.set_source_state(
                            SourceState::Unavailable(SourceUnavailable::Failed(message)),
                            cx,
                        )
                    });
                    return;
                };
                attempt += 1;
                cx.background_executor().timer(*delay).await;
                let again = update_current(&this, generation, cx, |this, cx| {
                    roslyn_server_for_worktree(this.project.read(cx), worktree_id, cx)
                });
                match again.flatten() {
                    Some((same_id, same_server)) if same_id == id => server = same_server,
                    _ => return,
                }
            }
        }
    };
    update_current(&this, generation, cx, |this, cx| {
        this.apply_source_results(outcome, cx)
    });
}

/// The running server, or the one the hidden buffer starts. `None` when this sweep was replaced
/// or ended in `Unavailable`.
async fn acquire_server(
    this: &WeakEntity<TestPanel>,
    generation: u64,
    worktree_id: WorktreeId,
    first_probe: &Path,
    cx: &mut AsyncApp,
) -> Option<(LanguageServerId, Arc<LanguageServer>)> {
    let running = update_current(this, generation, cx, |this, cx| {
        roslyn_server_for_worktree(this.project.read(cx), worktree_id, cx)
    })?;
    if running.is_some() {
        return running;
    }

    // A panel restored as active runs before the C# extension has registered its language.
    let mut changes = this
        .update(cx, |this, cx| this.project.read(cx).languages().subscribe())
        .ok()?;
    loop {
        let covered = update_current(this, generation, cx, |this, cx| {
            let covered = this
                .project
                .read(cx)
                .languages()
                .language_for_file_path(first_probe)
                .is_some();
            if !covered {
                this.set_source_state(SourceState::WaitingForLanguage, cx);
            }
            covered
        })?;
        if covered {
            break;
        }
        changes.next().await?;
    }

    let (ready_sender, ready_receiver) = oneshot::channel();
    let opening = update_current(this, generation, cx, |this, cx| {
        this.set_source_state(SourceState::WaitingForServer, cx);
        this.source.server_ready = Some(ready_sender);
        let project = this.project.clone();
        let project_path = project.read(cx).find_project_path(first_probe, cx)?;
        Some(project.update(cx, |project, cx| project.open_buffer(project_path, cx)))
    })?;
    let Some(opening) = opening else {
        settle(this, generation, SourceUnavailable::NoServer, cx);
        return None;
    };
    let buffer = match opening.await {
        Ok(buffer) => buffer,
        Err(error) => {
            log::warn!(
                "dotnet test explorer: could not open a file for the language server: {error:#}"
            );
            settle(this, generation, SourceUnavailable::NoServer, cx);
            return None;
        }
    };
    let started = update_current(this, generation, cx, |this, cx| {
        let project = this.project.clone();
        let handle = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        this.source.bootstrap = Some((buffer, handle));
        roslyn_server_for_worktree(this.project.read(cx), worktree_id, cx)
    })?;
    if started.is_some() {
        return started;
    }

    let timeout = cx.background_executor().timer(SERVER_WAIT);
    select_biased! {
        ready = ready_receiver.fuse() => {
            if ready.is_err() {
                return None;
            }
        }
        _ = timeout.fuse() => {
            log::warn!("dotnet test explorer: no roslyn server after {} s", SERVER_WAIT.as_secs());
            settle(this, generation, SourceUnavailable::NoServer, cx);
            return None;
        }
    }
    let server = update_current(this, generation, cx, |this, cx| {
        roslyn_server_for_worktree(this.project.read(cx), worktree_id, cx)
    })?;
    if server.is_none() {
        settle(this, generation, SourceUnavailable::NoServer, cx);
    }
    server
}

fn settle(
    this: &WeakEntity<TestPanel>,
    generation: u64,
    reason: SourceUnavailable,
    cx: &mut AsyncApp,
) {
    update_current(this, generation, cx, |this, cx| {
        this.set_source_state(SourceState::Unavailable(reason), cx)
    });
}

/// For every test project the first usages of each test attribute, found by scanning the text of
/// its `.cs` files.
pub(super) async fn find_probes(
    fs: Arc<dyn Fs>,
    root: PathBuf,
    projects: Vec<(String, Vec<String>)>,
) -> Vec<Probe> {
    let mut probes = Vec::new();
    for (project, files) in projects {
        let mut candidates: Vec<Vec<(PathBuf, SourcePosition)>> =
            vec![Vec::new(); TEST_ATTRIBUTES.len()];
        for file in files {
            let path = root.join(&file);
            let Ok(text) = load_text(fs.as_ref(), &path).await else {
                continue;
            };
            let uses = scan_attribute_uses(&path.to_string_lossy(), &text, TEST_ATTRIBUTES);
            for (name, found) in TEST_ATTRIBUTES.iter().zip(candidates.iter_mut()) {
                if found.len() >= PROBE_CANDIDATES {
                    continue;
                }
                let first = uses.iter().find(|attribute| {
                    attribute_spelling(&text, attribute)
                        .is_some_and(|spelling| without_attribute_suffix(&spelling) == *name)
                });
                if let Some(attribute) = first {
                    found.push((path.clone(), attribute.start));
                }
            }
        }
        probes.extend(
            candidates
                .into_iter()
                .filter(|found| !found.is_empty())
                .map(|candidates| Probe {
                    project: project.clone(),
                    candidates,
                }),
        );
    }
    probes
}

type Anchor = (String, u32, u32);

/// The text of a source file. A file that is not UTF-8 (Windows-1252 with an accented comment) is
/// read with replacement characters: only the ASCII attribute names are looked at, and each bad
/// byte stays one column like the server counts it.
async fn load_text(fs: &dyn Fs, path: &Path) -> Result<String> {
    let bytes = fs.load_bytes(path).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn position_params(uri: lsp::Uri, position: lsp::Position) -> lsp::TextDocumentPositionParams {
    lsp::TextDocumentPositionParams {
        text_document: lsp::TextDocumentIdentifier { uri },
        position,
    }
}

fn locations_of(response: Option<lsp::GotoDefinitionResponse>) -> Vec<(lsp::Uri, lsp::Position)> {
    match response {
        None => Vec::new(),
        Some(lsp::GotoDefinitionResponse::Scalar(location)) => {
            vec![(location.uri, location.range.start)]
        }
        Some(lsp::GotoDefinitionResponse::Array(locations)) => locations
            .into_iter()
            .map(|location| (location.uri, location.range.start))
            .collect(),
        Some(lsp::GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| (link.target_uri, link.target_selection_range.start))
            .collect(),
    }
}

async fn definition(
    server: &LanguageServer,
    path: &Path,
    position: SourcePosition,
) -> Result<Vec<(lsp::Uri, lsp::Position)>> {
    let uri = lsp::Uri::from_file_path(path)
        .map_err(|()| anyhow::anyhow!("{} is not a file path", path.display()))?;
    let response = server
        .request::<lsp::request::GotoDefinition>(
            lsp::GotoDefinitionParams {
                text_document_position_params: position_params(
                    uri,
                    lsp::Position::new(position.line, position.character),
                ),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(locations_of(response))
}

async fn implementations(
    server: &LanguageServer,
    anchor: &(lsp::Uri, lsp::Position),
) -> Result<Vec<(lsp::Uri, lsp::Position)>> {
    let response = server
        .request::<lsp::request::GotoImplementation>(
            lsp::GotoImplementationParams {
                text_document_position_params: position_params(anchor.0.clone(), anchor.1),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(locations_of(response))
}

async fn references(
    server: &LanguageServer,
    anchor: &(lsp::Uri, lsp::Position),
) -> Result<Vec<lsp::Location>> {
    let response = server
        .request::<lsp::request::References>(
            lsp::ReferenceParams {
                text_document_position: position_params(anchor.0.clone(), anchor.1),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: lsp::ReferenceContext {
                    include_declaration: false,
                },
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(response.unwrap_or_default())
}

async fn document_symbols(server: &LanguageServer, path: &Path) -> Result<Vec<SourceSymbol>> {
    let uri = lsp::Uri::from_file_path(path)
        .map_err(|()| anyhow::anyhow!("{} is not a file path", path.display()))?;
    let response = server
        .request::<lsp::request::DocumentSymbolRequest>(
            lsp::DocumentSymbolParams {
                text_document: lsp::TextDocumentIdentifier { uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            SYMBOL_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(match response {
        Some(lsp::DocumentSymbolResponse::Nested(symbols)) => {
            symbols.iter().map(source_symbol_from_lsp).collect()
        }
        Some(lsp::DocumentSymbolResponse::Flat(_)) | None => Vec::new(),
    })
}

fn source_position(position: lsp::Position) -> SourcePosition {
    SourcePosition {
        line: position.line,
        character: position.character,
    }
}

pub(super) fn source_symbol_from_lsp(symbol: &lsp::DocumentSymbol) -> SourceSymbol {
    SourceSymbol {
        name: symbol.name.clone(),
        kind: source_symbol_kind(language::lsp_to_symbol_kind(symbol.kind)),
        start: source_position(symbol.range.start),
        end: source_position(symbol.range.end),
        selection_start: source_position(symbol.selection_range.start),
        children: symbol
            .children
            .iter()
            .flatten()
            .map(source_symbol_from_lsp)
            .collect(),
    }
}

/// A reference that is a file of the solution outside `bin` and `obj`.
fn attribute_use_of(location: &lsp::Location, root: &Path) -> Option<AttributeUse> {
    let path = location.uri.to_file_path().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    if relative
        .components()
        .any(|component| matches!(component.as_os_str().to_str(), Some("bin" | "obj")))
    {
        return None;
    }
    Some(AttributeUse {
        path: path.to_string_lossy().into_owned(),
        start: source_position(location.range.start),
        end: source_position(location.range.end),
    })
}

/// The sweep: for every probe the type of the attribute (`definition` on a usage), the usages of
/// that type (`references`) and of the types derived from it (`implementation`), then the symbols
/// of every file with a usage. ONE request is in flight at any time, so the server is never flooded.
pub(super) async fn sweep(
    server: &LanguageServer,
    probes: &[Probe],
    root: &Path,
    fs: &dyn Fs,
) -> Result<SweepOutcome> {
    let mut walked: HashSet<Anchor> = HashSet::new();
    let mut hits: BTreeSet<AttributeUse> = BTreeSet::new();
    let mut resolved: HashSet<&str> = HashSet::new();
    let mut with_probes: Vec<&str> = Vec::new();
    for probe in probes {
        if !with_probes.contains(&probe.project.as_str()) {
            with_probes.push(probe.project.as_str());
        }
        let mut anchor = None;
        for (path, position) in &probe.candidates {
            if let Some(found) = definition(server, path, *position)
                .await?
                .into_iter()
                .next()
            {
                anchor = Some(found);
                break;
            }
        }
        let Some(anchor) = anchor else {
            continue;
        };
        resolved.insert(probe.project.as_str());
        let mut queue = vec![anchor];
        let mut types = 0;
        while let Some(current) = queue.pop() {
            if types >= MAX_ATTRIBUTE_TYPES {
                log::warn!(
                    "dotnet test explorer: more than {MAX_ATTRIBUTE_TYPES} test attribute types in {}; the tests that only use the rest are not found from source",
                    probe.project
                );
                break;
            }
            let key: Anchor = (
                current.0.as_str().to_string(),
                current.1.line,
                current.1.character,
            );
            if !walked.insert(key) {
                continue;
            }
            types += 1;
            for location in references(server, &current).await? {
                hits.extend(attribute_use_of(&location, root));
            }
            for derived in implementations(server, &current).await? {
                let derived_key: Anchor = (
                    derived.0.as_str().to_string(),
                    derived.1.line,
                    derived.1.character,
                );
                if !walked.contains(&derived_key) {
                    queue.push(derived);
                }
            }
        }
    }

    let uses: Vec<AttributeUse> = hits.into_iter().collect();
    let mut paths: Vec<&str> = uses
        .iter()
        .map(|attribute| attribute.path.as_str())
        .collect();
    paths.dedup();
    let mut files: HashMap<String, SourceFile> = HashMap::new();
    for path in paths {
        let symbols = document_symbols(server, Path::new(path)).await?;
        let text = load_text(fs, Path::new(path)).await.ok();
        files.insert(path.to_string(), SourceFile { symbols, text });
    }
    let found = source_tests_per_project(&uses, &files, &root.to_string_lossy(), &with_probes);
    Ok(SweepOutcome {
        tests: found.tests,
        spellings: found.spellings,
        resolved_projects: resolved.len(),
        unresolved: with_probes
            .into_iter()
            .filter(|project| !resolved.contains(project))
            .map(str::to_string)
            .collect(),
    })
}

/// One file again: its symbols and a text scan of it, never `references` (a file that is new is
/// not in the server's project until it reloads). The count is the uses that are not on a method:
/// when it is not zero the symbols may be older than the text.
async fn refresh_file(
    server: &LanguageServer,
    path: &Path,
    names: &[String],
    fs: &dyn Fs,
) -> Result<(Vec<SourceTest>, usize)> {
    let text = load_text(fs, path)
        .await
        .with_context(|| format!("could not read {}", path.display()))?;
    let symbols = document_symbols(server, path).await?;
    let path_text = path.to_string_lossy().into_owned();
    let uses = scan_attribute_uses(&path_text, &text, names);
    let files = HashMap::from([(
        path_text,
        SourceFile {
            symbols,
            text: Some(text),
        },
    )]);
    let found = source_tests(&uses, &files);
    Ok((found.tests, found.unmatched_uses))
}

/// The tests of a changed file. `None` when the server could not answer (the tree keeps what it
/// had); a file that is gone has none.
async fn refresh_path(
    server: &LanguageServer,
    path: &Path,
    names: Vec<String>,
    fs: Arc<dyn Fs>,
    cx: &mut AsyncApp,
) -> Option<Vec<SourceTest>> {
    if matches!(fs.metadata(path).await, Ok(None)) {
        return Some(Vec::new());
    }
    let first = refresh_file(server, path, &names, fs.as_ref()).await;
    match first {
        Ok((tests, 0)) => Some(tests),
        Ok((_, _)) => {
            cx.background_executor().timer(STALE_SYMBOLS_DELAY).await;
            match refresh_file(server, path, &names, fs.as_ref()).await {
                Ok((tests, _)) => Some(tests),
                Err(error) => {
                    log::warn!(
                        "dotnet test explorer: could not read {}: {error:#}",
                        path.display()
                    );
                    None
                }
            }
        }
        Err(error) => {
            log::warn!(
                "dotnet test explorer: could not read {}: {error:#}",
                path.display()
            );
            None
        }
    }
}

/// Whether the file has a test attribute, by the same text scan the probes use.
async fn holds_test_attribute(fs: &dyn Fs, path: &Path) -> bool {
    match load_text(fs, path).await {
        Ok(text) => {
            !scan_attribute_uses(&path.to_string_lossy(), &text, TEST_ATTRIBUTES).is_empty()
        }
        Err(_) => false,
    }
}

/// Text the toolbar shows while the sweep works; `None` when it has nothing to say.
pub(super) fn source_activity(state: &SourceState, listing_going: bool) -> Option<&'static str> {
    match (state, listing_going) {
        (SourceState::Discovering, true) => Some("Discovering tests…"),
        (SourceState::Discovering, false) => Some("Discovering tests from source…"),
        (SourceState::WaitingForServer, _) => Some("Starting the C# language server…"),
        (_, true) => Some("Listing tests…"),
        _ => None,
    }
}

/// What a listing says about a project that has rows from the listing only, as a reason the
/// tree did not come from source.
pub(super) fn unavailable_reason(unavailable: &SourceUnavailable) -> &'static str {
    match unavailable {
        SourceUnavailable::NoServer => " (no C# language server)",
        SourceUnavailable::Failed(_) => " (language server error)",
        SourceUnavailable::NothingResolved => {
            " (restore the packages so the language server can read the tests)"
        }
    }
}
