use std::collections::{HashMap, HashSet};

use crate::xml::normalize_path;
use crate::{InstalledPackage, ProjectFile, Solution, SolutionFile, SolutionItem, SolutionProject};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectFilesMode {
    ProjectFiles,
    AllFiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeEntryKind {
    File,
    Directory,
    UnloadedDirectory,
}

/// One worktree entry, in the order the panel sorts them (parents before children).
#[derive(Debug, Clone, Copy)]
pub struct TreeEntry<'a> {
    /// Relative to the worktree root, `/` separators.
    pub path: &'a str,
    pub kind: TreeEntryKind,
}

/// The identity of a row; the caller turns it into an entry id. Never contains a position in a list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    /// Path of solution-folder names, `Modules` or `A/B`. Not a disk path.
    Folder { path: String },
    /// `path` is the csproj path as written in the solution, normalised (`/` separators); it is
    /// the identity. `directory` is the on-disk spelling of the directory entry this row stands
    /// for, `None` for a detached row.
    Project {
        path: String,
        directory: Option<String>,
    },
    /// A "Solution Items" file; `path` as written in the solution file.
    SolutionFile { path: String },
    /// A file or directory under a project directory, on-disk spelling.
    Entry { path: String },
    /// A row of the Dependencies node of a project. `project` is the csproj path of the owning
    /// project, as in `Project`. Fabricated, like folders.
    Dependency {
        project: String,
        node: DependencyNode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DependencyNode {
    /// The "Dependencies" row, the first child of a project.
    Root,
    /// The "Packages" group.
    Packages,
    /// The "Projects" group.
    Projects,
    /// A package of the "Packages" group, by id.
    Package(String),
    /// A project reference of the "Projects" group, as the csproj writes it (normalised).
    ProjectReference(String),
}

/// What the Dependencies node of one project lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectDependencies {
    /// One entry per package id, sorted by id.
    pub packages: Vec<DependencyPackage>,
    /// The `ProjectReference` paths, normalised, relative to the csproj, sorted by file name.
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyPackage {
    pub id: String,
    /// What `installed_packages` resolved, raw (for example `[7.2.2]`); `None` when no version
    /// is declared anywhere.
    pub version: Option<String>,
}

impl ProjectDependencies {
    /// `packages` is `installed_packages` of the project text with the central versions applied;
    /// a package listed twice (once per target framework) shows once, with the first version.
    pub fn new(packages: &[InstalledPackage], project_references: &[String]) -> Self {
        let mut listed: Vec<DependencyPackage> = Vec::new();
        for package in packages {
            match listed
                .iter_mut()
                .find(|existing| existing.id.eq_ignore_ascii_case(&package.id))
            {
                Some(existing) => {
                    if existing.version.is_none() {
                        existing.version = package.requested_version.clone();
                    }
                }
                None => listed.push(DependencyPackage {
                    id: package.id.clone(),
                    version: package.requested_version.clone(),
                }),
            }
        }
        listed.sort_by_cached_key(|package| package.id.to_ascii_lowercase());
        let mut projects: Vec<String> = Vec::new();
        for reference in project_references {
            if !projects
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(reference))
            {
                projects.push(reference.clone());
            }
        }
        projects.sort_by_cached_key(|reference| {
            reference
                .rsplit_once('/')
                .map_or(reference.as_str(), |(_, name)| name)
                .to_ascii_lowercase()
        });
        Self {
            packages: listed,
            projects,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty() && self.projects.is_empty()
    }
}

/// The path of the project a `ProjectReference` of `project_path` names, in the spelling of the
/// solution file: relative to the solution directory, `..` and `.` folded away. A reference that
/// leaves the solution directory keeps leading `../`.
pub fn resolve_project_reference(project_path: &str, reference: &str) -> String {
    let mut parts: Vec<&str> = directory_of(project_path)
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in reference.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else {
                    parts.push("..");
                }
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Normal,
    Muted,
    Missing,
    /// A project whose file exists but lies outside the worktree, so the worktree snapshot cannot
    /// list its content.
    Outside,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionRow {
    pub key: RowKey,
    /// 1 for rows directly under the root row.
    pub depth: usize,
    pub state: RowState,
    /// `Some` for folders, projects and directories; `None` for files.
    pub expanded: Option<bool>,
}

struct PlannedProject<'a> {
    key: RowKey,
    state: RowState,
    /// On-disk spelling of the directory the content lives under; empty for a root-level project.
    base: String,
    has_children: bool,
    project_file: Option<&'a ProjectFile>,
    /// `None` when the project lists no package and no project.
    dependencies: Option<&'a ProjectDependencies>,
}

struct RowBuilder<'a> {
    entries: &'a [TreeEntry<'a>],
    files_mode: ProjectFilesMode,
    is_expanded: &'a dyn Fn(&RowKey) -> bool,
    plans: HashMap<*const SolutionProject, PlannedProject<'a>>,
    /// Lowercase directory paths that belong to some project.
    claimed: HashSet<String>,
    /// Lowercase paths shown by a solution-item row or claimed by a project. Content of a project never repeats them.
    seen: HashSet<String>,
    /// The first occurrence of every present solution-item file, by address.
    first_items: HashSet<*const SolutionFile>,
    rows: Vec<SolutionRow>,
}

/// Rows beneath the root row, depth first, in document order. Never panics on odd input.
/// `project_files` and `dependencies` are parallel to `solution.projects()`; `None` = csproj
/// unreadable or missing. `outside_projects` says, for the normalised path of a project that
/// lies outside the worktree (`../` prefix), whether its file exists; the caller checked that
/// through the file system.
pub fn solution_tree_rows<'a>(
    solution: &'a Solution,
    project_files: &[Option<&'a ProjectFile>],
    dependencies: &[Option<&'a ProjectDependencies>],
    outside_projects: &dyn Fn(&str) -> bool,
    entries: &'a [TreeEntry<'a>],
    files_mode: ProjectFilesMode,
    is_expanded: &'a dyn Fn(&RowKey) -> bool,
) -> Vec<SolutionRow> {
    let lookup = entry_lookup(entries);
    let mut builder = RowBuilder {
        entries,
        files_mode,
        is_expanded,
        plans: HashMap::new(),
        claimed: HashSet::new(),
        seen: HashSet::new(),
        first_items: HashSet::new(),
        rows: Vec::new(),
    };
    builder.plan_projects(
        solution,
        project_files,
        dependencies,
        outside_projects,
        &lookup,
    );
    builder.plan_solution_items(&solution.items, &lookup);
    builder.emit_items(&solution.items, 1, "");
    builder.rows
}

/// The key every project row gets, in `solution.projects()` order, whether or not its row is
/// shown. The `directory` of a key tells which projects own a directory and which are detached.
pub fn planned_project_keys(solution: &Solution, entries: &[TreeEntry<'_>]) -> Vec<RowKey> {
    let lookup = entry_lookup(entries);
    let is_expanded = |_: &RowKey| false;
    let mut builder = RowBuilder {
        entries,
        files_mode: ProjectFilesMode::AllFiles,
        is_expanded: &is_expanded,
        plans: HashMap::new(),
        claimed: HashSet::new(),
        seen: HashSet::new(),
        first_items: HashSet::new(),
        rows: Vec::new(),
    };
    builder.plan_projects(solution, &[], &[], &|_| false, &lookup);
    solution
        .projects()
        .into_iter()
        .filter_map(|project| builder.plans.remove(&std::ptr::from_ref(project)))
        .map(|plan| plan.key)
        .collect()
}

fn entry_lookup<'a>(entries: &[TreeEntry<'a>]) -> HashMap<String, TreeEntry<'a>> {
    let mut lookup = HashMap::with_capacity(entries.len());
    for entry in entries {
        lookup
            .entry(entry.path.to_ascii_lowercase())
            .or_insert(*entry);
    }
    lookup
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn is_file(lookup: &HashMap<String, TreeEntry<'_>>, path: &str) -> bool {
    !path.starts_with("../")
        && lookup
            .get(&path.to_ascii_lowercase())
            .is_some_and(|entry| entry.kind == TreeEntryKind::File)
}

