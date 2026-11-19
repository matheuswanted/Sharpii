use std::{any::TypeId, collections::HashSet};

use anyhow::{Context as _, Result, anyhow};
use dap::Source;
use editor::{Editor, actions::SetNextStatement};
use gpui::{
    App, AsyncWindowContext, DispatchPhase, Entity, EntityId, Global, PromptLevel, WeakEntity,
    Window,
};
use language::{Buffer, Point, ToTreeSitterPoint as _};
use project::debugger::{
    breakpoint_store::BreakpointStore,
    session::{Session, ThreadId},
};
use text::PointUtf16;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::session::DebugSession;

const CSHARP: &str = "CSharp";
const PROMPT_MOVE: &str = "Set Next Statement";
const PROMPT_MOVE_AND_REMEMBER: &str = "Set Next Statement, Don't Ask Again";
const PROMPT_CANCEL: &str = "Cancel";

struct SetNextStatementError;

pub(crate) fn error_notification_id() -> NotificationId {
    NotificationId::unique::<SetNextStatementError>()
}

/// Debug sessions whose user chose not to be asked again about leaving a `try` block. Keyed by the
/// `Session` entity: `SessionId` counts per project, so two windows both have a session 0.
#[derive(Default)]
struct SkippedWarnings(HashSet<EntityId>);

impl Global for SkippedWarnings {}

pub(crate) fn register(
    editor: WeakEntity<Editor>,
    active_session: Entity<DebugSession>,
    enabled: bool,
    window: &mut Window,
) {
    window.on_action_when(
        enabled,
        TypeId::of::<SetNextStatement>(),
        move |_, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            start(&editor, &active_session, window, cx);
        },
    );
}

/// What is read from the editor and the session when the action is dispatched.
struct Request {
    workspace: Entity<Workspace>,
    session: Entity<Session>,
    buffer: Entity<Buffer>,
    thread_id: ThreadId,
    source: Source,
    /// One-based, as the adapter counts.
    line: u64,
}

fn start(
    editor: &WeakEntity<Editor>,
    active_session: &Entity<DebugSession>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(request) = read_request(editor, active_session, cx) else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            let workspace = request.workspace.clone();
            let result = move_next_statement(request, cx).await;
            if let Err(error) = result {
                show_error(&workspace, &error, cx);
            }
        })
        .detach();
}

fn read_request(
    editor: &WeakEntity<Editor>,
    active_session: &Entity<DebugSession>,
    cx: &mut App,
) -> Option<Request> {
    let (workspace, buffer, row) = editor
        .update(cx, |editor, cx| {
            let cursor: Point = editor
                .selections
                .newest(&editor.display_snapshot(cx))
                .head();
            let (buffer, position) = editor.buffer().read(cx).point_to_buffer_point(cursor, cx)?;
            Some((editor.workspace()?, buffer, position.row))
        })
        .ok()??;
    let path = BreakpointStore::abs_path_from_buffer(&buffer, cx)?;
    let running_state = active_session.read(cx).running_state.clone();
    let session = running_state.read(cx).session().clone();
    let thread_id = running_state.read(cx).selected_thread_id()?;
    Some(Request {
        workspace,
        session,
        buffer,
        thread_id,
        source: Source {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            path: Some(path.to_string_lossy().into_owned()),
            source_reference: None,
            presentation_hint: None,
            origin: None,
            sources: None,
            adapter_data: None,
            checksums: None,
        },
        line: u64::from(row) + 1,
    })
}

fn point_from_dap(line: u64, column: u64) -> PointUtf16 {
    PointUtf16::new(
        line.saturating_sub(1) as u32,
        column.saturating_sub(1) as u32,
    )
}

async fn move_next_statement(request: Request, cx: &mut AsyncWindowContext) -> Result<()> {
    let line = request.line;
    let targets = request
        .session
        .update(cx, |session, _| {
            session.goto_targets(request.source.clone(), line)
        })
        .await
        .map_err(adapter_message)?;
    let target = targets
        .first()
        .with_context(|| format!("There is no statement to move to on line {line}"))?;

    let session_key = request.session.entity_id();
    let skipped = cx.update(|_, cx| {
        cx.default_global::<SkippedWarnings>()
            .0
            .contains(&session_key)
    })?;
    let needs_confirmation = if skipped {
        false
    } else {
        let current = current_statement_point(&request, cx).await?;
        cx.update(|_, cx| skips_finally(&request, current, target, cx))?
    };
    if needs_confirmation {
        let answer = cx
            .update(|window, cx| {
                window.prompt(
                    PromptLevel::Warning,
                    "Leaving this try block skips its finally block",
                    Some("The next statement is inside a try block and the target line is outside it."),
                    &[PROMPT_MOVE, PROMPT_MOVE_AND_REMEMBER, PROMPT_CANCEL],
                    cx,
                )
            })?
            .await
            .map_err(|_| anyhow!("The prompt was closed"))?;
        match answer {
            0 => {}
            1 => cx.update(|_, cx| {
                cx.default_global::<SkippedWarnings>().0.insert(session_key);
            })?,
            _ => return Ok(()),
        }
    }

    request
        .session
        .update(cx, |session, _| session.goto(request.thread_id, target.id))
        .await
        .map_err(adapter_message)
}

/// Where the thread is now, when it is in this buffer: zero-based row, UTF-16 column. Asked from the
/// adapter, not read from the cached stack, so the answer is right straight after a step.
async fn current_statement_point(
    request: &Request,
    cx: &mut AsyncWindowContext,
) -> Result<Option<PointUtf16>> {
    let frames = request
        .session
        .update(cx, |session, _| session.top_frames(request.thread_id))
        .await
        .map_err(adapter_message)?;
    let path = request.source.path.as_deref().map(std::path::Path::new);
    Ok(frames.into_iter().next().and_then(|frame| {
        let frame_path = frame.source.as_ref()?.path.as_deref()?;
        (Some(std::path::Path::new(frame_path)) == path)
            .then(|| point_from_dap(frame.line, frame.column))
    }))
}

/// C# only: the thread is in a `try` block with a `finally` and the target is outside it.
fn skips_finally(
    request: &Request,
    current: Option<PointUtf16>,
    target: &dap::GotoTarget,
    cx: &App,
) -> bool {
    let Some(current) = current else {
        return false;
    };
    let snapshot = request.buffer.read(cx).snapshot();
    let target_point =
        snapshot.point_utf16_to_point(point_from_dap(target.line, target.column.unwrap_or(1)));
    let current_point = snapshot.point_utf16_to_point(current);
    let Some(layer) = snapshot.syntax_layer_at(current_point) else {
        return false;
    };
    if layer.language.name().as_ref() != CSHARP {
        return false;
    }
    dotnet::leaves_try_with_finally(
        layer.node(),
        current_point.to_ts_point(),
        target_point.to_ts_point(),
    )
}

/// The adapter's own sentence, without the client's "Request failed: " prefix.
pub(crate) fn adapter_message(error: anyhow::Error) -> anyhow::Error {
    let message = error.to_string();
    anyhow!(
        message
            .strip_prefix("Request failed: ")
            .unwrap_or(&message)
            .to_string()
    )
}

fn show_error(workspace: &Entity<Workspace>, error: &anyhow::Error, cx: &mut AsyncWindowContext) {
    let message = format!("{error:#}");
    log::error!("set next statement: {message}");
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(Toast::new(error_notification_id(), message).autohide(), cx);
    });
}
