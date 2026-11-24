use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use dotnet::{
    CSharpTemplateKind, NamespaceStyle, ProjectFile, compute_namespace, detect_namespace_style,
    nearest_project, parse_type_input, project_root_namespace, render_csharp_file,
    sanitize_namespace_segment,
};
use editor::Editor;
use fs::Fs;
use gpui::{
    App, Context, DismissEvent, Entity, Focusable as _, SharedString, Task, WeakEntity, Window,
    actions, rems,
};
use picker::{Picker, PickerDelegate};
use project::{Project, WorktreeId};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{OpenOptions, Toast, Workspace, notifications::NotificationId};

actions!(
    dotnet,
    [
        /// Creates a new C# file from a template with automatic namespace calculation.
        NewCSharpFile,
        /// Creates a new C# class with automatic namespace calculation.
        NewClass,
        /// Creates a new C# interface with automatic namespace calculation.
        NewInterface,
        /// Creates a new C# record with automatic namespace calculation.
        NewRecord,
        /// Creates a new C# struct with automatic namespace calculation.
        NewStruct,
        /// Creates a new C# enum with automatic namespace calculation.
        NewEnum,
    ]
);

struct NewTypeNotification;

/// Registers the Rider-style New C# Type workspace commands.
pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _cx| {
        workspace
            .register_action(|workspace, _: &NewCSharpFile, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Class, None, window, cx);
            })
            .register_action(|workspace, _: &NewClass, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Class, None, window, cx);
            })
            .register_action(|workspace, _: &NewInterface, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Interface, None, window, cx);
            })
            .register_action(|workspace, _: &NewRecord, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Record, None, window, cx);
            })
            .register_action(|workspace, _: &NewStruct, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Struct, None, window, cx);
            })
            .register_action(|workspace, _: &NewEnum, window, cx| {
                open_new_type_modal(workspace, CSharpTemplateKind::Enum, None, window, cx);
            });
    })
    .detach();
}

/// Opens the New C# Type modal with `Class` preselected, targeting `target_directory` if given.
pub fn open_new_csharp_file_modal(
    workspace: &mut Workspace,
    target_directory: Option<PathBuf>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_new_type_modal(
        workspace,
        CSharpTemplateKind::Class,
        target_directory,
        window,
        cx,
    );
}

/// Opens the New C# Type modal with `initial_kind` preselected, targeting `explicit_target_dir`
/// or inferring the directory from the active editor / worktree root.
pub fn open_new_type_modal(
    workspace: &mut Workspace,
    initial_kind: CSharpTemplateKind,
    explicit_target_dir: Option<PathBuf>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let Some(target) = resolve_target_context(workspace, &project, explicit_target_dir, cx) else {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<NewTypeNotification>(),
                "Open a local folder to create a C# file.",
            )
            .autohide(),
            cx,
        );
        return;
    };

    let weak_workspace = cx.entity().downgrade();
    let fs = project.read(cx).fs().clone();
    let refinement_context = target.clone();

    workspace.toggle_modal(window, cx, move |window, cx| {
        let mut delegate =
            NewTypePickerDelegate::new(weak_workspace, fs.clone(), target, initial_kind);
        delegate.metadata_task = Some(spawn_metadata_refinement(
            fs,
            refinement_context,
            window,
            cx,
        ));
        Picker::uniform_list(delegate, window, cx).initial_width(rems(36.))
    });
}

#[derive(Clone)]
struct TargetContext {
    worktree_abs: PathBuf,
    target_dir_rel: String,
    target_dir_abs: PathBuf,
    project_file_rel: Option<String>,
    project_dir_rel: String,
    initial_root_namespace: String,
    sibling_cs_abs: Option<PathBuf>,
    editorconfig_candidates: Vec<PathBuf>,
}

