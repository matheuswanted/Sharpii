use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::Context as _;
use collections::{HashMap, HashSet};
use db::kvp::KeyValueStore;
use dotnet::{
    CentralPackages, DependencyNode, ProjectDependencies, ProjectFile, ProjectFilesMode, RowKey,
    RowState, Solution, SolutionItem, TreeEntry, TreeEntryKind, central_props_candidates,
    classify_requested_version, display_version, find_solution_files, installed_packages,
    planned_project_keys, resolve_project_reference, solution_tree_rows,
};
use editor::Editor;
use file_icons::FileIcons;
use fs::{Fs, MTime};
use gpui::{AnyElement, App, ClipboardItem, Entity, SharedString, WeakEntity, Window};
use project::{
    Entry, EntryKind, GitEntry, GitTraversal, Project, ProjectEntryId, ProjectPath, WorktreeId,
    git_store::{RepositoryId, RepositorySnapshot},
};
use ui::{ContextMenu, IconPosition, PopoverMenu, Tooltip, VisibleOnHover as _, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{OpenOptions, Workspace, notifications::DetachAndPromptErr as _};
use worktree::Snapshot;

use crate::{
    build_problems::{BuildTarget, build_menu_group},
    test_panel::run_project_tests,
};

const STORE_NAMESPACE: &str = "dotnet_solution_view";

/// What the user chose for one worktree. Absent = file-system mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionChoice {
    pub solution_file: String,
    pub files_mode: ProjectFilesMode,
}

/// Panel field. Choices, persistence, and which solutions were already shown this session.
pub struct SolutionView {
    choices: HashMap<WorktreeId, SolutionChoice>,
    shown_solutions: HashSet<(WorktreeId, String)>,
    parses: ParseCache,
}

/// How one displayed row differs from a plain entry. Cloned into the panel's `EntryDetails`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowInfo {
    pub depth: usize,
    pub role: RowRole,
    pub state: RowState,
    /// Replaces the path-derived label. `None` for plain entries.
    pub label: Option<SharedString>,
    /// Whether the row can have children; false for files, missing projects and a project that
    /// shares its directory with an earlier one.
    pub expandable: bool,
    /// What the build entries of the row's menu act on: the solution (root row), a project file
    /// (a present project row) or the projects below a solution folder. `None` for a missing
    /// project, a solution item and a plain entry.
    pub target: Option<BuildTarget>,
    /// The csproj paths (as the solution writes them, the key of the Tests panel's project rows)
    /// of the test projects of the row: one for a test project, every present test project below a
    /// folder, none otherwise.
    pub test_projects: Vec<String>,
    /// Where the row comes from in the solution file; set for project, solution item and solution
    /// folder rows (for a folder, `path` is the folder path, names joined with `/`).
    pub entry: Option<SolutionEntry>,
}

/// The solution file a row comes from and the path as written there (`/` separators).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionEntry {
    pub solution_file: PathBuf,
    pub path: String,
}

/// Where a row that is missing on disk would be: the entry's path next to its solution file.
pub fn missing_path(row: &RowInfo) -> Option<PathBuf> {
    if row.state != RowState::Missing {
        return None;
    }
    let entry = row.entry.as_ref()?;
    Some(util::paths::normalize_path(
        &entry.solution_file.parent()?.join(&entry.path),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowRole {
    Root {
        solution_name: SharedString,
        folder_name: SharedString,
    },
    /// Fabricated, no worktree entry.
    Folder,
    /// `project_file`: entry of the csproj, to open on click. `file_name`: its name, for the
    /// icon. `directory_entry`: the row is the real directory.
    Project {
        project_file: Option<ProjectEntryId>,
        file_name: SharedString,
        directory_entry: bool,
    },
    SolutionFile,
    Entry,
    /// A row of a project's Dependencies node. Fabricated, no worktree entry.
    Dependency(DependencyRow),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyRow {
    /// The "Dependencies" row. `project`: the csproj of the project it belongs to.
    Dependencies {
        project: PathBuf,
    },
    Packages {
        project: PathBuf,
    },
    Projects,
    /// `version`: the text the project declares, raw (`[7.2.2]`); `None` when no version is
    /// declared anywhere.
    Package {
        project: PathBuf,
        id: SharedString,
        version: Option<SharedString>,
    },
    /// `project_file`: the csproj the reference names.
    ProjectReference {
        project_file: PathBuf,
    },
}

/// `choice` is the stored choice, active or not; `error` is the message of a failed layout. The
/// toggle is pressed when `choice.is_some() && error.is_none()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootToggle {
    pub solution_files: Vec<String>,
    pub choice: Option<SolutionChoice>,
    pub error: Option<SharedString>,
}

#[derive(Debug, Clone, Default)]
struct RootInfo {
    solution_files: Vec<String>,
    choice: Option<SolutionChoice>,
    error: Option<SharedString>,
}

/// Rows to expand so that the files at or below `path` are visible; `path` is lowercase and an
/// empty one matches every file (a root-level project).
#[derive(Debug, Clone)]
struct AncestorChain {
    worktree_id: WorktreeId,
    path: String,
    rows: Vec<ProjectEntryId>,
}

/// What the panel needs to draw and drive the solution rows, for every worktree. Lives in the
/// panel's `State` so it is replaced together with `visible_entries`.
#[derive(Debug, Clone, Default)]
pub struct SolutionLayouts {
    rows: HashMap<ProjectEntryId, RowInfo>,
    parents: HashMap<ProjectEntryId, ProjectEntryId>,
    project_directories: HashSet<ProjectEntryId>,
    stand_ins: HashMap<ProjectEntryId, ProjectEntryId>,
    ancestor_chains: Vec<AncestorChain>,
    default_expanded: Vec<ProjectEntryId>,
    virtual_worktrees: HashMap<ProjectEntryId, WorktreeId>,
    active: Vec<(WorktreeId, String)>,
    roots: HashMap<WorktreeId, RootInfo>,
}

/// The owned inputs of one background pass (snapshot, fs, choice, `first_time`): they are
/// captured on the foreground and moved to the background thread.
pub struct LayoutRequest {
    snapshot: Snapshot,
    fs: Arc<dyn Fs>,
    choice: SolutionChoice,
    first_time: bool,
    parses: ParseCache,
}

/// What the size and modification time of a file say about its content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<MTime>,
    size: u64,
}

#[derive(Clone)]
struct CachedProject {
    stamp: FileStamp,
    central: Option<Arc<CentralPackages>>,
    project_file: ProjectFile,
    dependencies: ProjectDependencies,
}

/// The parsed files of one worktree, keyed by absolute path. Each pass keeps only the files it
/// used.
#[derive(Default)]
struct WorktreeParses {
    solutions: HashMap<PathBuf, (FileStamp, Arc<Solution>)>,
    projects: HashMap<PathBuf, CachedProject>,
    props: HashMap<PathBuf, (Option<FileStamp>, CentralProps)>,
    #[cfg(test)]
    parses: usize,
}

/// Parsed solution, project and props files that survive between passes.
#[derive(Clone, Default)]
pub struct ParseCache(Arc<Mutex<HashMap<WorktreeId, WorktreeParses>>>);

impl ParseCache {
    fn take(&self, worktree_id: WorktreeId) -> WorktreeParses {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&worktree_id)
            .unwrap_or_default()
    }

    fn store(&self, worktree_id: WorktreeId, parses: WorktreeParses) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(worktree_id, parses);
    }

    fn forget(&self, worktree_id: WorktreeId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&worktree_id);
    }

    #[cfg(test)]
    fn parse_count(&self, worktree_id: WorktreeId) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&worktree_id)
            .map_or(0, |parses| parses.parses)
    }
}

struct ParsePass {
    previous: WorktreeParses,
    next: WorktreeParses,
}

impl Default for SolutionView {
    fn default() -> Self {
        Self::new()
    }
}

impl SolutionView {
    pub fn new() -> Self {
        Self {
            choices: HashMap::default(),
            shown_solutions: HashSet::default(),
            parses: ParseCache::default(),
        }
    }

    /// Reads the stored choice for a worktree. An unreadable or ill-formed value is no choice.
    pub fn restore(&mut self, worktree_id: WorktreeId, worktree_abs_path: &Path, cx: &App) {
        let stored = KeyValueStore::global(cx)
            .scoped(STORE_NAMESPACE)
            .read(&store_key(worktree_abs_path))
            .log_err()
            .flatten();
        match stored.as_deref().and_then(parse_stored_choice) {
            Some(choice) => {
                self.choices.insert(worktree_id, choice);
            }
            None => {
                self.choices.remove(&worktree_id);
            }
        }
    }

    /// Stores the choice and writes it to the key-value store; `None` deletes it.
    pub fn set_choice(
        &mut self,
        worktree_id: WorktreeId,
        worktree_abs_path: &Path,
        choice: Option<SolutionChoice>,
        cx: &App,
    ) {
        let key = store_key(worktree_abs_path);
        let value = choice.as_ref().map(stored_choice);
        match choice {
            Some(choice) => {
                self.choices.insert(worktree_id, choice);
            }
            None => {
                self.choices.remove(&worktree_id);
                self.parses.forget(worktree_id);
            }
        }
        // Spawned on the foreground so the writes reach the store in the order of the calls.
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_| {
            let scoped = store.scoped(STORE_NAMESPACE);
            match value {
                Some(value) => scoped.write(key, value).await,
                None => scoped.delete(key).await,
            }
            .log_err();
        })
        .detach();
    }

    pub fn choice(&self, worktree_id: WorktreeId) -> Option<&SolutionChoice> {
        self.choices.get(&worktree_id)
    }

    /// Foreground, cheap. Called for EVERY visible worktree on EVERY update, whatever the choice
    /// is. `fs` is `None` for a remote worktree. Returns the names of the solution files in the
    /// root directory and, only when a choice is stored, the request for the background pass.
    /// `([], None)` for a remote worktree or when the root row is hidden.
    pub fn prepare(
        &self,
        worktree_id: WorktreeId,
        snapshot: &Snapshot,
        fs: Option<Arc<dyn Fs>>,
        hide_root: bool,
    ) -> (Vec<String>, Option<LayoutRequest>) {
        let Some(fs) = fs.filter(|_| !hide_root) else {
            return (Vec::new(), None);
        };
        let solution_files = find_solution_files(&root_file_names(snapshot))
            .into_iter()
            .map(str::to_string)
            .collect();
        let request = self.choices.get(&worktree_id).map(|choice| LayoutRequest {
            snapshot: snapshot.clone(),
            fs,
            choice: choice.clone(),
            first_time: !self
                .shown_solutions
                .contains(&(worktree_id, choice.solution_file.clone())),
            parses: self.parses.clone(),
        });
        (solution_files, request)
    }

    /// Called once per solution shown in a finished update.
    pub fn mark_shown(&mut self, worktree_id: WorktreeId, solution_file: &str) {
        self.shown_solutions
            .insert((worktree_id, solution_file.to_string()));
    }
}

/// The names of the files directly in the worktree root.
pub(crate) fn root_file_names(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .child_entries(RelPath::empty())
        .filter(|entry| entry.is_file())
        .filter_map(|entry| entry.path.file_name())
        .collect()
}

/// What the launcher reads its projects from: the solution files of the root, else its project
/// files.
pub fn launch_sources(snapshot: &Snapshot) -> Vec<String> {
    dotnet::launch_sources(&root_file_names(snapshot))
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// The solution file the user chose in the project panel for this worktree, if any.
pub(crate) fn stored_solution_file(worktree_abs_path: &Path, cx: &App) -> Option<String> {
    KeyValueStore::global(cx)
        .scoped(STORE_NAMESPACE)
        .read(&store_key(worktree_abs_path))
        .log_err()
        .flatten()
        .as_deref()
        .and_then(parse_stored_choice)
        .map(|choice| choice.solution_file)
}

fn store_key(worktree_abs_path: &Path) -> String {
    worktree_abs_path.to_string_lossy().into_owned()
}

fn stored_choice(choice: &SolutionChoice) -> String {
    let files = match choice.files_mode {
        ProjectFilesMode::ProjectFiles => "project",
        ProjectFilesMode::AllFiles => "all",
    };
    serde_json::json!({ "solution": choice.solution_file, "files": files }).to_string()
}

fn parse_stored_choice(text: &str) -> Option<SolutionChoice> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let solution_file = value.get("solution")?.as_str()?.to_string();
    let files_mode = match value.get("files")?.as_str()? {
        "project" => ProjectFilesMode::ProjectFiles,
        "all" => ProjectFilesMode::AllFiles,
        _ => return None,
    };
    Some(SolutionChoice {
        solution_file,
        files_mode,
    })
}

const SYNTHETIC_BIT: usize = 1 << 62;
const SYNTHETIC_MASK: usize = SYNTHETIC_BIT - 1;

