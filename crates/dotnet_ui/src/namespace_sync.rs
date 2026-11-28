use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use dotnet::{
    NamespaceSyncPlan, ProjectFile, TextSpanEdit, apply_text_edits, compute_namespace,
    is_project_file, is_syncable_csharp_path, plan_namespace_sync, project_root_namespace,
    sanitize_namespace_segment,
};
use editor::{CSHARP_LANGUAGE_NAME, CustomContextMenuEntry};
use fs::Fs;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, ParentElement as _, Render, Styled as _, Task, WeakEntity, Window,
    actions, rems,
};
use project::Project;
use ui::{Button, ButtonStyle, Color, Icon, IconName, IconSize, Label, h_flex, prelude::*, v_flex};
use util::ResultExt as _;
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

actions!(
    dotnet,
    [
        /// Synchronizes C# namespace declarations and referencing using directives to match folder paths.
        AdjustNamespaces,
    ]
);

struct AdjustNamespacesToast;

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestNamespaceModals(pub Vec<Entity<NamespaceSyncModal>>);

#[cfg(test)]
impl gpui::Global for TestNamespaceModals {}

/// Registers the workspace `AdjustNamespaces` action and C# right-click `Refactor -> Adjust Namespaces…` entry.
pub fn init(cx: &mut App) {
    editor::register_refactor_menu_contributor(
        |request, cx| {
            let buffer = request.buffer.read(cx);
            let is_csharp = buffer
                .language()
                .is_some_and(|language| language.name().as_ref() == CSHARP_LANGUAGE_NAME)
                || buffer.file().is_some_and(|file| {
                    Path::new(file.file_name(cx))
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("cs"))
                });
            if !is_csharp {
                return Vec::new();
            }
            let Some(abs_path) = buffer
                .file()
                .and_then(|file| file.as_local())
                .map(|local| local.abs_path(cx))
            else {
                return Vec::new();
            };
            let Some(workspace) = request.workspace.map(|ws| ws.downgrade()) else {
                return Vec::new();
            };
            vec![CustomContextMenuEntry {
                label: "Adjust Namespaces…".into(),
                action: Some(Box::new(AdjustNamespaces)),
                handler: Rc::new(move |window, cx| {
                    adjust_namespaces_for_path(workspace.clone(), abs_path.clone(), window, cx);
                }),
            }]
        },
        cx,
    );

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &AdjustNamespaces, window, cx| {
            let target = active_target_path(workspace, cx);
            let Some(target) = target else {
                workspace.show_toast(
                    Toast::new(
                        NotificationId::unique::<AdjustNamespacesToast>(),
                        "Open a local .NET file or folder to adjust namespaces.",
                    )
                    .autohide(),
                    cx,
                );
                return;
            };
            adjust_namespaces_for_path(workspace.weak_handle(), target, window, cx);
        });
    })
    .detach();
}

fn active_target_path(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let project = workspace.project().read(cx);
    if !project.is_local() {
        return None;
    }
    let active_worktree_id = project.active_worktree_id(cx);
    if let Some(item) = workspace.active_item(cx)
        && let Some(project_path) = item.project_path(cx)
        && active_worktree_id.is_none_or(|id| id == project_path.worktree_id)
        && let Some(abs) = project.absolute_path(&project_path, cx)
    {
        return Some(abs);
    }
    project
        .active_worktree(cx)
        .or_else(|| project.visible_worktrees(cx).next())
        .map(|worktree| worktree.read(cx).snapshot().abs_path().to_path_buf())
}

/// Checks moved/renamed C# files or folders and opens a confirmation modal if any namespaces
/// no longer match their folder paths. Does nothing silently when no namespaces need changes.
pub fn prompt_namespace_sync_after_move(
    workspace: WeakEntity<Workspace>,
    moved_abs_paths: Vec<PathBuf>,
    window: &mut Window,
    cx: &mut App,
) {
    let normalized_targets: Vec<PathBuf> = moved_abs_paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if normalized_targets.is_empty() {
        return;
    }
    launch_namespace_sync_scan(workspace, normalized_targets, true, window, cx);
}

