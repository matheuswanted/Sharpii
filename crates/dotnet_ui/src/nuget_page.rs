use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use dotnet::{
    AddPackage, ChangeOutcome, DependencyGroup, Deprecation, InstalledPackage, NuGetVersion,
    PackageEntry, PackageSource, PackageUpdate, PackageUsage, ProjectPackages, RegistrationPage,
    ServiceIndex, VersionSource, VulnerabilityData, add_arguments, best_dependency_group,
    change_outcome, classify_requested_version, command_line, display_version, first_error_line,
    format_downloads, icon_url, is_newer, latest_version, merge_solution_packages,
    remove_arguments, restore_is_current, restored_version, severity_label, strip_readme_images,
    unused_central_versions, update_commands,
};
use editor::{Editor, EditorEvent};
use fs::Fs;
use futures::StreamExt as _;
use gpui::{
    Action, App, AsyncApp, AsyncWindowContext, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, ImageCache, ImageCacheError, ImageCacheItem, PromptLevel, RenderImage, Resource,
    StyledImage as _, Subscription, Task, UniformListScrollHandle, WeakEntity, uniform_list,
};
use http_client::HttpClient;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::Project;
use serde::Deserialize;
use ui::{
    Banner, Callout, Checkbox, Chip, CommonAnimationExt as _, ContextMenu, Divider, DropdownMenu,
    DropdownStyle, Severity, ToggleButtonGroup, ToggleButtonGroupSize, ToggleButtonGroupStyle,
    ToggleButtonSimple, ToggleState, Tooltip, WithScrollbar as _, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Toast, Workspace,
    item::{Item, ItemEvent},
    notifications::NotificationId,
};

use crate::{
    build_problems::{ToastAction, dismiss_toast, output_for_workspace, show_toast},
    nuget_client::{
        self, Cli, Loaded, PAGE_SIZE, ProjectInfo, RemoteDetails, Restored, load_deprecation,
        load_package_versions, load_registration_page, load_remote_details, load_service_index,
        load_vulnerability_data, read_assets, read_package_sources, search_nuget_org,
    },
    restore::roslyn_servers,
    solution_view::{active_solution_worktree, stored_solution_file},
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher, project_environment},
};

/// Opens the NuGet package manager for the active solution.
#[derive(
    Clone, Debug, Default, PartialEq, Deserialize, gpui::private::schemars::JsonSchema, Action,
)]
#[action(namespace = dotnet)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "gpui::private::schemars")]
pub struct ManageNugetPackages {
    /// The project file the scope selector starts on.
    ///
    /// Default: the whole solution.
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// The package the Installed tab selects and scrolls to.
    ///
    /// Default: none.
    #[serde(default)]
    pub package: Option<String>,
}

pub(crate) struct NuGetToast;
struct NuGetProgress;
pub(crate) struct NuGetResult;

const TRANSITIVE_HEADING: &str = "Transitive (vulnerable only)";
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_SHOWN_VERSIONS: usize = 100;
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);
const STALE_RESTORE_POLL: Duration = Duration::from_secs(2);
/// Package lookups on nuget.org that run at once.
const LOOKUPS: usize = 8;
/// `dotnet package search` processes that run at once, for packages nuget.org does not have.
const PRIVATE_LOOKUPS: usize = 3;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, action: &ManageNugetPackages, window, cx| {
            open(
                workspace,
                action.project.clone(),
                action.package.clone(),
                window,
                cx,
            );
        });
    })
    .detach();
}

fn open(
    workspace: &mut Workspace,
    project_file: Option<PathBuf>,
    package: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let found = project
        .read(cx)
        .is_local()
        .then(|| active_solution_worktree(project.read(cx), cx))
        .flatten()
        .map(|(_, snapshot, files)| (snapshot.abs_path().to_path_buf(), files));
    let solution_file = found.and_then(|(root, files)| {
        let chosen = stored_solution_file(&root, cx);
        dotnet::effective_solution(&files, chosen.as_deref()).map(|file| root.join(file))
    });
    let Some(solution_file) = solution_file else {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<NuGetToast>(),
                "No solution file found in this project, so there are no NuGet packages to manage.",
            )
            .autohide(),
            cx,
        );
        return;
    };
    let existing = workspace
        .items_of_type::<NuGetPage>(cx)
        .find(|page| page.read(cx).solution_file == solution_file);
    if let Some(existing) = existing {
        existing.update(cx, |page, cx| {
            if let Some(project_file) = project_file {
                page.set_scope(Scope::Project(project_file), cx);
            }
            if let Some(package) = package {
                page.select_package(package, cx);
            }
        });
        workspace.activate_item(&existing, true, true, window, cx);
        return;
    }
    let page = NuGetPage::new(workspace, solution_file, project_file, package, window, cx);
    workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tab {
    Installed,
    Browse,
    Updates,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Solution,
    Project(PathBuf),
}

/// A part of the background status. Each fills in marks on the rows as its answers arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// The latest version of each package: the Updates tab.
    Updates,
    /// What nuget.org says about vulnerable versions, and the restored packages of each project.
    Vulnerabilities,
    /// The registration leaf of each installed version.
    Deprecations,
}

const STAGES: [Stage; 3] = [Stage::Updates, Stage::Vulnerabilities, Stage::Deprecations];

impl Stage {
    fn index(self) -> usize {
        match self {
            Stage::Updates => 0,
            Stage::Vulnerabilities => 1,
            Stage::Deprecations => 2,
        }
    }

