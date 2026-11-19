use dap::{
    ExceptionBreakMode, ExceptionDetails, ExceptionInfoResponse, StoppedEvent, StoppedEventReason,
};
use gpui::{BackgroundExecutor, TestAppContext};

use crate::{
    session::running::exception_banner::{ExceptionBanner, ExceptionNode},
    tests::variable_pins::{
        Harness, NETCOREDBG_CAPABILITIES, NETCOREDBG_LOCALS, NETCOREDBG_TREE, Options, Program,
        SHARPDBG_CAPABILITIES, SHARPDBG_LOCALS, SHARPDBG_TREE, THREAD, capabilities, start,
        start_with_event, stopped,
    },
};
use dap::messages::Events;
use gpui::Entity;

// Real: `exceptionInfo` answers and `stopped` events at the exception stops of the DebugVarsApp console
// app, with both adapters. The sharpdbg `at-breakpoint` answer is what SharpDbg sends at a stop that is
// not an exception. Sources: /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W6b/SOURCES.txt
const SHARPDBG_EXCEPTION_INFO: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.exceptionInfo-second.json");
const NETCOREDBG_EXCEPTION_INFO: &str =
    include_str!("../../fixtures/w6b/dap.netcoredbg.exceptionInfo-second.json");
const SHARPDBG_EXCEPTION_INFO_AT_BREAKPOINT: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.exceptionInfo-at-breakpoint.json");
const SHARPDBG_EXCEPTION_INFO_FIRST_CHANCE: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.exceptionInfo-first-chance.json");
const SHARPDBG_STOPPED: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.stopped-exception-event.json");
const NETCOREDBG_STOPPED: &str =
    include_str!("../../fixtures/w6b/dap.netcoredbg.stopped-exception-event.json");

fn body<T: serde::de::DeserializeOwned>(fixture: &str) -> T {
    let value: serde_json::Value = serde_json::from_str(fixture).expect("fixture");
    serde_json::from_value(value["body"].clone()).expect("fixture body")
}

fn exception_info(fixture: &str) -> ExceptionInfoResponse {
    body(fixture)
}

fn stopped_event(fixture: &str) -> StoppedEvent {
    body(fixture)
}

fn sharpdbg_options(supports_exception_info: bool) -> Options {
    let mut capabilities = capabilities(SHARPDBG_CAPABILITIES);
    capabilities.supports_exception_info_request = Some(supports_exception_info);
    Options {
        capabilities,
        ..Default::default()
    }
}

fn banner(harness: &mut Harness) -> Entity<ExceptionBanner> {
    harness
        .running_state
        .read_with(&harness.cx, |state, _| state.exception_banner().clone())
}

fn visible_text(harness: &mut Harness) -> Option<String> {
    let banner = banner(harness);
    banner.read_with(&harness.cx, |banner, cx| banner.visible_text(cx))
}

fn program_with(answers: Vec<Result<ExceptionInfoResponse, String>>) -> Program {
    let mut program = Program::from_fixtures(SHARPDBG_TREE, SHARPDBG_LOCALS);
    program.exception_info = answers;
    program
}

async fn stop(harness: &mut Harness, reason: StoppedEventReason) {
    harness
        .client
        .fake_event(Events::Stopped(stopped(reason, THREAD)))
        .await;
    harness.cx.run_until_parked();
}

#[gpui::test]
async fn exception_info_is_requested_after_an_exception_stop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let event = stopped_event(SHARPDBG_STOPPED);
    let thread_id = event.thread_id.unwrap();
    let mut harness = start_with_event(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        event,
    )
    .await;

    let text = visible_text(&mut harness).expect("banner is visible");
    assert_eq!(
        text,
        "System.InvalidOperationException: outer problem\n\
         Caused by System.ArgumentException: inner problem (Parameter 'quantity')"
    );
    assert_eq!(
        harness.program.lock().unwrap().exception_info_requests,
        vec![thread_id]
    );
}

