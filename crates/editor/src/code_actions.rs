use super::*;
use crate::code_context_menus::CodeActionsMenuEntry;

impl Editor {
    /// Toggles an action selection menu for the latest selection.
    /// May show LSP code actions, code lens' command, runnables and potentially more entities applicable as actions.
    /// Previous menu toggled with this method will be closed.
    pub fn toggle_code_actions(
        &mut self,
        action: &ToggleCodeActions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let quick_launch = action.quick_launch;
        let mut context_menu = self.context_menu.borrow_mut();
        if let Some(CodeContextMenu::CodeActions(code_actions)) = context_menu.as_ref() {
            if code_actions.deployed_from == action.deployed_from {
                // Toggle if we're selecting the same one
                *context_menu = None;
                cx.notify();
                return;
            } else {
                // Otherwise, clear it and start a new one
                *context_menu = None;
                cx.notify();
            }
        }
        drop(context_menu);
        let snapshot = self.snapshot(window, cx);
        let deployed_from = action.deployed_from.clone();
        let action = action.clone();
        self.completion_tasks.clear();
        self.discard_edit_prediction(EditPredictionDiscardReason::Ignored, cx);

        let multibuffer_point = match &action.deployed_from {
            Some(CodeActionSource::Indicator(row)) | Some(CodeActionSource::RunMenu(row)) => {
                DisplayPoint::new(*row, 0).to_point(&snapshot)
            }
            _ => self
                .selections
                .newest::<Point>(&snapshot.display_snapshot)
                .head(),
        };
        let Some((buffer, buffer_row)) = snapshot
            .buffer_snapshot()
            .buffer_line_for_row(MultiBufferRow(multibuffer_point.row))
            .and_then(|(buffer_snapshot, range)| {
                self.buffer()
                    .read(cx)
                    .buffer(buffer_snapshot.remote_id())
                    .map(|buffer| (buffer, range.start.row))
            })
        else {
            return;
        };
        let buffer_id = buffer.read(cx).remote_id();
        let tasks = self
            .runnables
            .runnables((buffer_id, buffer_row))
            .map(|t| Arc::new(t.to_owned()));

        let project = self.project.clone();
        let runnable_task = match deployed_from {
            Some(CodeActionSource::Indicator(_)) => Task::ready(Ok(Default::default())),
            _ => {
                let mut task_context_task = Task::ready(Ok(None));
                let workspace = self.workspace().map(|w| w.downgrade());
                if let Some(tasks) = &tasks
                    && let Some(project) = project
                {
                    task_context_task =
                        Self::build_tasks_context(&project, &buffer, buffer_row, tasks, cx);
                }

                cx.spawn_in(window, {
                    let buffer = buffer.clone();
                    async move |editor, cx| {
                        let task_context = match workspace {
                            Some(ws) => task_context_task
                                .await
                                .notify_workspace_async_err(ws, cx)
                                .flatten(),
                            None => task_context_task.await.ok().flatten(),
                        };

                        let resolved_tasks =
                            tasks
                                .zip(task_context.clone())
                                .map(|(tasks, task_context)| ResolvedTasks {
                                    templates: tasks.resolve(&task_context).collect(),
                                    position: snapshot.buffer_snapshot().anchor_before(Point::new(
                                        multibuffer_point.row,
                                        tasks.column,
                                    )),
                                });
                        let debug_scenarios = editor
                            .update(cx, |editor, cx| {
                                editor.debug_scenarios(&resolved_tasks, &buffer, cx)
                            })?
                            .await;
                        anyhow::Ok((resolved_tasks, debug_scenarios, task_context))
                    }
                })
            }
        };

        let toggle_task = cx.spawn_in(window, async move |editor, cx| {
            let (resolved_tasks, debug_scenarios, task_context) = runnable_task.await?;

            let code_actions = if let Some(CodeActionSource::RunMenu(_)) = &deployed_from {
                None
            } else {
                editor.update(cx, |editor, _cx| match &editor.code_actions_for_selection {
                    CodeActionsForSelection::None => None,
                    CodeActionsForSelection::Fetching(task) => Some(task.clone()),
                    CodeActionsForSelection::Ready(action_fetch_ready) => {
                        Some(Task::ready(Some(action_fetch_ready.clone())).shared())
                    }
                })?
            };
            let code_actions = match code_actions {
                Some(code_actions) => code_actions
                    .await
                    .filter(|ActionFetchReady { location, .. }| {
                        let snapshot = location.buffer.read_with(cx, |buffer, _| buffer.snapshot());
                        let point_range = location.range.to_point(&snapshot);
                        (point_range.start.row..=point_range.end.row).contains(&buffer_row)
                    })
                    .map(|ActionFetchReady { actions, .. }| actions),
                None => None,
            };

            editor.update_in(cx, |editor, window, cx| {
                let spawn_straight_away = quick_launch
                    && resolved_tasks
                        .as_ref()
                        .is_some_and(|tasks| tasks.templates.len() == 1)
                    && code_actions
                        .as_ref()
                        .is_none_or(|actions| actions.is_empty())
                    && debug_scenarios.is_empty();

                crate::hover_popover::hide_hover(editor, cx);
                let actions = CodeActionContents::new(
                    resolved_tasks,
                    code_actions,
                    debug_scenarios,
                    task_context.unwrap_or_default(),
                );

                // Don't show the menu if there are no actions available
                if actions.is_empty() {
                    cx.notify();
                    return Task::ready(Ok(()));
                }

                *editor.context_menu.borrow_mut() = Some(CodeContextMenu::CodeActions(
                    CodeActionsMenu::new(buffer, actions, deployed_from),
                ));
                cx.notify();
                if spawn_straight_away
                    && let Some(task) = editor.confirm_code_action(
                        &ConfirmCodeAction { item_ix: Some(0) },
                        window,
                        cx,
                    )
                {
                    return task;
                }

                Task::ready(Ok(()))
            })
        });
        self.runnables_for_selection_toggle = cx.background_spawn(async move {
            match toggle_task.await {
                Ok(code_action_spawn) => match code_action_spawn.await {
                    Ok(()) => {}
                    Err(e) => log::error!("failed to spawn a toggled code action: {e:#}"),
                },
                Err(e) => log::error!("failed to toggle code actions: {e:#}"),
            }
        })
    }

