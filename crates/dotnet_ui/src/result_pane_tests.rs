//! R5: the result pane (a read-only tab of the real terminal panel), the code lens and the Tests
//! panel sharing one run engine, the marks on the lenses, and the failed assertions at their lines.
//! The projects are SYNTHETIC or the real target's unit tests, the output of `dotnet test` is REAL
//! (`zed-dotnet-plan/design/fixtures/R5/SOURCES.txt`).

use std::{cell::Cell, rc::Rc};

use dotnet::TestLocation;
use editor::Editor;
use editor::{CodeLensDecoration, CodeLensDecorationRequest};
use language::{Buffer, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use pretty_assertions::assert_eq;
use terminal::Event as TerminalEvent;

use super::*;
use crate::{test_marks, test_problems::TEST_SERVER_ID};

// Real: Roslyn LS 5.14 answers for the target's PhoneNumberUtilsTest.cs (documentSymbol and the
// tests code lenses) and the file itself. Source: zed-dotnet-plan/design/fixtures/W1.
const LENS_SOURCE: &str = include_str!("../fixtures/PhoneNumberUtilsTest.cs");
const PHONE_SYMBOLS: &str = include_str!("../../dotnet/fixtures/symbols.PhoneNumberUtilsTest.json");
const PHONE_LENSES: &str = include_str!("../../dotnet/fixtures/codelens.PhoneNumberUtilsTest.json");
// SYNTHETIC project (xunit 2.9.3), real run: zed-dotnet-plan/design/fixtures/R5.
const DATA_ROWS_LIST: &str = include_str!("../../dotnet/fixtures/list-tests.DataRows.stdout.txt");
const DATA_ROWS_TRX: &str = include_str!("../../dotnet/fixtures/run.datarows-Xunit.trx");
const SINGLE_STREAM: &str = include_str!("../../dotnet/fixtures/run.single-Xunit.stdout.txt");

const LENS_FILE: &str = path!("/root/tests/Tests/Utils/PhoneNumberUtilsTest.cs");
const IDEMPOTENT: &str = "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue";

fn idempotent_key() -> TestRowKey {
    TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: format!("{PHONE_CLASS}.{IDEMPOTENT}"),
    }
}

fn lens_tree() -> serde_json::Value {
    json!({
        "App.slnx": SOLUTION,
        "src": { "Lib": { "Lib.csproj": LIBRARY } },
        "tests": { "Tests": {
            "Tests.csproj": TEST_PROJECT,
            "Utils": { "PhoneNumberUtilsTest.cs": LENS_SOURCE },
        } },
        "Other": { "Other.csproj": TEST_PROJECT, "Loose.cs": LENS_SOURCE },
    })
}

/// A workspace with the panel, the real terminal panel and the target's test file open with a
/// language server that answers `documentSymbol` like Roslyn did.
struct Lens {
    harness: Harness,
    buffer: Entity<Buffer>,
    _lsp_handle: Box<dyn std::any::Any>,
}

async fn lens_setup<'a>(
    cx: &'a mut TestAppContext,
    scripts: Vec<Script>,
    open: &str,
) -> (Lens, &'a mut VisualTestContext) {
    let (harness, cx) = setup_with(cx, Setup::new(scripts).tree(lens_tree())).await;
    let registry = harness
        .project
        .read_with(cx, |project, _| project.languages().clone());
    registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        },
        None,
    )));
    let mut servers = registry.register_fake_lsp(
        "CSharp",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                document_symbol_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            initializer: Some(Box::new(|server| {
                server.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(
                    move |_, _| async move {
                        let nested: Vec<lsp::DocumentSymbol> = serde_json::from_str(PHONE_SYMBOLS)?;
                        Ok(Some(lsp::DocumentSymbolResponse::Nested(nested)))
                    },
                );
            })),
            ..FakeLspAdapter::default()
        },
    );
    let (buffer, handle) = harness
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(Path::new(path!("/root")).join(open), cx)
        })
        .await
        .expect("the file opens");
    servers.next().await;
    cx.run_until_parked();
    (
        Lens {
            harness,
            buffer,
            _lsp_handle: Box::new(handle),
        },
        cx,
    )
}

/// The `arguments` and the position of the `nth` lens with `title` in the real answer.
fn lens_of(title: &str, nth: usize) -> (Vec<serde_json::Value>, text::PointUtf16) {
    let lenses: serde_json::Value = serde_json::from_str(PHONE_LENSES).expect("JSON");
    let lens = lenses
        .as_array()
        .and_then(|lenses| {
            lenses
                .iter()
                .filter(|lens| lens["command"]["title"] == title)
                .nth(nth)
        })
        .expect("the fixture has the lens");
    let arguments = lens["command"]["arguments"]
        .as_array()
        .cloned()
        .expect("arguments");
    let start = &lens["range"]["start"];
    (
        arguments,
        text::PointUtf16::new(
            start["line"].as_u64().expect("line") as u32,
            start["character"].as_u64().expect("character") as u32,
        ),
    )
}

impl Lens {
    fn click(&self, title: &str, nth: usize, cx: &mut VisualTestContext) {
        let (arguments, point) = lens_of(title, nth);
        self.click_at(&arguments, point, cx);
    }

    fn click_at(
        &self,
        arguments: &[serde_json::Value],
        point: text::PointUtf16,
        cx: &mut VisualTestContext,
    ) {
        let position = self
            .buffer
            .read_with(cx, |buffer, _| buffer.anchor_before(point));
        let request = editor::ClientCommandRequest {
            command: "dotnet.test.run",
            arguments,
            buffer: self.buffer.clone(),
            position,
            workspace: self.harness.workspace.clone(),
        };
        assert!(
            cx.update(|window, cx| crate::test_lens::handle_client_command(&request, window, cx))
        );
        cx.run_until_parked();
    }

    /// What the lens `title` (number `nth`) draws before its title now.
    fn decoration(
        &self,
        title: &str,
        nth: usize,
        cx: &mut VisualTestContext,
    ) -> Option<CodeLensDecoration> {
        let (arguments, point) = lens_of(title, nth);
        let position = self
            .buffer
            .read_with(cx, |buffer, _| buffer.anchor_before(point));
        cx.update(|_, cx| {
            let request = CodeLensDecorationRequest {
                command: "dotnet.test.run",
                arguments: &arguments,
                buffer: &self.buffer,
                position,
            };
            test_marks::decorate(&request, cx)
        })
    }
}

fn icon_of(decoration: Option<CodeLensDecoration>) -> Option<IconName> {
    decoration.map(|decoration| decoration.icon)
}

fn only_runs(harness: &Harness) -> Vec<DotnetInvocation> {
    runs_of(harness)
}

fn terminal_panel_items(harness: &Harness, cx: &mut VisualTestContext) -> Vec<String> {
    harness.workspace.update_in(cx, |workspace, _, cx| {
        let panel = workspace
            .panel::<TerminalPanel>(cx)
            .expect("a terminal panel");
        panel
            .read(cx)
            .panes()
            .into_iter()
            .flat_map(|pane| pane.read(cx).items())
            .map(|item| item.tab_content_text(0, cx).to_string())
            .collect()
    })
}

fn bottom_dock_open(harness: &Harness, cx: &mut VisualTestContext) -> bool {
    harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace.bottom_dock().read(cx).is_open()
    })
}

fn center_terminal_tabs(harness: &Harness, cx: &mut VisualTestContext) -> usize {
    harness.workspace.update_in(cx, |workspace, _, cx| {
        workspace
            .panes()
            .iter()
            .flat_map(|pane| pane.read(cx).items_of_type::<terminal_view::TerminalView>())
            .count()
    })
}

/// A run that prints no progress line and is held until released: the tests it marks stay running.
fn held_run(trx: &str) -> (Script, oneshot::Sender<()>) {
    Script::printing(
        "Test run for /w/Tests.dll (.NETCoreApp,Version=v11.0)\nA total of 1 test files matched the specified pattern.",
    )
    .with_trx(trx)
    .until_released()
}

// ---- criterion 1: the output of a test is readable, and a test that has not run says so ----

// BUG-2: the old Output tab said `This test wrote no output.` for a test that had not run.
#[gpui::test]
async fn a_test_that_has_not_run_does_not_say_it_wrote_no_output(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    let text = transcript(&harness, &idempotent_key(), cx);
    assert!(text.starts_with("NOT RUN  "), "{text}");
    assert!(text.contains("has not run in this session"), "{text}");
    assert!(!text.contains("no output"), "{text}");
}

