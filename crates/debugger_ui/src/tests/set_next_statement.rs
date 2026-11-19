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
use workspace::MultiWorkspace;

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
            format: "Cannot move the next statement there: into a catch block".into(),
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

    let workspace = harness
        .workspace
        .read_with(&cx, |multi, _| multi.workspace().clone())
        .unwrap();
    assert!(workspace.read_with(&cx, |workspace, _| {
        workspace.has_notification(&error_notification_id())
    }));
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
    let workspace = harness
        .workspace
        .read_with(&cx, |multi, _| multi.workspace().clone())
        .unwrap();
    assert!(workspace.read_with(&cx, |workspace, _| {
        workspace.has_notification(&error_notification_id())
    }));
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
