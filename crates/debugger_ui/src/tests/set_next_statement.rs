#![expect(clippy::result_large_err)]
use crate::{
    set_next_statement::error_notification_id,
    tests::{init_test, init_test_workspace, start_debug_session},
};
use dap::{
    ErrorResponse, GotoTarget, StackFrame,
    client::DebugAdapterClient,
    requests::{Goto, GotoTargets, Initialize, Scopes, StackTrace, Threads},
};
use editor::{Editor, ToPoint as _, actions::SetNextStatement};
use gpui::{
    BackgroundExecutor, Entity, Focusable as _, TestAppContext, VisualTestContext, WindowHandle,
};
use language::{Language, LanguageConfig, LanguageMatcher};
use project::{FakeFs, Project};
use serde_json::json;
use std::sync::{Arc, Mutex};
use util::{path, rel_path::rel_path};
use workspace::{MultiWorkspace, notifications::simple_message_notification::MessageNotification};

// Synthetic: the shape of research/debugger/apps/GotoApp/Program.cs `Guarded`.
const SOURCE: &str = "class Program
{
    static void Guarded()
    {
        int g = 0;
        try
        {
            g = 1;
            g = 2;
        }
        finally
        {
            g += 100;
        }
        System.Console.WriteLine(g);
    }
}
";

const CURRENT_LINE: u64 = 8;
const AFTER_TRY_LINE: u64 = 15;

#[derive(Default)]
struct Calls {
    targets_lines: Vec<u64>,
    gotos: Vec<(i64, u64)>,
}

struct Harness {
    workspace: WindowHandle<MultiWorkspace>,
    editor: Entity<Editor>,
    calls: Arc<Mutex<Calls>>,
    client: Arc<DebugAdapterClient>,
}

fn csharp() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        Some(tree_sitter_c_sharp::LANGUAGE.into()),
    ))
}

fn frame(line: u64) -> StackFrame {
    StackFrame {
        id: 1,
        name: "Program.Guarded()".into(),
        source: Some(dap::Source {
            name: Some("Program.cs".into()),
            path: Some(path!("/project/Program.cs").into()),
            source_reference: None,
            presentation_hint: None,
            origin: None,
            sources: None,
            adapter_data: None,
            checksums: None,
        }),
        line,
        column: 13,
        end_line: None,
        end_column: None,
        can_restart: None,
        instruction_pointer_reference: None,
        module_id: None,
        presentation_hint: None,
    }
}

/// A stopped session on `Program.cs` whose adapter answers `gotoTargets` with `targets` and `goto`
/// with `goto_result`; the editor is focused with the cursor on `cursor_line` (one-based).
async fn stopped_session(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    supports_goto: bool,
    targets: Vec<GotoTarget>,
    goto_result: Result<(), ErrorResponse>,
    cursor_line: u32,
) -> (Harness, VisualTestContext) {
    init_test(cx);
    use_production_language_defaults(cx);
    open_stopped_window(
        executor,
        cx,
        supports_goto,
        targets,
        goto_result,
        cursor_line,
    )
    .await
}

/// `SettingsStore::test` drops the `languages` of default.json: install them, so C# gets
/// `debugger_gutter_drag` from the real file.
fn use_production_language_defaults(cx: &mut TestAppContext) {
    use gpui::UpdateGlobal as _;
    use settings::RootUserSettings as _;
    let production =
        settings::SettingsContent::parse_json_with_comments(&settings::default_settings())
            .expect("default.json parses");
    let languages = production.project.all_languages.languages;
    cx.update(|cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, &|content: &mut settings::SettingsContent| {
                content.project.all_languages.languages = languages.clone();
            });
        });
    });
}

