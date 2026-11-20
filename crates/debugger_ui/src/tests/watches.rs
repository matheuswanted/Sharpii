use dap::{
    EvaluateArgumentsContext, EvaluateResponse, StoppedEventReason, ThreadEvent, ThreadEventReason,
    VariablePresentationHint, VariablePresentationHintAttributes, messages::Events,
};
use gpui::{BackgroundExecutor, Focusable as _, TestAppContext};
use ui::SharedString;

use crate::{
    session::running::{
        variable_list::{AddWatch, RemoveWatch},
        watches::{EditWatchExpression, watches_key},
    },
    tests::variable_pins::{
        Harness, NETCOREDBG_CAPABILITIES, NETCOREDBG_LOCALS, NETCOREDBG_TREE, Options, Program,
        SHARPDBG_CAPABILITIES, SHARPDBG_LOCALS, SHARPDBG_TREE, THREAD, capabilities,
        evaluate_response, start, stopped,
    },
};

// Real: the `evaluate` answers of both adapters for good and failing watch expressions, captured by
// /Users/matheussantos/Projects/zed-dotnet-plan/design/proof/W6b/dap/w6b_probe.py (see SOURCES.txt there).
const SHARPDBG_EVALUATE: &str = include_str!("../../fixtures/w6b/dap.sharpdbg.evaluate.json");
const NETCOREDBG_EVALUATE: &str = include_str!("../../fixtures/w6b/dap.netcoredbg.evaluate.json");

fn evaluate_body(fixture: &str, label: &str) -> EvaluateResponse {
    let fixture: serde_json::Value = serde_json::from_str(fixture).expect("evaluate fixture");
    serde_json::from_value(fixture[label]["body"].clone()).expect("evaluate body")
}

fn evaluate_message(fixture: &str, label: &str) -> String {
    let fixture: serde_json::Value = serde_json::from_str(fixture).expect("evaluate fixture");
    fixture[label]["message"]
        .as_str()
        .expect("evaluate message")
        .to_string()
}

fn sharpdbg_program() -> Program {
    Program::from_fixtures(SHARPDBG_TREE, SHARPDBG_LOCALS)
}

fn options() -> Options {
    Options {
        capabilities: capabilities(SHARPDBG_CAPABILITIES),
        database: true,
        ..Default::default()
    }
}

async fn started(executor: BackgroundExecutor, cx: &mut TestAppContext) -> Harness {
    start(
        executor,
        cx,
        sharpdbg_program(),
        options(),
        StoppedEventReason::Breakpoint,
    )
    .await
}

impl Harness {
    fn add_watch(&mut self, expression: &str) {
        let expression = SharedString::from(expression.to_string());
        self.session.update(&mut self.cx, |session, cx| {
            session.add_watcher(expression, 1, cx).detach();
        });
        self.cx.run_until_parked();
    }

    fn watchers(&mut self) -> Vec<(String, String, Option<String>)> {
        let list = self.list();
        list.read_with(&self.cx, |list, _| list.watcher_rows())
    }

    fn stored_watches(&mut self) -> Option<Vec<String>> {
        let workspace_id = self.workspace_id();
        self.stored(watches_key(workspace_id))
            .map(|text| serde_json::from_str(&text).expect("stored watches are a JSON list"))
    }

    fn evaluations_of(&self, expression: &str) -> usize {
        self.program
            .lock()
            .unwrap()
            .evaluate_requests
            .iter()
            .filter(|(requested, _)| requested == expression)
            .count()
    }

    fn type_in_watch_input(&mut self, text: &str) {
        let list = self.list();
        let input = list.read_with(&self.cx, |list, _| list.watch_input().clone());
        input.update_in(&mut self.cx, |editor, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
            editor.set_text(text, window, cx);
        });
    }

    fn watch_input_is_focused(&mut self) -> bool {
        let list = self.list();
        let input = list.read_with(&self.cx, |list, _| list.watch_input().clone());
        self.cx
            .update(|window, cx| input.focus_handle(cx).is_focused(window))
    }

    fn type_in_watch_editor(&mut self, text: &str) {
        let list = self.list();
        list.update_in(&mut self.cx, |list, window, cx| {
            list.set_edited_watch_text(text, window, cx)
        });
    }

    /// A new stop in the same frame: the watches are evaluated again.
    async fn stop_again(&mut self) {
        self.client
            .fake_event(Events::Stopped(stopped(StoppedEventReason::Step, THREAD)))
            .await;
        self.cx.run_until_parked();
    }
}

