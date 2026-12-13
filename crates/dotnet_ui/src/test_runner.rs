use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, FutureExt as _, StreamExt as _,
    channel::mpsc::{self, UnboundedReceiver, UnboundedSender},
    future::Shared,
    io::BufReader,
    stream,
};
use gpui::{App, AppContext as _, Entity, Global, Task};
use project::Project;
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use util::ResultExt as _;

/// One `dotnet` process: its arguments, its directory, and the environment it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotnetInvocation {
    pub arguments: Vec<String>,
    pub directory: PathBuf,
    /// The project's shell environment (it holds the `PATH` that finds `dotnet`) plus anything the
    /// run adds, such as `VSTEST_HOST_DEBUG=1`.
    pub environment: HashMap<String, String>,
}

/// The shell environment of the directory that holds `project_file`: the `PATH` that finds
/// `dotnet` when Zed was not started from a terminal.
pub(crate) fn project_environment(
    project: &Entity<Project>,
    project_file: &Path,
    cx: &mut App,
) -> Shared<Task<HashMap<String, String>>> {
    let directory = project_file.parent().unwrap_or(project_file);
    let task = project.update(cx, |project, cx| {
        project.environment().update(cx, |environment, cx| {
            environment.directory_environment(directory.into(), cx)
        })
    });
    cx.background_spawn(async move { task.await.unwrap_or_default().into_iter().collect() })
        .shared()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessEvent {
    /// One line of stdout or stderr, in arrival order, without the line end.
    Line(String),
    /// The last event: both streams ended and the process was waited for. `None` when it was killed
    /// by a signal.
    Exited(Option<i32>),
}

/// A started process: its events, and the way to end it and everything it started.
pub struct RunningProcess {
    pub events: UnboundedReceiver<ProcessEvent>,
    kill: UnboundedSender<()>,
}

impl RunningProcess {
    pub fn new(events: UnboundedReceiver<ProcessEvent>, kill: UnboundedSender<()>) -> Self {
        Self { events, kill }
    }

    /// A handle that kills the process, for the run that owns the process to give to `Stop`.
    pub fn killer(&self) -> UnboundedSender<()> {
        self.kill.clone()
    }

    /// Kills the process group (Unix) or job (Windows). The `Exited` event still follows.
    pub fn kill(&self) {
        self.kill.unbounded_send(()).ok();
    }
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

fn forward(line: std::io::Result<String>, events: &UnboundedSender<ProcessEvent>) {
    match line {
        Ok(line) => {
            events.unbounded_send(ProcessEvent::Line(line)).ok();
        }
        Err(error) => log::warn!("dotnet output: {error}"),
    }
}

/// The only place a process is started. Production sets `SystemLauncher` in `init`; a test replaces
/// the `TestLauncher` global with one that feeds canned events, so the panel it drives is the
/// production panel.
pub trait ProcessLauncher: Send + Sync {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess>;

    /// For commands whose stdout is one JSON document (`dotnet package list --format json`): the
    /// `Line` events carry stdout only, so a warning on stderr cannot land inside the document.
    fn launch_stdout_only(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        self.launch(invocation, cx)
    }

    /// The process id of the test program a `dotnet test` on the Testing Platform started for the
    /// run that writes to `results_directory`, once it runs.
    fn testing_platform_host(&self, _results_directory: &Path) -> Option<u32> {
        None
    }
}

#[derive(Clone)]
pub struct TestLauncher(pub Arc<dyn ProcessLauncher>);

impl Global for TestLauncher {}

pub struct SystemLauncher;

impl ProcessLauncher for SystemLauncher {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        Self::start(invocation, true, cx)
    }

    fn launch_stdout_only(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
        Self::start(invocation, false, cx)
    }

    fn testing_platform_host(&self, results_directory: &Path) -> Option<u32> {
        let refresh = RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );
        let system = System::new_with_specifics(refresh);
        let command_lines: Vec<(u32, Vec<String>)> = system
            .processes()
            .iter()
            .map(|(process_id, process)| {
                let arguments = process
                    .cmd()
                    .iter()
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect();
                (process_id.as_u32(), arguments)
            })
            .collect();
        dotnet::testing_platform_host(
            command_lines
                .iter()
                .map(|(process_id, arguments)| (*process_id, arguments.as_slice())),
            &results_directory.to_string_lossy(),
        )
    }
}