/// One more project, window and stopped session in the same app. Every project counts its own
/// sessions from 0, so each window's session is `SessionId(0)`.
async fn open_stopped_window(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    supports_goto: bool,
    targets: Vec<GotoTarget>,
    goto_result: Result<(), ErrorResponse>,
    cursor_line: u32,
) -> (Harness, VisualTestContext) {
    let fs = FakeFs::new(executor);
    fs.insert_tree(path!("/project"), json!({ "Program.cs": SOURCE }))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    let mut cx = VisualTestContext::from_window(*workspace, cx);
    let calls = Arc::new(Mutex::new(Calls::default()));

    let session = start_debug_session(&workspace, &mut cx, move |client| {
        client.on_request::<Initialize, _>(move |_, _| {
            Ok(dap::Capabilities {
                supports_goto_targets_request: Some(supports_goto),
                ..Default::default()
            })
        });
    })
    .unwrap();
    let client = session.update(&mut cx, |session, _| session.adapter_client().unwrap());
    client.on_request::<Scopes, _>(|_, _| Ok(dap::ScopesResponse { scopes: vec![] }));
    client.on_request::<Threads, _>(|_, _| {
        Ok(dap::ThreadsResponse {
            threads: vec![dap::Thread {
                id: 1,
                name: "Thread 1".into(),
            }],
        })
    });
    client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame(CURRENT_LINE)],
            total_frames: None,
        })
    });
    client.on_request::<GotoTargets, _>({
        let calls = calls.clone();
        move |_, arguments| {
            calls.lock().unwrap().targets_lines.push(arguments.line);
            Ok(dap::GotoTargetsResponse {
                targets: targets.clone(),
            })
        }
    });
    client.on_request::<Goto, _>({
        let calls = calls.clone();
        move |_, arguments| {
            calls
                .lock()
                .unwrap()
                .gotos
                .push((arguments.thread_id, arguments.target_id));
            goto_result.clone()
        }
    });
    client
        .fake_event(dap::messages::Events::Stopped(dap::StoppedEvent {
            reason: dap::StoppedEventReason::Breakpoint,
            description: None,
            thread_id: Some(1),
            preserve_focus_hint: None,
            text: None,
            all_threads_stopped: None,
            hit_breakpoint_ids: None,
        }))
        .await;
    cx.run_until_parked();

    let worktree_id = project.update(&mut cx, |project, cx| {
        project.worktrees(cx).next().unwrap().read(cx).id()
    });
    let buffer = project
        .update(&mut cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("Program.cs")), cx)
        })
        .await
        .unwrap();
    buffer.update(&mut cx, |buffer, cx| {
        buffer.set_language(Some(csharp()), cx)
    });
    cx.run_until_parked();

    let editor = workspace
        .update(&mut cx, |multi, _, cx| {
            multi
                .workspace()
                .read(cx)
                .items_of_type::<Editor>(cx)
                .next()
                .expect("the debugger opened the stopped file")
        })
        .unwrap();
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections
                .select_ranges([language::Point::new(cursor_line - 1, 0)
                    ..language::Point::new(cursor_line - 1, 0)])
        });
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.run_until_parked();
    (
        Harness {
            workspace,
            editor,
            calls,
            client,
        },
        cx,
    )
}

/// The text of the one notification the action left in the workspace.
fn toast_text(harness: &Harness, cx: &VisualTestContext) -> Option<String> {
    let workspace = harness
        .workspace
        .read_with(cx, |multi, _| multi.workspace().clone())
        .unwrap();
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.has_notification(&error_notification_id()));
        let views = workspace.notification_views();
        assert_eq!(views.len(), 1);
        let notification = views
            .into_iter()
            .next()?
            .downcast::<MessageNotification>()
            .ok()?;
        notification
            .read(cx)
            .copied_text()
            .map(|text| text.to_string())
    })
}

fn target(id: u64, line: u64) -> GotoTarget {
    GotoTarget {
        id,
        label: format!("line {line}"),
        line,
        column: Some(9),
        end_line: None,
        end_column: None,
        instruction_pointer_reference: None,
    }
}

#[gpui::test]
async fn sends_goto_targets_for_the_cursor_line_then_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // Moving inside the try block: nothing is skipped, so no prompt.
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 7).await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    let calls = harness.calls.lock().unwrap();
    assert_eq!(calls.targets_lines, [7]);
    assert_eq!(calls.gotos, [(1, 7)]);
}

#[gpui::test]
async fn leaving_a_try_block_asks_first_and_cancel_sends_no_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt());
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn leaving_a_try_block_goes_on_after_confirming_and_remembers_the_choice(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Set Next Statement, Don't Ask Again");
    cx.run_until_parked();
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);

    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt(), "asked once for the session");
    assert_eq!(harness.calls.lock().unwrap().gotos.len(), 2);
}

#[gpui::test]
async fn adapter_error_is_shown_as_a_toast(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let error = ErrorResponse {
        error: Some(dap::Message {
            id: 0,
            // The adapter's sentence, copied from design/proof/W6a/dap.goto-test.stdout.txt.
            format: "Failed to set the next statement: Cannot move the next statement there: into a catch block".into(),
            variables: None,
            send_telemetry: None,
            show_user: None,
            url: None,
            url_label: None,
        }),
    };
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Err(error), 7).await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert_eq!(
        toast_text(&harness, &cx).as_deref(),
        Some(
            "Failed to set the next statement: Cannot move the next statement there: into a catch block"
        )
    );
}

#[gpui::test]
async fn no_target_on_the_line_is_a_toast_and_sends_no_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(executor, cx, true, vec![], Ok(()), 7).await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
    assert_eq!(
        toast_text(&harness, &cx).as_deref(),
        Some("There is no statement to move to on line 7")
    );
}

fn error_response(message: &str) -> ErrorResponse {
    ErrorResponse {
        error: Some(dap::Message {
            id: 0,
            format: message.into(),
            variables: None,
            send_telemetry: None,
            show_user: None,
            url: None,
            url_label: None,
        }),
    }
}

#[gpui::test]
async fn a_goto_targets_error_shows_the_adapters_reason_not_the_no_statement_text(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // The adapter's sentences, copied from design/proof/W6a/logs (goto_test.py `other` and `throw`),
    // with the client's "Request failed: " prefix as the DAP client adds it.
    for reason in [
        "Failed to get goto targets: The target is in a different method than the one the thread is executing",
        "Failed to get goto targets: Cannot move the next statement: not allowed while an exception is being handled",
    ] {
        let (harness, mut cx) =
            stopped_session(executor.clone(), cx, true, vec![target(7, 7)], Ok(()), 7).await;
        harness.client.on_request::<GotoTargets, _>({
            let calls = harness.calls.clone();
            move |_, arguments| {
                calls.lock().unwrap().targets_lines.push(arguments.line);
                Err(error_response(reason))
            }
        });
        cx.dispatch_action(SetNextStatement);
        cx.run_until_parked();

        assert_eq!(harness.calls.lock().unwrap().targets_lines, [7]);
        assert!(harness.calls.lock().unwrap().gotos.is_empty());
        assert_eq!(toast_text(&harness, &cx).as_deref(), Some(reason));
    }
}

