use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use collections::{HashMap, HashSet};
use dotnet::{
    Endpoint, FileEndpointScan, IndexedEndpoint, MAX_SOURCE_BYTES, UnresolvedKind,
    combine_route_parts, extract_endpoints_detailed, is_dotnet_directory, is_endpoint_source,
    is_project_file, nearest_project,
};
use fs::{Fs, MTime};
use fuzzy::StringMatchCandidate;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, SharedString, Subscription, Task,
    WeakEntity,
};
use project::{Project, WorktreeId};
use util::{ResultExt as _, rel_path::RelPath};
use worktree::PathChange;

use crate::{
    endpoint_lsp::{
        self, FileLspResolution, UnresolvedFileItem, WorktreeLspBatch, roslyn_server_for_worktree,
    },
    restore::ROSLYN_SERVER_NAME,
    solution_view::root_file_names,
};

const DEBOUNCE: Duration = Duration::from_millis(150);
/// Files read per background job; the index is updated after each job so a picker fills while
/// the scan runs.
const CHUNK_FILES: usize = 64;
/// The most often the snapshot is rebuilt and observers notified while a scan is running.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

const ROUTING_KEYWORDS: [&str; 15] = [
    "Route",
    "HttpGet",
    "HttpPost",
    "HttpPut",
    "HttpDelete",
    "HttpPatch",
    "HttpHead",
    "HttpOptions",
    "AcceptVerbs",
    "MapGet",
    "MapPost",
    "MapPut",
    "MapDelete",
    "MapPatch",
    "MapMethods",
];

pub(crate) type Key = (WorktreeId, String);
pub(crate) type Stamp = Option<(MTime, u64)>;

/// Global registry mapping `Project` entity ids to their shared `EndpointIndex`, so both the
/// endpoint picker and clickable HTTP client URL links share one index per project.
#[derive(Default)]
pub(crate) struct EndpointIndexRegistry {
    indices: HashMap<EntityId, WeakEntity<EndpointIndex>>,
}

impl Global for EndpointIndexRegistry {}

impl EndpointIndexRegistry {
    pub(crate) fn get(project_id: EntityId, cx: &App) -> Option<Entity<EndpointIndex>> {
        cx.try_global::<Self>()?.indices.get(&project_id)?.upgrade()
    }

    fn register(project_id: EntityId, weak_index: WeakEntity<EndpointIndex>, cx: &mut App) {
        let registry = cx.default_global::<Self>();
        registry
            .indices
            .retain(|_, existing| existing.is_upgradable());
        registry.indices.insert(project_id, weak_index);
    }

    fn unregister(project_id: EntityId, index_id: EntityId, cx: &mut App) {
        if cx.has_global::<Self>() {
            let registry = cx.global_mut::<Self>();
            if registry
                .indices
                .get(&project_id)
                .is_some_and(|weak| weak.entity_id() == index_id)
            {
                registry.indices.remove(&project_id);
            }
        }
    }
}

/// What a picker and link resolver need: immutable, shared by `Arc`, rebuilt after every change
/// of the index.
#[derive(Default)]
pub struct EndpointSnapshot {
    /// Sorted by file and line.
    pub endpoints: Vec<IndexedEndpoint>,
    /// Same length and order as `endpoints`.
    pub origins: Vec<Origin>,
    /// One per resolved endpoint: the id is the index into `endpoints`, the string is
    /// `"/" + route_template`.
    pub candidates: Vec<StringMatchCandidate>,
}