// BUG-3: `launch_run` dropped the log of the project when the next run was asked for, so the
// output of the run that just ended vanished and the Output button went grey while it built.
#[gpui::test]
async fn the_run_output_stays_while_the_next_run_builds(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    let first_command = harness.panel.read_with(cx, |panel, _| {
        panel
            .log_of(TEST_PROJECT_PATH)
            .expect("a log")
            .command
            .clone()
    });
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(RunRequest::Row(phone_class()), false, window, cx);
        let log = panel
            .log_of(TEST_PROJECT_PATH)
            .expect("the first run's log is still there");
        assert_eq!(log.command, first_command);
        assert!(!log.lines.is_empty());
        assert!(panel.output_project().is_some());
    });
}

// BUG-4: the output of a run started from a lens is readable in the pane.
#[gpui::test]
async fn the_output_of_a_lens_run_is_readable_in_the_pane(cx: &mut TestAppContext) {
    let (run, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![run, Script::printing(UNIT_LIST)],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    cx.executor().advance_clock(OUTPUT_FLUSH_INTERVAL);
    cx.run_until_parked();
    let shown = pane_text(&lens.harness, cx).expect("the pane opened without the panel");
    assert!(shown.starts_with("$ dotnet test "), "{shown}");
    assert!(
        shown.contains(&format!("FullyQualifiedName={PHONE_CLASS}.{IDEMPOTENT}")),
        "{shown}"
    );
    assert!(shown.contains("Passed "), "the lines of the run: {shown}");
    release.send(()).ok();
    cx.run_until_parked();
}

// ---- criterion 2: one terminal-like result pane ----

#[gpui::test]
async fn selecting_a_row_shows_its_transcript_in_the_terminal_tab(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let key = demo_method("Fails_WithExpectedActual");
    select(&harness, &key, cx);
    let shown = pane_text(&harness, cx).expect("the run opened the pane");
    let expected = transcript(&harness, &key, cx);
    assert_eq!(
        shown.trim_end(),
        expected.trim_end(),
        "the terminal holds the transcript; every line starts in column 0"
    );
    assert!(shown.starts_with("FAILED  Demo.Tests.SampleTests.Fails_WithExpectedActual"));
    assert_eq!(
        terminal_panel_items(&harness, cx),
        ["Test: Fails_WithExpectedActual"],
        "the tab is in the terminal panel, titled by the test"
    );
    assert_eq!(center_terminal_tabs(&harness, cx), 0, "not in the centre");
}

#[gpui::test]
async fn the_pane_follows_the_selection_until_it_is_pinned_and_again_after_unpinning(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let first = demo_method("Fails_WithExpectedActual");
    let second = demo_method("Passes_AndWritesOutput");
    select(&harness, &first, cx);
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.toggle_pin(window, cx));
    select(&harness, &second, cx);
    let shown = pane_text(&harness, cx).expect("the pane");
    assert!(
        shown.starts_with("FAILED  "),
        "the pinned test stays: {shown}"
    );
    assert_eq!(
        terminal_panel_items(&harness, cx),
        ["Test: Fails_WithExpectedActual (pinned)"]
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.toggle_pin(window, cx));
    let shown = pane_text(&harness, cx).expect("the pane");
    assert!(
        shown.starts_with("PASSED  "),
        "unpinned it follows the selection: {shown}"
    );
    assert_eq!(
        terminal_panel_items(&harness, cx),
        ["Test: Passes_AndWritesOutput"]
    );
}

#[gpui::test]
async fn a_run_opens_the_pane_with_the_live_output_then_shows_the_result_and_selects_the_row(
    cx: &mut TestAppContext,
) {
    let (run, release) = held_run(PHONE_TRX);
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    assert!(!bottom_dock_open(&harness, cx));
    harness.run_selection(&idempotent_key(), false, cx);
    cx.executor().advance_clock(OUTPUT_FLUSH_INTERVAL);
    cx.run_until_parked();
    assert!(bottom_dock_open(&harness, cx), "a run opens the dock");
    let live = pane_text(&harness, cx).expect("the pane");
    assert!(live.starts_with("$ dotnet test "), "{live}");
    assert_eq!(terminal_panel_items(&harness, cx), ["Run: Tests"]);
    release.send(()).ok();
    cx.run_until_parked();
    let result = pane_text(&harness, cx).expect("the pane");
    assert!(
        result.starts_with(&format!("PASSED  {PHONE_CLASS}.{IDEMPOTENT}")),
        "{result}"
    );
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.selected,
            Some(idempotent_key()),
            "the row of the run is selected"
        );
    });
}

#[gpui::test]
async fn a_pinned_target_is_not_replaced_by_a_run(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.toggle_pin(window, cx));
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.run_all(cx);
    let shown = pane_text(&harness, cx).expect("the pane");
    assert!(
        shown.starts_with("PASSED  Demo.Tests.SampleTests.Passes_AndWritesOutput"),
        "{shown}"
    );
}

#[gpui::test]
async fn the_dock_is_opened_only_when_closed(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    assert!(bottom_dock_open(&harness, cx));
    harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<TerminalPanel>(window, cx)
    });
    assert!(!bottom_dock_open(&harness, cx));
    select(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    assert!(
        !bottom_dock_open(&harness, cx),
        "selection alone never opens the dock"
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.open_result(false, window, cx));
    cx.run_until_parked();
    assert!(bottom_dock_open(&harness, cx), "Open Result opens it");
}

#[gpui::test]
async fn selection_alone_never_opens_the_pane(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    select(&harness, &project_key(), cx);
    harness
        .panel
        .read_with(cx, |panel, _| assert!(panel.result.is_none()));
    assert!(!bottom_dock_open(&harness, cx));
    assert!(terminal_panel_items(&harness, cx).is_empty());
}

#[gpui::test]
async fn the_panel_has_no_details_area(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    for selector in [
        "details-header",
        "details-diff",
        "details-splitter",
        "detail-row-0",
    ] {
        assert!(cx.debug_bounds(selector).is_none(), "{selector}");
    }
    assert!(cx.debug_bounds("pin").is_some() && cx.debug_bounds("result").is_some());
}

#[gpui::test]
async fn without_a_terminal_panel_nothing_opens_and_a_toast_says_so(cx: &mut TestAppContext) {
    let mut setup = Setup::new(vec![
        Script::printing(UNIT_LIST),
        Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
        Script::printing(UNIT_LIST),
    ]);
    setup.with_terminal_panel = false;
    let (harness, cx) = setup_with(cx, setup).await;
    harness.open_panel(cx);
    harness.run_selection(&phone_class(), false, cx);
    harness
        .panel
        .read_with(cx, |panel, _| assert!(panel.result.is_none()));
    assert_eq!(center_terminal_tabs(&harness, cx), 0);
    assert!(crate::test_support::toast_shown(
        &harness.workspace,
        &NotificationId::unique::<crate::result_pane::ResultPaneMissing>(),
        cx
    ));
}

#[gpui::test]
async fn opening_the_result_adds_the_tab_before_the_dock_so_no_shell_is_spawned(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![Script::printing(UNIT_LIST), Script::printing(UNIT_LIST)],
    )
    .await;
    assert!(terminal_panel_items(&harness, cx).is_empty());
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.open_result(false, window, cx));
    cx.run_until_parked();
    assert!(bottom_dock_open(&harness, cx));
    let items = terminal_panel_items(&harness, cx);
    assert_eq!(items.len(), 1, "only the result tab, no shell: {items:?}");
}

#[gpui::test]
async fn closing_the_tab_then_running_again_opens_a_new_one(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.workspace.update_in(cx, |workspace, window, cx| {
        let panel = workspace
            .panel::<TerminalPanel>(cx)
            .expect("a terminal panel");
        let pane = panel
            .read(cx)
            .panes()
            .into_iter()
            .next()
            .expect("a pane")
            .clone();
        pane.update(cx, |pane, cx| {
            let item = pane.items().next().expect("the result tab").item_id();
            pane.remove_item(item, false, false, window, cx);
        });
    });
    cx.run_until_parked();
    assert!(terminal_panel_items(&harness, cx).is_empty());
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.run_all(cx);
    assert_eq!(terminal_panel_items(&harness, cx).len(), 1);
}