#[gpui::test]
async fn without_the_capability_the_action_is_unavailable(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, false, vec![target(7, 7)], Ok(()), 7).await;
    assert!(!cx.update(|window, cx| window.is_action_available(&SetNextStatement, cx)));
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    assert!(harness.calls.lock().unwrap().targets_lines.is_empty());
}

#[gpui::test]
async fn with_the_capability_the_action_is_available_while_stopped(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 7).await;
    harness.editor.update_in(&mut cx, |_, _, _| {});
    assert!(cx.update(|window, cx| window.is_action_available(&SetNextStatement, cx)));
}

fn stopped_event() -> dap::messages::Events {
    dap::messages::Events::Stopped(dap::StoppedEvent {
        reason: dap::StoppedEventReason::Step,
        description: None,
        thread_id: Some(1),
        preserve_focus_hint: None,
        text: None,
        all_threads_stopped: None,
        hit_breakpoint_ids: None,
    })
}

#[gpui::test]
async fn the_choice_is_per_debug_session_not_per_session_id(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (first, mut first_cx) = stopped_session(
        executor.clone(),
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    let (second, mut second_cx) = open_stopped_window(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    let session_ids = [&first, &second].map(|harness| {
        harness
            .workspace
            .read_with(&first_cx, |multi, cx| {
                let workspace = multi.workspace().read(cx);
                workspace
                    .panel::<crate::debugger_panel::DebugPanel>(cx)
                    .and_then(|panel| panel.read(cx).active_session())
                    .map(|session| {
                        let running = session.read(cx).running_state().read(cx);
                        running.session().read(cx).session_id()
                    })
            })
            .unwrap()
    });
    assert_eq!(
        session_ids[0], session_ids[1],
        "both windows hold SessionId(0)"
    );

    first_cx.dispatch_action(SetNextStatement);
    first_cx.run_until_parked();
    first_cx.simulate_prompt_answer("Set Next Statement, Don't Ask Again");
    first_cx.run_until_parked();
    assert_eq!(first.calls.lock().unwrap().gotos, [(1, 9)]);

    second_cx.dispatch_action(SetNextStatement);
    second_cx.run_until_parked();
    assert!(
        second_cx.has_pending_prompt(),
        "the other window's session was not silenced"
    );
    assert!(second.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn the_warning_does_not_depend_on_the_cached_stack_frames(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    // A step that has just stopped: the session cleared its stack frames and has not been
    // answered yet, so the cache is empty when the action runs.
    harness.client.fake_event(stopped_event()).await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt());
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn a_move_in_a_non_csharp_buffer_never_asks(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    harness.editor.update_in(&mut cx, |editor, _, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        buffer.update(cx, |buffer, cx| buffer.set_language(None, cx));
    });
    cx.run_until_parked();
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn a_running_thread_does_not_offer_the_action(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 7).await;
    harness
        .client
        .fake_event(dap::messages::Events::Continued(dap::ContinuedEvent {
            thread_id: 1,
            all_threads_continued: Some(true),
        }))
        .await;
    cx.run_until_parked();
    assert!(!cx.update(|window, cx| window.is_action_available(&SetNextStatement, cx)));
}

#[test]
fn adapter_message_drops_the_clients_prefix() {
    let error = anyhow::anyhow!(
        "Request failed: Failed to set the next statement: Cannot move the next statement there: into a catch block"
    );
    assert_eq!(
        crate::set_next_statement::adapter_message(error).to_string(),
        "Failed to set the next statement: Cannot move the next statement there: into a catch block"
    );
}

// Added by the Test stage (W6a round 1).
#[gpui::test]
async fn choosing_move_without_remembering_asks_again_the_next_time(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Set Next Statement");
    cx.run_until_parked();
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);

    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();
    assert!(
        cx.has_pending_prompt(),
        "the first button does not remember"
    );
    assert_eq!(harness.calls.lock().unwrap().gotos.len(), 1);
}

#[gpui::test]
async fn moving_back_before_the_try_block_asks_too(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // Line 5 of SOURCE is `int g = 0;`, above the `try`; the thread is on line 8, inside it.
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(3, 5)], Ok(()), 5).await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt());
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn the_first_target_of_several_is_the_one_used(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(5, 7), target(6, 7)],
        Ok(()),
        7,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 5)]);
}

// The adapter's positions come from the compiled program and the buffer may have been edited
// since; an unclipped position panics in a debug build (`debug_panic!` in rope).
#[gpui::test]
async fn a_target_column_past_the_end_of_the_line_is_not_a_panic(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut stale_target = target(9, AFTER_TRY_LINE);
    stale_target.column = Some(200);
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![stale_target],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt() || !harness.calls.lock().unwrap().gotos.is_empty());
}

