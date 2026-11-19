use std::{cell::RefCell, process::ExitStatus, rc::Rc};

use anyhow::Result;
use gpui::{App, Context, Entity, Task, VisualTestContext, Window};
use language::Buffer;
use project::WorktreeId;
use task::{DebugScenario, SharedTaskContext, Shell, SpawnInTerminal};
use terminal_view::terminal_panel::prepare_task_for_spawn;
use workspace::{DebuggerProvider, TerminalProvider, Workspace, notifications::NotificationId};

pub(crate) struct RecordingTerminalProvider(pub Rc<RefCell<Vec<SpawnInTerminal>>>);

impl TerminalProvider for RecordingTerminalProvider {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        self.0.borrow_mut().push(task);
        Task::ready(None)
    }
}

/// Records every scenario a feature asks the debugger to start, and the worktree it asked for.
#[derive(Default)]
pub(crate) struct RecordingDebuggerProvider {
    pub scenarios: Rc<RefCell<Vec<DebugScenario>>>,
    pub worktree_ids: Rc<RefCell<Vec<Option<WorktreeId>>>>,
}

impl DebuggerProvider for RecordingDebuggerProvider {
    fn start_session(
        &self,
        definition: DebugScenario,
        _task_context: SharedTaskContext,
        _active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        self.scenarios.borrow_mut().push(definition);
        self.worktree_ids.borrow_mut().push(worktree_id);
    }

    fn spawn_task_or_modal(
        &self,
        _workspace: &mut Workspace,
        _action: &zed_actions::Spawn,
        _window: &mut Window,
        _cx: &mut Context<Workspace>,
    ) {
    }

    fn task_scheduled(&self, _cx: &mut App) {}

    fn debug_scenario_scheduled(&self, _cx: &mut App) {}

    fn debug_scenario_scheduled_last(&self, _cx: &App) -> bool {
        false
    }

    fn active_thread_state(&self, _cx: &App) -> Option<project::debugger::session::ThreadStatus> {
        None
    }
}

pub(crate) fn toast_shown(
    workspace: &Entity<Workspace>,
    id: &NotificationId,
    cx: &mut VisualTestContext,
) -> bool {
    workspace.read_with(cx, |workspace, _| workspace.has_notification(id))
}

/// What `dotnet` receives as its arguments when the terminal panel runs `task` in `shell`: the
/// task goes through `prepare_task_for_spawn`, and the shell runs the command line it builds
/// with `dotnet` replaced by a `printf` that prints one argument per line.
#[cfg(unix)]
pub(crate) fn argv_through_shell(task: &SpawnInTerminal, shell: &str) -> Vec<String> {
    let prepared = prepare_task_for_spawn(task, &Shell::Program(shell.to_string()), false);
    let command_line = prepared.args.last().expect("the shell gets a command line");
    argv_of_command_line(command_line, shell)
}

/// What `dotnet` receives when `shell` runs `command_line`, which starts with `dotnet`.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
pub(crate) fn argv_of_command_line(command_line: &str, shell: &str) -> Vec<String> {
    let print_arguments = command_line
        .strip_prefix("dotnet")
        .map(|rest| format!("printf '%s\\n'{rest}"))
        .expect("the command line starts with dotnet");
    let output = std::process::Command::new(shell)
        .args(["-c", &print_arguments])
        .output()
        .expect("the shell runs");
    assert!(
        output.status.success(),
        "{shell} failed on {print_arguments}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 output")
        .lines()
        .map(str::to_string)
        .collect()
}
