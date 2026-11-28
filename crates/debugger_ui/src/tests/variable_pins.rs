#![expect(clippy::result_large_err)]

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use dap::{
    Capabilities, ErrorResponse, EvaluateArgumentsContext, EvaluateResponse, ExceptionInfoResponse,
    Scope, StackFrame, StoppedEvent, StoppedEventReason, Variable,
    client::DebugAdapterClient,
    messages::Events,
    requests::{Evaluate, ExceptionInfo, Initialize, Scopes, SetVariable, StackTrace, Threads},
};
use db::kvp::KeyValueStore;
use dotnet::Pins;
use gpui::{
    Action, BackgroundExecutor, Entity, TestAppContext, VisualTestContext, WindowHandle, px,
};
use project::{
    FakeFs, Project,
    debugger::session::{Session, SessionEvent},
};
use serde_json::json;
use util::path;
use workspace::MultiWorkspace;

use crate::{
    DebugPanel,
    persistence::DebuggerPaneItem,
    session::running::{
        RunningState,
        variable_list::{EditVariable, ExpandSelectedEntry, VariableList},
        variable_pins::{ClearPinnedVariables, TogglePin, pins_key},
    },
    tests::{init_test, init_test_workspace, start_debug_session},
};

// Real: what the two adapters answered over DAP for the DebugVarsApp console app (synthetic program,
// real adapter output). Sources and the command that captured them:
// /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W6b/SOURCES.txt
pub(super) const SHARPDBG_TREE: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.children-tree.json");
pub(super) const NETCOREDBG_TREE: &str =
    include_str!("../../fixtures/w6b/dap.netcoredbg.children-tree.json");
pub(super) const SHARPDBG_LOCALS: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.locals.json");
pub(super) const NETCOREDBG_LOCALS: &str =
    include_str!("../../fixtures/w6b/dap.netcoredbg.locals.json");
pub(super) const SHARPDBG_CAPABILITIES: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.initialize-capabilities.json");
pub(super) const NETCOREDBG_CAPABILITIES: &str =
    include_str!("../../fixtures/w6b/dap.netcoredbg.initialize-capabilities.json");
const SHARPDBG_SET_VARIABLE: &str =
    include_str!("../../fixtures/w6b/dap.sharpdbg.setVariable-Name.json");

pub(super) const PERSON: &str = "DebugVarsApp.Person";
pub(super) const THREAD: i64 = 1;

/// The program the fake adapter debugs: variables by path (`""` is the locals, `order/Buyer` the
/// members of `order.Buyer`), and what the adapter has been asked. References are made up here and
/// change after every `setVariable`, as the real adapters change them.
#[derive(Default)]
pub(super) struct Program {
    rows: BTreeMap<String, Vec<Variable>>,
    generation: u64,
    pub(super) variable_requests: Vec<u64>,
    pub(super) evaluate_requests: Vec<(String, Option<EvaluateArgumentsContext>)>,
    pub(super) set_variable_requests: Vec<(u64, String, String)>,
    pub(super) evaluations: HashMap<String, Result<EvaluateResponse, String>>,
    pub(super) exception_info: Vec<Result<ExceptionInfoResponse, String>>,
    pub(super) exception_info_requests: Vec<i64>,
}

impl Program {
    pub(super) fn from_fixtures(tree: &str, locals: &str) -> Self {
        let mut rows: BTreeMap<String, Vec<Variable>> =
            serde_json::from_str(tree).expect("tree fixture");
        rows.insert(
            String::new(),
            serde_json::from_str(locals).expect("locals fixture"),
        );
        Self {
            rows,
            ..Default::default()
        }
    }