#[gpui::test]
async fn watch_added_from_the_input_is_evaluated_and_persisted(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.program.lock().unwrap().evaluations.insert(
        "order.Id".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "good-watch")),
    );

    harness.type_in_watch_input("order.Id");
    harness.dispatch(&menu::Confirm);

    assert_eq!(
        harness.program.lock().unwrap().evaluate_requests,
        vec![(
            "order.Id".to_string(),
            Some(EvaluateArgumentsContext::Watch)
        )]
    );
    assert_eq!(
        harness.watchers(),
        vec![("order.Id".to_string(), "9".to_string(), None)]
    );
    assert_eq!(harness.stored_watches(), Some(vec!["order.Id".to_string()]));
    let list = harness.list();
    let input = list.read_with(&harness.cx, |list, _| list.watch_input().clone());
    assert_eq!(
        input.read_with(&harness.cx, |editor, cx| editor.text(cx)),
        ""
    );
}

#[gpui::test]
async fn watch_input_confirm_with_nothing_typed_adds_nothing_and_edits_nothing(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.add_watch("count");
    harness.select("count", 0);

    harness.type_in_watch_input("   ");
    harness.dispatch(&menu::Confirm);

    assert_eq!(harness.watchers().len(), 1);
    let list = harness.list();
    assert_eq!(
        list.read_with(&harness.cx, |list, cx| list.edited_text(cx)),
        None
    );
    assert_eq!(harness.evaluations_of("count"), 1);
}

#[gpui::test]
async fn watch_added_from_a_row_and_through_the_session_are_persisted(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;

    harness.select("count", 0);
    harness.dispatch(&AddWatch);
    // The console adds watches through `Session::add_watcher`, as this does.
    harness.add_watch("order.Id");

    assert_eq!(
        harness.stored_watches(),
        Some(vec!["count".to_string(), "order.Id".to_string()])
    );
}

#[gpui::test]
async fn watch_rows_exist_before_their_answers_arrive(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;

    let order = harness.session.update(&mut harness.cx, |session, cx| {
        for expression in ["a", "b", "c"] {
            session.add_watcher(expression.into(), 1, cx).detach();
        }
        session
            .watchers()
            .iter()
            .map(|(expression, watcher)| (expression.to_string(), watcher.value.to_string()))
            .collect::<Vec<_>>()
    });

    assert_eq!(
        order,
        vec![
            ("a".to_string(), String::new()),
            ("b".to_string(), String::new()),
            ("c".to_string(), String::new()),
        ]
    );
}

#[gpui::test]
async fn watch_edit_replaces_the_expression_in_place(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    for expression in ["a", "b", "c"] {
        harness.add_watch(expression);
    }
    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".into(), "b".into(), "c".into()])
    );

    harness.select("b", 0);
    harness.dispatch(&EditWatchExpression);
    harness.type_in_watch_editor("order.Id");
    harness.dispatch(&menu::Confirm);

    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["a", "order.Id", "c"]);
    let watched: Vec<String> = harness.session.read_with(&harness.cx, |session, _| {
        session.watchers().keys().map(ToString::to_string).collect()
    });
    assert_eq!(watched, ["a", "order.Id", "c"]);
    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".into(), "order.Id".into(), "c".into()])
    );
    assert_eq!(harness.evaluations_of("order.Id"), 1);

    // Editing into an expression that is already watched leaves one row.
    harness.select("c", 0);
    harness.dispatch(&EditWatchExpression);
    harness.type_in_watch_editor("a");
    harness.dispatch(&menu::Confirm);
    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["a", "order.Id"]);
}