fn resolve_target_context(
    workspace: &Workspace,
    project: &Entity<Project>,
    explicit_target_dir: Option<PathBuf>,
    cx: &App,
) -> Option<TargetContext> {
    let project_ref = project.read(cx);
    if !project_ref.is_local() {
        return None;
    }

    let resolved_from_explicit =
        explicit_target_dir.and_then(|directory| worktree_for_abs_dir(project_ref, &directory, cx));

    let resolved = resolved_from_explicit
        .or_else(|| resolve_from_active_editor(workspace, project_ref, cx))
        .or_else(|| resolve_from_active_worktree(project_ref, cx))?;

    let (worktree_id, worktree_abs, target_dir_rel) = resolved;
    let worktree = project_ref.worktree_for_id(worktree_id, cx)?;
    let snapshot = worktree.read(cx).snapshot();

    let project_paths: Vec<String> = snapshot
        .entries(false, 0)
        .filter(|entry| {
            entry.is_file()
                && entry
                    .path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("csproj"))
        })
        .map(|entry| entry.path.as_unix_str().to_string())
        .collect();
    let project_path_refs: Vec<&str> = project_paths.iter().map(String::as_str).collect();

    let probe_path = if target_dir_rel.is_empty() {
        "_.cs".to_string()
    } else {
        format!("{target_dir_rel}/_.cs")
    };
    let project_file_rel =
        nearest_project(&probe_path, &project_path_refs).map(ToString::to_string);

    let (project_dir_rel, initial_root_namespace) = match project_file_rel.as_deref() {
        Some(project_rel) => {
            let project_dir = parent_unix_path(project_rel).to_string();
            let fallback_root = project_root_namespace(project_rel, None);
            (project_dir, fallback_root)
        }
        None => {
            let root_name = worktree_abs
                .file_name()
                .and_then(|name| name.to_str())
                .map(sanitize_namespace_segment)
                .unwrap_or_default();
            (String::new(), root_name)
        }
    };

    let target_dir_abs = join_unix_rel(&worktree_abs, &target_dir_rel);
    let sibling_cs_abs = snapshot
        .entries(false, 0)
        .find(|entry| {
            entry.is_file()
                && entry
                    .path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("cs"))
                && entry.path.parent().map(|parent| parent.as_unix_str())
                    == Some(target_dir_rel.as_str())
        })
        .map(|entry| worktree_abs.join(entry.path.as_unix_str()));

    let editorconfig_candidates =
        collect_editorconfig_candidates(&worktree_abs, &target_dir_abs, &project_dir_rel);

    Some(TargetContext {
        worktree_abs,
        target_dir_rel,
        target_dir_abs,
        project_file_rel,
        project_dir_rel,
        initial_root_namespace,
        sibling_cs_abs,
        editorconfig_candidates,
    })
}

fn worktree_for_abs_dir(
    project: &Project,
    directory: &Path,
    cx: &App,
) -> Option<(WorktreeId, PathBuf, String)> {
    let mut best_match: Option<(usize, WorktreeId, PathBuf, String)> = None;
    for worktree in project.visible_worktrees(cx) {
        let worktree_ref = worktree.read(cx);
        let worktree_abs = worktree_ref.snapshot().abs_path().to_path_buf();
        if let Ok(relative) = directory.strip_prefix(&worktree_abs) {
            let depth = worktree_abs.as_os_str().len();
            let rel_unix = path_to_unix_rel(relative);
            if best_match
                .as_ref()
                .is_none_or(|(best_depth, _, _, _)| depth > *best_depth)
            {
                best_match = Some((depth, worktree_ref.id(), worktree_abs, rel_unix));
            }
        }
    }
    best_match.map(|(_, id, abs, rel)| (id, abs, rel))
}

fn resolve_from_active_editor(
    workspace: &Workspace,
    project: &Project,
    cx: &App,
) -> Option<(WorktreeId, PathBuf, String)> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
    let file = buffer.read(cx).file()?;
    let worktree_id = file.worktree_id(cx);
    if let Some(active_worktree_id) = project.active_worktree_id(cx)
        && active_worktree_id != worktree_id
    {
        return None;
    }
    let worktree = project.worktree_for_id(worktree_id, cx)?;
    let worktree_abs = worktree.read(cx).snapshot().abs_path().to_path_buf();
    let target_dir_rel = file
        .path()
        .parent()
        .map(|parent| parent.as_unix_str().to_string())
        .unwrap_or_default();
    Some((worktree_id, worktree_abs, target_dir_rel))
}

fn resolve_from_active_worktree(
    project: &Project,
    cx: &App,
) -> Option<(WorktreeId, PathBuf, String)> {
    let worktree = project
        .active_worktree(cx)
        .or_else(|| project.visible_worktrees(cx).next())?;
    let worktree_ref = worktree.read(cx);
    let worktree_id = worktree_ref.id();
    let worktree_abs = worktree_ref.snapshot().abs_path().to_path_buf();
    Some((worktree_id, worktree_abs, String::new()))
}

fn collect_editorconfig_candidates(
    worktree_abs: &Path,
    target_dir_abs: &Path,
    project_dir_rel: &str,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut current = Some(target_dir_abs);
    while let Some(directory) = current {
        let candidate = directory.join(".editorconfig");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
        if directory == worktree_abs {
            break;
        }
        current = directory.parent();
    }
    let project_editorconfig = join_unix_rel(worktree_abs, project_dir_rel).join(".editorconfig");
    if !candidates.contains(&project_editorconfig) {
        candidates.push(project_editorconfig);
    }
    let root_editorconfig = worktree_abs.join(".editorconfig");
    if !candidates.contains(&root_editorconfig) {
        candidates.push(root_editorconfig);
    }
    candidates
}