    /// Synthetic: variables written by the test, `rows` maps a path to `(name, value, type)`.
    pub(super) fn synthetic(rows: &[(&str, Vec<(&str, &str, Option<&str>)>)]) -> Self {
        Self {
            rows: rows
                .iter()
                .map(|(path, members)| {
                    (
                        path.to_string(),
                        members
                            .iter()
                            .map(|(name, value, type_)| variable(name, value, *type_))
                            .collect(),
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    pub(super) fn reference(&self, path: &str) -> u64 {
        if path.is_empty() {
            return 1;
        }
        let index = self.rows.keys().position(|key| key == path).unwrap_or(0) as u64;
        100 + 1000 * self.generation + index
    }

    fn path_of(&self, reference: u64) -> Option<String> {
        if reference == 1 {
            return Some(String::new());
        }
        let index = usize::try_from((reference.checked_sub(100)?) % 1000).ok()?;
        self.rows.keys().nth(index).cloned()
    }

    fn variables(&self, reference: u64) -> Vec<Variable> {
        let Some(path) = self.path_of(reference) else {
            return Vec::new();
        };
        self.rows[&path]
            .iter()
            .map(|row| {
                let child = if path.is_empty() {
                    row.name.clone()
                } else {
                    format!("{path}/{}", row.name)
                };
                Variable {
                    variables_reference: if self.rows.contains_key(&child) {
                        self.reference(&child)
                    } else {
                        0
                    },
                    ..row.clone()
                }
            })
            .collect()
    }

    pub(super) fn requests_for(&self, path: &str) -> usize {
        let reference = self.reference(path);
        self.variable_requests
            .iter()
            .filter(|requested| **requested == reference)
            .count()
    }
}

pub(super) fn variable(name: &str, value: &str, type_: Option<&str>) -> Variable {
    Variable {
        name: name.into(),
        value: value.into(),
        type_: type_.map(Into::into),
        presentation_hint: None,
        evaluate_name: None,
        variables_reference: 0,
        named_variables: None,
        indexed_variables: None,
        memory_reference: None,
        declaration_location_reference: None,
        value_location_reference: None,
    }
}

pub(super) fn error_response(message: &str) -> ErrorResponse {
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

pub(super) fn stopped(reason: StoppedEventReason, thread_id: i64) -> StoppedEvent {
    StoppedEvent {
        reason,
        description: None,
        thread_id: Some(thread_id),
        preserve_focus_hint: None,
        text: None,
        all_threads_stopped: Some(true),
        hit_breakpoint_ids: None,
    }
}

pub(super) fn capabilities(text: &str) -> Capabilities {
    serde_json::from_str(text).expect("capabilities fixture")
}

#[derive(Default)]
pub(super) struct Options {
    pub(super) capabilities: Capabilities,
    /// Gives the workspace a database id, so pins and watches are stored.
    pub(super) database: bool,
    pub(super) stored_pins: Option<Pins>,
    pub(super) stored_watches: Option<Vec<&'static str>>,
}

pub(super) struct Harness {
    pub(super) workspace: WindowHandle<MultiWorkspace>,
    pub(super) cx: VisualTestContext,
    pub(super) program: Arc<Mutex<Program>>,
    pub(super) session: Entity<Session>,
    pub(super) client: Arc<DebugAdapterClient>,
    pub(super) running_state: Entity<RunningState>,
}

/// Starts a workspace and one debug session stopped for `reason`, with the Variables pane shown.
pub(super) async fn start(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    program: Program,
    options: Options,
    reason: StoppedEventReason,
) -> Harness {
    start_with_event(executor, cx, program, options, stopped(reason, THREAD)).await
}

pub(super) async fn start_with_event(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    program: Program,
    options: Options,
    event: StoppedEvent,
) -> Harness {
    init_test(cx);
    let fs = FakeFs::new(executor);
    fs.insert_tree(path!("/project"), json!({"src": {"test.cs": "class A {}"}}))
        .await;
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let workspace = init_test_workspace(&project, cx).await;
    workspace
        .update(cx, |workspace, window, cx| {
            workspace.focus_panel::<DebugPanel>(window, cx);
        })
        .unwrap();
    let mut cx = VisualTestContext::from_window(*workspace, cx);

    if options.database {
        workspace
            .update(&mut cx, |multi, _, cx| multi.set_random_database_id(cx))
            .unwrap();
        let workspace_id = workspace
            .update(&mut cx, |multi, _, cx| {
                multi.workspace().read(cx).database_id()
            })
            .unwrap()
            .expect("workspace database id");
        let kvp = cx.update(|_, cx| KeyValueStore::global(cx));
        if let Some(pins) = &options.stored_pins {
            kvp.write_kvp(pins_key(workspace_id), pins.to_json().unwrap())
                .await
                .unwrap();
        }
        if let Some(watches) = &options.stored_watches {
            kvp.write_kvp(
                crate::session::running::watches::watches_key(workspace_id),
                serde_json::to_string(watches).unwrap(),
            )
            .await
            .unwrap();
        }
    }

    let program = Arc::new(Mutex::new(program));
    let (session, client) = start_session(&workspace, &mut cx, &program, options.capabilities);
    client.fake_event(Events::Stopped(event)).await;
    cx.run_until_parked();
    let running_state = show_variables(workspace, &mut cx);
    Harness {
        workspace,
        cx,
        program,
        session,
        client,
        running_state,
    }
}

/// Starts one more debug session in `workspace`, not stopped yet.
pub(super) fn start_session(
    workspace: &WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestContext,
    program: &Arc<Mutex<Program>>,
    capabilities: Capabilities,
) -> (Entity<Session>, Arc<DebugAdapterClient>) {
    let program = program.clone();
    let session = start_debug_session(workspace, cx, move |client| {
        client.on_request::<Initialize, _>({
            let capabilities = capabilities.clone();
            move |_, _| Ok(capabilities.clone())
        });
        client.on_request::<Threads, _>(|_, _| {
            Ok(dap::ThreadsResponse {
                threads: vec![dap::Thread {
                    id: THREAD,
                    name: "Main".into(),
                }],
            })
        });
        client.on_request::<StackTrace, _>(|_, _| {
            Ok(dap::StackTraceResponse {
                stack_frames: vec![StackFrame {
                    id: 1,
                    name: "Main".into(),
                    source: Some(dap::Source {
                        name: Some("test.cs".into()),
                        path: Some(path!("/project/src/test.cs").into()),
                        source_reference: None,
                        presentation_hint: None,
                        origin: None,
                        sources: None,
                        adapter_data: None,
                        checksums: None,
                    }),
                    line: 1,
                    column: 1,
                    end_line: None,
                    end_column: None,
                    can_restart: None,
                    instruction_pointer_reference: None,
                    module_id: None,
                    presentation_hint: None,
                }],
                total_frames: None,
            })
        });
        client.on_request::<Scopes, _>(|_, _| {
            Ok(dap::ScopesResponse {
                scopes: vec![Scope {
                    name: "Locals".into(),
                    presentation_hint: Some(dap::ScopePresentationHint::Locals),
                    variables_reference: 1,
                    named_variables: None,
                    indexed_variables: None,
                    expensive: false,
                    source: None,
                    line: None,
                    column: None,
                    end_line: None,
                    end_column: None,
                }],
            })
        });
        client.on_request::<dap::requests::ConfigurationDone, _>(|_, _| Ok(()));
        client.on_request::<dap::requests::Continue, _>(|_, _| {
            Ok(dap::ContinueResponse {
                all_threads_continued: Some(true),
            })
        });
        client.on_request::<dap::requests::Next, _>(|_, _| Ok(()));
        client.on_request::<dap::requests::Variables, _>({
            let program = program.clone();
            move |_, arguments| {
                let mut program = program.lock().unwrap();
                program
                    .variable_requests
                    .push(arguments.variables_reference);
                Ok(dap::VariablesResponse {
                    variables: program.variables(arguments.variables_reference),
                })
            }
        });
        client.on_request::<SetVariable, _>({
            let program = program.clone();
            move |_, arguments| {
                let mut program = program.lock().unwrap();
                program.set_variable_requests.push((
                    arguments.variables_reference,
                    arguments.name.clone(),
                    arguments.value.clone(),
                ));
                let path = program
                    .path_of(arguments.variables_reference)
                    .ok_or_else(|| error_response("unknown reference"))?;
                let row = program
                    .rows
                    .get_mut(&path)
                    .and_then(|rows| rows.iter_mut().find(|row| row.name == arguments.name))
                    .ok_or_else(|| error_response("unknown member"))?;
                row.value = arguments.value.clone();
                program.generation += 1;
                let mut response: dap::SetVariableResponse = serde_json::from_value(
                    serde_json::from_str::<serde_json::Value>(SHARPDBG_SET_VARIABLE)
                        .expect("setVariable fixture")["body"]
                        .clone(),
                )
                .expect("setVariable body");
                response.value = arguments.value;
                Ok(response)
            }
        });
        client.on_request::<Evaluate, _>({
            let program = program.clone();
            move |_, arguments| {
                let mut program = program.lock().unwrap();
                program
                    .evaluate_requests
                    .push((arguments.expression.clone(), arguments.context));
                match program.evaluations.get(&arguments.expression) {
                    Some(Ok(response)) => Ok(response.clone()),
                    Some(Err(message)) => Err(error_response(message)),
                    None => Ok(evaluate_response("0", Some("int"))),
                }
            }
        });
        client.on_request::<ExceptionInfo, _>({
            let program = program.clone();
            move |_, arguments| {
                let mut program = program.lock().unwrap();
                program.exception_info_requests.push(arguments.thread_id);
                if program.exception_info.is_empty() {
                    return Err(error_response("no exception"));
                }
                match program.exception_info.remove(0) {
                    Ok(response) => Ok(response),
                    Err(message) => Err(error_response(&message)),
                }
            }
        });
    })
    .unwrap();
    let client = session.update(cx, |session, _| session.adapter_client().unwrap());
    (session, client)
}

pub(super) fn evaluate_response(result: &str, type_: Option<&str>) -> EvaluateResponse {
    EvaluateResponse {
        result: result.into(),
        type_: type_.map(Into::into),
        presentation_hint: None,
        variables_reference: 0,
        named_variables: None,
        indexed_variables: None,
        memory_reference: None,
        value_location_reference: None,
    }
}

/// Makes `session` the active session of the debug panel, shows its Variables pane and focuses its list.
pub(super) fn activate_session(
    workspace: WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestContext,
    session: &Entity<Session>,
) -> Entity<RunningState> {
    let session_id = session.read_with(cx, |session, _| session.session_id());
    workspace
        .update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                let panel = workspace.panel::<DebugPanel>(cx).expect("debug panel");
                panel.update(cx, |panel, cx| {
                    panel.activate_session_by_id(session_id, window, cx)
                });
            });
        })
        .unwrap();
    cx.run_until_parked();
    show_variables(workspace, cx)
}

/// Shows the Variables pane of the active session and focuses its list.
pub(super) fn show_variables(
    workspace: WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestContext,
) -> Entity<RunningState> {
    let running_state = crate::tests::active_debug_session_panel(workspace, cx).update_in(
        cx,
        |item, window, cx| {
            cx.focus_self(window);
            let running = item.running_state().clone();
            let variable_list = running.update(cx, |state, cx| {
                state.activate_item(DebuggerPaneItem::Variables, window, cx);
                state.variable_list().clone()
            });
            variable_list.update(cx, |_, cx| cx.focus_self(window));
            running
        },
    );
    cx.run_until_parked();
    running_state
}

impl Harness {
    pub(super) fn list(&mut self) -> Entity<VariableList> {
        self.running_state
            .read_with(&self.cx, |state, _| state.variable_list().clone())
    }

    pub(super) fn dispatch(&mut self, action: &dyn Action) {
        let list = self.list();
        list.update(&mut self.cx, |_, cx| cx.dispatch_action(action));
        self.cx.run_until_parked();
    }

    pub(super) fn select(&mut self, name: &str, occurrence: usize) {
        let list = self.list();
        list.update(&mut self.cx, |list, cx| {
            list.select_named(name, occurrence, cx)
        });
    }

    pub(super) fn expand(&mut self, name: &str, occurrence: usize) {
        self.select(name, occurrence);
        self.dispatch(&ExpandSelectedEntry);
    }

    /// Selects the row and runs `TogglePin` on it.
    pub(super) fn toggle_pin(&mut self, name: &str, occurrence: usize) {
        self.select(name, occurrence);
        self.dispatch(&TogglePin);
    }

    /// Name, value as shown, type suffix and pin mark of every row.
    pub(super) fn rows(&mut self) -> Vec<(String, String, Option<String>, bool)> {
        let list = self.list();
        list.read_with(&self.cx, |list, cx| list.row_displays(cx))
    }

    /// The row called `name` (the `occurrence`-th from the top).
    pub(super) fn row(
        &mut self,
        name: &str,
        occurrence: usize,
    ) -> (String, String, Option<String>, bool) {
        self.rows()
            .into_iter()
            .filter(|row| row.0 == name)
            .nth(occurrence)
            .unwrap_or_else(|| panic!("no row {name} #{occurrence}"))
    }

    pub(super) fn emit_variables_event(&mut self) {
        self.session
            .update(&mut self.cx, |_, cx| cx.emit(SessionEvent::Variables));
        self.cx.run_until_parked();
    }

    pub(super) fn workspace_id(&mut self) -> workspace::WorkspaceId {
        self.workspace
            .update(&mut self.cx, |multi, _, cx| {
                multi.workspace().read(cx).database_id()
            })
            .unwrap()
            .expect("workspace database id")
    }

    /// The pins a session started now would start with.
    pub(super) async fn pins_of_new_session(&mut self) -> Pins {
        let program = self.program.clone();
        let workspace = self.workspace;
        let (_session, client) = start_session(
            &workspace,
            &mut self.cx,
            &program,
            capabilities(SHARPDBG_CAPABILITIES),
        );
        client
            .fake_event(Events::Stopped(stopped(
                StoppedEventReason::Breakpoint,
                THREAD,
            )))
            .await;
        self.cx.run_until_parked();
        let running = show_variables(workspace, &mut self.cx);
        let list = running.read_with(&self.cx, |state, _| state.variable_list().clone());
        list.read_with(&self.cx, |list, _| list.pins().clone())
    }

    pub(super) fn stored(&mut self, key: String) -> Option<String> {
        let kvp = self.cx.update(|_, cx| KeyValueStore::global(cx));
        kvp.read_kvp(&key).unwrap()
    }
}

fn names(rows: &[(String, String, Option<String>, bool)]) -> Vec<&str> {
    rows.iter().map(|row| row.0.as_str()).collect()
}

fn sharpdbg_program() -> Program {
    Program::from_fixtures(SHARPDBG_TREE, SHARPDBG_LOCALS)
}

fn netcoredbg_program() -> Program {
    Program::from_fixtures(NETCOREDBG_TREE, NETCOREDBG_LOCALS)
}

fn database_options(capabilities: &str) -> Options {
    Options {
        capabilities: capabilities_of(capabilities),
        database: true,
        ..Default::default()
    }
}

fn capabilities_of(text: &str) -> Capabilities {
    capabilities(text)
}

fn pins_of(keys: &[(&str, &str)]) -> Pins {
    let mut pins = Pins::default();
    for (type_name, member) in keys {
        pins.toggle(type_name, member);
    }
    pins
}

// Criterion 1 and 8: the type next to the value.

async fn type_suffix_is_shown_for_rows_with_a_type(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
    program: Program,
    capabilities: &str,
    tag: (&str, Option<&str>),
) {
    let mut harness = start(
        executor,
        cx,
        program,
        Options {
            capabilities: capabilities_of(capabilities),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;

    let count = harness.row("count", 0);
    assert_eq!(count.1, "2");
    assert_eq!(count.2.as_deref(), Some(": int"));
    assert_eq!(harness.row("order", 0).2, None);

    harness.expand("order", 0);
    let tag_row = harness.row("Tag", 0);
    assert_eq!(tag_row.1, tag.0);
    assert_eq!(tag_row.2.as_deref(), tag.1);
}

#[gpui::test]
async fn type_suffix_is_shown_for_rows_with_a_type_sharpdbg(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    type_suffix_is_shown_for_rows_with_a_type(
        executor,
        cx,
        sharpdbg_program(),
        SHARPDBG_CAPABILITIES,
        ("\"LBL-7\" x3", Some(": DebugVarsApp.Label")),
    )
    .await;
}

#[gpui::test]
async fn type_suffix_is_shown_for_rows_with_a_type_netcoredbg(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    type_suffix_is_shown_for_rows_with_a_type(
        executor,
        cx,
        netcoredbg_program(),
        NETCOREDBG_CAPABILITIES,
        ("{DebugVarsApp.Label}", None),
    )
    .await;
}

#[gpui::test]
async fn rows_without_a_type_are_unchanged(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    // Synthetic: an adapter that sends no `type`.
    let program = Program::synthetic(&[
        ("", vec![("point", "{Point}", None), ("count", "2", None)]),
        ("point", vec![("X", "1", None), ("Y", "2", None)]),
    ]);
    let mut harness = start(
        executor,
        cx,
        program,
        Options::default(),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("point", 0);

    assert_eq!(
        harness.rows(),
        vec![
            ("Locals".to_string(), String::new(), None, false),
            ("point".to_string(), "{Point}".to_string(), None, false),
            ("X".to_string(), "1".to_string(), None, false),
            ("Y".to_string(), "2".to_string(), None, false),
            ("count".to_string(), "2".to_string(), None, false),
        ]
    );
}

// Criteria 2 to 5: pins.

fn expanded_buyer_and_manager(harness: &mut Harness) {
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.expand("Manager", 0);
}

#[gpui::test]
async fn pin_member_lists_it_first_at_every_depth(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    expanded_buyer_and_manager(&mut harness);
    let adapter_order = ["Id", "Name", "Age", "Home", "Manager"];
    let rows = harness.rows();
    let buyer = rows.iter().position(|row| row.0 == "Buyer").unwrap();
    assert_eq!(names(&rows[buyer + 1..buyer + 6]), adapter_order);

    harness.toggle_pin("Name", 0);

    // Pinned first under Buyer and, because both are a Person, under Buyer's Manager too.
    let rows = harness.rows();
    let buyer = rows.iter().position(|row| row.0 == "Buyer").unwrap();
    assert_eq!(
        names(&rows[buyer + 1..buyer + 6]),
        ["Name", "Id", "Age", "Home", "Manager"]
    );
    assert!(rows[buyer + 1].3, "pin icon on the pinned row");
    assert!(!rows[buyer + 2].3);
    let manager = rows.iter().position(|row| row.0 == "Manager").unwrap();
    assert_eq!(names(&rows[manager + 1..manager + 3]), ["Name", "Id"]);
    assert!(rows[manager + 1].3);

    harness.toggle_pin("Name", 0);

    let rows = harness.rows();
    let buyer = rows.iter().position(|row| row.0 == "Buyer").unwrap();
    assert_eq!(names(&rows[buyer + 1..buyer + 6]), adapter_order);
    assert!(rows.iter().all(|row| !row.3), "unpinned");
}

#[gpui::test]
async fn pin_is_by_parent_type_not_by_member_name_alone(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // Synthetic: two objects of different types with members of the same names.
    let program = Program::synthetic(&[
        (
            "",
            vec![("home", "{A}", Some("A")), ("work", "{B}", Some("B"))],
        ),
        (
            "home",
            vec![
                ("Street", "\"x\"", Some("string")),
                ("Zip", "1", Some("int")),
            ],
        ),
        (
            "work",
            vec![
                ("Street", "\"y\"", Some("string")),
                ("Zip", "2", Some("int")),
            ],
        ),
    ]);
    let mut harness = start(
        executor,
        cx,
        program,
        Options::default(),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("home", 0);
    harness.expand("work", 0);

    harness.toggle_pin("Zip", 0);

    let rows = harness.rows();
    let home = rows.iter().position(|row| row.0 == "home").unwrap();
    let work = rows.iter().position(|row| row.0 == "work").unwrap();
    assert_eq!(names(&rows[home + 1..home + 3]), ["Zip", "Street"]);
    assert_eq!(names(&rows[work + 1..work + 3]), ["Street", "Zip"]);
}

#[gpui::test]
async fn pin_menu_hides_for_locals_and_indexers(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("People", 0);
    harness.expand("Buyer", 0);

    let list = harness.list();
    let can_pin = |harness: &mut Harness, name: &str| {
        harness.select(name, 0);
        list.read_with(&harness.cx, |list, _| list.can_pin_selected())
    };
    assert!(!can_pin(&mut harness, "Locals"), "scope row");
    assert!(!can_pin(&mut harness, "order"), "local");
    assert!(!can_pin(&mut harness, "[0]"), "indexer");
    assert!(can_pin(&mut harness, "Name"));
}

#[gpui::test]
async fn pinned_summary_replaces_the_adapter_type_only_value(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[(PERSON, "Name"), (PERSON, "Id")]), cx)
    });
    harness.cx.run_until_parked();

    assert_eq!(harness.row("manager", 0).1, "{Name = \"Grace\", Id = 1}");
    assert_eq!(harness.row("manager", 0).2, None);

    harness.expand("manager", 0);
    assert_eq!(harness.row("manager", 0).1, "{DebugVarsApp.Person}");
}

#[gpui::test]
async fn pinned_summary_works_at_two_depths(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[(PERSON, "Name"), (PERSON, "Id")]), cx)
    });
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.cx.run_until_parked();

    assert_eq!(harness.row("manager", 0).1, "{Name = \"Grace\", Id = 1}");
    assert_eq!(harness.row("Manager", 0).1, "{Name = \"Grace\", Id = 1}");
}