#[gpui::test]
async fn exception_info_uses_netcoredbg_shape(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let event = stopped_event(NETCOREDBG_STOPPED);
    assert!(
        event.text.is_some(),
        "netcoredbg describes the stop in `text`"
    );
    let mut harness = start_with_event(
        executor,
        cx,
        {
            let mut program = Program::from_fixtures(NETCOREDBG_TREE, NETCOREDBG_LOCALS);
            program.exception_info = vec![Ok(exception_info(NETCOREDBG_EXCEPTION_INFO))];
            program
        },
        Options {
            capabilities: capabilities(NETCOREDBG_CAPABILITIES),
            ..Default::default()
        },
        event,
    )
    .await;

    assert_eq!(
        visible_text(&mut harness).expect("banner is visible"),
        "System.InvalidOperationException: outer problem\n\
         Caused by System.ArgumentException: inner problem"
    );
}

#[gpui::test]
async fn exception_info_is_not_requested_for_other_stop_reasons(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        StoppedEventReason::Breakpoint,
    )
    .await;

    for reason in [
        StoppedEventReason::Step,
        StoppedEventReason::Pause,
        StoppedEventReason::Goto,
        StoppedEventReason::Entry,
        StoppedEventReason::Breakpoint,
    ] {
        stop(&mut harness, reason).await;
        assert_eq!(visible_text(&mut harness), None);
    }
    assert!(
        harness
            .program
            .lock()
            .unwrap()
            .exception_info_requests
            .is_empty()
    );
}

#[gpui::test]
async fn exception_info_is_not_requested_without_the_capability(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(false),
        StoppedEventReason::Exception,
    )
    .await;

    assert_eq!(visible_text(&mut harness), None);
    assert!(
        harness
            .program
            .lock()
            .unwrap()
            .exception_info_requests
            .is_empty()
    );
}

#[gpui::test]
async fn unparsable_or_failed_exception_info_shows_no_banner(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // The answer of SharpDbg at a stop that is not an exception cannot be read: its break mode is
    // `unknown`. That is why the request is only made right after an exception stop.
    let at_breakpoint: serde_json::Value =
        serde_json::from_str(SHARPDBG_EXCEPTION_INFO_AT_BREAKPOINT).unwrap();
    assert!(
        serde_json::from_value::<ExceptionInfoResponse>(at_breakpoint["body"].clone()).is_err()
    );

    // netcoredbg answers an error: `Failed command 'exceptionInfo' : 0x80004005`.
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Err(
            "Failed command 'exceptionInfo' : 0x80004005".into()
        )]),
        sharpdbg_options(true),
        StoppedEventReason::Exception,
    )
    .await;

    assert_eq!(visible_text(&mut harness), None);
    assert_eq!(
        harness
            .program
            .lock()
            .unwrap()
            .exception_info_requests
            .len(),
        1
    );
}

#[gpui::test]
async fn banner_disappears_on_continue_and_on_step(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![
            Ok(exception_info(SHARPDBG_EXCEPTION_INFO)),
            Ok(exception_info(SHARPDBG_EXCEPTION_INFO_FIRST_CHANCE)),
        ]),
        sharpdbg_options(true),
        StoppedEventReason::Exception,
    )
    .await;
    assert!(visible_text(&mut harness).is_some());

    harness
        .running_state
        .update(&mut harness.cx, |state, cx| state.continue_program(cx));
    harness.cx.run_until_parked();
    assert_eq!(visible_text(&mut harness), None, "after continue");

    stop(&mut harness, StoppedEventReason::Step).await;
    assert_eq!(visible_text(&mut harness), None, "after a step stop");

    stop(&mut harness, StoppedEventReason::Exception).await;
    let text = visible_text(&mut harness).expect("the next exception stop shows its exception");
    assert!(text.starts_with("System.ArgumentException"), "{text}");
}