/// Scans `target_path` (a `.cs` file, folder, `.csproj` file, or worktree root) and opens a
/// confirmation popup if any C# namespaces differ from their folder paths.
pub fn adjust_namespaces_for_path(
    workspace: WeakEntity<Workspace>,
    target_path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    let normalized = if is_project_file(&target_path.to_string_lossy()) {
        target_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(target_path)
    } else {
        target_path
    };
    launch_namespace_sync_scan(workspace, vec![normalized], false, window, cx);
}

fn launch_namespace_sync_scan(
    workspace: WeakEntity<Workspace>,
    target_paths: Vec<PathBuf>,
    silent_when_empty: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Ok((project, fs, worktree_roots, open_buffer_texts)) =
            workspace.read_with(cx, |workspace, cx| {
                let project = workspace.project().clone();
                let project_ref = project.read(cx);
                let fs = project_ref.fs().clone();

                let mut worktree_roots = Vec::new();
                let mut csproj_paths = Vec::new();
                let mut cs_paths = Vec::new();
                for worktree in project_ref.visible_worktrees(cx) {
                    let snapshot = worktree.read(cx).snapshot();
                    let root = snapshot.abs_path().to_path_buf();
                    worktree_roots.push(root);
                    for entry in snapshot.files(false, 0) {
                        if entry.is_ignored {
                            continue;
                        }
                        let abs = snapshot.absolutize(&entry.path);
                        if is_project_file(entry.path.as_unix_str()) {
                            csproj_paths.push(abs);
                        } else if is_syncable_csharp_path(&abs) {
                            cs_paths.push(abs);
                        }
                    }
                }

                let mut open_buffer_texts = HashMap::new();
                for buffer in project_ref.opened_buffers(cx) {
                    let buffer_ref = buffer.read(cx);
                    if let Some(file) = buffer_ref.file().and_then(|file| file.as_local()) {
                        open_buffer_texts.insert(file.abs_path(cx), buffer_ref.text());
                    }
                }

                (
                    project,
                    fs,
                    (worktree_roots, csproj_paths, cs_paths),
                    open_buffer_texts,
                )
            })
        else {
            return;
        };

        if !project.read(cx).is_local() {
            return;
        }

        let (worktree_roots, csproj_paths, cs_paths) = worktree_roots;
        let workspace_for_spawn = workspace.clone();
        window
            .spawn(cx, async move |cx| {
                let workspace = workspace_for_spawn;
                let plan = cx
                    .background_spawn(async move {
                        build_namespace_sync_plan(
                            fs.as_ref(),
                            &worktree_roots,
                            &csproj_paths,
                            &cs_paths,
                            &target_paths,
                            &open_buffer_texts,
                        )
                        .await
                    })
                    .await;

                if plan.is_empty() {
                    if !silent_when_empty {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<AdjustNamespacesToast>(),
                                        "All namespaces already match the folder structure.",
                                    )
                                    .autohide(),
                                    cx,
                                );
                            })
                            .ok();
                    }
                    return anyhow::Ok(());
                }

                let weak_for_modal = workspace.clone();
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        let modal = NamespaceSyncModal::new(
                            weak_for_modal,
                            project.clone(),
                            plan,
                            window,
                            cx,
                        );
                        #[cfg(test)]
                        {
                            let entity = cx.entity();
                            cx.default_global::<TestNamespaceModals>().0.push(entity);
                        }
                        modal
                    });
                })?;
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    });
}