#[gpui::test]
async fn pinned_summary_issues_one_variables_request_per_visible_pinned_object(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    // Synthetic: 5 objects of a type without pins, then 295 objects of a pinned type.
    const OTHERS: usize = 5;
    const PEOPLE: usize = 295;
    let mut locals: Vec<(String, &str, Option<&str>)> = Vec::new();
    for ix in 0..OTHERS {
        locals.push((format!("o{ix:03}"), "{Other}", Some("Other")));
    }
    for ix in 0..PEOPLE {
        locals.push((format!("p{ix:03}"), "{Person}", Some("Person")));
    }
    let mut rows: Vec<(String, Vec<(&str, &str, Option<&str>)>)> = vec![(String::new(), {
        locals
            .iter()
            .map(|(name, value, type_)| (name.as_str(), *value, *type_))
            .collect()
    })];
    for (name, _, _) in &locals {
        rows.push((
            name.clone(),
            vec![
                ("Id", "1", Some("int")),
                ("Name", "\"Ada\"", Some("string")),
            ],
        ));
    }
    let program = Program::synthetic(
        &rows
            .iter()
            .map(|(path, members)| (path.as_str(), members.clone()))
            .collect::<Vec<_>>(),
    );
    let mut harness = start(
        executor,
        cx,
        program,
        Options::default(),
        StoppedEventReason::Pause,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[("Person", "Name")]), cx)
    });
    harness.cx.run_until_parked();

    let object_requests = |harness: &Harness| -> Vec<u64> {
        harness
            .program
            .lock()
            .unwrap()
            .variable_requests
            .iter()
            .copied()
            .filter(|reference| *reference >= 100)
            .collect()
    };
    let first = object_requests(&harness);
    assert!(!first.is_empty(), "visible pinned rows are requested");
    assert!(first.len() < 60, "only the visible rows: {}", first.len());
    let mut unique = first.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), first.len(), "no row is requested twice");
    let program = harness.program.lock().unwrap();
    let measured_row = program.reference(&format!("p{:03}", PEOPLE - 1));
    let other_rows: Vec<u64> = (0..OTHERS)
        .map(|ix| program.reference(&format!("o{ix:03}")))
        .collect();
    drop(program);
    assert!(
        !first.contains(&measured_row),
        "the measured row is not visible"
    );
    assert!(
        other_rows
            .iter()
            .all(|reference| !first.contains(reference)),
        "rows of a type without pins are not requested"
    );

    for _ in 0..3 {
        harness.emit_variables_event();
    }
    assert_eq!(
        object_requests(&harness),
        first,
        "more events, no new request"
    );

    list.read_with(&harness.cx, |list, _| list.scroll_to(250));
    harness.cx.run_until_parked();
    harness.emit_variables_event();
    let after_scroll = object_requests(&harness);
    assert!(
        after_scroll.len() > first.len(),
        "scrolled rows are requested"
    );
    let mut unique = after_scroll.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        after_scroll.len(),
        "no row is requested twice"
    );
    assert!(
        harness.program.lock().unwrap().evaluate_requests.is_empty(),
        "summaries never evaluate"
    );
}