#[gpui::test]
async fn banner_can_be_dismissed_and_returns_on_the_next_exception_stop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![
            Ok(exception_info(SHARPDBG_EXCEPTION_INFO)),
            Ok(exception_info(SHARPDBG_EXCEPTION_INFO)),
        ]),
        sharpdbg_options(true),
        StoppedEventReason::Exception,
    )
    .await;
    assert!(visible_text(&mut harness).is_some());

    let banner_entity = banner(&mut harness);
    banner_entity.update(&mut harness.cx, |banner, cx| banner.dismiss(cx));
    assert_eq!(visible_text(&mut harness), None);

    stop(&mut harness, StoppedEventReason::Exception).await;
    assert!(visible_text(&mut harness).is_some());
}

#[gpui::test]
async fn copy_details_writes_the_whole_exception_to_the_clipboard(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        StoppedEventReason::Exception,
    )
    .await;

    let banner_entity = banner(&mut harness);
    banner_entity.update(&mut harness.cx, |banner, cx| banner.copy_details(cx));

    let copied = harness
        .cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard text");
    assert_eq!(
        copied,
        "System.InvalidOperationException: outer problem\n\
         \x20  at DebugVarsApp.Program.ThrowCaught() in /Users/matheussantos/Projects/zed-dotnet-plan/fixtures/DebugVarsApp/Program.cs:line 69\n\
         \x20---> System.ArgumentException: inner problem (Parameter 'quantity')\n\
         \x20  at DebugVarsApp.Program.ThrowCaught() in /Users/matheussantos/Projects/zed-dotnet-plan/fixtures/DebugVarsApp/Program.cs:line 65"
    );
}

#[gpui::test]
async fn a_step_stop_right_after_an_exception_stop_leaves_no_banner(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        StoppedEventReason::Breakpoint,
    )
    .await;

    // The exception stop is followed by a step stop before the answer is handled.
    harness
        .client
        .fake_event(Events::Stopped(stopped(
            StoppedEventReason::Exception,
            THREAD,
        )))
        .await;
    harness
        .client
        .fake_event(Events::Stopped(stopped(StoppedEventReason::Step, THREAD)))
        .await;
    harness.cx.run_until_parked();

    assert_eq!(visible_text(&mut harness), None);
}

// `ExceptionNode`.

fn details(
    type_name: &str,
    message: Option<&str>,
    inner: Vec<ExceptionDetails>,
) -> ExceptionDetails {
    ExceptionDetails {
        message: message.map(Into::into),
        type_name: Some(type_name.rsplit('.').next().unwrap().to_string()),
        full_type_name: Some(type_name.into()),
        evaluate_name: None,
        stack_trace: None,
        inner_exception: (!inner.is_empty()).then_some(inner),
    }
}

fn response(
    exception_id: &str,
    description: Option<&str>,
    details: Option<ExceptionDetails>,
) -> ExceptionInfoResponse {
    ExceptionInfoResponse {
        exception_id: exception_id.into(),
        description: description.map(Into::into),
        break_mode: ExceptionBreakMode::Always,
        details,
    }
}

#[test]
fn from_response_without_details_falls_back_to_the_id_and_description() {
    // Synthetic.
    let node = ExceptionNode::from_response(&response(
        "CLR/System.IO.IOException",
        Some("disk is full"),
        None,
    ));

    assert_eq!(node.type_name, "System.IO.IOException");
    assert_eq!(node.message, "disk is full");
    assert!(node.inner.is_empty());
    assert_eq!(node.headline(), "System.IO.IOException: disk is full");
}

#[test]
fn from_response_strips_the_clr_prefix_only_from_the_id() {
    // Synthetic.
    let node = ExceptionNode::from_response(&response("System.Exception", None, None));
    assert_eq!(node.type_name, "System.Exception");
    assert_eq!(node.headline(), "System.Exception", "no message, no colon");
}

#[test]
fn from_response_prefers_the_full_type_name_then_the_short_one() {
    // Synthetic.
    let mut short_only = details("System.Exception", Some("m"), Vec::new());
    short_only.full_type_name = None;
    short_only.type_name = Some("Exception".into());
    let node = ExceptionNode::from_response(&response("CLR/Other", None, Some(short_only)));
    assert_eq!(node.type_name, "Exception");

    let full = details("System.Exception", Some("m"), Vec::new());
    let node = ExceptionNode::from_response(&response("CLR/Other", None, Some(full)));
    assert_eq!(node.type_name, "System.Exception");
}