pub struct Origin {
    pub worktree_id: WorktreeId,
    /// File stem of the nearest project file, empty when there is none.
    pub project: SharedString,
    /// Absolute path of the file defining the endpoint.
    pub abs_path: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexStatus {
    NotDotnet,
    Indexing,
    Ready,
}

#[derive(Clone)]
struct FileScanData {
    abs_path: PathBuf,
    scan: FileEndpointScan,
    /// Stage 2 Roslyn LSP resolutions keyed by `endpoint_index` in `scan.endpoints`.
    lsp_overrides: HashMap<usize, Vec<Endpoint>>,
}

#[derive(Clone)]
struct ReadJob {
    key: Key,
    absolute: PathBuf,
    stamp: Stamp,
}

type ReadResult = (Key, PathBuf, Stamp, Option<FileEndpointScan>);

struct FullScanPlan {
    seen: HashMap<Key, Stamp>,
    project_files: HashMap<WorktreeId, Vec<String>>,
    jobs: Vec<ReadJob>,
    walk_elapsed: Duration,
}

struct IncrementalScanPlan {
    added_projects: HashMap<WorktreeId, Vec<String>>,
    removed_projects: HashMap<WorktreeId, Vec<String>>,
    removed_keys: Vec<Key>,
    jobs: Vec<ReadJob>,
}

/// The endpoints of the `.cs` files of a project, scanned off the UI thread and kept current by
/// incrementally scanning only changed paths, with optional targeted Stage 2 Roslyn LSP
/// resolution for unresolved sites.
pub struct EndpointIndex {
    project: Entity<Project>,
    /// Claimed or read: a file is claimed when it is queued for reading, and a finished read is
    /// applied only if the stamp still equals the claimed one.
    stamps: HashMap<Key, Stamp>,
    /// Only files with at least one endpoint or class-level `[Route]`.
    file_scans: HashMap<Key, FileScanData>,
    project_files: HashMap<WorktreeId, Vec<String>>,
    /// Files claimed by in-flight read jobs and not yet applied.
    outstanding: usize,
    /// Background walk/plan tasks currently running.
    active_walks: usize,
    has_dotnet_worktree: bool,
    /// False until the first refresh ran, so a picker opened in the debounce window says
    /// "Indexing" and not "No .NET code".
    has_refreshed: bool,
    /// True when a full worktree snapshot walk is required (startup, worktree add/remove,
    /// root `.sln`/`.slnx`/`.csproj` change, or directory removal).
    needs_full_scan: bool,
    /// Changed relative paths accumulated during the debounce window for incremental scans.
    pending_paths: HashMap<WorktreeId, HashSet<Arc<RelPath>>>,
    /// Known tracked files whose `PathChange::Removed` arrived, for O(changed) removal on refresh.
    pending_removed: Vec<(WorktreeId, Arc<RelPath>, String)>,
    /// Exact reverse dependency map: dependency file key -> set of endpoint file keys that
    /// depended on it during Stage 2 LSP resolution.
    reverse_deps: HashMap<Key, HashSet<Key>>,
    /// Endpoint files per worktree that resolved a `NonLiteralExpr` via `HoverRequest` (which does
    /// not disclose the defining file path), so edits to `.cs` files in that worktree re-validate
    /// those endpoints.
    hover_dependents: HashMap<WorktreeId, HashSet<Key>>,
    /// Files whose Stage 2 LSP overrides were invalidated by a dependency edit.
    dirty_lsp_keys: HashSet<Key>,
    /// Monotonic counter incremented whenever Stage 2 LSP work is invalidated or superseded.
    lsp_generation: u64,
    lsp_task: Option<Task<()>>,
    /// Files whose unresolved sites were already sent to the language server. Cleared per file when
    /// the file or a dependency changes, and wholesale when the server or the worktree set changes.
    lsp_attempted: HashSet<Key>,
    /// True while `file_scans` holds data the snapshot does not show yet.
    snapshot_stale: bool,
    snapshot: Arc<EndpointSnapshot>,
    refresh_task: Option<Task<()>>,
    /// Background walk time of the last full refresh, for the log line.
    walk_elapsed: Duration,
    /// Files read by scans, for tests.
    pub(crate) reads: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(crate) scans_started: usize,
    #[cfg(test)]
    pub(crate) full_walks: Arc<AtomicUsize>,
    _subscription: Subscription,
}

impl EndpointIndex {
    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let project_id = project.entity_id();
        let index_id = cx.entity_id();
        EndpointIndexRegistry::register(project_id, cx.weak_entity(), cx);
        cx.on_release(move |_, cx| {
            EndpointIndexRegistry::unregister(project_id, index_id, cx);
        })
        .detach();