#[gpui::test]
async fn a_run_started_inside_a_workspace_update_opens_the_pane_without_a_double_update(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.workspace.update_in(cx, |workspace, window, cx| {
        run_project_tests(
            workspace,
            &[TEST_PROJECT_PATH.to_string()],
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(terminal_panel_items(&harness, cx).len(), 1);
}

#[gpui::test]
async fn output_lines_are_appended_not_rewritten_and_batched_into_one_write_per_flush(
    cx: &mut TestAppContext,
) {
    let lines: Vec<String> = (0..1000)
        .map(|number| format!("output line {number}"))
        .collect();
    let (run, release) = Script {
        lines,
        ..Script::default()
    }
    .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), false, cx);
    let terminal = harness
        .panel
        .read_with(cx, |panel, _| {
            panel.result.as_ref().map(|pane| pane.terminal().clone())
        })
        .expect("the pane opened with the run");
    let replaced = Rc::new(Cell::new(0usize));
    let wrote = Rc::new(Cell::new(0usize));
    cx.update(|_, cx| {
        let replaced = replaced.clone();
        let wrote = wrote.clone();
        cx.subscribe(&terminal, move |_, event: &TerminalEvent, _| match event {
            TerminalEvent::OutputReplaced => replaced.set(replaced.get() + 1),
            TerminalEvent::Wakeup => wrote.set(wrote.get() + 1),
            _ => {}
        })
        .detach();
    });
    let notifies = Rc::new(Cell::new(0usize));
    {
        let notifies = notifies.clone();
        cx.update(|_, cx| {
            cx.observe(&harness.panel, move |_, _| notifies.set(notifies.get() + 1))
                .detach();
        });
    }
    // Nothing has flushed yet: a thousand lines inside one interval are not a thousand redraws.
    harness.panel.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(notifies.get() <= 2, "{} notifies", notifies.get());
    cx.executor().advance_clock(OUTPUT_FLUSH_INTERVAL);
    cx.run_until_parked();
    let shown = pane_text(&harness, cx).expect("the pane");
    assert!(
        shown.contains("output line 999"),
        "the lines are in the pane"
    );
    assert_eq!(replaced.get(), 0, "appended, not rewritten");
    assert!(wrote.get() <= 2, "one write for the flush: {}", wrote.get());
    release.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn every_change_to_the_tree_is_in_the_next_render_and_nothing_else_rebuilds_it(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = demo_after_a_run(cx).await;
    let check = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.panel.update(cx, |panel, cx| {
            panel.ensure_rows(cx);
            assert_eq!(panel.rows, panel.visible_rows(cx));
        });
    };
    check(&harness, cx);
    let built = |harness: &Harness, cx: &VisualTestContext| {
        harness.panel.read_with(cx, |panel, _| panel.rows_built)
    };
    harness.panel.update(cx, |panel, cx| {
        panel.toggle(&project_key_of(DEMO_PROJECT_PATH), cx);
    });
    check(&harness, cx);
    harness.panel.update(cx, |panel, cx| {
        panel.toggle(&project_key_of(DEMO_PROJECT_PATH), cx);
    });
    check(&harness, cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_all(&CollapseAll, window, cx)
    });
    check(&harness, cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.toggle_failed_only(&ToggleFailedOnly, window, cx)
    });
    check(&harness, cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.toggle_failed_only(&ToggleFailedOnly, window, cx)
    });
    harness.panel.update(cx, |panel, cx| {
        panel.filter_editor.update(cx, |editor, _| {
            let _ = editor;
        });
        panel.changed(cx);
    });
    check(&harness, cx);
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.run_all(cx);
    check(&harness, cx);
    let before = built(&harness, cx);
    for key in [
        demo_method("Slow_Test"),
        demo_class(),
        demo_method("Skipped_Test"),
    ] {
        select(&harness, &key, cx);
        check(&harness, cx);
    }
    assert_eq!(
        built(&harness, cx),
        before,
        "selection alone rebuilds nothing"
    );
}

#[gpui::test]
async fn a_run_over_a_big_tree_rebuilds_rows_at_most_twenty_times_a_second(
    cx: &mut TestAppContext,
) {
    // SYNTHETIC: 3,490 tests in one class per hundred, the shape of `--list-tests`, and a progress
    // line for each of 10,000 results.
    let mut list = String::from("The following Tests are available:\n");
    let names: Vec<String> = (0..3490)
        .map(|number| format!("Big.Ns{}.Class{}.Test{number}", number % 7, number % 35))
        .collect();
    for name in &names {
        list.push_str(&format!("    {name}\n"));
    }
    let mut lines = vec!["Test run for /w/Big.dll (.NETCoreApp,Version=v11.0)".to_string()];
    for number in 0..10_000 {
        lines.push(format!("  Passed {} [1 ms]", names[number % names.len()]));
    }
    let (run, release) = Script {
        lines,
        ..Script::default()
    }
    .until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![Script::printing(&list), run, Script::printing(&list)],
    )
    .await;
    harness.panel.update(cx, |panel, cx| {
        panel.expanded.insert(project_key());
        panel.changed(cx);
    });
    harness.run_selection(&project_key(), false, cx);
    let start = harness.panel.update(cx, |panel, cx| {
        panel.ensure_rows(cx);
        panel.rows_built
    });
    for _ in 0..20 {
        cx.executor().advance_clock(OUTPUT_FLUSH_INTERVAL);
        cx.run_until_parked();
        harness.panel.update(cx, |panel, cx| panel.ensure_rows(cx));
    }
    let built = harness
        .panel
        .read_with(cx, |panel, _| panel.rows_built - start);
    assert!(built <= 20, "{built} rebuilds in a simulated second");
    release.send(()).ok();
    cx.run_until_parked();
}

// ---- criterion 2: the transcript of a one-test run, a theory the list did not enumerate ----

const SINGLE_TRX: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010"><Results>
<UnitTestResult testName="Probe.DataRowTests.Console_Only_Passes" outcome="Passed" duration="00:00:00.0010000" startTime="2026-11-21T00:10:00.0000000-03:00" /></Results></TestRun>"#;

#[gpui::test]
async fn a_one_test_run_shows_its_console_lines(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(DATA_ROWS_LIST),
            Script::printing(SINGLE_STREAM).with_trx(SINGLE_TRX),
            Script::printing(DATA_ROWS_LIST),
        ],
    )
    .await;
    let key = TestRowKey::Node {
        project: TEST_PROJECT_PATH.to_string(),
        kind: NodeKind::Method,
        qualified_name: "Probe.DataRowTests.Console_Only_Passes".to_string(),
    };
    harness.panel.update_in(cx, |panel, window, cx| {
        let target = TestTarget::Method {
            fully_qualified_name: "Probe.DataRowTests.Console_Only_Passes".to_string(),
        };
        panel.start_run(
            RunRequest::Target {
                project: TEST_PROJECT_PATH.to_string(),
                target,
            },
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let text = transcript(&harness, &key, cx);
    assert!(
        text.contains(
            "\nRun output (only this test ran)\nconsole line of the only test\nsecond console line\n"
        ),
        "{text}"
    );
    assert!(!text.contains("Nothing was captured"));
}

#[gpui::test]
async fn a_many_test_run_attributes_no_console_line_to_a_test(cx: &mut TestAppContext) {
    let (demo, cx) = demo_after_a_run(cx).await;
    let slow = transcript(&demo, &demo_method("Slow_Test"), cx);
    assert!(
        slow.contains("Nothing was captured for this test."),
        "{slow}"
    );
    assert!(!slow.contains("Run output"));
}

#[gpui::test]
async fn a_theory_the_list_did_not_enumerate_ends_with_its_result_and_its_data_rows_in_the_pane(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(DATA_ROWS_LIST),
            Script::printing(SINGLE_STREAM)
                .with_trx(DATA_ROWS_TRX)
                .exiting_with(1),
            Script::printing(DATA_ROWS_LIST),
        ],
    )
    .await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(
            RunRequest::Target {
                project: TEST_PROJECT_PATH.to_string(),
                target: TestTarget::Method {
                    fully_qualified_name: "Probe.DataRowTests.Theory_NonSerializable".to_string(),
                },
            },
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(
        harness.state_of(
            TEST_PROJECT_PATH,
            "Probe.DataRowTests.Theory_NonSerializable",
            cx
        ),
        TestState::Failed
    );
    let shown = pane_text(&harness, cx).expect("the pane");
    assert!(
        shown.starts_with("FAILED  Probe.DataRowTests.Theory_NonSerializable"),
        "{shown}"
    );
    assert!(
        shown.contains("PASSED  Theory_NonSerializable(value: Opaque(1))"),
        "{shown}"
    );
    assert!(
        shown.contains("FAILED  Theory_NonSerializable(value: Opaque(2))"),
        "{shown}"
    );
    assert!(!shown.contains("has not run"), "{shown}");
}

// ---- criterion 3: the lens and the panel share one run engine ----

// BUG-1: a run from the lens was a terminal task: the panel never heard of it.
#[gpui::test]
async fn a_lens_run_marks_the_test_running_then_passed_in_the_panel(cx: &mut TestAppContext) {
    let (run, release) = held_run(PHONE_TRX);
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    let name = format!("{PHONE_CLASS}.{IDEMPOTENT}");
    assert_eq!(
        lens.harness.state_of(TEST_PROJECT_PATH, &name, cx),
        TestState::NotRun
    );
    lens.click("Run Test", 3, cx);
    assert_eq!(
        lens.harness.state_of(TEST_PROJECT_PATH, &name, cx),
        TestState::Running
    );
    let runs = only_runs(&lens.harness);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        filter_of(&runs[0]),
        Some(format!("FullyQualifiedName={name}")),
        "a method runs with one filter"
    );
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        lens.harness.state_of(TEST_PROJECT_PATH, &name, cx),
        TestState::Passed
    );
    lens.harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.selected, Some(idempotent_key()));
    });
}