impl<'a> RowBuilder<'a> {
    fn plan_projects(
        &mut self,
        solution: &'a Solution,
        project_files: &[Option<&'a ProjectFile>],
        dependencies: &[Option<&'a ProjectDependencies>],
        outside_projects: &dyn Fn(&str) -> bool,
        lookup: &HashMap<String, TreeEntry<'a>>,
    ) {
        for (index, project) in solution.projects().into_iter().enumerate() {
            let csproj = normalize_path(&project.path);
            let directory = directory_of(&csproj);
            let project_file = project_files.get(index).copied().flatten();
            let dependencies = dependencies
                .get(index)
                .copied()
                .flatten()
                .filter(|dependencies| !dependencies.is_empty());
            let plan = if csproj.starts_with("../") && outside_projects(&csproj) {
                PlannedProject {
                    key: RowKey::Project {
                        path: csproj,
                        directory: None,
                    },
                    state: RowState::Outside,
                    base: String::new(),
                    has_children: dependencies.is_some(),
                    project_file: None,
                    dependencies,
                }
            } else if !is_file(lookup, &csproj) {
                PlannedProject {
                    key: RowKey::Project {
                        path: csproj,
                        directory: None,
                    },
                    state: RowState::Missing,
                    base: String::new(),
                    has_children: false,
                    project_file: None,
                    dependencies: None,
                }
            } else {
                let directory_key = directory.to_ascii_lowercase();
                let directory_entry = lookup.get(&directory_key).filter(|entry| {
                    !directory.is_empty()
                        && entry.kind != TreeEntryKind::File
                        && !self.claimed.contains(&directory_key)
                });
                let on_disk_directory = directory_entry.map(|entry| entry.path.to_string());
                if on_disk_directory.is_some() {
                    self.claimed.insert(directory_key.clone());
                    self.seen.insert(directory_key);
                }
                PlannedProject {
                    has_children: on_disk_directory.is_some() || directory.is_empty(),
                    base: on_disk_directory.clone().unwrap_or_default(),
                    key: RowKey::Project {
                        path: csproj,
                        directory: on_disk_directory,
                    },
                    state: RowState::Normal,
                    project_file,
                    dependencies,
                }
            };
            self.plans.insert(std::ptr::from_ref(project), plan);
        }
    }

    fn plan_solution_items(
        &mut self,
        items: &'a [SolutionItem],
        lookup: &HashMap<String, TreeEntry<'a>>,
    ) {
        for item in items {
            match item {
                SolutionItem::Folder(folder) => self.plan_solution_items(&folder.items, lookup),
                SolutionItem::Project(_) => {}
                SolutionItem::File(file) => {
                    let path = normalize_path(&file.path);
                    if is_file(lookup, &path) && self.seen.insert(path.to_ascii_lowercase()) {
                        self.first_items.insert(std::ptr::from_ref(file));
                    }
                }
            }
        }
    }

    /// Folders first, then projects, then files; each group by name without regard to case.
    fn emit_items(&mut self, items: &'a [SolutionItem], depth: usize, folder_path: &str) {
        let mut ordered: Vec<&'a SolutionItem> = items.iter().collect();
        ordered.sort_by_cached_key(|item| match item {
            SolutionItem::Folder(folder) => (0, folder.name.to_lowercase()),
            SolutionItem::Project(project) => (1, project.name.to_lowercase()),
            SolutionItem::File(file) => (2, normalize_path(&file.path).to_lowercase()),
        });
        for item in ordered {
            match item {
                SolutionItem::Folder(folder) => {
                    let path = if folder_path.is_empty() {
                        folder.name.clone()
                    } else {
                        format!("{folder_path}/{}", folder.name)
                    };
                    let key = RowKey::Folder { path: path.clone() };
                    let expanded = (self.is_expanded)(&key);
                    self.rows.push(SolutionRow {
                        key,
                        depth,
                        state: RowState::Normal,
                        expanded: Some(expanded),
                    });
                    if expanded {
                        self.emit_items(&folder.items, depth + 1, &path);
                    }
                }
                SolutionItem::File(file) => {
                    let present = self.first_items.contains(&std::ptr::from_ref(file));
                    let state = if present {
                        RowState::Normal
                    } else if self
                        .seen
                        .contains(&normalize_path(&file.path).to_ascii_lowercase())
                    {
                        continue;
                    } else {
                        RowState::Missing
                    };
                    self.rows.push(SolutionRow {
                        key: RowKey::SolutionFile {
                            path: normalize_path(&file.path),
                        },
                        depth,
                        state,
                        expanded: None,
                    });
                }
                SolutionItem::Project(project) => self.emit_project(project, depth),
            }
        }
    }

    fn emit_project(&mut self, project: &SolutionProject, depth: usize) {
        let Some(plan) = self.plans.get(&std::ptr::from_ref(project)) else {
            return;
        };
        let expanded = plan.has_children.then(|| (self.is_expanded)(&plan.key));
        self.rows.push(SolutionRow {
            key: plan.key.clone(),
            depth,
            state: plan.state,
            expanded,
        });
        if expanded == Some(true) {
            let mut rows = self.dependency_rows(plan, depth);
            if plan.state != RowState::Outside {
                rows.extend(self.project_content(plan, depth));
            }
            self.rows.extend(rows);
        }
    }

    /// The Dependencies row, then its groups and their entries while expanded. Empty groups are
    /// left out.
    fn dependency_rows(&self, plan: &PlannedProject<'a>, project_depth: usize) -> Vec<SolutionRow> {
        let (Some(dependencies), RowKey::Project { path, .. }) = (plan.dependencies, &plan.key)
        else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if !self.push_dependency_row(&mut rows, path, DependencyNode::Root, project_depth + 1) {
            return rows;
        }
        if !dependencies.packages.is_empty()
            && self.push_dependency_row(
                &mut rows,
                path,
                DependencyNode::Packages,
                project_depth + 2,
            )
        {
            for package in &dependencies.packages {
                let node = DependencyNode::Package(package.id.clone());
                self.push_dependency_row(&mut rows, path, node, project_depth + 3);
            }
        }
        if !dependencies.projects.is_empty()
            && self.push_dependency_row(
                &mut rows,
                path,
                DependencyNode::Projects,
                project_depth + 2,
            )
        {
            for reference in &dependencies.projects {
                let node = DependencyNode::ProjectReference(reference.clone());
                self.push_dependency_row(&mut rows, path, node, project_depth + 3);
            }
        }
        rows
    }

    /// Whether the row just pushed is expanded; entries are never expandable.
    fn push_dependency_row(
        &self,
        rows: &mut Vec<SolutionRow>,
        project: &str,
        node: DependencyNode,
        depth: usize,
    ) -> bool {
        let key = RowKey::Dependency {
            project: project.to_string(),
            node,
        };
        let expandable = matches!(
            key,
            RowKey::Dependency {
                node: DependencyNode::Root | DependencyNode::Packages | DependencyNode::Projects,
                ..
            }
        );
        let expanded = expandable.then(|| (self.is_expanded)(&key));
        rows.push(SolutionRow {
            key,
            depth,
            state: RowState::Normal,
            expanded,
        });
        expanded == Some(true)
    }

    fn project_content(&self, plan: &PlannedProject<'a>, project_depth: usize) -> Vec<SolutionRow> {
        let base = plan.base.as_str();
        let candidates: Vec<(&TreeEntry<'a>, &str)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let relative = if base.is_empty() {
                    Some(entry.path)
                } else {
                    entry
                        .path
                        .strip_prefix(base)
                        .and_then(|rest| rest.strip_prefix('/'))
                }?;
                (!relative.is_empty() && self.is_owned(entry.path, base))
                    .then_some((entry, relative))
            })
            .collect();

        let membership = plan
            .project_file
            .map(|project_file| Membership::new(project_file, &candidates));
        let mut hidden: HashSet<&str> = HashSet::new();
        let mut rows = Vec::new();
        for (index, (entry, relative)) in candidates.iter().enumerate() {
            if has_hidden_ancestor(entry.path, base, &hidden) {
                continue;
            }
            let all_files = self.files_mode == ProjectFilesMode::AllFiles;
            let (shown, state) = match (entry.kind, &membership) {
                (_, None) => (true, RowState::Normal),
                (TreeEntryKind::File, Some(membership)) => {
                    let member = membership.is_file_member(index);
                    (
                        all_files || member,
                        if member {
                            RowState::Normal
                        } else {
                            RowState::Muted
                        },
                    )
                }
                (_, Some(membership)) => {
                    let visible = membership.directory_visible(relative);
                    (
                        all_files || visible,
                        if visible {
                            RowState::Normal
                        } else {
                            RowState::Muted
                        },
                    )
                }
            };
            if !shown {
                hidden.insert(entry.path);
                continue;
            }
            let state = if all_files { state } else { RowState::Normal };
            let key = RowKey::Entry {
                path: entry.path.to_string(),
            };
            let expanded = (entry.kind != TreeEntryKind::File).then(|| (self.is_expanded)(&key));
            if expanded == Some(false) {
                hidden.insert(entry.path);
            }
            rows.push(SolutionRow {
                key,
                depth: project_depth + relative.matches('/').count() + 1,
                state,
                expanded,
            });
        }
        rows
    }

    /// Whether `path` may be shown under the project whose content lives in `base`: not a
    /// solution item, and not a directory another project claimed or anything below one.
    fn is_owned(&self, path: &str, base: &str) -> bool {
        if self.seen.contains(&path.to_ascii_lowercase()) {
            return false;
        }
        !path
            .match_indices('/')
            .map(|(index, _)| path.get(..index).unwrap_or_default())
            .filter(|prefix| prefix.len() > base.len())
            .any(|prefix| self.claimed.contains(&prefix.to_ascii_lowercase()))
    }
}

fn has_hidden_ancestor(path: &str, base: &str, hidden: &HashSet<&str>) -> bool {
    path.match_indices('/')
        .map(|(index, _)| path.get(..index).unwrap_or_default())
        .filter(|prefix| prefix.len() > base.len())
        .any(|prefix| hidden.contains(prefix))
}

/// What the project file says about the files of one project directory. Directories are keyed by
/// their path relative to the project directory.
struct Membership<'a> {
    project_file: &'a ProjectFile,
    member_files: Vec<bool>,
    directories_with_files: HashSet<&'a str>,
    directories_with_members: HashSet<&'a str>,
}

impl<'a> Membership<'a> {
    fn new(project_file: &'a ProjectFile, candidates: &[(&TreeEntry<'a>, &'a str)]) -> Self {
        let mut membership = Membership {
            project_file,
            member_files: vec![false; candidates.len()],
            directories_with_files: HashSet::new(),
            directories_with_members: HashSet::new(),
        };
        for (index, (entry, relative)) in candidates.iter().enumerate() {
            if entry.kind != TreeEntryKind::File {
                continue;
            }
            let member = project_file.includes(relative, &[]);
            if let Some(slot) = membership.member_files.get_mut(index) {
                *slot = member;
            }
            for (separator, _) in relative.match_indices('/') {
                let directory = relative.get(..separator).unwrap_or_default();
                membership.directories_with_files.insert(directory);
                if member {
                    membership.directories_with_members.insert(directory);
                }
            }
        }
        membership
    }

