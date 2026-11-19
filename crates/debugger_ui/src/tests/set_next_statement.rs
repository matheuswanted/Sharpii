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
use editor::{Editor, actions::SetNextStatement};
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