    fn failed_label(self) -> &'static str {
        match self {
            Stage::Updates => "Checking for updates failed",
            Stage::Vulnerabilities => "Checking for vulnerabilities failed",
            Stage::Deprecations => "Checking for deprecated packages failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckState {
    Pending,
    Running,
    Done,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RowSource {
    NugetOrg,
    /// A source that only the `dotnet` CLI can talk to.
    Cli(String),
    /// Read from the project files: the source is not known.
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SourceChoice {
    All,
    One(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub id: String,
    pub subtitle: String,
    pub projects_using: Option<usize>,
    pub versions_differ: bool,
    pub has_update: bool,
    pub severity: Option<String>,
    pub deprecated: bool,
    pub installed: bool,
    pub downloads: Option<u64>,
    pub verified: bool,
    pub source: RowSource,
    /// The raw version text of a pin (`[7.2.2]`, `[1.0,2.0)`, `1.*`).
    pub pinned: Option<String>,
    /// The raw version text when the subtitle shows it cleaned up (`8.4.0+build.694`).
    pub version_hint: Option<String>,
    /// A package of the restored set that no project asks for, listed because it is vulnerable.
    pub transitive: bool,
    /// The heading of the transitive group: not a package.
    pub header: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fetch {
    Fetching,
    Succeeded,
}

#[derive(Clone, Debug)]
pub(crate) struct BrowsePackage {
    pub id: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub authors: Vec<String>,
    pub downloads: Option<u64>,
    pub verified: bool,
    pub project_url: Option<String>,
    pub license_url: Option<String>,
    pub icon_url: Option<String>,
    pub vulnerabilities: Vec<dotnet::PackageVulnerability>,
    pub source: RowSource,
}

#[derive(Clone, Debug)]
struct SourceCursor {
    source: usize,
    skip: u32,
    exhausted: bool,
}

#[derive(Default)]
pub(crate) struct Browse {
    pub fetch: Option<Fetch>,
    pub packages: Vec<BrowsePackage>,
    pub errors: Vec<String>,
    cursors: Vec<SourceCursor>,
    /// A search is wanted before the package sources were read.
    waiting_for_sources: bool,
}

impl Browse {
    pub(crate) fn has_more(&self) -> bool {
        self.cursors.iter().any(|cursor| !cursor.exhausted)
    }
}

pub(crate) enum DetailState {
    Loading,
    Loaded,
    /// No source knows the package, or none can be asked.
    Unavailable,
    Failed(String),
}

pub(crate) enum Readme {
    None,
    Loading,
    Ready(Entity<Markdown>),
}

pub(crate) struct Details {
    pub id: String,
    pub source: RowSource,
    pub summary: Option<BrowsePackage>,
    pub state: DetailState,
    /// Newest first.
    pub versions: Vec<String>,
    /// The registration entry of the chosen version, once it is known: nothing else is kept.
    pub entries: Vec<PackageEntry>,
    /// Every registration page, each covering a range of versions: the one that holds a
    /// version is read again when that version is chosen.
    pub pages: Vec<RegistrationPage>,
    pub chosen: Option<String>,
    pub checked: BTreeSet<PathBuf>,
    pub framework: Option<String>,
    pub readme: Readme,
    /// What the details of the package say that the search did not.
    pub downloads: Option<u64>,
    pub verified: bool,
}

impl Details {
    pub(crate) fn chosen_entry(&self) -> Option<&PackageEntry> {
        let chosen = self.chosen.as_deref()?;
        self.entries.iter().find(|entry| entry.version == chosen)
    }

    /// Drops the entries of the versions that are not chosen: a page holds dozens, each with
    /// its description, tags and dependencies, and only one is shown.
    fn keep_chosen_entry(&mut self) {
        let chosen = self.chosen.as_deref();
        self.entries
            .retain(|entry| Some(entry.version.as_str()) == chosen);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Warning(String),
    /// A whole stage could not run: one banner each, with Retry.
    StageFailed(Stage, String),
    BrowseFailed(String),
}

impl Notice {
    pub(crate) fn text(&self) -> String {
        match self {
            Notice::Warning(text) => text.clone(),
            Notice::StageFailed(stage, message) => {
                format!("{}: {}.", stage.failed_label(), short_failure(message))
            }
            Notice::BrowseFailed(message) => format!("Could not search for packages: {message}"),
        }
    }

    /// What the tooltip of a banner shows when the banner says it shorter.
    pub(crate) fn full_text(&self) -> Option<String> {
        match self {
            Notice::StageFailed(stage, message) => {
                Some(format!("{}: {message}", stage.failed_label()))
            }
            Notice::Warning(_) | Notice::BrowseFailed(_) => None,
        }
    }
}

/// A failure as one short line: the first part of the chain with every address cut to its
/// host (`nuget.org` for any nuget.org host), then the innermost cause in parentheses.
/// "could not reach https://api.nuget.org/v3/index.json: error sending request ...: Connection
/// refused (os error 61)" becomes "could not reach nuget.org (connection refused)".
pub(crate) fn short_failure(message: &str) -> String {
    let mut parts = message.split(": ");
    let head = parts.next().map(hosts_for_addresses).unwrap_or_default();
    match parts.last() {
        Some(cause) => {
            let cause = cause
                .rfind(" (os error ")
                .map_or(cause, |end| &cause[..end])
                .trim();
            let mut characters = cause.chars();
            let cause: String = match characters.next() {
                Some(first) => first.to_lowercase().chain(characters).collect(),
                None => String::new(),
            };
            if cause.is_empty() {
                head
            } else {
                format!("{head} ({cause})")
            }
        }
        None => head,
    }
}

fn hosts_for_addresses(text: &str) -> String {
    text.split(' ')
        .map(|word| {
            let address = word.trim_matches(|character| matches!(character, '(' | ')' | ','));
            let host = address
                .starts_with("http")
                .then(|| url::Url::parse(address).ok())
                .flatten()
                .and_then(|address| address.host_str().map(str::to_string));
            match host {
                Some(host) if host == "nuget.org" || host.ends_with(".nuget.org") => {
                    word.replace(address, "nuget.org")
                }
                Some(host) => word.replace(address, &host),
                None => word.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A quiet line under the banners.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Note {
    /// Projects without a usable assets file (none, or restored for other packages than the project asks for): their
    /// transitive packages were not looked at.
    TransitiveUnchecked(usize),
    /// Package ids a lookup failed for, while the rest of the stage worked.
    LookupsFailed(Vec<String>),
}

impl Note {
    pub(crate) fn text(&self) -> String {
        match self {
            Note::TransitiveUnchecked(projects) => format!(
                "Transitive packages of {} were not checked (restore needed)",
                plural(*projects, "project", "projects")
            ),
            Note::LookupsFailed(ids) => {
                format!(
                    "{} could not be checked",
                    plural(ids.len(), "package", "packages")
                )
            }
        }
    }
}

/// Where the latest version of a package was learned.
#[derive(Clone, Debug)]
enum Latest {
    /// Every version nuget.org lists, oldest first.
    NugetOrg(Vec<String>),
    /// From `dotnet package search` on the other sources, for one setting of "Include prerelease".
    Private {
        prerelease: bool,
        versions: Vec<String>,
    },
    /// No configured source has the package.
    Unknown,
}

/// What the background status has learned. It is the page's cache: kept for the life of the page,
/// asked again only for what is missing, and emptied by Refresh.
#[derive(Default)]
struct Knowledge {
    /// By lower-case package id.
    latest: HashMap<String, Latest>,
    vulnerabilities: Option<VulnerabilityData>,
    /// By project file: what the last restore left, or `None` when there is no assets file.
    assets: BTreeMap<PathBuf, Option<Restored>>,
    /// By lower-case package id and version: the deprecation of that leaf, if it has one.
    deprecations: HashMap<(String, String), Option<Deprecation>>,
    /// Lower-case ids a lookup failed for.
    failed: BTreeSet<String>,
}

/// A vulnerable package that is in the restored set of projects but that none of them asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransitiveHit {
    pub id: String,
    pub version: String,
    pub severity: u8,
    pub projects: Vec<PathBuf>,
}

/// Everything a status run needs, so the stages can run on their own.
#[derive(Clone)]
struct StatusPlan {
    stages: BTreeSet<Stage>,
    http: Arc<dyn HttpClient>,
    fs: Arc<dyn Fs>,
    cli: Option<Cli>,
    /// `None` when nuget.org is not one of the sources.
    index: Option<ServiceIndex>,
    private_sources: Vec<String>,
    prerelease: bool,
    projects: Vec<PathBuf>,
}

/// What a project's assets file can be trusted for.
enum RestoreState<'a> {
    /// The assets were not read yet.
    Unknown,
    /// There is no assets file.
    Missing,
    /// The project asks for something else than the restore resolved.
    Stale,
    /// The project file cannot be read: it lists nothing, so nothing can be compared.
    Unreadable,
    Fresh(&'a Restored),
}

fn deprecation_key(id: &str, version: &NuGetVersion) -> (String, String) {
    (
        id.to_ascii_lowercase(),
        version.to_string().to_ascii_lowercase(),
    )
}

/// One `dotnet` invocation of a package change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub project: String,
    pub arguments: Vec<String>,
    /// What the step did, for the toast: "Serilog 4.0.0 was added to App". Empty for a restore.
    pub summary: String,
    /// The project files the step changes.
    pub files: Vec<PathBuf>,
}

struct Operation {
    killer: Option<futures::channel::mpsc::UnboundedSender<()>>,
    cancelled: bool,
    _task: Task<()>,
}

struct Removal {
    id: String,
    projects: Vec<PathBuf>,
}

/// Where the version of a package is managed centrally.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CentralInfo {
    /// The props file name, `Directory.Packages.props`.
    pub file: String,
    /// Raw, for example `[7.2.2]`.
    pub version: String,
    /// The projects of the solution that get their version from it.
    pub projects: usize,
}

/// How many decoded package icons the page keeps. A 512 by 512 icon is a megabyte once decoded,
/// and the list shows a screenful at a time.
pub(crate) const ICON_CACHE_LIMIT: usize = 40;

/// The decoded icons of the page, least recently used first. gpui's default image cache keeps
/// every image it ever decoded until the app exits; this one drops the oldest past
/// `ICON_CACHE_LIMIT` and all of them when the page is released.
pub(crate) struct IconCache {
    items: Vec<(u64, ImageCacheItem)>,
}

impl IconCache {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.on_release(|cache, cx| cache.drop_all(cx)).detach();
        Self { items: Vec::new() }
    }

    fn drop_all(&mut self, cx: &mut App) {
        for (_, item) in std::mem::take(&mut self.items) {
            if let Some(Ok(image)) = item.get() {
                cx.drop_image(image, None);
            }
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.drop_all(cx);
        cx.notify();
    }
}

#[cfg(test)]
impl IconCache {
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }
}

impl IconCache {
    /// The entry of `resource`, now the most recently used; the oldest ones past the limit are
    /// dropped from every window.
    pub(crate) fn entry(
        &mut self,
        resource: &Resource,
        window: &mut gpui::Window,
        cx: &mut App,
    ) -> &ImageCacheItem {
        let key = gpui::hash(resource);
        match self.items.iter().position(|(known, _)| *known == key) {
            Some(position) => {
                let used = self.items.remove(position);
                self.items.push(used);
            }
            None => {
                self.items.push((key, ImageCacheItem::new(resource, cx)));
                while self.items.len() > ICON_CACHE_LIMIT {
                    let (_, oldest) = self.items.remove(0);
                    if let Some(Ok(image)) = oldest.get() {
                        cx.drop_image(image, Some(window));
                    }
                }
            }
        }
        &self.items[self.items.len() - 1].1
    }
}

impl ImageCache for IconCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut gpui::Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.entry(resource, window, cx).use_image(window)
    }
}

/// "1 package", "3 packages".
pub(crate) fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub(crate) struct NuGetPage {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    http: Arc<dyn HttpClient>,
    pub(crate) solution_file: PathBuf,
    solution_directory: PathBuf,
    environment: futures::future::Shared<Task<HashMap<String, String>>>,
    pub(crate) query_editor: Entity<Editor>,
    pub(crate) tab: Tab,
    pub(crate) scope: Scope,
    pub(crate) include_prerelease: bool,
    load_error: Option<String>,
    pub(crate) loaded: Loaded,
    files_loaded: bool,
    reload_forced: bool,
    /// What the last read of the files found, to tell a real change from an event for nothing.
    files_fingerprint: String,
    files_task: Option<Task<()>>,
    reload_debounce: Option<Task<()>>,
    stale_restore_poll: Option<Task<()>>,
    /// A package to select as soon as the list has it.
    pending_select: Option<String>,
    pub(crate) stages: [CheckState; 3],
    knowledge: Knowledge,
    status_task: Option<Task<()>>,
    pub(crate) sources: Vec<PackageSource>,
    sources_loaded: bool,
    pub(crate) source_choice: SourceChoice,
    pub(crate) browse: Browse,
    browse_task: Option<Task<()>>,
    service_index: Option<ServiceIndex>,
    icons: HashMap<String, SharedString>,
    icon_cache: Entity<IconCache>,
    pub(crate) rows: Vec<Row>,
    pub(crate) selected: Option<usize>,
    pub(crate) details: Option<Details>,
    details_task: Option<Task<()>>,
    readme_task: Option<Task<()>>,
    registration_task: Option<Task<()>>,
    pub(crate) update_selection: BTreeSet<String>,
    operation: Option<Operation>,
    list_scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ItemEvent> for NuGetPage {}

impl Focusable for NuGetPage {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for NuGetPage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        match self.solution_file.file_stem() {
            Some(name) => format!("NuGet: {}", name.to_string_lossy()).into(),
            None => "NuGet".into(),
        }
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

fn is_nuget_org(source: &RowSource) -> bool {
    *source == RowSource::NugetOrg
}

fn major_of(version: &str) -> Option<u64> {
    version.split('.').next()?.parse().ok()
}

/// Stable versions newest first, then prereleases newest first when `include_prerelease`.
fn ordered_versions(versions: &[String], include_prerelease: bool) -> Vec<String> {
    let mut parsed: Vec<(NuGetVersion, &String)> = versions
        .iter()
        .filter_map(|text| {
            NuGetVersion::parse(text)
                .ok()
                .map(|version| (version, text))
        })
        .collect();
    parsed.sort_by(|left, right| right.0.cmp(&left.0));
    parsed.dedup_by(|left, right| left.0 == right.0);
    let (prerelease, stable): (Vec<_>, Vec<_>) = parsed
        .into_iter()
        .partition(|(version, _)| version.is_prerelease());
    stable
        .into_iter()
        .chain(prerelease.into_iter().filter(|_| include_prerelease))
        .map(|(_, text)| text.clone())
        .collect()
}

impl NuGetPage {
    pub(crate) fn new(
        workspace: &Workspace,
        solution_file: PathBuf,
        project_file: Option<PathBuf>,
        package: Option<String>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let fs = project.read(cx).fs().clone();
        let http = cx.http_client();
        let weak_workspace = workspace.weak_handle();
        cx.new(|cx| {
            let query_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Search packages...", window, cx);
                editor
            });
            let subscriptions = vec![
                cx.subscribe_in(
                    &query_editor,
                    window,
                    |this: &mut Self, _, event: &EditorEvent, _, cx| {
                        if let EditorEvent::BufferEdited = event {
                            this.on_query_edited(cx);
                        }
                    },
                ),
                cx.subscribe(&project, |this, project, event: &project::Event, cx| {
                    if let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event
                        && let Some(assets) =
                            this.changes_package_files(&project, *worktree_id, changes, cx)
                    {
                        this.schedule_reload(assets, cx);
                    }
                }),
                cx.on_release(|this, cx| {
                    dismiss_toast(
                        &this.workspace,
                        NotificationId::unique::<NuGetProgress>(),
                        cx,
                    );
                }),
            ];
            let solution_directory = solution_file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let environment = project_environment(&project, &solution_file, cx);
            let mut page = Self {
                workspace: weak_workspace,
                project,
                fs,
                http,
                solution_file,
                solution_directory,
                environment,
                query_editor,
                tab: Tab::Installed,
                scope: project_file.map_or(Scope::Solution, Scope::Project),
                include_prerelease: false,
                load_error: None,
                loaded: Loaded::default(),
                files_loaded: false,
                reload_forced: false,
                files_fingerprint: String::new(),
                files_task: None,
                reload_debounce: None,
                stale_restore_poll: None,
                pending_select: package,
                stages: [
                    CheckState::Pending,
                    CheckState::Pending,
                    CheckState::Pending,
                ],
                knowledge: Knowledge::default(),
                status_task: None,
                sources: Vec::new(),
                sources_loaded: false,
                source_choice: SourceChoice::All,
                browse: Browse::default(),
                browse_task: None,
                service_index: None,
                icons: HashMap::default(),
                icon_cache: cx.new(IconCache::new),
                rows: Vec::new(),
                selected: None,
                details: None,
                details_task: None,
                readme_task: None,
                registration_task: None,
                update_selection: BTreeSet::new(),
                operation: None,
                list_scroll: UniformListScrollHandle::new(),
                focus_handle: cx.focus_handle(),
                _subscriptions: subscriptions,
            };
            page.reload_files(true, cx);
            page
        })
    }

    pub(crate) fn query(&self, cx: &App) -> String {
        self.query_editor.read(cx).text(cx).trim().to_string()
    }

    fn in_scope(&self, project_path: &str) -> bool {
        match &self.scope {
            Scope::Solution => self
                .loaded
                .projects
                .iter()
                .any(|project| project.path.to_string_lossy() == project_path),
            Scope::Project(path) => path.to_string_lossy() == project_path,
        }
    }

    fn project_name(&self, path: &Path) -> String {
        self.loaded
            .projects
            .iter()
            .find(|project| project.path == path)
            .map(|project| project.name.clone())
            .unwrap_or_else(|| {
                path.file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }

    fn cli(&self, cx: &mut Context<Self>) -> Option<Task<Cli>> {
        let launcher = cx.try_global::<TestLauncher>().cloned()?;
        let environment = self.environment.clone();
        let directory = self.solution_directory.clone();
        Some(cx.spawn(async move |_, _| Cli {
            launcher,
            directory,
            environment: environment.await,
        }))
    }

    // ----- files ---------------------------------------------------------------------------

    /// Reads the files again. A read that finds the same files and sources as the last one
    /// changes nothing, unless `force`.
    pub(crate) fn reload_files(&mut self, force: bool, cx: &mut Context<Self>) {
        let fs = self.fs.clone();
        let solution_file = self.solution_file.clone();
        let directory = self.solution_directory.clone();
        self.files_task = Some(cx.spawn(async move |this, cx| {
            let (loaded, sources) = cx
                .background_spawn(async move {
                    let sources = read_package_sources(fs.as_ref(), &directory).await;
                    (
                        nuget_client::load_solution_files(fs, solution_file).await,
                        sources,
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                let fingerprint = format!(
                    "{sources:?}{:?}",
                    loaded.as_ref().map_err(|error| error.to_string())
                );
                if !force && this.files_loaded && this.files_fingerprint == fingerprint {
                    return;
                }
                this.files_fingerprint = fingerprint;
                this.sources = sources;
                this.sources_loaded = true;
                if this.browse.waiting_for_sources {
                    this.browse.waiting_for_sources = false;
                    this.fetch_browse(false, false, cx);
                }
                match loaded {
                    Ok(loaded) => {
                        this.load_error = None;
                        this.loaded = loaded;
                        this.files_loaded = true;
                        this.rebuild(cx);
                        this.start_status(&STAGES, cx);
                    }
                    Err(error) => {
                        this.load_error = Some(format!("{error:#}"));
                        cx.notify();
                    }
                }
            })
            .log_err();
        }));
    }

    /// The files whose change the page follows: projects, the solution, the central props file
    /// and NuGet.Config, and the assets file a restore writes. `Some(true)` when an assets file
    /// is among them: that is a change the files read do not show.
    fn changes_package_files(
        &self,
        project: &Entity<Project>,
        worktree_id: worktree::WorktreeId,
        changes: &worktree::UpdatedEntriesSet,
        cx: &App,
    ) -> Option<bool> {
        let worktree = project.read(cx).worktree_for_id(worktree_id, cx)?;
        let worktree = worktree.read(cx);
        let mut relevant = false;
        let mut assets = false;
        for (path, _, change) in changes.iter() {
            if *change == worktree::PathChange::Loaded {
                continue;
            }
            let absolute = worktree.absolutize(path);
            let Some(name) = absolute.file_name().map(|name| name.to_string_lossy()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let extension = lower.rsplit_once('.').map(|(_, extension)| extension);
            let is_nuget_config = lower == "nuget.config";
            if !is_nuget_config && !absolute.starts_with(&self.solution_directory) {
                continue;
            }
            if lower == "project.assets.json" {
                relevant = true;
                assets = true;
            } else if is_nuget_config
                || lower == "directory.packages.props"
                || matches!(
                    extension,
                    Some("csproj" | "fsproj" | "vbproj" | "sln" | "slnx")
                )
            {
                relevant = true;
            }
        }
        relevant.then_some(assets)
    }

    /// While the restore of a project is missing or stale, looks at the time of its assets file
    /// every few seconds and reads the files again when it changes. The file is in an ignored
    /// folder, so the worktree reports nothing when a restore outside the page writes it.
    fn poll_stale_restores(&mut self, cx: &mut Context<Self>) {
        let files: Vec<PathBuf> = self
            .loaded
            .projects
            .iter()
            .filter(|project| {
                matches!(
                    self.restore_state(project),
                    RestoreState::Missing | RestoreState::Stale
                )
            })
            .filter_map(|project| project.path.parent())
            .map(|directory| directory.join("obj").join("project.assets.json"))
            .collect();
        if files.is_empty() {
            self.stale_restore_poll = None;
            return;
        }
        let fs = self.fs.clone();
        self.stale_restore_poll = Some(cx.spawn(async move |this, cx| {
            let seen = nuget_client::modified_times(fs.as_ref(), &files).await;
            loop {
                cx.background_executor().timer(STALE_RESTORE_POLL).await;
                if nuget_client::modified_times(fs.as_ref(), &files).await != seen {
                    this.update(cx, |this, cx| this.schedule_reload(true, cx))
                        .log_err();
                    return;
                }
            }
        }));
    }

    fn schedule_reload(&mut self, force: bool, cx: &mut Context<Self>) {
        self.reload_forced |= force;
        self.reload_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELOAD_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                let force = std::mem::take(&mut this.reload_forced);
                this.reload_files(force, cx)
            })
            .log_err();
        }));
    }

    // ----- status checks -------------------------------------------------------------------

    /// Every package id of the solution's projects, once each (the spelling of the first).
    fn unique_ids(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.loaded
            .packages
            .iter()
            .flat_map(|packages| &packages.packages)
            .filter(|package| seen.insert(package.id.to_ascii_lowercase()))
            .map(|package| package.id.clone())
            .collect()
    }

    /// Asks for what the page does not know yet about the packages of the solution: the latest
    /// versions (nuget.org first, the other sources for what nuget.org does not have), the
    /// vulnerability data, and the deprecations. What is cached is not asked again, so a rerun
    /// after an edit only looks up the ids and versions that are new. Starting a run ends the
    /// one in flight.
    pub(crate) fn start_status(&mut self, stages: &[Stage], cx: &mut Context<Self>) {
        let mut run: BTreeSet<Stage> = stages.iter().copied().collect();
        if run.contains(&Stage::Updates) {
            run.insert(Stage::Deprecations);
        }
        if run.contains(&Stage::Deprecations)
            && matches!(self.stages[Stage::Updates.index()], CheckState::Failed(_))
        {
            run.insert(Stage::Updates);
        }
        for stage in &run {
            // A stage that was done stays visibly running, so the counts do not blink out
            // while an edit is looked up.
            self.stages[stage.index()] = match self.stages[stage.index()] {
                CheckState::Done | CheckState::Running => CheckState::Running,
                CheckState::Pending | CheckState::Failed(_) => CheckState::Pending,
            };
        }
        let cli = self.cli(cx);
        let use_nuget_org = self.nuget_org_is_a_source();
        let cached_index = self.service_index.clone();
        let plan = StatusPlan {
            stages: run.clone(),
            http: self.http.clone(),
            fs: self.fs.clone(),
            cli: None,
            index: None,
            private_sources: self
                .sources
                .iter()
                .filter(|source| !source.is_nuget_org)
                .map(|source| source.name.clone())
                .collect(),
            prerelease: self.include_prerelease,
            projects: self
                .loaded
                .projects
                .iter()
                .map(|project| project.path.clone())
                .collect(),
        };
        self.status_task = Some(cx.spawn(async move |this, cx| {
            let mut plan = plan;
            plan.cli = match cli {
                Some(cli) => Some(cli.await),
                None => None,
            };
            if use_nuget_org {
                let index = match cached_index {
                    Some(index) => Ok(index),
                    None => load_service_index(plan.http.clone()).await,
                };
                match index {
                    Ok(index) => {
                        plan.index = Some(index.clone());
                        this.update(cx, |this, _| this.service_index = Some(index))
                            .log_err();
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        this.update(cx, |this, cx| this.fail_stages(&run, message, cx))
                            .log_err();
                        return;
                    }
                }
            }
            let mut latest_cx = cx.clone();
            let mut vulnerability_cx = cx.clone();
            futures::join!(
                run_latest_stage(&this, &mut latest_cx, &plan),
                run_vulnerability_stage(&this, &mut vulnerability_cx, &plan),
            );
            run_deprecation_stage(&this, cx, &plan).await;
        }));
        cx.notify();
    }

    /// The answer to the service index failing: none of the stages can ask nuget.org anything.
    fn fail_stages(&mut self, run: &BTreeSet<Stage>, message: String, cx: &mut Context<Self>) {
        for stage in run {
            self.stages[stage.index()] = CheckState::Failed(message.clone());
        }
        cx.notify();
    }

    fn set_stage(&mut self, stage: Stage, state: CheckState, cx: &mut Context<Self>) {
        self.stages[stage.index()] = state;
        cx.notify();
    }

    /// The ids still to ask nuget.org about, and the ids to ask the other sources about.
    fn latest_work(&mut self, plan: &StatusPlan) -> (Vec<String>, Vec<String>) {
        let mut on_nuget_org = Vec::new();
        let mut elsewhere = Vec::new();
        for id in self.unique_ids() {
            let key = id.to_ascii_lowercase();
            self.knowledge.failed.remove(&key);
            match self.knowledge.latest.get(&key) {
                None if plan.index.is_some() => on_nuget_org.push(id),
                None => elsewhere.push(id),
                Some(Latest::Private { prerelease, .. }) if *prerelease != plan.prerelease => {
                    elsewhere.push(id)
                }
                Some(_) => {}
            }
        }
        (on_nuget_org, elsewhere)
    }

    /// Every package of the solution has an answer, or a failed lookup.
    fn latest_complete(&self) -> bool {
        self.unique_ids().iter().all(|id| {
            let key = id.to_ascii_lowercase();
            self.knowledge.latest.contains_key(&key) || self.knowledge.failed.contains(&key)
        })
    }

    /// The line next to the title while a stage runs: "Checking 66 packages…  41/66".
    pub(crate) fn progress_text(&self) -> Option<String> {
        if self.stages[Stage::Updates.index()] == CheckState::Running {
            let ids = self.unique_ids();
            let done = ids
                .iter()
                .filter(|id| {
                    let key = id.to_ascii_lowercase();
                    self.knowledge.latest.contains_key(&key) || self.knowledge.failed.contains(&key)
                })
                .count();
            if done < ids.len() {
                return Some(format!(
                    "Checking {}\u{2026}  {done}/{}",
                    plural(ids.len(), "package", "packages"),
                    ids.len()
                ));
            }
        }
        if self.stages[Stage::Vulnerabilities.index()] == CheckState::Running {
            return Some("Checking for vulnerabilities\u{2026}".to_string());
        }
        (self.stages[Stage::Deprecations.index()] == CheckState::Running)
            .then(|| "Checking for deprecated packages\u{2026}".to_string())
    }

    /// Central versions that no project of the solution uses.
    pub(crate) fn unused_central_count(&self) -> usize {
        let mut unused = 0;
        for (index, file) in self.loaded.central.iter().enumerate() {
            let users: Vec<ProjectPackages> = self
                .loaded
                .packages
                .iter()
                .filter(|packages| {
                    self.loaded.central_of.get(Path::new(&packages.project)) == Some(&index)
                })
                .cloned()
                .collect();
            unused += unused_central_versions(&file.packages, &users).len();
        }
        unused
    }

    pub(crate) fn notices(&self) -> Vec<Notice> {
        let mut notices = Vec::new();
        if let Some(error) = &self.load_error {
            notices.push(Notice::Warning(self.scrub_paths(error)));
        }
        notices.extend(
            self.loaded
                .warnings
                .iter()
                .map(|warning| Notice::Warning(self.scrub_paths(warning))),
        );
        for stage in STAGES {
            if let CheckState::Failed(message) = &self.stages[stage.index()] {
                notices.push(Notice::StageFailed(stage, self.scrub_paths(message)));
            }
        }
        if self.tab == Tab::Browse && !self.browse.errors.is_empty() {
            notices.push(Notice::BrowseFailed(self.browse.errors.join("; ")));
        }
        notices
    }

    /// The quiet lines under the banners.
    pub(crate) fn notes(&self) -> Vec<Note> {
        let mut notes = Vec::new();
        let unchecked = self.unchecked_projects().len();
        if unchecked > 0 {
            notes.push(Note::TransitiveUnchecked(unchecked));
        }
        if !self.knowledge.failed.is_empty() {
            notes.push(Note::LookupsFailed(
                self.knowledge.failed.iter().cloned().collect(),
            ));
        }
        notes
    }

    // ----- rows ----------------------------------------------------------------------------

    pub(crate) fn scoped_packages(&self) -> Vec<ProjectPackages> {
        self.loaded
            .packages
            .iter()
            .filter(|packages| self.in_scope(&packages.project))
            .cloned()
            .collect()
    }

    fn installed_usage(&self) -> Vec<PackageUsage> {
        merge_solution_packages(&self.scoped_packages())
    }

    /// The top-level packages of the scope whose version is known, with that version.
    fn references(&self) -> Vec<(&str, &str, NuGetVersion)> {
        self.loaded
            .packages
            .iter()
            .filter(|packages| self.in_scope(&packages.project))
            .flat_map(|packages| {
                packages.packages.iter().filter_map(|package| {
                    let current = restored_version(package.requested_version.as_deref()?)?;
                    Some((packages.project.as_str(), package.id.as_str(), current))
                })
            })
            .collect()
    }

    /// The newest version the sources have: nuget.org's list, or the other sources' answer for
    /// the current setting of "Include prerelease".
    pub(crate) fn latest_for(&self, id: &str) -> Option<String> {
        let versions = match self.knowledge.latest.get(&id.to_ascii_lowercase())? {
            Latest::NugetOrg(versions) => versions,
            Latest::Private {
                prerelease,
                versions,
            } if *prerelease == self.include_prerelease => versions,
            Latest::Private { .. } | Latest::Unknown => return None,
        };
        latest_version(versions, self.include_prerelease).map(str::to_string)
    }

    /// Each top-level package of the scope that is older than the latest version, to that
    /// version, once per project and id. The files are the only source of the current version.
    pub(crate) fn outdated_updates(&self) -> Vec<PackageUpdate> {
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut updates: Vec<PackageUpdate> = self
            .references()
            .into_iter()
            .filter_map(|(project, id, current)| {
                let latest = self.latest_for(id)?;
                (is_newer(&latest, &current.to_string())
                    && seen.insert((project.to_string(), id.to_ascii_lowercase())))
                .then(|| PackageUpdate {
                    project: project.to_string(),
                    id: id.to_string(),
                    version: latest,
                })
            })
            .collect();
        // Projects in the order of the solution, packages by id within each.
        let position = |project: &str| {
            self.loaded
                .packages
                .iter()
                .position(|packages| packages.project == project)
        };
        updates.sort_by_cached_key(|update| {
            (position(&update.project), update.id.to_ascii_lowercase())
        });
        updates
    }

    fn update_rows(&self) -> Vec<Row> {
        let mut by_id: BTreeMap<String, Vec<PackageUpdate>> = BTreeMap::new();
        for update in self.outdated_updates() {
            by_id
                .entry(update.id.to_ascii_lowercase())
                .or_default()
                .push(update);
        }
        by_id
            .into_values()
            .filter_map(|updates| {
                let first = updates.first()?;
                let currents: BTreeSet<String> = updates
                    .iter()
                    .filter_map(|update| {
                        self.requested_text(&update.project, &update.id)
                            .map(|text| display_version(&text))
                    })
                    .collect();
                let current = match currents.len() {
                    1 => currents.into_iter().next().unwrap_or_default(),
                    _ => "multiple versions".to_string(),
                };
                let pinned = updates
                    .iter()
                    .find_map(|update| self.pin_of(&update.project, &update.id));
                Some(Row {
                    id: first.id.clone(),
                    subtitle: format!("{current} \u{2192} {}", display_version(&first.version)),
                    projects_using: Some(updates.len()),
                    versions_differ: false,
                    has_update: true,
                    severity: self.severity_of(&first.id),
                    deprecated: self.is_deprecated(&first.id),
                    installed: true,
                    downloads: None,
                    verified: false,
                    source: RowSource::Local,
                    pinned,
                    version_hint: None,
                    transitive: false,
                    header: false,
                })
            })
            .collect()
    }

    /// The version text a project asks for: the project file, or the central props file.
    fn requested_text(&self, project: &str, id: &str) -> Option<String> {
        self.loaded
            .packages
            .iter()
            .filter(|packages| packages.project == project)
            .flat_map(|packages| &packages.packages)
            .find(|package| package.id.eq_ignore_ascii_case(id))
            .and_then(|package| package.requested_version.clone())
    }

    /// The raw text of a pin (`[7.2.2]`) when the project pins the package.
    fn pin_of(&self, project: &str, id: &str) -> Option<String> {
        self.requested_text(project, id)
            .filter(|text| classify_requested_version(text).is_pinned())
    }

    /// (severity 0 to 3, advisory url) of the advisories that hit an installed version of `id`
    /// in the scope.
    fn advisories_of(&self, id: &str) -> Vec<(u8, String)> {
        let Some(data) = &self.knowledge.vulnerabilities else {
            return Vec::new();
        };
        let mut found: Vec<(u8, String)> = Vec::new();
        for (_, known, current) in self.references() {
            if !known.eq_ignore_ascii_case(id) {
                continue;
            }
            for advisory in data.affecting(known, &current) {
                if !found.iter().any(|(_, url)| *url == advisory.url) {
                    found.push((advisory.severity, advisory.url));
                }
            }
        }
        found
    }

    fn severity_of(&self, id: &str) -> Option<String> {
        self.advisories_of(id)
            .into_iter()
            .map(|(severity, _)| severity)
            .max()
            .map(|severity| severity_label(severity).to_string())
    }

    fn deprecation_of(&self, id: &str) -> Option<&Deprecation> {
        self.references()
            .into_iter()
            .filter(|(_, known, _)| known.eq_ignore_ascii_case(id))
            .find_map(|(_, known, current)| {
                self.knowledge
                    .deprecations
                    .get(&deprecation_key(known, &current))
                    .and_then(Option::as_ref)
            })
    }

    fn is_deprecated(&self, id: &str) -> bool {
        self.deprecation_of(id).is_some()
    }

    /// What the assets file of a project can be trusted for: it is stale when the packages and
    /// versions it was restored for are not the ones the project asks for now.
    fn restore_state(&self, project: &ProjectInfo) -> RestoreState<'_> {
        if self.loaded.unreadable.contains(&project.path) {
            return RestoreState::Unreadable;
        }
        let restored = match self.knowledge.assets.get(&project.path) {
            None => return RestoreState::Unknown,
            Some(None) => return RestoreState::Missing,
            Some(Some(restored)) => restored,
        };
        let asked_for: Vec<InstalledPackage> = self
            .loaded
            .packages
            .iter()
            .filter(|packages| Path::new(&packages.project) == project.path)
            .flat_map(|packages| packages.packages.iter().cloned())
            .collect();
        if restore_is_current(Some(&restored.assets), &asked_for) {
            RestoreState::Fresh(restored)
        } else {
            RestoreState::Stale
        }
    }

    /// The projects of the scope whose restored packages cannot be used: there is no assets
    /// file, or it no longer matches the project.
    fn unchecked_projects(&self) -> Vec<String> {
        self.loaded
            .projects
            .iter()
            .filter(|project| self.in_scope(&project.path.to_string_lossy()))
            .filter(|project| {
                matches!(
                    self.restore_state(project),
                    RestoreState::Missing | RestoreState::Stale
                )
            })
            .map(|project| project.name.clone())
            .collect()
    }

    /// Lower-case ids whose advisories matter: what the projects ask for and what a usable
    /// restore resolved.
    fn vulnerability_ids(&self) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self
            .unique_ids()
            .iter()
            .map(|id| id.to_ascii_lowercase())
            .collect();
        for project in &self.loaded.projects {
            if let RestoreState::Fresh(restored) = self.restore_state(project) {
                ids.extend(
                    restored
                        .assets
                        .packages
                        .iter()
                        .map(|package| package.id.to_ascii_lowercase()),
                );
            }
        }
        ids
    }

    /// Vulnerable packages of the restored sets that no project of the scope asks for itself.
    pub(crate) fn transitive_hits(&self) -> Vec<TransitiveHit> {
        let Some(data) = &self.knowledge.vulnerabilities else {
            return Vec::new();
        };
        let mut hits: BTreeMap<(String, String), TransitiveHit> = BTreeMap::new();
        for project in &self.loaded.projects {
            if !self.in_scope(&project.path.to_string_lossy()) {
                continue;
            }
            let RestoreState::Fresh(restored) = self.restore_state(project) else {
                continue;
            };
            let direct: BTreeSet<String> = self
                .loaded
                .packages
                .iter()
                .filter(|packages| Path::new(&packages.project) == project.path)
                .flat_map(|packages| &packages.packages)
                .map(|package| package.id.to_ascii_lowercase())
                .collect();
            for package in &restored.assets.packages {
                let key = package.id.to_ascii_lowercase();
                if direct.contains(&key) {
                    continue;
                }
                let Ok(version) = NuGetVersion::parse(&package.version) else {
                    continue;
                };
                let severity = data
                    .affecting(&package.id, &version)
                    .into_iter()
                    .map(|advisory| advisory.severity)
                    .max();
                let Some(severity) = severity else {
                    continue;
                };
                let hit = hits
                    .entry((key, package.version.clone()))
                    .or_insert_with(|| TransitiveHit {
                        id: package.id.clone(),
                        version: package.version.clone(),
                        severity,
                        projects: Vec::new(),
                    });
                hit.projects.push(project.path.clone());
            }
        }
        hits.into_values().collect()
    }

    /// The (id, version) pairs of installed nuget.org packages whose deprecation is not known.
    fn deprecation_work(&self) -> Vec<(String, NuGetVersion)> {
        let mut seen = BTreeSet::new();
        let mut work = Vec::new();
        for packages in &self.loaded.packages {
            for package in &packages.packages {
                let Some(version) = package
                    .requested_version
                    .as_deref()
                    .and_then(restored_version)
                else {
                    continue;
                };
                let key = deprecation_key(&package.id, &version);
                let on_nuget_org =
                    matches!(self.knowledge.latest.get(&key.0), Some(Latest::NugetOrg(_)));
                if on_nuget_org
                    && !self.knowledge.deprecations.contains_key(&key)
                    && seen.insert(key)
                {
                    work.push((package.id.clone(), version));
                }
            }
        }
        work
    }

    pub(crate) fn rebuild(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx).to_ascii_lowercase();
        let selected_id = self.selected_row_id();
        let updates = self.outdated_updates();
        self.rows = match self.tab {
            Tab::Installed => {
                let mut rows: Vec<Row> = self
                    .installed_usage()
                    .into_iter()
                    .filter(|usage| {
                        query.is_empty() || usage.id.to_ascii_lowercase().contains(&query)
                    })
                    .map(|usage| {
                        let projects: BTreeSet<&str> = usage
                            .projects
                            .iter()
                            .map(|entry| entry.project.as_str())
                            .collect();
                        let version = usage
                            .projects
                            .first()
                            .and_then(|entry| entry.version.clone());
                        let pinned = usage
                            .projects
                            .iter()
                            .filter_map(|entry| entry.version.as_deref())
                            .find(|text| classify_requested_version(text).is_pinned())
                            .map(str::to_string);
                        let shown = version.as_deref().map(display_version);
                        let version_hint = version
                            .filter(|raw| !usage.versions_differ && Some(raw) != shown.as_ref());
                        Row {
                            subtitle: if usage.versions_differ {
                                "multiple versions".to_string()
                            } else {
                                shown.unwrap_or_else(|| "no version".to_string())
                            },
                            pinned,
                            version_hint,
                            transitive: false,
                            header: false,
                            projects_using: (self.scope == Scope::Solution)
                                .then_some(projects.len()),
                            versions_differ: usage.versions_differ,
                            has_update: updates
                                .iter()
                                .any(|update| update.id.eq_ignore_ascii_case(&usage.id)),
                            severity: self.severity_of(&usage.id),
                            deprecated: self.is_deprecated(&usage.id),
                            installed: true,
                            downloads: None,
                            verified: false,
                            source: RowSource::Local,
                            id: usage.id,
                        }
                    })
                    .collect();
                rows.extend(self.transitive_rows(&query));
                rows
            }
            Tab::Updates => self
                .update_rows()
                .into_iter()
                .filter(|row| query.is_empty() || row.id.to_ascii_lowercase().contains(&query))
                .collect(),
            Tab::Browse => {
                let installed = self.installed_usage();
                self.browse
                    .packages
                    .iter()
                    .map(|package| Row {
                        id: package.id.clone(),
                        subtitle: package
                            .version
                            .as_deref()
                            .map(display_version)
                            .unwrap_or_default(),
                        projects_using: None,
                        versions_differ: false,
                        has_update: false,
                        severity: package
                            .vulnerabilities
                            .first()
                            .and_then(|vulnerability| vulnerability.severity)
                            .map(|severity| severity_label(severity).to_string()),
                        deprecated: false,
                        installed: installed
                            .iter()
                            .any(|usage| usage.id.eq_ignore_ascii_case(&package.id)),
                        downloads: package.downloads,
                        verified: package.verified,
                        source: package.source.clone(),
                        pinned: None,
                        version_hint: package
                            .version
                            .clone()
                            .filter(|raw| display_version(raw) != *raw),
                        transitive: false,
                        header: false,
                    })
                    .collect()
            }
        };
        self.selected = selected_id.and_then(|id| {
            self.rows
                .iter()
                .position(|row| row.id.eq_ignore_ascii_case(&id))
        });
        self.update_selection.retain(|id| {
            self.rows
                .iter()
                .any(|row| row.id.to_ascii_lowercase() == *id && row.pinned.is_none())
        });
        self.apply_pending_select(cx);
        cx.notify();
    }