/// Ids for rows that have no worktree entry. They live in the same space as real ids (a small
/// counter), so bit 62 keeps them apart, and bit 63 stays clear so none is `ProjectEntryId::MAX`.
/// An id comes from the row's key, never from its position, so it survives edits of the solution.
struct SyntheticIds {
    worktree_id: WorktreeId,
    assigned: RefCell<HashMap<RowKey, ProjectEntryId>>,
    used: RefCell<HashSet<usize>>,
}

impl SyntheticIds {
    fn new(worktree_id: WorktreeId) -> Self {
        Self {
            worktree_id,
            assigned: RefCell::default(),
            used: RefCell::default(),
        }
    }

    fn id_for(&self, key: &RowKey) -> ProjectEntryId {
        if let Some(id) = self.assigned.borrow().get(key) {
            return *id;
        }
        let mut raw = hashed_id(self.worktree_id, key);
        let mut used = self.used.borrow_mut();
        while !used.insert(raw) {
            raw = ((raw & SYNTHETIC_MASK).wrapping_add(1) & SYNTHETIC_MASK) | SYNTHETIC_BIT;
        }
        let id = ProjectEntryId::from_usize(raw);
        self.assigned.borrow_mut().insert(key.clone(), id);
        id
    }
}

/// What tells a key from every other: a kind and a name.
fn key_identity(key: &RowKey) -> (&'static str, String) {
    match key {
        RowKey::Folder { path } => ("folder", path.clone()),
        RowKey::Project { path, .. } => ("project", path.clone()),
        RowKey::SolutionFile { path } => ("file", path.clone()),
        RowKey::Entry { path } => ("entry", path.clone()),
        RowKey::Dependency { project, node } => {
            let node = match node {
                DependencyNode::Root => "dependencies".to_string(),
                DependencyNode::Packages => "packages".to_string(),
                DependencyNode::Projects => "projects".to_string(),
                DependencyNode::Package(id) => format!("package:{id}"),
                DependencyNode::ProjectReference(path) => format!("reference:{path}"),
            };
            ("dependency", format!("{project}/{node}"))
        }
    }
}

/// FNV-1a over `"<worktree id>\0<kind>\0<key>"`.
fn hashed_id(worktree_id: WorktreeId, key: &RowKey) -> usize {
    let (kind, name) = key_identity(key);
    let text = format!("{}\0{kind}\0{name}", worktree_id.to_usize());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize & SYNTHETIC_MASK) | SYNTHETIC_BIT
}

fn lowercase(path: &str) -> String {
    path.to_ascii_lowercase()
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn file_name_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn normalized(path: &str) -> String {
    let mut path = path.replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    path
}

fn tree_kind(kind: EntryKind) -> TreeEntryKind {
    match kind {
        EntryKind::File => TreeEntryKind::File,
        EntryKind::Dir => TreeEntryKind::Directory,
        EntryKind::UnloadedDir | EntryKind::PendingDir => TreeEntryKind::UnloadedDirectory,
    }
}

/// Every path in `path`'s chain of directories, `path` itself last.
fn prefixes_and_self(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(index, _)| path.get(..index).unwrap_or_default())
        .chain(std::iter::once(path))
}

/// The entries a layout can show: those below a project directory and the solution items, in
/// the panel's traversal, with its ignore and hidden filters. Also the git summary of the root.
fn collect_candidates(
    snapshot: &Snapshot,
    solution: &Solution,
    repo_snapshots: &HashMap<RepositoryId, RepositorySnapshot>,
    hide_gitignore: bool,
    hide_hidden: bool,
) -> (Vec<GitEntry>, GitEntry) {
    let mut project_directories: HashSet<String> = HashSet::default();
    let mut has_root_project = false;
    for project in solution.projects() {
        let directory = directory_of(&normalized(&project.path)).to_string();
        if directory.is_empty() {
            has_root_project = true;
        } else {
            project_directories.insert(lowercase(&directory));
        }
    }
    let mut item_files: HashSet<String> = HashSet::default();
    solution_files(&solution.items, &mut |path| {
        item_files.insert(lowercase(&normalized(path)));
    });
    let mut ancestors: HashSet<String> = HashSet::default();
    for path in project_directories.iter().chain(item_files.iter()) {
        ancestors.extend(prefixes_and_self(path).map(str::to_string));
    }

    let mut root = None;
    let mut candidates = Vec::new();
    let mut traversal = GitTraversal::new(repo_snapshots, snapshot.entries(true, 0));
    while let Some(entry) = traversal.entry() {
        let lower = lowercase(entry.path.as_unix_str());
        if entry.path.is_empty() {
            root = Some(entry.to_owned());
            traversal.advance();
            continue;
        }
        let is_dir = entry.is_dir();
        let relevant = has_root_project
            || item_files.contains(&lower)
            || prefixes_and_self(&lower).any(|prefix| project_directories.contains(prefix));
        let visible = (!hide_gitignore || !entry.is_ignored) && (!hide_hidden || !entry.is_hidden);
        if relevant && visible {
            candidates.push(entry.to_owned());
            traversal.advance();
        } else if (relevant || !ancestors.contains(&lower)) && is_dir {
            if !traversal.advance_to_sibling() {
                traversal.advance();
            }
        } else {
            traversal.advance();
        }
    }
    let root = root.unwrap_or_else(|| GitEntry {
        entry: snapshot.root_entry().cloned().unwrap_or_else(|| {
            fabricated_entry(
                None,
                ProjectEntryId::MIN,
                EntryKind::Dir,
                RelPath::empty_arc(),
            )
        }),
        git_summary: Default::default(),
    });
    (candidates, root)
}

fn solution_files<'a>(items: &'a [SolutionItem], visit: &mut dyn FnMut(&'a str)) {
    for item in items {
        match item {
            SolutionItem::Folder(folder) => solution_files(&folder.items, visit),
            SolutionItem::File(file) => visit(&file.path),
            SolutionItem::Project(_) => {}
        }
    }
}

fn fabricated_entry(
    template: Option<&Entry>,
    id: ProjectEntryId,
    kind: EntryKind,
    path: Arc<RelPath>,
) -> Entry {
    Entry {
        id,
        kind,
        path,
        inode: 0,
        mtime: template.and_then(|entry| entry.mtime),
        canonical_path: None,
        is_ignored: false,
        is_hidden: false,
        is_always_included: false,
        is_external: false,
        is_private: false,
        size: 0,
        char_bag: template.map(|entry| entry.char_bag).unwrap_or_default(),
        is_fifo: false,
    }
}

/// The entry for a row that has none on disk. The path is private to the panel; it only has to
/// be unique and parse as a `RelPath`.
fn fabricated_git_entry(
    root: &Entry,
    id: ProjectEntryId,
    kind: EntryKind,
    key: &RowKey,
) -> GitEntry {
    let (kind_name, name) = key_identity(key);
    let readable = format!("\0solution/{kind_name}/{name}");
    let fallback = format!("\0solution/{kind_name}/{:x}", id.to_usize());
    let path = [readable, fallback]
        .iter()
        .find_map(|candidate| {
            RelPath::from_unix_str(candidate)
                .ok()
                .map(RelPath::into_arc)
        })
        .unwrap_or_else(RelPath::empty_arc);
    GitEntry {
        entry: fabricated_entry(Some(root), id, kind, path),
        git_summary: Default::default(),
    }
}

/// What reading one candidate `Directory.Packages.props` found.
#[derive(Clone)]
enum CentralProps {
    Absent,
    Unreadable,
    Parsed(Arc<CentralPackages>),
}

impl LayoutRequest {
    /// Background. Loads the solution file and every present csproj (a file whose size and
    /// modification time are unchanged since the last pass is not read again), parses, collects
    /// the `GitEntry`s under project directories and solution items, sorts them with `sort`
    /// (the panel passes its own sort), calls `solution_tree_rows` and maps the rows to entries.
    /// `Ok((entries, layouts))`: `entries` root first; `layouts` holds this worktree's rows,
    /// parents and `default_expanded` (the folder ids when `first_time`, else empty).
    /// `Err(message)`: fall back to the stock tree. Causes: the chosen file is not in the folder
    /// any more, a file could not be read, the solution file does not parse.
    pub async fn run(
        self,
        expanded: &[ProjectEntryId],
        hide_gitignore: bool,
        hide_hidden: bool,
        repo_snapshots: &HashMap<RepositoryId, RepositorySnapshot>,
        sort: impl Fn(&mut Vec<GitEntry>),
    ) -> Result<(Vec<GitEntry>, SolutionLayouts), SharedString> {
        let worktree_id = self.snapshot.id();
        let previous = self.parses.take(worktree_id);
        let mut pass = ParsePass {
            next: WorktreeParses::default(),
            previous,
        };
        #[cfg(test)]
        {
            pass.next.parses = pass.previous.parses;
        }
        let result = self
            .run_pass(
                &mut pass,
                expanded,
                hide_gitignore,
                hide_hidden,
                repo_snapshots,
                sort,
            )
            .await;
        self.parses.store(worktree_id, pass.next);
        result
    }

    async fn run_pass(
        &self,
        pass: &mut ParsePass,
        expanded: &[ProjectEntryId],
        hide_gitignore: bool,
        hide_hidden: bool,
        repo_snapshots: &HashMap<RepositoryId, RepositorySnapshot>,
        sort: impl Fn(&mut Vec<GitEntry>),
    ) -> Result<(Vec<GitEntry>, SolutionLayouts), SharedString> {
        let solution_file = self.choice.solution_file.clone();
        let solution_path = RelPath::from_unix_str(&solution_file)
            .ok()
            .filter(|path| {
                self.snapshot
                    .entry_for_path(path)
                    .is_some_and(|entry| entry.is_file())
            })
            .ok_or_else(|| {
                SharedString::from(format!("{solution_file} is not in the folder any more"))
            })?;
        let solution_absolute = self.snapshot.abs_path().join(solution_path.as_std_path());
        let solution_stamp = self.stamp(&solution_absolute).await;
        let cached_solution = solution_stamp.and_then(|stamp| {
            pass.previous
                .solutions
                .get(&solution_absolute)
                .filter(|(cached, _)| *cached == stamp)
                .map(|(_, solution)| solution.clone())
        });
        let solution =
            match cached_solution {
                Some(solution) => solution,
                None => {
                    let text = self.fs.load(&solution_absolute).await.map_err(|error| {
                        SharedString::from(format!("could not read {solution_file}: {error}"))
                    })?;
                    #[cfg(test)]
                    {
                        pass.next.parses += 1;
                    }
                    Arc::new(Solution::parse(&solution_file, &text).map_err(|error| {
                        SharedString::from(format!("{solution_file}: {error:#}"))
                    })?)
                }
            };
        if let Some(stamp) = solution_stamp {
            pass.next
                .solutions
                .insert(solution_absolute, (stamp, solution.clone()));
        }

        let (mut candidates, root) = collect_candidates(
            &self.snapshot,
            &solution,
            repo_snapshots,
            hide_gitignore,
            hide_hidden,
        );
        sort(&mut candidates);

        let by_path: HashMap<String, Arc<RelPath>> = candidates
            .iter()
            .filter(|candidate| candidate.is_file())
            .map(|candidate| {
                (
                    lowercase(candidate.path.as_unix_str()),
                    candidate.path.clone(),
                )
            })
            .collect();
        let mut project_files = Vec::new();
        let mut dependencies = Vec::new();
        let mut outside_projects: HashSet<String> = HashSet::default();
        for project in solution.projects() {
            let normalized_path = normalized(&project.path);
            let wanted = lowercase(&normalized_path);
            let entry = by_path.get(&wanted).cloned();
            let loaded = match entry {
                Some(path) => {
                    let absolute = self.snapshot.abs_path().join(path.as_std_path());
                    self.load_project(&absolute, pass)
                        .await
                        .map_err(|error| log::warn!("{}: {error:#}", path.as_unix_str()))
                        .ok()
                }
                None if normalized_path.starts_with("../") => {
                    let absolute = util::paths::normalize_path(
                        &self.snapshot.abs_path().join(&normalized_path),
                    );
                    let exists = self
                        .fs
                        .metadata(&absolute)
                        .await
                        .log_err()
                        .flatten()
                        .is_some_and(|metadata| !metadata.is_dir);
                    if exists {
                        outside_projects.insert(normalized_path.clone());
                        self.load_project(&absolute, pass)
                            .await
                            .map_err(|error| log::warn!("{normalized_path}: {error:#}"))
                            .ok()
                    } else {
                        None
                    }
                }
                None => None,
            };
            let (project_file, project_dependencies) = loaded.unzip();
            project_files.push(project_file);
            dependencies.push(project_dependencies);
        }

        Ok(self.layout(
            &solution,
            &project_files,
            &dependencies,
            &outside_projects,
            candidates,
            root,
            expanded,
        ))
    }