#[gpui::test]
async fn adapter_display_string_wins_over_the_summary(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[("DebugVarsApp.Label", "Code")]), cx)
    });
    harness.expand("order", 0);
    harness.cx.run_until_parked();

    assert_eq!(harness.row("Tag", 0).1, "\"LBL-7\" x3");
    assert_eq!(harness.program.lock().unwrap().requests_for("order/Tag"), 0);
}

#[gpui::test]
async fn pinned_summary_is_used_on_netcoredbg_for_a_type_only_value(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        netcoredbg_program(),
        Options {
            capabilities: capabilities_of(NETCOREDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[("DebugVarsApp.Label", "Code")]), cx)
    });
    harness.expand("order", 0);
    harness.cx.run_until_parked();

    assert_eq!(harness.row("Tag", 0).1, "{Code = \"LBL-7\"}");
}

#[gpui::test]
async fn summary_refreshes_after_set_variable(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    let list = harness.list();
    list.update(&mut harness.cx, |list, cx| {
        list.set_pins(pins_of(&[(PERSON, "Name"), (PERSON, "Id")]), cx)
    });
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.cx.run_until_parked();

    harness.select("Name", 0);
    harness.dispatch(&EditVariable);
    list.update_in(&mut harness.cx, |list, window, cx| {
        list.set_edited_text("\"Zed\"", window, cx)
    });
    harness.dispatch(&menu::Confirm);

    harness.select("Buyer", 0);
    harness.dispatch(&crate::session::running::variable_list::CollapseSelectedEntry);
    harness.cx.run_until_parked();

    assert_eq!(harness.row("Buyer", 0).1, "{Name = \"Zed\", Id = 42}");
    let program = harness.program.lock().unwrap();
    assert_eq!(program.set_variable_requests.len(), 1);
    assert_eq!(program.set_variable_requests[0].1, "Name");
}