    /// The group under the installed packages: vulnerable packages nothing asks for directly.
    fn transitive_rows(&self, query: &str) -> Vec<Row> {
        let hits: Vec<TransitiveHit> = self
            .transitive_hits()
            .into_iter()
            .filter(|hit| query.is_empty() || hit.id.to_ascii_lowercase().contains(query))
            .collect();
        if hits.is_empty() {
            return Vec::new();
        }
        let row = |id: String, subtitle: String, severity: Option<String>, header: bool| Row {
            id,
            subtitle,
            projects_using: None,
            versions_differ: false,
            has_update: false,
            severity,
            deprecated: false,
            installed: true,
            downloads: None,
            verified: false,
            source: RowSource::Local,
            pinned: None,
            version_hint: None,
            transitive: !header,
            header,
        };
        let mut rows = vec![row(
            TRANSITIVE_HEADING.to_string(),
            String::new(),
            None,
            true,
        )];
        rows.extend(hits.into_iter().map(|hit| {
            let names: Vec<String> = hit
                .projects
                .iter()
                .map(|path| self.project_name(path))
                .collect();
            row(
                hit.id,
                format!(
                    "{} \u{b7} in {}",
                    display_version(&hit.version),
                    names.join(", ")
                ),
                Some(severity_label(hit.severity).to_string()),
                false,
            )
        }));
        rows
    }