#[test]
fn from_response_keeps_nested_inner_exceptions() {
    // Synthetic.
    let node = ExceptionNode::from_response(&response(
        "CLR/A",
        None,
        Some(details(
            "A",
            Some("a"),
            vec![details(
                "B",
                Some("b"),
                vec![details("C", Some("c"), Vec::new())],
            )],
        )),
    ));

    assert_eq!(node.inner.len(), 1);
    assert_eq!(node.inner[0].inner[0].headline(), "C: c");
    assert_eq!(node.copy_text(), "A: a\n ---> B: b\n ---> C: c");
}

#[test]
fn from_response_with_a_missing_message_uses_the_description_or_nothing() {
    // Synthetic.
    let with_description = ExceptionNode::from_response(&response(
        "CLR/A",
        Some("described"),
        Some(details("A", None, Vec::new())),
    ));
    assert_eq!(with_description.message, "described");

    let bare = ExceptionNode::from_response(&response(
        "CLR/A",
        None,
        Some(details("A", None, Vec::new())),
    ));
    assert_eq!(bare.message, "");
    assert_eq!(bare.headline(), "A");
}

#[test]
fn copy_text_trims_the_end_of_the_stack_trace() {
    // Synthetic.
    let mut node = details("A", Some("a"), Vec::new());
    node.stack_trace = Some("   at X\n\n".into());
    let node = ExceptionNode::from_response(&response("CLR/A", None, Some(node)));
    assert_eq!(node.copy_text(), "A: a\n   at X");
}

#[gpui::test]
async fn an_exception_stop_without_a_thread_id_does_not_ask_about_the_previous_thread(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // KNOWN PRODUCT BUG (TEST round 1, finding): this test fails on purpose. `ExceptionBanner::on_stopped`
    // uses `Session::last_stopped_thread`, which `handle_stopped_event` only updates when the event has a
    // thread id, so an exception stop without one requests `exceptionInfo` for the thread of the previous
    // stop. Neither adapter in use omits the thread id, so the severity is low.
    let harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        StoppedEventReason::Breakpoint,
    )
    .await;

    // DAP allows a `stopped` event without a thread id. `Session::last_stopped_thread` then still holds
    // the thread of the previous stop, so asking about it describes the wrong thread.
    let mut event = stopped(StoppedEventReason::Exception, THREAD);
    event.thread_id = None;
    harness.client.fake_event(Events::Stopped(event)).await;
    harness.cx.run_until_parked();

    assert!(
        harness
            .program
            .lock()
            .unwrap()
            .exception_info_requests
            .is_empty(),
        "exceptionInfo was requested for a stale thread"
    );
}

#[gpui::test]
async fn an_exception_stop_on_another_thread_asks_about_that_thread(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(exception_info(SHARPDBG_EXCEPTION_INFO))]),
        sharpdbg_options(true),
        StoppedEventReason::Breakpoint,
    )
    .await;

    harness
        .client
        .fake_event(Events::Stopped(stopped(StoppedEventReason::Exception, 7)))
        .await;
    harness.cx.run_until_parked();

    assert_eq!(
        harness.program.lock().unwrap().exception_info_requests,
        vec![7]
    );
    assert!(visible_text(&mut harness).is_some());
}

#[gpui::test]
async fn a_second_exception_stop_replaces_the_first_banner(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let first = exception_info(SHARPDBG_EXCEPTION_INFO_FIRST_CHANCE);
    let second = exception_info(SHARPDBG_EXCEPTION_INFO);
    let mut harness = start(
        executor,
        cx,
        program_with(vec![Ok(first), Ok(second)]),
        sharpdbg_options(true),
        StoppedEventReason::Exception,
    )
    .await;
    let first_text = visible_text(&mut harness).expect("first banner");

    stop(&mut harness, StoppedEventReason::Exception).await;
    let second_text = visible_text(&mut harness).expect("second banner");

    assert_ne!(first_text, second_text);
    assert!(second_text.starts_with("System.InvalidOperationException: outer problem"));
}