impl SystemLauncher {
    fn start(
        invocation: DotnetInvocation,
        forward_stderr: bool,
        cx: &App,
    ) -> Result<RunningProcess> {
        let mut command = util::command::new_std_command("dotnet");
        // `std::process::Command` looks the program up in the PATH given to `.env`, not in the
        // parent's, which a GUI app launched from the dock hardly has (proven in the design).
        command
            .args(&invocation.arguments)
            .current_dir(&invocation.directory)
            .envs(&invocation.environment);
        let mut child =
            util::process::Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())
                .context("could not start dotnet")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;
        let (events_sender, events) = mpsc::unbounded();
        let (kill_sender, mut kill_receiver) = mpsc::unbounded::<()>();

        cx.background_spawn(async move {
            let mut lines = stream::select(
                BufReader::new(stdout).lines().boxed(),
                BufReader::new(stderr)
                    .lines()
                    .filter_map(move |line| async move {
                        if forward_stderr {
                            return Some(line);
                        }
                        if let Ok(line) = line {
                            log::warn!("dotnet stderr: {line}");
                        }
                        None
                    })
                    .boxed(),
            );
            let mut killed = false;
            let mut kill_closed = false;
            loop {
                if kill_closed {
                    match lines.next().await {
                        Some(line) => forward(line, &events_sender),
                        None => break,
                    }
                    continue;
                }
                futures::select_biased! {
                    request = kill_receiver.next().fuse() => match request {
                        Some(()) if !killed => {
                            killed = true;
                            child.kill().log_err();
                        }
                        Some(()) => {}
                        None => kill_closed = true,
                    },
                    line = lines.next().fuse() => match line {
                        Some(line) => forward(line, &events_sender),
                        None => break,
                    },
                }
            }
            let code = child.status().await.ok().and_then(|status| status.code());
            events_sender
                .unbounded_send(ProcessEvent::Exited(code))
                .ok();
        })
        .detach();

        Ok(RunningProcess::new(events, kill_sender))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{os::unix::fs::PermissionsExt as _, path::Path};

    use gpui::TestAppContext;

    use super::*;

    /// A directory under the workspace `target` that holds a script named `dotnet`, so that
    /// `SystemLauncher` (which looks the program up in the PATH of the invocation) runs it.
    struct FakeDotnet(PathBuf);

    impl FakeDotnet {
        fn new(name: &str, script: &str) -> Self {
            let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("dotnet-ui-launcher-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&directory).expect("create the script directory");
            let program = directory.join("dotnet");
            std::fs::write(&program, script).expect("write the script");
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("make the script executable");
            Self(directory)
        }

        fn invocation(&self, arguments: &[&str]) -> DotnetInvocation {
            DotnetInvocation {
                arguments: arguments.iter().map(ToString::to_string).collect(),
                directory: self.0.clone(),
                environment: [(
                    "PATH".to_string(),
                    format!("{}:/bin:/usr/bin", self.0.display()),
                )]
                .into_iter()
                .collect(),
            }
        }
    }

    impl Drop for FakeDotnet {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    async fn process_is_alive(process_id: &str) -> bool {
        util::command::new_command("kill")
            .args(["-0", process_id])
            .stderr(util::command::Stdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success())
    }

    async fn kill_process(process_id: &str) {
        util::command::new_command("kill")
            .arg(process_id)
            .status()
            .await
            .log_err();
    }

    #[gpui::test]
    async fn the_launcher_streams_both_outputs_in_the_given_directory_and_reports_the_exit_code(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let fake = FakeDotnet::new(
            "output",
            "#!/bin/sh\necho \"arguments: $*\"\necho \"directory: $(pwd -P)\"\necho \"on stderr\" 1>&2\nexit 3\n",
        );
        let mut process = cx
            .update(|cx| SystemLauncher.launch(fake.invocation(&["test", "--list-tests"]), cx))
            .expect("the script starts");
        let mut lines = Vec::new();
        let mut exit = None;
        while let Some(event) = process.events.next().await {
            match event {
                ProcessEvent::Line(line) => lines.push(line),
                ProcessEvent::Exited(code) => {
                    exit = Some(code);
                    break;
                }
            }
        }
        assert!(
            lines.contains(&"arguments: test --list-tests".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&"on stderr".to_string()), "{lines:?}");
        let directory = std::fs::canonicalize(&fake.0).expect("the directory exists");
        assert!(
            lines.contains(&format!("directory: {}", directory.display())),
            "{lines:?}"
        );
        assert_eq!(exit, Some(Some(3)));
        assert!(
            process.events.next().await.is_none(),
            "Exited is the last event"
        );
    }