#[gpui::test]
async fn pinned_rows_can_be_edited(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.toggle_pin("Name", 0);

    harness.select("Name", 0);
    harness.dispatch(&EditVariable);
    let list = harness.list();
    let edited = list.read_with(&harness.cx, |list, cx| list.edited_text(cx));
    assert_eq!(
        edited.as_deref(),
        Some("\"Ada\""),
        "the editor holds the real value"
    );
    list.update_in(&mut harness.cx, |list, window, cx| {
        list.set_edited_text("\"Zed\"", window, cx)
    });
    harness.dispatch(&menu::Confirm);

    let buyer_reference = {
        let program = harness.program.lock().unwrap();
        program.set_variable_requests.clone()
    };
    assert_eq!(buyer_reference.len(), 1);
    assert_eq!(buyer_reference[0].1, "Name");
    assert_eq!(buyer_reference[0].2, "\"Zed\"");
}

#[gpui::test]
async fn editing_a_row_with_a_type_gives_the_editor_width(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.select("Id", 0);
    harness.dispatch(&EditVariable);
    harness.cx.run_until_parked();

    let bounds = harness.cx.debug_bounds("variable-value-editor");
    assert!(
        bounds.is_some_and(|bounds| bounds.size.width > px(20.)),
        "the value editor has no width: {bounds:?}"
    );
}

