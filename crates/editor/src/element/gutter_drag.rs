use collections::{HashMap, HashSet};
use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Window,
};
use multi_buffer::Anchor;
use project::debugger::breakpoint_store::{
    Breakpoint, BreakpointSessionState, BreakpointWithPosition,
};
use ui::{Color, Icon, IconButton, IconName, IconSize, h_flex};

use super::{EditorElement, Gutter, PositionMap, SplitSide};
use crate::{
    ActiveDebugLine, DisplayPoint, DisplayRow, Editor, EditorSnapshot, SelectionEffects,
    actions::SetNextStatement, display_map::ToDisplayPoint,
};
use language::{Point, language_settings::LanguageSettings};
use sum_tree::Bias;

#[derive(Clone, Debug)]
pub(crate) enum GutterDragSource {
    Breakpoint {
        position: Anchor,
        breakpoint: Breakpoint,
    },
    ExecutionPoint,
}

#[derive(Clone, Debug)]
pub(crate) struct GutterDrag {
    source: GutterDragSource,
    from_row: DisplayRow,
    started: bool,
    cancelled: bool,
    target: Option<DisplayRow>,
    /// The press focused the editor, and gaining focus replays the pointer as a move with no
    /// button down (`Editor::handle_focus`): that one move, if it comes before the first move
    /// with the button down, is not a lost mouse-up.
    awaiting_focus_move: bool,
}

fn droppable_row(position_map: &PositionMap, position: gpui::Point<Pixels>) -> Option<DisplayRow> {
    if !position_map.gutter_hitbox.bounds.contains(&position) {
        return None;
    }
    let point = position_map.point_for_position(position);
    let row = point.exact_unclipped.row();
    if point.nearest_valid.row() != row {
        return None;
    }
    let info = position_map.snapshot.row_infos(row).next()?;
    (info.buffer_row.is_some()
        && info.expand_info.is_none()
        && !info.diff_status.is_some_and(|status| status.is_deleted()))
    .then_some(row)
}

impl Editor {
    pub(crate) fn begin_gutter_drag(
        &mut self,
        source: GutterDragSource,
        from_row: DisplayRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.gutter_drag_enabled(cx) {
            return;
        }
        let was_focused = self.focus_handle.is_focused(window);
        window.focus(&self.focus_handle, cx);
        self.gutter_drag = Some(GutterDrag {
            source,
            from_row,
            started: false,
            cancelled: false,
            target: None,
            awaiting_focus_move: !was_focused,
        });
    }

    /// Breakpoint drag and the execution arrow drag exist only in an editor of one buffer whose language
    /// has `debugger_gutter_drag` on.
    pub(super) fn gutter_drag_enabled(&self, cx: &gpui::App) -> bool {
        self.buffer.read(cx).as_singleton().is_some_and(|buffer| {
            LanguageSettings::for_buffer(buffer.read(cx), cx).debugger_gutter_drag
        })
    }

    pub(crate) fn gutter_drag_active(&self) -> bool {
        self.gutter_drag
            .as_ref()
            .is_some_and(|drag| drag.started || drag.cancelled)
    }