    fn is_file_member(&self, candidate_index: usize) -> bool {
        self.member_files
            .get(candidate_index)
            .copied()
            .unwrap_or(false)
    }

    /// A directory is shown when a member lies below it, or when no file lies below it and the
    /// project would include a file created in it (so `bin` and `obj` stay hidden and a folder
    /// the user just created stays visible). A directory whose files are not loaded is judged by
    /// the same probe.
    fn directory_visible(&self, relative: &str) -> bool {
        let probe = || self.project_file.includes(&format!("{relative}/x"), &[]);
        if self.directories_with_members.contains(relative) {
            true
        } else {
            !self.directories_with_files.contains(relative) && probe()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find_solution_files;
    use crate::test_support::{mark_unloaded, tree_entries};
    use pretty_assertions::assert_eq;
    use std::time::Instant;

    // zed-dotnet-plan/design/fixtures/W2/VendorSmart.Core.Api.slnx (a copy of
    // zed-dotnet-target/VendorSmart.Core.Api.slnx)
    const REAL_SLNX: &str = include_str!("../fixtures/VendorSmart.Core.Api.slnx");
    // zed-dotnet-plan/design/fixtures/W2/worktree-files.target.txt:
    // `git -C zed-dotnet-target ls-files -co --exclude-standard`
    const TARGET_FILES: &str = include_str!("../fixtures/worktree-files.target.txt");
    // zed-dotnet-plan/design/fixtures/W2/csproj.<Project>.csproj, copied from zed-dotnet-target
    const APP_HOST_CSPROJ: &str =
        include_str!("../fixtures/csproj.VendorSmart.Core.Api.AppHost.csproj");
    const COMMON_API_CSPROJ: &str =
        include_str!("../fixtures/csproj.VendorSmart.Core.Common.Api.csproj");
    const EXPORT_TO_EXCEL_CSPROJ: &str =
        include_str!("../fixtures/csproj.GridSystems.Ecosystem.ExportToExcel.csproj");
    const VENDORS_CSPROJ: &str = include_str!("../fixtures/csproj.VendorSmart.Core.Vendors.csproj");
    // zed-dotnet-plan/design/fixtures/W2/msbuild-members.<Project>.txt: `dotnet msbuild
    // <Project>.csproj -nologo -getItem:Compile,None,Content,EmbeddedResource` in zed-dotnet-target
    const COMMON_API_MEMBERS: &str =
        include_str!("../fixtures/msbuild-members.VendorSmart.Core.Common.Api.txt");
    const EXPORT_TO_EXCEL_MEMBERS: &str =
        include_str!("../fixtures/msbuild-members.GridSystems.Ecosystem.ExportToExcel.txt");
    // zed-dotnet-plan/design/fixtures/W2/Sample.generated.sln (generated by `dotnet new sln --format sln`)
    const SAMPLE_SLN: &str = include_str!("../fixtures/Sample.generated.sln");
    // synthetic: zed-dotnet-plan/design/fixtures/W2/synthetic.edge.slnx
    const EDGE_SLNX: &str = include_str!("../fixtures/synthetic.edge.slnx");
    // synthetic: zed-dotnet-plan/design/fixtures/W2/synthetic.root-first.slnx
    const ROOT_FIRST_SLNX: &str = include_str!("../fixtures/synthetic.root-first.slnx");
    // synthetic: zed-dotnet-plan/design/fixtures/W2/synthetic.multi-solution.root-listing.txt
    const MULTI_SOLUTION_LISTING: &str =
        include_str!("../fixtures/synthetic.multi-solution.root-listing.txt");

    const SYNTHETIC_SDK_CSPROJ: &str = "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>";
    const APP_HOST: &str = "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj";

    fn solution(path: &str, text: &str) -> Solution {
        Solution::parse(path, text).unwrap()
    }

    fn real_solution() -> Solution {
        solution("VendorSmart.Core.Api.slnx", REAL_SLNX)
    }

    fn target_entries() -> Vec<(String, TreeEntryKind)> {
        let paths: Vec<&str> = TARGET_FILES
            .lines()
            .filter(|line| !line.is_empty())
            .collect();
        tree_entries(&paths)
    }

    fn tree<'a>(entries: &'a [(String, TreeEntryKind)]) -> Vec<TreeEntry<'a>> {
        entries
            .iter()
            .map(|(path, kind)| TreeEntry { path, kind: *kind })
            .collect()
    }

    /// Parses the csproj text of every project whose path is in `texts`; the others are `None`.
    fn parse_projects(solution: &Solution, texts: &[(&str, &str)]) -> Vec<Option<ProjectFile>> {
        solution
            .projects()
            .iter()
            .map(|project| {
                texts
                    .iter()
                    .find(|(path, _)| *path == project.path)
                    .map(|(_, text)| ProjectFile::parse(text).unwrap())
            })
            .collect()
    }

    fn rows_with(
        solution: &Solution,
        project_files: &[Option<ProjectFile>],
        entries: &[(String, TreeEntryKind)],
        mode: ProjectFilesMode,
        is_expanded: &dyn Fn(&RowKey) -> bool,
    ) -> Vec<SolutionRow> {
        rows_with_dependencies(solution, project_files, &[], entries, mode, is_expanded)
    }

    fn rows_with_dependencies(
        solution: &Solution,
        project_files: &[Option<ProjectFile>],
        dependencies: &[Option<ProjectDependencies>],
        entries: &[(String, TreeEntryKind)],
        mode: ProjectFilesMode,
        is_expanded: &dyn Fn(&RowKey) -> bool,
    ) -> Vec<SolutionRow> {
        let references: Vec<Option<&ProjectFile>> =
            project_files.iter().map(Option::as_ref).collect();
        let dependencies: Vec<Option<&ProjectDependencies>> =
            dependencies.iter().map(Option::as_ref).collect();
        let entries = tree(entries);
        solution_tree_rows(
            solution,
            &references,
            &dependencies,
            &|_| false,
            &entries,
            mode,
            is_expanded,
        )
    }

    fn folders_only(key: &RowKey) -> bool {
        matches!(key, RowKey::Folder { .. })
    }

    fn everything(_: &RowKey) -> bool {
        true
    }

    fn project_key(path: &str, directory: Option<&str>) -> RowKey {
        RowKey::Project {
            path: path.to_string(),
            directory: directory.map(str::to_string),
        }
    }

    fn entry_key(path: &str) -> RowKey {
        RowKey::Entry {
            path: path.to_string(),
        }
    }

