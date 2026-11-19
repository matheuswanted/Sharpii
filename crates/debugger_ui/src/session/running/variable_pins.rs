use std::ops::Range;

use db::kvp::KeyValueStore;
use dotnet::Pins;
use gpui::{
    AnyElement, App, Bounds, Context, Empty, IntoElement, Pixels, Point, Task, TaskExt,
    UniformListDecoration, WeakEntity, Window, actions,
};
use util::ResultExt as _;
use workspace::{Workspace, WorkspaceId};

use super::variable_list::VariableList;
use crate::debugger_panel::DebugPanel;

actions!(
    variable_list,
    [
        /// Pins the selected member of an object to the top of its siblings, or unpins it.
        TogglePin
    ]
);

actions!(
    debugger,
    [
        /// Forgets every pinned variable of this project.
        ClearPinnedVariables
    ]
);

pub(crate) fn pins_key(workspace_id: WorkspaceId) -> String {
    let database_id: i64 = workspace_id.into();
    format!("dotnet-debug-pins-{database_id}")
}

fn database_id(workspace: &WeakEntity<Workspace>, cx: &App) -> Option<WorkspaceId> {
    workspace
        .read_with(cx, |workspace, _| workspace.database_id())
        .ok()
        .flatten()
}

/// The pins stored for the project of `workspace`. `None` when the workspace has no database id, so
/// the caller keeps its pins in memory; a missing or unreadable value is no pins.
pub(crate) fn load_pins(workspace: &WeakEntity<Workspace>, cx: &App) -> Option<Pins> {
    let key = pins_key(database_id(workspace, cx)?);
    let stored = KeyValueStore::global(cx).read_kvp(&key).log_err().flatten();
    Some(
        stored
            .map(|text| Pins::from_json(&text))
            .unwrap_or_default(),
    )
}

/// Writes the pins in the background. The task finishes when the write has landed.
pub(crate) fn save_pins(
    workspace: &WeakEntity<Workspace>,
    pins: &Pins,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    let Some(workspace_id) = database_id(workspace, cx) else {
        return Task::ready(Ok(()));
    };
    let key = pins_key(workspace_id);
    let kvp = KeyValueStore::global(cx);
    let text = match pins.to_json() {
        Ok(text) => text,
        Err(error) => return Task::ready(Err(error.into())),
    };
    // Not a background task: those start in any order, and the writes must reach the store in the order they were made.
    cx.spawn(async move |_| kvp.write_kvp(key, text).await)
}

/// Deletes the stored pins of the project and clears the pins of every session of the debug panel.
pub(crate) fn clear_pinned_variables(
    workspace: &mut Workspace,
    _: &ClearPinnedVariables,
    _: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(workspace_id) = workspace.database_id() {
        let key = pins_key(workspace_id);
        let kvp = KeyValueStore::global(cx);
        cx.spawn(async move |_, _| kvp.delete_kvp(key).await)
            .detach_and_log_err(cx);
    }

    let Some(debug_panel) = workspace.panel::<DebugPanel>(cx) else {
        return;
    };
    let lists: Vec<_> = debug_panel
        .read(cx)
        .sessions_with_children
        .keys()
        .map(|session| {
            session
                .read(cx)
                .running_state()
                .read(cx)
                .variable_list()
                .clone()
        })
        .collect();
    for list in lists {
        list.update(cx, |list, cx| list.clear_pins(cx));
    }
}

/// Reports the visible rows of the variable list after layout, so pinned summaries are asked for
/// only for rows on screen. The list also lays out one off-screen row to measure its width, which
/// is why this cannot happen while rendering the rows.
pub(super) struct VisibleRows(pub(super) WeakEntity<VariableList>);

impl UniformListDecoration for VisibleRows {
    fn compute(
        &self,
        visible_range: Range<usize>,
        _bounds: Bounds<Pixels>,
        _scroll_offset: Point<Pixels>,
        _item_height: Pixels,
        _item_count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let list = self.0.clone();
        window.defer(cx, move |_, cx| {
            list.update(cx, |list, cx| {
                list.fetch_pinned_summaries(visible_range, cx)
            })
            .log_err();
        });
        Empty.into_any_element()
    }
}