    fn selected_row_id(&self) -> Option<String> {
        self.details.as_ref().map(|details| details.id.clone())
    }

    pub(crate) fn installed_count(&self) -> usize {
        self.installed_usage().len()
    }

    /// Every package has its latest version in: the stage finished, or is only asking again for
    /// what an edit changed.
    fn updates_ready(&self) -> bool {
        match self.stages[Stage::Updates.index()] {
            CheckState::Done => true,
            CheckState::Running => self.latest_complete(),
            CheckState::Pending | CheckState::Failed(_) => false,
        }
    }

    pub(crate) fn updates_count(&self) -> Option<usize> {
        self.updates_ready().then(|| self.update_rows().len())
    }

    /// The latest versions could not be asked for: how many updates there are is not known.
    pub(crate) fn updates_unknown(&self) -> bool {
        matches!(self.stages[Stage::Updates.index()], CheckState::Failed(_))
    }

    // ----- tab, scope, query ---------------------------------------------------------------

    pub(crate) fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.selected = None;
        self.details = None;
        self.details_task = None;
        self.readme_task = None;
        self.registration_task = None;
        if tab == Tab::Browse && self.browse.fetch.is_none() {
            self.fetch_browse(false, false, cx);
        }
        self.rebuild(cx);
    }

    pub(crate) fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.details = None;
        self.selected = None;
        self.rebuild(cx);
    }

    /// Selects a package of the Installed tab, now or as soon as the list has it, and scrolls it
    /// into view.
    pub(crate) fn select_package(&mut self, id: String, cx: &mut Context<Self>) {
        self.set_tab(Tab::Installed, cx);
        self.pending_select = Some(id);
        self.apply_pending_select(cx);
    }

    fn apply_pending_select(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.pending_select.clone() else {
            return;
        };
        if self.tab != Tab::Installed || !self.files_loaded {
            return;
        }
        self.pending_select = None;
        let position = self
            .rows
            .iter()
            .position(|row| !row.header && row.id.eq_ignore_ascii_case(&id));
        if let Some(index) = position {
            self.select_row(index, cx);
            self.list_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Center);
        }
    }

    fn on_query_edited(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            Tab::Browse => self.fetch_browse(false, true, cx),
            Tab::Installed | Tab::Updates => self.rebuild(cx),
        }
    }

    pub(crate) fn set_include_prerelease(&mut self, include: bool, cx: &mut Context<Self>) {
        if self.include_prerelease == include {
            return;
        }
        self.include_prerelease = include;
        self.start_status(&[Stage::Updates], cx);
        if self.tab == Tab::Browse {
            self.fetch_browse(false, false, cx);
        }
        cx.notify();
    }

    /// Reads everything again: the files, the sources, and every answer the page had cached.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.knowledge = Knowledge::default();
        self.service_index = None;
        self.icons.clear();
        self.icon_cache.update(cx, |cache, cx| cache.clear(cx));
        self.reload_files(true, cx);
        if self.tab == Tab::Browse {
            self.fetch_browse(false, false, cx);
        }
    }

    // ----- browse --------------------------------------------------------------------------

    fn selected_sources(&self) -> Vec<(usize, PackageSource)> {
        match self.source_choice {
            SourceChoice::All => self.sources.iter().cloned().enumerate().collect(),
            SourceChoice::One(index) => self
                .sources
                .get(index)
                .cloned()
                .map(|source| vec![(index, source)])
                .unwrap_or_default(),
        }
    }

    pub(crate) fn set_source_choice(&mut self, choice: SourceChoice, cx: &mut Context<Self>) {
        self.source_choice = choice;
        self.fetch_browse(false, false, cx);
    }

    /// Searches the selected sources. A new search replaces the one in flight; `more` asks for
    /// the next page of the current one.
    pub(crate) fn fetch_browse(&mut self, more: bool, debounce: bool, cx: &mut Context<Self>) {
        if !self.sources_loaded {
            self.browse.waiting_for_sources = true;
            self.browse.fetch = Some(Fetch::Fetching);
            cx.notify();
            return;
        }
        let query = self.query(cx);
        let sources = self.selected_sources();
        if !more {
            self.browse.packages.clear();
            self.browse.errors.clear();
            self.browse.cursors = sources
                .iter()
                .map(|(index, _)| SourceCursor {
                    source: *index,
                    skip: 0,
                    exhausted: false,
                })
                .collect();
            self.selected = None;
        }
        self.browse.fetch = Some(Fetch::Fetching);
        let cursors: Vec<SourceCursor> = self
            .browse
            .cursors
            .iter()
            .filter(|cursor| !cursor.exhausted)
            .cloned()
            .collect();
        let all_sources = self.sources.clone();
        let prerelease = self.include_prerelease;
        let http = self.http.clone();
        let cached_index = self.service_index.clone();
        let cli = self.cli(cx);
        let wait = debounce && !query.is_empty();
        self.rebuild(cx);
        self.browse_task = Some(cx.spawn(async move |this, cx| {
            if wait {
                cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            }
            let cli = match cli {
                Some(cli) => Some(cli.await),
                None => None,
            };
            let mut index = cached_index;
            let mut found: Vec<BrowsePackage> = Vec::new();
            let mut errors = Vec::new();
            let mut advanced: Vec<(usize, u32, bool)> = Vec::new();
            for cursor in cursors {
                let Some(source) = all_sources.get(cursor.source) else {
                    continue;
                };
                if source.is_nuget_org {
                    let result = async {
                        let known = match index.clone() {
                            Some(known) => known,
                            None => load_service_index(http.clone()).await?,
                        };
                        index = Some(known.clone());
                        search_nuget_org(
                            http.clone(),
                            known,
                            query.clone(),
                            cursor.skip,
                            prerelease,
                        )
                        .await
                    }
                    .await;
                    match result {
                        Ok(response) => {
                            let count = response.results.len() as u32;
                            found.extend(response.results.into_iter().map(|result| {
                                BrowsePackage {
                                    id: result.id,
                                    version: Some(result.version),
                                    description: result.description.or(result.summary),
                                    authors: result.authors,
                                    downloads: Some(result.total_downloads),
                                    verified: result.verified,
                                    project_url: result.project_url,
                                    license_url: result.license_url,
                                    icon_url: result.icon_url,
                                    vulnerabilities: result.vulnerabilities,
                                    source: RowSource::NugetOrg,
                                }
                            }));
                            advanced.push((cursor.source, count, count < PAGE_SIZE));
                        }
                        Err(error) => {
                            errors.push(format!("{}: {error:#}", source.name));
                            advanced.push((cursor.source, 0, true));
                        }
                    }
                } else if query.is_empty() {
                    advanced.push((cursor.source, 0, true));
                } else if let Some(cli) = &cli {
                    match cli
                        .search(&source.name, &query, cursor.skip, prerelease, cx)
                        .await
                    {
                        Ok(packages) => {
                            let count = packages.len() as u32;
                            found.extend(packages.into_iter().map(|package| {
                                BrowsePackage {
                                    id: package.id,
                                    version: package.latest_version.or(package.version),
                                    description: None,
                                    authors: package
                                        .owners
                                        .map(|owners| vec![owners])
                                        .unwrap_or_default(),
                                    downloads: package.total_downloads,
                                    verified: false,
                                    project_url: None,
                                    license_url: None,
                                    icon_url: None,
                                    vulnerabilities: Vec::new(),
                                    source: RowSource::Cli(source.name.clone()),
                                }
                            }));
                            advanced.push((cursor.source, count, count < PAGE_SIZE));
                        }
                        Err(error) => {
                            errors.push(format!("{}: {error:#}", source.name));
                            advanced.push((cursor.source, 0, true));
                        }
                    }
                } else {
                    errors.push(format!("{}: .NET support is not set up.", source.name));
                    advanced.push((cursor.source, 0, true));
                }
            }
            this.update(cx, |this, cx| {
                if index.is_some() {
                    this.service_index = index;
                }
                for (source, count, exhausted) in advanced {
                    if let Some(cursor) = this
                        .browse
                        .cursors
                        .iter_mut()
                        .find(|cursor| cursor.source == source)
                    {
                        cursor.skip += count;
                        cursor.exhausted = exhausted;
                    }
                }
                for package in found {
                    if let Some(url) = &package.icon_url {
                        this.icons
                            .insert(package.id.to_ascii_lowercase(), url.clone().into());
                    }
                    let known = this.browse.packages.iter().any(|existing| {
                        existing.id.eq_ignore_ascii_case(&package.id)
                            && existing.source == package.source
                    });
                    if !known {
                        this.browse.packages.push(package);
                    }
                }
                this.browse.errors.extend(errors);
                this.browse.fetch = Some(Fetch::Succeeded);
                this.rebuild(cx);
                if !more {
                    this.list_scroll
                        .scroll_to_item(0, gpui::ScrollStrategy::Top);
                }
            })
            .log_err();
        }));
    }

    // ----- details -------------------------------------------------------------------------

    pub(crate) fn select_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index).cloned().filter(|row| !row.header) else {
            return;
        };
        self.selected = Some(index);
        let summary = self
            .browse
            .packages
            .iter()
            .find(|package| {
                package.id.eq_ignore_ascii_case(&row.id) && package.source == row.source
            })
            .cloned();
        let transitive_projects: BTreeSet<PathBuf> = if row.transitive {
            self.transitive_hits()
                .into_iter()
                .filter(|hit| hit.id.eq_ignore_ascii_case(&row.id))
                .flat_map(|hit| hit.projects)
                .collect()
        } else {
            BTreeSet::new()
        };
        let checked: BTreeSet<PathBuf> = match &self.scope {
            _ if row.transitive => transitive_projects,
            Scope::Project(path) => BTreeSet::from([path.clone()]),
            Scope::Solution => self
                .loaded
                .packages
                .iter()
                .filter(|packages| {
                    packages
                        .packages
                        .iter()
                        .any(|package| package.id.eq_ignore_ascii_case(&row.id))
                })
                .map(|packages| PathBuf::from(&packages.project))
                .collect(),
        };
        self.details = Some(Details {
            id: row.id.clone(),
            source: row.source.clone(),
            summary,
            state: DetailState::Loading,
            versions: Vec::new(),
            entries: Vec::new(),
            pages: Vec::new(),
            chosen: None,
            checked,
            framework: None,
            readme: Readme::None,
            downloads: row.downloads,
            verified: row.verified,
        });
        self.readme_task = None;
        self.registration_task = None;
        self.load_details(row, cx);
        cx.notify();
    }

    fn nuget_org_is_a_source(&self) -> bool {
        self.sources.iter().any(|source| source.is_nuget_org)
    }

    fn load_details(&mut self, row: Row, cx: &mut Context<Self>) {
        let http = self.http.clone();
        let cached_index = self.service_index.clone();
        let use_nuget_org =
            !matches!(row.source, RowSource::Cli(_)) && self.nuget_org_is_a_source();
        let cli_sources: Vec<String> = match &row.source {
            RowSource::Cli(name) => vec![name.clone()],
            RowSource::Local => self
                .sources
                .iter()
                .filter(|source| !source.is_nuget_org)
                .map(|source| source.name.clone())
                .collect(),
            RowSource::NugetOrg => Vec::new(),
        };
        let cli = self.cli(cx);
        let prerelease = self.include_prerelease;
        let id = row.id;
        self.details_task = Some(cx.spawn(async move |this, cx| {
            let mut index = cached_index;
            let mut outcome: std::result::Result<Option<(RowSource, RemoteDetails)>, String> =
                Ok(None);
            let mut enrich: Option<BrowsePackage> = None;
            if use_nuget_org {
                let remote = async {
                    let known = match index.clone() {
                        Some(known) => known,
                        None => load_service_index(http.clone()).await?,
                    };
                    index = Some(known.clone());
                    let details =
                        load_remote_details(http.clone(), known.clone(), id.clone()).await?;
                    anyhow::Ok((known, details))
                }
                .await;
                match remote {
                    Ok((known, Some(details))) => {
                        outcome = Ok(Some((RowSource::NugetOrg, details)));
                        if let Ok(response) = search_nuget_org(
                            http.clone(),
                            known,
                            format!("packageid:{id}"),
                            0,
                            true,
                        )
                        .await
                        {
                            enrich = response
                                .results
                                .into_iter()
                                .find(|result| result.id.eq_ignore_ascii_case(&id))
                                .map(|result| BrowsePackage {
                                    id: result.id,
                                    version: Some(result.version),
                                    description: result.description.or(result.summary),
                                    authors: result.authors,
                                    downloads: Some(result.total_downloads),
                                    verified: result.verified,
                                    project_url: result.project_url,
                                    license_url: result.license_url,
                                    icon_url: result.icon_url,
                                    vulnerabilities: result.vulnerabilities,
                                    source: RowSource::NugetOrg,
                                });
                        }
                    }
                    Ok((_, None)) => {}
                    Err(error) => outcome = Err(format!("{error:#}")),
                }
            }
            if matches!(outcome, Ok(None))
                && let Some(cli) = cli
            {
                let cli = cli.await;
                for name in cli_sources {
                    match cli.versions(&name, &id, prerelease, cx).await {
                        Ok(versions) if !versions.is_empty() => {
                            outcome = Ok(Some((
                                RowSource::Cli(name),
                                RemoteDetails {
                                    versions,
                                    entries: Vec::new(),
                                    pages: Vec::new(),
                                },
                            )));
                            break;
                        }
                        Ok(_) => {}
                        Err(error) => log::warn!("package versions of {id}: {error:#}"),
                    }
                }
            }
            this.update(cx, |this, cx| {
                if index.is_some() {
                    this.service_index = index;
                }
                this.apply_details(&id, outcome, enrich, cx);
            })
            .log_err();
        }));
    }

    fn apply_details(
        &mut self,
        id: &str,
        outcome: std::result::Result<Option<(RowSource, RemoteDetails)>, String>,
        enrich: Option<BrowsePackage>,
        cx: &mut Context<Self>,
    ) {
        let Some(details) = self.details.as_mut().filter(|details| details.id == id) else {
            return;
        };
        match outcome {
            Ok(Some((source, remote))) => {
                details.source = source;
                details.versions = remote.versions;
                details.entries = remote.entries;
                details.pages = remote.pages;
                details.state = DetailState::Loaded;
                if let Some(enrich) = enrich {
                    details.downloads = enrich.downloads.or(details.downloads);
                    details.verified |= enrich.verified;
                    if details.summary.is_none() {
                        details.summary = Some(enrich);
                    }
                }
            }
            Ok(None) => details.state = DetailState::Unavailable,
            Err(message) => details.state = DetailState::Failed(message),
        }
        self.choose_default_version(cx);
    }

    pub(crate) fn visible_versions(&self) -> Vec<String> {
        let Some(details) = &self.details else {
            return Vec::new();
        };
        let mut versions = ordered_versions(&details.versions, self.include_prerelease);
        if versions.is_empty() {
            versions.extend(self.known_version(details));
        }
        versions.truncate(MAX_SHOWN_VERSIONS);
        versions
    }

    /// Without a version list: the latest the checks or the search know, else the installed one.
    fn known_version(&self, details: &Details) -> Option<String> {
        self.latest_for(&details.id)
            .or_else(|| {
                details
                    .summary
                    .as_ref()
                    .and_then(|summary| summary.version.clone())
            })
            .or_else(|| self.installed_version(&details.id, None))
    }

    fn installed_version(&self, id: &str, project: Option<&Path>) -> Option<String> {
        self.loaded
            .packages
            .iter()
            .filter(|packages| project.is_none_or(|path| Path::new(&packages.project) == path))
            .find_map(|packages| {
                packages
                    .packages
                    .iter()
                    .find(|package| package.id.eq_ignore_ascii_case(id))
                    .and_then(|package| package.requested_version.clone())
            })
    }

    fn choose_default_version(&mut self, cx: &mut Context<Self>) {
        let versions = self.visible_versions();
        let latest_for_update = self
            .details
            .as_ref()
            .filter(|_| self.tab == Tab::Updates)
            .and_then(|details| self.latest_for(&details.id));
        let central_version = self
            .details
            .as_ref()
            .filter(|_| self.tab != Tab::Updates)
            .and_then(|details| self.central_info(&details.id))
            .map(|info| display_version(&info.version));
        if let Some(details) = &mut self.details {
            details.chosen = latest_for_update
                .filter(|version| versions.contains(version) || versions.is_empty())
                .or(central_version)
                .or_else(|| versions.first().cloned());
            details.framework = None;
            details.keep_chosen_entry();
        }
        self.load_readme(cx);
        self.load_chosen_registration(cx);
        cx.notify();
    }

    pub(crate) fn choose_version(&mut self, version: String, cx: &mut Context<Self>) {
        if let Some(details) = &mut self.details {
            details.chosen = Some(version);
            details.framework = None;
            details.keep_chosen_entry();
        }
        self.load_readme(cx);
        self.load_chosen_registration(cx);
        cx.notify();
    }

    /// The details of a version come from its registration page; one that is not loaded yet is
    /// fetched now.
    fn load_chosen_registration(&mut self, cx: &mut Context<Self>) {
        self.registration_task = None;
        let Some(details) = &self.details else {
            return;
        };
        if details.chosen_entry().is_some() || !is_nuget_org(&details.source) {
            return;
        }
        let Some(version) = details
            .chosen
            .as_deref()
            .and_then(|chosen| NuGetVersion::parse(chosen).ok())
        else {
            return;
        };
        let Some(page) = details.pages.iter().find(|page| {
            matches!(
                (NuGetVersion::parse(&page.lower), NuGetVersion::parse(&page.upper)),
                (Ok(lower), Ok(upper)) if lower <= version && version <= upper
            )
        }) else {
            return;
        };
        let (url, id) = (page.url.clone(), details.id.clone());
        let http = self.http.clone();
        self.registration_task = Some(cx.spawn(async move |this, cx| {
            let entries = load_registration_page(http, url.clone()).await;
            this.update(cx, |this, cx| {
                let Some(details) = this.details.as_mut().filter(|details| details.id == id) else {
                    return;
                };
                match entries {
                    Ok(entries) => {
                        details.entries.extend(entries);
                        details.keep_chosen_entry();
                    }
                    Err(error) => log::warn!("registration page of {id}: {error:#}"),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn load_readme(&mut self, cx: &mut Context<Self>) {
        let Some(details) = &mut self.details else {
            return;
        };
        details.readme = Readme::None;
        self.readme_task = None;
        let (Some(version), Some(index)) = (details.chosen.clone(), self.service_index.clone())
        else {
            return;
        };
        if !is_nuget_org(&details.source) {
            return;
        }
        details.readme = Readme::Loading;
        let id = details.id.clone();
        let http = self.http.clone();
        let registry = self.project.read(cx).languages().clone();
        self.readme_task = Some(cx.spawn(async move |this, cx| {
            let text = nuget_client::load_readme(http, index, id.clone(), version.clone()).await;
            this.update(cx, |this, cx| {
                let Some(details) = this.details.as_mut().filter(|details| {
                    details.id == id && details.chosen.as_deref() == Some(&version)
                }) else {
                    return;
                };
                details.readme = match text {
                    Ok(Some(text)) if !strip_readme_images(&text).trim().is_empty() => {
                        let text = strip_readme_images(&text);
                        Readme::Ready(
                            cx.new(|cx| Markdown::new(text.into(), Some(registry), None, cx)),
                        )
                    }
                    Ok(_) => Readme::None,
                    Err(error) => {
                        log::warn!("readme of {id}: {error:#}");
                        Readme::None
                    }
                };
                cx.notify();
            })
            .log_err();
        }));
    }

    pub(crate) fn toggle_checked(&mut self, project: PathBuf, cx: &mut Context<Self>) {
        if let Some(details) = &mut self.details
            && !details.checked.remove(&project)
        {
            details.checked.insert(project);
        }
        cx.notify();
    }

    pub(crate) fn dependency_groups(&self) -> Vec<DependencyGroup> {
        self.details
            .as_ref()
            .and_then(Details::chosen_entry)
            .map(|entry| entry.dependency_groups.clone())
            .unwrap_or_default()
    }

    fn project_framework(&self) -> String {
        let candidates: Vec<&ProjectInfo> = match &self.scope {
            Scope::Project(path) => self
                .loaded
                .projects
                .iter()
                .filter(|project| &project.path == path)
                .collect(),
            Scope::Solution => self.loaded.projects.iter().collect(),
        };
        candidates
            .iter()
            .find_map(|project| project.target_frameworks.first().cloned())
            .unwrap_or_default()
    }

    pub(crate) fn shown_dependency_group(&self) -> Option<DependencyGroup> {
        let groups = self.dependency_groups();
        let details = self.details.as_ref()?;
        if let Some(framework) = &details.framework
            && let Some(group) = groups
                .iter()
                .find(|group| group.target_framework.as_deref().unwrap_or("Any") == framework)
        {
            return Some(group.clone());
        }
        best_dependency_group(&groups, &self.project_framework()).cloned()
    }

    // ----- plans ---------------------------------------------------------------------------

    fn checked_with_state(&self, installed: bool) -> Vec<PathBuf> {
        let Some(details) = &self.details else {
            return Vec::new();
        };
        details
            .checked
            .iter()
            .filter(|path| {
                let current = self.installed_version(&details.id, Some(path));
                match (installed, current) {
                    (false, None) => true,
                    (true, Some(current)) => details
                        .chosen
                        .as_deref()
                        .is_some_and(|chosen| display_version(chosen) != display_version(&current)),
                    _ => false,
                }
            })
            .cloned()
            .collect()
    }

    pub(crate) fn removable_projects(&self) -> Vec<PathBuf> {
        let Some(details) = &self.details else {
            return Vec::new();
        };
        details
            .checked
            .iter()
            .filter(|path| self.installed_version(&details.id, Some(path)).is_some())
            .cloned()
            .collect()
    }

    /// The props file and version that manage `id`, and how many projects of the solution use it
    /// through them.
    pub(crate) fn central_info(&self, id: &str) -> Option<CentralInfo> {
        let mut first: Option<usize> = None;
        let mut projects = 0;
        for packages in &self.loaded.packages {
            if let Some(index) = self.central_source_of(&packages.project, id) {
                match first {
                    None => {
                        first = Some(index);
                        projects = 1;
                    }
                    Some(known) if known == index => projects += 1,
                    Some(_) => {}
                }
            }
        }
        let file = self.loaded.central.get(first?)?;
        Some(CentralInfo {
            file: file
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            version: file.packages.version_of(id)?.version.clone()?,
            projects,
        })
    }

    /// The index of the props file that gives `project` its version of `id`, when it does.
    fn central_source_of(&self, project: &str, id: &str) -> Option<usize> {
        let uses_central = self
            .loaded
            .packages
            .iter()
            .filter(|packages| packages.project == project)
            .flat_map(|packages| &packages.packages)
            .any(|package| {
                package.id.eq_ignore_ascii_case(id)
                    && package.version_source == VersionSource::Central
            });
        if uses_central {
            self.loaded.central_of.get(Path::new(project)).copied()
        } else {
            None
        }
    }

    /// What the chosen version does to the central version, when it differs from it.
    pub(crate) fn central_change(&self) -> Option<(CentralInfo, String)> {
        let details = self.details.as_ref()?;
        let info = self.central_info(&details.id)?;
        let chosen = details.chosen.clone()?;
        (display_version(&chosen) != display_version(&info.version)).then_some((info, chosen))
    }

    /// Under the project list, whenever the selected package gets its version from a central
    /// props file.
    pub(crate) fn central_line(&self) -> Option<String> {
        let details = self.details.as_ref()?;
        let info = self.central_info(&details.id)?;
        Some(format!(
            "Versions are managed centrally in {}: changing it applies to all {} that use this package",
            info.file,
            plural(info.projects, "project", "projects"),
        ))
    }

    fn central_note(&self) -> Option<String> {
        let (info, chosen) = self.central_change()?;
        let id = self.details.as_ref()?.id.clone();
        Some(format!(
            "The central version of {id} changed from {} to {} for {}.",
            display_version(&info.version),
            display_version(&chosen),
            plural(info.projects, "project", "projects")
        ))
    }

    pub(crate) fn plan_install(&self) -> Result<Vec<Step>> {
        let details = self.details.as_ref().context("no package is selected")?;
        let version = details.chosen.clone().context("no version is chosen")?;
        let source = match &details.source {
            RowSource::Cli(name) => Some(name.clone()),
            _ => None,
        };
        self.checked_with_state(false)
            .into_iter()
            .map(|path| {
                let name = self.project_name(&path);
                Ok(Step {
                    summary: format!(
                        "{} {} was added to {name}",
                        details.id,
                        display_version(&version)
                    ),
                    project: name,
                    arguments: add_arguments(&AddPackage {
                        id: details.id.clone(),
                        project: path.to_string_lossy().into_owned(),
                        version: version.clone(),
                        prerelease: false,
                        source: source.clone(),
                        no_restore: false,
                    })?,
                    files: vec![path],
                })
            })
            .collect()
    }

    pub(crate) fn plan_update(&self) -> Result<Vec<Step>> {
        let details = self.details.as_ref().context("no package is selected")?;
        let version = details.chosen.clone().context("no version is chosen")?;
        let updates: Vec<PackageUpdate> = self
            .checked_with_state(true)
            .into_iter()
            .map(|path| PackageUpdate {
                project: path.to_string_lossy().into_owned(),
                id: details.id.clone(),
                version: version.clone(),
            })
            .collect();
        self.steps_for_updates(&updates)
    }

    pub(crate) fn plan_remove(&self) -> Result<Vec<Step>> {
        let details = self.details.as_ref().context("no package is selected")?;
        self.removable_projects()
            .into_iter()
            .map(|path| {
                let name = self.project_name(&path);
                Ok(Step {
                    summary: format!("{} was removed from {name}", details.id),
                    project: name,
                    arguments: remove_arguments(&path.to_string_lossy(), &details.id)?,
                    files: vec![path],
                })
            })
            .collect()
    }

    /// Under central versions one `package update` changes the version for every project that
    /// uses the package, so it runs once per props file, not once per project.
    fn without_repeated_central_updates(&self, updates: &[PackageUpdate]) -> Vec<PackageUpdate> {
        let mut seen: BTreeSet<(usize, String)> = BTreeSet::new();
        updates
            .iter()
            .filter(
                |update| match self.central_source_of(&update.project, &update.id) {
                    Some(index) => seen.insert((index, update.id.to_ascii_lowercase())),
                    None => true,
                },
            )
            .cloned()
            .collect()
    }

    fn steps_for_updates(&self, updates: &[PackageUpdate]) -> Result<Vec<Step>> {
        let updates = self.without_repeated_central_updates(updates);
        let mut projects: Vec<&str> = Vec::new();
        for update in &updates {
            if !projects.contains(&update.project.as_str()) {
                projects.push(&update.project);
            }
        }
        Ok(update_commands(&updates)?
            .into_iter()
            .zip(projects)
            .map(|(arguments, project)| {
                let group: Vec<&PackageUpdate> = updates
                    .iter()
                    .filter(|update| update.project == project)
                    .collect();
                let name = self.project_name(Path::new(project));
                let summary = match group.as_slice() {
                    [only] => format!(
                        "{} was updated to {} in {name}",
                        only.id,
                        display_version(&only.version)
                    ),
                    many => format!(
                        "{} were updated in {name}",
                        plural(many.len(), "package", "packages")
                    ),
                };
                Step {
                    project: name,
                    arguments,
                    summary,
                    files: vec![PathBuf::from(project)],
                }
            })
            .collect())
    }

    /// The outdated top-level packages of the scope, each to its latest version; with `only`,
    /// just those ids. Pinned packages are never in it: they change one at a time, from the
    /// details.
    pub(crate) fn planned_updates(&self, only: Option<&BTreeSet<String>>) -> Vec<PackageUpdate> {
        self.outdated_updates()
            .into_iter()
            .filter(|update| self.pin_of(&update.project, &update.id).is_none())
            .filter(|update| only.is_none_or(|ids| ids.contains(&update.id.to_ascii_lowercase())))
            .collect()
    }

    /// (id, raw pin) of the outdated packages "Upgrade all" leaves alone, once per id.
    pub(crate) fn skipped_pins(&self) -> Vec<(String, String)> {
        let mut skipped: Vec<(String, String)> = Vec::new();
        for update in self.outdated_updates() {
            if let Some(pin) = self.pin_of(&update.project, &update.id)
                && !skipped
                    .iter()
                    .any(|(id, _)| id.eq_ignore_ascii_case(&update.id))
            {
                skipped.push((update.id, pin));
            }
        }
        skipped
    }

    /// The distinct packages `updates` touches.
    fn package_count(updates: &[PackageUpdate]) -> usize {
        updates
            .iter()
            .map(|update| update.id.to_ascii_lowercase())
            .collect::<BTreeSet<_>>()
            .len()
    }

    pub(crate) fn upgrade_all_count(&self) -> usize {
        Self::package_count(&self.planned_updates(None))
    }

    pub(crate) fn major_jumps(&self, updates: &[PackageUpdate]) -> Vec<String> {
        let mut jumps = Vec::new();
        for update in updates {
            let current = self
                .requested_text(&update.project, &update.id)
                .and_then(|text| restored_version(&text))
                .map(|version| version.to_string());
            if let Some(current) = current
                && let (Some(before), Some(after)) = (major_of(&current), major_of(&update.version))
                && after > before
            {
                let text = format!(
                    "{} {} \u{2192} {}",
                    update.id,
                    display_version(&current),
                    display_version(&update.version)
                );
                if !jumps.contains(&text) {
                    jumps.push(text);
                }
            }
        }
        jumps
    }

    // ----- running changes -----------------------------------------------------------------

    fn say(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        show_toast(
            &self.workspace,
            NotificationId::unique::<NuGetResult>(),
            self.scrub_paths(&message.into()),
            true,
            None,
            cx,
        );
    }

    /// Project files by name: a toast is for reading, not for locating files.
    fn scrub_paths(&self, text: &str) -> String {
        let mut projects: Vec<(String, String)> = self
            .loaded
            .projects
            .iter()
            .map(|project| {
                (
                    project.path.to_string_lossy().into_owned(),
                    project.name.clone(),
                )
            })
            .collect();
        projects.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        let mut text = text.to_string();
        for (path, name) in projects {
            text = text.replace(&path, &name);
        }
        for central in &self.loaded.central {
            if let Some(name) = central.path.file_name() {
                text = text.replace(
                    central.path.to_string_lossy().as_ref(),
                    &name.to_string_lossy(),
                );
            }
        }
        let solution = self.solution_file.to_string_lossy().into_owned();
        let name = self
            .solution_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        text.replace(&solution, &name).replace(
            &format!("{}/", self.solution_directory.to_string_lossy()),
            "",
        )
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.operation.is_some()
    }

    pub(crate) fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(details) = &self.details else {
            return;
        };
        let title = format!(
            "Install {} {}",
            details.id,
            display_version(&details.chosen.clone().unwrap_or_default())
        );
        match self.plan_install() {
            Ok(steps) => {
                let note = self.central_note();
                self.run_steps(title, steps, None, note, window, cx)
            }
            Err(error) => self.say(format!("{error:#}"), cx),
        }
    }

    /// Replacing a pin asks first: the pin was written on purpose.
    pub(crate) fn update_package(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(details) = &self.details else {
            return;
        };
        let id = details.id.clone();
        let chosen = display_version(&details.chosen.clone().unwrap_or_default());
        let title = format!("Update {id} to {chosen}");
        let steps = match self.plan_update() {
            Ok(steps) => steps,
            Err(error) => return self.say(format!("{error:#}"), cx),
        };
        let note = self.central_note();
        let pin = self
            .checked_with_state(true)
            .iter()
            .find_map(|path| self.pin_of(&path.to_string_lossy(), &id));
        let Some(pin) = pin else {
            return self.run_steps(title, steps, None, note, window, cx);
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{id} is pinned to {pin}. Replace the pin with {chosen}?"),
            None,
            &["Replace", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| {
                    this.run_steps(title, steps, None, note, window, cx)
                })
                .log_err();
            }
        })
        .detach();
    }

    pub(crate) fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(details) = &self.details else {
            return;
        };
        let title = format!("Remove {}", details.id);
        let removal = Removal {
            id: details.id.clone(),
            projects: self.removable_projects(),
        };
        match self.plan_remove() {
            Ok(steps) => self.run_steps(title, steps, Some(removal), None, window, cx),
            Err(error) => self.say(format!("{error:#}"), cx),
        }
    }

    pub(crate) fn update_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let updates = self.planned_updates(Some(&self.update_selection));
        let title = format!(
            "Update {}",
            plural(Self::package_count(&updates), "package", "packages")
        );
        self.run_updates(title, updates, window, cx);
    }

    fn run_updates(
        &mut self,
        title: String,
        updates: Vec<PackageUpdate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if updates.is_empty() {
            return self.say("There is nothing to update.", cx);
        }
        match self.steps_for_updates(&updates) {
            Ok(steps) => self.run_steps(title, steps, None, None, window, cx),
            Err(error) => self.say(format!("{error:#}"), cx),
        }
    }

    pub(crate) fn upgrade_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let updates = self.planned_updates(None);
        let skipped = self.skipped_pins();
        if updates.is_empty() {
            let message = match &self.stages[Stage::Updates.index()] {
                CheckState::Done if !skipped.is_empty() => format!(
                    "Only pinned packages have updates: {}. A pin is replaced from the package's details.",
                    Self::pins_text(&skipped)
                ),
                CheckState::Done => "Every package is up to date.".to_string(),
                CheckState::Failed(_) => {
                    "The check for updates failed, so it is not known what to upgrade.".to_string()
                }
                _ => "The check for updates has not finished yet.".to_string(),
            };
            return self.say(message, cx);
        }
        let count = Self::package_count(&updates);
        let mut detail = format!(
            "{} will move to the latest version.",
            plural(count, "package", "packages")
        );
        if !skipped.is_empty() {
            detail.push_str(&format!(
                "\n\n{} {} skipped: {}",
                plural(skipped.len(), "pinned package", "pinned packages"),
                if skipped.len() == 1 { "is" } else { "are" },
                Self::pins_text(&skipped)
            ));
        }
        let jumps = self.major_jumps(&updates);
        if !jumps.is_empty() {
            detail.push_str(&format!("\n\nMajor version jumps:\n{}", jumps.join("\n")));
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Upgrade all packages?",
            Some(&detail),
            &["Upgrade", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| {
                    this.run_updates("Upgrade all packages".to_string(), updates, window, cx)
                })
                .log_err();
            }
        })
        .detach();
    }

    fn pins_text(pins: &[(String, String)]) -> String {
        pins.iter()
            .map(|(id, pin)| format!("{id} {pin}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn restore_packages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let arguments = vec![
            "restore".to_string(),
            self.solution_file.to_string_lossy().into_owned(),
        ];
        let step = Step {
            project: self
                .solution_file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            arguments,
            summary: String::new(),
            files: self
                .loaded
                .projects
                .iter()
                .map(|project| project.path.clone())
                .collect(),
        };
        self.run_steps(
            "Restore packages".to_string(),
            vec![step],
            None,
            None,
            window,
            cx,
        );
    }

    pub(crate) fn stop_operation(&mut self) {
        if let Some(operation) = &mut self.operation {
            operation.cancelled = true;
            if let Some(killer) = &operation.killer {
                killer.unbounded_send(()).ok();
            }
        }
    }

    fn set_killer(&mut self, killer: futures::channel::mpsc::UnboundedSender<()>) {
        if let Some(operation) = &mut self.operation {
            if operation.cancelled {
                killer.unbounded_send(()).ok();
            }
            operation.killer = Some(killer);
        }
    }

    /// The project files `steps` change and the props files that give them their versions.
    fn touched_files(&self, steps: &[Step]) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = Vec::new();
        for file in steps.iter().flat_map(|step| &step.files) {
            if !files.contains(file) {
                files.push(file.clone());
            }
            if let Some(index) = self.loaded.central_of.get(file)
                && let Some(central) = self.loaded.central.get(*index)
                && !files.contains(&central.path)
            {
                files.push(central.path.clone());
            }
        }
        files
    }

    fn run_steps(
        &mut self,
        title: String,
        steps: Vec<Step>,
        removal: Option<Removal>,
        note: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation.is_some() {
            return self.say("A package change is already running.", cx);
        }
        if steps.is_empty() {
            return self.say("There is nothing to change in the checked projects.", cx);
        }
        let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
            return self.say(".NET support is not set up.", cx);
        };
        let output = output_for_workspace(&self.workspace, cx);
        if let Some(output) = &output {
            output.update(cx, |output, cx| {
                output.begin_run(&format!("NuGet: {title}"), "", Some(window), cx)
            });
        }
        let weak_page = cx.weak_entity();
        let stop: ToastAction = Arc::new(move |_window: &mut Window, cx: &mut App| {
            weak_page
                .update(cx, |page, _| page.stop_operation())
                .log_err();
        });
        show_toast(
            &self.workspace,
            NotificationId::unique::<NuGetProgress>(),
            format!("{title}..."),
            false,
            Some(("Stop", stop)),
            cx,
        );
        let environment = self.environment.clone();
        let directory = self.solution_directory.clone();
        let fs = self.fs.clone();
        let solution_file = self.solution_file.clone();
        let workspace = self.workspace.clone();
        let touched = self.touched_files(&steps);
        let task = cx.spawn_in(window, async move |this, cx| {
            let environment = environment.await;
            let outcome = run_all_steps(
                &this,
                &launcher,
                &output,
                &steps,
                &directory,
                &environment,
                cx,
            )
            .await;
            let mut cleaned = Vec::new();
            let mut cleanup_error = None;
            if outcome.failure.is_none()
                && outcome.restore_failure.is_none()
                && outcome.completed > 0
                && let Some(removal) = removal
            {
                let result = cx
                    .background_spawn(nuget_client::remove_orphaned_versions(
                        fs.clone(),
                        solution_file.clone(),
                        removal.id,
                        removal.projects,
                    ))
                    .await;
                match result {
                    Ok(files) => cleaned = files,
                    Err(error) => cleanup_error = Some(format!("{error:#}")),
                }
            }
            let succeeded = outcome.failure.is_none() && outcome.restore_failure.is_none();
            let message = this
                .read_with(cx, |this, _| {
                    this.scrub_paths(&outcome.message(
                        &title,
                        &steps,
                        &cleaned,
                        cleanup_error.as_deref(),
                        note.as_deref(),
                    ))
                })
                .unwrap_or_else(|_| title.clone());
            let show_output: Option<(&'static str, ToastAction)> = (!succeeded).then(|| {
                let workspace = workspace.clone();
                let action: ToastAction = Arc::new(move |window: &mut Window, cx: &mut App| {
                    if let Some(output) = output_for_workspace(&workspace, cx) {
                        output.update(cx, |output, cx| output.reveal(false, window, cx));
                    }
                });
                ("Show output", action)
            });
            cx.update(|_, cx| {
                dismiss_toast(&workspace, NotificationId::unique::<NuGetProgress>(), cx);
                if let Some(output) = &output {
                    output.update(cx, |output, cx| output.finish_run(&message, succeeded, cx));
                }
                show_toast(
                    &workspace,
                    NotificationId::unique::<NuGetResult>(),
                    message.clone(),
                    true,
                    show_output,
                    cx,
                );
            })
            .log_err();
            this.update(cx, |this, cx| {
                this.operation = None;
                this.reload_files(true, cx);
                if outcome.completed > 0 || outcome.restore_failure.is_some() {
                    notify_files_changed(&this.project, &touched, cx).log_err();
                }
                cx.notify();
            })
            .log_err();
        });
        self.operation = Some(Operation {
            killer: None,
            cancelled: false,
            _task: task,
        });
        cx.notify();
    }
}