#[gpui::test]
async fn watch_remove_updates_the_store(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let mut harness = started(executor, cx).await;
    harness.add_watch("a");
    harness.add_watch("b");

    harness.select("a", 0);
    harness.dispatch(&RemoveWatch);

    assert_eq!(harness.stored_watches(), Some(vec!["b".to_string()]));
    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["b"]);
}

#[gpui::test]
async fn saved_watches_load_on_the_first_frame_in_saved_order(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            stored_watches: Some(vec!["a", "b", "c"]),
            ..options()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;

    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["a", "b", "c"]);
    for expression in ["a", "b", "c"] {
        assert_eq!(harness.evaluations_of(expression), 1, "{expression}");
    }
    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".to_string(), "b".to_string(), "c".to_string()]),
        "nothing different is written back"
    );
}

#[gpui::test]
async fn watch_added_after_the_saved_ones_is_appended(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            stored_watches: Some(vec!["a", "b"]),
            ..options()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.add_watch("c");

    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
    );
}

#[gpui::test]
async fn failed_watch_shows_the_error_not_the_old_value_sharpdbg(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.program.lock().unwrap().evaluations.insert(
        "order.Nope".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "good-watch")),
    );
    harness.add_watch("order.Nope");
    assert_eq!(
        harness.watchers(),
        vec![("order.Nope".to_string(), "9".to_string(), None)]
    );

    // The next frame answers with the real SharpDbg answer for a failed expression.
    harness.program.lock().unwrap().evaluations.insert(
        "order.Nope".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "bad-member-watch")),
    );
    harness.stop_again().await;

    let rows = harness.watchers();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "", "the old value is gone");
    assert!(
        rows[0]
            .2
            .as_deref()
            .is_some_and(|error| error
                .starts_with("error: 'Order' does not contain a definition for 'Nope'")),
        "{:?}",
        rows[0].2
    );
}

#[gpui::test]
async fn failed_watch_shows_the_error_not_the_old_value_netcoredbg(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        Program::from_fixtures(NETCOREDBG_TREE, NETCOREDBG_LOCALS),
        Options {
            capabilities: capabilities(NETCOREDBG_CAPABILITIES),
            database: true,
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.program.lock().unwrap().evaluations.insert(
        "order.Nope".to_string(),
        Ok(evaluate_body(NETCOREDBG_EVALUATE, "good-watch")),
    );
    harness.add_watch("order.Nope");
    assert_eq!(harness.watchers()[0].1, "9");

    // netcoredbg answers a failed expression with an error response.
    let message = evaluate_message(NETCOREDBG_EVALUATE, "bad-member-watch");
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("order.Nope".to_string(), Err(message));
    harness.stop_again().await;

    let rows = harness.watchers();
    assert_eq!(rows[0].1, "");
    assert!(
        rows[0]
            .2
            .as_deref()
            .is_some_and(|error| error.contains("does not exist in the current context")),
        "{:?}",
        rows[0].2
    );
}

#[gpui::test]
async fn failed_watch_recovers_when_the_expression_works_again(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.program.lock().unwrap().evaluations.insert(
        "x".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "bad-member-watch")),
    );
    harness.add_watch("x");
    assert!(harness.watchers()[0].2.is_some());

    harness.program.lock().unwrap().evaluations.insert(
        "x".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "good-watch")),
    );
    harness.stop_again().await;

    assert_eq!(
        harness.watchers(),
        vec![("x".to_string(), "9".to_string(), None)]
    );
}

#[gpui::test]
async fn successful_result_with_unknown_attribute_but_a_type_is_not_a_failure(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    // Synthetic: a value that carries an attribute `dap-types` does not know, next to a type.
    let mut response = evaluate_response("42", Some("int"));
    response.presentation_hint = Some(VariablePresentationHint {
        kind: None,
        attributes: Some(vec![VariablePresentationHintAttributes::Unknown]),
        visibility: None,
        lazy: None,
    });
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("x".to_string(), Ok(response));

    harness.add_watch("x");

    assert_eq!(
        harness.watchers(),
        vec![("x".to_string(), "42".to_string(), None)]
    );
}

