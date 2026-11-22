use crate::{
    Copy, CopyAndTrim, CopyPermalinkToLine, Cut, DisplayPoint, DisplaySnapshot, Editor,
    EvaluateSelectedText, FindAllReferences, GoToDeclaration, GoToDefinition, GoToImplementation,
    GoToTypeDefinition, Paste, Rename, RevealInFileManager, RunToCursor, SelectMode,
    SelectionEffects, SelectionExt, ToDisplayPoint, ToggleCodeActions,
    actions::{Format, FormatSelections},
    selections_collection::SelectionsCollection,
};
// dotnet-fork:
use crate::actions::{RevealInTestsPanel, SetNextStatement};
use gpui::prelude::FluentBuilder;
use gpui::{Context, DismissEvent, Entity, Focusable as _, Pixels, Point, Subscription, Window};
use project::DisableAiSettings;
use std::ops::Range;
use text::PointUtf16;
use workspace::OpenInTerminal;
use zed_actions::agent::AddSelectionToThread;
use zed_actions::preview::{
    markdown::OpenPreview as OpenMarkdownPreview, svg::OpenPreview as OpenSvgPreview,
};

// dotnet-fork: the name the C# language is registered under; the Tests panel compares against the same constant.
pub const CSHARP_LANGUAGE_NAME: &str = "CSharp";

// dotnet-fork: context passed to registered editor right-click menu contributors.
pub struct ContextMenuRequest<'a> {
    pub workspace: Option<&'a Entity<workspace::Workspace>>,
    pub project: &'a Entity<project::Project>,
    pub buffer: &'a Entity<language::Buffer>,
    pub position: text::Anchor,
    pub code_lens_commands: &'a [(gpui::SharedString, u32)],
}

