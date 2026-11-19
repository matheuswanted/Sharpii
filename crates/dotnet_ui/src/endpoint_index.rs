use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use collections::HashMap;
use dotnet::{
    IndexedEndpoint, MAX_SOURCE_BYTES, is_dotnet_directory, is_endpoint_source, is_project_file,
    nearest_project, scan_source,
};
use fs::{Fs, MTime};
use fuzzy::StringMatchCandidate;
use gpui::{AppContext as _, Context, Entity, SharedString, Subscription, Task};
use project::{Project, WorktreeId};
use util::{ResultExt as _, rel_path::RelPath};

const DEBOUNCE: Duration = Duration::from_millis(100);
/// Files read per background job; the index is updated after each job so a picker fills while
/// the scan runs.
const CHUNK_FILES: usize = 64;

type Key = (WorktreeId, String);
type Stamp = Option<(MTime, u64)>;

/// What a picker needs: immutable, shared by `Arc`, rebuilt after every change of the index.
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
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexStatus {
    NotDotnet,
    Indexing,
    Ready,
}

#[derive(Clone)]
struct ReadJob {
    key: Key,
    absolute: PathBuf,
    stamp: Stamp,
}

type ReadResult = (Key, Stamp, Option<Vec<IndexedEndpoint>>);

/// The endpoints of the `.cs` files of a project, scanned in the background and kept current by
/// reading again only the files whose modification time or size changed. A project with no
/// solution or project file at a worktree root is never scanned.
pub struct EndpointIndex {
    project: Entity<Project>,
    /// Claimed or read: a file is claimed when it is queued for reading, and a finished read is
    /// applied only if the stamp still equals the claimed one.
    stamps: HashMap<Key, Stamp>,
    /// Only files with at least one endpoint.
    endpoints: HashMap<Key, Vec<IndexedEndpoint>>,
    project_files: HashMap<WorktreeId, Vec<String>>,
    /// Files claimed and not yet applied.
    outstanding: usize,
    has_dotnet_worktree: bool,
    /// False until the first refresh ran, so a picker opened in the debounce window says
    /// "Indexing" and not "No .NET code".
    has_refreshed: bool,
    snapshot: Arc<EndpointSnapshot>,
    refresh_task: Option<Task<()>>,
    /// Foreground time of the last refresh, for the log line.
    walk_elapsed: Duration,
    /// Files read by scans, for tests.
    pub(crate) reads: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(crate) scans_started: usize,
    _subscription: Subscription,
}