#[gpui::test]
async fn removed_watch_is_not_brought_back_by_a_late_answer(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;

    harness.session.update(&mut harness.cx, |session, cx| {
        session.add_watcher("x".into(), 1, cx).detach();
        session.remove_watcher("x".into());
    });
    harness.cx.run_until_parked();

    assert!(harness.watchers().is_empty());
    assert!(
        harness
            .session
            .read_with(&harness.cx, |session, _| session.watchers().is_empty())
    );
}

#[gpui::test]
async fn watch_input_enter_does_not_edit_a_value(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.select("count", 0);
    harness.type_in_watch_input("count + 1");

    harness.dispatch(&menu::Confirm);

    let list = harness.list();
    assert_eq!(
        list.read_with(&harness.cx, |list, cx| list.edited_text(cx)),
        None
    );
    assert_eq!(
        harness.watchers(),
        vec![("count + 1".to_string(), "0".to_string(), None)]
    );
}

// Real: SharpDbg sends `thread exited` for a helper thread it never announced while it evaluates the
// first expression that fails. The event is copied from a capture of Zed talking to sharpdbg, see the
// `source` field of the fixture.
const SHARPDBG_THREAD_EXITED: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.thread-exited-during-failed-evaluate.json");

#[gpui::test]
async fn exit_of_a_thread_nobody_announced_does_not_take_focus_from_the_watch_input(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.type_in_watch_input("order.Nope");
    assert!(harness.watch_input_is_focused());

    let fixture: serde_json::Value =
        serde_json::from_str(SHARPDBG_THREAD_EXITED).expect("thread event fixture");
    let event: ThreadEvent =
        serde_json::from_value(fixture["event"]["body"].clone()).expect("thread event body");
    harness.client.fake_event(Events::Thread(event)).await;
    harness.cx.run_until_parked();

    assert!(
        harness.watch_input_is_focused(),
        "the watch input lost keyboard focus"
    );
}

#[gpui::test]
async fn exit_of_the_thread_the_adapter_listed_still_refreshes_the_frame(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.type_in_watch_input("order.Nope");
    assert!(harness.watch_input_is_focused());

    harness
        .client
        .fake_event(Events::Thread(ThreadEvent {
            reason: ThreadEventReason::Exited,
            thread_id: THREAD,
        }))
        .await;
    harness.cx.run_until_parked();

    assert!(
        !harness.watch_input_is_focused(),
        "a thread the session knows about was ignored"
    );
}

// The hover popup shows the error of `add_watcher` ("Could not add watch: ..."), as stock Zed does.
#[gpui::test]
async fn an_adapter_error_is_returned_to_the_caller_and_kept_as_the_failed_row(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let message = evaluate_message(NETCOREDBG_EVALUATE, "bad-member-watch");
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("order.Nope".to_string(), Err(message));

    let task = harness.session.update(&mut harness.cx, |session, cx| {
        session.add_watcher("order.Nope".into(), 1, cx)
    });
    harness.cx.run_until_parked();

    assert!(task.await.is_err());
    let rows = harness.watchers();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].2.is_some());
}

#[gpui::test]
async fn watch_edit_to_nothing_or_cancelled_keeps_the_watch(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.add_watch("a");
    harness.add_watch("b");

    harness.select("a", 0);
    harness.dispatch(&EditWatchExpression);
    harness.type_in_watch_editor("   ");
    harness.dispatch(&menu::Confirm);

    harness.select("b", 0);
    harness.dispatch(&EditWatchExpression);
    harness.type_in_watch_editor("zzz");
    harness.dispatch(&menu::Cancel);

    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["a", "b"]);
    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".to_string(), "b".to_string()])
    );
    assert_eq!(harness.evaluations_of("zzz"), 0);
}