fn frame_at(line: u64, column: u64, path: Option<&str>) -> StackFrame {
    let mut stale = frame(line);
    stale.column = column;
    if let (Some(source), Some(path)) = (stale.source.as_mut(), path) {
        source.path = Some(path.into());
    }
    stale
}

#[gpui::test]
async fn a_stale_frame_line_past_the_end_of_the_buffer_is_not_a_panic(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        15,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(500, 300, None)],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn a_stale_frame_column_past_the_end_of_its_line_is_not_a_panic(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // Line 8 of SOURCE is `g = 2;`; the frame still says column 13 of a line that is now shorter.
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(12, 80, None)],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt() || !harness.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn a_thread_stopped_in_another_file_gets_a_toast_and_no_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        15,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(8, 13, Some(path!("/other/project/Program.cs")))],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(harness.calls.lock().unwrap().gotos.is_empty());
    assert_eq!(
        toast_text(&harness, &cx).as_deref(),
        Some("The thread is not stopped in this file")
    );
}

#[gpui::test]
async fn a_frame_without_a_source_gets_a_toast_and_no_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        15,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        let mut native = frame(8);
        native.source = None;
        Ok(dap::StackTraceResponse {
            stack_frames: vec![native],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(harness.calls.lock().unwrap().gotos.is_empty());
    assert_eq!(
        toast_text(&harness, &cx).as_deref(),
        Some("The thread is not stopped in this file")
    );
}

#[gpui::test]
async fn a_path_that_reaches_the_same_file_through_a_symlink_is_the_same_file(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        15,
    )
    .await;
    let fs = harness
        .workspace
        .read_with(&cx, |multi, cx| {
            multi.workspace().read(cx).project().read(cx).fs().clone()
        })
        .unwrap();
    fs.as_fake()
        .insert_symlink(path!("/linked"), path!("/project").into())
        .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(8, 13, Some(path!("/linked/Program.cs")))],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(cx.has_pending_prompt(), "the frame is inside the try block");
}

#[gpui::test]
async fn a_failed_stack_trace_only_loses_the_warning(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        15,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Err(ErrorResponse {
            error: Some(dap::Message {
                id: 0,
                format: "Thread is running".into(),
                variables: None,
                send_telemetry: None,
                show_user: None,
                url: None,
                url_label: None,
            }),
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn the_thread_that_stopped_is_used_whichever_thread_is_selected(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 7).await;
    let stack_trace_threads = Arc::new(Mutex::new(Vec::new()));
    harness.client.on_request::<StackTrace, _>({
        let stack_trace_threads = stack_trace_threads.clone();
        move |_, arguments| {
            stack_trace_threads
                .lock()
                .unwrap()
                .push(arguments.thread_id);
            Ok(dap::StackTraceResponse {
                stack_frames: vec![frame(CURRENT_LINE)],
                total_frames: None,
            })
        }
    });
    let running_state = harness
        .workspace
        .read_with(&cx, |multi, cx| {
            let workspace = multi.workspace().read(cx);
            let panel = workspace
                .panel::<crate::debugger_panel::DebugPanel>(cx)
                .unwrap();
            let session = panel.read(cx).active_session().unwrap();
            session.read(cx).running_state().clone()
        })
        .unwrap();
    running_state.update_in(&mut cx, |state, window, cx| {
        state.select_thread(project::debugger::session::ThreadId(2), window, cx)
    });
    assert_eq!(
        running_state.read_with(&cx, |state, _| state.selected_thread_id()),
        Some(project::debugger::session::ThreadId(2))
    );
    stack_trace_threads.lock().unwrap().clear();

    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 7)]);
    assert_eq!(*stack_trace_threads.lock().unwrap(), [1]);
}

// Test stage additions. Synthetic C#; the fixture has wide characters before the `try` on one line.
const WIDE_SOURCE: &str = "class P { static void M() {
    var s = \"日本語日本語日本語\"; try { Work();
        Other(); } finally { Done(); }
} }
";

fn utf16_column_of(line: &str, needle: &str) -> u64 {
    let byte_index = line.find(needle).expect("needle is in the line");
    line[..byte_index].encode_utf16().count() as u64
}

#[gpui::test]
async fn utf16_columns_are_converted_before_the_try_is_looked_up(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // `Work();` is inside the try. The adapter counts UTF-16 units, so its column is 18 less than
    // the byte column of the syntax tree; read as bytes it would fall before the `try`.
    let wide_line = WIDE_SOURCE
        .lines()
        .nth(1)
        .expect("the fixture has a second line");
    let work_column = utf16_column_of(wide_line, "Work") + 1;
    let other_column = utf16_column_of(WIDE_SOURCE.lines().nth(2).unwrap(), "Other") + 1;
    let mut work = target(9, 2);
    work.column = Some(work_column);

    let (harness, mut cx) = stopped_session(executor, cx, true, vec![work], Ok(()), 2).await;
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().expect("one buffer");
        buffer.update(cx, |buffer, cx| buffer.set_text(WIDE_SOURCE, cx));
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([language::Point::new(1, 0)..language::Point::new(1, 0)])
        });
    });
    cx.run_until_parked();
    harness.client.on_request::<StackTrace, _>(move |_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(3, other_column, None)],
            total_frames: None,
        })
    });

    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(
        !cx.has_pending_prompt(),
        "both ends are inside the try block"
    );
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn a_target_column_past_the_end_of_the_line_is_clipped_to_the_line_end(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut stale_target = target(9, AFTER_TRY_LINE);
    stale_target.column = Some(200);
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![stale_target],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(
        cx.has_pending_prompt(),
        "the clipped target is after the try block"
    );
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
}