async fn build_namespace_sync_plan(
    fs: &dyn Fs,
    worktree_roots: &[PathBuf],
    csproj_paths: &[PathBuf],
    indexed_cs_paths: &[PathBuf],
    target_paths: &[PathBuf],
    open_buffer_texts: &HashMap<PathBuf, String>,
) -> NamespaceSyncPlan {
    let mut parsed_projects: Vec<(PathBuf, Option<ProjectFile>)> =
        Vec::with_capacity(csproj_paths.len());
    for csproj in csproj_paths {
        let project_file = fs
            .load(csproj)
            .await
            .ok()
            .and_then(|xml| ProjectFile::parse(&xml).ok());
        parsed_projects.push((csproj.clone(), project_file));
    }

    // Collect every syncable .cs file across worktrees AND under explicit targets (in case a newly
    // moved folder has not completed worktree indexing yet).
    let mut unique_cs_paths: HashSet<PathBuf> = indexed_cs_paths.iter().cloned().collect();
    for target in target_paths {
        if target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cs"))
        {
            if is_syncable_csharp_path(target) {
                unique_cs_paths.insert(target.clone());
            }
        } else {
            collect_cs_files_from_fs(fs, target, &mut unique_cs_paths).await;
        }
    }

    let mut sorted_cs_paths: Vec<PathBuf> = unique_cs_paths.into_iter().collect();
    sorted_cs_paths.sort();

    let mut all_workspace_files = Vec::with_capacity(sorted_cs_paths.len());
    let mut target_files = Vec::new();

    for path in sorted_cs_paths {
        let source = if let Some(text) = open_buffer_texts.get(&path) {
            text.clone()
        } else if let Ok(text) = fs.load(&path).await {
            text
        } else {
            continue;
        };

        let is_target = target_paths
            .iter()
            .any(|target| path == *target || path.starts_with(target));
        if is_target
            && let Some(expected_ns) =
                expected_namespace_for_file(&path, &parsed_projects, worktree_roots)
        {
            target_files.push((path.clone(), source.clone(), expected_ns));
        }
        all_workspace_files.push((path, source));
    }

    plan_namespace_sync(&target_files, &all_workspace_files)
}

async fn collect_cs_files_from_fs(fs: &dyn Fs, root: &Path, out: &mut HashSet<PathBuf>) {
    use futures::StreamExt as _;
    let mut queue = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        let Ok(mut entries) = fs.read_dir(&dir).await else {
            continue;
        };
        while let Some(Ok(entry)) = entries.next().await {
            let name = entry
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.eq_ignore_ascii_case("bin")
                || name.eq_ignore_ascii_case("obj")
                || name.eq_ignore_ascii_case(".git")
                || name.eq_ignore_ascii_case("Migrations")
            {
                continue;
            }
            if is_syncable_csharp_path(&entry) {
                out.insert(entry);
            } else if fs.is_dir(&entry).await {
                queue.push(entry);
            }
        }
    }
}

fn expected_namespace_for_file(
    cs_path: &Path,
    projects: &[(PathBuf, Option<ProjectFile>)],
    worktree_roots: &[PathBuf],
) -> Option<String> {
    let cs_dir = cs_path.parent()?;
    let mut enclosing_project: Option<(&PathBuf, &Option<ProjectFile>)> = None;
    for (proj_path, proj_file) in projects {
        let Some(proj_dir) = proj_path.parent() else {
            continue;
        };
        if cs_dir.starts_with(proj_dir)
            && enclosing_project.is_none_or(|(best_path, _)| {
                proj_path.as_os_str().len() > best_path.as_os_str().len()
            })
        {
            enclosing_project = Some((proj_path, proj_file));
        }
    }

    let (root_namespace, base_dir) = if let Some((proj_path, proj_file)) = enclosing_project {
        let proj_dir = proj_path.parent()?;
        (
            project_root_namespace(&proj_path.to_string_lossy(), proj_file.as_ref()),
            proj_dir,
        )
    } else {
        let root_dir = worktree_roots
            .iter()
            .filter(|root| cs_dir.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())?
            .as_path();
        let root_name = root_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(sanitize_namespace_segment)?;
        (root_name, root_dir)
    };

    let relative = cs_dir.strip_prefix(base_dir).ok()?;
    let segments: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_string))
        .collect();
    let segment_refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    compute_namespace(&root_namespace, &segment_refs)
}

/// Confirmation modal asking the user whether to update C# namespaces and referencing `using`s.
pub(crate) struct NamespaceSyncModal {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    pub(crate) plan: NamespaceSyncPlan,
    focus_handle: FocusHandle,
    applying: bool,
    _apply_task: Option<Task<()>>,
}

impl NamespaceSyncModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        plan: NamespaceSyncPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        Self {
            workspace,
            project,
            plan,
            focus_handle,
            applying: false,
            _apply_task: None,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.applying {
            cx.emit(DismissEvent);
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_plan(window, cx);
    }