#[gpui::test]
async fn watch_edited_to_the_same_expression_is_evaluated_again_and_stays(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.add_watch("a");
    harness.add_watch("b");

    harness.select("a", 0);
    harness.dispatch(&EditWatchExpression);
    harness.dispatch(&menu::Confirm);

    let expressions: Vec<String> = harness.watchers().into_iter().map(|row| row.0).collect();
    assert_eq!(expressions, ["a", "b"]);
    assert_eq!(harness.evaluations_of("a"), 2);
}

#[gpui::test]
async fn garbage_in_the_store_loads_as_no_pins_and_no_watches(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let workspace_id = harness.workspace_id();
    let weak_workspace = harness
        .workspace
        .update(&mut harness.cx, |multi, _, _| multi.workspace().downgrade())
        .unwrap();
    let kvp = harness
        .cx
        .update(|_, cx| db::kvp::KeyValueStore::global(cx));

    for garbage in [
        "",
        "nonsense",
        "{}",
        "[1, 2]",
        "{\"a\": 1}",
        "null",
        "[\"ok\", 3]",
    ] {
        kvp.write_kvp(
            crate::session::running::variable_pins::pins_key(workspace_id),
            garbage.to_string(),
        )
        .await
        .unwrap();
        kvp.write_kvp(watches_key(workspace_id), garbage.to_string())
            .await
            .unwrap();

        let pins = harness
            .cx
            .update(|_, cx| crate::session::running::variable_pins::load_pins(&weak_workspace, cx));
        assert!(
            pins.is_some_and(|pins| pins.is_empty()),
            "pins from {garbage:?}"
        );
        let watches = harness
            .cx
            .update(|_, cx| crate::session::running::watches::load_watches(&weak_workspace, cx));
        assert!(
            watches.iter().all(|watch| watch.as_ref() != "3"),
            "watches from {garbage:?}: {watches:?}"
        );
        assert!(watches.len() <= 1, "watches from {garbage:?}: {watches:?}");
    }
}

// TEST-stage additions (W6b round 2).

// `save_watches` writes with a foreground task, so back-to-back saves reach the store in the order they were made.
// Separate updates with no `run_until_parked` between them: each add changes the watch list, so each
// one writes the store, and the writes must land in the order they were made.
#[gpui::test(iterations = 50)]
async fn three_watches_added_back_to_back_reach_the_store_in_order(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    for expression in ["a", "b", "c"] {
        let expression = SharedString::from(expression.to_string());
        harness.session.update(&mut harness.cx, |session, cx| {
            session.add_watcher(expression, 1, cx).detach();
        });
    }
    harness.cx.run_until_parked();

    assert_eq!(
        harness.stored_watches(),
        Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
    );
}

// A pin write is a foreground task and the delete of `ClearPinnedVariables` is a background one:
// a pin made right before the action must not come back from the store.
#[gpui::test(iterations = 50)]
async fn clearing_pins_right_after_a_pin_leaves_the_store_empty(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.select("Name", 0);
    let list = harness.list();
    list.update(&mut harness.cx, |_, cx| {
        cx.dispatch_action(&crate::session::running::variable_pins::TogglePin)
    });
    harness
        .cx
        .dispatch_action(crate::session::running::variable_pins::ClearPinnedVariables);
    harness.cx.run_until_parked();

    let workspace_id = harness.workspace_id();
    assert_eq!(
        harness.stored(crate::session::running::variable_pins::pins_key(
            workspace_id
        )),
        None
    );
}

#[gpui::test]
async fn a_failing_watch_is_still_saved_and_comes_back_after_a_restart(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.program.lock().unwrap().evaluations.insert(
        "order.Nope".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "bad-member-watch")),
    );
    harness.add_watch("order.Nope");

    assert!(harness.watchers()[0].2.is_some());
    assert_eq!(
        harness.stored_watches(),
        Some(vec!["order.Nope".to_string()])
    );
}

#[gpui::test]
async fn adding_the_same_expression_twice_keeps_one_watch(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.type_in_watch_input("order.Id");
    harness.dispatch(&menu::Confirm);
    harness.type_in_watch_input("order.Id");
    harness.dispatch(&menu::Confirm);

    assert_eq!(harness.watchers().len(), 1);
    assert_eq!(harness.stored_watches(), Some(vec!["order.Id".to_string()]));
}