#[gpui::test]
async fn run_all_tests_on_a_class_uses_the_class_filter_as_one_argument(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run All Tests", 0, cx);
    let runs = only_runs(&lens.harness);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        filter_of(&runs[0]),
        Some(format!(
            "FullyQualifiedName~{PHONE_CLASS}.|FullyQualifiedName~{PHONE_CLASS}+"
        ))
    );
    assert_eq!(
        runs[0]
            .arguments
            .iter()
            .filter(|argument| *argument == "--filter")
            .count(),
        1
    );
}

#[gpui::test]
async fn a_lens_run_is_queued_behind_a_panel_run_and_starts_when_it_ends(cx: &mut TestAppContext) {
    let (first, release) = Script::printing(PHONE_CONSOLE)
        .with_trx(PHONE_TRX)
        .until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            first,
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    lens.harness.run_all(cx);
    lens.click("Run Test", 3, cx);
    assert_eq!(
        lens.harness.queued(cx),
        1,
        "the lens run waits behind the panel's"
    );
    assert_eq!(only_runs(&lens.harness).len(), 1);
    release.send(()).ok();
    cx.run_until_parked();
    let runs = only_runs(&lens.harness);
    assert_eq!(runs.len(), 2, "it started when the first ended");
    assert!(filter_of(&runs[1]).is_some_and(|filter| filter.contains(IDEMPOTENT)));
    assert_eq!(lens.harness.queued(cx), 0);
}

#[gpui::test]
async fn a_lens_run_waits_for_a_running_listing_process(cx: &mut TestAppContext) {
    let (listing, release) = Script::printing(UNIT_LIST).until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            listing,
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    lens.harness.panel.update(cx, |panel, cx| {
        panel.discover(TEST_PROJECT_PATH, false, cx);
    });
    cx.run_until_parked();
    lens.click("Run Test", 3, cx);
    assert_eq!(
        lens.harness.queued(cx),
        1,
        "a listing process holds the run back"
    );
    assert_eq!(only_runs(&lens.harness).len(), 0);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        only_runs(&lens.harness).len(),
        1,
        "it starts when the listing ends"
    );
}

#[gpui::test]
async fn a_lens_run_works_when_the_panel_was_never_opened_and_its_results_wait_for_the_rows(
    cx: &mut TestAppContext,
) {
    let (relist, release_relist) = Script::printing(UNIT_LIST).until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX), relist],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    lens.harness.panel.read_with(cx, |panel, _| {
        assert!(!panel.discovery_started, "the panel was not opened");
        assert!(!panel.has_failed_tests());
    });
    // The run ended, the list that follows it has not: no row exists, the result is held.
    assert_eq!(
        lens.harness.discovery_state(TEST_PROJECT_PATH, cx),
        "loading"
    );
    // The pane shows the test's own result, not a project summary.
    let shown = pane_text(&lens.harness, cx).expect("the pane appeared without the panel");
    assert!(
        shown.starts_with(&format!("PASSED  {PHONE_CLASS}.{IDEMPOTENT}")),
        "{shown}"
    );
    release_relist.send(()).ok();
    cx.run_until_parked();
    assert_eq!(lens.harness.discovery_state(TEST_PROJECT_PATH, cx), "ready");
    assert_eq!(
        lens.harness.state_of(
            TEST_PROJECT_PATH,
            &format!("{PHONE_CLASS}.{IDEMPOTENT}"),
            cx
        ),
        TestState::Passed,
        "the held result is applied when the row appears"
    );
    let shown = pane_text(&lens.harness, cx).expect("the pane");
    assert!(
        shown.starts_with(&format!("PASSED  {PHONE_CLASS}.{IDEMPOTENT}")),
        "{shown}"
    );
}

#[gpui::test]
async fn a_lens_run_on_a_never_opened_panel_gives_the_tests_own_transcript_the_lens_icon_and_a_link(
    cx: &mut TestAppContext,
) {
    let (relist, release_relist) = Script::printing(UNIT_LIST).until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX), relist],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    let raw = lens.harness.panel.read_with(cx, |panel, cx| {
        panel
            .transcript_of(&DetailsTarget::Row(idempotent_key()), cx)
            .expect("a transcript")
            .1
    });
    let (_, point) = lens_of("Run Test", 3);
    let link = dotnet::osc8_link(
        &dotnet::file_uri(LENS_FILE, Some(point.row + 1)),
        &format!("{PHONE_CLASS}.{IDEMPOTENT}"),
    );
    assert!(
        raw.contains(&link),
        "the header links to the declaration: {raw:?}"
    );
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::Check)
    );
    assert_eq!(
        icon_of(lens.decoration("Debug Test", 3, cx)),
        None,
        "only Run Test is marked"
    );
    assert_eq!(
        icon_of(lens.decoration("Run Test", 2, cx)),
        None,
        "the other methods of the class have no mark before the panel knows where they are"
    );
    release_relist.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn a_lens_run_of_a_test_the_list_lacks_adds_it_after_the_relist(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(EXPLORER_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    let name = format!("{PHONE_CLASS}.{IDEMPOTENT}");
    assert_eq!(
        lens.harness.state_of(TEST_PROJECT_PATH, &name, cx),
        TestState::NotRun
    );
    lens.click("Run Test", 3, cx);
    assert_eq!(
        lens.harness.state_of(TEST_PROJECT_PATH, &name, cx),
        TestState::Passed,
        "the test appears in the tree after the list that follows the run"
    );
}

#[gpui::test]
async fn a_lens_click_saves_modified_buffers_first(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(LENS_FILE),
                workspace::OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .expect("the file opens as an item");
    lens.buffer.update(cx, |buffer, cx| {
        let end = buffer.len();
        buffer.edit([(end..end, "\n// edited\n")], None, cx);
    });
    assert!(lens.buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
    lens.click("Run Test", 3, cx);
    assert!(
        !lens.buffer.read_with(cx, |buffer, _| buffer.is_dirty()),
        "saved"
    );
    let on_disk = lens
        .harness
        .fs
        .load(Path::new(LENS_FILE))
        .await
        .expect("the file");
    assert!(on_disk.ends_with("// edited\n"));
}

#[gpui::test]
async fn a_lens_for_a_project_outside_the_solution_gives_a_banner(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(cx, vec![Script::printing(UNIT_LIST)], "Other/Loose.cs").await;
    lens.harness.open_panel(cx);
    lens.click("Run Test", 3, cx);
    assert_eq!(only_runs(&lens.harness).len(), 0);
    let banner = lens.harness.banner_text(cx).expect("a banner");
    assert!(
        banner.starts_with("Nothing to run: Other/Other.csproj is not in the solution"),
        "{banner}"
    );
}

#[gpui::test]
async fn a_successful_click_dismisses_the_toast_of_the_failed_one(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    let (arguments, _) = lens_of("Run Test", 3);
    lens.click_at(&arguments, text::PointUtf16::new(0, 3), cx);
    let shown = |cx: &mut VisualTestContext| {
        crate::test_support::toast_shown(
            &lens.harness.workspace,
            &NotificationId::unique::<crate::test_lens::TestLensError>(),
            cx,
        )
    };
    assert!(shown(cx));
    lens.click("Run Test", 3, cx);
    assert!(!shown(cx));
    assert_eq!(only_runs(&lens.harness).len(), 1);
}

#[gpui::test]
async fn a_lens_debug_attaches_through_the_panel_once(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script {
        lines: vec![
            "Process Id: 4242, Name: dotnet".to_string(),
            "Process Id: 4242, Name: dotnet".to_string(),
        ],
        ..Script::default()
    };
    let (lens, cx) = lens_setup(
        cx,
        vec![run, Script::printing(UNIT_LIST)],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Debug Test", 3, cx);
    let scenarios = lens.harness.scenarios.borrow();
    assert_eq!(scenarios.len(), 1);
    assert_eq!(
        scenarios[0].config,
        json!({ "request": "attach", "processId": 4242 })
    );
    let runs = only_runs(&lens.harness);
    assert_eq!(
        runs[0]
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
}

#[gpui::test]
async fn a_debug_run_whose_host_gets_no_debugger_is_stopped_after_the_timeout_with_a_banner(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    }
    .until_killed();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), true, cx);
    assert!(harness.is_running(cx));
    cx.executor()
        .advance_clock(crate::test_panel::ATTACH_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(harness.kills(), 1, "the test host was killed");
    assert!(!harness.is_running(cx));
    let banners = banners_of(&harness, cx);
    let (_, _, message) = banners
        .iter()
        .find(|(_, title, _)| title == "The debugger did not attach")
        .expect("the banner");
    assert!(
        message.contains("4242") && message.contains("sharpdbg"),
        "{message}"
    );
}

#[gpui::test]
async fn a_debug_run_that_ends_before_the_deadline_gets_no_banner(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let run = Script {
        lines: vec!["Process Id: 4242, Name: dotnet".to_string()],
        ..Script::default()
    };
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
    )
    .await;
    harness.run_selection(&phone_class(), true, cx);
    cx.executor()
        .advance_clock(crate::test_panel::ATTACH_TIMEOUT);
    cx.run_until_parked();
    assert!(
        !banners_of(&harness, cx)
            .iter()
            .any(|(_, title, _)| title == "The debugger did not attach")
    );
}

// ---- criterion 3b: results flow back to the lens ----

fn passed_trx_with(outcome: &str) -> String {
    // SYNTHETIC: the real TRX with the outcome of one test changed.
    let marker = format!("testName=\"{PHONE_CLASS}.{IDEMPOTENT}\"");
    let at = PHONE_TRX.find(&marker).expect("the test is in the run");
    let (head, tail) = PHONE_TRX.split_at(at);
    format!(
        "{head}{}",
        tail.replacen("outcome=\"Passed\"", &format!("outcome=\"{outcome}\""), 1)
    )
}

#[gpui::test]
async fn the_lens_shows_running_passed_failed_for_a_method(cx: &mut TestAppContext) {
    let (run, release) = held_run(PHONE_TRX);
    let failing = passed_trx_with("Failed");
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(&failing),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    // The panel knows where the test is declared once source discovery ran; here the anchor of the
    // click does the same job.
    lens.click("Run Test", 3, cx);
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::PlayOutlined)
    );
    assert_eq!(icon_of(lens.decoration("Debug Test", 3, cx)), None);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::Check)
    );
    lens.click("Run Test", 3, cx);
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::XCircle)
    );
}