    /// One line per row: indentation by depth, a marker for the key kind, the path, the
    /// expansion arrow and the state.
    fn describe(rows: &[SolutionRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let (marker, name) = match &row.key {
                    RowKey::Folder { path } => ("folder", path.as_str()),
                    RowKey::Project { path, directory } => (
                        if directory.is_some() {
                            "project"
                        } else {
                            "detached"
                        },
                        path.as_str(),
                    ),
                    RowKey::SolutionFile { path } => ("item", path.as_str()),
                    RowKey::Entry { path } => ("entry", path.as_str()),
                    RowKey::Dependency { node, .. } => match node {
                        DependencyNode::Root => ("dependencies", ""),
                        DependencyNode::Packages => ("packages", ""),
                        DependencyNode::Projects => ("projects", ""),
                        DependencyNode::Package(id) => ("package", id.as_str()),
                        DependencyNode::ProjectReference(path) => ("reference", path.as_str()),
                    },
                };
                let arrow = match row.expanded {
                    Some(true) => " v",
                    Some(false) => " >",
                    None => "",
                };
                let state = match row.state {
                    RowState::Normal => "",
                    RowState::Muted => " (muted)",
                    RowState::Missing => " (missing)",
                    RowState::Outside => " (outside)",
                };
                format!(
                    "{}{marker} {name}{arrow}{state}",
                    "  ".repeat(row.depth.saturating_sub(1))
                )
            })
            .collect()
    }

    fn row_index(rows: &[SolutionRow], key: &RowKey) -> usize {
        rows.iter()
            .position(|row| &row.key == key)
            .unwrap_or_else(|| panic!("no row for {key:?}"))
    }

    fn app_host_key() -> RowKey {
        project_key(APP_HOST, Some("VendorSmart.Core.Api.AppHost"))
    }

    fn app_host_files() -> Vec<Option<ProjectFile>> {
        parse_projects(&real_solution(), &[(APP_HOST, APP_HOST_CSPROJ)])
    }

    fn expand_app_host(key: &RowKey) -> bool {
        folders_only(key) || *key == app_host_key()
    }

    #[test]
    fn real_solution_lists_folders_then_projects_then_items_by_name() {
        let solution = real_solution();
        let entries = target_entries();
        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );

        assert_eq!(rows.len(), 33, "{:#?}", describe(&rows));
        assert_eq!(
            rows[0],
            SolutionRow {
                key: RowKey::Folder {
                    path: "Common".into()
                },
                depth: 1,
                state: RowState::Normal,
                expanded: Some(true),
            }
        );
        let common_projects: Vec<&str> = rows[1..4]
            .iter()
            .map(|row| match &row.key {
                RowKey::Project { path, .. } => path.as_str(),
                other => panic!("expected a project, got {other:?}"),
            })
            .collect();
        assert_eq!(
            common_projects,
            [
                "VendorSmart.Core.Common/VendorSmart.Core.Common.csproj",
                "VendorSmart.Core.Common.Api/VendorSmart.Core.Common.Api.csproj",
                "VendorSmart.Core.Models/VendorSmart.Core.Models.csproj",
            ]
        );
        assert!(rows[1..4].iter().all(|row| row.depth == 2));
        let last_five: Vec<&str> = rows[28..]
            .iter()
            .map(|row| match &row.key {
                RowKey::Project { path, .. } => path.as_str(),
                other => panic!("expected a project, got {other:?}"),
            })
            .collect();
        assert_eq!(
            last_five,
            [
                "VendorCoreApi/VendorCoreApi.csproj",
                "VendorSmart.Common.FileStorage/VendorSmart.Common.FileStorage.csproj",
                APP_HOST,
                "VendorSmart.Core.Api.IntegrationTest/VendorSmart.Core.Api.IntegrationTest.csproj",
                "VendorSmart.Core.Api.UnitTest/VendorSmart.Core.Api.UnitTest.csproj",
            ]
        );
        assert!(rows[28..].iter().all(|row| row.depth == 1));
        assert!(rows.iter().all(|row| row.state != RowState::Missing));
        let readme = &rows[row_index(
            &rows,
            &RowKey::SolutionFile {
                path: "README.md".into(),
            },
        )];
        assert_eq!(readme.state, RowState::Normal);
        assert_eq!(readme.expanded, None);
    }

    #[test]
    fn solution_folder_collapsed_hides_children() {
        let solution = real_solution();
        let entries = target_entries();
        let modules = RowKey::Folder {
            path: "Modules".into(),
        };
        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|key| folders_only(key) && *key != modules,
        );

        assert_eq!(rows.len(), 25);
        assert_eq!(rows[row_index(&rows, &modules)].expanded, Some(false));
    }

    #[test]
    fn real_project_files_mode_hides_the_csproj_and_lists_members() {
        let solution = real_solution();
        let entries = target_entries();
        let rows = rows_with(
            &solution,
            &app_host_files(),
            &entries,
            ProjectFilesMode::ProjectFiles,
            &expand_app_host,
        );

        let start = row_index(&rows, &app_host_key());
        assert_eq!(rows[start].depth, 1);
        assert_eq!(
            describe(&rows[start + 1..start + 5]),
            [
                "  entry VendorSmart.Core.Api.AppHost/Properties >",
                "  entry VendorSmart.Core.Api.AppHost/AppHost.cs",
                "  entry VendorSmart.Core.Api.AppHost/appsettings.Development.json",
                "  entry VendorSmart.Core.Api.AppHost/appsettings.json",
            ]
        );
        assert!(rows[start + 1..start + 5].iter().all(|row| row.depth == 2));
        assert_eq!(
            rows[start + 5].key,
            project_key(
                "VendorSmart.Core.Api.IntegrationTest/VendorSmart.Core.Api.IntegrationTest.csproj",
                Some("VendorSmart.Core.Api.IntegrationTest")
            )
        );
    }

    #[test]
    fn real_all_files_mode_shows_the_csproj_muted() {
        let solution = real_solution();
        let entries = target_entries();
        let rows = rows_with(
            &solution,
            &app_host_files(),
            &entries,
            ProjectFilesMode::AllFiles,
            &expand_app_host,
        );

        let start = row_index(&rows, &app_host_key());
        let content = &rows[start + 1..start + 6];
        assert_eq!(
            describe(content),
            [
                "  entry VendorSmart.Core.Api.AppHost/Properties >",
                "  entry VendorSmart.Core.Api.AppHost/AppHost.cs",
                "  entry VendorSmart.Core.Api.AppHost/appsettings.Development.json",
                "  entry VendorSmart.Core.Api.AppHost/appsettings.json",
                "  entry VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj (muted)",
            ]
        );
        assert_ne!(
            rows[start + 6].key,
            entry_key("VendorSmart.Core.Api.AppHost/anything")
        );
    }

    #[test]
    fn real_members_equal_msbuild_for_common_api_and_export_to_excel() {
        for (directory, csproj_text, expected) in [
            (
                "VendorSmart.Core.Common.Api",
                COMMON_API_CSPROJ,
                COMMON_API_MEMBERS,
            ),
            (
                "GridSystems.Ecosystem.ExportToExcel",
                EXPORT_TO_EXCEL_CSPROJ,
                EXPORT_TO_EXCEL_MEMBERS,
            ),
        ] {
            let solution = real_solution();
            let csproj = format!("{directory}/{directory}.csproj");
            let project_files = parse_projects(&solution, &[(&csproj, csproj_text)]);
            let entries = target_entries();
            let rows = rows_with(
                &solution,
                &project_files,
                &entries,
                ProjectFilesMode::ProjectFiles,
                &everything,
            );

            let prefix = format!("{directory}/");
            let mut members: Vec<&str> = rows
                .iter()
                .filter_map(|row| match (&row.key, row.expanded) {
                    (RowKey::Entry { path }, None) => path.strip_prefix(&prefix),
                    _ => None,
                })
                .collect();
            members.sort_unstable();
            let mut expected: Vec<&str> = expected.lines().collect();
            expected.sort_unstable();
            assert_eq!(members, expected, "{directory}");
        }
    }

    #[test]
    fn expanded_directory_adds_children_with_depth_and_collapsed_hides_descendants() {
        let solution = real_solution();
        let entries = target_entries();
        let properties = entry_key("VendorSmart.Core.Api.AppHost/Properties");
        let expanded = rows_with(
            &solution,
            &app_host_files(),
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|key| expand_app_host(key) || *key == properties,
        );
        let collapsed = rows_with(
            &solution,
            &app_host_files(),
            &entries,
            ProjectFilesMode::ProjectFiles,
            &expand_app_host,
        );

        let launch_settings =
            entry_key("VendorSmart.Core.Api.AppHost/Properties/launchSettings.json");
        let index = row_index(&expanded, &launch_settings);
        assert_eq!(expanded[index].depth, 3);
        assert_eq!(expanded[index - 1].key, properties);
        assert_eq!(expanded[index - 1].expanded, Some(true));
        assert!(collapsed.iter().all(|row| row.key != launch_settings));
        assert_eq!(expanded.len(), collapsed.len() + 1);
    }

    fn vendors_solution() -> Solution {
        // synthetic
        solution(
            "Vendors.slnx",
            "<Solution><Project Path=\"Vendors/Vendors.csproj\" /></Solution>",
        )
    }

    const VENDORS_PROJECT: &str = "Vendors/Vendors.csproj";

    #[test]
    fn unloaded_ignored_directories_follow_the_membership_probe() {
        // synthetic entries: git-ignored directories are unloaded in a Zed worktree
        let solution = vendors_solution();
        let project_files = parse_projects(&solution, &[(VENDORS_PROJECT, VENDORS_CSPROJ)]);
        let mut entries = tree_entries(&[
            "Vendors/Vendors.csproj",
            "Vendors/a.cs",
            "Vendors/bin/",
            "Vendors/obj/",
            "Vendors/Handlers/",
        ]);
        mark_unloaded(
            &mut entries,
            &["Vendors/bin", "Vendors/obj", "Vendors/Handlers"],
        );

        let project_rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );
        let all_rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::AllFiles,
            &everything,
        );

        assert_eq!(
            describe(&project_rows),
            [
                "project Vendors/Vendors.csproj v",
                "  entry Vendors/Handlers v",
                "  entry Vendors/a.cs",
            ]
        );
        assert_eq!(
            describe(&all_rows),
            [
                "project Vendors/Vendors.csproj v",
                "  entry Vendors/bin v (muted)",
                "  entry Vendors/Handlers v",
                "  entry Vendors/obj v (muted)",
                "  entry Vendors/a.cs",
                "  entry Vendors/Vendors.csproj (muted)",
            ]
        );
    }

    #[test]
    fn loaded_directories_follow_the_member_rule_and_empty_ones_follow_the_probe() {
        // synthetic
        let solution = vendors_solution();
        let csproj = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><Compile Remove=\"OnlyExcluded/**\" /></ItemGroup></Project>";
        let project_files = parse_projects(&solution, &[(VENDORS_PROJECT, csproj)]);
        let entries = tree_entries(&[
            "Vendors/Vendors.csproj",
            "Vendors/Core/a.cs",
            "Vendors/OnlyExcluded/b.cs",
            "Vendors/NewFolder/",
            "Vendors/bin/",
            "Vendors/Sub/Deeper/",
        ]);

        let project_rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );
        let all_rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::AllFiles,
            &everything,
        );

        assert_eq!(
            describe(&project_rows),
            [
                "project Vendors/Vendors.csproj v",
                "  entry Vendors/Core v",
                "    entry Vendors/Core/a.cs",
                "  entry Vendors/NewFolder v",
                "  entry Vendors/Sub v",
                "    entry Vendors/Sub/Deeper v",
            ]
        );
        assert_eq!(
            describe(&all_rows),
            [
                "project Vendors/Vendors.csproj v",
                "  entry Vendors/bin v (muted)",
                "  entry Vendors/Core v",
                "    entry Vendors/Core/a.cs",
                "  entry Vendors/NewFolder v",
                "  entry Vendors/OnlyExcluded v (muted)",
                "    entry Vendors/OnlyExcluded/b.cs (muted)",
                "  entry Vendors/Sub v",
                "    entry Vendors/Sub/Deeper v",
                "  entry Vendors/Vendors.csproj (muted)",
            ]
        );
    }

    #[test]
    fn classic_sln_gives_the_same_nesting() {
        let solution = solution("Sample.sln", SAMPLE_SLN);
        let entries = tree_entries(&[
            "src/Lib.Core/Lib.Core.csproj",
            "src/Lib With Space/Lib With Space.csproj",
            "tests/App.Tests/App.Tests.csproj",
            "Tool/Tool.csproj",
        ]);

        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );

        assert_eq!(
            describe(&rows),
            [
                "folder Src v",
                "  folder Src/Nested v",
                "    project src/Lib With Space/Lib With Space.csproj >",
                "  project src/Lib.Core/Lib.Core.csproj >",
                "folder Tests v",
                "  project tests/App.Tests/App.Tests.csproj >",
                "project Tool/Tool.csproj >",
            ]
        );
    }

    #[test]
    fn implicit_parent_folder_is_a_row() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["Tools/First.csproj", "Tools/Second.csproj"]);

        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );

        assert_eq!(
            describe(&rows)[..4],
            [
                "folder A v",
                "  folder A/B v",
                "    project Tools/First.csproj >",
                "    detached Tools/Second.csproj",
            ]
        );
    }

    #[test]
    fn missing_project_and_project_outside_the_worktree_are_missing_rows() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["Root.csproj", "README.md"]);

        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        for path in ["Gone/Gone.csproj", "../Other/Other.csproj"] {
            let row = &rows[row_index(&rows, &project_key(path, None))];
            assert_eq!(row.state, RowState::Missing);
            assert_eq!(row.expanded, None);
            assert_eq!(row.depth, 1);
        }
        let gone = row_index(&rows, &project_key("Gone/Gone.csproj", None));
        assert_eq!(
            rows[gone + 1].key,
            project_key("../Other/Other.csproj", None)
        );
    }

    #[test]
    fn an_existing_project_outside_the_worktree_is_an_outside_row_with_dependencies_only() {
        // synthetic: the path `../Other/Other.csproj` comes from synthetic.edge.slnx
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["Root.csproj", "README.md"]);
        let references = vec![None; solution.projects().len()];
        let listed = ProjectDependencies::new(&[], &["../Lib/Lib.csproj".to_string()]);
        let dependencies: Vec<Option<&ProjectDependencies>> = solution
            .projects()
            .iter()
            .map(|project| (project.path == "../Other/Other.csproj").then_some(&listed))
            .collect();
        let outside = |path: &str| path == "../Other/Other.csproj";
        let entries = tree(&entries);
        let key = project_key("../Other/Other.csproj", None);

        let collapsed = solution_tree_rows(
            &solution,
            &references,
            &dependencies,
            &outside,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|_| false,
        );
        let expanded = solution_tree_rows(
            &solution,
            &references,
            &dependencies,
            &outside,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|candidate| candidate == &key || matches!(candidate, RowKey::Dependency { .. }),
        );

        let row = &collapsed[row_index(&collapsed, &key)];
        assert_eq!(row.state, RowState::Outside);
        assert_eq!(row.expanded, Some(false));
        let index = row_index(&expanded, &key);
        let below: Vec<&RowKey> = expanded[index + 1..]
            .iter()
            .take_while(|row| row.depth > expanded[index].depth)
            .map(|row| &row.key)
            .collect();
        assert!(
            below
                .iter()
                .all(|key| matches!(key, RowKey::Dependency { .. })),
            "{below:?}"
        );
        assert_eq!(below.len(), 3);
    }

    #[test]
    fn an_outside_project_without_dependencies_is_not_expandable() {
        // synthetic
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["Root.csproj"]);
        let references = vec![None; solution.projects().len()];
        let outside = |path: &str| path == "../Other/Other.csproj";
        let entries = tree(&entries);

        let rows = solution_tree_rows(
            &solution,
            &references,
            &[],
            &outside,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        let row = &rows[row_index(&rows, &project_key("../Other/Other.csproj", None))];
        assert_eq!(row.state, RowState::Outside);
        assert_eq!(row.expanded, None);
    }

    #[test]
    fn project_path_case_differences_resolve_to_the_disk_spelling() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let project_files = parse_projects(
            &solution,
            &[("vendors/Vendors.csproj", SYNTHETIC_SDK_CSPROJ)],
        );
        let entries = tree_entries(&["Vendors/Vendors.csproj", "Vendors/Handlers/a.cs"]);

        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        let index = row_index(
            &rows,
            &project_key("vendors/Vendors.csproj", Some("Vendors")),
        );
        assert_eq!(
            describe(&rows[index..index + 3]),
            [
                "project vendors/Vendors.csproj v",
                "  entry Vendors/Handlers v",
                "    entry Vendors/Handlers/a.cs",
            ]
        );
    }

    #[test]
    fn projects_sharing_a_directory_list_the_files_once() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let project_files = parse_projects(
            &solution,
            &[
                ("Tools/First.csproj", SYNTHETIC_SDK_CSPROJ),
                ("Tools/Second.csproj", SYNTHETIC_SDK_CSPROJ),
            ],
        );
        let entries = tree_entries(&["Tools/First.csproj", "Tools/Second.csproj", "Tools/a.cs"]);

        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        assert_eq!(
            describe(&rows)[..5],
            [
                "folder A v",
                "  folder A/B v",
                "    project Tools/First.csproj v",
                "      entry Tools/a.cs",
                "    detached Tools/Second.csproj",
            ]
        );
    }

    #[test]
    fn root_level_project_lists_root_children_except_claimed_subtrees() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let project_files = parse_projects(
            &solution,
            &[
                ("Root.csproj", SYNTHETIC_SDK_CSPROJ),
                ("Tools/First.csproj", SYNTHETIC_SDK_CSPROJ),
            ],
        );
        let entries = tree_entries(&[
            "Root.csproj",
            "Program.cs",
            "Tools/First.csproj",
            "Tools/Second.csproj",
            "Tools/a.cs",
            "README.md",
        ]);

        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        let root = row_index(&rows, &project_key("Root.csproj", None));
        assert_eq!(rows[root].expanded, Some(true));
        assert_eq!(
            describe(&rows[root..root + 2]),
            ["detached Root.csproj v", "  entry Program.cs"]
        );
        assert_eq!(rows[root + 1].key, entry_key("Program.cs"));
        assert_eq!(rows[root + 1].depth, 2);
        let under_root = rows[root + 1..]
            .iter()
            .take_while(|row| row.depth > 1)
            .count();
        assert_eq!(under_root, 1);
    }

    fn root_first_rows(root_expanded: bool, items_expanded: bool) -> Vec<SolutionRow> {
        // synthetic
        let solution = solution("synthetic.root-first.slnx", ROOT_FIRST_SLNX);
        let project_files = parse_projects(&solution, &[("Root.csproj", SYNTHETIC_SDK_CSPROJ)]);
        let entries = tree_entries(&["Root.csproj", "Program.cs", "README.md"]);
        rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|key| match key {
                RowKey::Project { .. } => root_expanded,
                RowKey::Folder { .. } => items_expanded,
                _ => true,
            },
        )
    }

    #[test]
    fn root_project_listed_before_the_solution_items_does_not_duplicate_them() {
        for root_expanded in [false, true] {
            for items_expanded in [false, true] {
                let rows = root_first_rows(root_expanded, items_expanded);
                let readme = RowKey::SolutionFile {
                    path: "README.md".into(),
                };
                let readme_rows = rows.iter().filter(|row| row.key == readme).count();
                assert_eq!(
                    readme_rows,
                    usize::from(items_expanded),
                    "root {root_expanded}, items {items_expanded}: {:#?}",
                    describe(&rows)
                );
                assert!(
                    rows.iter().all(|row| row.key != entry_key("README.md")),
                    "{:#?}",
                    describe(&rows)
                );
                let program = rows.iter().any(|row| row.key == entry_key("Program.cs"));
                assert_eq!(program, root_expanded, "{:#?}", describe(&rows));
                if items_expanded {
                    let described = describe(&rows);
                    assert_eq!(
                        described[..3],
                        [
                            "folder Items v",
                            "  item gone.txt (missing)",
                            "  item README.md"
                        ],
                        "{described:#?}"
                    );
                    assert!(described[3].starts_with("detached Root.csproj"));
                }
            }
        }
    }

    #[test]
    fn solution_items_missing_and_present() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["README.md"]);

        let rows = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );

        let readme = &rows[row_index(
            &rows,
            &RowKey::SolutionFile {
                path: "README.md".into(),
            },
        )];
        let gone = &rows[row_index(
            &rows,
            &RowKey::SolutionFile {
                path: "gone.txt".into(),
            },
        )];
        assert_eq!((readme.state, readme.depth), (RowState::Normal, 2));
        assert_eq!((gone.state, gone.expanded), (RowState::Missing, None));
    }

    #[test]
    fn a_present_file_listed_in_two_folders_is_a_row_once() {
        // synthetic
        let solution = solution(
            "Twice.slnx",
            "<Solution>\
             <Folder Name=\"/One/\"><File Path=\"README.md\" /><File Path=\"gone.txt\" /></Folder>\
             <Folder Name=\"/Two/\"><File Path=\"README.md\" /><File Path=\"gone.txt\" /></Folder>\
             </Solution>",
        );
        let entries = tree_entries(&["README.md"]);
        let readme = RowKey::SolutionFile {
            path: "README.md".into(),
        };
        let gone = RowKey::SolutionFile {
            path: "gone.txt".into(),
        };

        let both = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );
        let second_only = rows_with(
            &solution,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &|key| *key != RowKey::Folder { path: "One".into() },
        );

        assert_eq!(
            describe(&both),
            [
                "folder One v",
                "  item gone.txt (missing)",
                "  item README.md",
                "folder Two v",
                "  item gone.txt (missing)",
            ]
        );
        assert_eq!(both.iter().filter(|row| row.key == gone).count(), 2);
        assert_eq!(
            second_only.iter().filter(|row| row.key == readme).count(),
            0
        );
    }

    #[test]
    fn nested_project_directory_is_skipped_in_the_outer_project() {
        // synthetic
        let solution = solution(
            "Nested.slnx",
            "<Solution><Project Path=\"Outer/Outer.csproj\" /><Project Path=\"Outer/Inner/Inner.csproj\" /></Solution>",
        );
        let project_files = parse_projects(
            &solution,
            &[
                ("Outer/Outer.csproj", SYNTHETIC_SDK_CSPROJ),
                ("Outer/Inner/Inner.csproj", SYNTHETIC_SDK_CSPROJ),
            ],
        );
        let entries = tree_entries(&[
            "Outer/Outer.csproj",
            "Outer/x.cs",
            "Outer/Inner/Inner.csproj",
            "Outer/Inner/y.cs",
        ]);

        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        assert_eq!(
            describe(&rows),
            [
                "project Outer/Inner/Inner.csproj v",
                "  entry Outer/Inner/y.cs",
                "project Outer/Outer.csproj v",
                "  entry Outer/x.cs",
            ]
        );
    }

    fn assert_unique_paths_and_gentle_depth(rows: &[SolutionRow], context: &str) {
        let mut paths = HashSet::new();
        for row in rows {
            if let RowKey::Entry { path } | RowKey::SolutionFile { path } = &row.key
                && !matches!(row.state, RowState::Missing)
            {
                assert!(paths.insert(path.clone()), "{context}: {path} repeats");
            }
        }
        let mut previous_depth = 0;
        for row in rows {
            assert!(
                row.depth <= previous_depth + 1,
                "{context}: depth jumps to {} at {:?}",
                row.depth,
                row.key
            );
            previous_depth = row.depth;
        }
    }

    fn real_project_files(solution: &Solution) -> Vec<Option<ProjectFile>> {
        parse_projects(
            solution,
            &[
                (APP_HOST, APP_HOST_CSPROJ),
                (
                    "VendorSmart.Core.Common.Api/VendorSmart.Core.Common.Api.csproj",
                    COMMON_API_CSPROJ,
                ),
                (
                    "GridSystems.Ecosystem.ExportToExcel/GridSystems.Ecosystem.ExportToExcel.csproj",
                    EXPORT_TO_EXCEL_CSPROJ,
                ),
                (
                    "VendorSmart.Core.Vendors/VendorSmart.Core.Vendors.csproj",
                    VENDORS_CSPROJ,
                ),
            ],
        )
    }

    #[test]
    fn the_first_row_after_an_expanded_row_is_exactly_one_deeper_for_root_level_and_nested_projects()
     {
        let real = real_solution();
        let project_files = real_project_files(&real);
        let entries = target_entries();
        for mode in [ProjectFilesMode::ProjectFiles, ProjectFilesMode::AllFiles] {
            let rows = rows_with(&real, &project_files, &entries, mode, &everything);

            let mut root_level_projects = 0;
            let mut nested_projects = 0;
            for pair in rows.windows(2) {
                let (parent, next) = (&pair[0], &pair[1]);
                if parent.expanded == Some(true) {
                    assert_eq!(next.depth, parent.depth + 1, "{mode:?}: {:?}", parent.key);
                } else {
                    assert!(next.depth <= parent.depth, "{mode:?}: {:?}", parent.key);
                }
                if matches!(parent.key, RowKey::Project { .. }) && parent.expanded == Some(true) {
                    if parent.depth == 1 {
                        root_level_projects += 1;
                    } else {
                        nested_projects += 1;
                    }
                }
            }
            assert!(root_level_projects > 0 && nested_projects > 0, "{mode:?}");
        }
    }

    #[test]
    fn rows_never_repeat_a_path_and_depth_steps_by_at_most_one() {
        let real = real_solution();
        let project_files = real_project_files(&real);
        let entries = target_entries();
        for mode in [ProjectFilesMode::ProjectFiles, ProjectFilesMode::AllFiles] {
            let rows = rows_with(&real, &project_files, &entries, mode, &everything);
            assert_unique_paths_and_gentle_depth(&rows, &format!("real {mode:?}"));
        }

        // synthetic
        let edge = solution("synthetic.edge.slnx", EDGE_SLNX);
        let edge_files = parse_projects(
            &edge,
            &[
                ("Tools/First.csproj", SYNTHETIC_SDK_CSPROJ),
                ("Tools/Second.csproj", SYNTHETIC_SDK_CSPROJ),
                ("Root.csproj", SYNTHETIC_SDK_CSPROJ),
                ("vendors/Vendors.csproj", SYNTHETIC_SDK_CSPROJ),
            ],
        );
        let edge_entries = tree_entries(&[
            "Tools/First.csproj",
            "Tools/Second.csproj",
            "Tools/a.cs",
            "Tools/Deep/b.cs",
            "Root.csproj",
            "Program.cs",
            "README.md",
            "Vendors/Vendors.csproj",
            "Vendors/Handlers/c.cs",
        ]);
        let everything_rows = rows_with(
            &edge,
            &edge_files,
            &edge_entries,
            ProjectFilesMode::AllFiles,
            &everything,
        );
        let expandable: Vec<RowKey> = everything_rows
            .iter()
            .filter(|row| row.expanded.is_some())
            .map(|row| row.key.clone())
            .collect();
        assert!(expandable.len() >= 6, "{expandable:#?}");
        for mask in 0..(1_u32 << expandable.len()) {
            let expanded = |key: &RowKey| {
                expandable
                    .iter()
                    .position(|candidate| candidate == key)
                    .is_some_and(|bit| mask & (1 << bit) != 0)
            };
            for mode in [ProjectFilesMode::ProjectFiles, ProjectFilesMode::AllFiles] {
                let rows = rows_with(&edge, &edge_files, &edge_entries, mode, &expanded);
                assert_unique_paths_and_gentle_depth(&rows, &format!("edge mask {mask} {mode:?}"));
            }
        }
    }

    #[test]
    fn all_projects_expanded_on_the_real_target_is_fast() {
        let solution = real_solution();
        let project_files = real_project_files(&solution);
        let entries = target_entries();

        let started = Instant::now();
        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );
        let elapsed = started.elapsed();

        println!(
            "all 19 projects expanded: {} rows in {elapsed:?}",
            rows.len()
        );
        assert!(rows.len() > 2000);
        assert!(elapsed.as_millis() < 500, "{elapsed:?}");
    }

    // TEST-STAGE (W2 round 1) adversarial additions. All inputs are synthetic.

    fn adversarial_rows(slnx: &str, files: &[&str], expand_all: bool) -> Vec<SolutionRow> {
        let solution = solution("Adversarial.slnx", slnx);
        let texts: Vec<(String, &str)> = solution
            .projects()
            .iter()
            .map(|project| (project.path.clone(), SYNTHETIC_SDK_CSPROJ))
            .collect();
        let texts: Vec<(&str, &str)> = texts
            .iter()
            .map(|(path, text)| (path.as_str(), *text))
            .collect();
        let project_files = parse_projects(&solution, &texts);
        let entries = tree_entries(files);
        let rows = rows_with(
            &solution,
            &project_files,
            &entries,
            ProjectFilesMode::ProjectFiles,
            if expand_all {
                &everything
            } else {
                &folders_only
            },
        );
        // Invariants every layout must keep, whatever the input.
        let mut seen = std::collections::HashSet::new();
        for (index, row) in rows.iter().enumerate() {
            if let RowKey::Entry { path } | RowKey::SolutionFile { path } = &row.key
                && row.state != RowState::Missing
            {
                assert!(
                    seen.insert(path.clone()),
                    "repeated path {path}: {:#?}",
                    describe(&rows)
                );
            }
            if index > 0 {
                assert!(
                    row.depth <= rows[index - 1].depth + 1,
                    "{:#?}",
                    describe(&rows)
                );
            }
        }
        rows
    }

    #[test]
    fn windows_separators_in_project_paths_resolve_to_the_disk_entries() {
        let rows = adversarial_rows(
            "<Solution><Project Path=\"src\\App\\App.csproj\" /></Solution>",
            &["src/App/App.csproj", "src/App/Program.cs"],
            true,
        );
        assert!(
            rows.iter()
                .any(|row| row.key == entry_key("src/App/Program.cs")),
            "{:#?}",
            describe(&rows)
        );
        assert!(rows.iter().all(|row| row.state != RowState::Missing));
    }

    #[test]
    fn the_same_project_listed_twice_does_not_repeat_its_files() {
        let rows = adversarial_rows(
            "<Solution><Project Path=\"A/A.csproj\" /><Project Path=\"A/A.csproj\" /></Solution>",
            &["A/A.csproj", "A/x.cs"],
            true,
        );
        let x_rows = rows
            .iter()
            .filter(|row| row.key == entry_key("A/x.cs"))
            .count();
        assert_eq!(x_rows, 1, "{:#?}", describe(&rows));
    }

    #[test]
    fn dot_and_dotdot_segments_in_project_paths_do_not_panic_or_duplicate() {
        let rows = adversarial_rows(
            "<Solution><Project Path=\"./A/./A.csproj\" /><Project Path=\"A/../B/B.csproj\" /><Project Path=\"../Out/O.csproj\" /></Solution>",
            &["A/A.csproj", "A/x.cs", "B/B.csproj", "B/y.cs"],
            true,
        );
        assert!(!rows.is_empty());
    }

    #[test]
    fn an_empty_or_odd_folder_name_is_an_error_or_rows_never_a_panic() {
        // W0 refuses a Folder without a name (an `Err`, which the panel turns into the stock-tree fallback).
        let empty_name =
            "<Solution><Folder Name=\"\"><Project Path=\"A/A.csproj\" /></Folder></Solution>";
        assert!(Solution::parse("Odd.slnx", empty_name).is_err());
        let odd = "<Solution><Folder Name=\"/\" /><Folder Name=\"//x//\"><File Path=\"\" /></Folder></Solution>";
        if Solution::parse("Odd.slnx", odd).is_ok() {
            let _ = adversarial_rows(odd, &["A/A.csproj"], true);
        }
    }

    #[test]
    fn a_project_directory_that_is_a_file_is_not_treated_as_a_directory() {
        // `A` exists as a FILE; the csproj path claims it as a directory.
        let rows = adversarial_rows(
            "<Solution><Project Path=\"A/A.csproj\" /></Solution>",
            &["A"],
            true,
        );
        assert!(
            rows.iter().all(|row| row.key != entry_key("A")),
            "{:#?}",
            describe(&rows)
        );
    }

    #[test]
    fn empty_inputs_do_not_panic() {
        // synthetic
        let empty = solution("Empty.slnx", "<Solution />");
        assert_eq!(
            rows_with(
                &empty,
                &[],
                &[],
                ProjectFilesMode::ProjectFiles,
                &everything
            ),
            Vec::new()
        );
        let edge = solution("synthetic.edge.slnx", EDGE_SLNX);
        let rows = rows_with(&edge, &[], &[], ProjectFilesMode::AllFiles, &everything);
        assert!(
            rows.iter()
                .all(|row| matches!(row.state, RowState::Missing | RowState::Normal))
        );
        let entries = tree_entries(&["Root.csproj", "Program.cs"]);
        let short = parse_projects(&edge, &[("Tools/First.csproj", SYNTHETIC_SDK_CSPROJ)]);
        let rows = rows_with(
            &edge,
            &short[..1],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );
        assert!(!rows.is_empty());
    }

    #[test]
    fn planned_project_keys_follow_the_project_order_and_name_the_owner_of_each_directory() {
        let solution = solution("synthetic.edge.slnx", EDGE_SLNX);
        let entries = tree_entries(&["Tools/First.csproj", "Tools/Second.csproj", "Root.csproj"]);
        let entries = tree(&entries);

        let keys = planned_project_keys(&solution, &entries);

        assert_eq!(
            keys,
            [
                project_key("Tools/First.csproj", Some("Tools")),
                project_key("Tools/Second.csproj", None),
                project_key("Root.csproj", None),
                project_key("vendors/Vendors.csproj", None),
                project_key("Gone/Gone.csproj", None),
                project_key("../Other/Other.csproj", None),
            ]
        );
    }

    #[test]
    fn find_solution_files_orders_a_mixed_listing() {
        let names: Vec<&str> = MULTI_SOLUTION_LISTING.lines().collect();

        assert_eq!(find_solution_files(&names), ["alpha.sln", "Beta.slnx"]);
    }

    #[test]
    fn project_keys_do_not_depend_on_position() {
        // synthetic
        let with_extra = EDGE_SLNX.replace(
            "<Folder Name=\"/A/B/\">",
            "<Project Path=\"Extra/Extra.csproj\" />\n  <Folder Name=\"/A/B/\">",
        );
        assert_ne!(with_extra, EDGE_SLNX);
        let entries = tree_entries(&[
            "Tools/First.csproj",
            "Tools/Second.csproj",
            "Root.csproj",
            "Extra/Extra.csproj",
        ]);
        let plain = solution("synthetic.edge.slnx", EDGE_SLNX);
        let extended = solution("synthetic.edge.slnx", &with_extra);

        let plain_rows = rows_with(
            &plain,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );
        let extended_rows = rows_with(
            &extended,
            &[],
            &entries,
            ProjectFilesMode::ProjectFiles,
            &folders_only,
        );

        let project_keys = |rows: &[SolutionRow]| -> Vec<RowKey> {
            rows.iter()
                .filter(|row| matches!(row.key, RowKey::Project { .. }))
                .map(|row| row.key.clone())
                .collect()
        };
        let extended_keys = project_keys(&extended_rows);
        assert_eq!(extended_keys.len(), project_keys(&plain_rows).len() + 1);
        for key in project_keys(&plain_rows) {
            assert!(extended_keys.contains(&key), "{key:?}");
        }
    }

    // zed-dotnet/crates/dotnet/src/fixtures_packages: VendorCoreApi.csproj and
    // vs_core_api.Directory.Packages.props, copied from vs-core-api-dotnet11 (the csproj keeps no
    // versions, the props file holds all of them)
    const VENDOR_CORE_API_CSPROJ: &str = include_str!("fixtures_packages/VendorCoreApi.csproj");
    const VENDOR_CORE_API_PROPS: &str =
        include_str!("fixtures_packages/vs_core_api.Directory.Packages.props");
    const VENDOR_CORE_API: &str = "VendorCoreApi/VendorCoreApi.csproj";

    fn dependencies_of(csproj: &str, props: Option<&str>) -> ProjectDependencies {
        let central = props.map(|text| crate::CentralPackages::parse(text).unwrap());
        let installed = crate::installed_packages(csproj, central.as_ref()).unwrap();
        let project = ProjectFile::parse(csproj).unwrap();
        ProjectDependencies::new(&installed, &project.project_references)
    }

    fn real_dependencies() -> ProjectDependencies {
        dependencies_of(VENDOR_CORE_API_CSPROJ, Some(VENDOR_CORE_API_PROPS))
    }

    fn vendor_core_api_key() -> RowKey {
        project_key(VENDOR_CORE_API, Some("VendorCoreApi"))
    }

    fn dependency_key(node: DependencyNode) -> RowKey {
        RowKey::Dependency {
            project: VENDOR_CORE_API.to_string(),
            node,
        }
    }

    /// The rows of the real solution with VendorCoreApi's csproj and dependencies, `expanded`
    /// deciding what is open besides the solution folders.
    fn vendor_core_api_rows(
        mode: ProjectFilesMode,
        expanded: &dyn Fn(&RowKey) -> bool,
    ) -> Vec<SolutionRow> {
        let solution = real_solution();
        let entries = target_entries();
        let files = parse_projects(&solution, &[(VENDOR_CORE_API, VENDOR_CORE_API_CSPROJ)]);
        let dependencies: Vec<Option<ProjectDependencies>> = solution
            .projects()
            .iter()
            .map(|project| (project.path == VENDOR_CORE_API).then(real_dependencies))
            .collect();
        rows_with_dependencies(&solution, &files, &dependencies, &entries, mode, expanded)
    }

    #[test]
    fn real_dependencies_list_sorted_packages_with_central_versions_and_references_by_name() {
        let dependencies = real_dependencies();

        assert_eq!(dependencies.packages.len(), 30);
        let first_and_last = (
            dependencies.packages.first().cloned(),
            dependencies.packages.last().cloned(),
        );
        assert_eq!(
            first_and_last,
            (
                Some(DependencyPackage {
                    id: "Amazon.Extensions.Configuration.SystemsManager".into(),
                    version: Some("7.1.1".into()),
                }),
                Some(DependencyPackage {
                    id: "vendorsmart.servicedefaults".into(),
                    version: dependencies.packages.last().and_then(|p| p.version.clone()),
                }),
            )
        );
        let dapper = dependencies
            .packages
            .iter()
            .find(|package| package.id == "Dapper")
            .cloned();
        assert_eq!(
            dapper,
            Some(DependencyPackage {
                id: "Dapper".into(),
                version: Some("2.1.89".into()),
            })
        );
        assert!(
            dependencies
                .packages
                .iter()
                .all(|package| package.version.is_some()),
            "every reference resolves through the props file"
        );
        assert_eq!(dependencies.projects.len(), 12);
        assert_eq!(
            dependencies.projects.first().map(String::as_str),
            Some("../VendorSmart.Core.AccessControl/VendorSmart.Core.AccessControl.csproj")
        );
        assert_eq!(
            dependencies.projects.last().map(String::as_str),
            Some("../VendorSmart.Core.Vetting/VendorSmart.Core.Vetting.csproj")
        );
    }

    #[test]
    fn without_the_props_file_the_central_versions_are_missing() {
        // real csproj, no props file given
        let dependencies = dependencies_of(VENDOR_CORE_API_CSPROJ, None);

        assert_eq!(dependencies.packages.len(), 30);
        assert!(
            dependencies
                .packages
                .iter()
                .all(|package| package.version.is_none())
        );
    }

    #[test]
    fn a_package_listed_twice_shows_once_and_the_first_version_wins() {
        // synthetic: one package per target framework, differing in case, one without a version
        let csproj = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup Condition="'$(TargetFramework)' == 'net8.0'">
    <PackageReference Include="Zeta" />
    <PackageReference Include="Alpha" Version="1.0.0" />
  </ItemGroup>
  <ItemGroup Condition="'$(TargetFramework)' == 'net10.0'">
    <PackageReference Include="alpha" Version="2.0.0" />
    <PackageReference Include="Zeta" Version="3.0.0" />
  </ItemGroup>
  <ItemGroup>
    <ProjectReference Include="..\B\B.csproj" />
    <ProjectReference Include="..\a\A.csproj" />
    <ProjectReference Include="../B/B.csproj" />
  </ItemGroup>
</Project>"#;

        let dependencies = dependencies_of(csproj, None);

        assert_eq!(
            dependencies,
            ProjectDependencies {
                packages: vec![
                    DependencyPackage {
                        id: "Alpha".into(),
                        version: Some("1.0.0".into()),
                    },
                    DependencyPackage {
                        id: "Zeta".into(),
                        version: Some("3.0.0".into()),
                    },
                ],
                projects: vec!["../a/A.csproj".into(), "../B/B.csproj".into()],
            }
        );
    }

    #[test]
    fn a_project_with_neither_packages_nor_references_has_empty_dependencies() {
        // synthetic
        let dependencies = dependencies_of(SYNTHETIC_SDK_CSPROJ, None);

        assert!(dependencies.is_empty());
    }

    #[test]
    fn dependencies_are_the_first_child_of_a_project_and_collapsed_by_default() {
        let rows = vendor_core_api_rows(ProjectFilesMode::ProjectFiles, &|key| {
            folders_only(key) || *key == vendor_core_api_key()
        });

        let project = row_index(&rows, &vendor_core_api_key());
        assert_eq!(
            rows[project + 1],
            SolutionRow {
                key: dependency_key(DependencyNode::Root),
                depth: 2,
                state: RowState::Normal,
                expanded: Some(false),
            }
        );
        assert_eq!(
            rows[project + 2].key,
            entry_key("VendorCoreApi/Configuration"),
            "the project's own content follows the node"
        );
        assert!(!rows.iter().any(|row| matches!(
            row.key,
            RowKey::Dependency {
                node: DependencyNode::Packages,
                ..
            }
        )));
    }

    #[test]
    fn expanding_dependencies_shows_both_groups_collapsed() {
        let rows = vendor_core_api_rows(ProjectFilesMode::ProjectFiles, &|key| {
            folders_only(key)
                || *key == vendor_core_api_key()
                || *key == dependency_key(DependencyNode::Root)
        });

        let project = row_index(&rows, &vendor_core_api_key());
        assert_eq!(
            describe(&rows[project..project + 4]),
            [
                "project VendorCoreApi/VendorCoreApi.csproj v",
                "  dependencies  v",
                "    packages  >",
                "    projects  >",
            ]
        );
    }

    #[test]
    fn expanded_groups_list_every_package_and_reference_one_step_deeper() {
        let rows = vendor_core_api_rows(ProjectFilesMode::ProjectFiles, &|key| {
            folders_only(key)
                || *key == vendor_core_api_key()
                || matches!(
                    key,
                    RowKey::Dependency {
                        node: DependencyNode::Root
                            | DependencyNode::Packages
                            | DependencyNode::Projects,
                        ..
                    }
                )
        });

        let packages = row_index(&rows, &dependency_key(DependencyNode::Packages));
        let projects = row_index(&rows, &dependency_key(DependencyNode::Projects));
        assert_eq!(projects - packages, 31);
        assert_eq!(
            rows[packages + 1],
            SolutionRow {
                key: dependency_key(DependencyNode::Package(
                    "Amazon.Extensions.Configuration.SystemsManager".into()
                )),
                depth: 4,
                state: RowState::Normal,
                expanded: None,
            }
        );
        assert!(rows[packages + 1..projects].iter().all(|row| row.depth == 4
            && matches!(
                row.key,
                RowKey::Dependency {
                    node: DependencyNode::Package(_),
                    ..
                }
            )));
        let references = &rows[projects + 1..projects + 13];
        assert!(references.iter().all(|row| row.depth == 4
            && row.expanded.is_none()
            && matches!(
                row.key,
                RowKey::Dependency {
                    node: DependencyNode::ProjectReference(_),
                    ..
                }
            )));
        assert_eq!(
            rows[projects + 13].key,
            entry_key("VendorCoreApi/Configuration"),
            "the content of the project follows the last reference"
        );
        assert_eq!(rows[projects + 13].depth, 2);
    }

    #[test]
    fn dependencies_appear_in_both_files_modes() {
        for mode in [ProjectFilesMode::ProjectFiles, ProjectFilesMode::AllFiles] {
            let rows = vendor_core_api_rows(mode, &|key| {
                folders_only(key) || *key == vendor_core_api_key()
            });

            let project = row_index(&rows, &vendor_core_api_key());
            assert_eq!(
                rows[project + 1].key,
                dependency_key(DependencyNode::Root),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_collapsed_project_shows_no_dependencies() {
        let rows = vendor_core_api_rows(ProjectFilesMode::ProjectFiles, &folders_only);

        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.key, RowKey::Dependency { .. }))
        );
    }

    #[test]
    fn a_project_without_dependencies_has_no_node() {
        // synthetic: the same project with empty dependencies
        let solution = real_solution();
        let entries = target_entries();
        let files = parse_projects(&solution, &[(APP_HOST, APP_HOST_CSPROJ)]);
        let dependencies: Vec<Option<ProjectDependencies>> = solution
            .projects()
            .iter()
            .map(|_| Some(ProjectDependencies::default()))
            .collect();

        let rows = rows_with_dependencies(
            &solution,
            &files,
            &dependencies,
            &entries,
            ProjectFilesMode::ProjectFiles,
            &expand_app_host,
        );

        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.key, RowKey::Dependency { .. }))
        );
        let project = row_index(&rows, &app_host_key());
        assert!(matches!(rows[project + 1].key, RowKey::Entry { .. }));
    }

    #[test]
    fn a_group_with_nothing_in_it_is_not_shown() {
        // synthetic: references and no packages, then packages and no references
        let solution = real_solution();
        let entries = target_entries();
        let files = parse_projects(&solution, &[(VENDOR_CORE_API, VENDOR_CORE_API_CSPROJ)]);
        let everything_open = |key: &RowKey| {
            folders_only(key)
                || *key == vendor_core_api_key()
                || matches!(key, RowKey::Dependency { .. })
        };
        let with = |dependencies: ProjectDependencies| {
            let all: Vec<Option<ProjectDependencies>> = solution
                .projects()
                .iter()
                .map(|project| (project.path == VENDOR_CORE_API).then(|| dependencies.clone()))
                .collect();
            describe(&rows_with_dependencies(
                &solution,
                &files,
                &all,
                &entries,
                ProjectFilesMode::ProjectFiles,
                &everything_open,
            ))
        };
        let dependency_lines = |lines: Vec<String>| -> Vec<String> {
            lines
                .into_iter()
                .filter(|line| {
                    line.trim_start().starts_with("dependencies")
                        || line.trim_start().starts_with("packages")
                        || line.trim_start().starts_with("projects")
                        || line.trim_start().starts_with("package ")
                        || line.trim_start().starts_with("reference ")
                })
                .collect()
        };

        let references_only = dependency_lines(with(ProjectDependencies {
            packages: Vec::new(),
            projects: vec!["../Lib/Lib.csproj".into()],
        }));
        let packages_only = dependency_lines(with(ProjectDependencies {
            packages: vec![DependencyPackage {
                id: "Dapper".into(),
                version: None,
            }],
            projects: Vec::new(),
        }));

        assert_eq!(
            references_only,
            [
                "  dependencies  v",
                "    projects  v",
                "      reference ../Lib/Lib.csproj",
            ]
        );
        assert_eq!(
            packages_only,
            [
                "  dependencies  v",
                "    packages  v",
                "      package Dapper",
            ]
        );
    }

    #[test]
    fn a_missing_project_has_no_dependencies() {
        // synthetic: dependencies handed to a project whose csproj is not in the tree
        let solution = real_solution();
        let entries = target_entries();
        let dependencies: Vec<Option<ProjectDependencies>> = solution
            .projects()
            .iter()
            .map(|_| Some(real_dependencies()))
            .collect();
        let without_vendor_core_api: Vec<(String, TreeEntryKind)> = entries
            .into_iter()
            .filter(|(path, _)| path != VENDOR_CORE_API)
            .collect();

        let rows = rows_with_dependencies(
            &solution,
            &[],
            &dependencies,
            &without_vendor_core_api,
            ProjectFilesMode::ProjectFiles,
            &everything,
        );

        let project = rows
            .iter()
            .find(|row| matches!(&row.key, RowKey::Project { path, .. } if path == VENDOR_CORE_API))
            .expect("the project row");
        assert_eq!(project.state, RowState::Missing);
        assert_eq!(project.expanded, None);
    }

    #[test]
    fn project_references_resolve_against_the_project_directory() {
        // synthetic
        assert_eq!(
            resolve_project_reference(
                "VendorCoreApi/VendorCoreApi.csproj",
                "../VendorSmart.Core.Common/VendorSmart.Core.Common.csproj"
            ),
            "VendorSmart.Core.Common/VendorSmart.Core.Common.csproj"
        );
        assert_eq!(
            resolve_project_reference("src/App/App.csproj", "../../lib/Lib/Lib.csproj"),
            "lib/Lib/Lib.csproj"
        );
        assert_eq!(
            resolve_project_reference("App.csproj", "Lib/./Lib.csproj"),
            "Lib/Lib.csproj"
        );
        assert_eq!(
            resolve_project_reference("App/App.csproj", "../../Outside/Out.csproj"),
            "../Outside/Out.csproj"
        );
        assert_eq!(
            resolve_project_reference("../Outside/Out.csproj", "../X/X.csproj"),
            "../X/X.csproj"
        );
    }
}