    pub fn confirm_code_action(
        &mut self,
        action: &ConfirmCodeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        if self.read_only(cx) {
            return None;
        }

        // dotnet-fork: handle drill-down into groups / FixAll scopes and stepping back
        // without dismissing the code actions menu.
        enum MenuSelection {
            Handled,
            Execute {
                entry: CodeActionsMenuEntry,
                buffer: Entity<Buffer>,
                deployed_from: Option<CodeActionSource>,
                task_context: task::TaskContext,
            },
        }

        let selection = {
            let mut context_menu = self.context_menu.borrow_mut();
            let Some(CodeContextMenu::CodeActions(menu)) = context_menu.as_mut() else {
                return None;
            };
            let action_ix = action.item_ix.unwrap_or_else(|| menu.selected_index());
            let entry = menu.entry_at(action_ix)?.clone();
            match entry {
                CodeActionsMenuEntry::Back { .. } => {
                    menu.step_out(cx);
                    MenuSelection::Handled
                }
                CodeActionsMenuEntry::Group { .. } | CodeActionsMenuEntry::FixAll { .. } => {
                    menu.step_into_index(action_ix, cx);
                    MenuSelection::Handled
                }
                entry => {
                    let buffer = menu.buffer.clone();
                    let deployed_from = menu.deployed_from.clone();
                    let task_context = menu.actions.context.clone();
                    *context_menu = None;
                    cx.notify();
                    MenuSelection::Execute {
                        entry,
                        buffer,
                        deployed_from,
                        task_context,
                    }
                }
            }
        };

        let MenuSelection::Execute {
            entry,
            buffer,
            deployed_from,
            task_context,
        } = selection
        else {
            return Some(Task::ready(Ok(())));
        };

        let runnable_task_key = self.runnable_task_key_for_source(&deployed_from, window, cx);
        let workspace = self.workspace()?;

        match entry {
            CodeActionsMenuEntry::Leaf(CodeActionsItem::Task(task_source_kind, resolved_task)) => {
                if let Some((buffer_id, buffer_row)) = runnable_task_key {
                    self.set_runnable_task_status(
                        buffer_id,
                        buffer_row,
                        RunnableTaskStatus::Running,
                        cx,
                    );
                }
                let editor = cx.weak_entity();
                workspace.update(cx, |workspace, cx| {
                    if let Some((buffer_id, buffer_row)) = runnable_task_key {
                        workspace.schedule_resolved_task_with_completion(
                            task_source_kind,
                            resolved_task,
                            false,
                            move |result, cx| {
                                editor
                                    .update(cx, |editor, cx| {
                                        editor.set_runnable_task_status(
                                            buffer_id,
                                            buffer_row,
                                            RunnableTaskStatus::from(result),
                                            cx,
                                        );
                                    })
                                    .ok();
                            },
                            window,
                            cx,
                        );
                    } else {
                        workspace.schedule_resolved_task(
                            task_source_kind,
                            resolved_task,
                            false,
                            window,
                            cx,
                        );
                    }

                    Some(Task::ready(Ok(())))
                })
            }
            CodeActionsMenuEntry::Leaf(CodeActionsItem::CodeAction { action, provider }) => {
                let title = action.lsp_action.title().to_owned();
                if code_lens::try_handle_client_command(&action, self, &workspace, window, cx) {
                    return Some(Task::ready(Ok(())));
                }

                let apply_code_action =
                    provider.apply_code_action(buffer, action, true, window, cx);
                let workspace = workspace.downgrade();
                Some(cx.spawn_in(window, async move |editor, cx| {
                    let project_transaction = apply_code_action.await?;
                    Self::open_project_transaction(
                        &editor,
                        workspace,
                        project_transaction,
                        title,
                        cx,
                    )
                    .await
                }))
            }
            CodeActionsMenuEntry::Leaf(CodeActionsItem::DebugScenario(scenario)) => {
                let context = task_context.into();

                workspace.update(cx, |workspace, cx| {
                    dap::send_telemetry(&scenario, TelemetrySpawnLocation::Gutter, cx);
                    workspace.start_debug_session(
                        scenario,
                        context,
                        Some(buffer),
                        None,
                        window,
                        cx,
                    );
                });
                Some(Task::ready(Ok(())))
            }
            CodeActionsMenuEntry::FixAllScope {
                label,
                scope,
                server_id,
                mut params_template,
                scope_key,
                provider,
            } => {
                if let Some(obj) = params_template.as_object_mut() {
                    obj.insert(scope_key.to_string(), serde_json::Value::String(scope));
                }
                let apply_fix_all = provider.resolve_fix_all_code_action(
                    server_id,
                    params_template,
                    true,
                    window,
                    cx,
                );
                let workspace = workspace.downgrade();
                let title = label.to_string();
                Some(cx.spawn_in(window, async move |editor, cx| {
                    let project_transaction = apply_fix_all.await?;
                    Self::open_project_transaction(
                        &editor,
                        workspace,
                        project_transaction,
                        title,
                        cx,
                    )
                    .await
                }))
            }
            CodeActionsMenuEntry::Back { .. }
            | CodeActionsMenuEntry::Group { .. }
            | CodeActionsMenuEntry::FixAll { .. } => Some(Task::ready(Ok(()))),
        }
    }

