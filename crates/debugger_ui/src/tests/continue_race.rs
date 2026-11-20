#![expect(clippy::result_large_err)]
// R2 (D1): a `continue` response that arrives after the next `stopped` event must not turn the thread
// that the event stopped back to running. The fake adapter answers `continue` and the test sends the
// next `stopped` event without letting the client run in between, which is the order the live
// session can produce (the event takes one hop to the session, the response two).
// Synthetic: the adapter's answers and the stop events.
use crate::tests::{init_test, init_test_workspace, start_debug_session};
use dap::requests::Continue;
use gpui::{BackgroundExecutor, TestAppContext, VisualTestContext};
use project::{
    FakeFs, Project,
    debugger::session::{ThreadId, ThreadStatus},
};
use serde_json::json;
use util::path;

fn stopped(reason: dap::StoppedEventReason) -> dap::messages::Events {
    dap::messages::Events::Stopped(dap::StoppedEvent {
        reason,
        description: None,
        thread_id: Some(1),
        preserve_focus_hint: None,
        text: None,
        all_threads_stopped: Some(true),
        hit_breakpoint_ids: None,
    })
}

#[gpui::test(iterations = 100)]
async fn a_stop_right_after_continue_is_not_overwritten_by_the_late_response(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(path!("/project"), json!({ "main.rs": "" }))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    let cx = &mut VisualTestContext::from_window(*workspace, cx);
    let session = start_debug_session(&workspace, cx, |client| {
        client.on_request::<Continue, _>(move |_, _| {
            Ok(dap::ContinueResponse {
                all_threads_continued: Some(true),
            })
        });
    })
    .unwrap();
    let client = session.update(cx, |session, _| session.adapter_client().unwrap());
    client
        .fake_event(stopped(dap::StoppedEventReason::Breakpoint))
        .await;
    cx.run_until_parked();

    session.update(cx, |session, cx| session.continue_program(ThreadId(1), cx));
    client
        .fake_event(stopped(dap::StoppedEventReason::Breakpoint))
        .await;
    cx.run_until_parked();

    let status = session.update(cx, |session, _| session.thread_status(ThreadId(1)));
    assert_eq!(status, ThreadStatus::Stopped);
}

// TEST stage R2: the guard must not swallow a response that has no newer stop behind it.
async fn running_session(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    all_threads_continued: Option<bool>,
) -> (
    gpui::Entity<project::debugger::session::Session>,
    VisualTestContext,
) {
    init_test(cx);
    let fs = FakeFs::new(executor.clone());
    fs.insert_tree(path!("/project"), json!({ "main.rs": "" }))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    let mut cx = VisualTestContext::from_window(*workspace, cx);
    let session = start_debug_session(&workspace, &mut cx, move |client| {
        client.on_request::<Continue, _>(move |_, _| {
            Ok(dap::ContinueResponse {
                all_threads_continued,
            })
        });
    })
    .unwrap();
    (session, cx)
}

#[gpui::test]
async fn a_continue_with_no_newer_stop_marks_the_thread_running(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let (session, mut cx) = running_session(executor, cx, Some(true)).await;
    let client = session.update(&mut cx, |session, _| session.adapter_client().unwrap());
    for _ in 0..3 {
        client
            .fake_event(stopped(dap::StoppedEventReason::Breakpoint))
            .await;
        cx.run_until_parked();
        assert_eq!(
            session.update(&mut cx, |session, _| session.thread_status(ThreadId(1))),
            ThreadStatus::Stopped
        );

        session.update(&mut cx, |session, cx| {
            session.continue_program(ThreadId(1), cx)
        });
        cx.run_until_parked();

        assert_eq!(
            session.update(&mut cx, |session, _| session.thread_status(ThreadId(1))),
            ThreadStatus::Running
        );
    }
}

#[gpui::test]
async fn a_late_continue_response_after_a_stop_does_not_resume_other_threads_either(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // allThreadsContinued: false answers must not matter either way once a newer stop exists.
    let (session, mut cx) = running_session(executor, cx, Some(false)).await;
    let client = session.update(&mut cx, |session, _| session.adapter_client().unwrap());
    client
        .fake_event(stopped(dap::StoppedEventReason::Breakpoint))
        .await;
    cx.run_until_parked();

    session.update(&mut cx, |session, cx| {
        session.continue_program(ThreadId(1), cx)
    });
    client
        .fake_event(stopped(dap::StoppedEventReason::Exception))
        .await;
    cx.run_until_parked();

    assert_eq!(
        session.update(&mut cx, |session, _| session.thread_status(ThreadId(1))),
        ThreadStatus::Stopped
    );
}
