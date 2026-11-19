use std::{any::TypeId, collections::HashSet, path::Path};

use anyhow::{Context as _, Result, anyhow};
use dap::Source;
use editor::{Editor, actions::SetNextStatement};
use gpui::{
    App, AppContext as _, AsyncWindowContext, DispatchPhase, Entity, EntityId, Global, PromptLevel,
    WeakEntity, Window,
};
use language::{Buffer, Point, ToTreeSitterPoint as _};
use project::debugger::{
    breakpoint_store::BreakpointStore,
    session::{Session, ThreadId},
};
use text::{Bias, PointUtf16, Unclipped};
use workspace::{
    Workspace,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

use crate::session::DebugSession;

const CSHARP: &str = "CSharp";
const PROMPT_MOVE: &str = "Set Next Statement";
const PROMPT_MOVE_AND_REMEMBER: &str = "Set Next Statement, Don't Ask Again";
const PROMPT_CANCEL: &str = "Cancel";
const NOT_IN_THIS_FILE: &str = "The thread is not stopped in this file";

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
    let thread_id = session
        .read(cx)
        .last_stopped_thread()
        .or_else(|| running_state.read(cx).selected_thread_id())?;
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
    let zero_based =
        |one_based: u64| u32::try_from(one_based.saturating_sub(1)).unwrap_or(u32::MAX);
    PointUtf16::new(zero_based(line), zero_based(column))
}

async fn move_next_statement(request: Request, cx: &mut AsyncWindowContext) -> Result<()> {
    let line = request.line;
    let current = current_statement_point(&request, cx).await?;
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
    let needs_confirmation = cx.update(|_, cx| {
        let skipped = cx
            .default_global::<SkippedWarnings>()
            .0
            .contains(&session_key);
        !skipped && skips_finally(&request, current, target, cx)
    })?;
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

/// Where the thread is now: zero-based row, UTF-16 column. Asked from the adapter, not read from the
/// cached stack, so the answer is right straight after a step. The adapter resolves goto targets by
/// file name, so a thread stopped in another file is refused here: the move would land in that file.
/// A failed or empty answer only loses the try warning, so the move goes on.
async fn current_statement_point(
    request: &Request,
    cx: &mut AsyncWindowContext,
) -> Result<Option<PointUtf16>> {
    let frames = request
        .session
        .update(cx, |session, _| session.top_frames(request.thread_id))
        .await;
    let frame = match frames {
        Ok(frames) => frames.into_iter().next(),
        Err(error) => {
            log::warn!("set next statement: could not read the top frame: {error:#}");
            return Ok(None);
        }
    };
    let Some(frame) = frame else {
        return Ok(None);
    };
    let fs = request.workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).fs().clone()
    });
    let buffer_path = request.source.path.as_deref().map(Path::new);
    let frame_path = frame
        .source
        .as_ref()
        .and_then(|source| source.path.as_deref())
        .map(Path::new);
    let (Some(buffer_path), Some(frame_path)) = (buffer_path, frame_path) else {
        return Err(anyhow!(NOT_IN_THIS_FILE));
    };
    let same_file = buffer_path == frame_path
        || match (
            fs.canonicalize(buffer_path).await,
            fs.canonicalize(frame_path).await,
        ) {
            (Ok(buffer_path), Ok(frame_path)) => buffer_path == frame_path,
            _ => false,
        };
    if !same_file {
        return Err(anyhow!(NOT_IN_THIS_FILE));
    }
    Ok(Some(point_from_dap(frame.line, frame.column)))
}

/// C# only: the thread is in a `try` block with a `finally` and the target is outside it. The adapter
/// positions come from the compiled program, so after an edit they can lie outside the buffer.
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
    let to_point = |position: PointUtf16| {
        snapshot.point_utf16_to_point(snapshot.clip_point_utf16(Unclipped(position), Bias::Left))
    };
    let target_point = to_point(point_from_dap(target.line, target.column.unwrap_or(1)));
    let current_point = to_point(current);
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
        workspace.show_notification(error_notification_id(), cx, |cx| {
            cx.new(|cx| MessageNotification::new(message.clone(), cx).copy_text(message))
        });
    });
}