    fn runnable_task_key_for_source(
        &self,
        source: &Option<CodeActionSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(BufferId, BufferRow)> {
        let display_row = match source {
            Some(CodeActionSource::RunMenu(row)) => *row,
            _ => return None,
        };
        let snapshot = self.snapshot(window, cx);
        let multibuffer_row =
            MultiBufferRow(DisplayPoint::new(display_row, 0).to_point(&snapshot).row);
        let (buffer_snapshot, range) = snapshot
            .buffer_snapshot()
            .buffer_line_for_row(multibuffer_row)?;
        Some((buffer_snapshot.remote_id(), range.start.row))
    }

    pub fn code_actions_enabled_for_toolbar(&self, cx: &App) -> bool {
        !self.code_action_providers.is_empty()
            && EditorSettings::get_global(cx).toolbar.code_actions
    }

    pub fn has_available_code_actions_for_selection(&self) -> bool {
        if let CodeActionsForSelection::Ready(ready) = &self.code_actions_for_selection {
            !ready.actions.is_empty()
        } else {
            false
        }
    }

    pub fn context_menu(&self) -> &RefCell<Option<CodeContextMenu>> {
        &self.context_menu
    }

    pub(super) fn render_inline_code_actions(
        &self,
        icon_size: ui::IconSize,
        display_row: DisplayRow,
        is_active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_tooltip = !self.context_menu_visible();
        IconButton::new("inline_code_actions", ui::IconName::BoltFilled)
            .icon_size(icon_size)
            .shape(ui::IconButtonShape::Square)
            .icon_color(ui::Color::Hidden)
            .toggle_state(is_active)
            .when(show_tooltip, |this| {
                this.tooltip({
                    let focus_handle = self.focus_handle.clone();
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "Toggle Code Actions",
                            &ToggleCodeActions {
                                deployed_from: None,
                                quick_launch: false,
                            },
                            &focus_handle,
                            cx,
                        )
                    }
                })
            })
            .on_click(cx.listener(move |editor, _: &ClickEvent, window, cx| {
                window.focus(&editor.focus_handle(cx), cx);
                editor.toggle_code_actions(
                    &crate::actions::ToggleCodeActions {
                        deployed_from: Some(crate::actions::CodeActionSource::Indicator(
                            display_row,
                        )),
                        quick_launch: false,
                    },
                    window,
                    cx,
                );
            }))
            .into_any_element()
    }

    pub(super) fn refresh_code_actions_for_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.code_actions_for_selection = CodeActionsForSelection::Fetching(
            cx.spawn_in(window, async move |editor, cx| {
                cx.background_executor()
                    .timer(CODE_ACTIONS_DEBOUNCE_TIMEOUT)
                    .await;

                let (start_buffer, start, _, end, _newest_selection) = editor
                    .update(cx, |editor, cx| {
                        let newest_selection = *editor.selections.newest_anchor();
                        if newest_selection.head().diff_base_anchor().is_some() {
                            return None;
                        }
                        let display_snapshot = editor.display_snapshot(cx);
                        let newest_selection_adjusted =
                            editor.selections.newest_adjusted(&display_snapshot);
                        let buffer = editor.buffer.read(cx);

                        let (start_buffer, start) =
                            buffer.text_anchor_for_position(newest_selection_adjusted.start, cx)?;
                        let (end_buffer, end) =
                            buffer.text_anchor_for_position(newest_selection_adjusted.end, cx)?;

                        Some((start_buffer, start, end_buffer, end, newest_selection))
                    })
                    .ok()
                    .flatten()
                    .filter(|(start_buffer, _, end_buffer, _, _)| start_buffer == end_buffer)?;

                let (providers, tasks) = editor
                    .update_in(cx, |editor, window, cx| {
                        let providers = editor.code_action_providers.clone();
                        let tasks = editor
                            .code_action_providers
                            .iter()
                            .map(|provider| {
                                provider.code_actions(&start_buffer, start..end, window, cx)
                            })
                            .collect::<Vec<_>>();
                        (providers, tasks)
                    })
                    .ok()?;

                let mut actions = Vec::new();
                for (provider, provider_actions) in
                    providers.into_iter().zip(future::join_all(tasks).await)
                {
                    if let Some(provider_actions) = provider_actions.log_err() {
                        actions.extend(provider_actions.into_iter().map(|action| {
                            AvailableCodeAction {
                                action,
                                provider: provider.clone(),
                            }
                        }));
                    }
                }

                editor
                    .update(cx, |editor, cx| {
                        let new_actions = if actions.is_empty() {
                            editor.code_actions_for_selection = CodeActionsForSelection::None;
                            None
                        } else {
                            let new_actions = ActionFetchReady {
                                location: Location {
                                    buffer: start_buffer,
                                    range: start..end,
                                },
                                actions: Rc::from(actions),
                            };
                            editor.code_actions_for_selection =
                                CodeActionsForSelection::Ready(new_actions.clone());
                            Some(new_actions)
                        };
                        cx.notify();
                        new_actions
                    })
                    .ok()
                    .flatten()
            })
            .shared(),
        );
    }

    fn debug_scenarios(
        &mut self,
        resolved_tasks: &Option<ResolvedTasks>,
        buffer: &Entity<Buffer>,
        cx: &mut App,
    ) -> Task<Vec<task::DebugScenario>> {
        maybe!({
            let project = self.project()?;
            let dap_store = project.read(cx).dap_store();
            let mut scenarios = vec![];
            let resolved_tasks = resolved_tasks.as_ref()?;
            let buffer = buffer.read(cx);
            let language = buffer.language()?;
            let debug_adapter = LanguageSettings::for_buffer(&buffer, cx)
                .debuggers
                .first()
                .map(SharedString::from)
                .or_else(|| language.config().debuggers.first().map(SharedString::from))?;

            dap_store.update(cx, |dap_store, cx| {
                for (_, task) in &resolved_tasks.templates {
                    let maybe_scenario = dap_store.debug_scenario_for_build_task(
                        task.original_task().clone(),
                        debug_adapter.clone().into(),
                        task.display_label().to_owned().into(),
                        cx,
                    );
                    scenarios.push(maybe_scenario);
                }
            });
            Some(cx.background_spawn(async move {
                futures::future::join_all(scenarios)
                    .await
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            }))
        })
        .unwrap_or_else(|| Task::ready(vec![]))
    }
}