impl EndpointIndex {
    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(&project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                this.schedule_refresh(cx);
            }
            project::Event::WorktreeUpdatedEntries(_, changes) => {
                // A project that holds no .NET code ignores file changes, except a new root-level
                // solution or project file.
                if this.has_dotnet_worktree
                    || changes.iter().any(|(path, _, _)| {
                        let name = path.as_unix_str();
                        !name.contains('/') && is_dotnet_directory(&[name])
                    })
                {
                    this.schedule_refresh(cx);
                }
            }
            _ => {}
        });
        let mut index = Self {
            project,
            stamps: HashMap::default(),
            endpoints: HashMap::default(),
            project_files: HashMap::default(),
            outstanding: 0,
            has_dotnet_worktree: false,
            has_refreshed: false,
            snapshot: Arc::default(),
            refresh_task: None,
            walk_elapsed: Duration::ZERO,
            reads: Arc::default(),
            #[cfg(test)]
            scans_started: 0,
            _subscription: subscription,
        };
        index.schedule_refresh(cx);
        index
    }

    pub fn snapshot(&self) -> Arc<EndpointSnapshot> {
        self.snapshot.clone()
    }

    pub fn status(&self) -> IndexStatus {
        if !self.has_refreshed || self.outstanding > 0 {
            IndexStatus::Indexing
        } else if !self.has_dotnet_worktree {
            IndexStatus::NotDotnet
        } else {
            IndexStatus::Ready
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
        self.endpoints.values().map(Vec::len).sum()
    }

    /// Compares the worktree snapshots with the stored stamps and starts reading the files that
    /// are new or changed. No I/O on this thread.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let walk_started = Instant::now();
        let first_refresh = !self.has_refreshed;
        self.has_refreshed = true;
        let project = self.project.clone();
        let project = project.read(cx);
        if !project.is_local() {
            let changed = first_refresh
                || !self.stamps.is_empty()
                || !self.endpoints.is_empty()
                || !self.project_files.is_empty()
                || self.has_dotnet_worktree;
            self.stamps.clear();
            self.endpoints.clear();
            self.project_files.clear();
            self.has_dotnet_worktree = false;
            if changed {
                self.rebuild_snapshot();
                cx.notify();
            }
            return;
        }
        let fs = project.fs().clone();

        let mut seen: HashMap<Key, Stamp> = HashMap::default();
        let mut project_files: HashMap<WorktreeId, Vec<String>> = HashMap::default();
        let mut jobs = Vec::new();
        let mut has_dotnet_worktree = false;
        for worktree in project.visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            let worktree_id = worktree.id();
            let snapshot = worktree.snapshot();
            let names: Vec<&str> = snapshot
                .child_entries(RelPath::empty())
                .filter(|entry| entry.is_file())
                .filter_map(|entry| entry.path.file_name())
                .collect();
            if !is_dotnet_directory(&names) {
                continue;
            }
            has_dotnet_worktree = true;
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
                if self.stamps.get(&key) != Some(&stamp) {
                    jobs.push(ReadJob {
                        key: key.clone(),
                        absolute: snapshot.abs_path().join(path),
                        stamp,
                    });
                }
                seen.insert(key, stamp);
            }
        }

        let stamps_before = self.stamps.len();
        let endpoints_before = self.endpoints.len();
        self.stamps.retain(|key, _| seen.contains_key(key));
        self.endpoints.retain(|key, _| seen.contains_key(key));
        let mut changed = first_refresh
            || self.stamps.len() != stamps_before
            || self.endpoints.len() != endpoints_before;
        for files in project_files.values_mut() {
            files.sort();
        }
        changed |=
            project_files != self.project_files || has_dotnet_worktree != self.has_dotnet_worktree;
        self.project_files = project_files;
        self.has_dotnet_worktree = has_dotnet_worktree;

        for job in &jobs {
            self.stamps.insert(job.key.clone(), job.stamp);
        }
        self.outstanding += jobs.len();
        self.walk_elapsed = walk_started.elapsed();

        if changed || !jobs.is_empty() {
            self.rebuild_snapshot();
            cx.notify();
        }
        if jobs.is_empty() {
            return;
        }
        #[cfg(test)]
        {
            self.scans_started += 1;
        }

        let reads = self.reads.clone();
        let walk = self.walk_elapsed;
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let read = jobs.len();
            for chunk in jobs.chunks(CHUNK_FILES) {
                let loaded = cx
                    .background_spawn(read_chunk(fs.clone(), chunk.to_vec(), reads.clone()))
                    .await;
                if this
                    .update(cx, |this, cx| this.apply(loaded, cx))
                    .log_err()
                    .is_none()
                {
                    return;
                }
            }
            let totals = this
                .update(cx, |this, _| (this.total_endpoints(), this.endpoints.len()))
                .log_err();
            if let Some((total, with_endpoints)) = totals {
                log::info!(
                    "endpoint index: {total} endpoints in {with_endpoints} files, {read} files read, walk {} ms, scan {} ms",
                    walk.as_millis(),
                    started.elapsed().as_millis()
                );
            }
        })
        .detach();
    }

    fn apply(&mut self, loaded: Vec<ReadResult>, cx: &mut Context<Self>) {
        self.outstanding = self.outstanding.saturating_sub(loaded.len());
        let mut changed = false;
        for (key, stamp, result) in loaded {
            // The file changed again or vanished since it was claimed.
            if self.stamps.get(&key) != Some(&stamp) {
                continue;
            }
            match result {
                Some(endpoints) if !endpoints.is_empty() => {
                    self.endpoints.insert(key, endpoints);
                    changed = true;
                }
                Some(_) => changed |= self.endpoints.remove(&key).is_some(),
                None => {
                    // Forgetting the stamp makes the next refresh try the file again.
                    self.stamps.remove(&key);
                }
            }
        }
        if changed {
            self.rebuild_snapshot();
        }
        cx.notify();
    }

    fn rebuild_snapshot(&mut self) {
        let mut rows: Vec<(WorktreeId, IndexedEndpoint)> = self
            .endpoints
            .iter()
            .flat_map(|((worktree_id, _), endpoints)| {
                endpoints
                    .iter()
                    .map(|endpoint| (*worktree_id, endpoint.clone()))
            })
            .collect();
        rows.sort_by(|(left_id, left), (right_id, right)| {
            left.file
                .cmp(&right.file)
                .then_with(|| left.endpoint.line.cmp(&right.endpoint.line))
                .then_with(|| left_id.to_usize().cmp(&right_id.to_usize()))
        });

        let mut origins = Vec::with_capacity(rows.len());
        let mut candidates = Vec::new();
        let mut endpoints = Vec::with_capacity(rows.len());
        for (index, (worktree_id, endpoint)) in rows.into_iter().enumerate() {
            let project_paths: Vec<&str> = self
                .project_files
                .get(&worktree_id)
                .map(|files| files.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let project = nearest_project(&endpoint.file, &project_paths)
                .and_then(|path| Path::new(path).file_stem())
                .map(|stem| SharedString::from(stem.to_string_lossy().into_owned()))
                .unwrap_or_default();
            origins.push(Origin {
                worktree_id,
                project,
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
        let endpoints = match fs.load_bytes(&job.absolute).await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                Some(
                    scan_source(&text)
                        .into_iter()
                        .map(|endpoint| IndexedEndpoint::new(endpoint, job.key.1.clone()))
                        .collect(),
                )
            }
            Err(error) => {
                log::warn!(
                    "endpoint index: cannot read {}: {error:#}",
                    job.absolute.display()
                );
                None
            }
        };
        loaded.push((job.key, job.stamp, endpoints));
    }
    loaded
}