    /// The breakpoint button stops the mouse-up it turns into a click, so `end_gutter_drag` never
    /// sees that mouse-up: the click handler ends the press here instead. Always clears it; true when
    /// the press had become a drag (started or cancelled), so the click must not toggle.
    pub(crate) fn consume_click_after_gutter_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.gutter_drag.take() else {
            return false;
        };
        cx.notify();
        drag.started || drag.cancelled
    }

    pub(crate) fn update_gutter_drag(
        &mut self,
        event: &MouseMoveEvent,
        position_map: &PositionMap,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.gutter_drag.as_mut() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            if !std::mem::take(&mut drag.awaiting_focus_move) {
                self.gutter_drag = None;
                cx.notify();
            }
            return;
        }
        drag.awaiting_focus_move = false;
        if drag.cancelled {
            return;
        }
        let row = position_map
            .point_for_position(event.position)
            .nearest_valid
            .row();
        if row != drag.from_row {
            drag.started = true;
        }
        let (started, from_row, source) = (drag.started, drag.from_row, drag.source.clone());
        let target = if started {
            droppable_row(position_map, event.position)
                .filter(|row| *row != from_row)
                .filter(|row| {
                    !matches!(source, GutterDragSource::Breakpoint { .. })
                        || !self.row_has_breakpoint(*row, position_map, cx)
                })
        } else {
            None
        };
        if let Some(drag) = self.gutter_drag.as_mut()
            && target != drag.target
        {
            drag.target = target;
            cx.notify();
        }
    }

    fn row_has_breakpoint(
        &self,
        row: DisplayRow,
        position_map: &PositionMap,
        cx: &mut Context<Self>,
    ) -> bool {
        let snapshot = &position_map.snapshot;
        let anchor = snapshot.display_point_to_anchor(DisplayPoint::new(row, 0), Bias::Left);
        self.breakpoint_at_anchor(anchor, snapshot, cx).is_some()
    }

    /// True when the mouse-up ended a drag that had started or was cancelled; the caller then stops
    /// handling it. False for a plain click, which stays with the button under the pointer.
    pub(crate) fn end_gutter_drag(
        &mut self,
        event: &MouseUpEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(drag) = self.gutter_drag.take() else {
            return false;
        };
        cx.notify();
        let left_row = position_map
            .point_for_position(event.position)
            .nearest_valid
            .row()
            != drag.from_row;
        if drag.cancelled {
            return true;
        }
        if !drag.started && !left_row {
            return false;
        }
        let Some(row) =
            droppable_row(position_map, event.position).filter(|row| *row != drag.from_row)
        else {
            return true;
        };
        match drag.source {
            GutterDragSource::Breakpoint {
                position,
                breakpoint,
            } => self.move_dragged_breakpoint(position, breakpoint, row, window, cx),
            GutterDragSource::ExecutionPoint => self.set_next_statement_at_row(row, window, cx),
        }
        true
    }

    /// Escape. True only for a drag that has started and is not yet cancelled: the Escape is used up.
    /// A press that has not left its row is just cleared (returns false), so its release is a stock click.
    pub(crate) fn cancel_gutter_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.gutter_drag.as_mut() else {
            return false;
        };
        if !drag.started {
            self.gutter_drag = None;
            return false;
        }
        if drag.cancelled {
            return false;
        }
        drag.cancelled = true;
        drag.target = None;
        cx.notify();
        true
    }

    fn move_dragged_breakpoint(
        &mut self,
        position: Anchor,
        breakpoint: Breakpoint,
        row: DisplayRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(breakpoint_store) = self.breakpoint_store.clone() else {
            return;
        };
        let snapshot = self.snapshot(window, cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        let target_row = snapshot
            .display_snapshot
            .display_point_to_point(DisplayPoint::new(row, 0), Bias::Left)
            .row;
        let target = buffer_snapshot.anchor_after(Point::new(target_row, 0));
        let (Some((from, _)), Some((to, _))) = (
            buffer_snapshot.anchor_to_buffer_anchor(position),
            buffer_snapshot.anchor_to_buffer_anchor(target),
        ) else {
            return;
        };
        if from.buffer_id != to.buffer_id {
            return;
        }
        let Some(buffer) = self.buffer.read(cx).buffer(from.buffer_id) else {
            return;
        };
        breakpoint_store.update(cx, |breakpoint_store, cx| {
            breakpoint_store.move_breakpoint(
                buffer,
                BreakpointWithPosition {
                    position: from,
                    bp: breakpoint,
                },
                to,
                cx,
            );
        });
        cx.notify();
    }

    fn set_next_statement_at_row(
        &mut self,
        row: DisplayRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.snapshot(window, cx);
        let target = snapshot
            .display_snapshot
            .display_point_to_point(DisplayPoint::new(row, 0), Bias::Left);
        self.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_ranges([target..target])
        });
        window.dispatch_action(Box::new(SetNextStatement), cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn gutter_icon_position(&self, row: u32, cx: &gpui::App) -> Option<gpui::Point<Pixels>> {
        let position_map = self.last_position_map.clone()?;
        let strip = EditorElement::gutter_strip_width(position_map.line_height, cx);
        Some(gpui::point(
            position_map.gutter_hitbox.origin.x + strip + gpui::px(2. + 6.),
            position_map.gutter_hitbox.origin.y + position_map.line_height * (row as f32 + 0.5),
        ))
    }

    fn execution_arrow_row(&self, snapshot: &EditorSnapshot, cx: &gpui::App) -> Option<DisplayRow> {
        let (range, _) = self.highlighted_rows::<ActiveDebugLine>(cx).next()?;
        Some(range.start.to_display_point(snapshot).row())
    }

    fn can_set_next_statement(&self, cx: &gpui::App) -> bool {
        let Some(frame) = self
            .breakpoint_store
            .as_ref()
            .and_then(|store| store.read(cx).active_position())
        else {
            return false;
        };
        let Some(session) = self.project.as_ref().and_then(|project| {
            project
                .read(cx)
                .dap_store()
                .read(cx)
                .session_by_id(frame.session_id)
        }) else {
            return false;
        };
        let session = session.read(cx);
        !session.is_terminated()
            && session.any_stopped_thread()
            && session.top_cached_frame_id(frame.thread_id) == Some(frame.stack_frame_id)
            && session
                .capabilities()
                .supports_goto_targets_request
                .unwrap_or_default()
    }

    /// The row of the execution arrow when it can be dragged.
    pub(super) fn draggable_arrow_row(
        &self,
        snapshot: &EditorSnapshot,
        cx: &gpui::App,
    ) -> Option<DisplayRow> {
        if !self.gutter_drag_enabled(cx) || !self.can_set_next_statement(cx) {
            return None;
        }
        self.execution_arrow_row(snapshot, cx)
    }
}

/// The arrow is light only over a filled red dot (an enabled breakpoint the adapter did not reject).
fn arrow_color(breakpoint: Option<(&Breakpoint, Option<BreakpointSessionState>)>) -> Color {
    match breakpoint {
        Some((breakpoint, state))
            if !breakpoint.is_disabled() && !state.is_some_and(|state| !state.verified) =>
        {
            Color::Default
        }
        _ => Color::Debugger,
    }
}

pub(super) fn draggable_breakpoint(
    button: IconButton,
    position: Anchor,
    breakpoint: Breakpoint,
    row: DisplayRow,
    cx: &mut Context<Editor>,
) -> AnyElement {
    h_flex()
        .id(("breakpoint_drag", row.0 as usize))
        .debug_selector(|| "breakpoint_drag".to_string())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |editor, _, window, cx| {
                editor.begin_gutter_drag(
                    GutterDragSource::Breakpoint {
                        position,
                        breakpoint: breakpoint.clone(),
                    },
                    row,
                    window,
                    cx,
                );
            }),
        )
        .child(button)
        .into_any_element()
}