fn spawn_metadata_refinement(
    fs: Arc<dyn Fs>,
    context: TargetContext,
    window: &mut Window,
    cx: &mut Context<Picker<NewTypePickerDelegate>>,
) -> Task<()> {
    cx.spawn_in(window, async move |picker, cx| {
        let project_file = match context.project_file_rel.as_deref() {
            Some(project_rel) => {
                let project_abs = context.worktree_abs.join(project_rel);
                fs.load(&project_abs)
                    .await
                    .ok()
                    .and_then(|text| ProjectFile::parse(&text).ok())
            }
            None => None,
        };

        let refined_root = match context.project_file_rel.as_deref() {
            Some(project_rel) => project_root_namespace(project_rel, project_file.as_ref()),
            None => context.initial_root_namespace.clone(),
        };

        let mut editorconfig_with_setting = None;
        for candidate in &context.editorconfig_candidates {
            if let Ok(text) = fs.load(candidate).await
                && text
                    .to_ascii_lowercase()
                    .contains("csharp_style_namespace_declarations")
            {
                editorconfig_with_setting = Some(text);
                break;
            }
        }

        let sibling_sample = match context.sibling_cs_abs.as_ref() {
            Some(sibling_path) => fs.load(sibling_path).await.ok(),
            None => None,
        };

        let style = detect_namespace_style(
            editorconfig_with_setting.as_deref(),
            project_file.as_ref(),
            sibling_sample.as_deref(),
        );

        picker
            .update(cx, |picker, cx| {
                picker.delegate.root_namespace = refined_root;
                picker.delegate.namespace_style = style;
                cx.notify();
            })
            .log_err();
    })
}

fn parent_unix_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join_unix_rel(base: &Path, unix_rel: &str) -> PathBuf {
    if unix_rel.is_empty() {
        base.to_path_buf()
    } else {
        base.join(unix_rel)
    }
}

fn path_to_unix_rel(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(segment) => segment.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_segments_from_project<'a>(
    project_dir_rel: &str,
    target_dir_rel: &'a str,
) -> Vec<&'a str> {
    let suffix = if project_dir_rel.is_empty() {
        target_dir_rel
    } else if target_dir_rel == project_dir_rel {
        ""
    } else {
        target_dir_rel
            .strip_prefix(project_dir_rel)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(target_dir_rel)
    };
    suffix
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

pub(crate) struct NewTypePickerDelegate {
    workspace: WeakEntity<Workspace>,
    fs: Arc<dyn Fs>,
    context: TargetContext,
    root_namespace: String,
    namespace_style: NamespaceStyle,
    selected_index: usize,
    input: String,
    error: Option<String>,
    creating: bool,
    metadata_task: Option<Task<()>>,
    create_task: Option<Task<()>>,
}

impl NewTypePickerDelegate {
    fn new(
        workspace: WeakEntity<Workspace>,
        fs: Arc<dyn Fs>,
        context: TargetContext,
        initial_kind: CSharpTemplateKind,
    ) -> Self {
        let root_namespace = context.initial_root_namespace.clone();
        Self {
            workspace,
            fs,
            context,
            root_namespace,
            namespace_style: NamespaceStyle::FileScoped,
            selected_index: initial_kind.index(),
            input: String::new(),
            error: None,
            creating: false,
            metadata_task: None,
            create_task: None,
        }
    }

    pub(crate) fn selected_kind(&self) -> CSharpTemplateKind {
        CSharpTemplateKind::ALL
            .get(self.selected_index)
            .copied()
            .unwrap_or(CSharpTemplateKind::Class)
    }

    #[cfg(test)]
    pub(crate) fn footer_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn target_namespace_for(&self, extra_subdirectories: &[String]) -> Option<String> {
        let mut segments = relative_segments_from_project(
            &self.context.project_dir_rel,
            &self.context.target_dir_rel,
        );
        for subdirectory in extra_subdirectories {
            segments.push(subdirectory.as_str());
        }
        compute_namespace(&self.root_namespace, &segments)
    }

    fn preview_relative_path(&self, subdirectories: &[String], file_name: &str) -> String {
        let mut parts = Vec::new();
        if !self.context.target_dir_rel.is_empty() {
            parts.push(self.context.target_dir_rel.as_str());
        }
        for subdirectory in subdirectories {
            parts.push(subdirectory.as_str());
        }
        parts.push(file_name);
        parts.join("/")
    }
}