#[gpui::test]
async fn a_target_line_past_the_end_of_the_buffer_is_clipped_to_the_buffer_end(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, 500)],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(
        cx.has_pending_prompt(),
        "the clipped target is after the try block"
    );
    cx.simulate_prompt_answer("Set Next Statement");
    cx.run_until_parked();
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn a_zero_line_and_column_from_the_adapter_is_not_a_panic(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut zero = target(9, 0);
    zero.column = Some(0);
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![zero],
        Ok(()),
        AFTER_TRY_LINE as u32,
    )
    .await;
    harness.client.on_request::<StackTrace, _>(|_, _| {
        Ok(dap::StackTraceResponse {
            stack_frames: vec![frame_at(0, 0, None)],
            total_frames: None,
        })
    });
    cx.dispatch_action(SetNextStatement);
    cx.run_until_parked();

    assert!(
        !cx.has_pending_prompt(),
        "both ends clip to the start of the buffer"
    );
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

// W6c: dragging the execution arrow in the gutter. The stopped line is `CURRENT_LINE` (8, row 7).
fn gutter_point(harness: &Harness, row: u32, cx: &VisualTestContext) -> gpui::Point<gpui::Pixels> {
    harness
        .editor
        .read_with(cx, |editor, cx| editor.gutter_icon_position(row, cx))
        .expect("the editor has been laid out")
}

fn press_and_move(
    cx: &mut VisualTestContext,
    from: gpui::Point<gpui::Pixels>,
    to: gpui::Point<gpui::Pixels>,
) {
    cx.simulate_mouse_move(from, None, gpui::Modifiers::none());
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(to, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
}

fn release(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    cx.simulate_mouse_up(at, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
}

fn breakpoint_rows(harness: &Harness, cx: &VisualTestContext) -> Vec<u32> {
    harness.editor.read_with(cx, |editor, cx| {
        editor
            .breakpoint_store()
            .unwrap()
            .read(cx)
            .all_source_breakpoints(cx)
            .values()
            .flat_map(|list| list.iter().map(|breakpoint| breakpoint.row))
            .collect()
    })
}

fn accept_breakpoint_updates(harness: &Harness) {
    harness
        .client
        .on_request::<dap::requests::SetBreakpoints, _>(|_, _| {
            Ok(dap::SetBreakpointsResponse {
                breakpoints: Vec::default(),
            })
        });
}

fn no_requests(harness: &Harness) -> bool {
    let calls = harness.calls.lock().unwrap();
    calls.targets_lines.is_empty() && calls.gotos.is_empty()
}

#[gpui::test]
async fn dragging_the_execution_arrow_sends_goto_targets_then_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
    release(&mut cx, to);

    assert!(!cx.has_pending_prompt());
    let calls = harness.calls.lock().unwrap();
    assert_eq!(calls.targets_lines, [7]);
    assert_eq!(calls.gotos, [(1, 7)]);
}

#[gpui::test]
async fn the_execution_arrow_is_not_draggable_without_the_capability(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, false, vec![target(7, 7)], Ok(()), 8).await;
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(
        cx.debug_bounds("execution_arrow").is_some(),
        "the arrow is still drawn"
    );
    assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    release(&mut cx, to);

    assert!(no_requests(&harness));
}

#[gpui::test]
async fn dragging_the_arrow_back_to_its_own_row_shows_no_ghost_and_sends_nothing(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    let (from, away) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 5, &cx),
    );

    press_and_move(&mut cx, from, away);
    assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
    cx.simulate_mouse_move(from, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    release(&mut cx, from);

    assert!(no_requests(&harness));
}

#[gpui::test]
async fn dragging_the_arrow_out_of_a_try_block_asks_first(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(9, AFTER_TRY_LINE)],
        Ok(()),
        CURRENT_LINE as u32,
    )
    .await;
    let from = gutter_point(&harness, CURRENT_LINE as u32 - 1, &cx);
    let to = gutter_point(&harness, AFTER_TRY_LINE as u32 - 1, &cx);

    press_and_move(&mut cx, from, to);
    release(&mut cx, to);

    assert!(cx.has_pending_prompt());
    assert!(harness.calls.lock().unwrap().gotos.is_empty());
    cx.simulate_prompt_answer("Set Next Statement");
    cx.run_until_parked();
    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 9)]);
}