// dotnet-fork: an item added to the editor right-click menu by a contributor.
pub struct CustomContextMenuEntry {
    pub label: gpui::SharedString,
    pub action: Option<Box<dyn gpui::Action>>,
    pub handler: std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

// dotnet-fork:
type ContextMenuContributor =
    Box<dyn Fn(&ContextMenuRequest<'_>, &gpui::App) -> Vec<CustomContextMenuEntry>>;

// dotnet-fork:
#[derive(Default)]
struct ContextMenuContributors(Vec<ContextMenuContributor>);

// dotnet-fork:
impl gpui::Global for ContextMenuContributors {}

// dotnet-fork: allows downstream crates to add context-aware entries to the editor context menu.
pub fn register_context_menu_contributor(
    contributor: impl Fn(&ContextMenuRequest<'_>, &gpui::App) -> Vec<CustomContextMenuEntry> + 'static,
    cx: &mut gpui::App,
) {
    cx.default_global::<ContextMenuContributors>()
        .0
        .push(Box::new(contributor));
}

#[derive(Debug)]
pub enum MenuPosition {
    /// When the editor is scrolled, the context menu stays on the exact
    /// same position on the screen, never disappearing.
    PinnedToScreen(Point<Pixels>),
    /// When the editor is scrolled, the context menu follows the position it is associated with.
    /// Disappears when the position is no longer visible.
    PinnedToEditor {
        source: multi_buffer::Anchor,
        offset: Point<Pixels>,
    },
}

pub struct MouseContextMenu {
    pub(crate) position: MenuPosition,
    pub(crate) context_menu: Entity<ui::ContextMenu>,
    _dismiss_subscription: Subscription,
    _cursor_move_subscription: Subscription,
}

impl std::fmt::Debug for MouseContextMenu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MouseContextMenu")
            .field("position", &self.position)
            .field("context_menu", &self.context_menu)
            .finish()
    }
}

impl MouseContextMenu {
    pub(crate) fn pinned_to_editor(
        editor: &mut Editor,
        source: multi_buffer::Anchor,
        position: Point<Pixels>,
        context_menu: Entity<ui::ContextMenu>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Option<Self> {
        let editor_snapshot = editor.snapshot(window, cx);
        let content_origin = editor.last_bounds?.origin
            + Point {
                x: editor.gutter_dimensions.width,
                y: Pixels::ZERO,
            };
        let source_position = editor.to_pixel_point(source, &editor_snapshot, window, cx)?;
        let menu_position = MenuPosition::PinnedToEditor {
            source,
            offset: position - (source_position + content_origin),
        };
        Some(MouseContextMenu::new(
            editor,
            menu_position,
            context_menu,
            window,
            cx,
        ))
    }

    pub(crate) fn new(
        editor: &Editor,
        position: MenuPosition,
        context_menu: Entity<ui::ContextMenu>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Self {
        let context_menu_focus = context_menu.focus_handle(cx);

        // Since `ContextMenu` is rendered in a deferred fashion its focus
        // handle is not linked to the Editor's until after the deferred draw
        // callback runs.
        // We need to wait for that to happen before focusing it, so that
        // calling `contains_focused` on the editor's focus handle returns
        // `true` when the `ContextMenu` is focused.
        let focus_handle = context_menu_focus.clone();
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |_, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });

        let _dismiss_subscription = cx.subscribe_in(&context_menu, window, {
            let context_menu_focus = context_menu_focus.clone();
            move |editor, _, _event: &DismissEvent, window, cx| {
                editor.mouse_context_menu.take();
                if context_menu_focus.contains_focused(window, cx) {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }
        });

        let selection_init = *editor.selections.newest_anchor();

        let _cursor_move_subscription = cx.subscribe_in(
            &cx.entity(),
            window,
            move |editor, _, event: &crate::EditorEvent, window, cx| {
                let crate::EditorEvent::SelectionsChanged { local: true } = event else {
                    return;
                };
                let display_snapshot = &editor
                    .display_map
                    .update(cx, |display_map, cx| display_map.snapshot(cx));
                let selection_init_range = selection_init.display_range(display_snapshot);
                let selection_now_range = editor
                    .selections
                    .newest_anchor()
                    .display_range(display_snapshot);
                if selection_now_range == selection_init_range {
                    return;
                }
                editor.mouse_context_menu.take();
                if context_menu_focus.contains_focused(window, cx) {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            },
        );

        Self {
            position,
            context_menu,
            _dismiss_subscription,
            _cursor_move_subscription,
        }
    }
}

fn display_ranges<'a>(
    display_map: &'a DisplaySnapshot,
    selections: &'a SelectionsCollection,
) -> impl Iterator<Item = Range<DisplayPoint>> + 'a {
    let pending = selections.pending_anchor();
    selections
        .disjoint_anchors()
        .iter()
        .chain(pending)
        .map(move |s| s.start.to_display_point(display_map)..s.end.to_display_point(display_map))
}

pub fn deploy_context_menu(
    editor: &mut Editor,
    position: Option<Point<Pixels>>,
    point: DisplayPoint,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    if !editor.is_focused(window) {
        window.focus(&editor.focus_handle(cx), cx);
    }

    let display_map = editor.display_snapshot(cx);
    let source_anchor = display_map.display_point_to_anchor(point, text::Bias::Right);
    let context_menu = if let Some(custom) = editor.custom_context_menu.take() {
        let menu = custom(editor, point, window, cx);
        editor.custom_context_menu = Some(custom);
        let Some(menu) = menu else {
            return;
        };
        menu
    } else {
        // Don't show context menu for inline editors (only applies to default menu)
        if !editor.mode().is_full() {
            return;
        }

        // Don't show the context menu if there isn't a project associated with this editor
        let Some(project) = editor.project.clone() else {
            return;
        };

        let snapshot = editor.snapshot(window, cx);
        let display_map = editor.display_snapshot(cx);
        let buffer = snapshot.buffer_snapshot();
        let anchor = buffer.anchor_before(point.to_point(&display_map));
        if !display_ranges(&display_map, &editor.selections).any(|r| r.contains(&point)) {
            // Move the cursor to the clicked location so that dispatched actions make sense
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.clear_disjoint();
                s.set_pending_anchor_range(anchor..anchor, SelectMode::Character);
            });
        }

        let focus = window.focused(cx);
        let has_reveal_target = editor.target_file(cx).is_some();
        let has_selections = editor
            .selections
            .all::<PointUtf16>(&display_map)
            .into_iter()
            .any(|s| !s.is_empty());
        let has_git_repo =
            buffer
                .anchor_to_buffer_anchor(anchor)
                .is_some_and(|(buffer_anchor, _)| {
                    project
                        .read(cx)
                        .git_store()
                        .read(cx)
                        .repository_and_path_for_buffer_id(buffer_anchor.buffer_id, cx)
                        .is_some()
                });

        let evaluate_selection = window.is_action_available(&EvaluateSelectedText, cx);
        let run_to_cursor = window.is_action_available(&RunToCursor, cx);
        // dotnet-fork:
        let set_next_statement = window.is_action_available(&SetNextStatement, cx);
        // dotnet-fork: only for C# buffers; the handler is registered workspace-wide.
        let reveal_in_tests = window.is_action_available(&RevealInTestsPanel, cx)
            && editor
                .buffer()
                .read(cx)
                .as_singleton()
                .and_then(|buffer| buffer.read(cx).language())
                .is_some_and(|language| language.name().as_ref() == CSHARP_LANGUAGE_NAME);
        let format_selections = window.is_action_available(&FormatSelections, cx);
        let disable_ai = DisableAiSettings::is_ai_disabled_for_buffer(
            editor.buffer.read(cx).as_singleton().as_ref(),
            cx,
        );