pub trait CodeActionProvider {
    fn id(&self) -> Arc<str>;

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>>;

    fn apply_code_action(
        &self,
        buffer_handle: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>>;

    // dotnet-fork:
    fn resolve_fix_all_code_action(
        &self,
        _server_id: lsp::LanguageServerId,
        _params: serde_json::Value,
        _push_to_history: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        Task::ready(Ok(ProjectTransaction::default()))
    }
}

impl CodeActionProvider for Entity<Project> {
    fn id(&self) -> Arc<str> {
        "project".into()
    }

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        self.update(cx, |project, cx| {
            let code_lens_actions = if EditorSettings::get_global(cx).code_lens.show_in_menu() {
                Some(project.code_lens_actions(buffer, range.clone(), cx))
            } else {
                None
            };
            let code_actions = project.code_actions(buffer, range, None, cx);
            cx.background_spawn(async move {
                let code_lens_actions = match code_lens_actions {
                    Some(task) => task.await.context("code lens fetch")?.unwrap_or_default(),
                    None => Vec::new(),
                };
                let code_actions = code_actions
                    .await
                    .context("code action fetch")?
                    .unwrap_or_default();
                Ok(code_lens_actions.into_iter().chain(code_actions).collect())
            })
        })
    }

    fn apply_code_action(
        &self,
        buffer_handle: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        self.update(cx, |project, cx| {
            project.apply_code_action(buffer_handle, action, push_to_history, cx)
        })
    }