#[gpui::test]
async fn an_adapter_refusal_on_an_arrow_drop_shows_the_toast(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // The adapter's sentence, copied from design/proof/W6a/dap.goto-test.stdout.txt.
    let reason = "Failed to set the next statement: Cannot move the next statement there: into a catch block";
    let (harness, mut cx) = stopped_session(
        executor,
        cx,
        true,
        vec![target(7, 7)],
        Err(error_response(reason)),
        8,
    )
    .await;
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    release(&mut cx, to);

    assert_eq!(toast_text(&harness, &cx).as_deref(), Some(reason));
}

#[gpui::test]
async fn an_arrow_on_a_breakpoint_row_is_dragged_not_the_breakpoint(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    accept_breakpoint_updates(&harness);
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.toggle_breakpoint(&editor::actions::ToggleBreakpoint, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(breakpoint_rows(&harness, &cx), [7]);
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    release(&mut cx, to);

    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 7)]);
    assert_eq!(breakpoint_rows(&harness, &cx), [7]);
}

#[gpui::test]
async fn a_click_on_the_arrow_over_a_breakpoint_still_toggles_the_breakpoint(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    accept_breakpoint_updates(&harness);
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.toggle_breakpoint(&editor::actions::ToggleBreakpoint, window, cx)
    });
    cx.run_until_parked();
    let at = gutter_point(&harness, 7, &cx);

    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.simulate_mouse_down(at, gpui::MouseButton::Left, gpui::Modifiers::none());
    release(&mut cx, at);

    assert_eq!(breakpoint_rows(&harness, &cx), Vec::<u32>::new());
    assert!(no_requests(&harness));
}

#[gpui::test]
async fn a_click_on_the_arrow_row_after_hovering_adds_a_breakpoint(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    accept_breakpoint_updates(&harness);
    let at = gutter_point(&harness, 7, &cx);

    cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("ICON-DebugBreakpoint").is_some(),
        "the stock hover button is on the row"
    );
    assert!(cx.debug_bounds("execution_arrow").is_some());
    cx.simulate_mouse_down(at, gpui::MouseButton::Left, gpui::Modifiers::none());
    release(&mut cx, at);

    assert_eq!(breakpoint_rows(&harness, &cx), [7]);
    assert!(no_requests(&harness));

    // The press the arrow started is cleared, so Escape behaves as stock: two cursors collapse to one.
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([
                language::Point::new(0, 0)..language::Point::new(0, 0),
                language::Point::new(2, 0)..language::Point::new(2, 0),
            ])
        });
        editor.cancel(&editor::actions::Cancel, window, cx);
    });
    let cursors = harness.editor.update(&mut cx, |editor, _| {
        editor.selections.disjoint_anchors().len()
    });
    assert_eq!(cursors, 1);
}

#[gpui::test]
async fn a_selected_caller_frame_is_not_draggable(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    harness.editor.update(&mut cx, |editor, cx| {
        editor.breakpoint_store().unwrap().update(cx, |store, cx| {
            let mut frame = store.active_position().cloned().unwrap();
            // A frame the thread's top frame is not: the highlight stays where it is.
            frame.stack_frame_id += 98;
            store.set_active_position(frame, cx);
        });
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("execution_arrow").is_some(),
        "the arrow shows the selected frame"
    );
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    release(&mut cx, to);

    assert!(no_requests(&harness));
}

#[gpui::test]
async fn the_arrow_is_only_in_the_debug_pane_of_a_split(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    let workspace = harness
        .workspace
        .read_with(&cx, |multi, _| multi.workspace().clone())
        .unwrap();
    let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.split_and_clone(pane, workspace::SplitDirection::Right, window, cx)
        })
        .await;
    // The split copy shows the same buffer; the highlight, and so the arrow, follows the active
    // position into the pane the debugger uses.
    harness.editor.update(&mut cx, |editor, cx| {
        editor.breakpoint_store().unwrap().update(cx, |store, cx| {
            let mut frame = store.active_position().cloned().unwrap();
            frame.position = editor
                .buffer()
                .read(cx)
                .as_singleton()
                .unwrap()
                .read(cx)
                .anchor_before(language::Point::new(6, 0));
            store.set_active_position(frame, cx);
        });
    });
    cx.run_until_parked();

    let editors = workspace.read_with(&cx, |workspace, cx| {
        workspace.items_of_type::<Editor>(cx).collect::<Vec<_>>()
    });
    assert_eq!(editors.len(), 2);
    let highlights: Vec<usize> = editors
        .iter()
        .map(|editor| {
            editor.update(&mut cx, |editor, cx| {
                editor
                    .highlighted_rows::<editor::ActiveDebugLine>(cx)
                    .count()
            })
        })
        .collect();
    assert_eq!(highlights.iter().sum::<usize>(), 1);
    let icon_columns: Vec<gpui::Pixels> = editors
        .iter()
        .map(|editor| {
            editor.read_with(&cx, |editor, cx| {
                editor
                    .gutter_icon_position(0, cx)
                    .expect("the editor has been laid out")
                    .x
            })
        })
        .collect();
    let arrow = cx
        .debug_bounds("execution_arrow")
        .expect("one arrow is drawn");
    // The arrow sits in the icon column of the editor that has the highlight, not in the other one.
    let distances: Vec<gpui::Pixels> = icon_columns
        .iter()
        .map(|column| (arrow.center().x - *column).abs())
        .collect();
    let highlighted = highlights.iter().position(|count| *count == 1).unwrap();
    assert!(
        distances[highlighted] < gpui::px(2.),
        "{arrow:?} {icon_columns:?}"
    );
    assert!(
        distances[1 - highlighted] > gpui::px(20.),
        "{arrow:?} {icon_columns:?}"
    );
}

