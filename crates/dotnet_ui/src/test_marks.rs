use std::path::PathBuf;

use collections::HashMap;
use dotnet::TestState;
use editor::{CodeLensDecoration, CodeLensDecorationRequest, Editor};
use fs::MTime;
use gpui::{App, Entity, EntityId, Global, WeakEntity};
use project::Project;
use text::ToPoint as _;
use ui::{Color, IconName};
use workspace::Workspace;

use crate::test_problems::file_stamp;

const TEST_COMMAND: &str = "dotnet.test.run";

/// The outcome of the test whose name is on `line` of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarkInput {
    pub line: u32,
    pub state: TestState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StoredMark {
    line: u32,
    state: TestState,
    /// The modification time of the file when this mark was set. A mark describes the file as it
    /// was run: an unsaved edit, or a save, ends it without reviving untouched tests in the same file.
    mtime: Option<MTime>,
}

/// The last outcome of each test by panel, file and row: what the code lens of a test method draws
/// before its title.
#[derive(Default)]
pub(crate) struct TestMarks {
    by_panel: HashMap<EntityId, HashMap<PathBuf, Vec<StoredMark>>>,
}

impl Global for TestMarks {}

/// Replaces the marks published by `panel_id`. Unchanged marks keep their recorded `mtime` so a
/// re-list or a single-test run in an edited file never revives stale marks for other tests.
/// The lenses of the open editors are drawn again when something changed.
pub(crate) fn publish(
    panel_id: EntityId,
    inputs: HashMap<PathBuf, Vec<MarkInput>>,
    project: &Entity<Project>,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) {
    let mut changed = false;
    let existing_panel = cx
        .default_global::<TestMarks>()
        .by_panel
        .get(&panel_id)
        .cloned()
        .unwrap_or_default();

    let mut next_panel: HashMap<PathBuf, Vec<StoredMark>> = HashMap::default();
    for (path, mut marks) in inputs {
        marks.sort_by_key(|mark| mark.line);
        let old_marks = existing_panel.get(&path);
        let mut stamp: Option<Option<MTime>> = None;
        let mut stored = Vec::with_capacity(marks.len());
        for mark in marks {
            let mtime = if let Some(previous) =
                old_marks.and_then(|list| list.iter().find(|old| old.line == mark.line))
                && previous.state == mark.state
            {
                previous.mtime
            } else {
                *stamp.get_or_insert_with(|| file_stamp(project, &path, cx))
            };
            stored.push(StoredMark {
                line: mark.line,
                state: mark.state,
                mtime,
            });
        }
        if old_marks != Some(&stored) {
            changed = true;
        }
        next_panel.insert(path, stored);
    }
    if existing_panel
        .keys()
        .any(|path| !next_panel.contains_key(path))
    {
        changed = true;
    }

    let table = cx.default_global::<TestMarks>();
    if next_panel.is_empty() {
        table.by_panel.remove(&panel_id);
    } else {
        table.by_panel.insert(panel_id, next_panel);
    }

    if changed {
        // The caller may be inside an update of the workspace, which the editors are part of.
        cx.defer(move |cx| refresh_editors(&workspace, cx));
    }
}

pub(crate) fn refresh_editors(workspace: &WeakEntity<Workspace>, cx: &mut App) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let editors: Vec<Entity<Editor>> = workspace.read(cx).items_of_type::<Editor>(cx).collect();
    for editor in editors {
        editor.update(cx, |editor, cx| editor.refresh_code_lens_decorations(cx));
    }
}

/// The icon of the lens item that runs a test: `Run Test` and `Run All Tests`, not the items that
/// debug them (they differ in `attachDebugger` only).
pub(crate) fn decorate(
    request: &CodeLensDecorationRequest,
    cx: &App,
) -> Option<CodeLensDecoration> {
    if request.command != TEST_COMMAND {
        return None;
    }
    let debugs = request
        .arguments
        .first()
        .and_then(|argument| argument.get("attachDebugger"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if debugs {
        return None;
    }
    let marks = cx.try_global::<TestMarks>()?;
    let buffer = request.buffer.read(cx);
    if buffer.is_dirty() {
        return None;
    }
    let file = buffer.file()?;
    let path = file.as_local()?.abs_path(cx);
    let current_mtime = file.disk_state().mtime();
    let row = request.position.to_point(&buffer.snapshot()).row;
    let mark = marks
        .by_panel
        .values()
        .filter_map(|by_file| by_file.get(&path))
        .flat_map(|list| list.iter())
        .find(|mark| mark.line == row && mark.mtime == current_mtime)?;
    let (icon, color, tooltip) = match mark.state {
        TestState::Running => (IconName::PlayOutlined, Color::Accent, "Running"),
        TestState::Passed => (IconName::Check, Color::Success, "Passed in the last run"),
        TestState::Failed => (IconName::XCircle, Color::Error, "Failed in the last run"),
        TestState::Skipped | TestState::NotRun => return None,
    };
    Some(CodeLensDecoration {
        icon,
        color,
        tooltip: tooltip.into(),
    })
}

/// Which of the states of the tests on one row a lens shows: failed beats running, which beats passed;
/// passed only when every test on the row ran and passed (skipped tests do not count against it).
pub(crate) fn lens_state(states: &[TestState]) -> Option<TestState> {
    let count = |wanted: TestState| states.iter().filter(|state| **state == wanted).count();
    if states.is_empty() {
        None
    } else if count(TestState::Failed) > 0 {
        Some(TestState::Failed)
    } else if count(TestState::Running) > 0 {
        Some(TestState::Running)
    } else if count(TestState::Passed) > 0
        && count(TestState::Passed) + count(TestState::Skipped) == states.len()
    {
        Some(TestState::Passed)
    } else {
        None
    }
}
