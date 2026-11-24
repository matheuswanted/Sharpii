use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::Result;
use dotnet::{BuildDiagnostic, BuildSeverity};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, AnyElement, App, AppContext as _, AsyncWindowContext, Context, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement as _, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions,
    uniform_list,
};
use project::Project;
use text::PointUtf16;
use ui::{
    IconButton, IconButtonShape, IconName, IconSize, ListItem, ListItemSpacing, Tooltip, h_flex,
    prelude::*, v_flex,
};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::{
    build_output_pane::ShowBuildOutput,
    build_problems::{BuildProblems, BuildProblemsEvent, has_dotnet_root, problems_for_workspace},
    solution_view::active_dotnet_worktree,
    test_panel::open_location,
};

actions!(
    dotnet,
    [
        /// Toggles focus on the Build Problems (.NET) panel.
        ToggleBuildProblemsFocus,
    ]
);

const PANEL_KEY: &str = "dotnet_build_problems_panel";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ProblemRowKey {
    Project(String),
    File(String),
    Diagnostic(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProblemRowKind {
    Project {
        title: SharedString,
        errors: usize,
        warnings: usize,
        collapsed: bool,
    },
    File {
        file_name: SharedString,
        relative_path: SharedString,
        errors: usize,
        warnings: usize,
        collapsed: bool,
    },
    Diagnostic {
        severity: BuildSeverity,
        code: SharedString,
        message: SharedString,
        location_label: SharedString,
        absolute_path: Option<PathBuf>,
        line: u32,
        column: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProblemRow {
    pub(crate) key: ProblemRowKey,
    pub(crate) depth: usize,
    pub(crate) kind: ProblemRowKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProblemLeaf {
    pub(crate) diagnostic: BuildDiagnostic,
    pub(crate) absolute_path: Option<PathBuf>,
    pub(crate) line: u32,
    pub(crate) column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileProblemsGroup {
    pub(crate) key: String,
    pub(crate) file_name: String,
    pub(crate) relative_path: String,
    pub(crate) absolute_path: Option<PathBuf>,
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
    pub(crate) items: Vec<ProblemLeaf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectProblemsGroup {
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
    pub(crate) files: Vec<FileProblemsGroup>,
}

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleBuildProblemsFocus, window, cx| {
            workspace.toggle_panel_focus::<BuildProblemsPanel>(window, cx);
        });
    })
    .detach();
}

/// Groups active build diagnostics cleanly by Project -> File -> Diagnostic.
pub(crate) fn group_diagnostics(
    diagnostics: &[BuildDiagnostic],
    base_directory: Option<&str>,
) -> Vec<ProjectProblemsGroup> {
    let mut projects_map: BTreeMap<(u8, String, String), Vec<BuildDiagnostic>> = BTreeMap::new();
    for diagnostic in diagnostics {
        let (project_key, project_title, sort_bucket) = match diagnostic.project.as_deref() {
            Some(project_path) => {
                let stem = Path::new(project_path)
                    .file_stem()
                    .or_else(|| Path::new(project_path).file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| project_path.to_string());
                (project_path.to_string(), stem, 0)
            }
            None => ("__build__".to_string(), "Solution / MSBuild".to_string(), 1),
        };
        projects_map
            .entry((sort_bucket, project_title, project_key))
            .or_default()
            .push(diagnostic.clone());
    }

    let mut groups = Vec::with_capacity(projects_map.len());
    for ((_, title, key), project_diagnostics) in projects_map {
        let project_dir = (key != "__build__")
            .then(|| Path::new(&key).parent())
            .flatten();
        let mut files_map: BTreeMap<(String, String), Vec<BuildDiagnostic>> = BTreeMap::new();
        for diagnostic in project_diagnostics {
            files_map
                .entry((diagnostic.file.clone(), diagnostic.file.clone()))
                .or_default()
                .push(diagnostic);
        }

        let mut project_errors = 0;
        let mut project_warnings = 0;
        let mut files = Vec::with_capacity(files_map.len());

        for ((file_key, _), mut file_diagnostics) in files_map {
            file_diagnostics.sort_by_key(|diagnostic| {
                let pos = diagnostic
                    .position
                    .map(|position| (position.line, position.column))
                    .unwrap_or((u32::MAX, u32::MAX));
                (pos.0, pos.1, diagnostic.severity)
            });

            let mut file_errors = 0;
            let mut file_warnings = 0;
            let mut items = Vec::with_capacity(file_diagnostics.len());
            let file_path = Path::new(&file_key);
            let is_real_path = file_path.is_absolute()
                || file_key.contains('/')
                || file_key.contains('\\')
                || file_key.contains('.');
            let absolute_path = if file_path.is_absolute() {
                Some(file_path.to_path_buf())
            } else if is_real_path {
                base_directory.map(|base| Path::new(base).join(file_path))
            } else {
                None
            };

            let file_name = file_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| file_key.clone());
            let relative_path = relative_display_path(
                absolute_path.as_deref().unwrap_or(file_path),
                project_dir,
                base_directory.map(Path::new),
            )
            .unwrap_or_else(|| file_key.clone());

            for diagnostic in file_diagnostics {
                match diagnostic.severity {
                    BuildSeverity::Error => file_errors += 1,
                    BuildSeverity::Warning => file_warnings += 1,
                }
                let (line, column) = diagnostic
                    .position
                    .map(|position| (position.line, position.column))
                    .unwrap_or((1, 1));
                items.push(ProblemLeaf {
                    diagnostic,
                    absolute_path: absolute_path.clone(),
                    line,
                    column,
                });
            }
            project_errors += file_errors;
            project_warnings += file_warnings;
            files.push(FileProblemsGroup {
                key: format!("{key}::{file_key}"),
                file_name,
                relative_path,
                absolute_path,
                errors: file_errors,
                warnings: file_warnings,
                items,
            });
        }

        groups.push(ProjectProblemsGroup {
            key,
            title,
            errors: project_errors,
            warnings: project_warnings,
            files,
        });
    }

    groups
}

fn relative_display_path(
    path: &Path,
    project_dir: Option<&Path>,
    base_dir: Option<&Path>,
) -> Option<String> {
    let parent = path.parent()?;
    for root in [project_dir, base_dir].into_iter().flatten() {
        if let Ok(rel) = parent.strip_prefix(root) {
            let text = rel.to_string_lossy().replace('\\', "/");
            return Some(if text.is_empty() {
                ".".to_string()
            } else {
                text
            });
        }
    }
    let text = parent.to_string_lossy().replace('\\', "/");
    (!text.is_empty()).then_some(text)
}

pub(crate) fn visible_problem_rows(
    groups: &[ProjectProblemsGroup],
    show_errors: bool,
    show_warnings: bool,
    filter_query: &str,
    collapsed_projects: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> Vec<ProblemRow> {
    let query = filter_query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();

    for project in groups {
        let project_matches_query =
            !query.is_empty() && project.title.to_ascii_lowercase().contains(&query);
        let mut filtered_files = Vec::new();
        let mut visible_errors = 0;
        let mut visible_warnings = 0;

        for file in &project.files {
            let file_matches_query = !query.is_empty()
                && (file.file_name.to_ascii_lowercase().contains(&query)
                    || file.relative_path.to_ascii_lowercase().contains(&query));
            let mut filtered_items = Vec::new();
            let mut file_errors = 0;
            let mut file_warnings = 0;

            for (index, item) in file.items.iter().enumerate() {
                let severity_ok = match item.diagnostic.severity {
                    BuildSeverity::Error => show_errors,
                    BuildSeverity::Warning => show_warnings,
                };
                if !severity_ok {
                    continue;
                }
                let query_ok = query.is_empty()
                    || project_matches_query
                    || file_matches_query
                    || item.diagnostic.code.to_ascii_lowercase().contains(&query)
                    || item
                        .diagnostic
                        .message
                        .to_ascii_lowercase()
                        .contains(&query);
                if !query_ok {
                    continue;
                }
                match item.diagnostic.severity {
                    BuildSeverity::Error => file_errors += 1,
                    BuildSeverity::Warning => file_warnings += 1,
                }
                filtered_items.push((index, item));
            }

            if !filtered_items.is_empty() {
                visible_errors += file_errors;
                visible_warnings += file_warnings;
                filtered_files.push((file, file_errors, file_warnings, filtered_items));
            }
        }

        if filtered_files.is_empty() {
            continue;
        }

        let project_collapsed = collapsed_projects.contains(&project.key);
        rows.push(ProblemRow {
            key: ProblemRowKey::Project(project.key.clone()),
            depth: 0,
            kind: ProblemRowKind::Project {
                title: project.title.clone().into(),
                errors: visible_errors,
                warnings: visible_warnings,
                collapsed: project_collapsed,
            },
        });
        if project_collapsed {
            continue;
        }

        for (file, file_errors, file_warnings, items) in filtered_files {
            let file_collapsed = collapsed_files.contains(&file.key);
            rows.push(ProblemRow {
                key: ProblemRowKey::File(file.key.clone()),
                depth: 1,
                kind: ProblemRowKind::File {
                    file_name: file.file_name.clone().into(),
                    relative_path: file.relative_path.clone().into(),
                    errors: file_errors,
                    warnings: file_warnings,
                    collapsed: file_collapsed,
                },
            });
            if file_collapsed {
                continue;
            }
            for (item_index, item) in items {
                let location_label = match item.diagnostic.position {
                    Some(position) => format!("{}:{}", position.line, position.column),
                    None => String::new(),
                };
                rows.push(ProblemRow {
                    key: ProblemRowKey::Diagnostic(format!(
                        "{}::{}::{}",
                        file.key, item_index, item.diagnostic.code
                    )),
                    depth: 2,
                    kind: ProblemRowKind::Diagnostic {
                        severity: item.diagnostic.severity,
                        code: item.diagnostic.code.clone().into(),
                        message: item.diagnostic.message.clone().into(),
                        location_label: location_label.into(),
                        absolute_path: item.absolute_path.clone(),
                        line: item.line,
                        column: item.column,
                    },
                });
            }
        }
    }

    rows
}

/// Compact Rider-style list of `.NET` build errors and warnings grouped by Project -> File.
pub struct BuildProblemsPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    problems: Option<Entity<BuildProblems>>,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    position: DockPosition,
    has_dotnet_root: bool,
    show_errors: bool,
    show_warnings: bool,
    collapsed_projects: HashSet<String>,
    collapsed_files: HashSet<String>,
    groups: Vec<ProjectProblemsGroup>,
    rows: Vec<ProblemRow>,
    selected: Option<ProblemRowKey>,
    dirty: bool,
    total_errors: usize,
    total_warnings: usize,
    scroll_handle: UniformListScrollHandle,
    _problems_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl BuildProblemsPanel {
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
        let problems = problems_for_workspace(&weak_workspace, cx);

        cx.new(|cx| {
            let filter_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Filter errors & warnings…", window, cx);
                editor
            });
            let subscriptions = vec![
                cx.subscribe_in(
                    &filter_editor,
                    window,
                    |this: &mut Self, _, event, _, cx| {
                        if let EditorEvent::BufferEdited = event {
                            this.dirty = true;
                            cx.notify();
                        }
                    },
                ),
                cx.subscribe(&project, |this, _, event, cx| match event {
                    project::Event::WorktreeAdded(_)
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreeUpdatedEntries(_, _) => {
                        this.refresh_dotnet_root(cx);
                    }
                    project::Event::ActiveWorktreeChanged(_) => {
                        this.sync_from_problems(cx);
                    }
                    _ => {}
                }),
            ];

            let mut panel = Self {
                workspace: weak_workspace,
                project,
                problems: None,
                focus_handle: cx.focus_handle(),
                filter_editor,
                position: DockPosition::Bottom,
                has_dotnet_root: false,
                show_errors: true,
                show_warnings: true,
                collapsed_projects: HashSet::default(),
                collapsed_files: HashSet::default(),
                groups: Vec::new(),
                rows: Vec::new(),
                selected: None,
                dirty: true,
                total_errors: 0,
                total_warnings: 0,
                scroll_handle: UniformListScrollHandle::new(),
                _problems_subscription: None,
                _subscriptions: subscriptions,
            };
            panel.refresh_dotnet_root(cx);
            if let Some(problems) = problems {
                panel.bind_problems(problems, cx);
            }
            panel
        })
    }

    fn bind_problems(&mut self, problems: Entity<BuildProblems>, cx: &mut Context<Self>) {
        self._problems_subscription = Some(cx.subscribe(&problems, |this, _, event, cx| {
            let BuildProblemsEvent::Updated = event;
            this.sync_from_problems(cx);
        }));
        self.problems = Some(problems);
        self.sync_from_problems(cx);
    }

    fn ensure_problems_bound(&mut self, cx: &mut Context<Self>) {
        if self.problems.is_some() {
            return;
        }
        if let Some(problems) = problems_for_workspace(&self.workspace, cx) {
            self.bind_problems(problems, cx);
        }
    }

    fn refresh_dotnet_root(&mut self, cx: &mut Context<Self>) {
        let found = has_dotnet_root(self.project.read(cx), cx);
        if found != self.has_dotnet_root {
            self.has_dotnet_root = found;
            cx.notify();
        }
    }

    fn active_root(&self, cx: &App) -> Option<PathBuf> {
        active_dotnet_worktree(self.project.read(cx), cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
    }

    fn sync_from_problems(&mut self, cx: &mut Context<Self>) {
        let Some(problems) = &self.problems else {
            return;
        };
        let active_root = self.active_root(cx);
        let (diagnostics, base_directory, has_root) = problems.read_with(cx, |problems, _| {
            (
                problems.panel_diagnostics_for_root(active_root.as_deref()),
                problems
                    .panel_base_directory_for_root(active_root.as_deref())
                    .map(str::to_string),
                problems.has_dotnet_root,
            )
        });
        self.has_dotnet_root = has_root;
        self.groups = group_diagnostics(&diagnostics, base_directory.as_deref());
        self.total_errors = self.groups.iter().map(|group| group.errors).sum();
        self.total_warnings = self.groups.iter().map(|group| group.warnings).sum();
        self.dirty = true;
        cx.notify();
    }

    fn ensure_rows(&mut self, cx: &App) {
        if !self.dirty {
            return;
        }
        let query = self.filter_editor.read(cx).text(cx);
        self.rows = visible_problem_rows(
            &self.groups,
            self.show_errors,
            self.show_warnings,
            &query,
            &self.collapsed_projects,
            &self.collapsed_files,
        );
        self.dirty = false;
        if let Some(selected) = &self.selected
            && !self.rows.iter().any(|row| &row.key == selected)
        {
            self.selected = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn rows(&mut self, cx: &App) -> &[ProblemRow] {
        self.ensure_rows(cx);
        &self.rows
    }

    #[cfg(test)]
    pub(crate) fn toggle_errors(&mut self, cx: &mut Context<Self>) {
        self.show_errors = !self.show_errors;
        self.dirty = true;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn toggle_warnings(&mut self, cx: &mut Context<Self>) {
        self.show_warnings = !self.show_warnings;
        self.dirty = true;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_filter_text(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter_editor.update(cx, |editor, cx| {
            editor.set_text(query, window, cx);
        });
        self.dirty = true;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn activate_index(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_rows(cx);
        if let Some(row) = self.rows.get(index).cloned() {
            self.activate_row(&row, window, cx);
        }
    }

    fn toggle_collapse_key(&mut self, key: &ProblemRowKey, cx: &mut Context<Self>) {
        match key {
            ProblemRowKey::Project(project_key) => {
                if !self.collapsed_projects.remove(project_key) {
                    self.collapsed_projects.insert(project_key.clone());
                }
            }
            ProblemRowKey::File(file_key) => {
                if !self.collapsed_files.remove(file_key) {
                    self.collapsed_files.insert(file_key.clone());
                }
            }
            ProblemRowKey::Diagnostic(_) => return,
        }
        self.dirty = true;
        cx.notify();
    }

    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        let all_collapsed = !self.groups.is_empty()
            && self
                .groups
                .iter()
                .all(|group| self.collapsed_projects.contains(&group.key));
        if all_collapsed {
            self.collapsed_projects.clear();
            self.collapsed_files.clear();
        } else {
            for group in &self.groups {
                self.collapsed_projects.insert(group.key.clone());
            }
        }
        self.dirty = true;
        cx.notify();
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.rows.iter().position(|row| &row.key == selected)
    }

    fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        if let Some(row) = self.rows.get(index) {
            self.selected = Some(row.key.clone());
            self.scroll_handle
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let next = match self.selected_index() {
            Some(index) => (index + 1).min(self.rows.len().saturating_sub(1)),
            None => 0,
        };
        self.select_index(next, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_rows(cx);
        let previous = self
            .selected_index()
            .map_or(self.rows.len().saturating_sub(1), |index| {
                index.saturating_sub(1)
            });
        self.select_index(previous, cx);
    }

    fn select_first(&mut self, _: &menu::SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select_index(0, cx);
    }

    fn select_last(&mut self, _: &menu::SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let last = self.rows.len().saturating_sub(1);
        self.select_index(last, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_rows(cx);
        let Some(row) = self
            .selected_index()
            .and_then(|index| self.rows.get(index))
            .cloned()
        else {
            return;
        };
        self.activate_row(&row, window, cx);
    }

    fn activate_row(&mut self, row: &ProblemRow, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(row.key.clone());
        match &row.kind {
            ProblemRowKind::Project { .. } | ProblemRowKind::File { .. } => {
                self.toggle_collapse_key(&row.key, cx);
            }
            ProblemRowKind::Diagnostic {
                absolute_path,
                line,
                column,
                ..
            } => {
                if let Some(path) = absolute_path {
                    let point = PointUtf16::new(line.saturating_sub(1), column.saturating_sub(1));
                    open_location(
                        self.workspace.clone(),
                        path.clone(),
                        Some(point),
                        window,
                        cx,
                    )
                    .detach_and_log_err(cx);
                }
                cx.notify();
            }
        }
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let is_running = self
            .problems
            .as_ref()
            .is_some_and(|problems| problems.read(cx).is_running());
        let error_label = if self.total_errors == 1 {
            "1 error".to_string()
        } else {
            format!("{} errors", self.total_errors)
        };
        let warning_label = if self.total_warnings == 1 {
            "1 warning".to_string()
        } else {
            format!("{} warnings", self.total_warnings)
        };

        h_flex()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Button::new("build-problems-errors-toggle", error_label)
                    .style(if self.show_errors {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .start_icon(
                        Icon::new(IconName::XCircleFilled)
                            .color(if self.total_errors > 0 {
                                Color::Error
                            } else {
                                Color::Muted
                            })
                            .size(IconSize::XSmall),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_errors = !this.show_errors;
                        this.dirty = true;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("build-problems-warnings-toggle", warning_label)
                    .style(if self.show_warnings {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .start_icon(
                        Icon::new(IconName::Warning)
                            .color(if self.total_warnings > 0 {
                                Color::Warning
                            } else {
                                Color::Muted
                            })
                            .size(IconSize::XSmall),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_warnings = !this.show_warnings;
                        this.dirty = true;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .px_2()
                    .child(self.filter_editor.clone()),
            )
            .when(is_running, |row| {
                row.child(
                    Label::new("Building…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                IconButton::new("build-problems-collapse", IconName::ChevronUpDown)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Collapse / Expand All"))
                    .on_click(cx.listener(|this, _, _, cx| this.collapse_all(cx))),
            )
            .child(
                IconButton::new("build-problems-rebuild", IconName::RotateCcw)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .disabled(is_running)
                    .tooltip(Tooltip::text("Rebuild"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ensure_problems_bound(cx);
                        if let Some(problems) = &this.problems {
                            problems.update(cx, |problems, cx| {
                                problems.rebuild_last_or_solution(Some(window), cx);
                            });
                        }
                    })),
            )
            .child(
                IconButton::new("build-problems-clear", IconName::Trash)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Clear Build Problems"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ensure_problems_bound(cx);
                        if let Some(problems) = &this.problems {
                            problems.update(cx, |problems, cx| problems.clear(cx));
                        }
                    })),
            )
            .child(
                IconButton::new("build-problems-output", IconName::Terminal)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Show Build Output"))
                    .on_click(cx.listener(|_, _, window, cx| {
                        window.dispatch_action(ShowBuildOutput.boxed_clone(), cx);
                    })),
            )
            .into_any_element()
    }

    fn render_row(
        &self,
        index: usize,
        row: ProblemRow,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.selected.as_ref() == Some(&row.key);
        let indent = px((row.depth as f32) * 14.0);

        let content: AnyElement = match &row.kind {
            ProblemRowKind::Project {
                title,
                errors,
                warnings,
                collapsed,
            } => {
                let chevron = if *collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                };
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .pl(indent)
                    .child(
                        Icon::new(chevron)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::Folder)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(title.clone())
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::MEDIUM),
                    )
                    .child(div().flex_1())
                    .child(render_counts(*errors, *warnings))
                    .into_any_element()
            }
            ProblemRowKind::File {
                file_name,
                relative_path,
                errors,
                warnings,
                collapsed,
            } => {
                let chevron = if *collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                };
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .pl(indent)
                    .child(
                        Icon::new(chevron)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::File)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new(file_name.clone()).size(LabelSize::Small))
                    .child(
                        div().min_w_0().flex_1().overflow_hidden().child(
                            Label::new(relative_path.clone())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(render_counts(*errors, *warnings))
                    .into_any_element()
            }
            ProblemRowKind::Diagnostic {
                severity,
                code,
                message,
                location_label,
                ..
            } => {
                let (icon, icon_color) = match severity {
                    BuildSeverity::Error => (IconName::XCircleFilled, Color::Error),
                    BuildSeverity::Warning => (IconName::Warning, Color::Warning),
                };
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .pl(indent)
                    .child(Icon::new(icon).size(IconSize::XSmall).color(icon_color))
                    .child(
                        Label::new(code.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div().min_w_0().flex_1().overflow_hidden().child(
                            Label::new(message.clone())
                                .size(LabelSize::Small)
                                .single_line()
                                .truncate(),
                        ),
                    )
                    .when(!location_label.is_empty(), |flex| {
                        flex.child(
                            Label::new(location_label.clone())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .into_any_element()
            }
        };

        ListItem::new(index)
            .spacing(ListItemSpacing::Dense)
            .toggle_state(selected)
            .child(content)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_row(&row, window, cx);
            }))
            .into_any_element()
    }

    fn render_list(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.rows.is_empty() {
            let active_root = self.active_root(cx);
            let (is_running, summary) = self
                .problems
                .as_ref()
                .map(|problems| {
                    let problems = problems.read(cx);
                    (
                        problems.is_running(),
                        problems
                            .last_summary_for_root(active_root.as_deref())
                            .map(str::to_string),
                    )
                })
                .unwrap_or((false, None));
            let message = if is_running {
                "Building…".to_string()
            } else if self.total_errors == 0 && self.total_warnings == 0 {
                summary.unwrap_or_else(|| {
                    "No build problems yet. Run Build Solution or Rebuild Solution to inspect diagnostics."
                        .to_string()
                })
            } else {
                "No diagnostics match the current filter.".to_string()
            };
            return v_flex()
                .flex_1()
                .p_4()
                .child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }

        uniform_list(
            "dotnet-build-problems",
            self.rows.len(),
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let first = range.start;
                let rows = this
                    .rows
                    .get(range)
                    .map(<[ProblemRow]>::to_vec)
                    .unwrap_or_default();
                rows.into_iter()
                    .enumerate()
                    .map(|(offset, row)| this.render_row(first + offset, row, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll_handle)
        .flex_1()
        .min_h(px(64.))
        .into_any_element()
    }
}

fn render_counts(errors: usize, warnings: usize) -> AnyElement {
    let mut parts = Vec::new();
    if errors > 0 {
        parts.push(format!("{errors}E"));
    }
    if warnings > 0 {
        parts.push(format!("{warnings}W"));
    }
    Label::new(parts.join("  "))
        .size(LabelSize::XSmall)
        .color(Color::Muted)
        .into_any_element()
}

impl EventEmitter<PanelEvent> for BuildProblemsPanel {}

impl Focusable for BuildProblemsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for BuildProblemsPanel {
    fn persistent_name() -> &'static str {
        "BuildProblemsPanel"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(
            position,
            DockPosition::Bottom | DockPosition::Left | DockPosition::Right
        )
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, window: &Window, _: &App) -> Pixels {
        match self.position {
            DockPosition::Bottom => px(260.),
            DockPosition::Left | DockPosition::Right => {
                let _ = window;
                px(360.)
            }
        }
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        self.has_dotnet_root.then_some(IconName::Warning)
    }

    fn icon_label(&self, _: &Window, _: &App) -> Option<String> {
        let total = self.total_errors + self.total_warnings;
        (self.has_dotnet_root && total > 0).then(|| total.to_string())
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Build Problems (.NET)")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleBuildProblemsFocus)
    }

    fn activation_priority(&self) -> u32 {
        7
    }
}

impl Render for BuildProblemsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_problems_bound(cx);
        self.ensure_rows(cx);

        v_flex()
            .id("dotnet-build-problems-panel")
            .key_context("BuildProblemsPanel")
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .child(self.render_toolbar(cx))
            .child(self.render_list(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dotnet::BuildPosition;

    fn diag(
        file: &str,
        line: u32,
        severity: BuildSeverity,
        code: &str,
        message: &str,
        project: Option<&str>,
    ) -> BuildDiagnostic {
        BuildDiagnostic {
            file: file.to_string(),
            position: Some(BuildPosition {
                line,
                column: 5,
                end: None,
            }),
            severity,
            code: code.to_string(),
            message: message.to_string(),
            project: project.map(str::to_string),
        }
    }

    #[test]
    fn groups_filters_and_toggles_diagnostics() {
        let groups = group_diagnostics(
            &[
                diag(
                    "/repo/App/Program.cs",
                    12,
                    BuildSeverity::Error,
                    "CS0103",
                    "Name foo does not exist",
                    Some("/repo/App/App.csproj"),
                ),
                diag(
                    "/repo/App/Program.cs",
                    4,
                    BuildSeverity::Warning,
                    "CS8618",
                    "Non-nullable property",
                    Some("/repo/App/App.csproj"),
                ),
                diag(
                    "/repo/Lib/Helper.cs",
                    9,
                    BuildSeverity::Warning,
                    "CS0168",
                    "Unused local",
                    Some("/repo/Lib/Lib.csproj"),
                ),
            ],
            Some("/repo"),
        );

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title, "App");
        assert_eq!(groups[0].errors, 1);
        assert_eq!(groups[0].warnings, 1);

        let all = visible_problem_rows(
            &groups,
            true,
            true,
            "",
            &HashSet::default(),
            &HashSet::default(),
        );
        // 2 projects + 2 files + 3 diagnostics = 7 rows
        assert_eq!(all.len(), 7);

        let errors_only = visible_problem_rows(
            &groups,
            true,
            false,
            "",
            &HashSet::default(),
            &HashSet::default(),
        );
        assert_eq!(errors_only.len(), 3);

        let filtered = visible_problem_rows(
            &groups,
            true,
            true,
            "CS8618",
            &HashSet::default(),
            &HashSet::default(),
        );
        assert_eq!(filtered.len(), 3);
        assert!(matches!(
            &filtered[2].kind,
            ProblemRowKind::Diagnostic { code, .. } if code == "CS8618"
        ));

        let collapsed = visible_problem_rows(
            &groups,
            true,
            true,
            "",
            &HashSet::from(["/repo/App/App.csproj".to_string()]),
            &HashSet::default(),
        );
        assert_eq!(collapsed.len(), 4);
    }
}