        let subscription = cx.subscribe(&project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                this.needs_full_scan = true;
                this.pending_paths.clear();
                this.pending_removed.clear();
                this.schedule_refresh(cx);
            }
            project::Event::WorktreeUpdatedEntries(worktree_id, changes) => {
                this.on_worktree_updated_entries(*worktree_id, changes, cx);
            }
            project::Event::LanguageServerAdded(_, name, _) => {
                if name.0.as_ref() == ROSLYN_SERVER_NAME {
                    this.lsp_attempted.clear();
                    this.maybe_schedule_lsp_resolution(cx);
                }
            }
            project::Event::LanguageServerRemoved(_) => {
                this.lsp_attempted.clear();
                this.lsp_generation = this.lsp_generation.wrapping_add(1);
                this.lsp_task = None;
            }
            _ => {}
        });

        let mut index = Self {
            project,
            stamps: HashMap::default(),
            file_scans: HashMap::default(),
            project_files: HashMap::default(),
            outstanding: 0,
            active_walks: 0,
            has_dotnet_worktree: false,
            has_refreshed: false,
            needs_full_scan: true,
            pending_paths: HashMap::default(),
            pending_removed: Vec::new(),
            reverse_deps: HashMap::default(),
            hover_dependents: HashMap::default(),
            dirty_lsp_keys: HashSet::default(),
            lsp_generation: 0,
            lsp_task: None,
            lsp_attempted: HashSet::default(),
            snapshot_stale: false,
            snapshot: Arc::default(),
            refresh_task: None,
            walk_elapsed: Duration::ZERO,
            reads: Arc::default(),
            #[cfg(test)]
            scans_started: 0,
            #[cfg(test)]
            full_walks: Arc::default(),
            _subscription: subscription,
        };
        index.schedule_refresh(cx);
        index
    }

    pub(crate) fn get_or_create(project: Entity<Project>, cx: &mut App) -> Entity<Self> {
        if let Some(existing) = EndpointIndexRegistry::get(project.entity_id(), cx) {
            return existing;
        }
        cx.new(|cx| Self::new(project, cx))
    }

    pub fn snapshot(&self) -> Arc<EndpointSnapshot> {
        self.snapshot.clone()
    }

    pub fn status(&self) -> IndexStatus {
        if !self.has_refreshed || self.active_walks > 0 || self.outstanding > 0 {
            IndexStatus::Indexing
        } else if !self.has_dotnet_worktree {
            IndexStatus::NotDotnet
        } else {
            IndexStatus::Ready
        }
    }

    fn on_worktree_updated_entries(
        &mut self,
        worktree_id: WorktreeId,
        changes: &worktree::UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let root_dotnet_changed = changes.iter().any(|(path, _, _)| {
            let name = path.as_unix_str();
            !name.contains('/') && is_dotnet_directory(&[name])
        });
        if root_dotnet_changed {
            self.needs_full_scan = true;
            self.pending_paths.clear();
            self.pending_removed.clear();
            self.schedule_refresh(cx);
            return;
        }
        if !self.has_dotnet_worktree {
            return;
        }
        if self.needs_full_scan {
            self.schedule_refresh(cx);
            return;
        }

        let mut should_refresh = false;
        let mut any_cs_changed_in_worktree = false;

        for (rel_path, _, change) in changes.iter() {
            let rel_str = rel_path.as_unix_str();
            let key = (worktree_id, rel_str.to_string());

            if *change == PathChange::Removed {
                if self.stamps.contains_key(&key) {
                    self.pending_removed
                        .push((worktree_id, rel_path.clone(), rel_str.to_string()));
                    self.pending_paths
                        .entry(worktree_id)
                        .or_default()
                        .insert(rel_path.clone());
                    any_cs_changed_in_worktree = true;
                    should_refresh = true;
                } else if is_project_file(rel_str)
                    && self
                        .project_files
                        .get(&worktree_id)
                        .is_some_and(|files| files.iter().any(|file| file == rel_str))
                {
                    self.pending_paths
                        .entry(worktree_id)
                        .or_default()
                        .insert(rel_path.clone());
                    should_refresh = true;
                } else if self.reverse_deps.contains_key(&key) {
                    self.queue_dependents_of(&key);
                    should_refresh = true;
                } else if !is_endpoint_source(rel_str)
                    && self.has_tracked_descendant(worktree_id, rel_str)
                {
                    // A directory containing tracked `.cs` or `.csproj` files was removed.
                    self.needs_full_scan = true;
                    self.pending_paths.clear();
                    self.pending_removed.clear();
                    self.schedule_refresh(cx);
                    return;
                }
                continue;
            }

            if self.reverse_deps.contains_key(&key) {
                self.queue_dependents_of(&key);
                should_refresh = true;
            }

            if is_endpoint_source(rel_str) {
                self.pending_paths
                    .entry(worktree_id)
                    .or_default()
                    .insert(rel_path.clone());
                any_cs_changed_in_worktree = true;
                should_refresh = true;
            } else if is_project_file(rel_str) {
                self.pending_paths
                    .entry(worktree_id)
                    .or_default()
                    .insert(rel_path.clone());
                should_refresh = true;
            }
        }

        if any_cs_changed_in_worktree
            && let Some(dependents) = self.hover_dependents.get(&worktree_id)
        {
            for dependent in dependents {
                self.dirty_lsp_keys.insert(dependent.clone());
            }
            should_refresh = true;
        }

        if should_refresh {
            self.schedule_refresh(cx);
        }
    }

    fn has_tracked_descendant(&self, worktree_id: WorktreeId, dir_prefix: &str) -> bool {
        let prefix = if dir_prefix.is_empty() {
            String::new()
        } else {
            format!("{dir_prefix}/")
        };
        let in_stamps = self
            .stamps
            .keys()
            .any(|(id, path)| *id == worktree_id && path.starts_with(&prefix));
        if in_stamps {
            return true;
        }
        self.project_files
            .get(&worktree_id)
            .is_some_and(|files| files.iter().any(|path| path.starts_with(&prefix)))
    }

    fn queue_dependents_of(&mut self, dependency_key: &Key) {
        if let Some(dependents) = self.reverse_deps.get(dependency_key) {
            for dependent in dependents {
                self.dirty_lsp_keys.insert(dependent.clone());
            }
        }
    }

    /// Any number of calls inside the debounce window cause one refresh.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            this.update(cx, |this, cx| this.refresh(cx)).log_err();
        }));
    }

    fn total_endpoints(&self) -> usize {
        self.snapshot.endpoints.len()
    }

    /// Clones immutable worktree snapshots on the UI thread (O(1)) and schedules either a full
    /// background walk or an incremental per-path scan on `cx.background_executor()`.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_task = None;
        let first_refresh = !self.has_refreshed;
        let project = self.project.clone();
        let project_ref = project.read(cx);
        if !project_ref.is_local() {
            let changed = first_refresh
                || !self.stamps.is_empty()
                || !self.file_scans.is_empty()
                || !self.project_files.is_empty()
                || self.has_dotnet_worktree;
            self.has_refreshed = true;
            self.needs_full_scan = false;
            self.stamps.clear();
            self.file_scans.clear();
            self.project_files.clear();
            self.reverse_deps.clear();
            self.hover_dependents.clear();
            self.dirty_lsp_keys.clear();
            self.lsp_attempted.clear();
            self.pending_paths.clear();
            self.pending_removed.clear();
            self.has_dotnet_worktree = false;
            self.lsp_generation = self.lsp_generation.wrapping_add(1);
            self.lsp_task = None;
            if changed {
                self.rebuild_snapshot();
                cx.notify();
            }
            return;
        }

        let fs = project_ref.fs().clone();
        let snapshots: Vec<(WorktreeId, worktree::Snapshot)> = project_ref
            .visible_worktrees(cx)
            .map(|worktree| {
                let worktree = worktree.read(cx);
                (worktree.id(), worktree.snapshot())
            })
            .collect();

        let dotnet_snapshots: Vec<(WorktreeId, worktree::Snapshot)> = snapshots
            .into_iter()
            .filter(|(_, snapshot)| is_dotnet_directory(&root_file_names(snapshot)))
            .collect();
        let has_dotnet_worktree = !dotnet_snapshots.is_empty();

        if !has_dotnet_worktree {
            let changed = first_refresh
                || !self.stamps.is_empty()
                || !self.file_scans.is_empty()
                || !self.project_files.is_empty()
                || self.has_dotnet_worktree;
            self.has_refreshed = true;
            self.needs_full_scan = false;
            self.stamps.clear();
            self.file_scans.clear();
            self.project_files.clear();
            self.reverse_deps.clear();
            self.hover_dependents.clear();
            self.dirty_lsp_keys.clear();
            self.lsp_attempted.clear();
            self.pending_paths.clear();
            self.pending_removed.clear();
            self.has_dotnet_worktree = false;
            self.lsp_generation = self.lsp_generation.wrapping_add(1);
            self.lsp_task = None;
            if changed {
                self.rebuild_snapshot();
                cx.notify();
            }
            return;
        }

        let do_full_scan = self.needs_full_scan || first_refresh;
        self.needs_full_scan = false;
        self.has_dotnet_worktree = true;

        if do_full_scan {
            self.pending_paths.clear();
            self.pending_removed.clear();
            self.dirty_lsp_keys.clear();
            self.lsp_attempted.clear();
            self.lsp_generation = self.lsp_generation.wrapping_add(1);
            self.lsp_task = None;
            self.start_full_scan(dotnet_snapshots, fs, first_refresh, cx);
        } else {
            self.start_incremental_scan(dotnet_snapshots, fs, cx);
        }
    }

    fn start_full_scan(
        &mut self,
        dotnet_snapshots: Vec<(WorktreeId, worktree::Snapshot)>,
        fs: Arc<dyn Fs>,
        first_refresh: bool,
        cx: &mut Context<Self>,
    ) {
        let existing_stamps = self.stamps.clone();
        let reads = self.reads.clone();
        #[cfg(test)]
        let full_walks = self.full_walks.clone();

        self.active_walks += 1;

        cx.spawn(async move |this, cx| {
            let plan = cx
                .background_spawn(async move {
                    #[cfg(test)]
                    full_walks.fetch_add(1, Ordering::Relaxed);
                    plan_full_scan(dotnet_snapshots, existing_stamps)
                })
                .await;

            let jobs = match this
                .update(cx, |this, cx| {
                    this.active_walks = this.active_walks.saturating_sub(1);
                    this.has_refreshed = true;
                    this.walk_elapsed = plan.walk_elapsed;

                    let stamps_before = this.stamps.len();
                    let scans_before = this.file_scans.len();
                    this.stamps.retain(|key, _| plan.seen.contains_key(key));
                    this.file_scans.retain(|key, _| plan.seen.contains_key(key));
                    this.prune_removed_dependencies();

                    let mut changed = first_refresh
                        || this.stamps.len() != stamps_before
                        || this.file_scans.len() != scans_before
                        || plan.project_files != this.project_files;
                    this.project_files = plan.project_files;

                    let mut jobs_to_run = Vec::new();
                    for job in plan.jobs {
                        if this.stamps.get(&job.key) != Some(&job.stamp) {
                            this.stamps.insert(job.key.clone(), job.stamp);
                            jobs_to_run.push(job);
                        }
                    }
                    this.outstanding += jobs_to_run.len();
                    changed |= !jobs_to_run.is_empty();

                    if !jobs_to_run.is_empty() {
                        #[cfg(test)]
                        {
                            this.scans_started += 1;
                        }
                    }

                    if changed {
                        this.rebuild_snapshot();
                        cx.notify();
                    }

                    if jobs_to_run.is_empty() {
                        this.maybe_schedule_lsp_resolution(cx);
                    }
                    (jobs_to_run, this.walk_elapsed)
                })
                .log_err()
            {
                Some(result) => result,
                None => return,
            };

            let (jobs, walk_elapsed) = jobs;
            if jobs.is_empty() {
                return;
            }

            run_read_jobs(this, fs, jobs, reads, walk_elapsed, cx).await;
        })
        .detach();
    }

    fn start_incremental_scan(
        &mut self,
        dotnet_snapshots: Vec<(WorktreeId, worktree::Snapshot)>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        let mut pending_paths = std::mem::take(&mut self.pending_paths);
        let pending_removed = std::mem::take(&mut self.pending_removed);
        let mut dirty_lsp_keys = std::mem::take(&mut self.dirty_lsp_keys);

        // Apply O(changed) removals of known tracked files right away (zero full walk, zero I/O).
        let mut removed_any = false;
        if !pending_removed.is_empty() {
            let snapshot_map: HashMap<WorktreeId, &worktree::Snapshot> = dotnet_snapshots
                .iter()
                .map(|(id, snapshot)| (*id, snapshot))
                .collect();
            for (worktree_id, rel_path, rel_str) in pending_removed {
                let confirmed_gone = snapshot_map.get(&worktree_id).is_none_or(|snapshot| {
                    snapshot
                        .entry_for_path(rel_path.as_ref())
                        .is_none_or(|entry| !entry.is_file())
                });
                if confirmed_gone {
                    let key = (worktree_id, rel_str);
                    if self.stamps.remove(&key).is_some() {
                        removed_any = true;
                    }
                    if self.file_scans.remove(&key).is_some() {
                        removed_any = true;
                    }
                    if let Some(dependents) = self.reverse_deps.remove(&key) {
                        dirty_lsp_keys.extend(dependents);
                    }
                    if let Some(paths) = pending_paths.get_mut(&worktree_id) {
                        paths.remove(&rel_path);
                        if paths.is_empty() {
                            pending_paths.remove(&worktree_id);
                        }
                    }
                }
            }
            if removed_any {
                self.prune_removed_dependencies();
            }
        }

        // Clear Stage 2 overrides for files whose dependency changed.
        let mut invalidated_lsp = false;
        for dirty_key in &dirty_lsp_keys {
            self.lsp_attempted.remove(dirty_key);
            if let Some(data) = self.file_scans.get_mut(dirty_key)
                && !data.lsp_overrides.is_empty()
            {
                data.lsp_overrides.clear();
                invalidated_lsp = true;
            }
        }

        if removed_any || invalidated_lsp {
            self.lsp_generation = self.lsp_generation.wrapping_add(1);
            self.lsp_task = None;
            self.rebuild_snapshot();
            cx.notify();
        }

        if pending_paths.is_empty() {
            if !dirty_lsp_keys.is_empty() || invalidated_lsp {
                self.maybe_schedule_lsp_resolution(cx);
            }
            return;
        }

        // Clone only stamps for the few pending paths (O(changed)).
        let mut relevant_stamps: HashMap<Key, Stamp> = HashMap::default();
        for (worktree_id, rel_paths) in &pending_paths {
            for rel_path in rel_paths {
                let key = (*worktree_id, rel_path.as_unix_str().to_string());
                if let Some(stamp) = self.stamps.get(&key) {
                    relevant_stamps.insert(key, *stamp);
                }
            }
        }

        let reads = self.reads.clone();
        self.active_walks += 1;

        cx.spawn(async move |this, cx| {
            let plan = cx
                .background_spawn(async move {
                    plan_incremental_scan(dotnet_snapshots, pending_paths, relevant_stamps)
                })
                .await;

            let jobs = match this
                .update(cx, |this, cx| {
                    this.active_walks = this.active_walks.saturating_sub(1);
                    let mut changed = false;

                    for (worktree_id, removed) in plan.removed_projects {
                        if let Some(files) = this.project_files.get_mut(&worktree_id) {
                            let before = files.len();
                            files.retain(|file| !removed.contains(file));
                            changed |= files.len() != before;
                        }
                    }
                    for (worktree_id, added) in plan.added_projects {
                        let files = this.project_files.entry(worktree_id).or_default();
                        let mut project_changed = false;
                        for path in added {
                            if !files.contains(&path) {
                                files.push(path);
                                project_changed = true;
                            }
                        }
                        if project_changed {
                            files.sort();
                            changed = true;
                        }
                    }

                    for removed_key in plan.removed_keys {
                        if this.stamps.remove(&removed_key).is_some() {
                            changed = true;
                        }
                        if this.file_scans.remove(&removed_key).is_some() {
                            changed = true;
                        }
                        if let Some(dependents) = this.reverse_deps.remove(&removed_key) {
                            for dependent in dependents {
                                this.lsp_attempted.remove(&dependent);
                                if let Some(data) = this.file_scans.get_mut(&dependent) {
                                    data.lsp_overrides.clear();
                                }
                            }
                            changed = true;
                        }
                    }
                    if changed {
                        this.prune_removed_dependencies();
                    }

                    let mut jobs_to_run = Vec::new();
                    for job in plan.jobs {
                        if this.stamps.get(&job.key) != Some(&job.stamp) {
                            this.stamps.insert(job.key.clone(), job.stamp);
                            jobs_to_run.push(job);
                        }
                    }
                    this.outstanding += jobs_to_run.len();

                    if !jobs_to_run.is_empty() {
                        #[cfg(test)]
                        {
                            this.scans_started += 1;
                        }
                    }

                    if changed || !jobs_to_run.is_empty() {
                        this.rebuild_snapshot();
                        cx.notify();
                    }

                    if jobs_to_run.is_empty() {
                        this.maybe_schedule_lsp_resolution(cx);
                    }
                    jobs_to_run
                })
                .log_err()
            {
                Some(jobs) => jobs,
                None => return,
            };

            if jobs.is_empty() {
                return;
            }

            run_read_jobs(this, fs, jobs, reads, Duration::ZERO, cx).await;
        })
        .detach();
    }

    fn apply(&mut self, loaded: Vec<ReadResult>, publish: bool, cx: &mut Context<Self>) {
        self.outstanding = self.outstanding.saturating_sub(loaded.len());
        let mut changed = false;
        let mut lsp_relevant_change = false;

        for (key, abs_path, stamp, result) in loaded {
            // The file changed again or vanished since it was claimed.
            if self.stamps.get(&key) != Some(&stamp) {
                continue;
            }
            self.lsp_attempted.remove(&key);
            match result {
                Some(scan) => {
                    if !scan.endpoints.is_empty() || !scan.class_routes.is_empty() {
                        if !scan.unresolved_sites.is_empty() {
                            lsp_relevant_change = true;
                        }
                        self.file_scans.insert(
                            key,
                            FileScanData {
                                abs_path,
                                scan,
                                lsp_overrides: HashMap::default(),
                            },
                        );
                        changed = true;
                    } else if self.file_scans.remove(&key).is_some() {
                        changed = true;
                    }
                }
                None => {
                    // Forgetting the stamp makes the next refresh try the file again.
                    self.stamps.remove(&key);
                }
            }
        }
        if changed {
            self.prune_removed_dependencies();
            self.snapshot_stale = true;
        }
        if publish {
            if self.snapshot_stale {
                self.rebuild_snapshot();
            }
            cx.notify();
        }

        if self.outstanding == 0
            && self.active_walks == 0
            && (lsp_relevant_change || changed || self.has_any_unresolved_sites())
        {
            self.maybe_schedule_lsp_resolution(cx);
        }
    }

    fn prune_removed_dependencies(&mut self) {
        self.reverse_deps.retain(|_, dependents| {
            dependents.retain(|dependent| self.file_scans.contains_key(dependent));
            !dependents.is_empty()
        });
        self.hover_dependents.retain(|_, dependents| {
            dependents.retain(|dependent| self.file_scans.contains_key(dependent));
            !dependents.is_empty()
        });
    }

    fn has_any_unresolved_sites(&self) -> bool {
        self.file_scans
            .values()
            .any(|data| !data.scan.unresolved_sites.is_empty())
    }

    /// Computes cross-file `partial` class routes keyed by
    /// `(worktree_id, nearest_project_or_empty, short_class_name)`.
    fn build_class_route_map(
        &self,
        projects: &mut ProjectLookup<'_>,
    ) -> HashMap<(WorktreeId, String, String), Vec<(String, String)>> {
        let mut map: HashMap<(WorktreeId, String, String), Vec<(String, String)>> =
            HashMap::default();
        for ((worktree_id, file), data) in &self.file_scans {
            if data.scan.class_routes.is_empty() {
                continue;
            }
            let project_key = projects.project_key(*worktree_id, file);
            for (class_name, routes) in &data.scan.class_routes {
                let short_name = class_name
                    .strip_suffix("Controller")
                    .unwrap_or(class_name)
                    .to_string();
                let entry = map
                    .entry((*worktree_id, project_key.to_string(), short_name))
                    .or_default();
                for route in routes {
                    entry.push((file.clone(), route.clone()));
                }
            }
        }
        map
    }

    fn partial_class_routes_for<'a>(
        class_route_map: &'a HashMap<(WorktreeId, String, String), Vec<(String, String)>>,
        worktree_id: WorktreeId,
        project_key: &str,
        file: &str,
        controller: &str,
    ) -> Vec<&'a str> {
        if controller.is_empty() {
            return Vec::new();
        }
        let Some(entries) =
            class_route_map.get(&(worktree_id, project_key.to_string(), controller.to_string()))
        else {
            return Vec::new();
        };
        let mut seen = HashSet::default();
        let mut routes = Vec::new();
        for (source_file, route) in entries {
            if source_file != file && seen.insert(route.as_str()) {
                routes.push(route.as_str());
            }
        }
        routes
    }

    fn effective_endpoints_for_file(
        &self,
        key: &Key,
        data: &FileScanData,
        class_route_map: &HashMap<(WorktreeId, String, String), Vec<(String, String)>>,
        projects: &mut ProjectLookup<'_>,
    ) -> Vec<Endpoint> {
        let (worktree_id, file) = key;
        let project_key = projects.project_key(*worktree_id, file);
        let mut output = Vec::with_capacity(data.scan.endpoints.len());

        for (endpoint_index, endpoint) in data.scan.endpoints.iter().enumerate() {
            if let Some(resolved) = data.lsp_overrides.get(&endpoint_index)
                && !resolved.is_empty()
            {
                output.extend(resolved.iter().cloned());
                continue;
            }
            if endpoint.unresolved && !endpoint.controller.is_empty() {
                let has_non_literal_or_group = data.scan.unresolved_sites.iter().any(|site| {
                    site.endpoint_index == endpoint_index
                        && matches!(
                            site.kind,
                            UnresolvedKind::NonLiteralExpr { .. }
                                | UnresolvedKind::ExternalRouteGroup { .. }
                        )
                });
                if !has_non_literal_or_group {
                    let partial_routes = Self::partial_class_routes_for(
                        class_route_map,
                        *worktree_id,
                        project_key,
                        file,
                        &endpoint.controller,
                    );
                    if !partial_routes.is_empty() {
                        for prefix in partial_routes {
                            let route_template = combine_route_parts(
                                prefix,
                                &endpoint.route_template,
                                &endpoint.controller,
                                &endpoint.action,
                            );
                            output.push(Endpoint {
                                route_template,
                                unresolved: false,
                                ..endpoint.clone()
                            });
                        }
                        continue;
                    }
                }
            }
            output.push(endpoint.clone());
        }
        output
    }

    fn maybe_schedule_lsp_resolution(&mut self, cx: &mut Context<Self>) {
        if self.active_walks > 0 || self.outstanding > 0 {
            return;
        }
        self.lsp_attempted
            .retain(|key| self.file_scans.contains_key(key));
        let mut projects = ProjectLookup::new(&self.project_files);
        let class_route_map = self.build_class_route_map(&mut projects);
        let mut by_worktree: HashMap<WorktreeId, Vec<UnresolvedFileItem>> = HashMap::default();

        for (key, data) in &self.file_scans {
            if data.scan.unresolved_sites.is_empty() || self.lsp_attempted.contains(key) {
                continue;
            }
            let (worktree_id, file) = key;
            let project_key = projects.project_key(*worktree_id, file);

            let pending_sites: Vec<_> = data
                .scan
                .unresolved_sites
                .iter()
                .filter(|site| {
                    if data
                        .lsp_overrides
                        .get(&site.endpoint_index)
                        .is_some_and(|resolved| !resolved.is_empty())
                    {
                        return false;
                    }
                    // Skip inherited-route sites already resolved via cross-file partial class
                    // route merging.
                    if matches!(site.kind, UnresolvedKind::InheritedClassRoute { .. })
                        && let Some(endpoint) = data.scan.endpoints.get(site.endpoint_index)
                        && !Self::partial_class_routes_for(
                            &class_route_map,
                            *worktree_id,
                            project_key,
                            file,
                            &endpoint.controller,
                        )
                        .is_empty()
                    {
                        return false;
                    }
                    true
                })
                .cloned()
                .collect();

            if pending_sites.is_empty() {
                continue;
            }

            let stamp = self.stamps.get(key).copied().unwrap_or(None);
            by_worktree
                .entry(*worktree_id)
                .or_default()
                .push(UnresolvedFileItem {
                    key: key.clone(),
                    abs_path: data.abs_path.clone(),
                    stamp,
                    endpoints: data.scan.endpoints.clone(),
                    sites: pending_sites,
                });
        }

        // Fast path: 0 unresolved sites -> 0 LSP RPCs!
        if by_worktree.is_empty() {
            return;
        }

        let project = self.project.read(cx);
        let fs = project.fs().clone();
        let mut batches = Vec::new();
        for (worktree_id, mut items) in by_worktree {
            let Some((_, server)) = roslyn_server_for_worktree(project, worktree_id, cx) else {
                continue;
            };
            let Some(worktree) = project.worktree_for_id(worktree_id, cx) else {
                continue;
            };
            let worktree_root = worktree.read(cx).abs_path().to_path_buf();
            items.sort_by(|left, right| left.key.1.cmp(&right.key.1));
            batches.push(WorktreeLspBatch {
                worktree_id,
                worktree_root,
                server,
                items,
            });
        }

        if batches.is_empty() {
            return;
        }

        self.lsp_generation = self.lsp_generation.wrapping_add(1);
        let generation = self.lsp_generation;
        self.lsp_task = Some(cx.spawn(async move |this, cx| {
            let resolutions = cx
                .background_spawn(endpoint_lsp::resolve_batches(batches, fs))
                .await;
            this.update(cx, |this, cx| {
                if this.lsp_generation != generation {
                    return;
                }
                this.apply_lsp_resolutions(resolutions, cx);
            })
            .log_err();
        }));
    }

    fn apply_lsp_resolutions(
        &mut self,
        resolutions: Vec<FileLspResolution>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for resolution in resolutions {
            if self.stamps.get(&resolution.key) != Some(&resolution.stamp) {
                continue;
            }
            let Some(data) = self.file_scans.get_mut(&resolution.key) else {
                continue;
            };
            self.lsp_attempted.insert(resolution.key.clone());
            for dependency_key in resolution.dependency_keys {
                self.reverse_deps
                    .entry(dependency_key)
                    .or_default()
                    .insert(resolution.key.clone());
            }
            if resolution.used_hover_resolution {
                self.hover_dependents
                    .entry(resolution.key.0)
                    .or_default()
                    .insert(resolution.key.clone());
            }
            for (endpoint_index, resolved_endpoints) in resolution.overrides {
                if !resolved_endpoints.is_empty() {
                    data.lsp_overrides
                        .insert(endpoint_index, resolved_endpoints);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_snapshot();
            cx.notify();
        }
    }

    fn rebuild_snapshot(&mut self) {
        self.snapshot_stale = false;
        let mut projects = ProjectLookup::new(&self.project_files);
        let class_route_map = self.build_class_route_map(&mut projects);
        let mut rows: Vec<(WorktreeId, PathBuf, IndexedEndpoint)> = Vec::new();
        for (key, data) in &self.file_scans {
            let (worktree_id, file) = key;
            let effective =
                self.effective_endpoints_for_file(key, data, &class_route_map, &mut projects);
            for endpoint in effective {
                rows.push((
                    *worktree_id,
                    data.abs_path.clone(),
                    IndexedEndpoint::new(endpoint, file.clone()),
                ));
            }
        }
        rows.sort_by(|(left_id, _, left), (right_id, _, right)| {
            left.file
                .cmp(&right.file)
                .then_with(|| left.endpoint.line.cmp(&right.endpoint.line))
                .then_with(|| {
                    left.endpoint
                        .route_template
                        .cmp(&right.endpoint.route_template)
                })
                .then_with(|| left_id.to_usize().cmp(&right_id.to_usize()))
        });

        let mut origins = Vec::with_capacity(rows.len());
        let mut candidates = Vec::new();
        let mut endpoints = Vec::with_capacity(rows.len());
        for (index, (worktree_id, abs_path, endpoint)) in rows.into_iter().enumerate() {
            let project = projects.project_name(worktree_id, &endpoint.file);
            origins.push(Origin {
                worktree_id,
                project,
                abs_path,
            });
            if !endpoint.endpoint.unresolved {
                candidates.push(StringMatchCandidate::new(
                    index,
                    &format!("/{}", endpoint.endpoint.route_template),
                ));
            }
            endpoints.push(endpoint);
        }
        self.snapshot = Arc::new(EndpointSnapshot {
            endpoints,
            origins,
            candidates,
        });
    }
}

/// Nearest-project answers for one pass over the index: the project list of each worktree is
/// gathered once and each file is resolved once.
struct ProjectLookup<'a> {
    project_paths: HashMap<WorktreeId, Vec<&'a str>>,
    nearest: HashMap<WorktreeId, HashMap<String, Option<&'a str>>>,
    names: HashMap<&'a str, SharedString>,
}