    fn apply_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying {
            return;
        }
        self.applying = true;
        cx.notify();

        let project = self.project.clone();
        let workspace = self.workspace.clone();
        let fs = project.read(cx).fs().clone();
        let plan = self.plan.clone();

        self._apply_task = Some(cx.spawn_in(window, async move |this, cx| {
            let mut per_file_edits: HashMap<PathBuf, Vec<TextSpanEdit>> = HashMap::new();
            for change in &plan.file_changes {
                per_file_edits
                    .entry(change.path.clone())
                    .or_default()
                    .extend(change.edits.clone());
            }
            for change in &plan.using_changes {
                per_file_edits
                    .entry(change.path.clone())
                    .or_default()
                    .extend(change.edits.clone());
            }

            for (path, edits) in per_file_edits {
                let open_buffer = project.update(cx, |project, cx| {
                    let project_path = project.find_project_path(&path, cx)?;
                    project.get_open_buffer(&project_path, cx)
                });

                if let Some(buffer) = open_buffer {
                    let was_dirty = buffer.update(cx, |buffer, cx| {
                        let dirty = buffer.is_dirty();
                        let span_edits = edits
                            .iter()
                            .map(|edit| (edit.start..edit.end, edit.replacement.as_str()))
                            .collect::<Vec<_>>();
                        buffer.edit(span_edits, None, cx);
                        dirty
                    });
                    if !was_dirty {
                        let save_task =
                            project.update(cx, |project, cx| project.save_buffer(buffer, cx));
                        save_task.await.log_err();
                    }
                } else if let Ok(source) = fs.load(&path).await {
                    let updated = apply_text_edits(&source, &edits);
                    fs.atomic_write(path, updated).await.log_err();
                }
            }

            let file_count = plan.file_changes.len();
            let using_count = plan.total_using_edits();
            let message = match (file_count, using_count) {
                (f, 0) => format!("Updated namespace in {f} file(s)."),
                (f, u) => {
                    format!("Updated namespace in {f} file(s) and {u} using/reference update(s).")
                }
            };
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(NotificationId::unique::<AdjustNamespacesToast>(), message)
                            .autohide(),
                        cx,
                    );
                })
                .ok();
            this.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
        }));
    }
}

impl ModalView for NamespaceSyncModal {}
impl EventEmitter<DismissEvent> for NamespaceSyncModal {}

impl Focusable for NamespaceSyncModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for NamespaceSyncModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let file_count = self.plan.file_changes.len();
        let using_count = self.plan.total_using_edits();
        let using_files = self.plan.using_changes.len();

        let summary = if using_count > 0 {
            format!(
                "Update {file_count} file namespace(s) and {using_count} using/reference update(s) across {using_files} file(s)?"
            )
        } else {
            format!("Update namespace in {file_count} file(s) to match the folder structure?")
        };

        let preview_items: Vec<_> = self.plan.file_changes.iter().take(8).collect();
        let remaining = self
            .plan
            .file_changes
            .len()
            .saturating_sub(preview_items.len());

        v_flex()
            .id("dotnet-namespace-sync-modal")
            .key_context("NamespaceSyncModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(34.))
            .elevation_3(cx)
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(IconName::FileCode)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(Label::new("Update Namespaces?").size(LabelSize::Large)),
            )
            .child(
                Label::new(summary)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .bg(colors.surface_background)
                    .children(preview_items.into_iter().map(|change| {
                        let file_name = change
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        h_flex()
                            .w_full()
                            .justify_between()
                            .gap_2()
                            .child(Label::new(file_name).size(LabelSize::Small))
                            .child(
                                Label::new(format!(
                                    "{} -> {}",
                                    change.old_namespace, change.new_namespace
                                ))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                            )
                    }))
                    .when(remaining > 0, |list| {
                        list.child(
                            Label::new(format!("+ {remaining} more file(s)"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("namespace-sync-keep", "Keep Existing")
                            .style(ButtonStyle::Subtle)
                            .disabled(self.applying)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("namespace-sync-apply", "Update Namespaces")
                            .style(ButtonStyle::Filled)
                            .disabled(self.applying)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_plan(window, cx);
                            })),
                    ),
            )
    }
}