    // dotnet-fork:
    fn resolve_fix_all_code_action(
        &self,
        server_id: lsp::LanguageServerId,
        params: serde_json::Value,
        push_to_history: bool,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        self.update(cx, |project, cx| {
            project.resolve_fix_all_code_action(server_id, params, push_to_history, cx)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        actions::{ConfirmCodeAction, MoveLeft, MoveRight, ToggleCodeActions},
        code_context_menus::CodeActionsMenuEntry,
        editor_tests::init_test,
        test::editor_lsp_test_context::EditorLspTestContext,
    };
    use futures::StreamExt as _;
    use indoc::indoc;
    use std::sync::{Arc, Mutex};

    #[gpui::test]
    async fn test_code_actions_menu_two_level_refactor_nested_and_fix_all(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx, |_| {});

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        code_action_kinds: Some(vec![
                            lsp::CodeActionKind::QUICKFIX,
                            lsp::CodeActionKind::REFACTOR,
                        ]),
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            cx,
        )
        .await;

        cx.set_state("fn exaˇmple() { let x = 1; }");
        let file_uri = lsp::Uri::from_file_path(util::path!("/root/dir/file.rs")).unwrap();

        let mut code_action_requests = cx
            .set_request_handler::<lsp::request::CodeActionRequest, _, _>({
                let file_uri = file_uri.clone();
                move |_, _, _| {
                    let file_uri = file_uri.clone();
                    async move {
                        let nested_child = serde_json::json!({
                            "title": "Introduce local",
                            "kind": "refactor.extract",
                            "edit": {
                                "changes": {
                                    file_uri.as_str(): [{
                                        "range": {
                                            "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 0 }
                                        },
                                        "newText": "/* nested */ "
                                    }]
                                }
                            }
                        });
                        Ok(Some(vec![
                            lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                                title: "Add missing using".to_string(),
                                kind: Some(lsp::CodeActionKind::QUICKFIX),
                                ..Default::default()
                            }),
                            lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                                title: "Use explicit type".to_string(),
                                kind: Some(lsp::CodeActionKind::QUICKFIX),
                                command: Some(lsp::Command {
                                    title: "Fix All".to_string(),
                                    command: "roslyn.client.fixAllCodeAction".to_string(),
                                    arguments: Some(vec![serde_json::json!({
                                        "FixAllFlavors": ["Document", "Project", "Solution"],
                                        "Data": { "id": "IDE0007" }
                                    })]),
                                }),
                                ..Default::default()
                            }),
                            lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                                title: "Extract method".to_string(),
                                kind: Some(lsp::CodeActionKind::REFACTOR_EXTRACT),
                                ..Default::default()
                            }),
                            lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
                                title: "Introduce variable".to_string(),
                                kind: Some(lsp::CodeActionKind::REFACTOR),
                                command: Some(lsp::Command {
                                    title: "Nested".to_string(),
                                    command: "roslyn.client.nestedCodeAction".to_string(),
                                    arguments: Some(vec![serde_json::json!({
                                        "NestedCodeActions": [nested_child]
                                    })]),
                                }),
                                ..Default::default()
                            }),
                        ]))
                    }
                }
            });

        let received_fix_all = Arc::new(Mutex::new(None::<serde_json::Value>));
        cx.lsp
            .set_request_handler::<project::lsp_store::RoslynResolveFixAll, _, _>({
                let received_fix_all = received_fix_all.clone();
                let file_uri = file_uri.clone();
                move |params, _| {
                    *received_fix_all.lock().unwrap() = Some(params);
                    let file_uri = file_uri.clone();
                    async move {
                        Ok(Some(lsp::CodeAction {
                            title: "Fix all in Project".to_string(),
                            edit: Some(lsp::WorkspaceEdit {
                                changes: Some(std::collections::HashMap::from_iter([(
                                    file_uri,
                                    vec![lsp::TextEdit::new(
                                        lsp::Range::new(
                                            lsp::Position::new(0, 0),
                                            lsp::Position::new(0, 0),
                                        ),
                                        "/* fixall */ ".to_string(),
                                    )],
                                )])),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }))
                    }
                }
            });

        cx.run_until_parked();
        code_action_requests.next().await;
        cx.run_until_parked();

        // Open Cmd+. menu and check level 1 grouping.
        cx.update_editor(|editor, window, cx| {
            editor.toggle_code_actions(
                &ToggleCodeActions {
                    deployed_from: None,
                    quick_launch: false,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let root_labels: Vec<String> = cx.update_editor(|editor, _, _| {
            let guard = editor.context_menu.borrow();
            let Some(CodeContextMenu::CodeActions(menu)) = guard.as_ref() else {
                panic!("expected code actions menu");
            };
            menu.current_entries()
                .iter()
                .map(CodeActionsMenuEntry::menu_label)
                .collect()
        });
        assert_eq!(
            root_labels,
            vec!["Add missing using", "Use explicit type", "Refactor (2)"]
        );

        // Select "Refactor (2)" and drill in via MoveRight.
        cx.update_editor(|editor, window, cx| {
            editor.context_menu_next(&Default::default(), window, cx);
            editor.context_menu_next(&Default::default(), window, cx);
            editor.move_right(&MoveRight, window, cx);
        });
        let level2_labels: Vec<String> = cx.update_editor(|editor, _, _| {
            let guard = editor.context_menu.borrow();
            let Some(CodeContextMenu::CodeActions(menu)) = guard.as_ref() else {
                panic!("expected code actions menu");
            };
            assert!(menu.can_step_out());
            menu.current_entries()
                .iter()
                .map(CodeActionsMenuEntry::menu_label)
                .collect()
        });
        assert_eq!(
            level2_labels,
            vec!["← Refactor (2)", "Extract method", "Introduce variable"]
        );

        // Step out via MoveLeft, then drill back into Refactor (2) and nested "Introduce variable",
        // then confirm "Introduce local".
        let apply_task = cx.update_editor(|editor, window, cx| {
            editor.move_left(&MoveLeft, window, cx);
            editor.move_right(&MoveRight, window, cx);
            editor.context_menu_next(&Default::default(), window, cx);
            editor.move_right(&MoveRight, window, cx);
            editor.confirm_code_action(&ConfirmCodeAction { item_ix: None }, window, cx)
        });
        if let Some(task) = apply_task {
            task.await.expect("apply nested action");
        }
        cx.assert_editor_state(indoc! {"/* nested */ fn exaˇmple() { let x = 1; }"});

        // Wait for debounced code-action refresh after the edit before re-opening Cmd+.
        cx.executor().advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT);
        code_action_requests.next().await;
        cx.run_until_parked();

        // Re-open menu and execute FixAll ("Use explicit type" -> "Fix all in Project").
        cx.update_editor(|editor, window, cx| {
            editor.toggle_code_actions(
                &ToggleCodeActions {
                    deployed_from: None,
                    quick_launch: false,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let fix_all_task = cx.update_editor(|editor, window, cx| {
            editor.context_menu_next(&Default::default(), window, cx);
            editor.move_right(&MoveRight, window, cx);
            editor.context_menu_next(&Default::default(), window, cx);
            editor.confirm_code_action(&ConfirmCodeAction { item_ix: None }, window, cx)
        });
        if let Some(task) = fix_all_task {
            task.await.expect("apply fix all action");
        }
        cx.run_until_parked();
        let resolved_params = received_fix_all
            .lock()
            .unwrap()
            .clone()
            .expect("resolveFixAll request sent");
        assert_eq!(resolved_params["Scope"], "Project");
        cx.assert_editor_state("/* fixall */ /* nested */ fn exaˇmple() { let x = 1; }");
    }
}
