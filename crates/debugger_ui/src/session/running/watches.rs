use db::kvp::KeyValueStore;
use editor::Editor;
use gpui::{
    App, AppContext as _, Entity, TaskExt, TextStyleRefinement, WeakEntity, Window, actions,
};
use ui::{SharedString, TextSize};
use util::ResultExt as _;
use workspace::{Workspace, WorkspaceId};

actions!(
    variable_list,
    [
        /// Edits the expression of the selected watch.
        EditWatchExpression
    ]
);

pub(crate) fn watches_key(workspace_id: WorkspaceId) -> String {
    let database_id: i64 = workspace_id.into();
    format!("dotnet-debug-watches-{database_id}")
}

fn database_id(workspace: &WeakEntity<Workspace>, cx: &App) -> Option<WorkspaceId> {
    workspace
        .read_with(cx, |workspace, _| workspace.database_id())
        .ok()
        .flatten()
}

/// The watch expressions stored for the project of `workspace`, in the order they were added.
/// A workspace without a database id, a missing value or a bad one gives no watches.
pub(crate) fn load_watches(workspace: &WeakEntity<Workspace>, cx: &App) -> Vec<SharedString> {
    let Some(workspace_id) = database_id(workspace, cx) else {
        return Vec::new();
    };
    let stored = KeyValueStore::global(cx)
        .read_kvp(&watches_key(workspace_id))
        .log_err()
        .flatten();
    stored
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).log_err())
        .unwrap_or_default()
        .into_iter()
        .map(SharedString::from)
        .collect()
}

pub(crate) fn save_watches(
    workspace: &WeakEntity<Workspace>,
    expressions: &[SharedString],
    cx: &mut App,
) {
    let Some(workspace_id) = database_id(workspace, cx) else {
        return;
    };
    let Some(text) = serde_json::to_string(expressions).log_err() else {
        return;
    };
    let key = watches_key(workspace_id);
    let kvp = KeyValueStore::global(cx);
    // Not a background task: those start in any order, and the writes must reach the store in the order they were made.
    cx.spawn(async move |_| kvp.write_kvp(key, text).await)
        .detach_and_log_err(cx);
}

/// The single-line "Add watch expression" editor under the variable list. It does not take focus,
/// unlike the inline value editor.
pub(crate) fn create_watch_input(window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text("Add watch expression", window, cx);
        editor.set_use_autoclose(false);
        editor.set_show_gutter(false, cx);
        editor.set_show_wrap_guides(false, cx);
        editor.set_show_indent_guides(false, cx);
        editor.set_text_style_refinement(TextStyleRefinement {
            font_size: Some(
                TextSize::XSmall
                    .rems(cx)
                    .to_pixels(window.rem_size())
                    .into(),
            ),
            ..Default::default()
        });
        editor
    })
}