#[gpui::test]
async fn moving_a_breakpoint_in_a_stopped_session_leaves_only_the_new_line_in_set_breakpoints(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // The cursor is on line 5, away from the arrow on line 8, so the breakpoint is draggable.
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 5).await;
    let requests = Arc::new(Mutex::new(Vec::<Vec<u64>>::new()));
    harness
        .client
        .on_request::<dap::requests::SetBreakpoints, _>({
            let requests = requests.clone();
            move |_, arguments| {
                requests.lock().unwrap().push(
                    arguments
                        .breakpoints
                        .unwrap_or_default()
                        .iter()
                        .map(|breakpoint| breakpoint.line)
                        .collect(),
                );
                Ok(dap::SetBreakpointsResponse {
                    breakpoints: Vec::default(),
                })
            }
        });
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.toggle_breakpoint(&editor::actions::ToggleBreakpoint, window, cx)
    });
    cx.run_until_parked();
    let (from, to) = (
        gutter_point(&harness, 4, &cx),
        gutter_point(&harness, 5, &cx),
    );

    press_and_move(&mut cx, from, to);
    release(&mut cx, to);

    assert_eq!(breakpoint_rows(&harness, &cx), [5]);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.first(), Some(&vec![5]));
    assert_eq!(requests.last(), Some(&vec![6]));
}

// W6c TEST stage: added by the tester.
#[gpui::test]
async fn dropping_the_arrow_on_a_row_with_a_breakpoint_sets_the_next_statement_and_keeps_it(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // The cursor is on line 7, so the breakpoint is on row 6, where the arrow is dropped.
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 7).await;
    accept_breakpoint_updates(&harness);
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.toggle_breakpoint(&editor::actions::ToggleBreakpoint, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(breakpoint_rows(&harness, &cx), [6]);
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
    release(&mut cx, to);

    assert_eq!(harness.calls.lock().unwrap().gotos, [(1, 7)]);
    assert_eq!(breakpoint_rows(&harness, &cx), [6]);
}

#[gpui::test]
async fn dropping_a_breakpoint_on_the_arrow_row_moves_it_and_sends_no_goto(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 5).await;
    accept_breakpoint_updates(&harness);
    harness.editor.update_in(&mut cx, |editor, window, cx| {
        editor.toggle_breakpoint(&editor::actions::ToggleBreakpoint, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(breakpoint_rows(&harness, &cx), [4]);
    let (from, to) = (
        gutter_point(&harness, 4, &cx),
        gutter_point(&harness, 7, &cx),
    );

    press_and_move(&mut cx, from, to);
    release(&mut cx, to);

    assert_eq!(breakpoint_rows(&harness, &cx), [7]);
    assert!(no_requests(&harness));
}

// R2: Continue after a stop that follows it at once, the arrow in every language, drag per language.
// Synthetic: the adapter's answers, the `Rust` language with no grammar, the stop events.
fn session_of(
    harness: &Harness,
    cx: &mut VisualTestContext,
) -> Entity<project::debugger::session::Session> {
    harness
        .workspace
        .update(cx, |multi, _, cx| {
            multi
                .workspace()
                .read(cx)
                .project()
                .read(cx)
                .dap_store()
                .read(cx)
                .sessions()
                .next()
                .cloned()
        })
        .unwrap()
        .expect("a session")
}

fn thread_status(
    session: &Entity<project::debugger::session::Session>,
    cx: &mut VisualTestContext,
) -> project::debugger::session::ThreadStatus {
    session.update(cx, |session, _| {
        session.thread_status(project::debugger::session::ThreadId(1))
    })
}

/// The zero-based rows of the `ActiveDebugLine` highlight and of the breakpoint store's active position.
fn arrow_and_active_rows(harness: &Harness, cx: &VisualTestContext) -> (Option<u32>, Option<u32>) {
    harness.editor.read_with(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let highlighted = editor
            .highlighted_rows::<editor::ActiveDebugLine>(cx)
            .next()
            .map(|(range, _)| range.start.to_point(&snapshot).row);
        let active = editor
            .breakpoint_store()
            .and_then(|store| store.read(cx).active_position().cloned())
            .map(|frame| {
                let buffer = editor.buffer().read(cx).as_singleton().expect("one buffer");
                buffer
                    .read(cx)
                    .snapshot()
                    .summary_for_anchor::<language::Point>(&frame.position)
                    .row
            });
        (highlighted, active)
    })
}

/// Continue, then the next stop at `line` straight away, before the client has run: the order in which
/// the live session can see the `continue` response after the event.
async fn continue_and_stop_at_once(
    harness: &Harness,
    cx: &mut VisualTestContext,
    line: u64,
) -> Entity<project::debugger::session::Session> {
    let session = session_of(harness, cx);
    let current_line = Arc::new(std::sync::atomic::AtomicU64::new(CURRENT_LINE));
    harness.client.on_request::<StackTrace, _>({
        let current_line = current_line.clone();
        move |_, _| {
            Ok(dap::StackTraceResponse {
                stack_frames: vec![frame(
                    current_line.load(std::sync::atomic::Ordering::SeqCst),
                )],
                total_frames: None,
            })
        }
    });
    harness
        .client
        .on_request::<dap::requests::Continue, _>(|_, _| {
            Ok(dap::ContinueResponse {
                all_threads_continued: Some(true),
            })
        });
    session.update(cx, |session, cx| {
        session.continue_program(project::debugger::session::ThreadId(1), cx)
    });
    current_line.store(line, std::sync::atomic::Ordering::SeqCst);
    harness.client.fake_event(stopped_event()).await;
    cx.run_until_parked();
    session
}

#[gpui::test(iterations = 50)]
async fn a_stop_right_after_continue_keeps_the_stopped_state_and_the_arrow(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(1, 7)], Ok(()), 8).await;

    let session = continue_and_stop_at_once(&harness, &mut cx, 6).await;

    assert_eq!(
        thread_status(&session, &mut cx),
        project::debugger::session::ThreadStatus::Stopped
    );
    assert_eq!(arrow_and_active_rows(&harness, &cx), (Some(5), Some(5)));
    assert!(cx.debug_bounds("execution_arrow").is_some());
}