impl<'a> ProjectLookup<'a> {
    fn new(project_files: &'a HashMap<WorktreeId, Vec<String>>) -> Self {
        Self {
            project_paths: project_files
                .iter()
                .map(|(worktree_id, files)| {
                    (*worktree_id, files.iter().map(String::as_str).collect())
                })
                .collect(),
            nearest: HashMap::default(),
            names: HashMap::default(),
        }
    }

    fn nearest(&mut self, worktree_id: WorktreeId, file: &str) -> Option<&'a str> {
        let cache = self.nearest.entry(worktree_id).or_default();
        if let Some(cached) = cache.get(file) {
            return *cached;
        }
        let found = self
            .project_paths
            .get(&worktree_id)
            .and_then(|paths| nearest_project(file, paths));
        cache.insert(file.to_string(), found);
        found
    }

    fn project_key(&mut self, worktree_id: WorktreeId, file: &str) -> &'a str {
        self.nearest(worktree_id, file).unwrap_or_default()
    }

    fn project_name(&mut self, worktree_id: WorktreeId, file: &str) -> SharedString {
        let Some(project_path) = self.nearest(worktree_id, file) else {
            return SharedString::default();
        };
        self.names
            .entry(project_path)
            .or_insert_with(|| {
                Path::new(project_path)
                    .file_stem()
                    .map(|stem| SharedString::from(stem.to_string_lossy().into_owned()))
                    .unwrap_or_default()
            })
            .clone()
    }
}