// Criterion 1 on watch rows: a watch with a DAP type shows it as the muted suffix.
#[gpui::test]
async fn a_watch_row_shows_the_type_of_its_value(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    harness.program.lock().unwrap().evaluations.insert(
        "order.Id".to_string(),
        Ok(evaluate_body(SHARPDBG_EVALUATE, "good-watch")),
    );
    harness.add_watch("order.Id");

    let row = harness.row("order.Id", 0);
    assert_eq!(row.1, "9");
    assert_eq!(row.2.as_deref(), Some(": int"));
}

// A thread that exits twice (known the first time, unknown the second) must not break anything.
#[gpui::test]
async fn a_thread_exit_reported_twice_is_handled(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    for _ in 0..2 {
        harness
            .client
            .fake_event(Events::Thread(ThreadEvent {
                reason: ThreadEventReason::Exited,
                thread_id: THREAD,
            }))
            .await;
        harness.cx.run_until_parked();
    }
    harness.add_watch("order.Id");
    assert_eq!(harness.watchers().len(), 1);
}

// R2: a failed watch while the program runs, and the colour of values.
// Real: the answer of sharpdbg to `evaluate` with the frame of an earlier stop, sent right after `continue`,
// captured by /Users/matheussantos/Projects/zed-dotnet-plan/design/proof/R2/dap/capture_running_eval.py
// (source in /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/R2/SOURCES.txt).
const STALE_FRAME: &str =
    include_str!("../../fixtures/r2/dap.sharpdbg.evaluate-stale-frame-after-continue.json");
// Real: `variable.special`, `status.error` and `text` of the theme files named in each fixture's `source`
// (Catppuccin Mocha from the owner's extension dir, One Dark from assets/themes/one/one.json).
const CATPPUCCIN_MOCHA: &str =
    include_str!("../../fixtures/r2/theme.catppuccin-mocha.value-colors.json");
const ONE_DARK: &str = include_str!("../../fixtures/r2/theme.one-dark.value-colors.json");

#[gpui::test]
async fn a_failed_watch_says_it_is_not_available_while_the_program_runs(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let message = evaluate_message(STALE_FRAME, "after_continue_same_frame");
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("count + 1".to_string(), Err(message.clone()));
    harness.add_watch("count + 1");
    assert_eq!(harness.row("count + 1", 0).1, message);

    harness
        .client
        .fake_event(Events::Continued(dap::ContinuedEvent {
            thread_id: THREAD,
            all_threads_continued: Some(true),
        }))
        .await;
    harness.cx.run_until_parked();

    assert_eq!(
        harness.row("count + 1", 0).1,
        crate::session::running::variable_list::WATCH_UNAVAILABLE_WHILE_RUNNING
    );
    assert_eq!(harness.watchers()[0].2, Some(message));
}

#[gpui::test]
async fn a_failed_watch_of_a_program_that_has_exited_does_not_say_it_is_running(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let message = evaluate_message(STALE_FRAME, "after_continue_same_frame");
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("count + 1".to_string(), Err(message));
    harness.add_watch("count + 1");

    harness
        .client
        .fake_event(Events::Thread(ThreadEvent {
            reason: ThreadEventReason::Exited,
            thread_id: THREAD,
        }))
        .await;
    harness.cx.run_until_parked();

    assert_eq!(
        harness.row("count + 1", 0).1,
        crate::session::running::variable_list::WATCH_UNAVAILABLE
    );
}

#[gpui::test]
async fn a_watch_that_was_unavailable_shows_its_value_at_the_next_stop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let message = evaluate_message(STALE_FRAME, "after_continue_same_frame");
    harness
        .program
        .lock()
        .unwrap()
        .evaluations
        .insert("count + 1".to_string(), Err(message));
    harness.add_watch("count + 1");
    harness
        .client
        .fake_event(Events::Continued(dap::ContinuedEvent {
            thread_id: THREAD,
            all_threads_continued: Some(true),
        }))
        .await;
    harness.cx.run_until_parked();
    harness.program.lock().unwrap().evaluations.insert(
        "count + 1".to_string(),
        Ok(evaluate_body(STALE_FRAME, "while_stopped")),
    );

    harness.stop_again().await;

    assert_eq!(harness.row("count + 1", 0).1, "3");
    assert_eq!(harness.watchers()[0].2, None);
}