#[gpui::test]
async fn the_class_lens_aggregates_its_tests(cx: &mut TestAppContext) {
    let (run, release) = held_run(PHONE_TRX);
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            run,
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    lens.click("Run All Tests", 0, cx);
    assert_eq!(
        icon_of(lens.decoration("Run All Tests", 0, cx)),
        Some(IconName::PlayOutlined)
    );
    assert_eq!(icon_of(lens.decoration("Debug All Tests", 0, cx)), None);
    release.send(()).ok();
    cx.run_until_parked();
    assert_eq!(
        icon_of(lens.decoration("Run All Tests", 0, cx)),
        Some(IconName::Check)
    );
}

#[gpui::test]
async fn an_edit_to_the_file_clears_the_mark(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::Check)
    );
    lens.buffer.update(cx, |buffer, cx| {
        let end = buffer.len();
        buffer.edit([(end..end, "// more\n")], None, cx);
    });
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        None,
        "an unsaved edit"
    );
    lens.buffer.update(cx, |buffer, cx| {
        buffer.undo(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::Check),
        "back to the saved text the outcome is true again"
    );
}

#[gpui::test]
async fn a_cancelled_run_removes_the_running_mark(cx: &mut TestAppContext) {
    let hanging = Script::default().until_killed();
    let (lens, cx) = lens_setup(
        cx,
        vec![hanging],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::PlayOutlined)
    );
    lens.harness.stop(cx);
    assert_eq!(icon_of(lens.decoration("Run Test", 3, cx)), None);
}

#[gpui::test]
async fn rows_with_a_location_mark_their_lens_and_theory_rows_aggregate(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    let (_, point) = lens_of("Run Test", 3);
    // Source discovery found the declaration of the test: the row knows its place.
    lens.harness.panel.update(cx, |panel, cx| {
        let entry = panel.project_mut(TEST_PROJECT_PATH).expect("the project");
        entry.source = Some(vec![dotnet::SourceTest {
            fully_qualified_name: format!("{PHONE_CLASS}.{IDEMPOTENT}"),
            display_name: None,
            in_abstract_class: false,
            location: TestLocation {
                path: LENS_FILE.to_string(),
                line: point.row,
                character: point.column,
            },
        }]);
        panel.rebuild_entry(TEST_PROJECT_PATH, cx);
    });
    harness_run(&lens.harness, cx);
    assert_eq!(
        icon_of(lens.decoration("Run Test", 3, cx)),
        Some(IconName::Check)
    );
}

fn harness_run(harness: &Harness, cx: &mut VisualTestContext) {
    harness.run_selection(&phone_class(), false, cx);
}

// ---- criterion 4: a failed assertion at its line ----

/// SYNTHETIC: the real TestsDemo run with the path of its source moved under the test's worktree.
fn demo_trx_in_the_worktree() -> String {
    DEMO_TRX.replace(
        "/Users/matheussantos/Projects/zed-dotnet-plan/fixtures/TestsDemo",
        path!("/root"),
    )
}

fn test_diagnostics(buffer: &Entity<Buffer>, cx: &VisualTestContext) -> Vec<(u32, String)> {
    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        snapshot
            .diagnostic_groups(Some(TEST_SERVER_ID))
            .into_iter()
            .filter_map(|(_, group)| {
                let group = group.resolve::<text::Point>(&snapshot);
                let entry = group.entries.get(group.primary_ix)?;
                Some((entry.range.start.row, entry.diagnostic.message.to_string()))
            })
            .collect()
    })
}

async fn demo_with_problems(
    cx: &mut TestAppContext,
) -> (Harness, Entity<Buffer>, &mut VisualTestContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            Script::printing(DEMO_RUN)
                .with_trx(&demo_trx_in_the_worktree())
                .exiting_with(1),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    let buffer = harness
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/root/Demo.Tests/SampleTests.cs"), cx)
        })
        .await
        .expect("the file opens");
    harness.open_panel(cx);
    (harness, buffer, cx)
}

#[gpui::test]
async fn a_failed_assertion_is_an_error_at_its_first_user_frame(cx: &mut TestAppContext) {
    let (harness, buffer, cx) = demo_with_problems(cx).await;
    harness.run_all(cx);
    let diagnostics = test_diagnostics(&buffer, cx);
    assert!(
        diagnostics.iter().any(|(row, message)| *row == 20
            && message.starts_with("Test failed: Expected actual to be the same string")),
        "{diagnostics:?}"
    );
    assert_eq!(
        diagnostics.len(),
        3,
        "three tests failed, one frame each: {diagnostics:?}"
    );
}

#[gpui::test]
async fn a_failure_without_a_user_frame_publishes_nothing(cx: &mut TestAppContext) {
    let failure = dotnet::parse_trx(DEMO_TRX)
        .expect("the real run")
        .into_iter()
        .find(|result| result.test_name.ends_with("Fails_WithExpectedActual"))
        .map(|result| TestResult {
            stack_trace: Some("   at Xunit.Do()\n   at Xunit.Run()".to_string()),
            ..result
        })
        .expect("the failing test");
    assert!(Failure::of(&failure).is_none());
    assert!(
        Failure::of(&TestResult {
            stack_trace: None,
            ..failure
        })
        .is_none()
    );
    let _ = cx;
}

#[gpui::test]
async fn the_diagnostic_is_cleared_when_that_test_runs_again(cx: &mut TestAppContext) {
    let (harness, buffer, cx) = demo_with_problems(cx).await;
    harness.run_all(cx);
    assert!(!test_diagnostics(&buffer, cx).is_empty());
    let (hold, release) = Script::printing(DEMO_RUN)
        .with_trx(&demo_trx_in_the_worktree())
        .until_released();
    harness.launcher.push(hold);
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.run_selection(&demo_method("Fails_WithExpectedActual"), false, cx);
    let during = test_diagnostics(&buffer, cx);
    assert_eq!(
        during.len(),
        2,
        "only the test that runs again lost its diagnostic: {during:?}"
    );
    release.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn the_diagnostic_is_cleared_when_the_buffer_is_edited(cx: &mut TestAppContext) {
    let (harness, buffer, cx) = demo_with_problems(cx).await;
    harness.run_all(cx);
    assert!(!test_diagnostics(&buffer, cx).is_empty());
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edit\n")], None, cx)
    });
    cx.run_until_parked();
    assert!(test_diagnostics(&buffer, cx).is_empty());
}