impl PickerDelegate for NewTypePickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "new c# type"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        self.selected_kind().placeholder().into()
    }

    fn match_count(&self) -> usize {
        CSharpTemplateKind::ALL.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        if index < CSharpTemplateKind::ALL.len() {
            self.selected_index = index;
        }
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        // Keep `selected_index` intact so typing a name preserves the chosen command template.
        self.input = query;
        self.error = None;
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.creating {
            return;
        }
        let parsed = match parse_type_input(&self.input) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };

        let kind = self.selected_kind();
        let namespace = self.target_namespace_for(&parsed.subdirectories);
        let rendered = render_csharp_file(
            kind,
            &parsed.type_name,
            namespace.as_deref(),
            self.namespace_style,
        );

        let mut target_path = self.context.target_dir_abs.clone();
        for subdirectory in &parsed.subdirectories {
            target_path.push(subdirectory);
        }
        target_path.push(&parsed.file_name);

        let file_name = parsed.file_name;
        let fs = self.fs.clone();
        let workspace = self.workspace.clone();
        self.error = None;
        self.creating = true;
        cx.notify();

        self.create_task = Some(cx.spawn_in(window, async move |picker, cx| {
            let outcome =
                create_and_open_csharp_file(fs, workspace, target_path, &file_name, rendered, cx)
                    .await;

            match outcome {
                Ok(()) => {
                    picker
                        .update(cx, |_, cx| {
                            cx.emit(DismissEvent);
                        })
                        .log_err();
                }
                Err(message) => {
                    picker
                        .update(cx, |picker, cx| {
                            picker.delegate.creating = false;
                            picker.delegate.error = Some(message);
                            cx.notify();
                        })
                        .log_err();
                }
            }
        }));
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {
        self.metadata_task = None;
        self.create_task = None;
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let kind = CSharpTemplateKind::ALL.get(index)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .gap_3()
                        .child(HighlightedLabel::new(kind.label(), Vec::new()))
                        .child(
                            Label::new(kind.description())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                ),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let (message, color): (SharedString, Color) = if let Some(error) = &self.error {
            (error.clone().into(), Color::Error)
        } else if self.input.trim().is_empty() {
            let folder = if self.context.target_dir_rel.is_empty() {
                "/"
            } else {
                self.context.target_dir_rel.as_str()
            };
            let text = match self.target_namespace_for(&[]) {
                Some(namespace) => format!("Folder: {folder}  •  namespace {namespace}"),
                None => format!("Folder: {folder}"),
            };
            (text.into(), Color::Muted)
        } else {
            match parse_type_input(&self.input) {
                Ok(parsed) => {
                    let preview_path =
                        self.preview_relative_path(&parsed.subdirectories, &parsed.file_name);
                    let text = match self.target_namespace_for(&parsed.subdirectories) {
                        Some(namespace) => {
                            format!("Create {preview_path}  •  namespace {namespace}")
                        }
                        None => format!("Create {preview_path}"),
                    };
                    (text.into(), Color::Muted)
                }
                Err(error) => (error.to_string().into(), Color::Warning),
            }
        };

        Some(
            h_flex()
                .w_full()
                .px_2p5()
                .py_1p5()
                .child(Label::new(message).size(LabelSize::Small).color(color))
                .into_any_element(),
        )
    }
}

async fn create_and_open_csharp_file(
    fs: Arc<dyn Fs>,
    workspace: WeakEntity<Workspace>,
    target_path: PathBuf,
    file_name: &str,
    rendered: dotnet::RenderedCSharpFile,
    cx: &mut gpui::AsyncWindowContext,
) -> std::result::Result<(), String> {
    if matches!(fs.metadata(&target_path).await, Ok(Some(_))) {
        return Err(format!("File already exists: {file_name}"));
    }

    if let Some(parent) = target_path.parent() {
        fs.create_dir(parent)
            .await
            .map_err(|error| format!("Could not create directory: {error:#}"))?;
    }

    fs.atomic_write(target_path.clone(), rendered.content)
        .await
        .map_err(|error| format!("Could not write {file_name}: {error:#}"))?;

    let open_task = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(target_path, OpenOptions::default(), window, cx)
        })
        .map_err(|error| format!("Could not open workspace: {error:#}"))?;

    // Detach the post-open cursor jump onto the window because opening an editor focuses it,
    // which dismisses the modal and drops `NewTypePickerDelegate::create_task`.
    cx.update(|window, cx| {
        window
            .spawn(cx, async move |cx| {
                let item = open_task.await?;
                if let Some(editor) = cx.update(|_, cx| item.act_as::<Editor>(cx))? {
                    editor.update_in(cx, |editor, window, cx| {
                        editor.go_to_singleton_buffer_point(
                            text::Point::new(rendered.cursor_row, rendered.cursor_column),
                            window,
                            cx,
                        );
                        editor.focus_handle(cx).focus(window, cx);
                    })?;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    })
    .with_context(|| format!("scheduling cursor jump for {file_name}"))
    .map_err(|error| format!("{error:#}"))?;

    Ok(())
}