    /// The stamp of a file, from the worktree snapshot when it has the file, else from the file
    /// system. `None` when the file is not there.
    async fn stamp(&self, absolute: &Path) -> Option<FileStamp> {
        let entry = absolute
            .strip_prefix(self.snapshot.abs_path())
            .ok()
            .and_then(|relative| RelPath::new(relative, PathStyle::local()).ok())
            .and_then(|relative| self.snapshot.entry_for_path(&relative))
            .filter(|entry| entry.is_file());
        if let Some(entry) = entry {
            return Some(FileStamp {
                mtime: entry.mtime,
                size: entry.size,
            });
        }
        let metadata = self.fs.metadata(absolute).await.log_err().flatten()?;
        (!metadata.is_dir).then_some(FileStamp {
            mtime: Some(metadata.mtime),
            size: metadata.len,
        })
    }

    /// The csproj and what its Dependencies node lists. The versions of packages the csproj
    /// leaves to central package management come from the nearest `Directory.Packages.props` up
    /// to the worktree root. The file is read again only when its stamp or that props file
    /// changed.
    async fn load_project(
        &self,
        absolute: &Path,
        pass: &mut ParsePass,
    ) -> anyhow::Result<(ProjectFile, ProjectDependencies)> {
        let stamp = self.stamp(absolute).await;
        let central = self.central_packages(absolute, pass).await;
        let cached = stamp.and_then(|stamp| {
            pass.previous
                .projects
                .get(absolute)
                .filter(|cached| {
                    cached.stamp == stamp
                        && match (&cached.central, &central) {
                            (None, None) => true,
                            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                            _ => false,
                        }
                })
                .cloned()
        });
        let project = match cached {
            Some(cached) => cached,
            None => {
                let text = self.fs.load(absolute).await?;
                let project_file = ProjectFile::parse(&text)?;
                let installed = installed_packages(&text, central.as_deref())
                    .map_err(|error| log::warn!("{}: {error:#}", absolute.display()))
                    .unwrap_or_default();
                let dependencies =
                    ProjectDependencies::new(&installed, &project_file.project_references);
                #[cfg(test)]
                {
                    pass.next.parses += 1;
                }
                CachedProject {
                    stamp: stamp.unwrap_or_default(),
                    central,
                    project_file,
                    dependencies,
                }
            }
        };
        let result = (project.project_file.clone(), project.dependencies.clone());
        if stamp.is_some() {
            pass.next.projects.insert(absolute.to_path_buf(), project);
        }
        Ok(result)
    }

    /// The nearest `Directory.Packages.props` MSBuild would pick for `project`. A file that does
    /// not parse ends the search with no central versions.
    async fn central_packages(
        &self,
        project: &Path,
        pass: &mut ParsePass,
    ) -> Option<Arc<CentralPackages>> {
        for candidate in central_props_candidates(project, self.snapshot.abs_path()) {
            if !pass.next.props.contains_key(&candidate) {
                let stamp = self.stamp(&candidate).await;
                let cached = stamp.and_then(|stamp| {
                    pass.previous
                        .props
                        .get(&candidate)
                        .filter(|(cached, _)| *cached == Some(stamp))
                        .map(|(_, props)| props.clone())
                });
                let loaded = match (stamp, cached) {
                    (None, _) => CentralProps::Absent,
                    (Some(_), Some(cached)) => cached,
                    (Some(_), None) => match self.fs.load(&candidate).await {
                        Err(_) => CentralProps::Absent,
                        Ok(text) => {
                            #[cfg(test)]
                            {
                                pass.next.parses += 1;
                            }
                            match CentralPackages::parse(&text) {
                                Ok(parsed) => CentralProps::Parsed(Arc::new(parsed)),
                                Err(error) => {
                                    log::warn!("{}: {error:#}", candidate.display());
                                    CentralProps::Unreadable
                                }
                            }
                        }
                    },
                };
                pass.next.props.insert(candidate.clone(), (stamp, loaded));
            }
            match pass.next.props.get(&candidate) {
                Some((_, CentralProps::Parsed(found))) => return Some(found.clone()),
                Some((_, CentralProps::Unreadable)) => return None,
                Some((_, CentralProps::Absent)) | None => {}
            }
        }
        None
    }

    fn layout(
        &self,
        solution: &Solution,
        project_files: &[Option<ProjectFile>],
        dependencies: &[Option<ProjectDependencies>],
        outside_projects: &HashSet<String>,
        candidates: Vec<GitEntry>,
        root: GitEntry,
        expanded: &[ProjectEntryId],
    ) -> (Vec<GitEntry>, SolutionLayouts) {
        let worktree_id = self.snapshot.id();
        let ids = SyntheticIds::new(worktree_id);
        let by_path: HashMap<String, usize> = candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| (lowercase(candidate.path.as_unix_str()), index))
            .collect();
        let candidate_at = |path: &str| {
            by_path
                .get(&lowercase(path))
                .and_then(|index| candidates.get(*index))
        };
        let tree_entries: Vec<TreeEntry<'_>> = candidates
            .iter()
            .map(|candidate| TreeEntry {
                path: candidate.path.as_unix_str(),
                kind: tree_kind(candidate.kind),
            })
            .collect();
        let is_expanded = |key: &RowKey| {
            let id = match key {
                RowKey::Folder { .. } if self.first_time => return true,
                RowKey::Folder { .. }
                | RowKey::Dependency { .. }
                | RowKey::Project {
                    directory: None, ..
                } => Some(ids.id_for(key)),
                RowKey::Project {
                    directory: Some(directory),
                    ..
                } => candidate_at(directory).map(|candidate| candidate.id),
                RowKey::Entry { path } => candidate_at(path).map(|candidate| candidate.id),
                RowKey::SolutionFile { .. } => None,
            };
            id.is_some_and(|id| expanded.binary_search(&id).is_ok())
        };
        let project_file_refs: Vec<Option<&ProjectFile>> =
            project_files.iter().map(Option::as_ref).collect();
        let dependency_refs: Vec<Option<&ProjectDependencies>> =
            dependencies.iter().map(Option::as_ref).collect();
        // A collapsed worktree root shows only its own row, as in the stock tree.
        let rows = if expanded.binary_search(&root.id).is_ok() {
            solution_tree_rows(
                solution,
                &project_file_refs,
                &dependency_refs,
                &|path| outside_projects.contains(path),
                &tree_entries,
                self.choice.files_mode,
                &is_expanded,
            )
        } else {
            Vec::new()
        };

        let mut project_names: HashMap<String, &str> = HashMap::default();
        for project in solution.projects() {
            project_names
                .entry(lowercase(&normalized(&project.path)))
                .or_insert(project.name.as_str());
        }

        let root_entry = root.entry.clone();
        let solution_file = self.snapshot.abs_path().join(&self.choice.solution_file);
        let mut project_positions: HashMap<String, usize> = HashMap::default();
        for (index, project) in solution.projects().into_iter().enumerate() {
            project_positions
                .entry(normalized(&project.path))
                .or_insert(index);
        }
        let is_present_project = |path: &str| {
            outside_projects.contains(path)
                || candidate_at(path).is_some_and(|candidate| candidate.is_file())
        };
        let is_test_project = |path: &str| {
            project_positions
                .get(path)
                .and_then(|index| project_files.get(*index))
                .and_then(Option::as_ref)
                .is_some_and(|project| project.is_test_project)
        };
        let mut layouts = SolutionLayouts::default();
        layouts.rows.insert(
            root.id,
            RowInfo {
                depth: 0,
                role: RowRole::Root {
                    solution_name: solution.name.clone().into(),
                    folder_name: self.snapshot.root_name_str().to_string().into(),
                },
                state: RowState::Normal,
                label: None,
                expandable: true,
                target: Some(BuildTarget::Solution(solution_file.clone())),
                test_projects: Vec::new(),
                entry: None,
            },
        );
        let mut stack = vec![root.id];
        let mut row_ids: HashSet<ProjectEntryId> = HashSet::default();
        row_ids.insert(root.id);
        let mut project_rows: Vec<(ProjectEntryId, ProjectEntryId)> = Vec::new();
        let mut entries = vec![root];
        for row in &rows {
            let fabricate = |kind: EntryKind| {
                fabricated_git_entry(&root_entry, ids.id_for(&row.key), kind, &row.key)
            };
            let (git_entry, role, label, is_virtual) = match &row.key {
                RowKey::Folder { path } => (
                    fabricate(EntryKind::Dir),
                    RowRole::Folder,
                    Some(file_name_of(path).to_string().into()),
                    true,
                ),
                RowKey::Project { path, directory } => {
                    let project_file = (row.state != RowState::Missing)
                        .then(|| candidate_at(path).map(|candidate| candidate.id))
                        .flatten();
                    let label: SharedString = project_names
                        .get(&lowercase(path))
                        .map_or_else(|| file_stem(path), |name| (*name).to_string())
                        .into();
                    let directory_entry = directory.as_deref().and_then(candidate_at).cloned();
                    let is_virtual = directory_entry.is_none();
                    if let Some(project_file) = project_file
                        && let Some(candidate) = directory_entry.as_ref()
                    {
                        project_rows.push((project_file, candidate.id));
                    }
                    (
                        directory_entry.unwrap_or_else(|| fabricate(EntryKind::Dir)),
                        RowRole::Project {
                            project_file,
                            file_name: file_name_of(path).to_string().into(),
                            directory_entry: !is_virtual,
                        },
                        Some(label),
                        is_virtual,
                    )
                }
                RowKey::Dependency { project, node } => {
                    let owner = util::paths::normalize_path(
                        &self.snapshot.abs_path().join(project.as_str()),
                    );
                    let (kind, role, label) = match node {
                        DependencyNode::Root => (
                            EntryKind::Dir,
                            DependencyRow::Dependencies { project: owner },
                            "Dependencies".to_string(),
                        ),
                        DependencyNode::Packages => (
                            EntryKind::Dir,
                            DependencyRow::Packages { project: owner },
                            "Packages".to_string(),
                        ),
                        DependencyNode::Projects => (
                            EntryKind::Dir,
                            DependencyRow::Projects,
                            "Projects".to_string(),
                        ),
                        DependencyNode::Package(id) => {
                            let version = project_positions
                                .get(project)
                                .and_then(|index| dependencies.get(*index))
                                .and_then(Option::as_ref)
                                .and_then(|listed| {
                                    listed.packages.iter().find(|package| &package.id == id)
                                })
                                .and_then(|package| package.version.clone());
                            (
                                EntryKind::File,
                                DependencyRow::Package {
                                    project: owner,
                                    id: SharedString::from(id.clone()),
                                    version: version.map(SharedString::from),
                                },
                                id.clone(),
                            )
                        }
                        DependencyNode::ProjectReference(reference) => {
                            let resolved = resolve_project_reference(project, reference);
                            let label = project_names
                                .get(&lowercase(&resolved))
                                .map_or_else(|| file_stem(reference), |name| (*name).to_string());
                            let project_file = util::paths::normalize_path(
                                &self.snapshot.abs_path().join(&resolved),
                            );
                            (
                                EntryKind::File,
                                DependencyRow::ProjectReference { project_file },
                                label,
                            )
                        }
                    };
                    (
                        fabricate(kind),
                        RowRole::Dependency(role),
                        Some(label.into()),
                        true,
                    )
                }
                RowKey::SolutionFile { path } => {
                    let present = (row.state != RowState::Missing)
                        .then(|| candidate_at(path).cloned())
                        .flatten();
                    let is_virtual = present.is_none();
                    (
                        present.unwrap_or_else(|| fabricate(EntryKind::File)),
                        RowRole::SolutionFile,
                        None,
                        is_virtual,
                    )
                }
                RowKey::Entry { path } => {
                    let Some(candidate) = candidate_at(path) else {
                        continue;
                    };
                    (candidate.clone(), RowRole::Entry, None, false)
                }
            };
            let id = git_entry.id;
            if !row_ids.insert(id) {
                log::error!("solution view: duplicate row for {:?}", row.key);
                continue;
            }
            if let RowRole::Project {
                project_file: Some(project_file),
                ..
            } = &role
                && is_virtual
            {
                project_rows.push((*project_file, id));
            }
            stack.truncate(row.depth.max(1));
            if let Some(parent) = stack.last() {
                layouts.parents.insert(id, *parent);
            }
            stack.push(id);
            if is_virtual {
                layouts.virtual_worktrees.insert(id, worktree_id);
            }
            if matches!(
                role,
                RowRole::Project {
                    directory_entry: true,
                    ..
                }
            ) {
                layouts.project_directories.insert(id);
            }
            let (target, test_projects, entry) = match &row.key {
                RowKey::Folder { path } => {
                    let projects: Vec<String> = solution
                        .projects_in_folder(path)
                        .into_iter()
                        .map(|project| normalized(&project.path))
                        .filter(|project| is_present_project(project))
                        .collect();
                    let test_projects: Vec<String> = projects
                        .iter()
                        .filter(|project| is_test_project(project))
                        .cloned()
                        .collect();
                    let target = (!projects.is_empty()).then(|| BuildTarget::Folder {
                        solution: solution_file.clone(),
                        projects,
                        name: file_name_of(path).to_string(),
                    });
                    let entry = SolutionEntry {
                        solution_file: solution_file.clone(),
                        path: path.to_string(),
                    };
                    (target, test_projects, Some(entry))
                }
                RowKey::Project { path, .. } => {
                    let present = row.state != RowState::Missing && is_present_project(path);
                    let target = present.then(|| {
                        BuildTarget::Project(util::paths::normalize_path(
                            &self.snapshot.abs_path().join(path.as_str()),
                        ))
                    });
                    let test_projects = if present && is_test_project(path) {
                        vec![path.clone()]
                    } else {
                        Vec::new()
                    };
                    let entry = SolutionEntry {
                        solution_file: solution_file.clone(),
                        path: path.clone(),
                    };
                    (target, test_projects, Some(entry))
                }
                RowKey::SolutionFile { path } => (
                    None,
                    Vec::new(),
                    Some(SolutionEntry {
                        solution_file: solution_file.clone(),
                        path: normalized(path),
                    }),
                ),
                RowKey::Entry { .. } | RowKey::Dependency { .. } => (None, Vec::new(), None),
            };
            layouts.rows.insert(
                id,
                RowInfo {
                    depth: row.depth,
                    role,
                    state: row.state,
                    label,
                    expandable: row.expanded.is_some(),
                    target,
                    test_projects,
                    entry,
                },
            );
            entries.push(git_entry);
        }
        for (project_file, project_row) in project_rows {
            if !row_ids.contains(&project_file) {
                layouts.stand_ins.insert(project_file, project_row);
            }
        }