#[gpui::test]
async fn a_failure_of_a_lens_run_on_a_never_opened_panel_is_published_from_the_result(
    cx: &mut TestAppContext,
) {
    let (harness, buffer, cx) = {
        let (harness, cx) = setup_with(
            cx,
            demo_setup(vec![
                Script::printing(DEMO_RUN)
                    .with_trx(&demo_trx_in_the_worktree())
                    .exiting_with(1),
                Script::printing(DEMO_LIST),
            ]),
        )
        .await;
        let buffer = harness
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/root/Demo.Tests/SampleTests.cs"), cx)
            })
            .await
            .expect("the file opens");
        (harness, buffer, cx)
    };
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.start_run(
            RunRequest::Target {
                project: DEMO_PROJECT_PATH.to_string(),
                target: TestTarget::Method {
                    fully_qualified_name: "Demo.Tests.SampleTests.Fails_WithExpectedActual"
                        .to_string(),
                },
            },
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(
        test_diagnostics(&buffer, cx)
            .iter()
            .any(|(row, _)| *row == 20),
        "no row was needed"
    );
}

// ---- criterion 5: keyboard ----

#[gpui::test]
async fn rerun_last_repeats_the_last_launched_request_with_its_debug_flag(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.launcher.push(demo_run());
    harness.launcher.push(Script::printing(DEMO_LIST));
    harness.run_selection(&demo_method("Passes_AndWritesOutput"), true, cx);
    let before = runs_of(&harness).len();
    harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(RerunLast.boxed_clone(), cx);
    });
    cx.run_until_parked();
    let runs = runs_of(&harness);
    assert_eq!(runs.len(), before + 1);
    let last = runs.last().expect("a run");
    assert_eq!(
        last.environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
    assert!(filter_of(last).is_some_and(|filter| filter.contains("Passes_AndWritesOutput")));
}

#[gpui::test]
async fn focus_result_pane_opens_and_focuses_the_tab(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    select(&harness, &project_key(), cx);
    harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(FocusResultPane.boxed_clone(), cx);
    });
    cx.run_until_parked();
    assert!(bottom_dock_open(&harness, cx));
    assert_eq!(terminal_panel_items(&harness, cx), ["Tests: Tests"]);
    let focused = harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace
            .panel::<TerminalPanel>(cx)
            .is_some_and(|panel| panel.focus_handle(cx).contains_focused(window, cx))
    });
    assert!(focused, "FocusResultPane must focus the terminal panel tab");
}

#[gpui::test]
async fn each_workspace_action_works_inside_a_workspace_update(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx) = demo_after_a_run(cx).await;
    for _ in 0..3 {
        harness.launcher.push(demo_run());
        harness.launcher.push(Script::printing(DEMO_LIST));
    }
    for action in [
        RunFailed.boxed_clone(),
        RerunLast.boxed_clone(),
        FocusResultPane.boxed_clone(),
        TogglePinResult.boxed_clone(),
        TogglePinResult.boxed_clone(),
    ] {
        harness.workspace.update_in(cx, |_, window, cx| {
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
    }
    assert!(!terminal_panel_items(&harness, cx).is_empty());
}

#[gpui::test]
async fn reveal_expands_selects_and_says_when_the_test_is_not_listed(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_all(&CollapseAll, window, cx);
    });
    let key = demo_method("Slow_Test");
    let found = harness
        .panel
        .update_in(cx, |panel, window, cx| panel.reveal(&key, window, cx));
    assert!(found);
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.selected, Some(key.clone()));
        assert!(
            panel.rows.iter().any(|row| row.key == key),
            "its ancestors are open"
        );
    });
    let missing = demo_method("Nope");
    let found = harness
        .panel
        .update_in(cx, |panel, window, cx| panel.reveal(&missing, window, cx));
    assert!(!found);
}

// ---- criterion 2: Cmd-click on a stack frame opens the file at the line ----

async fn demo_after_a_run_in_the_worktree(
    cx: &mut TestAppContext,
) -> (Harness, &mut VisualTestContext) {
    let (harness, cx) = setup_with(
        cx,
        demo_setup(vec![
            Script::printing(DEMO_LIST),
            Script::printing(DEMO_RUN)
                .with_trx(&demo_trx_in_the_worktree())
                .exiting_with(1),
            Script::printing(DEMO_LIST),
        ]),
    )
    .await;
    harness.open_panel(cx);
    harness.run_all(cx);
    (harness, cx)
}

/// Moves the mouse over the cell `(line, column)` of the pane's terminal with Cmd held, clicks
/// there, and lets the workspace handle the link that was opened.
fn cmd_click_on(harness: &Harness, line: usize, column: usize, cx: &mut VisualTestContext) {
    let terminal = harness
        .panel
        .read_with(cx, |panel, _| {
            panel.result.as_ref().map(|pane| pane.terminal().clone())
        })
        .expect("the pane");
    terminal.update_in(cx, |terminal, window, cx| {
        terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
        let bounds = terminal.last_content().terminal_bounds;
        let position = gpui::point(
            bounds.bounds.origin.x + bounds.cell_width * (column as f32 + 0.5),
            bounds.bounds.origin.y + bounds.line_height * (line as f32 + 0.5),
        );
        let modifiers = gpui::Modifiers::secondary_key(cx);
        terminal.mouse_move(
            &gpui::MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            },
            terminal::MouseInputMode::LocalSelection,
            cx,
        );
        terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
    });
    // The link is resolved in the background before a click can open it.
    cx.run_until_parked();
    terminal.update_in(cx, |terminal, window, cx| {
        let bounds = terminal.last_content().terminal_bounds;
        let position = gpui::point(
            bounds.bounds.origin.x + bounds.cell_width * (column as f32 + 0.5),
            bounds.bounds.origin.y + bounds.line_height * (line as f32 + 0.5),
        );
        let modifiers = gpui::Modifiers::secondary_key(cx);
        terminal.mouse_down(
            &gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            },
            terminal::MouseInputMode::LocalSelection,
            cx,
        );
        terminal.mouse_up(
            &gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
            },
            terminal::MouseInputMode::LocalSelection,
            cx,
        );
        terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn cmd_click_on_a_stack_frame_opens_the_file_at_the_line(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run_in_the_worktree(cx).await;
    select(&harness, &demo_method("Fails_WithExpectedActual"), cx);
    let shown = pane_text(&harness, cx).expect("the pane");
    let (line, column) = shown
        .lines()
        .enumerate()
        .find_map(|(line, text)| {
            text.find("Demo.Tests/SampleTests.cs:21")
                .map(|column| (line, column + 4))
        })
        .expect("the frame is shown as a project path");
    cmd_click_on(&harness, line, column, cx);
    assert_eq!(
        cursor_of_active_editor(&harness, cx),
        Some((
            PathBuf::from(path!("/root/Demo.Tests/SampleTests.cs")),
            20,
            0
        ))
    );
}

// ---- criterion 2: the pane keeps its place when the same row comes back ----

#[gpui::test]
async fn a_row_comes_back_to_the_same_distance_from_the_top(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(cx, vec![Script::printing(UNIT_LIST)]).await;
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.select(project_key(), window, cx);
        panel.open_result(false, window, cx);
    });
    cx.run_until_parked();
    let terminal = harness
        .panel
        .read_with(cx, |panel, _| {
            panel.result.as_ref().map(|pane| pane.terminal().clone())
        })
        .expect("the pane");
    let offset = |cx: &mut VisualTestContext| {
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
            let content = terminal.last_content();
            (
                content.display_offset,
                content.total_lines.saturating_sub(content.screen_lines),
            )
        })
    };
    let (at_top, scrollable) = offset(cx);
    assert!(
        scrollable > 100,
        "the project transcript is long: {scrollable}"
    );
    assert_eq!(
        at_top, scrollable,
        "a row nobody scrolled starts at the top"
    );
    terminal.update(cx, |terminal, _| terminal.scroll_down_by(50));
    let (scrolled, _) = offset(cx);
    assert_eq!(scrolled, scrollable - 50);

    // Another row, and back: the same 50 lines below the top.
    select(&harness, &first_namespace_key(&harness, cx), cx);
    select(&harness, &project_key(), cx);
    let (back, total) = offset(cx);
    assert_eq!(total, scrollable);
    assert_eq!(back, scrollable - 50, "the place came back");

    // A re-run goes to the live output and comes back to the same place.
    harness
        .launcher
        .push(Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX));
    harness.launcher.push(Script::printing(UNIT_LIST));
    harness.run_selection(&project_key(), false, cx);
    let (after, scrollable_after) = offset(cx);
    assert_eq!(
        scrollable_after - after,
        50,
        "after the run the row is 50 lines below its top again"
    );
}