async fn run_latest_stage(this: &WeakEntity<NuGetPage>, cx: &mut AsyncApp, plan: &StatusPlan) {
    if !plan.stages.contains(&Stage::Updates) {
        return;
    }
    let work = this.update(cx, |this, cx| {
        this.set_stage(Stage::Updates, CheckState::Running, cx);
        this.latest_work(plan)
    });
    let Ok((on_nuget_org, mut elsewhere)) = work else {
        return;
    };
    if let Some(index) = &plan.index {
        let mut errors: Vec<String> = Vec::new();
        let mut answers = futures::stream::iter(on_nuget_org.iter().cloned())
            .map(|id| {
                let (http, index) = (plan.http.clone(), index.clone());
                async move {
                    let found = load_package_versions(http, index, id.clone()).await;
                    (id, found)
                }
            })
            .buffer_unordered(LOOKUPS);
        while let Some((id, found)) = answers.next().await {
            let key = id.to_ascii_lowercase();
            match &found {
                Ok(None) => elsewhere.push(id.clone()),
                Err(error) => errors.push(format!("{error:#}")),
                Ok(Some(_)) => {}
            }
            let base = index.package_base_address.clone();
            let applied = this.update(cx, |this, cx| {
                match found {
                    Ok(Some(versions)) => {
                        if let Some(newest) = latest_version(&versions, true) {
                            this.icons
                                .insert(key.clone(), icon_url(&base, &id, newest).into());
                        }
                        this.knowledge
                            .latest
                            .insert(key, Latest::NugetOrg(versions));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        this.knowledge.failed.insert(key);
                    }
                }
                this.rebuild(cx);
            });
            if applied.is_err() {
                return;
            }
        }
        drop(answers);
        if let Some(message) = errors.first()
            && errors.len() == on_nuget_org.len()
        {
            let message = message.clone();
            this.update(cx, |this, cx| {
                for id in &on_nuget_org {
                    this.knowledge.failed.remove(&id.to_ascii_lowercase());
                }
                this.set_stage(Stage::Updates, CheckState::Failed(message), cx);
            })
            .log_err();
            return;
        }
    }
    if !elsewhere.is_empty() {
        match (&plan.cli, plan.private_sources.is_empty()) {
            (Some(cli), false) => {
                let lookup_cx = cx.clone();
                let mut answers = futures::stream::iter(elsewhere)
                    .map(|id| {
                        let cli = cli.clone();
                        let mut cx = lookup_cx.clone();
                        let sources = plan.private_sources.clone();
                        let prerelease = plan.prerelease;
                        async move {
                            let mut found = None;
                            let mut failed = false;
                            for source in &sources {
                                match cli.versions(source, &id, prerelease, &mut cx).await {
                                    Ok(versions) if !versions.is_empty() => {
                                        found = Some(versions);
                                        break;
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        log::warn!("versions of {id} on {source}: {error:#}");
                                        failed = true;
                                    }
                                }
                            }
                            (id, found, failed)
                        }
                    })
                    .buffer_unordered(PRIVATE_LOOKUPS);
                while let Some((id, found, failed)) = answers.next().await {
                    let key = id.to_ascii_lowercase();
                    let prerelease = plan.prerelease;
                    let applied = this.update(cx, |this, cx| {
                        match found {
                            Some(versions) => {
                                this.knowledge.latest.insert(
                                    key,
                                    Latest::Private {
                                        prerelease,
                                        versions,
                                    },
                                );
                            }
                            None if failed => {
                                this.knowledge.failed.insert(key);
                            }
                            None => {
                                this.knowledge.latest.insert(key, Latest::Unknown);
                            }
                        }
                        this.rebuild(cx);
                    });
                    if applied.is_err() {
                        return;
                    }
                }
            }
            _ => {
                this.update(cx, |this, cx| {
                    for id in elsewhere {
                        this.knowledge
                            .latest
                            .entry(id.to_ascii_lowercase())
                            .or_insert(Latest::Unknown);
                    }
                    this.rebuild(cx);
                })
                .log_err();
            }
        }
    }
    this.update(cx, |this, cx| {
        this.set_stage(Stage::Updates, CheckState::Done, cx);
        this.rebuild(cx);
    })
    .log_err();
}