// Criterion 4: persistence.

#[gpui::test]
async fn pins_persist_per_workspace(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.toggle_pin("Name", 0);

    let workspace_id = harness.workspace_id();
    let stored = harness.stored(pins_key(workspace_id)).expect("pins stored");
    assert_eq!(Pins::from_json(&stored), pins_of(&[(PERSON, "Name")]));

    // Another session of the same workspace starts with the stored pins.
    let pins = harness.pins_of_new_session().await;
    assert_eq!(pins, pins_of(&[(PERSON, "Name")]));

    // A session of another workspace (another database id) starts with none.
    harness
        .workspace
        .update(&mut harness.cx, |multi, _, cx| {
            multi.set_random_database_id(cx)
        })
        .unwrap();
    assert!(harness.pins_of_new_session().await.is_empty());
}

#[gpui::test]
async fn saved_pins_load_when_the_session_starts(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            database: true,
            stored_pins: Some(pins_of(&[(PERSON, "Name"), (PERSON, "Id")])),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;

    assert_eq!(harness.row("manager", 0).1, "{Name = \"Grace\", Id = 1}");
}

#[gpui::test]
async fn pins_do_not_persist_without_a_workspace_id(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        Options {
            capabilities: capabilities_of(SHARPDBG_CAPABILITIES),
            ..Default::default()
        },
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.toggle_pin("Name", 0);
    harness.toggle_pin("Id", 1);

    let list = harness.list();
    assert_eq!(
        list.read_with(&harness.cx, |list, _| list.pins().clone()),
        pins_of(&[(PERSON, "Name"), (PERSON, "Id")]),
        "kept in memory across toggles"
    );

    // Giving the workspace an id afterwards finds nothing stored under it.
    harness
        .workspace
        .update(&mut harness.cx, |multi, _, cx| {
            multi.set_random_database_id(cx)
        })
        .unwrap();
    let workspace_id = harness.workspace_id();
    assert_eq!(harness.stored(pins_key(workspace_id)), None);
}