// ---- criterion 5: run, debug and reveal the test under the cursor ----

/// The lens file as a workspace item with the cursor on the name of the test of the lens
/// `title` (number `nth`).
async fn cursor_in(lens: &Lens, title: &str, nth: usize, cx: &mut VisualTestContext) {
    lens.harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(LENS_FILE),
                workspace::OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .expect("the file opens");
    let (_, point) = lens_of(title, nth);
    lens.harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("the file is the active item");
            editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([text::Point::new(point.row, point.column)
                        ..text::Point::new(point.row, point.column)]);
                });
            });
        });
    cx.run_until_parked();
}

#[gpui::test]
async fn run_test_at_cursor_and_debug_test_at_cursor_start_the_test_under_the_cursor(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    cursor_in(&lens, "Run Test", 3, cx).await;
    lens.harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(RunTestAtCursor.boxed_clone(), cx);
    });
    cx.run_until_parked();
    let runs = only_runs(&lens.harness);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        filter_of(&runs[0]),
        Some(format!("FullyQualifiedName={PHONE_CLASS}.{IDEMPOTENT}"))
    );
    lens.harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(DebugTestAtCursor.boxed_clone(), cx);
    });
    cx.run_until_parked();
    let runs = only_runs(&lens.harness);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[1]
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
}

#[gpui::test]
async fn reveal_in_tests_panel_selects_the_test_under_the_cursor_and_says_when_it_is_not_listed(
    cx: &mut TestAppContext,
) {
    let (lens, cx) = lens_setup(
        cx,
        vec![Script::printing(UNIT_LIST)],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    cursor_in(&lens, "Run Test", 3, cx).await;
    lens.harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(editor::actions::RevealInTestsPanel.boxed_clone(), cx);
    });
    cx.run_until_parked();
    lens.harness.panel.read_with(cx, |panel, _| {
        assert_eq!(panel.selected, Some(idempotent_key()));
        assert!(
            panel.rows.iter().any(|row| row.key == idempotent_key()),
            "its ancestors are open"
        );
    });
}

#[gpui::test]
async fn reveal_in_tests_panel_toasts_for_a_test_the_tree_lacks(cx: &mut TestAppContext) {
    let (lens, cx) = lens_setup(
        cx,
        vec![Script::printing(EXPLORER_LIST)],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.harness.open_panel(cx);
    cursor_in(&lens, "Run Test", 3, cx).await;
    lens.harness.workspace.update_in(cx, |_, window, cx| {
        window.dispatch_action(editor::actions::RevealInTestsPanel.boxed_clone(), cx);
    });
    cx.run_until_parked();
    assert!(crate::test_support::toast_shown(
        &lens.harness.workspace,
        &NotificationId::unique::<crate::test_lens::TestLensError>(),
        cx
    ));
    lens.harness
        .panel
        .read_with(cx, |panel, _| assert_eq!(panel.selected, None));
}

// ---- TEST stage additions (round 1) ----

// PRODUCT BUG (TEST stage finding): design 4a / LINK-4b promise the header link "from the first
// frame" of a lens run on a panel that was never opened. `LINK-4b` only checks the state before
// the relist. Once the relist has made the row exist, `leaf_of` takes the location only from the
// row's `TestLocation` (source discovery has not run), so the lens anchor is dropped and the
// header is plain text. Seen live: the header of `Passes_AndWritesOutput` is not underlined after
// a lens run, and is underlined after the Tests panel is opened.
#[gpui::test]
async fn the_header_link_of_a_lens_run_survives_the_relist_that_creates_the_row(
    cx: &mut TestAppContext,
) {
    let (lens, cx) = lens_setup(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run Test", 3, cx);
    cx.run_until_parked();
    assert_eq!(
        lens.harness.state_of(
            TEST_PROJECT_PATH,
            &format!("{PHONE_CLASS}.{IDEMPOTENT}"),
            cx
        ),
        TestState::Passed,
        "the row exists now"
    );
    let raw = lens.harness.panel.read_with(cx, |panel, cx| {
        panel
            .transcript_of(&DetailsTarget::Row(idempotent_key()), cx)
            .expect("a transcript")
            .1
    });
    let (_, point) = lens_of("Run Test", 3);
    let link = dotnet::osc8_link(
        &dotnet::file_uri(LENS_FILE, Some(point.row + 1)),
        &format!("{PHONE_CLASS}.{IDEMPOTENT}"),
    );
    assert!(
        raw.contains(&link),
        "the header still links to the declaration after the relist: {raw:?}"
    );
}

// Design 4d / PANE-9 second half: an open bottom dock showing another panel (the debugger during
// a Debug run) is left alone by a run or `Result`, and `FocusResultPane` switches it.
#[gpui::test]
async fn an_open_bottom_dock_with_another_panel_is_not_switched_except_by_focus(
    cx: &mut TestAppContext,
) {
    use workspace::dock::{DockPosition, test::TestPanel as OtherPanel};
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.workspace.update_in(cx, |workspace, window, cx| {
        let other = cx.new(|cx| OtherPanel::new(DockPosition::Bottom, 100, cx));
        workspace.add_panel(other, window, cx);
        workspace.open_panel::<OtherPanel>(window, cx);
    });
    cx.run_until_parked();
    let terminal_is_active = |harness: &Harness, cx: &mut VisualTestContext| {
        harness.workspace.update_in(cx, |workspace, _, cx| {
            workspace
                .bottom_dock()
                .read(cx)
                .visible_panel()
                .is_some_and(|panel| {
                    panel.panel_id()
                        == workspace
                            .panel::<TerminalPanel>(cx)
                            .map_or(0.into(), |panel| panel.entity_id())
                })
        })
    };
    assert!(bottom_dock_open(&harness, cx));
    assert!(
        !terminal_is_active(&harness, cx),
        "the other panel is showing"
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.open_result(false, window, cx));
    cx.run_until_parked();
    assert!(
        !terminal_is_active(&harness, cx),
        "a plain open leaves the other panel showing"
    );
    harness
        .panel
        .update_in(cx, |panel, window, cx| panel.open_result(true, window, cx));
    cx.run_until_parked();
    assert!(
        terminal_is_active(&harness, cx),
        "focus switches to the result"
    );
}

// ---- DEVELOP round 2 regression tests ----

#[gpui::test]
async fn class_lens_on_never_opened_panel_shows_mark_and_group_results_before_relist(
    cx: &mut TestAppContext,
) {
    let (relist, release_relist) = Script::printing(UNIT_LIST).until_released();
    let (lens, cx) = lens_setup(
        cx,
        vec![Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX), relist],
        "tests/Tests/Utils/PhoneNumberUtilsTest.cs",
    )
    .await;
    lens.click("Run All Tests", 0, cx);
    cx.run_until_parked();
    let icon = lens.decoration("Run All Tests", 0, cx).map(|d| d.icon);
    assert_eq!(
        icon,
        Some(ui::IconName::Check),
        "class lens must show passed icon from held results before relist completes"
    );
    let text = pane_text(&lens.harness, cx).expect("result pane");
    assert!(
        text.contains("passed") && !text.contains("Waiting for the list"),
        "class lens result pane should render held class results: {text}"
    );
    release_relist.send(()).ok();
    cx.run_until_parked();
}

#[gpui::test]
async fn failed_run_updates_result_pane_header_exit_code(cx: &mut TestAppContext) {
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(UNIT_LIST),
            Script::printing("error CS1002: ; expected\nBuild FAILED.\n").exiting_with(1),
        ],
    )
    .await;
    harness.run_selection(&project_key(), false, cx);
    cx.run_until_parked();
    let text = pane_text(&harness, cx).expect("result pane");
    assert!(
        text.contains("exit code 1") && !text.contains("running\n"),
        "failed run header must show exit code 1, got: {text}"
    );
}

#[gpui::test]
async fn selection_moved_during_run_is_not_overwritten_when_run_finishes(cx: &mut TestAppContext) {
    let (run, release) = demo_run().until_released();
    let (harness, cx) = setup_open(
        cx,
        vec![
            Script::printing(DEMO_LIST),
            run,
            Script::printing(DEMO_LIST),
        ],
    )
    .await;
    select(&harness, &demo_method("Slow_Test"), cx);
    harness.run_selection(&demo_method("Slow_Test"), false, cx);
    // User moves selection to another test while the run is in progress, then switches back to Output.
    select(&harness, &demo_method("Skipped_Test"), cx);
    harness.panel.update_in(cx, |panel, window, cx| {
        panel.show_output(&ShowOutput, window, cx);
    });
    cx.run_until_parked();
    release.send(()).ok();
    cx.run_until_parked();
    harness.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.selected,
            Some(demo_method("Skipped_Test")),
            "finishing run must not overwrite user's moved selection"
        );
    });
}