async fn run_vulnerability_stage(
    this: &WeakEntity<NuGetPage>,
    cx: &mut AsyncApp,
    plan: &StatusPlan,
) {
    if !plan.stages.contains(&Stage::Vulnerabilities) {
        return;
    }
    if this
        .update(cx, |this, cx| {
            this.set_stage(Stage::Vulnerabilities, CheckState::Running, cx)
        })
        .is_err()
    {
        return;
    }
    let assets = cx
        .background_spawn(read_assets(plan.fs.clone(), plan.projects.clone()))
        .await;
    let known = this.update(cx, |this, cx| {
        this.knowledge.assets = assets.into_iter().collect();
        this.rebuild(cx);
        this.poll_stale_restores(cx);
        let wanted = this.vulnerability_ids();
        let known = this
            .knowledge
            .vulnerabilities
            .as_ref()
            .is_some_and(|data| data.covers(&wanted));
        (wanted, known)
    });
    let Ok((wanted, known)) = known else {
        return;
    };
    if !known && let Some(index) = &plan.index {
        let loaded = cx
            .background_spawn(load_vulnerability_data(
                plan.http.clone(),
                index.clone(),
                wanted,
            ))
            .await;
        match loaded {
            Ok(data) => {
                this.update(cx, |this, cx| {
                    this.knowledge.vulnerabilities = Some(data);
                    this.rebuild(cx);
                })
                .log_err();
            }
            Err(error) => {
                let message = format!("{error:#}");
                this.update(cx, |this, cx| {
                    this.set_stage(Stage::Vulnerabilities, CheckState::Failed(message), cx)
                })
                .log_err();
                return;
            }
        }
    }
    this.update(cx, |this, cx| {
        this.set_stage(Stage::Vulnerabilities, CheckState::Done, cx)
    })
    .log_err();
}

async fn run_deprecation_stage(this: &WeakEntity<NuGetPage>, cx: &mut AsyncApp, plan: &StatusPlan) {
    if !plan.stages.contains(&Stage::Deprecations) {
        return;
    }
    let work = this.update(cx, |this, cx| {
        if plan.index.is_none() {
            this.set_stage(Stage::Deprecations, CheckState::Done, cx);
            return Vec::new();
        }
        if let CheckState::Failed(message) = &this.stages[Stage::Updates.index()] {
            let message = message.clone();
            this.set_stage(Stage::Deprecations, CheckState::Failed(message), cx);
            return Vec::new();
        }
        this.set_stage(Stage::Deprecations, CheckState::Running, cx);
        let work = this.deprecation_work();
        for (id, _) in &work {
            this.knowledge.failed.remove(&id.to_ascii_lowercase());
        }
        work
    });
    let Ok(pairs) = work else {
        return;
    };
    let Some(index) = &plan.index else {
        return;
    };
    let mut errors: Vec<String> = Vec::new();
    let mut answers = futures::stream::iter(pairs.iter().cloned())
        .map(|(id, version)| {
            let (http, index) = (plan.http.clone(), index.clone());
            async move {
                let found = load_deprecation(http, index, id.clone(), version.clone()).await;
                (id, version, found)
            }
        })
        .buffer_unordered(LOOKUPS);
    while let Some((id, version, found)) = answers.next().await {
        if let Err(error) = &found {
            errors.push(format!("{error:#}"));
        }
        let applied = this.update(cx, |this, cx| {
            match found {
                Ok(deprecation) => {
                    this.knowledge
                        .deprecations
                        .insert(deprecation_key(&id, &version), deprecation);
                }
                Err(_) => {
                    this.knowledge.failed.insert(id.to_ascii_lowercase());
                }
            }
            this.rebuild(cx);
        });
        if applied.is_err() {
            return;
        }
    }
    drop(answers);
    let failure = errors
        .first()
        .filter(|_| errors.len() == pairs.len())
        .cloned();
    this.update(cx, |this, cx| match failure {
        Some(message) => {
            for (id, _) in &pairs {
                this.knowledge.failed.remove(&id.to_ascii_lowercase());
            }
            this.set_stage(Stage::Deprecations, CheckState::Failed(message), cx);
        }
        None => this.set_stage(Stage::Deprecations, CheckState::Done, cx),
    })
    .log_err();
}

/// Tells Roslyn the project and props files changed, the way a file watcher would. Nothing
/// happens, and nothing is said, when no Roslyn server is running.
fn notify_files_changed(project: &Entity<Project>, files: &[PathBuf], cx: &App) -> Result<()> {
    let servers = roslyn_servers(project.read(cx), cx);
    if servers.is_empty() {
        return Ok(());
    }
    let changes: Vec<lsp::FileEvent> = files
        .iter()
        .filter_map(|path| lsp::Uri::from_file_path(path).ok())
        .map(|uri| lsp::FileEvent::new(uri, lsp::FileChangeType::CHANGED))
        .collect();
    for server in servers {
        server.notify::<lsp::notification::DidChangeWatchedFiles>(
            lsp::DidChangeWatchedFilesParams {
                changes: changes.clone(),
            },
        )?;
    }
    Ok(())
}

struct StepsOutcome {
    completed: usize,
    failure: Option<String>,
    /// (summary of the step, first error): the command exited with 0 but the restore failed.
    restore_failure: Option<(String, String)>,
    cancelled: bool,
}