fn plan_full_scan(
    dotnet_snapshots: Vec<(WorktreeId, worktree::Snapshot)>,
    existing_stamps: HashMap<Key, Stamp>,
) -> FullScanPlan {
    let started = Instant::now();
    let mut seen: HashMap<Key, Stamp> = HashMap::default();
    let mut project_files: HashMap<WorktreeId, Vec<String>> = HashMap::default();
    let mut jobs = Vec::new();

    for (worktree_id, snapshot) in dotnet_snapshots {
        for entry in snapshot.files(false, 0) {
            let path = entry.path.as_unix_str();
            if is_project_file(path) {
                project_files
                    .entry(worktree_id)
                    .or_default()
                    .push(path.to_string());
            }
            if !is_endpoint_source(path) || entry.size > MAX_SOURCE_BYTES {
                continue;
            }
            let key = (worktree_id, path.to_string());
            let stamp = entry.mtime.map(|mtime| (mtime, entry.size));
            if existing_stamps.get(&key) != Some(&stamp) {
                jobs.push(ReadJob {
                    key: key.clone(),
                    absolute: snapshot.abs_path().join(path),
                    stamp,
                });
            }
            seen.insert(key, stamp);
        }
    }
    for files in project_files.values_mut() {
        files.sort();
    }

    FullScanPlan {
        seen,
        project_files,
        jobs,
        walk_elapsed: started.elapsed(),
    }
}