#[gpui::test]
async fn single_clicking_a_row_opens_details_without_stealing_panel_focus(cx: &mut TestAppContext) {
    let (harness, cx) = demo_after_a_run(cx).await;
    harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<TerminalPanel>(window, cx);
    });
    assert!(!bottom_dock_open(&harness, cx));
    let expected = transcript(&harness, &demo_method("Passes_AndWritesOutput"), cx);
    // Row 0 = Demo.Tests, row 1 = Demo.Tests (namespace), row 2 = SampleTests, row 3+ = methods.
    // Find the visible row index for Passes_AndWritesOutput dynamically so expansion/sorting changes never make it brittle.
    let target_key = demo_method("Passes_AndWritesOutput");
    let row_index = harness.panel.update(cx, |panel, cx| {
        panel.expanded.insert(project_key_of(DEMO_PROJECT_PATH));
        panel.expanded.insert(TestRowKey::Node {
            project: DEMO_PROJECT_PATH.to_string(),
            kind: NodeKind::Namespace,
            qualified_name: "Demo.Tests".to_string(),
        });
        panel.expanded.insert(demo_class());
        panel.changed(cx);
        panel.ensure_rows(cx);
        panel
            .rows
            .iter()
            .position(|row| row.key == target_key)
            .expect("target test row is visible")
    });
    cx.run_until_parked();
    let selector: &'static str = Box::leak(format!("test-row-{row_index}").into_boxed_str());
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    assert!(
        bottom_dock_open(&harness, cx),
        "single-clicking a test row opens the result details"
    );
    let shown = pane_text(&harness, cx).expect("result pane opened");
    assert_eq!(shown.trim_end(), expected.trim_end());
    let panel_focused = harness
        .panel
        .update_in(cx, |panel, window, _| panel.focus_handle.is_focused(window));
    assert!(
        panel_focused,
        "single-clicking keeps focus in Test Explorer"
    );
}

async fn setup_csharp_editor<'a>(
    cx: &'a mut TestAppContext,
    scripts: Vec<Script>,
    tree: serde_json::Value,
    abs_file: &str,
) -> (Harness, &'a mut VisualTestContext) {
    let (harness, cx) = setup_with(cx, Setup::new(scripts).tree(tree)).await;
    let registry = harness
        .project
        .read_with(cx, |project, _| project.languages().clone());
    registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        },
        Some(tree_sitter_c_sharp::LANGUAGE.into()),
    )));
    harness
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(abs_file),
                workspace::OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .expect("file opens");
    cx.run_until_parked();
    (harness, cx)
}

fn open_context_menu_at(harness: &Harness, needle: &str, cx: &mut VisualTestContext) {
    harness.workspace.update_in(cx, |workspace, window, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("active editor");
        window.focus(&editor.focus_handle(cx), cx);
        editor.update(cx, |editor, cx| {
            let text = editor.buffer().read(cx).snapshot(cx).text();
            let offset = editor::MultiBufferOffset(text.find(needle).expect("needle in buffer"));
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([offset..offset]);
            });
        });
        window.dispatch_action(editor::actions::OpenContextMenu.boxed_clone(), cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn context_menu_in_test_method_offers_run_and_debug_for_that_method(cx: &mut TestAppContext) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let (harness, cx) = setup_csharp_editor(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        lens_tree(),
        LENS_FILE,
    )
    .await;

    open_context_menu_at(&harness, "var once = PhoneNumberUtils.ToCanonical", cx);

    let run_bounds = cx
        .debug_bounds("MENU_ITEM-Run Test")
        .expect("Run Test menu item rendered");
    assert!(cx.debug_bounds("MENU_ITEM-Debug Test").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Run All Tests").is_none());
    assert!(cx.debug_bounds("MENU_ITEM-Debug All Tests").is_none());

    cx.simulate_click(run_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    let runs = only_runs(&harness);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        filter_of(&runs[0]),
        Some(format!("FullyQualifiedName={PHONE_CLASS}.{IDEMPOTENT}"))
    );

    open_context_menu_at(&harness, "var once = PhoneNumberUtils.ToCanonical", cx);
    let debug_bounds = cx
        .debug_bounds("MENU_ITEM-Debug Test")
        .expect("Debug Test menu item rendered");
    cx.simulate_click(debug_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    let runs = only_runs(&harness);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        filter_of(&runs[1]),
        Some(format!("FullyQualifiedName={PHONE_CLASS}.{IDEMPOTENT}"))
    );
    assert_eq!(
        runs[1]
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
}

#[gpui::test]
async fn context_menu_in_test_class_offers_run_and_debug_all_tests_for_the_class(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        dap::DapRegistry::global(cx).add_adapter(Arc::new(AdapterStandIn("sharpdbg")));
    });
    let class_source = r#"using Xunit;

namespace Sample.Tests;

public class ClassScopeTest
{
    private readonly int _seed = 1;

    private void HelperMethod()
    {
        var helper = _seed;
    }

    [Fact]
    public void FirstTest()
    {
        HelperMethod();
    }
}
"#;
    let tree = json!({
        "App.slnx": SOLUTION,
        "tests": { "Tests": {
            "Tests.csproj": TEST_PROJECT,
            "ClassScopeTest.cs": class_source,
        } },
    });
    let file = path!("/root/tests/Tests/ClassScopeTest.cs");
    let (harness, cx) = setup_csharp_editor(
        cx,
        vec![
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
            Script::printing(PHONE_CONSOLE).with_trx(PHONE_TRX),
            Script::printing(UNIT_LIST),
        ],
        tree,
        file,
    )
    .await;

    // On class declaration line -> Run All Tests | Debug All Tests
    open_context_menu_at(&harness, "public class ClassScopeTest", cx);
    assert!(cx.debug_bounds("MENU_ITEM-Run All Tests").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Debug All Tests").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Run Test").is_none());

    // Inside a non-test helper method of the test class -> Run All Tests | Debug All Tests
    open_context_menu_at(&harness, "var helper = _seed;", cx);
    let run_all_bounds = cx
        .debug_bounds("MENU_ITEM-Run All Tests")
        .expect("Run All Tests menu item rendered");
    assert!(cx.debug_bounds("MENU_ITEM-Debug All Tests").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Run Test").is_none());

    cx.simulate_click(run_all_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    let runs = only_runs(&harness);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        filter_of(&runs[0]),
        Some("FullyQualifiedName~Sample.Tests.ClassScopeTest.|FullyQualifiedName~Sample.Tests.ClassScopeTest+".to_string())
    );

    open_context_menu_at(&harness, "private readonly int _seed = 1;", cx);
    let debug_all_bounds = cx
        .debug_bounds("MENU_ITEM-Debug All Tests")
        .expect("Debug All Tests menu item rendered");
    cx.simulate_click(debug_all_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    let runs = only_runs(&harness);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        filter_of(&runs[1]),
        Some("FullyQualifiedName~Sample.Tests.ClassScopeTest.|FullyQualifiedName~Sample.Tests.ClassScopeTest+".to_string())
    );
    assert_eq!(
        runs[1]
            .environment
            .get("VSTEST_HOST_DEBUG")
            .map(String::as_str),
        Some("1")
    );
}

#[gpui::test]
async fn context_menu_in_non_test_csharp_class_adds_no_test_actions(cx: &mut TestAppContext) {
    let controller = r#"namespace App.Endpoints;

public class TicketsController
{
    public void GetTicket()
    {
        var id = 1;
    }
}
"#;
    let tree = json!({
        "App.slnx": SOLUTION,
        "tests": { "Tests": {
            "Tests.csproj": TEST_PROJECT,
            "TicketsController.cs": controller,
        } },
    });
    let (harness, cx) = setup_csharp_editor(
        cx,
        Vec::new(),
        tree,
        path!("/root/tests/Tests/TicketsController.cs"),
    )
    .await;

    open_context_menu_at(&harness, "var id = 1;", cx);
    assert!(cx.debug_bounds("MENU_ITEM-Copy").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Run Test").is_none());
    assert!(cx.debug_bounds("MENU_ITEM-Debug Test").is_none());
    assert!(cx.debug_bounds("MENU_ITEM-Run All Tests").is_none());
    assert!(cx.debug_bounds("MENU_ITEM-Debug All Tests").is_none());
}