#[gpui::test]
async fn clear_pinned_variables_action_clears_store_and_lists(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.toggle_pin("Name", 0);
    let workspace_id = harness.workspace_id();
    assert!(harness.stored(pins_key(workspace_id)).is_some());

    harness.cx.dispatch_action(ClearPinnedVariables);
    harness.cx.run_until_parked();

    assert_eq!(harness.stored(pins_key(workspace_id)), None);
    assert!(harness.rows().iter().all(|row| !row.3));
    let list = harness.list();
    assert!(list.read_with(&harness.cx, |list, _| list.pins().is_empty()));
}

#[gpui::test]
async fn two_sessions_converge_on_stop(executor: BackgroundExecutor, cx: &mut TestAppContext) {
    let mut a = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    let workspace = a.workspace;
    let program = a.program.clone();
    let session_a = a.session.clone();
    let (session_b, client_b) = start_session(
        &workspace,
        &mut a.cx,
        &program,
        capabilities_of(SHARPDBG_CAPABILITIES),
    );
    client_b
        .fake_event(Events::Stopped(stopped(
            StoppedEventReason::Breakpoint,
            THREAD,
        )))
        .await;
    a.cx.run_until_parked();
    let running_b = activate_session(workspace, &mut a.cx, &session_b);
    let list_b = running_b.read_with(&a.cx, |state, _| state.variable_list().clone());

    // Pin in A: its pane has to be the shown one for the action to reach its list.
    a.running_state = activate_session(workspace, &mut a.cx, &session_a);
    a.expand("order", 0);
    a.expand("Buyer", 0);
    a.toggle_pin("Name", 0);
    let workspace_id = a.workspace_id();
    assert!(list_b.read_with(&a.cx, |list, _| list.pins().is_empty()));

    // B reloads the pins when it stops.
    client_b
        .fake_event(Events::Stopped(stopped(StoppedEventReason::Step, THREAD)))
        .await;
    a.cx.run_until_parked();
    assert_eq!(
        list_b.read_with(&a.cx, |list, _| list.pins().clone()),
        pins_of(&[(PERSON, "Name")])
    );

    // A pin made in B keeps the pin made in A.
    a.running_state = activate_session(workspace, &mut a.cx, &session_b);
    a.expand("order", 0);
    a.expand("Buyer", 0);
    a.toggle_pin("Id", 1);
    let stored = Pins::from_json(&a.stored(pins_key(workspace_id)).unwrap());
    assert_eq!(stored, pins_of(&[(PERSON, "Name"), (PERSON, "Id")]));
}