        let is_markdown = editor
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).language())
            .is_some_and(|language| language.name().as_ref() == "Markdown");

        let is_svg = editor
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| {
                std::path::Path::new(file.file_name(cx))
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
            });

        // dotnet-fork: collect context menu items contributed by downstream crates for singleton buffers.
        let custom_entries = if let Some(singleton_buffer) =
            editor.buffer().read(cx).as_singleton()
            && let Some((buffer_anchor, buffer_snapshot)) = buffer.anchor_to_buffer_anchor(anchor)
            && let Some(contributors) = cx.try_global::<ContextMenuContributors>()
        {
            let workspace = editor
                .workspace
                .as_ref()
                .and_then(|(workspace, _)| workspace.upgrade());
            let code_lens_commands =
                editor.code_lens_commands_for_buffer(buffer_snapshot.remote_id(), buffer_snapshot);
            let request = ContextMenuRequest {
                workspace: workspace.as_ref(),
                project: &project,
                buffer: &singleton_buffer,
                position: buffer_anchor,
                code_lens_commands: &code_lens_commands,
            };
            contributors
                .0
                .iter()
                .flat_map(|contributor| contributor(&request, cx))
                .collect()
        } else {
            Vec::new()
        };
        let has_custom_entries = !custom_entries.is_empty();

        ui::ContextMenu::build(window, cx, |menu, _window, _cx| {
            let builder = menu
                .on_blur_subscription(Subscription::new(|| {}))
                .when(run_to_cursor, |builder| {
                    builder.action("Run to Cursor", Box::new(RunToCursor))
                })
                // dotnet-fork:
                .when(set_next_statement, |builder| {
                    builder.action("Set Next Statement", Box::new(SetNextStatement))
                })
                // dotnet-fork:
                .when(!custom_entries.is_empty(), |mut builder| {
                    for custom_entry in custom_entries {
                        let handler = custom_entry.handler;
                        builder = builder.entry(
                            custom_entry.label,
                            custom_entry.action,
                            move |window, cx| {
                                handler(window, cx);
                            },
                        );
                    }
                    builder
                })
                // dotnet-fork:
                .when(reveal_in_tests, |builder| {
                    builder.action("Reveal in Tests Panel", Box::new(RevealInTestsPanel))
                })
                .when(evaluate_selection && has_selections, |builder| {
                    builder.action("Evaluate Selection", Box::new(EvaluateSelectedText))
                })
                .when(
                    // dotnet-fork:
                    run_to_cursor
                        || set_next_statement
                        || has_custom_entries
                        || reveal_in_tests
                        || (evaluate_selection && has_selections),
                    |builder| builder.separator(),
                )
                .action("Go to Definition", Box::new(GoToDefinition::default()))
                .action("Go to Declaration", Box::new(GoToDeclaration::default()))
                .action(
                    "Go to Type Definition",
                    Box::new(GoToTypeDefinition::default()),
                )
                .action(
                    "Go to Implementation",
                    Box::new(GoToImplementation::default()),
                )
                .action(
                    "Find All References",
                    Box::new(FindAllReferences::default()),
                )
                .action(
                    "Show Incoming Calls",
                    Box::new(zed_actions::ShowIncomingCalls),
                )
                .action(
                    "Show Outgoing Calls",
                    Box::new(zed_actions::ShowOutgoingCalls),
                )
                .separator()
                .action("Rename Symbol", Box::new(Rename))
                .action("Format Buffer", Box::new(Format))
                .when(format_selections, |cx| {
                    cx.action("Format Selections", Box::new(FormatSelections))
                })
                .action(
                    "Show Code Actions",
                    Box::new(ToggleCodeActions {
                        deployed_from: None,
                        quick_launch: false,
                    }),
                )
                .when(!disable_ai && has_selections, |this| {
                    this.action("Add to Agent Thread", Box::new(AddSelectionToThread))
                })
                .separator()
                .action("Cut", Box::new(Cut))
                .action("Copy", Box::new(Copy))
                .action("Copy and Trim", Box::new(CopyAndTrim))
                .action("Paste", Box::new(Paste))
                .separator()
                .action_disabled_when(
                    !has_reveal_target,
                    ui::utils::reveal_in_file_manager_label(false),
                    Box::new(RevealInFileManager),
                )
                .when(is_markdown, |builder| {
                    builder.action("Open Markdown Preview", Box::new(OpenMarkdownPreview))
                })
                .when(is_svg, |builder| {
                    builder.action("Open SVG Preview", Box::new(OpenSvgPreview))
                })
                .action_disabled_when(
                    !has_reveal_target,
                    "Open in Terminal",
                    Box::new(OpenInTerminal),
                )
                .action_disabled_when(
                    !has_git_repo,
                    "Copy Permalink to Line",
                    Box::new(CopyPermalinkToLine),
                )
                .action_disabled_when(
                    !has_git_repo,
                    "View File History",
                    Box::new(git::FileHistory),
                );
            match focus {
                Some(focus) => builder.context(focus),
                None => builder,
            }
        })
    };

    editor.mouse_context_menu = match position {
        Some(position) => MouseContextMenu::pinned_to_editor(
            editor,
            source_anchor,
            position,
            context_menu,
            window,
            cx,
        ),
        None => {
            let character_size = editor.character_dimensions(window, cx);
            let menu_position = MenuPosition::PinnedToEditor {
                source: source_anchor,
                offset: gpui::point(character_size.em_width, character_size.line_height),
            };
            Some(MouseContextMenu::new(
                editor,
                menu_position,
                context_menu,
                window,
                cx,
            ))
        }
    };
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        editor_tests::init_test,
        test::{
            editor_lsp_test_context::EditorLspTestContext, editor_test_context::EditorTestContext,
        },
    };
    use indoc::indoc;

    #[gpui::test]
    async fn test_mouse_context_menu(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            fn teˇst() {
                do_work();
            }
        "});
        let point = cx.display_point(indoc! {"
            fn test() {
                do_wˇork();
            }
        "});
        cx.editor(|editor, _window, _app| assert!(editor.mouse_context_menu.is_none()));

        cx.update_editor(|editor, window, cx| {
            deploy_context_menu(editor, Some(Default::default()), point, window, cx);

            // Assert that, even after deploying the editor's mouse context
            // menu, the editor's focus handle still contains the focused
            // element. The pane's tab bar relies on this to determine whether
            // to show the tab bar buttons and there was a small flicker when
            // deploying the mouse context menu that would cause this to not be
            // true, making it so that the buttons would disappear for a couple
            // of frames.
            assert!(editor.focus_handle.contains_focused(window, cx));
        });

        cx.assert_editor_state(indoc! {"
            fn test() {
                do_wˇork();
            }
        "});
        cx.editor(|editor, _window, _app| assert!(editor.mouse_context_menu.is_some()));
    }

    #[gpui::test]
    async fn test_mouse_context_menu_at_pixel_snapped_scroll_position(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx, |_| {});

        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state(&format!("ˇ{}", "aaaaa\n".repeat(100)));
        cx.update(|window, _| window.set_scale_factor(1.25));
        cx.update_editor(|editor, _, cx| {
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                font_size: Some(gpui::px(14.).into()),
                line_height: Some(gpui::relative(1.3)),
                ..Default::default()
            });
            cx.notify();
        });
        cx.run_until_parked();

        cx.update_editor(|editor, window, cx| {
            assert_eq!(window.scale_factor(), 1.25);
            let line_height = editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size());
            assert_eq!(line_height, gpui::px(18.));
            assert!(window.pixel_snap_f64(f64::from(line_height)) / f64::from(line_height) < 1.);
            editor.set_scroll_position(gpui::point(0., 1.), window, cx);
            assert_eq!(editor.snapshot(window, cx).scroll_position().y, 1.);

            deploy_context_menu(
                editor,
                Some(gpui::point(gpui::px(200.), gpui::px(200.))),
                DisplayPoint::new(crate::display_map::DisplayRow(5), 0),
                window,
                cx,
            );
            assert!(editor.mouse_context_menu.is_some());
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("MENU_ITEM-Copy").is_some());
    }

    // dotnet-fork:
    #[gpui::test]
    async fn test_custom_context_menu_contributor_runs_handler(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});

        let clicked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clicked_in_handler = clicked.clone();
        cx.update(|cx| {
            register_context_menu_contributor(
                move |request, cx| {
                    let text = request.buffer.read(cx).text();
                    if !text.contains("custom_marker") {
                        return Vec::new();
                    }
                    let clicked = clicked_in_handler.clone();
                    vec![CustomContextMenuEntry {
                        label: "Custom Test Item".into(),
                        action: None,
                        handler: std::rc::Rc::new(move |_, _| {
                            clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                        }),
                    }]
                },
                cx,
            );
        });

        let mut cx = EditorLspTestContext::new_rust(lsp::ServerCapabilities::default(), cx).await;
        cx.set_state("fn custom_mˇarker() {}");
        let point = cx.display_point("fn custom_mˇarker() {}");

        cx.update_editor(|editor, window, cx| {
            deploy_context_menu(editor, Some(Default::default()), point, window, cx);
        });
        cx.run_until_parked();

        let item_bounds = cx
            .debug_bounds("MENU_ITEM-Custom Test Item")
            .expect("contributed context menu item rendered");
        cx.simulate_click(item_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(
            clicked.load(std::sync::atomic::Ordering::SeqCst),
            "clicking contributed menu item must invoke its handler"
        );
    }
}