fn plan_incremental_scan(
    dotnet_snapshots: Vec<(WorktreeId, worktree::Snapshot)>,
    pending_paths: HashMap<WorktreeId, HashSet<Arc<RelPath>>>,
    existing_stamps: HashMap<Key, Stamp>,
) -> IncrementalScanPlan {
    let snapshot_map: HashMap<WorktreeId, worktree::Snapshot> =
        dotnet_snapshots.into_iter().collect();
    let mut added_projects: HashMap<WorktreeId, Vec<String>> = HashMap::default();
    let mut removed_projects: HashMap<WorktreeId, Vec<String>> = HashMap::default();
    let mut removed_keys = Vec::new();
    let mut jobs = Vec::new();

    for (worktree_id, rel_paths) in pending_paths {
        let Some(snapshot) = snapshot_map.get(&worktree_id) else {
            continue;
        };
        for rel_path in rel_paths {
            let path = rel_path.as_unix_str();
            let entry = snapshot.entry_for_path(rel_path.as_ref());
            if is_project_file(path) {
                if entry.is_some_and(|entry| entry.is_file()) {
                    added_projects
                        .entry(worktree_id)
                        .or_default()
                        .push(path.to_string());
                } else {
                    removed_projects
                        .entry(worktree_id)
                        .or_default()
                        .push(path.to_string());
                }
                continue;
            }
            if !is_endpoint_source(path) {
                continue;
            }
            let key = (worktree_id, path.to_string());
            match entry {
                Some(entry) if entry.is_file() && entry.size <= MAX_SOURCE_BYTES => {
                    let stamp = entry.mtime.map(|mtime| (mtime, entry.size));
                    if existing_stamps.get(&key) != Some(&stamp) {
                        jobs.push(ReadJob {
                            key,
                            absolute: snapshot.abs_path().join(path),
                            stamp,
                        });
                    }
                }
                _ => {
                    removed_keys.push(key);
                }
            }
        }
    }

    IncrementalScanPlan {
        added_projects,
        removed_projects,
        removed_keys,
        jobs,
    }
}