impl StepsOutcome {
    fn message(
        &self,
        title: &str,
        steps: &[Step],
        cleaned: &[PathBuf],
        cleanup_error: Option<&str>,
        note: Option<&str>,
    ) -> String {
        if let Some(failure) = &self.failure {
            return format!("{title} failed on {failure}");
        }
        if let Some((summary, error)) = &self.restore_failure {
            return if summary.is_empty() {
                format!("Restore failed: {error}")
            } else {
                format!("{summary}, but restore failed: {error}")
            };
        }
        if self.cancelled {
            return format!("{title} was stopped.");
        }
        let summaries: Vec<&str> = steps
            .iter()
            .map(|step| step.summary.as_str())
            .filter(|summary| !summary.is_empty())
            .collect();
        let mut message =
            if summaries.is_empty() || summaries.len() != steps.len() || steps.len() > 3 {
                format!("{title} finished.")
            } else {
                format!("{}.", summaries.join(". "))
            };
        for file in cleaned {
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            message.push_str(&format!(" The unused version was removed from {name}."));
        }
        if let Some(error) = cleanup_error {
            message.push_str(&format!(" The unused version line was kept: {error}"));
        }
        if let Some(note) = note {
            message.push(' ');
            message.push_str(note);
        }
        message
    }
}

/// Runs the steps one after the other and stops at the first failure.
async fn run_all_steps(
    page: &WeakEntity<NuGetPage>,
    launcher: &TestLauncher,
    output: &Option<Entity<crate::build_output_pane::BuildOutputPane>>,
    steps: &[Step],
    directory: &Path,
    environment: &HashMap<String, String>,
    cx: &mut AsyncWindowContext,
) -> StepsOutcome {
    let cli = Cli {
        launcher: launcher.clone(),
        directory: directory.to_path_buf(),
        environment: environment.clone(),
    };
    let mut outcome = StepsOutcome {
        completed: 0,
        failure: None,
        restore_failure: None,
        cancelled: false,
    };
    for step in steps {
        let cancelled = page
            .read_with(cx, |page, _| {
                page.operation
                    .as_ref()
                    .is_some_and(|operation| operation.cancelled)
            })
            .unwrap_or(true);
        if cancelled {
            outcome.cancelled = true;
            break;
        }
        let invocation: DotnetInvocation = cli.invocation(step.arguments.clone());
        if let Some(output) = output {
            let line = format!("$ {}", command_line("dotnet", &[], &step.arguments));
            output.update(cx, |output, cx| output.append_info_line(&line, cx));
        }
        let launched = cx
            .update(|_, cx| launcher.0.launch(invocation, cx))
            .and_then(|result| result);
        let mut process = match launched {
            Ok(process) => process,
            Err(error) => {
                outcome.failure = Some(format!(
                    "{}: could not start dotnet: {error:#}",
                    step.project
                ));
                break;
            }
        };
        let killer = process.killer();
        if page.update(cx, |page, _| page.set_killer(killer)).is_err() {
            outcome.cancelled = true;
            break;
        }
        let mut exit_code = None;
        let mut lines: Vec<String> = Vec::new();
        while let Some(event) = process.events.next().await {
            match event {
                ProcessEvent::Line(line) => {
                    if let Some(output) = output {
                        output.update(cx, |output, cx| output.append_line(&line, cx));
                    }
                    lines.push(line);
                }
                ProcessEvent::Exited(code) => {
                    exit_code = code;
                    break;
                }
            }
        }
        let cancelled = page
            .read_with(cx, |page, _| {
                page.operation
                    .as_ref()
                    .is_some_and(|operation| operation.cancelled)
            })
            .unwrap_or(true);
        match change_outcome(&lines, exit_code) {
            ChangeOutcome::Succeeded => outcome.completed += 1,
            _ if cancelled => {
                outcome.cancelled = true;
                break;
            }
            ChangeOutcome::RestoreFailed(error) => {
                outcome.restore_failure = Some((step.summary.clone(), error));
                break;
            }
            ChangeOutcome::Failed(_) => {
                let how = exit_code.map_or("was ended by a signal".to_string(), |code| {
                    format!("exited with code {code}")
                });
                outcome.failure = Some(match first_error_line(&lines) {
                    Some(error) => format!("{}: dotnet {how}: {error}", step.project),
                    None => format!("{}: dotnet {how}.", step.project),
                });
                break;
            }
        }
    }
    outcome
}

/// What a callout about the selected package says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeprecationNote {
    pub reasons: Vec<String>,
    pub message: Option<String>,
    pub alternative: Option<String>,
}

impl NuGetPage {
    /// (severity label, advisory url) for the chosen version, from the details and the checks.
    pub(crate) fn vulnerability_notes(&self) -> Vec<(String, String)> {
        let Some(details) = &self.details else {
            return Vec::new();
        };
        let mut notes: Vec<(String, String)> = Vec::new();
        let mut add = |label: String, url: String| {
            if !notes.iter().any(|(_, known)| *known == url) {
                notes.push((label, url));
            }
        };
        if let Some(entry) = details.chosen_entry() {
            for vulnerability in &entry.vulnerabilities {
                let label = vulnerability
                    .severity
                    .map_or("Unknown", severity_label)
                    .to_string();
                add(label, vulnerability.advisory_url.clone());
            }
        } else if let Some(summary) = &details.summary {
            for vulnerability in &summary.vulnerabilities {
                let label = vulnerability
                    .severity
                    .map_or("Unknown", severity_label)
                    .to_string();
                add(label, vulnerability.advisory_url.clone());
            }
        }
        for (severity, url) in self.advisories_of(&details.id) {
            add(severity_label(severity).to_string(), url);
        }
        notes
    }

    pub(crate) fn deprecation_note(&self) -> Option<DeprecationNote> {
        let details = self.details.as_ref()?;
        if let Some(deprecation) = details
            .chosen_entry()
            .and_then(|entry| entry.deprecation.as_ref())
        {
            return Some(DeprecationNote {
                reasons: deprecation.reasons.clone(),
                message: deprecation.message.clone(),
                alternative: deprecation
                    .alternate_package
                    .as_ref()
                    .map(|package| package.id.clone()),
            });
        }
        self.deprecation_of(&details.id)
            .map(|deprecation| DeprecationNote {
                reasons: deprecation.reasons.clone(),
                message: deprecation.message.clone(),
                alternative: deprecation
                    .alternate_package
                    .as_ref()
                    .map(|package| package.id.clone()),
            })
    }

    /// A package icon sits on a small light tile whatever the theme is: icons are drawn for white
    /// pages and a dark one would vanish on a dark theme.
    fn render_icon(&self, id: &str, size: Pixels) -> AnyElement {
        let generic = move || {
            div()
                .size(size)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::Box).color(Color::Muted))
                .into_any_element()
        };
        match self.icons.get(&id.to_ascii_lowercase()) {
            Some(url) => {
                let padding = px(2.);
                div()
                    .size(size)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(gpui::hsla(0., 0., 0.96, 1.))
                    .child(
                        gpui::img(url.clone())
                            .image_cache(&self.icon_cache)
                            .size(size - padding * 2.)
                            .flex_none()
                            .with_fallback(move || {
                                div()
                                    .size(size - padding * 2.)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Box)
                                            .color(Color::Custom(gpui::hsla(0., 0., 0.4, 1.))),
                                    )
                                    .into_any_element()
                            }),
                    )
                    .into_any_element()
            }
            None => generic(),
        }
    }

    fn render_search(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .h_8()
            .min_w(rems_from_px(320_f32))
            .flex_1()
            .pl_1p5()
            .pr_2()
            .gap_2()
            .border_1()
            .border_color(cx.theme().colors().border)
            .rounded_md()
            .child(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
            .child(div().flex_1().child(self.query_editor.clone()))
    }

    fn render_scope_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.weak_entity();
        let label = match &self.scope {
            Scope::Solution => "Solution".to_string(),
            Scope::Project(path) => self.project_name(path),
        };
        let projects: Vec<(String, PathBuf)> = self
            .loaded
            .projects
            .iter()
            .map(|project| (project.name.clone(), project.path.clone()))
            .collect();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let choose = |scope: Scope| {
                let page = page.clone();
                move |_: &mut Window, cx: &mut App| {
                    page.update(cx, |page, cx| page.set_scope(scope.clone(), cx))
                        .log_err();
                }
            };
            menu = menu.entry("Solution", None, choose(Scope::Solution));
            for (name, path) in projects {
                menu = menu.entry(name, None, choose(Scope::Project(path)));
            }
            menu
        });
        DropdownMenu::new("nuget-scope", label, menu).style(DropdownStyle::Outlined)
    }
}