impl EditorElement {
    pub(super) fn layout_debug_gutter(
        &self,
        gutter: &Gutter<'_>,
        breakpoint_rows: &HashMap<DisplayRow, (Anchor, Breakpoint, Option<BreakpointSessionState>)>,
        run_button_rows: &HashSet<DisplayRow>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Vec<AnyElement> {
        if self.split_side == Some(SplitSide::Left) {
            return Vec::new();
        }
        self.editor.update(cx, |editor, cx| {
            let mut items = Vec::new();
            // A run button owns its gutter slot, as it does for a breakpoint; the row highlight still marks the stop.
            if let Some(row) = editor
                .execution_arrow_row(gutter.snapshot, cx)
                .filter(|row| !run_button_rows.contains(row))
            {
                let draggable = editor.draggable_arrow_row(gutter.snapshot, cx) == Some(row);
                let color = arrow_color(
                    breakpoint_rows
                        .get(&row)
                        .map(|(_, breakpoint, state)| (breakpoint, *state)),
                );
                items.extend(gutter.layout_item_skipping_folds(
                    row,
                    |cx, _| {
                        let arrow = Icon::new(IconName::ArrowRight)
                            .size(IconSize::XSmall)
                            .color(color);
                        if draggable {
                            h_flex()
                                .id(("execution_arrow", row.0 as usize))
                                .debug_selector(|| "execution_arrow".to_string())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |editor, _, window, cx| {
                                        window.prevent_default();
                                        editor.begin_gutter_drag(
                                            GutterDragSource::ExecutionPoint,
                                            row,
                                            window,
                                            cx,
                                        );
                                    }),
                                )
                                .child(arrow)
                                .into_any_element()
                        } else {
                            h_flex()
                                .debug_selector(|| "execution_arrow".to_string())
                                .child(arrow)
                                .into_any_element()
                        }
                    },
                    window,
                    cx,
                ));
            }
            let ghost = editor.gutter_drag.as_ref().and_then(|drag| {
                if drag.cancelled {
                    return None;
                }
                let icon = match &drag.source {
                    GutterDragSource::ExecutionPoint => IconName::ArrowRight,
                    GutterDragSource::Breakpoint { breakpoint, .. } => {
                        match (breakpoint.message.is_some(), breakpoint.is_disabled()) {
                            (false, false) => IconName::DebugBreakpoint,
                            (true, false) => IconName::DebugLogBreakpoint,
                            (false, true) => IconName::DebugDisabledBreakpoint,
                            (true, true) => IconName::DebugDisabledLogBreakpoint,
                        }
                    }
                };
                drag.target.map(|row| (row, icon))
            });
            if let Some((row, icon)) = ghost {
                items.extend(gutter.layout_item_skipping_folds(
                    row,
                    |_, _| {
                        h_flex()
                            .id("ghost")
                            .debug_selector(|| "gutter_drag_ghost".to_string())
                            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Hint))
                            .into_any_element()
                    },
                    window,
                    cx,
                ));
            }
            items
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EditorMode, RowHighlightOptions,
        actions::Cancel,
        editor_tests::{init_test, update_test_language_settings},
    };
    use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
    use multi_buffer::{MultiBuffer, PathKey};
    use project::{
        FakeFs, Project,
        debugger::breakpoint_store::{
            BreakpointEditAction, BreakpointState, BreakpointStoreEvent, SourceBreakpoint,
        },
    };
    use serde_json::json;
    use std::{cell::Cell, path::Path, rc::Rc, sync::Arc, time::Duration};
    use theme::ActiveTheme as _;
    use util::{path, rel_path::rel_path};
    use workspace::{MultiWorkspace, SplitDirection};

    // Real file, 17 lines (rows 0..=16), copied from
    // zed-dotnet-plan/design/fixtures/W6c/gutter.TrackingService.cs, which is
    // zed-dotnet-target/VendorCoreApi/Services/TrackingService.cs. Line 1 starts with a BOM:
    // no test asserts on the text of row 0.
    const TRACKING_SERVICE: &str = include_str!("../../fixtures/TrackingService.cs");

    // Synthetic: no real source has all four properties. Used to prove a move keeps every one.
    fn conditional() -> Breakpoint {
        Breakpoint {
            message: Some("log {x}".into()),
            hit_condition: Some("3".into()),
            condition: Some("x > 1".into()),
            state: BreakpointState::Disabled,
        }
    }

    fn language_named(name: &'static str) -> Arc<language::Language> {
        Arc::new(language::Language::new(
            language::LanguageConfig {
                name: name.into(),
                ..Default::default()
            },
            None,
        ))
    }

    struct Fixture {
        buffer: Entity<language::Buffer>,
        editor: Entity<Editor>,
        path: Arc<Path>,
    }

    async fn project_with_buffer(
        cx: &mut TestAppContext,
        language_name: &'static str,
    ) -> (Entity<Project>, Entity<language::Buffer>, Arc<Path>) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/a"),
            json!({ "TrackingService.cs": TRACKING_SERVICE }),
        )
        .await;
        let project = Project::test(fs, [path!("/a").as_ref()], cx).await;
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("TrackingService.cs")), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(language_named(language_name)), cx)
        });
        let path: Arc<Path> = Arc::from(Path::new(path!("/a/TrackingService.cs")));
        (project, buffer, path)
    }

    async fn editor_in_language<'a>(
        cx: &'a mut TestAppContext,
        language_name: &'static str,
    ) -> (Fixture, &'a mut VisualTestContext) {
        let (project, buffer, path) = project_with_buffer(cx, language_name).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            Editor::new(
                EditorMode::full(),
                MultiBuffer::build_from_buffer(buffer.clone(), cx),
                Some(project.clone()),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        (
            Fixture {
                buffer,
                editor,
                path,
            },
            cx,
        )
    }

    /// `SettingsStore::test` drops the `languages` of default.json, so the per-language defaults of
    /// the real file are installed here: C# gets `debugger_gutter_drag` from default.json itself.
    fn use_production_language_defaults(cx: &mut TestAppContext) {
        use settings::RootUserSettings as _;
        let production =
            settings::SettingsContent::parse_json_with_comments(&settings::default_settings())
                .expect("default.json parses");
        let languages = production.project.all_languages.languages;
        update_test_language_settings(cx, &move |settings| {
            settings.languages = languages.clone();
        });
    }

    fn buffer_language_allows_drag(
        buffer: &Entity<language::Buffer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        buffer.read_with(cx, |buffer, cx| {
            LanguageSettings::for_buffer(buffer, cx).debugger_gutter_drag
        })
    }

    async fn csharp_editor(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        editor_in_language(cx, "CSharp").await
    }

    fn icon_at(
        editor: &Entity<Editor>,
        row: u32,
        cx: &mut VisualTestContext,
    ) -> gpui::Point<Pixels> {
        editor.read_with(cx, |editor, cx| {
            editor
                .gutter_icon_position(row, cx)
                .expect("the editor has been laid out")
        })
    }

    fn set_breakpoint(
        editor: &Entity<Editor>,
        row: u32,
        breakpoint: Breakpoint,
        cx: &mut VisualTestContext,
    ) {
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let anchor = snapshot.buffer_snapshot().anchor_after(Point::new(row, 0));
            editor.edit_breakpoint_at_anchor(anchor, breakpoint, BreakpointEditAction::Toggle, cx);
        });
        cx.run_until_parked();
    }

    fn breakpoints(
        editor: &Entity<Editor>,
        path: &Arc<Path>,
        cx: &mut VisualTestContext,
    ) -> Vec<(u32, Breakpoint)> {
        let all = editor.update(cx, |editor, cx| {
            editor
                .breakpoint_store()
                .unwrap()
                .read(cx)
                .all_source_breakpoints(cx)
        });
        let mut found = all
            .get(path)
            .map(|list| {
                list.iter()
                    .map(|breakpoint: &SourceBreakpoint| {
                        (
                            breakpoint.row,
                            Breakpoint {
                                message: breakpoint.message.clone(),
                                hit_condition: breakpoint.hit_condition.clone(),
                                condition: breakpoint.condition.clone(),
                                state: breakpoint.state,
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        found.sort_by_key(|(row, _)| *row);
        found
    }

    fn rows(editor: &Entity<Editor>, path: &Arc<Path>, cx: &mut VisualTestContext) -> Vec<u32> {
        breakpoints(editor, path, cx)
            .into_iter()
            .map(|(row, _)| row)
            .collect()
    }

    fn press(editor: &Entity<Editor>, row: u32, cx: &mut VisualTestContext) {
        let at = icon_at(editor, row, cx);
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    }

    fn drag_over(editor: &Entity<Editor>, row: u32, cx: &mut VisualTestContext) {
        let at = icon_at(editor, row, cx);
        cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
    }

    fn release_on(editor: &Entity<Editor>, row: u32, cx: &mut VisualTestContext) {
        let at = icon_at(editor, row, cx);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
    }

    fn drag_state(
        editor: &Entity<Editor>,
        cx: &mut VisualTestContext,
    ) -> Option<(bool, bool, Option<DisplayRow>)> {
        editor.read_with(cx, |editor, _| {
            editor
                .gutter_drag
                .as_ref()
                .map(|drag| (drag.started, drag.cancelled, drag.target))
        })
    }

    fn cancel(editor: &Entity<Editor>, cx: &mut VisualTestContext) {
        editor.update_in(cx, |editor, window, cx| editor.cancel(&Cancel, window, cx));
    }

    fn two_cursors(editor: &Entity<Editor>, cx: &mut VisualTestContext) {
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([
                    Point::new(0, 0)..Point::new(0, 0),
                    Point::new(2, 0)..Point::new(2, 0),
                ])
            });
        });
    }

    fn cursor_count(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> usize {
        editor.update(cx, |editor, _| editor.selections.disjoint_anchors().len())
    }

    fn highlight_row(editor: &Entity<Editor>, row: u32, cx: &mut VisualTestContext) {
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            let anchor = snapshot.buffer_snapshot().anchor_after(Point::new(row, 0));
            editor.highlight_rows::<ActiveDebugLine>(
                anchor..anchor,
                |cx| cx.theme().colors().editor_debugger_active_line_background,
                RowHighlightOptions::default(),
                cx,
            );
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn a_click_on_a_breakpoint_still_toggles_it(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        release_on(editor, 1, cx);

        assert_eq!(rows(editor, path, cx), Vec::<u32>::new());
        assert_eq!(drag_state(editor, cx), None);
    }

    #[gpui::test]
    async fn wiggling_inside_the_row_is_still_a_click(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        let icon = icon_at(editor, 1, cx);
        let wiggled = gpui::point(icon.x, icon.y + gpui::px(3.));
        cx.simulate_mouse_move(wiggled, MouseButton::Left, Modifiers::none());
        assert_eq!(drag_state(editor, cx), Some((false, false, None)));
        cx.simulate_mouse_up(wiggled, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();

        assert_eq!(rows(editor, path, cx), Vec::<u32>::new());
    }

    #[gpui::test]
    async fn dragging_a_breakpoint_to_another_row_moves_it_and_keeps_its_properties(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);

        press(editor, 1, cx);
        drag_over(editor, 4, cx);
        let ghost = cx
            .debug_bounds("gutter_drag_ghost")
            .expect("a ghost is drawn");
        assert_eq!(ghost.size, gpui::size(gpui::px(12.), gpui::px(12.)));
        assert!(ghost.contains(&icon_at(editor, 4, cx)));
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(4, conditional())]);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    }

    #[gpui::test]
    async fn dropping_on_a_row_with_a_breakpoint_changes_nothing_and_shows_no_ghost(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        set_breakpoint(editor, 3, conditional(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        drag_over(editor, 4, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
        drag_over(editor, 3, cx);
        release_on(editor, 3, cx);

        assert_eq!(
            breakpoints(editor, path, cx),
            vec![(1, Breakpoint::new_standard()), (3, conditional())]
        );
    }

    #[gpui::test]
    async fn dropping_outside_the_gutter_changes_nothing(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        let (in_text, above) = editor.update(cx, |editor, _| {
            let map = editor.last_position_map.clone().unwrap();
            (
                gpui::point(
                    map.text_hitbox.origin.x + gpui::px(40.),
                    map.gutter_hitbox.origin.y + map.line_height * 4.5,
                ),
                gpui::point(map.gutter_hitbox.origin.x + gpui::px(10.), gpui::px(-20.)),
            )
        });

        for outside in [in_text, above] {
            press(editor, 1, cx);
            cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            assert_eq!(rows(editor, path, cx), vec![1]);
            assert_eq!(drag_state(editor, cx), None);
        }
    }

    #[gpui::test]
    async fn dragging_back_to_the_start_row_cancels_without_toggling_and_without_a_ghost(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        drag_over(editor, 1, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        release_on(editor, 1, cx);

        assert_eq!(rows(editor, path, cx), vec![1]);
        assert_eq!(drag_state(editor, cx), None);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    }

    #[gpui::test]
    async fn a_click_after_a_cancelled_drag_works(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        drag_over(editor, 1, cx);
        release_on(editor, 1, cx);
        assert_eq!(drag_state(editor, cx), None);

        press(editor, 1, cx);
        release_on(editor, 1, cx);
        assert_eq!(rows(editor, path, cx), Vec::<u32>::new());

        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        release_on(editor, 3, cx);
        assert_eq!(rows(editor, path, cx), vec![3]);
    }

    #[gpui::test]
    async fn escape_cancels_the_drag(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
        cancel(editor, cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        release_on(editor, 4, cx);

        assert_eq!(rows(editor, path, cx), vec![1]);
        assert_eq!(drag_state(editor, cx), None);
    }

    #[gpui::test]
    async fn escape_then_releasing_on_the_start_icon_does_not_toggle(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        cancel(editor, cx);
        drag_over(editor, 1, cx);
        release_on(editor, 1, cx);

        assert_eq!(rows(editor, path, cx), vec![1]);
        assert_eq!(drag_state(editor, cx), None);
    }

    #[gpui::test]
    async fn a_lost_mouse_up_cancels_the_drag(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        assert!(drag_state(editor, cx).is_some());
        let later = icon_at(editor, 4, cx);
        cx.simulate_mouse_move(later, None, Modifiers::none());
        cx.run_until_parked();

        assert_eq!(drag_state(editor, cx), None);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        assert_eq!(rows(editor, path, cx), vec![1]);
    }

    #[gpui::test]
    async fn a_new_press_replaces_one_whose_release_was_lost(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        set_breakpoint(editor, 3, conditional(), cx);

        press(editor, 1, cx);
        let on_row_three = icon_at(editor, 3, cx);
        cx.simulate_mouse_down(on_row_three, MouseButton::Left, Modifiers::none());
        drag_over(editor, 5, cx);
        release_on(editor, 5, cx);

        assert_eq!(
            breakpoints(editor, path, cx),
            vec![(1, Breakpoint::new_standard()), (5, conditional())]
        );
    }

    #[gpui::test]
    async fn escape_during_a_press_that_has_not_left_its_row_is_stock(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        two_cursors(editor, cx);

        press(editor, 1, cx);
        assert_eq!(drag_state(editor, cx), Some((false, false, None)));
        cancel(editor, cx);

        assert_eq!(cursor_count(editor, cx), 1);
        assert_eq!(drag_state(editor, cx), None);
        release_on(editor, 1, cx);
        assert_eq!(rows(editor, path, cx), Vec::<u32>::new());
    }

    #[gpui::test]
    async fn a_drag_works_in_an_editor_that_does_not_have_focus(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert!(editor.update_in(cx, |editor, window, _| {
            !editor.focus_handle.is_focused(window)
        }));

        press(editor, 1, cx);
        assert_eq!(drag_state(editor, cx), Some((false, false, None)));
        drag_over(editor, 4, cx);
        assert_eq!(
            drag_state(editor, cx),
            Some((true, false, Some(DisplayRow(4))))
        );
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(4, conditional())]);
    }

    #[gpui::test]
    async fn no_drag_starts_in_a_multibuffer(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        let (project, buffer, _path) = project_with_buffer(cx, "CSharp").await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let multi_buffer = cx.new(|cx| {
                let mut multi_buffer = MultiBuffer::new(language::Capability::ReadWrite);
                let snapshot = buffer.read(cx).snapshot();
                multi_buffer.set_excerpt_ranges_for_path(
                    PathKey::sorted(0),
                    buffer.clone(),
                    &snapshot,
                    vec![
                        multi_buffer::ExcerptRange::new(Point::row_range(0..4)),
                        multi_buffer::ExcerptRange::new(Point::row_range(8..12)),
                    ],
                    cx,
                );
                multi_buffer
            });
            Editor::new(
                EditorMode::full(),
                multi_buffer,
                Some(project.clone()),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert!(buffer_language_allows_drag(&buffer, cx));
        assert!(editor.read_with(cx, |editor, cx| !editor.gutter_drag_enabled(cx)));
        highlight_row(&editor, 2, cx);
        set_breakpoint(&editor, 3, Breakpoint::new_standard(), cx);

        editor.update_in(cx, |editor, window, cx| {
            editor.begin_gutter_drag(GutterDragSource::ExecutionPoint, DisplayRow(2), window, cx)
        });

        assert_eq!(drag_state(&editor, cx), None);
        assert!(
            cx.debug_bounds("execution_arrow").is_some(),
            "the arrow is drawn, it just cannot be dragged"
        );
        assert!(
            cx.debug_bounds("ICON-DebugBreakpoint").is_some(),
            "the breakpoint is drawn"
        );
        assert!(cx.debug_bounds("breakpoint_drag").is_none());
    }

    #[gpui::test]
    async fn a_drag_in_a_split_pane_editor_only_moves_the_store_breakpoint(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        let (project, buffer, path) = project_with_buffer(cx, "CSharp").await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .unwrap();
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("TrackingService.cs")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        let first = item.downcast::<Editor>().unwrap();
        drop(buffer);
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.split_and_clone(pane, SplitDirection::Right, window, cx)
            })
            .await;
        cx.run_until_parked();
        let second = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .items_of_type::<Editor>(cx)
                    .find(|editor| editor.entity_id() != first.entity_id())
            })
            .expect("the split holds a second editor");
        set_breakpoint(&first, 1, conditional(), cx);

        press(&second, 1, cx);
        drag_over(&second, 4, cx);
        assert_eq!(drag_state(&first, cx), None);
        release_on(&second, 4, cx);
        assert_eq!(breakpoints(&second, &path, cx), vec![(4, conditional())]);

        // `first` is in the pane that does not have focus: the press focuses it.
        press(&first, 4, cx);
        drag_over(&first, 6, cx);
        assert_eq!(drag_state(&second, cx), None);
        release_on(&first, 6, cx);

        assert_eq!(breakpoints(&first, &path, cx), vec![(6, conditional())]);
        assert_eq!(drag_state(&first, cx), None);
        assert_eq!(drag_state(&second, cx), None);
    }

    #[gpui::test]
    async fn the_hover_phantom_is_hidden_while_dragging(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, .. } = &fixture;
        // The synthetic breakpoint draws `DebugDisabledLogBreakpoint`, so an
        // `ICON-DebugBreakpoint` on screen can only be the hover button.
        set_breakpoint(editor, 1, conditional(), cx);

        press(editor, 1, cx);
        drag_over(editor, 4, cx);
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();

        let phantom = editor.read_with(cx, |editor, _| {
            editor
                .gutter_hover_button
                .0
                .map(|button| (button.display_row, button.is_active))
        });
        assert_eq!(phantom, Some((DisplayRow(4), true)));
        assert!(cx.debug_bounds("ICON-DebugBreakpoint").is_none());
    }

    #[gpui::test]
    async fn moving_a_breakpoint_to_its_own_row_or_a_missing_breakpoint_returns_false(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture {
            editor,
            buffer,
            path,
            ..
        } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        set_breakpoint(editor, 3, conditional(), cx);
        let store = editor.read_with(cx, |editor, _| editor.breakpoint_store().unwrap());
        let events = Rc::new(Cell::new(0));
        let _subscription = cx.update({
            let events = events.clone();
            |_, cx| {
                cx.subscribe(&store, move |_, event, _| {
                    if matches!(event, BreakpointStoreEvent::BreakpointsUpdated(..)) {
                        events.set(events.get() + 1);
                    }
                })
            }
        });
        let anchors: Vec<_> = (0..6)
            .map(|row| buffer.read_with(cx, |buffer, _| buffer.anchor_after(Point::new(row, 0))))
            .collect();
        let standard = |row: usize| BreakpointWithPosition {
            position: anchors[row],
            bp: Breakpoint::new_standard(),
        };
        let attempts = [
            // Its own row.
            (standard(1), anchors[1]),
            // Another breakpoint's row.
            (standard(1), anchors[3]),
            // A breakpoint the store does not hold: right position, other properties.
            (
                BreakpointWithPosition {
                    position: anchors[1],
                    bp: conditional(),
                },
                anchors[5],
            ),
            // A breakpoint the store does not hold: another position.
            (standard(2), anchors[5]),
        ];
        for (breakpoint, to) in attempts {
            let moved = store.update(cx, |store, cx| {
                store.move_breakpoint(buffer.clone(), breakpoint, to, cx)
            });
            assert!(!moved);
        }
        // An anchor of another buffer cannot be resolved here.
        let other = cx.update(|_, cx| cx.new(|cx| language::Buffer::local("x\ny\n", cx)));
        let foreign = other.read_with(cx, |buffer, _| buffer.anchor_after(Point::new(1, 0)));
        let moved = store.update(cx, |store, cx| {
            store.move_breakpoint(buffer.clone(), standard(1), foreign, cx)
        });
        assert!(!moved);

        assert_eq!(events.get(), 0);
        assert_eq!(
            breakpoints(editor, path, cx),
            vec![(1, Breakpoint::new_standard()), (3, conditional())]
        );

        let moved = store.update(cx, |store, cx| {
            store.move_breakpoint(buffer.clone(), standard(1), anchors[5], cx)
        });
        assert!(moved);
        assert_eq!(
            breakpoints(editor, path, cx),
            vec![(3, conditional()), (5, Breakpoint::new_standard())]
        );
    }

    #[gpui::test]
    async fn the_arrow_follows_the_active_debug_line_highlight(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, .. } = &fixture;
        assert!(cx.debug_bounds("execution_arrow").is_none());

        highlight_row(editor, 5, cx);

        let arrow = cx
            .debug_bounds("execution_arrow")
            .expect("the arrow is drawn");
        assert_eq!(arrow.size, gpui::size(gpui::px(12.), gpui::px(12.)));
        assert!(arrow.contains(&icon_at(editor, 5, cx)));

        editor.update_in(cx, |editor, _, cx| {
            editor.clear_row_highlights::<ActiveDebugLine>();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("execution_arrow").is_none());
    }

    // Synthetic: a runnable with no templates on one row of the C# fixture, enough for the gutter to draw a run button.
    fn add_runnable(
        editor: &Entity<Editor>,
        buffer: &Entity<language::Buffer>,
        row: u32,
        cx: &mut VisualTestContext,
    ) {
        editor.update_in(cx, |editor, _, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let offset = snapshot.point_to_offset(Point::new(row, 0));
            editor.runnables.insert(
                buffer.read(cx).remote_id(),
                row,
                buffer.read(cx).version(),
                crate::runnables::RunnableTasks {
                    templates: Vec::new(),
                    offset: snapshot.anchor_before(offset),
                    column: 0,
                    extra_variables: HashMap::default(),
                    context_range: multi_buffer::BufferOffset(offset.0)
                        ..multi_buffer::BufferOffset(offset.0),
                },
            );
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn the_arrow_leaves_a_row_that_has_a_run_button_to_the_button(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, buffer, .. } = &fixture;
        add_runnable(editor, buffer, 5, cx);
        assert!(
            cx.debug_bounds("ICON-PlayOutlined").is_some(),
            "the run button is drawn on row 5"
        );

        highlight_row(editor, 5, cx);
        assert!(cx.debug_bounds("execution_arrow").is_none());
        assert!(cx.debug_bounds("ICON-PlayOutlined").is_some());

        editor.update_in(cx, |editor, _, _| {
            editor.clear_row_highlights::<ActiveDebugLine>()
        });
        highlight_row(editor, 6, cx);
        assert!(cx.debug_bounds("execution_arrow").is_some());
    }

    // TEST stage R2: with `gutter.runnables` off no run button is drawn, so the arrow keeps its row
    // even where a runnable exists (the rule must follow the setting, not the runnable).
    #[gpui::test]
    async fn the_arrow_stays_on_a_runnable_row_when_run_buttons_are_off(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, buffer, .. } = &fixture;
        add_runnable(editor, buffer, 5, cx);
        crate::editor_tests::update_test_editor_settings(cx, &|settings| {
            settings.gutter.get_or_insert_default().runnables = Some(false);
        });
        cx.run_until_parked();

        highlight_row(editor, 5, cx);

        assert!(cx.debug_bounds("ICON-PlayOutlined").is_none());
        assert!(cx.debug_bounds("execution_arrow").is_some());
    }

    // TEST stage R2: with the production languages installed, a language that default.json does not
    // list (Rust here) still resolves drag off from the top-level default.
    #[gpui::test]
    async fn an_unlisted_language_does_not_drag_with_the_production_defaults(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        let (fixture, cx) = editor_in_language(cx, "Rust").await;
        let Fixture {
            editor,
            buffer,
            path,
        } = &fixture;
        assert!(!buffer_language_allows_drag(buffer, cx));
        set_breakpoint(editor, 1, conditional(), cx);
        assert!(cx.debug_bounds("breakpoint_drag").is_none());

        press(editor, 1, cx);
        drag_over(editor, 4, cx);
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(1, conditional())]);
    }

    #[gpui::test]
    async fn breakpoint_icon_keeps_its_slot(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, .. } = &fixture;
        set_breakpoint(editor, 2, Breakpoint::new_standard(), cx);

        let wrapper = cx
            .debug_bounds("breakpoint_drag")
            .expect("the wrapper is drawn");
        let button = cx
            .debug_bounds("ICON-DebugBreakpoint")
            .expect("the button is drawn");
        assert_eq!(wrapper, button);
        let (gutter_x, strip) = editor.update(cx, |editor, cx| {
            let map = editor.last_position_map.clone().unwrap();
            (
                map.gutter_hitbox.origin.x,
                EditorElement::gutter_strip_width(map.line_height, cx),
            )
        });
        assert_eq!(wrapper.origin.x, gutter_x + strip + gpui::px(2.));
    }

    fn drag_setting(
        language: &str,
        value: bool,
    ) -> impl Fn(&mut settings::AllLanguageSettingsContent) {
        let language = language.to_string();
        move |settings| {
            settings
                .languages
                .0
                .entry(language.clone())
                .or_default()
                .debugger_gutter_drag = Some(value);
        }
    }

    #[gpui::test]
    async fn the_arrow_is_drawn_in_a_buffer_of_any_language(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        // A language named "Rust" with no grammar: only the name is read.
        let (fixture, cx) = editor_in_language(cx, "Rust").await;
        let Fixture { editor, .. } = &fixture;
        highlight_row(editor, 5, cx);
        let arrow = cx
            .debug_bounds("execution_arrow")
            .expect("the arrow is drawn");
        assert!(arrow.contains(&icon_at(editor, 5, cx)));
    }

    #[gpui::test]
    async fn dragging_is_off_by_default_outside_csharp(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let (fixture, cx) = editor_in_language(cx, "Rust").await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);
        assert!(cx.debug_bounds("breakpoint_drag").is_none());

        press(editor, 1, cx);
        assert_eq!(drag_state(editor, cx), None);
        drag_over(editor, 4, cx);
        assert_eq!(drag_state(editor, cx), None);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(1, conditional())]);
    }

    #[gpui::test]
    async fn the_language_setting_turns_dragging_on_outside_csharp(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        update_test_language_settings(cx, &drag_setting("Rust", true));
        let (fixture, cx) = editor_in_language(cx, "Rust").await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);
        assert!(cx.debug_bounds("breakpoint_drag").is_some());

        press(editor, 1, cx);
        drag_over(editor, 4, cx);
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(4, conditional())]);
    }

    #[gpui::test]
    async fn csharp_setting_off_overrides_the_default_json_default(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        let (fixture, cx) = editor_in_language(cx, "CSharp").await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);
        assert!(
            cx.debug_bounds("breakpoint_drag").is_some(),
            "C# starts with drag on from default.json"
        );

        update_test_language_settings(cx, &drag_setting("CSharp", false));
        cx.run_until_parked();
        assert!(cx.debug_bounds("breakpoint_drag").is_none());
        press(editor, 1, cx);
        drag_over(editor, 4, cx);
        release_on(editor, 4, cx);

        assert_eq!(breakpoints(editor, path, cx), vec![(1, conditional())]);
    }

    // TEST stage R2: the real assets/settings/default.json (not a copy): off at the top level, on for C#
    // and for no other language.
    #[test]
    fn default_json_turns_drag_on_for_csharp_only() {
        use settings::RootUserSettings as _;
        let production =
            settings::SettingsContent::parse_json_with_comments(&settings::default_settings())
                .expect("default.json parses");
        let all = production.project.all_languages;

        assert_eq!(all.defaults.debugger_gutter_drag, Some(false));
        let on: Vec<_> = all
            .languages
            .0
            .iter()
            .filter(|(_, language)| language.debugger_gutter_drag == Some(true))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(on, ["CSharp"]);
    }

    #[gpui::test]
    async fn a_multibuffer_never_drags_even_where_the_language_setting_is_on(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        use_production_language_defaults(cx);
        let (project, buffer, _path) = project_with_buffer(cx, "CSharp").await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = VisualTestContext::from_window(*window, cx).into_mut();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let multi_buffer = cx.new(|cx| {
                let mut multi_buffer = MultiBuffer::new(language::Capability::ReadWrite);
                let snapshot = buffer.read(cx).snapshot();
                multi_buffer.set_excerpt_ranges_for_path(
                    PathKey::sorted(0),
                    buffer.clone(),
                    &snapshot,
                    vec![
                        multi_buffer::ExcerptRange::new(Point::row_range(0..4)),
                        multi_buffer::ExcerptRange::new(Point::row_range(8..12)),
                    ],
                    cx,
                );
                multi_buffer
            });
            Editor::new(
                EditorMode::full(),
                multi_buffer,
                Some(project.clone()),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        assert!(buffer_language_allows_drag(&buffer, cx));
        assert!(editor.read_with(cx, |editor, cx| !editor.gutter_drag_enabled(cx)));
    }

    #[gpui::test]
    async fn a_click_on_a_breakpoint_does_not_swallow_escape(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        two_cursors(editor, cx);
        assert_eq!(cursor_count(editor, cx), 2);

        press(editor, 1, cx);
        release_on(editor, 1, cx);
        assert_eq!(rows(editor, path, cx), Vec::<u32>::new());
        assert_eq!(drag_state(editor, cx), None);
        cancel(editor, cx);

        assert_eq!(cursor_count(editor, cx), 1);
    }

    #[gpui::test]
    async fn escape_during_a_started_drag_is_used_up_once(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        two_cursors(editor, cx);

        press(editor, 1, cx);
        drag_over(editor, 3, cx);
        cancel(editor, cx);
        assert_eq!(cursor_count(editor, cx), 2);
        cancel(editor, cx);
        assert_eq!(cursor_count(editor, cx), 1);
        release_on(editor, 3, cx);

        assert_eq!(rows(editor, path, cx), vec![1]);
    }

    // W6c TEST stage: added by the tester.
    #[gpui::test]
    async fn a_soft_wrapped_continuation_row_is_not_a_drop_target(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        editor.update(cx, |editor, cx| {
            editor.set_soft_wrap_mode(language::language_settings::SoftWrap::Bounded, cx)
        });
        cx.run_until_parked();
        // Buffer row 12 is the 146 character line of the fixture: with a bounded wrap it takes several display rows.
        let (first_row, continuation_row, next_buffer_row) =
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                let infos: Vec<_> = snapshot.row_infos(DisplayRow(0)).take(20).collect();
                let first = infos
                    .iter()
                    .position(|info| info.buffer_row == Some(12))
                    .expect("buffer row 12 is displayed");
                assert!(
                    infos[first + 1].buffer_row.is_none(),
                    "the long line wrapped: {:?}",
                    infos.iter().map(|info| info.buffer_row).collect::<Vec<_>>()
                );
                (first as u32, first as u32 + 1, infos[first + 2].buffer_row)
            });
        assert_ne!(next_buffer_row, Some(12));
        set_breakpoint(editor, 1, conditional(), cx);

        press(editor, 1, cx);
        drag_over(editor, continuation_row, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        release_on(editor, continuation_row, cx);
        assert_eq!(breakpoints(editor, path, cx), vec![(1, conditional())]);

        press(editor, 1, cx);
        drag_over(editor, first_row, cx);
        assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
        release_on(editor, first_row, cx);
        assert_eq!(breakpoints(editor, path, cx), vec![(12, conditional())]);
    }

    #[gpui::test]
    async fn a_command_click_on_a_breakpoint_disables_it_as_stock(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, Breakpoint::new_standard(), cx);
        let at = icon_at(editor, 1, cx);
        let command = Modifiers::command();

        cx.simulate_mouse_move(at, None, command);
        cx.simulate_mouse_down(at, MouseButton::Left, command);
        cx.simulate_mouse_up(at, MouseButton::Left, command);
        cx.run_until_parked();

        let found = breakpoints(editor, path, cx);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 1);
        assert!(found[0].1.is_disabled());
        assert_eq!(drag_state(editor, cx), None);
    }

    #[gpui::test]
    async fn a_row_below_the_last_line_is_not_a_drop_target(cx: &mut TestAppContext) {
        let (fixture, cx) = csharp_editor(cx).await;
        let Fixture { editor, path, .. } = &fixture;
        set_breakpoint(editor, 1, conditional(), cx);
        let below = editor.update(cx, |editor, _| {
            let map = editor.last_position_map.clone().unwrap();
            let y = map.gutter_hitbox.origin.y + map.line_height * 25.5;
            assert!(
                map.gutter_hitbox
                    .bounds
                    .contains(&gpui::point(map.gutter_hitbox.origin.x + gpui::px(10.), y)),
                "the editor is tall enough for the test"
            );
            gpui::point(map.gutter_hitbox.origin.x + gpui::px(10.), y)
        });

        press(editor, 1, cx);
        cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();

        assert_eq!(breakpoints(editor, path, cx), vec![(1, conditional())]);
    }

    #[test]
    fn the_arrow_is_light_only_over_a_filled_breakpoint_dot() {
        let verified = Some(BreakpointSessionState {
            id: 1,
            verified: true,
        });
        let rejected = Some(BreakpointSessionState {
            id: 2,
            verified: false,
        });
        let standard = Breakpoint::new_standard();

        assert_eq!(arrow_color(None), Color::Debugger);
        assert_eq!(arrow_color(Some((&standard, None))), Color::Default);
        assert_eq!(arrow_color(Some((&standard, verified))), Color::Default);
        assert_eq!(arrow_color(Some((&standard, rejected))), Color::Debugger);
        assert_eq!(
            arrow_color(Some((&conditional(), verified))),
            Color::Debugger
        );
    }
}