        let keys = planned_project_keys(solution, &tree_entries);
        let mut walk = ChainWalk {
            worktree_id,
            ids: &ids,
            keys: &keys,
            next_project: 0,
            seen_files: HashSet::default(),
            chains: Vec::new(),
            folders: Vec::new(),
        };
        let present = |path: &str| candidate_at(path).is_some_and(|candidate| candidate.is_file());
        walk.visit(&solution.items, "", &mut Vec::new(), &present);
        layouts.ancestor_chains = walk.chains;
        if self.first_time {
            layouts.default_expanded = walk.folders;
        }
        layouts
            .active
            .push((worktree_id, self.choice.solution_file.clone()));
        (entries, layouts)
    }
}

fn file_stem(path: &str) -> String {
    let name = file_name_of(path);
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .to_string()
}

/// Walks the solution in document order and records, for every project directory and solution
/// item, the solution folders (and for a root-level project its own row) that must be expanded
/// to see it.
struct ChainWalk<'a> {
    worktree_id: WorktreeId,
    ids: &'a SyntheticIds,
    keys: &'a [RowKey],
    next_project: usize,
    seen_files: HashSet<String>,
    chains: Vec<AncestorChain>,
    folders: Vec<ProjectEntryId>,
}

impl ChainWalk<'_> {
    fn visit(
        &mut self,
        items: &[SolutionItem],
        folder_path: &str,
        chain: &mut Vec<ProjectEntryId>,
        present: &dyn Fn(&str) -> bool,
    ) {
        for item in items {
            match item {
                SolutionItem::Folder(folder) => {
                    let path = if folder_path.is_empty() {
                        folder.name.clone()
                    } else {
                        format!("{folder_path}/{}", folder.name)
                    };
                    let id = self.ids.id_for(&RowKey::Folder { path: path.clone() });
                    self.folders.push(id);
                    chain.push(id);
                    self.visit(&folder.items, &path, chain, present);
                    chain.pop();
                }
                SolutionItem::File(file) => {
                    let path = normalized(&file.path);
                    if present(&path) && self.seen_files.insert(lowercase(&path)) {
                        self.chains.push(AncestorChain {
                            worktree_id: self.worktree_id,
                            path: lowercase(&path),
                            rows: chain.clone(),
                        });
                    }
                }
                SolutionItem::Project(_) => {
                    let key = self.keys.get(self.next_project);
                    self.next_project += 1;
                    match key {
                        Some(RowKey::Project {
                            directory: Some(directory),
                            ..
                        }) => self.chains.push(AncestorChain {
                            worktree_id: self.worktree_id,
                            path: lowercase(directory),
                            rows: chain.clone(),
                        }),
                        Some(
                            key @ RowKey::Project {
                                path,
                                directory: None,
                            },
                        ) if directory_of(path).is_empty() && present(path) => {
                            let mut rows = chain.clone();
                            rows.push(self.ids.id_for(key));
                            self.chains.push(AncestorChain {
                                worktree_id: self.worktree_id,
                                path: String::new(),
                                rows,
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

impl SolutionLayouts {
    /// For every worktree `prepare` was called for: what the root toggle shows. Replaces any
    /// earlier value for the worktree.
    pub fn set_root(
        &mut self,
        worktree_id: WorktreeId,
        solution_files: Vec<String>,
        choice: Option<SolutionChoice>,
    ) {
        self.roots.insert(
            worktree_id,
            RootInfo {
                solution_files,
                choice,
                error: None,
            },
        );
    }

    /// A failed layout: keeps the message for the toggle's tooltip; the worktree stays stock.
    pub fn set_error(&mut self, worktree_id: WorktreeId, error: SharedString) {
        self.roots.entry(worktree_id).or_default().error = Some(error);
    }

    /// Merges the fragment `run` returned and marks its worktree active. The roots stay as
    /// `set_root` left them.
    pub fn extend(&mut self, fragment: SolutionLayouts) {
        self.rows.extend(fragment.rows);
        self.parents.extend(fragment.parents);
        self.project_directories
            .extend(fragment.project_directories);
        self.stand_ins.extend(fragment.stand_ins);
        self.ancestor_chains.extend(fragment.ancestor_chains);
        self.default_expanded.extend(fragment.default_expanded);
        self.virtual_worktrees.extend(fragment.virtual_worktrees);
        self.active.extend(fragment.active);
    }

    /// The "new file" editor row: inserted into `entries` after `parent_id` (a row of this
    /// layout) at depth parent+1, and recorded with that parent. False if the parent is not a row.
    pub fn insert_new_entry(
        &mut self,
        entries: &mut Vec<GitEntry>,
        parent_id: ProjectEntryId,
        entry: GitEntry,
    ) -> bool {
        let Some(parent_depth) = self.rows.get(&parent_id).map(|row| row.depth) else {
            return false;
        };
        let Some(position) = entries
            .iter()
            .position(|candidate| candidate.id == parent_id)
        else {
            return false;
        };
        let id = entry.id;
        entries.insert(position + 1, entry);
        self.rows.insert(
            id,
            RowInfo {
                depth: parent_depth + 1,
                role: RowRole::Entry,
                state: RowState::Normal,
                label: None,
                expandable: false,
                target: None,
                test_projects: Vec::new(),
                entry: None,
            },
        );
        self.parents.insert(id, parent_id);
        true
    }

    /// Solution folders to expand because this solution is shown for the first time in the
    /// session (empty otherwise).
    pub fn default_expanded(&self) -> &[ProjectEntryId] {
        &self.default_expanded
    }

    /// (worktree, solution file) of every worktree whose layout is active.
    pub fn active_solutions(&self) -> impl Iterator<Item = (WorktreeId, &str)> {
        self.active
            .iter()
            .map(|(worktree_id, file)| (*worktree_id, file.as_str()))
    }

    pub fn row(&self, entry_id: ProjectEntryId) -> Option<&RowInfo> {
        self.rows.get(&entry_id)
    }

    /// Folder, detached project or missing solution item: a row with no worktree entry.
    pub fn is_virtual(&self, entry_id: ProjectEntryId) -> bool {
        self.virtual_worktrees.contains_key(&entry_id)
    }

    /// A project row that is the real directory (the guards of rename, delete and the like).
    pub fn is_project_directory(&self, entry_id: ProjectEntryId) -> bool {
        self.project_directories.contains(&entry_id)
    }

    pub fn worktree_for_virtual(&self, entry_id: ProjectEntryId) -> Option<WorktreeId> {
        self.virtual_worktrees.get(&entry_id).copied()
    }

    pub fn any_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// The row above on screen: the nearest earlier row with depth one less, recorded when the
    /// layout was built. `None` for the root row and for rows outside a layout.
    pub fn visual_parent(&self, entry_id: ProjectEntryId) -> Option<ProjectEntryId> {
        self.parents.get(&entry_id).copied()
    }

    /// The project row to select instead of the csproj; `Some` only while the csproj has no row
    /// on screen.
    pub fn stand_in_for_project_file(
        &self,
        csproj_entry_id: ProjectEntryId,
    ) -> Option<ProjectEntryId> {
        self.stand_ins.get(&csproj_entry_id).copied()
    }

    /// Virtual rows to expand so the file at `path` is visible (solution folders and a
    /// root-level project's row), outermost first.
    pub fn virtual_ancestors(
        &self,
        worktree_id: WorktreeId,
        path: &RelPath,
    ) -> Vec<ProjectEntryId> {
        let lower = lowercase(path.as_unix_str());
        self.ancestor_chains
            .iter()
            .filter(|chain| {
                chain.worktree_id == worktree_id
                    && (chain.path.is_empty()
                        || lower == chain.path
                        || lower
                            .strip_prefix(&chain.path)
                            .is_some_and(|rest| rest.starts_with('/')))
            })
            .max_by_key(|chain| chain.path.len())
            .map(|chain| chain.rows.clone())
            .unwrap_or_default()
    }

    /// `Some` when the root has solution files or a stored choice (so the toggle exists in
    /// file-system mode and after a failed load); `None` otherwise.
    pub fn root_toggle(&self, worktree_id: WorktreeId) -> Option<RootToggle> {
        self.roots.get(&worktree_id).map(|root| RootToggle {
            solution_files: root.solution_files.clone(),
            choice: root.choice.clone(),
            error: root.error.clone(),
        })
    }
}

/// Called with the new choice: `None` is file-system mode.
pub type SelectChoice = Rc<dyn Fn(Option<SolutionChoice>, &mut Window, &mut App)>;

fn project_files_choice(solution_file: String) -> SolutionChoice {
    SolutionChoice {
        solution_file,
        files_mode: ProjectFilesMode::ProjectFiles,
    }
}

/// "File System" and one entry per solution file; the active choice is checked.
fn choice_menu(
    window: &mut Window,
    cx: &mut App,
    files: Vec<String>,
    chosen: Option<String>,
    files_mode: ProjectFilesMode,
    on_select: SelectChoice,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, move |mut menu, _, _| {
        menu = menu.toggleable_entry(
            "File System",
            chosen.is_none(),
            IconPosition::Start,
            None,
            {
                let on_select = on_select.clone();
                move |window, cx| on_select(None, window, cx)
            },
        );
        for file in files {
            let on_select = on_select.clone();
            let toggled = chosen.as_deref() == Some(file.as_str());
            menu = menu.toggleable_entry(
                file.clone(),
                toggled,
                IconPosition::Start,
                None,
                move |window, cx| {
                    on_select(
                        Some(SolutionChoice {
                            solution_file: file.clone(),
                            files_mode,
                        }),
                        window,
                        cx,
                    )
                },
            );
        }
        menu
    })
}

/// The tooltip of the root toggle: it names the mode a click switches to.
fn toggle_tooltip(toggle: &RootToggle) -> SharedString {
    match (&toggle.error, toggle.choice.is_some()) {
        (Some(error), _) => format!("Solution failed to load: {error}").into(),
        (None, true) => "Switch to file system view".into(),
        (None, false) => "Switch to solution view".into(),
    }
}

/// The button on the root row. `hover_group` makes it visible only while that group is hovered.
/// One solution file: a click switches between the two modes. Several: a click opens a menu with
/// "File System" and each file.
pub fn render_root_toggle(
    toggle: RootToggle,
    hover_group: Option<&'static str>,
    on_select: SelectChoice,
) -> AnyElement {
    let active = toggle.choice.is_some() && toggle.error.is_none();
    let tooltip = toggle_tooltip(&toggle);
    let button = IconButton::new("solution-toggle", IconName::FileTree)
        .icon_size(IconSize::Small)
        .when(active, |button| button.icon_color(Color::Accent))
        .when_some(hover_group, |button, group| button.visible_on_hover(group));

    if toggle.solution_files.len() > 1 {
        let files_mode = toggle
            .choice
            .as_ref()
            .map_or(ProjectFilesMode::ProjectFiles, |choice| choice.files_mode);
        let chosen = toggle
            .choice
            .as_ref()
            .filter(|_| active)
            .map(|choice| choice.solution_file.clone());
        let menu = PopoverMenu::new("solution-toggle-menu")
            .trigger_with_tooltip(button, Tooltip::text(tooltip))
            .menu(move |window, cx| {
                Some(choice_menu(
                    window,
                    cx,
                    toggle.solution_files.clone(),
                    chosen.clone(),
                    files_mode,
                    on_select.clone(),
                ))
            });
        return div()
            .debug_selector(|| "solution-toggle".into())
            .child(menu)
            .into_any_element();
    }

    let file = toggle.solution_files.into_iter().next();
    let was_chosen = toggle.choice.is_some();
    let button = button
        .toggle_state(active)
        .tooltip(Tooltip::text(tooltip))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let next = if was_chosen {
                None
            } else {
                file.clone().map(project_files_choice)
            };
            on_select(next, window, cx);
        });
    div()
        .debug_selector(|| "solution-toggle".into())
        .child(button)
        .into_any_element()
}

/// The two sub-modes, as entries of the root row's and a project row's context menu.
pub fn extend_context_menu(
    menu: ContextMenu,
    active: &SolutionChoice,
    on_select: SelectChoice,
) -> ContextMenu {
    let mut menu = menu;
    for (label, files_mode) in [
        ("Project Files", ProjectFilesMode::ProjectFiles),
        ("Show All Files", ProjectFilesMode::AllFiles),
    ] {
        let on_select = on_select.clone();
        let solution_file = active.solution_file.clone();
        menu = menu.toggleable_entry(
            label,
            active.files_mode == files_mode,
            IconPosition::Start,
            None,
            move |window, cx| {
                on_select(
                    Some(SolutionChoice {
                        solution_file: solution_file.clone(),
                        files_mode,
                    }),
                    window,
                    cx,
                )
            },
        );
    }
    menu.separator()
}

/// The root row's label: the solution name, then the folder name dimmed. The folder name gives
/// way first when the row is narrow, then the solution name is cut with an ellipsis.
pub fn root_label(
    solution_name: &str,
    folder_name: &str,
    solution_color: Color,
    bold: bool,
) -> AnyElement {
    h_flex()
        .gap_1()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .min_w_0()
                .flex_shrink_0()
                .max_w_full()
                .debug_selector(|| "root-label-solution".into())
                .child(
                    Label::new(solution_name.to_string())
                        .single_line()
                        .truncate()
                        .color(solution_color)
                        .when(bold, |label| label.weight(gpui::FontWeight::SEMIBOLD)),
                ),
        )
        .child(
            div()
                .min_w_0()
                .debug_selector(|| "root-label-folder".into())
                .child(
                    Label::new(folder_name.to_string())
                        .single_line()
                        .truncate()
                        .color(Color::Disabled)
                        .when(bold, |label| label.weight(gpui::FontWeight::SEMIBOLD)),
                ),
        )
        .into_any_element()
}

/// What a package row shows after the id: the version as a person reads it (`[7.2.2]` is shown
/// `7.2.2`) and whether it was written as a pin, range or floating version.
fn package_version_parts(version: Option<&str>) -> Option<(String, bool)> {
    let raw = version?;
    Some((
        display_version(raw),
        classify_requested_version(raw).is_pinned(),
    ))
}

fn package_tooltip(id: &str, version: Option<&str>) -> String {
    match version {
        None => id.to_string(),
        Some(raw) if classify_requested_version(raw).is_pinned() => {
            format!("{id} {} (pinned to {raw})", display_version(raw))
        }
        Some(raw) => format!("{id} {}", display_version(raw)),
    }
}

/// The label of a package row: the id, which gives way with an ellipsis when the row is narrow,
/// then the version, muted and always visible, then a pin mark for a pinned version. `version`
/// is the text the project declares. The tooltip carries the full "Id Version".
pub fn package_label(id: &str, version: Option<&str>, id_color: Color) -> AnyElement {
    let parts = package_version_parts(version);
    let pinned = parts.as_ref().is_some_and(|(_, pinned)| *pinned);
    let tooltip = package_tooltip(id, version);
    h_flex()
        .id(SharedString::from(format!("package-label-{id}")))
        .gap_1()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .tooltip(Tooltip::text(tooltip))
        .child(
            div()
                .min_w_0()
                .debug_selector(|| format!("package-label-id-{id}"))
                .child(
                    Label::new(id.to_string())
                        .single_line()
                        .truncate()
                        .color(id_color),
                ),
        )
        .when_some(parts, |this, (shown, _)| {
            this.child(
                div()
                    .flex_none()
                    .debug_selector(|| format!("package-label-version-{id}"))
                    .child(
                        Label::new(shown)
                            .single_line()
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
        })
        .when(pinned, |this| {
            this.child(
                div().flex_none().child(
                    Icon::new(IconName::Pin)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
            )
        })
        .into_any_element()
}

/// What a click on a package or project reference row does: a package opens the NuGet page for
/// its project, a reference opens the csproj it names. Other dependency rows do nothing.
pub fn activate_dependency(
    row: &DependencyRow,
    focus: bool,
    allow_preview: bool,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    match row {
        DependencyRow::Package { project, id, .. } => window.dispatch_action(
            Box::new(crate::nuget_page::ManageNugetPackages {
                project: Some(project.clone()),
                package: Some(id.to_string()),
            }),
            cx,
        ),
        DependencyRow::ProjectReference { project_file } => {
            let path = workspace
                .update(cx, |workspace, cx| {
                    workspace
                        .project()
                        .read(cx)
                        .project_path_for_absolute_path(project_file, cx)
                })
                .log_err()
                .flatten();
            match path {
                Some(path) => open_project_file(workspace, path, focus, allow_preview, window, cx),
                None => open_in_editor(workspace, project_file.clone(), window, cx),
            }
        }
        DependencyRow::Dependencies { .. }
        | DependencyRow::Packages { .. }
        | DependencyRow::Projects => {}
    }
}

fn open_in_editor(
    workspace: &WeakEntity<Workspace>,
    path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    workspace
        .update(cx, |workspace, cx| {
            workspace
                .open_abs_path(path, OpenOptions::default(), window, cx)
                .detach_and_log_err(cx);
        })
        .log_err();
}

/// The `.sln` or `.slnx` file of a root row that shows a solution.
pub fn root_solution_file(row: &RowInfo) -> Option<&Path> {
    match (&row.role, &row.target) {
        (RowRole::Root { .. }, Some(BuildTarget::Solution(solution_file)))
            if solution_file
                .extension()
                .is_some_and(|extension| extension == "sln" || extension == "slnx") =>
        {
            Some(solution_file)
        }
        _ => None,
    }
}

pub fn open_solution_file(
    workspace: &WeakEntity<Workspace>,
    solution_file: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    open_in_editor(workspace, solution_file, window, cx);
}

/// Opens `solution_file` with the cursor on the line that names `entry_path`; the file just opens
/// when no line does.
fn open_solution_at_entry(
    workspace: &WeakEntity<Workspace>,
    solution_file: PathBuf,
    entry_path: String,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(open) = workspace
        .update(cx, |workspace, cx| {
            workspace.open_abs_path(solution_file, OpenOptions::default(), window, cx)
        })
        .log_err()
    else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            let item = open.await?;
            let editor = cx
                .update(|_, cx| item.act_as::<Editor>(cx))?
                .context("expected an editor")?;
            editor.update_in(cx, |editor, window, cx| {
                let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                    return;
                };
                let text = buffer.read(cx).text();
                if let Some(line) = dotnet::entry_line(&text, &entry_path) {
                    editor.go_to_singleton_buffer_point(text::Point::new(line, 0), window, cx);
                }
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn test_entries(
    menu: ContextMenu,
    test_projects: &[String],
    with_debug: bool,
    workspace: &WeakEntity<Workspace>,
    target_path: Option<PathBuf>,
) -> ContextMenu {
    if test_projects.is_empty() {
        return menu;
    }
    let run = |debug: bool| {
        let workspace = workspace.clone();
        let test_projects = test_projects.to_vec();
        let target_path = target_path.clone();
        move |window: &mut Window, cx: &mut App| {
            workspace
                .update(cx, |workspace, cx| {
                    if let Some(target_path) = target_path.as_ref() {
                        let worktree_id = workspace
                            .project()
                            .read(cx)
                            .find_worktree(target_path, cx)
                            .map(|(worktree, _)| worktree.read(cx).id());
                        if let Some(worktree_id) = worktree_id {
                            workspace.project().update(cx, |project, cx| {
                                project.set_active_worktree(worktree_id, cx);
                            });
                        }
                    }
                    run_project_tests(workspace, &test_projects, debug, window, cx)
                })
                .log_err();
        }
    };
    let mut menu = menu.entry("Run Tests", None, run(false));
    if with_debug {
        menu = menu.entry("Debug Tests", None, run(true));
    }
    menu.separator()
}

fn target_root_path(target: Option<&BuildTarget>) -> Option<PathBuf> {
    match target? {
        BuildTarget::Solution(path) | BuildTarget::Project(path) => Some(path.clone()),
        BuildTarget::Folder { solution, .. } => Some(solution.clone()),
    }
}

/// Appends the entries of the build actions to the stock menu of a row that has a worktree
/// entry. The root row (target: a solution) gets the build group labelled "... Solution". A
/// project row gets the build group, Run Tests and Debug Tests when it is a test project, and
/// Open Project File. Any other row is returned unchanged.
pub fn extend_row_menu(
    menu: ContextMenu,
    row: &RowInfo,
    workspace: WeakEntity<Workspace>,
) -> ContextMenu {
    match (&row.role, &row.target) {
        (RowRole::Root { .. }, Some(target @ BuildTarget::Solution(solution_file))) => {
            let menu = build_menu_group(menu, target).separator();
            if root_solution_file(row).is_none() {
                return menu;
            }
            let folder_solution = solution_file.clone();
            menu.action(
                "New Project…",
                Box::new(crate::new_project::NewProject {
                    solution: Some(solution_file.clone()),
                    solution_folder: None,
                }),
            )
            .entry("New Solution Folder…", None, move |window, cx| {
                crate::solution_edit::new_solution_folder(
                    workspace.clone(),
                    folder_solution.clone(),
                    None,
                    window,
                    cx,
                )
            })
            .action(
                "Manage NuGet Packages…",
                Box::new(crate::nuget_page::ManageNugetPackages {
                    project: None,
                    package: None,
                }),
            )
            .separator()
        }
        (RowRole::Project { .. }, Some(target @ BuildTarget::Project(project_file))) => {
            let menu = build_menu_group(menu, target).separator();
            let menu = test_entries(
                menu,
                &row.test_projects,
                true,
                &workspace,
                target_root_path(row.target.as_ref()),
            );
            let project_file_for_open = project_file.clone();
            let workspace_for_open = workspace;
            let menu = menu
                .entry("Open Project File", None, move |window, cx| {
                    open_in_editor(
                        &workspace_for_open,
                        project_file_for_open.clone(),
                        window,
                        cx,
                    )
                })
                .action(
                    "Manage NuGet Packages…",
                    Box::new(crate::nuget_page::ManageNugetPackages {
                        project: Some(project_file.clone()),
                        package: None,
                    }),
                );
            menu.separator()
        }
        _ => menu,
    }
}

/// Whether `virtual_row_menu` adds any entry for the row: a solution folder with no project below
/// it has nothing to offer, and an empty menu would only take the focus.
pub fn has_virtual_row_menu(row: &RowInfo) -> bool {
    if row.state == RowState::Missing {
        return missing_path(row).is_some() || row.entry.is_some();
    }
    match (&row.role, &row.target) {
        (RowRole::Folder, target) => target.is_some() || row.entry.is_some(),
        (RowRole::Project { .. }, Some(BuildTarget::Project(_))) => true,
        (
            RowRole::Dependency(
                DependencyRow::Dependencies { .. } | DependencyRow::Packages { .. },
            ),
            _,
        ) => true,
        _ => false,
    }
}

/// The whole menu of a row that has no worktree entry. A solution folder: the build group, then
/// Run Tests when a test project is below it, then New Project. A project that is only a row (its directory has no
/// entry): the build group, the test entries, Open Project File, Reveal in Finder and Copy Path. A
/// missing project or solution item: Copy Path and Open Solution File at This Entry.
pub fn virtual_row_menu(
    menu: ContextMenu,
    row: &RowInfo,
    workspace: WeakEntity<Workspace>,
) -> ContextMenu {
    if row.state == RowState::Missing {
        let mut menu = menu;
        if let Some(path) = missing_path(row) {
            menu = menu.entry("Copy Path", None, move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    path.to_string_lossy().into_owned(),
                ));
            });
        }
        if let Some(entry) = row.entry.clone() {
            menu = menu.entry(
                "Open Solution File at This Entry",
                None,
                move |window, cx| {
                    open_solution_at_entry(
                        &workspace,
                        entry.solution_file.clone(),
                        entry.path.clone(),
                        window,
                        cx,
                    )
                },
            );
        }
        return menu;
    }
    match (&row.role, &row.target) {
        (RowRole::Folder, target) => {
            let menu = match target {
                Some(target) => {
                    let menu = build_menu_group(menu, target);
                    if row.test_projects.is_empty() {
                        menu
                    } else {
                        test_entries(
                            menu.separator(),
                            &row.test_projects,
                            false,
                            &workspace,
                            target_root_path(row.target.as_ref()),
                        )
                    }
                    .separator()
                }
                None => menu,
            };
            match &row.entry {
                Some(entry) => {
                    let solution_file = entry.solution_file.clone();
                    let folder = entry.path.clone();
                    menu.action(
                        "New Project…",
                        Box::new(crate::new_project::NewProject {
                            solution: Some(entry.solution_file.clone()),
                            solution_folder: Some(entry.path.clone()),
                        }),
                    )
                    .entry("New Solution Folder…", None, {
                        let workspace = workspace.clone();
                        let solution_file = solution_file.clone();
                        let folder = folder.clone();
                        move |window, cx| {
                            crate::solution_edit::new_solution_folder(
                                workspace.clone(),
                                solution_file.clone(),
                                Some(folder.clone()),
                                window,
                                cx,
                            )
                        }
                    })
                    .entry(
                        "Remove Solution Folder",
                        None,
                        move |window, cx| {
                            crate::solution_edit::remove_solution_folder(
                                workspace.clone(),
                                solution_file.clone(),
                                folder.clone(),
                                window,
                                cx,
                            )
                        },
                    )
                }
                None => menu,
            }
        }
        (RowRole::Dependency(DependencyRow::Dependencies { project }), _)
        | (RowRole::Dependency(DependencyRow::Packages { project }), _) => menu.action(
            "Manage NuGet Packages…",
            Box::new(crate::nuget_page::ManageNugetPackages {
                project: Some(project.clone()),
                package: None,
            }),
        ),
        (RowRole::Project { .. }, Some(target @ BuildTarget::Project(project_file))) => {
            let menu = build_menu_group(menu, target).separator();
            let menu = test_entries(
                menu,
                &row.test_projects,
                true,
                &workspace,
                target_root_path(row.target.as_ref()),
            );
            let open = project_file.clone();
            let reveal = project_file.clone();
            let copy = project_file.clone();
            let workspace_for_open = workspace;
            let menu = menu
                .action(
                    "Manage NuGet Packages…",
                    Box::new(crate::nuget_page::ManageNugetPackages {
                        project: Some(project_file.clone()),
                        package: None,
                    }),
                )
                .entry("Open Project File", None, move |window, cx| {
                    open_in_editor(&workspace_for_open, open.clone(), window, cx)
                });
            menu.separator()
                .entry(
                    ui::utils::reveal_in_file_manager_label(false),
                    None,
                    move |_, cx| cx.reveal_path(&reveal),
                )
                .entry("Copy Path", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        copy.to_string_lossy().into_owned(),
                    ));
                })
        }
        _ => menu,
    }
}

pub fn solution_icon(solution_file: &str, cx: &App) -> Option<SharedString> {
    FileIcons::get_icon(Path::new(solution_file), cx)
}

pub fn project_icon(project_file_name: &str, cx: &App) -> Option<SharedString> {
    FileIcons::get_icon(Path::new(project_file_name), cx)
}

/// Returns visible worktrees with the project's active worktree ordered first, followed by the
/// remaining visible worktrees without duplicates.
pub(crate) fn ordered_visible_worktrees(
    project: &Project,
    cx: &App,
) -> Vec<Entity<worktree::Worktree>> {
    let mut ordered = Vec::new();
    let active_id = project.active_worktree(cx).map(|worktree| {
        let id = worktree.read(cx).id();
        ordered.push(worktree);
        id
    });
    for worktree in project.visible_worktrees(cx) {
        if active_id != Some(worktree.read(cx).id()) {
            ordered.push(worktree);
        }
    }
    ordered
}

/// Returns the active visible worktree if it is a .NET directory, or the first visible .NET
/// worktree otherwise.
pub(crate) fn active_dotnet_worktree(
    project: &Project,
    cx: &App,
) -> Option<Entity<worktree::Worktree>> {
    ordered_visible_worktrees(project, cx)
        .into_iter()
        .find(|worktree| {
            let snapshot = worktree.read(cx).snapshot();
            dotnet::is_dotnet_directory(&root_file_names(&snapshot))
        })
}

/// Returns the active visible worktree (or first visible fallback) that has solution files.
pub(crate) fn active_solution_worktree(
    project: &Project,
    cx: &App,
) -> Option<(WorktreeId, Snapshot, Vec<String>)> {
    ordered_visible_worktrees(project, cx)
        .into_iter()
        .find_map(|worktree| {
            let worktree = worktree.read(cx);
            let snapshot = worktree.snapshot();
            let files: Vec<String> = find_solution_files(&root_file_names(&snapshot))
                .into_iter()
                .map(str::to_string)
                .collect();
            (!files.is_empty()).then(|| (worktree.id(), snapshot, files))
        })
}

/// The selected worktree and its solution files, or `None` when it has none: no other worktree
/// stands in for it. The first visible worktree counts as selected while none is.
pub(crate) fn selected_solution_worktree(
    project: &Project,
    cx: &App,
) -> Option<(WorktreeId, Snapshot, Vec<String>)> {
    let worktree = ordered_visible_worktrees(project, cx).into_iter().next()?;
    let worktree = worktree.read(cx);
    let snapshot = worktree.snapshot();
    let files: Vec<String> = find_solution_files(&root_file_names(&snapshot))
        .into_iter()
        .map(str::to_string)
        .collect();
    (!files.is_empty()).then(|| (worktree.id(), snapshot, files))
}

/// Opens a project file in the editor without going through the panel's `OpenedEntry` event.
pub fn open_project_file(
    workspace: &WeakEntity<Workspace>,
    path: ProjectPath,
    focus: bool,
    allow_preview: bool,
    window: &mut Window,
    cx: &mut App,
) {
    workspace
        .update(cx, |workspace, cx| {
            workspace
                .open_path_preview(path, None, focus, allow_preview, true, window, cx)
                .detach_and_prompt_err("Failed to open file", window, cx, |_, _, _| None);
        })
        .log_err();
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use util::{
        path,
        paths::{SortMode, SortOrder, compare_rel_paths_by},
    };

    // zed-dotnet-plan/design/fixtures/W2/VendorSmart.Core.Api.slnx (a copy of
    // zed-dotnet-target/VendorSmart.Core.Api.slnx)
    const REAL_SLNX: &str = include_str!("../fixtures/VendorSmart.Core.Api.slnx");

    // synthetic
    const SAMPLE_SLNX: &str = r#"<Solution>
  <Folder Name="/Apps/">
    <Project Path="src/App/App.csproj" />
  </Folder>
  <Folder Name="/Solution Items/">
    <File Path="README.md" />
  </Folder>
  <Project Path="src/Lib/Lib.csproj" />
  <Project Path="src/Gone/Gone.csproj" />
</Solution>"#;
    // synthetic
    const APP_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#;
    // synthetic
    const LIB_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><Compile Remove="Hidden.cs" /></ItemGroup>
</Project>"#;

    fn sample_tree() -> serde_json::Value {
        json!({
            ".gitignore": "bin/\nobj/\n",
            "Sample.slnx": SAMPLE_SLNX,
            "README.md": "readme",
            "docs": { "notes.txt": "notes" },
            "src": {
                "App": {
                    "App.csproj": APP_CSPROJ,
                    "Program.cs": "class Program {}",
                    "bin": { "Debug": { "App.dll": "binary" } },
                    "obj": { "project.assets.json": "{}" },
                },
                "Lib": {
                    "Lib.csproj": LIB_CSPROJ,
                    "Greeter.cs": "class Greeter {}",
                    "Hidden.cs": "class Hidden {}",
                    "Core": { "A.cs": "class A {}" },
                },
            },
        })
    }

    struct Harness {
        fs: Arc<FakeFs>,
        project: Entity<project::Project>,
        worktree_id: WorktreeId,
        snapshot: Snapshot,
        parses: ParseCache,
    }

    async fn harness(cx: &mut TestAppContext, root: &str, tree: serde_json::Value) -> Harness {
        cx.update(|cx| {
            workspace::AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root, tree).await;
        let project = project::Project::test(fs.clone(), [Path::new(root)], cx).await;
        cx.run_until_parked();
        let (worktree_id, snapshot) = project.read_with(cx, |project, cx| {
            let worktree = project
                .visible_worktrees(cx)
                .next()
                .expect("the project has a worktree")
                .read(cx);
            (worktree.id(), worktree.snapshot())
        });
        Harness {
            fs,
            project,
            worktree_id,
            snapshot,
            parses: ParseCache::default(),
        }
    }

    impl Harness {
        fn request(
            &self,
            solution_file: &str,
            files_mode: ProjectFilesMode,
            first_time: bool,
        ) -> LayoutRequest {
            LayoutRequest {
                snapshot: self.snapshot.clone(),
                fs: self.fs.clone(),
                choice: SolutionChoice {
                    solution_file: solution_file.to_string(),
                    files_mode,
                },
                first_time,
                parses: self.parses.clone(),
            }
        }

        fn refresh_snapshot(&mut self, cx: &mut TestAppContext) {
            cx.run_until_parked();
            self.snapshot = self.project.read_with(cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("the project has a worktree")
                    .read(cx)
                    .snapshot()
            });
        }

        fn entry_id(&self, path: &str) -> ProjectEntryId {
            self.snapshot
                .entry_for_path(RelPath::from_unix_str(path).expect("a relative path"))
                .unwrap_or_else(|| panic!("no entry for {path}"))
                .id
        }

        async fn run(
            &self,
            request: LayoutRequest,
            expanded: &[&str],
        ) -> Result<(Vec<GitEntry>, SolutionLayouts), SharedString> {
            let mut expanded: Vec<ProjectEntryId> =
                expanded.iter().map(|path| self.entry_id(path)).collect();
            expanded.extend(self.snapshot.root_entry().map(|entry| entry.id));
            self.run_with(request, expanded).await
        }

        async fn run_with(
            &self,
            request: LayoutRequest,
            mut expanded: Vec<ProjectEntryId>,
        ) -> Result<(Vec<GitEntry>, SolutionLayouts), SharedString> {
            expanded.sort();
            request
                .run(
                    &expanded,
                    false,
                    false,
                    &HashMap::default(),
                    sort_like_the_panel,
                )
                .await
        }
    }

    fn sort_like_the_panel(entries: &mut Vec<GitEntry>) {
        entries.sort_by(|left, right| {
            compare_rel_paths_by(
                (&left.path, left.is_file()),
                (&right.path, right.is_file()),
                SortMode::DirectoriesFirst,
                SortOrder::Default,
            )
        });
    }

    /// One line per entry: indentation by depth, the label, the arrow of a directory-like row
    /// that has expansion state and the state.
    fn describe(entries: &[GitEntry], layouts: &SolutionLayouts) -> Vec<String> {
        entries
            .iter()
            .map(|entry| {
                let row = layouts.row(entry.id).expect("every entry is a row");
                let name = match (&row.role, &row.label) {
                    (
                        RowRole::Root {
                            solution_name,
                            folder_name,
                        },
                        _,
                    ) => {
                        format!("{solution_name}  {folder_name}")
                    }
                    (_, Some(label)) => label.to_string(),
                    (_, None) => entry.path.file_name().unwrap_or_default().to_string(),
                };
                let state = match row.state {
                    RowState::Normal => "",
                    RowState::Muted => " (muted)",
                    RowState::Missing => " (missing)",
                    RowState::Outside => " (outside)",
                };
                format!("{}{name}{state}", "  ".repeat(row.depth))
            })
            .collect()
    }

    #[gpui::test]
    async fn an_unrelated_change_does_not_parse_the_project_files_again(cx: &mut TestAppContext) {
        let mut harness = harness(cx, path!("/g10"), sample_tree()).await;
        let expanded = ["src/App", "src/Lib", "src/Lib/Core"];
        harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &expanded,
            )
            .await
            .expect("the layout builds");
        let parsed = harness.parses.parse_count(harness.worktree_id);
        assert_eq!(parsed, 3, "the solution and the two present projects");

        harness
            .fs
            .insert_file(path!("/g10/src/Lib/Added.cs"), b"class Added {}".to_vec())
            .await;
        harness.refresh_snapshot(cx);
        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, false),
                &expanded,
            )
            .await
            .expect("the layout builds");

        assert!(
            describe(&entries, &layouts).contains(&"    Added.cs".to_string()),
            "{:?}",
            describe(&entries, &layouts)
        );
        assert_eq!(harness.parses.parse_count(harness.worktree_id), parsed);
    }

    #[gpui::test]
    async fn editing_a_project_file_parses_only_that_file(cx: &mut TestAppContext) {
        let mut harness = harness(cx, path!("/g11"), sample_tree()).await;
        let expanded = ["src/App", "src/Lib", "src/Lib/Core"];
        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &expanded,
            )
            .await
            .expect("the layout builds");
        assert!(!describe(&entries, &layouts).contains(&"    Hidden.cs".to_string()));
        let parsed = harness.parses.parse_count(harness.worktree_id);

        harness
            .fs
            .insert_file(
                path!("/g11/src/Lib/Lib.csproj"),
                APP_CSPROJ.as_bytes().to_vec(),
            )
            .await;
        harness.refresh_snapshot(cx);
        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, false),
                &expanded,
            )
            .await
            .expect("the layout builds");

        assert!(
            describe(&entries, &layouts).contains(&"    Hidden.cs".to_string()),
            "{:?}",
            describe(&entries, &layouts)
        );
        assert_eq!(harness.parses.parse_count(harness.worktree_id), parsed + 1);
    }

    #[gpui::test]
    async fn collapsed_root_lays_out_only_the_root_row(cx: &mut TestAppContext) {
        let harness = harness(cx, path!("/g1c"), sample_tree()).await;
        let request = || harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true);

        let (entries, layouts) = harness
            .run_with(request(), Vec::new())
            .await
            .expect("the layout builds");
        assert_eq!(describe(&entries, &layouts), ["Sample  g1c"]);

        let (entries, layouts) = harness
            .run(request(), &[])
            .await
            .expect("the layout builds");
        assert!(entries.len() > 1, "{:?}", describe(&entries, &layouts));
    }

    #[gpui::test]
    async fn layout_maps_rows_to_entries(cx: &mut TestAppContext) {
        let harness = harness(cx, path!("/g1"), sample_tree()).await;
        let bin = harness
            .snapshot
            .entry_for_path(RelPath::from_unix_str("src/App/bin").unwrap());
        assert!(
            bin.is_some_and(|entry| entry.is_ignored && entry.kind.is_unloaded()),
            "{bin:?}"
        );

        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &["src/App", "src/Lib", "src/Lib/Core"],
            )
            .await
            .expect("the layout builds");
        let (all_entries, all_layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::AllFiles, true),
                &["src/App", "src/Lib", "src/Lib/Core"],
            )
            .await
            .expect("the layout builds");

        assert_eq!(
            describe(&entries, &layouts),
            [
                "Sample  g1",
                "  Apps",
                "    App",
                "      Program.cs",
                "  Solution Items",
                "    README.md",
                "  Lib",
                "    Core",
                "      A.cs",
                "    Greeter.cs",
                "  Gone (missing)",
            ]
        );
        assert_eq!(
            describe(&all_entries, &all_layouts),
            [
                "Sample  g1",
                "  Apps",
                "    App",
                "      bin (muted)",
                "      obj (muted)",
                "      App.csproj (muted)",
                "      Program.cs",
                "  Solution Items",
                "    README.md",
                "  Lib",
                "    Core",
                "      A.cs",
                "    Greeter.cs",
                "    Hidden.cs (muted)",
                "    Lib.csproj (muted)",
                "  Gone (missing)",
            ]
        );
        for entries in [&entries, &all_entries] {
            assert_eq!(entries[0].path.as_unix_str(), "");
            let ids: HashSet<ProjectEntryId> = entries.iter().map(|entry| entry.id).collect();
            assert_eq!(ids.len(), entries.len(), "an id repeats");
        }
        let layouts = &layouts;
        let id_of = |label: &str| {
            entries
                .iter()
                .find(|entry| {
                    layouts
                        .row(entry.id)
                        .is_some_and(|row| row.label.as_deref() == Some(label))
                })
                .map(|entry| entry.id)
                .unwrap_or_else(|| panic!("no row {label}"))
        };
        for label in ["Apps", "Solution Items", "Gone"] {
            let id = id_of(label).to_usize();
            assert!(id & SYNTHETIC_BIT != 0, "{label} is not synthetic");
            assert_ne!(id, usize::MAX);
            assert!(layouts.is_virtual(ProjectEntryId::from_usize(id)));
        }
        assert_eq!(id_of("App"), harness.entry_id("src/App"));
        assert!(layouts.is_project_directory(id_of("App")));
        assert!(!layouts.is_virtual(id_of("App")));
        assert_eq!(
            layouts.row(id_of("Gone")).map(|row| row.state),
            Some(RowState::Missing)
        );
        assert_eq!(layouts.default_expanded().len(), 2);
    }

    #[gpui::test]
    async fn synthetic_ids_are_stable_distinct_and_per_worktree(_cx: &mut TestAppContext) {
        let solution = Solution::parse("VendorSmart.Core.Api.slnx", REAL_SLNX).unwrap();
        let mut keys: Vec<RowKey> = ["Common", "Legacy", "Modules", "Solution Items"]
            .iter()
            .map(|name| RowKey::Folder {
                path: name.to_string(),
            })
            .collect();
        keys.extend(solution.items.iter().filter_map(|item| match item {
            SolutionItem::Project(project) => Some(RowKey::Project {
                path: project.path.clone(),
                directory: None,
            }),
            _ => None,
        }));
        assert_eq!(keys.len(), 9);
        let worktree = WorktreeId::from_usize(1);

        let first = SyntheticIds::new(worktree);
        let ids: Vec<ProjectEntryId> = keys.iter().map(|key| first.id_for(key)).collect();
        let reversed = SyntheticIds::new(worktree);
        let mut reversed_ids: Vec<ProjectEntryId> =
            keys.iter().rev().map(|key| reversed.id_for(key)).collect();
        reversed_ids.reverse();
        let other_worktree = SyntheticIds::new(WorktreeId::from_usize(2));

        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), keys.len());
        assert_eq!(
            ids, reversed_ids,
            "an id depends on the key, not on the order"
        );
        assert_eq!(ids[0], first.id_for(&keys[0]));
        for (key, id) in keys.iter().zip(&ids) {
            assert!(id.to_usize() & SYNTHETIC_BIT != 0);
            assert_ne!(*id, ProjectEntryId::MAX);
            assert_ne!(other_worktree.id_for(key), *id);
        }
        let collision_free: HashSet<usize> =
            keys.iter().map(|key| hashed_id(worktree, key)).collect();
        assert_eq!(collision_free.len(), keys.len());
    }

    #[gpui::test]
    async fn colliding_keys_are_probed_to_distinct_ids(_cx: &mut TestAppContext) {
        // synthetic: a pre-filled `used` set stands in for a hash collision
        let worktree = WorktreeId::from_usize(1);
        let key = RowKey::Folder {
            path: "Common".into(),
        };
        let ids = SyntheticIds::new(worktree);
        let natural = hashed_id(worktree, &key);
        ids.used.borrow_mut().insert(natural);

        let probed = ids.id_for(&key).to_usize();

        assert_ne!(probed, natural);
        assert!(probed & SYNTHETIC_BIT != 0);
        assert_ne!(probed, usize::MAX);
        assert_eq!(ids.id_for(&key).to_usize(), probed);
    }

    #[gpui::test]
    async fn choice_round_trips_through_the_key_value_store(cx: &mut TestAppContext) {
        let worktree = WorktreeId::from_usize(7);
        let path = Path::new("/g3-round-trip");
        let choice = SolutionChoice {
            solution_file: "Beta.slnx".into(),
            files_mode: ProjectFilesMode::AllFiles,
        };
        let mut view = SolutionView::new();

        cx.update(|cx| view.set_choice(worktree, path, Some(choice.clone()), cx));
        cx.run_until_parked();
        let mut restored = SolutionView::new();
        cx.update(|cx| restored.restore(worktree, path, cx));
        assert_eq!(restored.choice(worktree), Some(&choice));

        cx.update(|cx| view.set_choice(worktree, path, None, cx));
        cx.run_until_parked();
        cx.update(|cx| restored.restore(worktree, path, cx));
        assert_eq!(restored.choice(worktree), None);

        let garbage_path = Path::new("/g3-garbage");
        for garbage in [
            "not json",
            "{\"solution\":1}",
            "{\"solution\":\"a.sln\",\"files\":\"some\"}",
        ] {
            let store = cx.update(|cx| KeyValueStore::global(cx));
            store
                .scoped(STORE_NAMESPACE)
                .write(store_key(garbage_path), garbage.to_string())
                .await
                .expect("the store accepts text");
            cx.update(|cx| restored.restore(worktree, garbage_path, cx));
            assert_eq!(restored.choice(worktree), None, "{garbage}");
        }
    }

    fn fs_of(harness: &Harness) -> Option<Arc<dyn Fs>> {
        Some(harness.fs.clone())
    }

    #[gpui::test]
    async fn prepare_lists_solution_files_without_a_choice(cx: &mut TestAppContext) {
        let single = harness(
            cx,
            path!("/g4-one"),
            json!({ "Sample.slnx": SAMPLE_SLNX, "a.txt": "" }),
        )
        .await;
        let several = harness(
            cx,
            path!("/g4-two"),
            json!({ "Beta.slnx": SAMPLE_SLNX, "alpha.sln": "", "notes.sln.bak": "", "dir.sln": { "x": "" } }),
        )
        .await;
        let none = harness(cx, path!("/g4-none"), json!({ "a.txt": "" })).await;
        let mut view = SolutionView::new();

        let (files, request) =
            view.prepare(single.worktree_id, &single.snapshot, fs_of(&single), false);
        assert_eq!(
            (files, request.is_some()),
            (vec!["Sample.slnx".to_string()], false)
        );

        let (files, request) = view.prepare(
            several.worktree_id,
            &several.snapshot,
            fs_of(&several),
            false,
        );
        assert_eq!(
            (files, request.is_some()),
            (
                vec!["alpha.sln".to_string(), "Beta.slnx".to_string()],
                false
            )
        );

        let (files, request) = view.prepare(none.worktree_id, &none.snapshot, fs_of(&none), false);
        assert_eq!((files, request.is_some()), (Vec::new(), false));

        // The three worktrees have distinct ids only through their roots; use one id with a choice.
        let id = single.worktree_id;
        view.choices.insert(
            id,
            SolutionChoice {
                solution_file: "Sample.slnx".into(),
                files_mode: ProjectFilesMode::ProjectFiles,
            },
        );
        let (files, request) = view.prepare(id, &single.snapshot, fs_of(&single), false);
        assert_eq!(files, ["Sample.slnx"]);
        assert!(request.is_some_and(|request| request.first_time));

        let remote = view.prepare(id, &single.snapshot, None, false);
        assert_eq!((remote.0, remote.1.is_some()), (Vec::new(), false));
        let hidden = view.prepare(id, &single.snapshot, fs_of(&single), true);
        assert_eq!((hidden.0, hidden.1.is_some()), (Vec::new(), false));

        view.mark_shown(id, "Sample.slnx");
        let (_, request) = view.prepare(id, &single.snapshot, fs_of(&single), false);
        assert!(request.is_some_and(|request| !request.first_time));
        view.mark_shown(id, "Other.slnx");
        view.choices.insert(
            id,
            SolutionChoice {
                solution_file: "Beta.slnx".into(),
                files_mode: ProjectFilesMode::ProjectFiles,
            },
        );
        let (_, request) = view.prepare(id, &single.snapshot, fs_of(&single), false);
        assert!(request.is_some_and(|request| request.first_time));
    }

    #[gpui::test]
    async fn malformed_solution_falls_back_with_an_error(cx: &mut TestAppContext) {
        let mut tree = sample_tree();
        tree["Broken.slnx"] = json!("<Solution><Folder");
        tree["src"]["Lib"]["Lib.csproj"] = json!("<Project Sdk=\"Microsoft.NET.Sdk\"");
        let harness = harness(cx, path!("/g5"), tree).await;

        let malformed = harness
            .run(
                harness.request("Broken.slnx", ProjectFilesMode::ProjectFiles, true),
                &[],
            )
            .await;
        let missing = harness
            .run(
                harness.request("Gone.slnx", ProjectFilesMode::ProjectFiles, true),
                &[],
            )
            .await;
        let lenient = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &["src/Lib"],
            )
            .await
            .expect("a malformed csproj does not fail the layout");

        let message = malformed.err().expect("a malformed solution fails");
        assert!(message.starts_with("Broken.slnx: "), "{message}");
        let message = missing.err().expect("a missing solution file fails");
        assert_eq!(message, "Gone.slnx is not in the folder any more");
        let (entries, layouts) = lenient;
        let lib: Vec<String> = describe(&entries, &layouts)
            .into_iter()
            .skip_while(|line| line != "  Lib")
            .take(6)
            .collect();
        assert_eq!(
            lib,
            [
                "  Lib",
                "    Core",
                "    Greeter.cs",
                "    Hidden.cs",
                "    Lib.csproj",
                "  Gone (missing)",
            ]
        );

        let mut layouts = SolutionLayouts::default();
        let choice = SolutionChoice {
            solution_file: "Broken.slnx".into(),
            files_mode: ProjectFilesMode::ProjectFiles,
        };
        layouts.set_root(
            harness.worktree_id,
            vec!["Broken.slnx".into()],
            Some(choice.clone()),
        );
        layouts.set_error(harness.worktree_id, "boom".into());
        let toggle = layouts
            .root_toggle(harness.worktree_id)
            .expect("a toggle exists");
        assert_eq!(toggle.choice, Some(choice));
        assert_eq!(toggle.error.as_deref(), Some("boom"));
        assert!(!layouts.any_active());
        assert_eq!(layouts.root_toggle(WorktreeId::from_usize(99)), None);
    }

    #[gpui::test]
    async fn first_time_run_default_expands_the_folders_once(cx: &mut TestAppContext) {
        let harness = harness(cx, path!("/g6"), sample_tree()).await;

        let (first_entries, first) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &[],
            )
            .await
            .expect("the layout builds");
        let (later_entries, later) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, false),
                &[],
            )
            .await
            .expect("the layout builds");

        assert_eq!(first.default_expanded().len(), 2);
        assert_eq!(
            describe(&first_entries, &first),
            [
                "Sample  g6",
                "  Apps",
                "    App",
                "  Solution Items",
                "    README.md",
                "  Lib",
                "  Gone (missing)",
            ]
        );
        assert!(later.default_expanded().is_empty());
        assert_eq!(
            describe(&later_entries, &later),
            [
                "Sample  g6",
                "  Apps",
                "  Solution Items",
                "  Lib",
                "  Gone (missing)"
            ]
        );
        assert_eq!(
            first.active_solutions().collect::<Vec<_>>(),
            [(harness.worktree_id, "Sample.slnx")]
        );
    }

    #[gpui::test]
    async fn new_entry_row_is_inserted_below_its_parent(cx: &mut TestAppContext) {
        let harness = harness(cx, path!("/g7"), sample_tree()).await;
        let (mut entries, mut layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &["src/Lib", "src/Lib/Core"],
            )
            .await
            .expect("the layout builds");
        let core = harness.entry_id("src/Lib/Core");
        let core_entry = entries
            .iter()
            .find(|entry| entry.id == core)
            .expect("Core is a row")
            .clone();
        let new_entry = GitEntry {
            entry: fabricated_entry(
                Some(&core_entry),
                ProjectEntryId::MAX,
                EntryKind::File,
                RelPath::from_unix_str("src/Lib/Core/\0")
                    .unwrap()
                    .into_arc(),
            ),
            git_summary: Default::default(),
        };

        assert!(layouts.insert_new_entry(&mut entries, core, new_entry.clone()));
        assert!(!layouts.insert_new_entry(
            &mut entries,
            ProjectEntryId::from_usize(123_456),
            new_entry
        ));

        let position = entries.iter().position(|entry| entry.id == core).unwrap();
        assert_eq!(entries[position + 1].id, ProjectEntryId::MAX);
        assert_eq!(
            layouts.row(ProjectEntryId::MAX).map(|row| row.depth),
            layouts.row(core).map(|row| row.depth + 1)
        );
        assert_eq!(layouts.visual_parent(ProjectEntryId::MAX), Some(core));
        assert_eq!(
            entries[position + 2].path.as_unix_str(),
            "src/Lib/Core/A.cs"
        );
    }

    #[gpui::test]
    async fn visual_parent_is_the_row_above_with_one_less_depth(cx: &mut TestAppContext) {
        let harness = harness(cx, path!("/g8"), sample_tree()).await;
        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &["src/App", "src/Lib"],
            )
            .await
            .expect("the layout builds");
        let id_of = |label: &str| {
            entries
                .iter()
                .find(|entry| {
                    layouts
                        .row(entry.id)
                        .is_some_and(|row| row.label.as_deref() == Some(label))
                        || entry.path.file_name() == Some(label)
                })
                .map(|entry| entry.id)
                .unwrap_or_else(|| panic!("no row {label}"))
        };
        let root = entries[0].id;

        assert_eq!(layouts.visual_parent(id_of("App")), Some(id_of("Apps")));
        assert_eq!(
            layouts.visual_parent(id_of("Program.cs")),
            Some(id_of("App"))
        );
        assert_eq!(
            layouts.visual_parent(id_of("Greeter.cs")),
            Some(id_of("Lib"))
        );
        assert_eq!(layouts.visual_parent(id_of("Apps")), Some(root));
        assert_eq!(layouts.visual_parent(id_of("Lib")), Some(root));
        assert_eq!(layouts.visual_parent(root), None);
        assert_ne!(
            layouts.visual_parent(id_of("App")),
            Some(harness.entry_id("src"))
        );
    }

    #[gpui::test]
    async fn the_stand_in_and_the_ancestor_chains_point_at_the_project_rows(
        cx: &mut TestAppContext,
    ) {
        let harness = harness(cx, path!("/g9"), sample_tree()).await;
        let (entries, layouts) = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::ProjectFiles, true),
                &["src/App", "src/Lib"],
            )
            .await
            .expect("the layout builds");
        let apps = entries
            .iter()
            .find(|entry| {
                layouts
                    .row(entry.id)
                    .is_some_and(|row| row.label.as_deref() == Some("Apps"))
            })
            .expect("Apps is a row")
            .id;
        let items = entries
            .iter()
            .find(|entry| {
                layouts
                    .row(entry.id)
                    .is_some_and(|row| row.label.as_deref() == Some("Solution Items"))
            })
            .expect("Solution Items is a row")
            .id;
        fn path(text: &str) -> &RelPath {
            RelPath::from_unix_str(text).unwrap()
        }

        assert_eq!(
            layouts.stand_in_for_project_file(harness.entry_id("src/App/App.csproj")),
            Some(harness.entry_id("src/App"))
        );
        assert_eq!(
            layouts.virtual_ancestors(harness.worktree_id, path("src/App/Program.cs")),
            [apps]
        );
        assert_eq!(
            layouts.virtual_ancestors(harness.worktree_id, path("README.md")),
            [items]
        );
        assert_eq!(
            layouts.virtual_ancestors(harness.worktree_id, path("src/Lib/Core/A.cs")),
            []
        );
        assert_eq!(
            layouts.virtual_ancestors(WorktreeId::from_usize(99), path("README.md")),
            []
        );

        let all_files = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::AllFiles, true),
                &["src/App"],
            )
            .await
            .expect("the layout builds")
            .1;
        assert_eq!(
            all_files.stand_in_for_project_file(harness.entry_id("src/App/App.csproj")),
            None,
            "the csproj has its own row in Show All Files while the project is expanded"
        );
        let collapsed = harness
            .run(
                harness.request("Sample.slnx", ProjectFilesMode::AllFiles, true),
                &[],
            )
            .await
            .expect("the layout builds")
            .1;
        assert_eq!(
            collapsed.stand_in_for_project_file(harness.entry_id("src/App/App.csproj")),
            Some(harness.entry_id("src/App"))
        );
    }

    fn recorded_choices() -> (SelectChoice, Rc<RefCell<Vec<Option<SolutionChoice>>>>) {
        let picked = Rc::new(RefCell::new(Vec::new()));
        let on_select: SelectChoice = Rc::new({
            let picked = picked.clone();
            move |choice, _, _| picked.borrow_mut().push(choice)
        });
        (on_select, picked)
    }

    #[gpui::test]
    async fn the_choice_menu_lists_file_system_then_each_solution(cx: &mut TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
        });
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let (on_select, picked) = recorded_choices();
        let menu = cx.update(|window, cx| {
            choice_menu(
                window,
                cx,
                vec!["alpha.sln".into(), "Beta.slnx".into()],
                Some("Beta.slnx".into()),
                ProjectFilesMode::AllFiles,
                on_select,
            )
        });

        for presses in 1..=3 {
            menu.update_in(cx, |menu, window, cx| {
                menu.select_first(&menu::SelectFirst, window, cx);
                for _ in 1..presses {
                    menu.select_next(&menu::SelectNext, window, cx);
                }
                menu.confirm(&menu::Confirm, window, cx);
            });
        }

        assert_eq!(
            *picked.borrow(),
            [
                None,
                Some(SolutionChoice {
                    solution_file: "alpha.sln".into(),
                    files_mode: ProjectFilesMode::AllFiles,
                }),
                Some(SolutionChoice {
                    solution_file: "Beta.slnx".into(),
                    files_mode: ProjectFilesMode::AllFiles,
                }),
            ]
        );
    }

    #[gpui::test]
    async fn the_sub_mode_entries_keep_the_active_solution(cx: &mut TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
        });
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let (on_select, picked) = recorded_choices();
        let active = SolutionChoice {
            solution_file: "Sln.slnx".into(),
            files_mode: ProjectFilesMode::ProjectFiles,
        };
        let menu = cx.update(|window, cx| {
            ContextMenu::build(window, cx, |menu, _, _| {
                extend_context_menu(menu, &active, on_select)
            })
        });

        for presses in 1..=2 {
            menu.update_in(cx, |menu, window, cx| {
                menu.select_first(&menu::SelectFirst, window, cx);
                for _ in 1..presses {
                    menu.select_next(&menu::SelectNext, window, cx);
                }
                menu.confirm(&menu::Confirm, window, cx);
            });
        }

        let modes: Vec<ProjectFilesMode> = picked
            .borrow()
            .iter()
            .filter_map(|choice| choice.as_ref().map(|choice| choice.files_mode))
            .collect();
        assert_eq!(
            modes,
            [ProjectFilesMode::ProjectFiles, ProjectFilesMode::AllFiles]
        );
        assert!(picked.borrow().iter().all(|choice| {
            choice
                .as_ref()
                .is_some_and(|choice| choice.solution_file == "Sln.slnx")
        }));
    }

    // R3.

    fn toggle(choice: Option<SolutionChoice>, error: Option<&str>) -> RootToggle {
        RootToggle {
            solution_files: vec!["Sample.slnx".to_string()],
            choice,
            error: error.map(|error| SharedString::from(error.to_string())),
        }
    }

    #[test]
    fn the_toggle_tooltip_names_the_mode_a_click_switches_to() {
        let chosen = SolutionChoice {
            solution_file: "Sample.slnx".to_string(),
            files_mode: ProjectFilesMode::ProjectFiles,
        };

        assert_eq!(
            toggle_tooltip(&toggle(Some(chosen.clone()), None)).as_ref(),
            "Switch to file system view"
        );
        assert_eq!(
            toggle_tooltip(&toggle(None, None)).as_ref(),
            "Switch to solution view"
        );
        assert_eq!(
            toggle_tooltip(&toggle(Some(chosen), Some("not valid XML"))).as_ref(),
            "Solution failed to load: not valid XML"
        );
    }

    fn row(state: RowState, entry: Option<SolutionEntry>) -> RowInfo {
        RowInfo {
            depth: 1,
            role: RowRole::SolutionFile,
            state,
            label: None,
            expandable: false,
            target: None,
            test_projects: Vec::new(),
            entry,
        }
    }

    #[test]
    fn a_missing_row_is_next_to_its_solution_file() {
        let entry = SolutionEntry {
            solution_file: PathBuf::from("/root/Sample.slnx"),
            path: "docs/missing.md".to_string(),
        };

        assert_eq!(
            missing_path(&row(RowState::Missing, Some(entry.clone()))),
            Some(PathBuf::from("/root/docs/missing.md"))
        );
        assert_eq!(missing_path(&row(RowState::Normal, Some(entry))), None);
        assert_eq!(missing_path(&row(RowState::Missing, None)), None);
    }

    #[test]
    fn a_missing_path_outside_the_folder_has_its_dotdot_folded_away() {
        // synthetic
        let entry = SolutionEntry {
            solution_file: PathBuf::from("/work/t1/Sample.slnx"),
            path: "../ext/Gone/Gone.csproj".to_string(),
        };

        assert_eq!(
            missing_path(&row(RowState::Missing, Some(entry))),
            Some(PathBuf::from("/work/ext/Gone/Gone.csproj"))
        );
    }

    #[test]
    fn a_package_shows_the_version_a_person_reads_and_marks_pins() {
        // synthetic versions, the spellings of `[7.2.2]` and `1.*` are the NuGet ones
        assert_eq!(package_version_parts(None), None);
        assert_eq!(
            package_version_parts(Some("13.0.1")),
            Some(("13.0.1".to_string(), false))
        );
        assert_eq!(
            package_version_parts(Some("[7.2.2]")),
            Some(("7.2.2".to_string(), true))
        );
        assert_eq!(
            package_version_parts(Some("1.*")),
            Some(("1.*".to_string(), true))
        );
    }

    #[test]
    fn the_package_tooltip_has_the_full_id_and_version_and_names_the_pin() {
        // synthetic
        assert_eq!(package_tooltip("Serilog", None), "Serilog");
        assert_eq!(package_tooltip("Serilog", Some("4.4.0")), "Serilog 4.4.0");
        assert_eq!(
            package_tooltip("FluentAssertions", Some("[7.2.2]")),
            "FluentAssertions 7.2.2 (pinned to [7.2.2])"
        );
    }
}