impl NuGetPage {
    fn render_source_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.weak_entity();
        let label = match self.source_choice {
            SourceChoice::All => "All sources".to_string(),
            SourceChoice::One(index) => self
                .sources
                .get(index)
                .map(|source| source.name.clone())
                .unwrap_or_default(),
        };
        let names: Vec<String> = self
            .sources
            .iter()
            .map(|source| source.name.clone())
            .collect();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let choose = |choice: SourceChoice| {
                let page = page.clone();
                move |_: &mut Window, cx: &mut App| {
                    page.update(cx, |page, cx| page.set_source_choice(choice.clone(), cx))
                        .log_err();
                }
            };
            menu = menu.entry("All sources", None, choose(SourceChoice::All));
            for (index, name) in names.into_iter().enumerate() {
                menu = menu.entry(name, None, choose(SourceChoice::One(index)));
            }
            menu
        });
        DropdownMenu::new("nuget-source", label, menu).style(DropdownStyle::Outlined)
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let solution_name = self
            .solution_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let installed_label = format!("Installed ({})", self.installed_count());
        let updates_label = match self.updates_count() {
            Some(count) => format!("Updates ({count})"),
            None if self.updates_unknown() => "Updates (?)".to_string(),
            None => "Updates".to_string(),
        };
        let selected_tab = match self.tab {
            Tab::Installed => 0,
            Tab::Browse => 1,
            Tab::Updates => 2,
        };
        v_flex()
            .gap_3()
            .pt_4()
            .px_4()
            .pb_3()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Headline::new("NuGet").size(HeadlineSize::Large))
                            .child(Label::new(solution_name).color(Color::Muted)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .when_some(self.progress_text(), |this, progress| {
                                this.child(
                                    h_flex()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::LoadCircle)
                                                .size(IconSize::Small)
                                                .color(Color::Muted)
                                                .with_rotate_animation(2),
                                        )
                                        .child(
                                            Label::new(progress)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        ),
                                )
                            })
                            .when(self.tab == Tab::Updates, |this| {
                                this.child(
                                    Button::new("nuget-upgrade-all", self.upgrade_all_label())
                                        .style(ButtonStyle::Outlined)
                                        .disabled(self.is_busy() || self.upgrade_all_count() == 0)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.upgrade_all(window, cx)
                                        })),
                                )
                            })
                            .child(
                                IconButton::new("nuget-refresh", IconName::RotateCw)
                                    .tooltip(Tooltip::text("Refresh"))
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .child(self.render_search(cx))
                    .child(
                        ToggleButtonGroup::single_row(
                            "nuget-tabs",
                            [
                                ToggleButtonSimple::new(
                                    installed_label,
                                    cx.listener(|this, _, _, cx| this.set_tab(Tab::Installed, cx)),
                                ),
                                ToggleButtonSimple::new(
                                    "Browse",
                                    cx.listener(|this, _, _, cx| this.set_tab(Tab::Browse, cx)),
                                ),
                                ToggleButtonSimple::new(
                                    updates_label,
                                    cx.listener(|this, _, _, cx| this.set_tab(Tab::Updates, cx)),
                                ),
                            ],
                        )
                        .style(ToggleButtonGroupStyle::Outlined)
                        .size(ToggleButtonGroupSize::Custom(rems_from_px(30_f32)))
                        .label_size(LabelSize::Default)
                        .auto_width()
                        .selected_index(selected_tab),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_3()
                    .child(self.render_scope_menu(window, cx))
                    .when(self.tab == Tab::Browse, |this| {
                        this.child(self.render_source_menu(window, cx))
                    })
                    .child(
                        Checkbox::new(
                            "nuget-prerelease",
                            if self.include_prerelease {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .label("Include prerelease")
                        .on_click(cx.listener(
                            |this, state: &ToggleState, _, cx| {
                                this.set_include_prerelease(state.selected(), cx)
                            },
                        )),
                    )
                    .when(self.tab == Tab::Updates, |this| {
                        this.child(
                            Button::new("nuget-update-selected", self.update_selected_label())
                                .style(ButtonStyle::Outlined)
                                .disabled(self.is_busy() || self.update_selection.is_empty())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.update_selected(window, cx)
                                })),
                        )
                    }),
            )
    }

    fn render_notes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .px_4()
            .children(self.notes().into_iter().enumerate().map(|(index, note)| {
                let line = Label::new(note.text())
                    .size(LabelSize::Small)
                    .color(Color::Muted);
                match &note {
                    Note::TransitiveUnchecked(_) => h_flex()
                        .gap_2()
                        .child(line)
                        .child(
                            Button::new(("nuget-restore", index), "Restore")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .disabled(self.is_busy())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.restore_packages(window, cx)
                                })),
                        )
                        .into_any_element(),
                    Note::LookupsFailed(ids) => div()
                        .id(("nuget-lookups-failed", index))
                        .child(line)
                        .tooltip(Tooltip::text(ids.join(", ")))
                        .into_any_element(),
                }
            }))
    }

    fn render_notices(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let notices = self.notices();
        v_flex().gap_2().px_4().when(!notices.is_empty(), |this| {
            this.pt_3()
                .children(notices.into_iter().enumerate().map(|(index, notice)| {
                    let action: Option<AnyElement> =
                        match &notice {
                            Notice::StageFailed(stage, _) => {
                                let stage = *stage;
                                Some(
                                    Button::new(("nuget-retry-check", index), "Retry")
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_status(&[stage], cx)
                                        }))
                                        .into_any_element(),
                                )
                            }
                            Notice::BrowseFailed(_) => Some(
                                Button::new(("nuget-retry-browse", index), "Retry")
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fetch_browse(false, false, cx)
                                    }))
                                    .into_any_element(),
                            ),
                            Notice::Warning(_) => None,
                        };
                    let line = div()
                        .id(("nuget-notice", index))
                        .child(Label::new(notice.text()).mt_0p5())
                        .when_some(notice.full_text(), |line, full| {
                            line.tooltip(Tooltip::text(full))
                        });
                    Banner::new()
                        .severity(Severity::Warning)
                        .child(line)
                        .when_some(action, |banner, action| banner.action_slot(action))
                }))
        })
    }

    fn render_row(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        if row.header {
            return h_flex()
                .id(("nuget-row", index))
                .w_full()
                .px_3()
                .py_2()
                .gap_3()
                .child(div().size(px(32.)).flex_none())
                .child(
                    v_flex().flex_1().min_w_0().justify_center().child(
                        Label::new(row.id.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .into_any_element();
        }
        let selected = self.selected == Some(index);
        let key = row.id.to_ascii_lowercase();
        let checked = self.update_selection.contains(&key);
        let pinned = row.pinned.clone();
        let version_hint = row.version_hint.clone();
        let subtitle = row.subtitle.clone();
        h_flex()
            .id(("nuget-row", index))
            .w_full()
            .px_3()
            .py_2()
            .gap_3()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(cx.theme().colors().element_selected)
            })
            .hover(|style| style.bg(cx.theme().colors().element_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.select_row(index, cx)))
            .when(self.tab == Tab::Updates, |this| {
                this.child(
                    Checkbox::new(
                        ("nuget-update-check", index),
                        if checked {
                            ToggleState::Selected
                        } else {
                            ToggleState::Unselected
                        },
                    )
                    .disabled(row.pinned.is_some())
                    .on_click(cx.listener(
                        move |this, _: &ToggleState, _, cx| {
                            cx.stop_propagation();
                            if !this.update_selection.remove(&key) {
                                this.update_selection.insert(key.clone());
                            }
                            cx.notify();
                        },
                    )),
                )
            })
            .child(self.render_icon(&row.id, px(32.)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Label::new(row.id.clone()).truncate())
                            .when(row.verified, |this| {
                                this.child(
                                    Icon::new(IconName::Check)
                                        .size(IconSize::XSmall)
                                        .color(Color::Accent),
                                )
                            })
                            .when(row.has_update && self.tab != Tab::Updates, |this| {
                                this.child(Chip::new("Update available").label_color(Color::Accent))
                            })
                            .when_some(row.severity.clone(), |this, severity| {
                                this.child(
                                    Chip::new(format!("Vulnerable: {severity}"))
                                        .label_color(Color::Error),
                                )
                            })
                            .when(row.deprecated, |this| {
                                this.child(Chip::new("Deprecated").label_color(Color::Warning))
                            })
                            .when(row.versions_differ, |this| {
                                this.child(Chip::new("Multiple versions"))
                            })
                            .when_some(pinned, |this, raw| {
                                this.child(
                                    Chip::new("Pinned")
                                        .tooltip(Tooltip::text(format!("Pinned to {raw}"))),
                                )
                            })
                            .when(row.installed && self.tab == Tab::Browse, |this| {
                                this.child(Chip::new("Installed").label_color(Color::Success))
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .id(("nuget-row-version", index))
                                    .child(
                                        Label::new(subtitle)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .when_some(version_hint, |this, raw| {
                                        this.tooltip(Tooltip::text(raw))
                                    }),
                            )
                            .when_some(row.projects_using, |this, count| {
                                this.child(
                                    Label::new(format!(
                                        "{count} {}",
                                        if count == 1 { "project" } else { "projects" }
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                            })
                            .when_some(row.downloads, |this, downloads| {
                                this.child(
                                    Label::new(format!(
                                        "{} downloads",
                                        format_downloads(downloads)
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: std::ops::Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        range
            .filter_map(|index| match self.rows.get(index) {
                Some(row) => Some(self.render_row(index, row, cx)),
                None if self.tab == Tab::Browse && self.browse.has_more() => {
                    Some(
                        h_flex()
                            .id("nuget-load-more")
                            .w_full()
                            .p_3()
                            .justify_center()
                            .child(
                                Button::new("nuget-load-more-button", "Load more")
                                    .style(ButtonStyle::Outlined)
                                    .disabled(self.browse.fetch == Some(Fetch::Fetching))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fetch_browse(true, false, cx)
                                    })),
                            )
                            .into_any_element(),
                    )
                }
                None => None,
            })
            .collect()
    }

    pub(crate) fn update_selected_label(&self) -> String {
        format!("Update selected ({})", self.update_selection.len())
    }

    pub(crate) fn upgrade_all_label(&self) -> String {
        format!("Upgrade all ({})", self.upgrade_all_count())
    }

    /// Under the Installed list of the whole solution: central versions nothing uses.
    pub(crate) fn list_footer(&self) -> Option<String> {
        if self.tab != Tab::Installed || self.scope != Scope::Solution {
            return None;
        }
        let unused = self.unused_central_count();
        (unused > 0).then(|| {
            format!(
                "{unused} central {} not used by any project in this solution",
                if unused == 1 {
                    "version is"
                } else {
                    "versions are"
                }
            )
        })
    }

    fn empty_message(&self, cx: &App) -> String {
        match self.tab {
            Tab::Installed => {
                if self.query(cx).is_empty() {
                    "No packages are referenced in this scope.".to_string()
                } else {
                    "No installed package matches the search.".to_string()
                }
            }
            Tab::Updates => match &self.stages[Stage::Updates.index()] {
                CheckState::Done => "Every package is up to date.".to_string(),
                CheckState::Failed(_) => "Checking for updates failed.".to_string(),
                _ => "Checking for updates...".to_string(),
            },
            Tab::Browse => {
                let only_cli_sources = self.query(cx).is_empty()
                    && !self
                        .selected_sources()
                        .iter()
                        .any(|(_, source)| source.is_nuget_org);
                if self.browse.fetch == Some(Fetch::Fetching) {
                    "Searching...".to_string()
                } else if only_cli_sources {
                    "Type a name to search this source.".to_string()
                } else {
                    "No packages found.".to_string()
                }
            }
        }
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let extra = usize::from(self.tab == Tab::Browse && self.browse.has_more());
        let count = self.rows.len() + extra;
        if count == 0 {
            return v_flex()
                .size_full()
                .p_4()
                .child(Label::new(self.empty_message(cx)).color(Color::Muted))
                .into_any_element();
        }
        let scroll = self.list_scroll.clone();
        v_flex()
            .size_full()
            .px_2()
            .pt_2()
            .overflow_y_hidden()
            .child(
                uniform_list("nuget-packages", count, cx.processor(Self::render_rows))
                    .flex_grow_1()
                    .track_scroll(&scroll),
            )
            .vertical_scrollbar_for(&scroll, window, cx)
            .into_any_element()
    }
}

fn link_button(id: &'static str, label: &'static str, url: String) -> Button {
    Button::new(id, label)
        .style(ButtonStyle::Subtle)
        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
        .on_click(move |_, _, cx| cx.open_url(&url))
}

impl NuGetPage {
    fn render_version_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.weak_entity();
        let versions = self.visible_versions();
        let chosen_version = self
            .details
            .as_ref()
            .and_then(|details| details.chosen.clone());
        let label = chosen_version
            .as_deref()
            .map_or_else(|| "No version".to_string(), display_version);
        let hint = chosen_version.filter(|raw| display_version(raw) != *raw);
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for version in versions {
                let page = page.clone();
                let chosen = version.clone();
                menu = menu.entry(display_version(&version), None, move |_, cx| {
                    page.update(cx, |page, cx| page.choose_version(chosen.clone(), cx))
                        .log_err();
                });
            }
            menu
        });
        div()
            .id("nuget-version-hint")
            .child(DropdownMenu::new("nuget-version", label, menu).style(DropdownStyle::Outlined))
            .when_some(hint, |this, raw| this.tooltip(Tooltip::text(raw)))
    }

    fn render_framework_menu(
        &self,
        groups: &[DependencyGroup],
        shown: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let page = cx.weak_entity();
        let frameworks: Vec<String> = groups
            .iter()
            .map(|group| {
                group
                    .target_framework
                    .clone()
                    .unwrap_or_else(|| "Any".to_string())
            })
            .collect();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for framework in frameworks {
                let page = page.clone();
                let chosen = framework.clone();
                menu = menu.entry(framework, None, move |_, cx| {
                    page.update(cx, |page, cx| {
                        if let Some(details) = &mut page.details {
                            details.framework = Some(chosen.clone());
                        }
                        cx.notify();
                    })
                    .log_err();
                });
            }
            menu
        });
        DropdownMenu::new("nuget-framework", shown.to_string(), menu).style(DropdownStyle::Outlined)
    }

    fn render_actions(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let can_install = !busy && self.plan_install().is_ok_and(|steps| !steps.is_empty());
        let can_update = !busy && self.plan_update().is_ok_and(|steps| !steps.is_empty());
        let can_remove = !busy && self.plan_remove().is_ok_and(|steps| !steps.is_empty());
        h_flex()
            .gap_2()
            .flex_wrap()
            .child(self.render_version_menu(window, cx))
            .child(
                Button::new("nuget-install", "Install")
                    .style(ButtonStyle::Filled)
                    .disabled(!can_install)
                    .on_click(cx.listener(|this, _, window, cx| this.install(window, cx))),
            )
            .child(
                Button::new("nuget-update", "Update")
                    .style(ButtonStyle::Outlined)
                    .disabled(!can_update)
                    .on_click(cx.listener(|this, _, window, cx| this.update_package(window, cx))),
            )
            .child(
                Button::new("nuget-remove", "Remove")
                    .style(ButtonStyle::Outlined)
                    .disabled(!can_remove)
                    .on_click(cx.listener(|this, _, window, cx| this.remove(window, cx))),
            )
    }

    fn render_project_checklist(
        &self,
        details: &Details,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .gap_1()
            .child(Label::new("Projects").weight(FontWeight::SEMIBOLD))
            .children(
                self.loaded
                    .projects
                    .iter()
                    .enumerate()
                    .map(|(index, project)| {
                        let path = project.path.clone();
                        let installed = self.installed_version(&details.id, Some(&project.path));
                        let installed_hint =
                            installed.clone().filter(|raw| display_version(raw) != *raw);
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .child(
                                Checkbox::new(
                                    ("nuget-project-check", index),
                                    if details.checked.contains(&project.path) {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .label(project.name.clone())
                                .on_click(cx.listener(
                                    move |this, _: &ToggleState, _, cx| {
                                        this.toggle_checked(path.clone(), cx)
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .id(("nuget-project-version", index))
                                    .child(
                                        Label::new(installed.as_deref().map_or_else(
                                            || "not installed".to_string(),
                                            display_version,
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    )
                                    .when_some(installed_hint, |this, raw| {
                                        this.tooltip(Tooltip::text(raw))
                                    }),
                            )
                    }),
            )
            .when_some(self.central_line(), |this, line| {
                this.child(Label::new(line).size(LabelSize::Small).color(Color::Muted))
            })
    }

    fn render_dependencies(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let groups = self.dependency_groups();
        if groups.is_empty() {
            return None;
        }
        let shown = self.shown_dependency_group()?;
        let shown_label = shown
            .target_framework
            .clone()
            .unwrap_or_else(|| "Any".to_string());
        Some(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(Label::new("Dependencies").weight(FontWeight::SEMIBOLD))
                        .when(groups.len() > 1, |this| {
                            this.child(self.render_framework_menu(
                                &groups,
                                &shown_label,
                                window,
                                cx,
                            ))
                        })
                        .when(groups.len() == 1, |this| {
                            this.child(Label::new(shown_label.clone()).color(Color::Muted))
                        }),
                )
                .when(shown.dependencies.is_empty(), |this| {
                    this.child(Label::new("No dependencies").color(Color::Muted))
                })
                .children(shown.dependencies.iter().map(|dependency| {
                    h_flex()
                        .gap_2()
                        .child(Label::new(dependency.id.clone()))
                        .when_some(dependency.range.clone(), |this, range| {
                            this.child(Label::new(range).size(LabelSize::Small).color(Color::Muted))
                        })
                }))
                .into_any_element(),
        )
    }

    fn render_details(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = &self.details else {
            return v_flex()
                .size_full()
                .p_4()
                .child(Label::new("Select a package to see its details.").color(Color::Muted))
                .into_any_element();
        };
        let entry = details.chosen_entry();
        let summary = details.summary.as_ref();
        let description = entry
            .and_then(|entry| entry.description.clone())
            .or_else(|| summary.and_then(|summary| summary.description.clone()));
        let authors = entry
            .map(|entry| entry.authors.clone())
            .filter(|authors| !authors.is_empty())
            .or_else(|| summary.map(|summary| summary.authors.clone()))
            .unwrap_or_default();
        let project_url = entry
            .and_then(|entry| entry.project_url.clone())
            .or_else(|| summary.and_then(|summary| summary.project_url.clone()));
        let license = entry
            .and_then(|entry| entry.license_url.clone())
            .or_else(|| summary.and_then(|summary| summary.license_url.clone()));
        let id = details.id.clone();
        let verified = details.verified;
        let downloads = details.downloads;
        let note = match &details.source {
            RowSource::Cli(_) => Some("Details are not available for this source."),
            _ => match details.state {
                DetailState::Unavailable => Some("Details are not available for this package."),
                _ => None,
            },
        };
        let failure = match &details.state {
            DetailState::Failed(message) => Some(message.clone()),
            _ => None,
        };
        let loading = matches!(details.state, DetailState::Loading);
        let readme = match &details.readme {
            Readme::Ready(markdown) => Some(markdown.clone()),
            _ => None,
        };
        let readme_loading = matches!(details.readme, Readme::Loading);
        let vulnerabilities = self.vulnerability_notes();
        let deprecation = self.deprecation_note();
        let checklist = self
            .render_project_checklist(details, cx)
            .into_any_element();
        let dependencies = self.render_dependencies(window, cx);
        let actions = self.render_actions(window, cx).into_any_element();
        let icon = self.render_icon(&id, px(48.));
        v_flex()
            .id("nuget-details")
            .size_full()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(
                h_flex().gap_3().child(icon).child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(Headline::new(id).size(HeadlineSize::Medium))
                                .when(verified, |this| {
                                    this.child(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::Small)
                                            .color(Color::Accent),
                                    )
                                }),
                        )
                        .when(!authors.is_empty(), |this| {
                            this.child(Label::new(authors.join(", ")).color(Color::Muted))
                        })
                        .when_some(downloads, |this, downloads| {
                            this.child(
                                Label::new(format!("{} downloads", format_downloads(downloads)))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                ),
            )
            .when(loading, |this| {
                this.child(Label::new("Loading details...").color(Color::Muted))
            })
            .when_some(note, |this, note| {
                this.child(Label::new(note).size(LabelSize::Small).color(Color::Muted))
            })
            .when_some(failure, |this, message| {
                this.child(
                    Label::new(format!("Could not load the details: {message}"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when_some(description, |this, description| {
                this.child(Label::new(description))
            })
            .child(
                h_flex()
                    .gap_1()
                    .when_some(project_url, |this, url| {
                        this.child(link_button("nuget-project-url", "Project", url))
                    })
                    .when_some(license, |this, url| {
                        this.child(link_button("nuget-license", "License", url))
                    }),
            )
            .children(
                vulnerabilities
                    .into_iter()
                    .enumerate()
                    .map(|(index, (label, url))| {
                        Callout::new()
                            .severity(Severity::Error)
                            .icon(IconName::Warning)
                            .title(format!("Vulnerability: {label}"))
                            .description(url.clone())
                            .actions_slot(
                                Button::new(("nuget-advisory", index), "Open advisory")
                                    .style(ButtonStyle::Outlined)
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                    }),
            )
            .when_some(deprecation, |this, note| {
                let mut description = note.message.clone().unwrap_or_default();
                if let Some(alternative) = &note.alternative {
                    if !description.is_empty() {
                        description.push(' ');
                    }
                    description.push_str(&format!("Use {alternative} instead."));
                }
                this.child(
                    Callout::new()
                        .severity(Severity::Warning)
                        .icon(IconName::Warning)
                        .title(format!("Deprecated: {}", note.reasons.join(", ")))
                        .when(!description.is_empty(), |callout| {
                            callout.description(description)
                        }),
                )
            })
            .child(actions)
            .child(checklist)
            .when_some(dependencies, |this, dependencies| this.child(dependencies))
            .when(readme_loading, |this| {
                this.child(Label::new("Loading the readme...").color(Color::Muted))
            })
            .when_some(readme, |this, markdown| {
                this.child(Divider::horizontal()).child(
                    MarkdownElement::new(
                        markdown,
                        MarkdownStyle::themed(MarkdownFont::Preview, window, cx),
                    )
                    .on_url_click(|url, _, cx| cx.open_url(&url)),
                )
            })
            .into_any_element()
    }
}

impl Render for NuGetPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.render_list(window, cx);
        let details = self.render_details(window, cx);
        let footer = self.list_footer();
        v_flex()
            .key_context("NuGetPage")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_toolbar(window, cx))
            .child(self.render_notices(cx))
            .child(self.render_notes(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .w_2_5()
                            .min_w(px(280.))
                            .h_full()
                            .child(div().flex_1().min_h_0().child(list))
                            .when_some(footer, |this, text| {
                                this.child(div().px_4().py_2().child(
                                    Label::new(text).size(LabelSize::Small).color(Color::Muted),
                                ))
                            }),
                    )
                    .child(Divider::vertical())
                    .child(div().flex_1().min_w_0().h_full().child(details)),
            )
    }
}

#[cfg(test)]
impl NuGetPage {
    pub(crate) fn icon_cache(&self) -> &Entity<IconCache> {
        &self.icon_cache
    }

    pub(crate) fn advisory_package_count(&self) -> usize {
        self.knowledge
            .vulnerabilities
            .as_ref()
            .map_or(0, VulnerabilityData::package_count)
    }

    pub(crate) fn icon_of(&self, id: &str) -> Option<String> {
        self.icons
            .get(&id.to_ascii_lowercase())
            .map(|url| url.to_string())
    }

    /// Everything the page shows as text, for tests that look for text that must not appear.
    pub(crate) fn visible_text(&self, cx: &App) -> String {
        let mut text = vec![self.empty_message(cx)];
        text.extend(
            self.rows
                .iter()
                .map(|row| format!("{} {}", row.id, row.subtitle)),
        );
        text.extend(self.notices().iter().map(Notice::text));
        text.extend(self.list_footer());
        text.extend(
            self.sources
                .iter()
                .map(|source| format!("{} {}", source.name, source.url)),
        );
        if let Some(details) = &self.details {
            text.push(details.id.clone());
            text.extend(details.versions.clone());
            text.extend(details.summary.iter().flat_map(|summary| {
                summary
                    .description
                    .iter()
                    .cloned()
                    .chain(summary.authors.clone())
            }));
        }
        text.extend(
            self.vulnerability_notes()
                .into_iter()
                .map(|(label, url)| format!("{label} {url}")),
        );
        text.join("\n")
    }
}