async fn run_read_jobs(
    this: WeakEntity<EndpointIndex>,
    fs: Arc<dyn Fs>,
    jobs: Vec<ReadJob>,
    reads: Arc<AtomicUsize>,
    walk_elapsed: Duration,
    cx: &mut gpui::AsyncApp,
) {
    let started = Instant::now();
    let read_count = jobs.len();
    let chunk_count = jobs.chunks(CHUNK_FILES).count();
    let mut last_publish = Instant::now();
    for (chunk_index, chunk) in jobs.chunks(CHUNK_FILES).enumerate() {
        let loaded = cx
            .background_spawn(read_chunk(fs.clone(), chunk.to_vec(), reads.clone()))
            .await;
        let publish = chunk_index + 1 == chunk_count || last_publish.elapsed() >= PUBLISH_INTERVAL;
        if publish {
            last_publish = Instant::now();
        }
        if this
            .update(cx, |this, cx| this.apply(loaded, publish, cx))
            .log_err()
            .is_none()
        {
            return;
        }
    }
    let totals = this
        .update(cx, |this, _| {
            (this.total_endpoints(), this.file_scans.len())
        })
        .log_err();
    if let Some((total, with_endpoints)) = totals {
        log::info!(
            "endpoint index: {total} endpoints in {with_endpoints} files, {read_count} files read, walk {} ms, scan {} ms",
            walk_elapsed.as_millis(),
            started.elapsed().as_millis()
        );
    }
}

fn has_routing_keyword(text: &str) -> bool {
    ROUTING_KEYWORDS.iter().any(|word| text.contains(word))
}

/// `from_utf8_lossy`, not `Fs::load`: a file that is not UTF-8 is still scanned, and is not
/// retried forever.
async fn read_chunk(
    fs: Arc<dyn Fs>,
    jobs: Vec<ReadJob>,
    reads: Arc<AtomicUsize>,
) -> Vec<ReadResult> {
    let mut loaded = Vec::with_capacity(jobs.len());
    for job in jobs {
        reads.fetch_add(1, Ordering::Relaxed);
        let scan = match fs.load_bytes(&job.absolute).await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                if has_routing_keyword(&text) {
                    Some(extract_endpoints_detailed(&text))
                } else {
                    Some(FileEndpointScan {
                        endpoints: Vec::new(),
                        unresolved_sites: Vec::new(),
                        class_routes: Vec::new(),
                        group_calls: Vec::new(),
                    })
                }
            }
            Err(error) => {
                log::warn!(
                    "endpoint index: cannot read {}: {error:#}",
                    job.absolute.display()
                );
                None
            }
        };
        loaded.push((job.key, job.absolute, job.stamp, scan));
    }
    loaded
}