fn theme_color(theme: &serde_json::Value, value: &serde_json::Value) -> gpui::Hsla {
    let hex = value
        .as_str()
        .expect("a hex colour")
        .trim_start_matches('#');
    let digits = u32::from_str_radix(hex, 16).expect("hex digits");
    match hex.len() {
        6 => gpui::rgb(digits).into(),
        8 => gpui::rgba(digits).into(),
        _ => panic!("unexpected colour in {}", theme["theme"]),
    }
}

#[test]
fn object_values_are_not_drawn_in_the_error_colour() {
    use crate::session::running::variable_list::not_the_error_color;
    let theme: serde_json::Value = serde_json::from_str(CATPPUCCIN_MOCHA).expect("theme fixture");
    let special = theme_color(&theme, &theme["syntax"]["variable.special"]);
    let error = theme_color(&theme, &theme["status.error"]);
    let text = theme_color(&theme, &theme["text"]);
    let string = theme_color(&theme, &theme["syntax"]["string"]);

    assert_eq!(special, error, "in this theme objects are the error red");
    assert_eq!(not_the_error_color(special, error, text), text);
    assert_eq!(not_the_error_color(string, error, text), string);
}

#[test]
fn a_theme_whose_special_colour_differs_from_error_keeps_it() {
    use crate::session::running::variable_list::not_the_error_color;
    let theme: serde_json::Value = serde_json::from_str(ONE_DARK).expect("theme fixture");
    let special = theme_color(&theme, &theme["syntax"]["variable.special"]);
    let error = theme_color(&theme, &theme["status.error"]);
    let text = theme_color(&theme, &theme["text"]);

    assert_ne!(special, error);
    assert_eq!(not_the_error_color(special, error, text), special);
}

// Synthetic: the active theme with `variable.special` set to `special`, or to the theme's own `error`
// colour when `None` (the Catppuccin situation). Returns `error` and `text`.
fn set_special_colour(
    harness: &mut Harness,
    special: Option<gpui::Hsla>,
) -> (gpui::Hsla, gpui::Hsla) {
    use theme::{ActiveTheme as _, GlobalTheme};
    harness.cx.update(|_, cx| {
        let mut theme = (**cx.theme()).clone();
        let error = theme.styles.status.error;
        theme.styles.syntax = theme::SyntaxTheme::merge(
            theme.styles.syntax.clone(),
            vec![(
                "variable.special".to_string(),
                gpui::HighlightStyle {
                    color: Some(special.unwrap_or(error)),
                    ..Default::default()
                },
            )],
        );
        let text = theme.styles.colors.text;
        GlobalTheme::update_theme(cx, std::sync::Arc::new(theme));
        (error, text)
    })
}

#[gpui::test]
async fn an_object_value_row_is_not_drawn_in_the_error_colour(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let (error, text) = set_special_colour(&mut harness, None);
    let list = harness.list();

    let color = list.update(&mut harness.cx, |list, cx| {
        list.value_color_of("{DebugVarsApp.Person}", cx)
    });

    assert_ne!(color, Some(error));
    assert_eq!(color, Some(text));
}

#[gpui::test]
async fn an_object_value_row_keeps_its_colour_when_the_theme_does_not_clash(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = started(executor, cx).await;
    let special = gpui::hsla(0.6, 0.5, 0.5, 1.0);
    let (error, _) = set_special_colour(&mut harness, Some(special));
    assert_ne!(special, error);
    let list = harness.list();

    let color = list.update(&mut harness.cx, |list, cx| {
        list.value_color_of("{DebugVarsApp.Person}", cx)
    });

    assert_eq!(color, Some(special));
}