    #[gpui::test]
    async fn a_stdout_only_launch_leaves_stderr_out_of_the_lines(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fake = FakeDotnet::new(
            "stdout-only",
            "#!/bin/sh\necho \"warning\" 1>&2\necho \"{}\"\nexit 0\n",
        );
        let mut process = cx
            .update(|cx| SystemLauncher.launch_stdout_only(fake.invocation(&["package"]), cx))
            .expect("the script starts");
        let mut lines = Vec::new();
        let mut exit = None;
        while let Some(event) = process.events.next().await {
            match event {
                ProcessEvent::Line(line) => lines.push(line),
                ProcessEvent::Exited(code) => {
                    exit = Some(code);
                    break;
                }
            }
        }
        assert_eq!(lines, vec!["{}".to_string()]);
        assert_eq!(exit, Some(Some(0)));
    }

    #[gpui::test]
    async fn a_program_that_is_not_on_the_path_is_an_error_not_a_panic(cx: &mut TestAppContext) {
        let invocation = DotnetInvocation {
            arguments: vec!["--version".to_string()],
            directory: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            environment: [("PATH".to_string(), "/nonexistent-directory".to_string())]
                .into_iter()
                .collect(),
        };
        let result = cx.update(|cx| SystemLauncher.launch(invocation, cx));
        let error = result.err().expect("no dotnet on that PATH");
        assert!(
            format!("{error:#}").contains("could not start dotnet"),
            "{error:#}"
        );
    }

    #[gpui::test]
    async fn killing_a_run_kills_the_process_it_started_too(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fake = FakeDotnet::new("kill", "#!/bin/sh\nsleep 120 &\necho \"child $!\"\nwait\n");
        let mut process = cx
            .update(|cx| SystemLauncher.launch(fake.invocation(&["test"]), cx))
            .expect("the script starts");
        let Some(ProcessEvent::Line(line)) = process.events.next().await else {
            panic!("the script prints the id of its child first");
        };
        let child = line
            .strip_prefix("child ")
            .expect("a child line")
            .to_string();
        assert!(
            process_is_alive(&child).await,
            "the child runs before the kill"
        );

        process.kill();
        process.kill();
        let mut exit = None;
        while let Some(event) = process.events.next().await {
            if let ProcessEvent::Exited(code) = event {
                exit = Some(code);
                break;
            }
        }
        assert_eq!(exit, Some(None), "killed by a signal has no exit code");
        // The group is signalled synchronously; give the system a moment to reap the child.
        for _ in 0..50 {
            if !process_is_alive(&child).await {
                return;
            }
            cx.background_executor
                .timer(std::time::Duration::from_millis(100))
                .await;
        }
        kill_process(&child).await;
        panic!("the child of the killed run is still alive");
    }

    #[gpui::test]
    async fn dropping_the_process_kills_it(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fake = FakeDotnet::new("drop", "#!/bin/sh\nsleep 120 &\necho \"child $!\"\nwait\n");
        let mut process = cx
            .update(|cx| SystemLauncher.launch(fake.invocation(&["test"]), cx))
            .expect("the script starts");
        let Some(ProcessEvent::Line(line)) = process.events.next().await else {
            panic!("the script prints the id of its child first");
        };
        let child = line
            .strip_prefix("child ")
            .expect("a child line")
            .to_string();
        drop(process);
        for _ in 0..50 {
            if !process_is_alive(&child).await {
                return;
            }
            cx.background_executor
                .timer(std::time::Duration::from_millis(100))
                .await;
        }
        kill_process(&child).await;
        panic!("the child is still alive after the run was dropped");
    }
    #[test]
    fn the_waiting_test_program_is_found_by_its_results_directory() {
        let results_directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("dotnet-ui-waiting-host-{}", std::process::id()));
        let mut command = util::command::new_std_command("/bin/sh");
        command
            .args(["-c", "sleep 30", "host", "--results-directory"])
            .arg(&results_directory)
            .args(["--dotnet-test-pipe", "/tmp/pipe"]);
        let mut child =
            util::process::Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::null())
                .expect("start the stand-in test program");
        let found = SystemLauncher.testing_platform_host(&results_directory);
        let other = SystemLauncher.testing_platform_host(&results_directory.join("other"));
        child.kill().expect("stop the stand-in test program");
        assert_eq!(found, Some(child.id()));
        assert_eq!(other, None);
    }
}