#[gpui::test]
async fn two_pins_made_back_to_back_both_reach_the_store(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);

    // No `run_until_parked` between the two pins: each toggle reads the store before changing it, and
    // the write of the first one runs in the background.
    let list = harness.list();
    harness.select("Name", 0);
    list.update(&mut harness.cx, |_, cx| cx.dispatch_action(&TogglePin));
    harness.select("Age", 0);
    list.update(&mut harness.cx, |_, cx| cx.dispatch_action(&TogglePin));
    harness.cx.run_until_parked();

    let workspace_id = harness.workspace_id();
    let stored = Pins::from_json(&harness.stored(pins_key(workspace_id)).unwrap());
    assert_eq!(stored, pins_of(&[(PERSON, "Name"), (PERSON, "Age")]));
}

#[gpui::test]
async fn a_pin_whose_write_is_still_running_survives_the_next_stop(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);

    let list = harness.list();
    harness.select("Name", 0);
    list.update(&mut harness.cx, |_, cx| cx.dispatch_action(&TogglePin));
    harness.session.update(&mut harness.cx, |_, cx| {
        cx.emit(SessionEvent::Stopped(None));
    });
    harness.cx.run_until_parked();

    assert_eq!(
        list.read_with(&harness.cx, |list, _| list.pins().clone()),
        pins_of(&[(PERSON, "Name")])
    );
}

#[gpui::test]
async fn pinning_the_same_member_twice_unpins_it_and_the_store_follows(
    executor: BackgroundExecutor,
    cx: &mut TestAppContext,
) {
    let mut harness = start(
        executor,
        cx,
        sharpdbg_program(),
        database_options(SHARPDBG_CAPABILITIES),
        StoppedEventReason::Breakpoint,
    )
    .await;
    harness.expand("order", 0);
    harness.expand("Buyer", 0);
    harness.toggle_pin("Name", 0);
    harness.toggle_pin("Name", 0);

    let workspace_id = harness.workspace_id();
    let stored = Pins::from_json(&harness.stored(pins_key(workspace_id)).unwrap());
    assert!(stored.is_empty());
    assert!(harness.rows().iter().all(|row| !row.3));
}
