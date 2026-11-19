use std::{path::PathBuf, process::Stdio, sync::Arc};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, FutureExt as _, StreamExt as _,
    channel::mpsc::{self, UnboundedReceiver, UnboundedSender},
    io::BufReader,
    stream,
};
use gpui::{App, AppContext as _, Global};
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
}

#[derive(Clone)]
pub struct TestLauncher(pub Arc<dyn ProcessLauncher>);

impl Global for TestLauncher {}

pub struct SystemLauncher;

impl ProcessLauncher for SystemLauncher {
    fn launch(&self, invocation: DotnetInvocation, cx: &App) -> Result<RunningProcess> {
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
                BufReader::new(stdout).lines(),
                BufReader::new(stderr).lines(),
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