#[gpui::test(iterations = 50)]
async fn a_continue_right_after_a_goto_stop_ends_in_the_next_stop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(1, 7)], Ok(()), 8).await;
    harness
        .client
        .fake_event(dap::messages::Events::Stopped(dap::StoppedEvent {
            reason: dap::StoppedEventReason::Goto,
            description: None,
            thread_id: Some(1),
            preserve_focus_hint: None,
            text: None,
            all_threads_stopped: None,
            hit_breakpoint_ids: None,
        }))
        .await;
    cx.run_until_parked();

    let session = continue_and_stop_at_once(&harness, &mut cx, 6).await;

    assert_eq!(
        thread_status(&session, &mut cx),
        project::debugger::session::ThreadStatus::Stopped
    );
    assert_eq!(arrow_and_active_rows(&harness, &cx), (Some(5), Some(5)));
}

#[gpui::test]
async fn the_arrow_goes_away_when_the_program_continues(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(1, 7)], Ok(()), 8).await;
    assert!(cx.debug_bounds("execution_arrow").is_some());
    let session = session_of(&harness, &mut cx);
    harness
        .client
        .on_request::<dap::requests::Continue, _>(|_, _| {
            Ok(dap::ContinueResponse {
                all_threads_continued: Some(true),
            })
        });

    session.update(&mut cx, |session, cx| {
        session.continue_program(project::debugger::session::ThreadId(1), cx)
    });
    cx.run_until_parked();

    assert!(cx.debug_bounds("execution_arrow").is_none());
    assert_eq!(arrow_and_active_rows(&harness, &cx), (None, None));
}

fn rust() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "Rust".into(),
            ..Default::default()
        },
        None,
    ))
}

fn switch_to_rust(harness: &Harness, cx: &mut VisualTestContext) {
    harness.editor.update_in(cx, |editor, _, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        buffer.update(cx, |buffer, cx| buffer.set_language(Some(rust()), cx));
    });
    cx.run_until_parked();
}

fn set_gutter_drag(cx: &mut VisualTestContext, language: &str, value: bool) {
    use gpui::UpdateGlobal as _;
    let language = language.to_string();
    cx.update(|_, cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, &|content: &mut settings::SettingsContent| {
                content
                    .project
                    .all_languages
                    .languages
                    .0
                    .entry(language.clone())
                    .or_default()
                    .debugger_gutter_drag = Some(value);
            });
        });
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn the_arrow_is_draggable_in_another_language_when_the_setting_is_on(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    switch_to_rust(&harness, &mut cx);
    set_gutter_drag(&mut cx, "Rust", true);
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("gutter_drag_ghost").is_some());
    release(&mut cx, to);

    let calls = harness.calls.lock().unwrap();
    assert_eq!(calls.targets_lines, [7]);
    assert_eq!(calls.gotos, [(1, 7)]);
}

#[gpui::test]
async fn the_arrow_is_not_draggable_in_another_language_by_default(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    switch_to_rust(&harness, &mut cx);
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("execution_arrow").is_some());
    assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    release(&mut cx, to);

    assert!(no_requests(&harness));
}

#[gpui::test]
async fn the_arrow_is_not_draggable_when_the_setting_is_off_for_csharp(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (harness, mut cx) =
        stopped_session(executor, cx, true, vec![target(7, 7)], Ok(()), 8).await;
    set_gutter_drag(&mut cx, "CSharp", false);
    let (from, to) = (
        gutter_point(&harness, 7, &cx),
        gutter_point(&harness, 6, &cx),
    );

    press_and_move(&mut cx, from, to);
    assert!(cx.debug_bounds("execution_arrow").is_some());
    assert!(cx.debug_bounds("gutter_drag_ghost").is_none());
    release(&mut cx, to);

    assert!(no_requests(&harness));
}
