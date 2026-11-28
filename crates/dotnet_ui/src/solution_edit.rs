use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use dotnet::{
    SolutionAddOutcome, SolutionPlacement, SolutionRemoveOutcome, classify_sln_add,
    classify_sln_remove, command_line, sln_add_arguments, sln_remove_arguments,
};
use futures::StreamExt as _;
use gpui::{App, AsyncWindowContext, PathPromptOptions, PromptLevel, WeakEntity, Window};
use project::{DirectoryLister, Project};
use util::ResultExt as _;
use workspace::{
    OpenPathPromptMode, OpenPathPromptResult, Workspace, notifications::NotificationId,
};

use crate::{
    build_problems::{output_for_workspace, show_toast},
    new_project::notify_language_server,
    restore::roslyn_servers,
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher, project_environment},
};

const PROJECT_EXTENSIONS: [&str; 3] = ["csproj", "fsproj", "vbproj"];

pub(crate) struct SolutionEditResult;

/// One `dotnet sln` call on a solution file.
#[derive(Debug, Clone)]
struct Edit {
    solution: PathBuf,
    project_file: PathBuf,
    change: Change,
}

#[derive(Debug, Clone)]
enum Change {
    /// `folder`: the solution folder path, `/` separated; `None` is the root of the solution.
    Add { folder: Option<String> },
    /// `name`: what the solution view calls the project.
    Remove { name: String },
}

/// What the run tells the user, and whether the solution file changed.
struct Outcome {
    message: String,
    succeeded: bool,
    changed: bool,
}

impl Outcome {
    fn failed(message: String) -> Self {
        Self {
            message,
            succeeded: false,
            changed: false,
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn last_line(output: &str) -> &str {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

fn is_project_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        PROJECT_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

impl Edit {
    fn arguments(&self) -> Vec<String> {
        let solution = self.solution.to_string_lossy();
        let project = self.project_file.to_string_lossy();
        match &self.change {
            Change::Add { folder } => sln_add_arguments(
                &solution,
                &project,
                match folder {
                    Some(folder) => SolutionPlacement::Folder(folder),
                    None => SolutionPlacement::InRoot,
                },
            ),
            Change::Remove { .. } => sln_remove_arguments(&solution, &project),
        }
    }

    fn title(&self) -> String {
        let solution = file_name(&self.solution);
        match &self.change {
            Change::Add { .. } => format!("Add {} to {solution}", file_name(&self.project_file)),
            Change::Remove { name } => format!("Remove {name} from {solution}"),
        }
    }

    /// The directory `dotnet` runs in: the solution's, so that its `global.json` applies.
    fn directory(&self) -> PathBuf {
        self.solution
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    fn outcome(&self, exit_code: i32, output: &str) -> Outcome {
        let solution = file_name(&self.solution);
        match &self.change {
            Change::Add { .. } => {
                let project = file_name(&self.project_file);
                match classify_sln_add(exit_code, output) {
                    SolutionAddOutcome::Added => Outcome {
                        message: format!("Added {project} to {solution}."),
                        succeeded: true,
                        changed: true,
                    },
                    SolutionAddOutcome::AlreadyPresent => Outcome {
                        message: format!("{project} is already in {solution}."),
                        succeeded: true,
                        changed: false,
                    },
                    SolutionAddOutcome::NotFound => Outcome::failed(format!(
                        "dotnet sln could not find {}. Nothing was added to {solution}.",
                        self.project_file.display()
                    )),
                    SolutionAddOutcome::OtherFailure(detail) => Outcome::failed(format!(
                        "Could not add {project} to {solution}. dotnet sln said: {}",
                        last_line(&detail)
                    )),
                }
            }
            Change::Remove { name } => match classify_sln_remove(exit_code, output) {
                SolutionRemoveOutcome::Removed => Outcome {
                    message: format!(
                        "Removed {name} from {solution}. Its files are still on disk."
                    ),
                    succeeded: true,
                    changed: true,
                },
                SolutionRemoveOutcome::NotInSolution => Outcome::failed(format!(
                    "dotnet sln could not find {name} in {solution}. Nothing was removed."
                )),
                SolutionRemoveOutcome::OtherFailure(detail) => Outcome::failed(format!(
                    "Could not remove {name} from {solution}. dotnet sln said: {}",
                    last_line(&detail)
                )),
            },
        }
    }
}

/// Asks for a project file with the platform's open dialog, then adds it to `solution`: at the
/// root, or in `solution_folder` (`/` separated). Cancelling the dialog does nothing.
pub(crate) fn add_existing_project(
    workspace: WeakEntity<Workspace>,
    solution: PathBuf,
    solution_folder: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(prompt) = workspace
        .update(cx, |workspace, cx| {
            let project = workspace.project().clone();
            let fs = project.read(cx).fs().clone();
            workspace.prompt_for_open_path(
                PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Add".into()),
                },
                DirectoryLister::Local(project, fs),
                OpenPathPromptMode::SelectPath,
                window,
                cx,
            )
        })
        .log_err()
    else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            let Some(OpenPathPromptResult { paths, .. }) = prompt.await.log_err().flatten() else {
                return;
            };
            let Some(project_file) = paths.into_iter().next() else {
                return;
            };
            if !is_project_file(&project_file) {
                cx.update(|_, cx| {
                    show_toast(
                        &workspace,
                        NotificationId::unique::<SolutionEditResult>(),
                        format!(
                            "{} is not a project file (.csproj, .fsproj or .vbproj).",
                            file_name(&project_file)
                        ),
                        false,
                        None,
                        cx,
                    )
                })
                .log_err();
                return;
            }
            let edit = Edit {
                solution,
                project_file,
                change: Change::Add {
                    folder: solution_folder,
                },
            };
            cx.update(|window, cx| start(workspace, edit, window, cx))
                .log_err();
        })
        .detach();
}

/// Asks to confirm, then removes `project_file` from `solution`. The project's files stay on disk;
/// `missing` is whether the project file is gone already.
pub(crate) fn remove_from_solution(
    workspace: WeakEntity<Workspace>,
    solution: PathBuf,
    project_file: PathBuf,
    name: String,
    missing: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let files = if missing {
        "The project file is already missing from disk."
    } else {
        "The project's files stay on disk."
    };
    let answer = window.prompt(
        PromptLevel::Warning,
        &format!("Remove {name} from the solution?"),
        Some(&format!(
            "{} will no longer list it. {files}",
            file_name(&solution)
        )),
        &["Remove", "Cancel"],
        cx,
    );
    window
        .spawn(cx, async move |cx| {
            if answer.await != Ok(0) {
                return;
            }
            let edit = Edit {
                solution,
                project_file,
                change: Change::Remove { name },
            };
            cx.update(|window, cx| start(workspace, edit, window, cx))
                .log_err();
        })
        .detach();
}

fn start(workspace: WeakEntity<Workspace>, edit: Edit, window: &mut Window, cx: &mut App) {
    let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
        show_toast(
            &workspace,
            NotificationId::unique::<SolutionEditResult>(),
            ".NET support is not set up.",
            true,
            None,
            cx,
        );
        return;
    };
    let Some(project) = workspace
        .read_with(cx, |workspace, _| workspace.project().clone())
        .log_err()
    else {
        return;
    };
    let arguments = edit.arguments();
    let environment = project_environment(&project, &edit.solution, cx);
    let output = output_for_workspace(&workspace, cx);
    if let Some(output) = &output {
        output.update(cx, |output, cx| {
            output.begin_run(
                &edit.title(),
                &command_line("dotnet", &[], &arguments),
                Some(&mut *window),
                cx,
            );
        });
    }
    window
        .spawn(cx, async move |cx| {
            let mut environment = environment.await;
            environment.insert("DOTNET_CLI_UI_LANGUAGE".into(), "en".into());
            let invocation = DotnetInvocation {
                arguments,
                directory: edit.directory(),
                environment,
            };
            let outcome = match run_process(&launcher, invocation, output.as_ref(), cx).await {
                Err(error) => Outcome::failed(format!("Could not start dotnet: {error:#}")),
                Ok((None, _)) => Outcome::failed(format!("dotnet was stopped. {}", edit.title())),
                Ok((Some(exit_code), lines)) => edit.outcome(exit_code, &lines.join("\n")),
            };
            if outcome.changed {
                cx.update(|_, cx| notify(&project, &edit, cx).log_err())
                    .log_err();
            }
            cx.update(|_, cx| {
                if let Some(output) = &output {
                    output.update(cx, |output, cx| {
                        output.finish_run(&outcome.message, outcome.succeeded, cx)
                    });
                }
                show_toast(
                    &workspace,
                    NotificationId::unique::<SolutionEditResult>(),
                    outcome.message.clone(),
                    outcome.succeeded,
                    None,
                    cx,
                );
            })
            .log_err();
        })
        .detach();
}

/// Starts the process and reads it to the end: the exit code (`None` when it was killed) and its
/// lines, which also go to the Build Output tab as they arrive.
async fn run_process(
    launcher: &TestLauncher,
    invocation: DotnetInvocation,
    output: Option<&gpui::Entity<crate::build_output_pane::BuildOutputPane>>,
    cx: &mut AsyncWindowContext,
) -> Result<(Option<i32>, Vec<String>)> {
    let mut process = cx.update(|_, cx| launcher.0.launch(invocation, cx))??;
    let mut lines = Vec::new();
    let mut exit_code = None;
    while let Some(event) = process.events.next().await {
        match event {
            ProcessEvent::Line(line) => {
                if let Some(output) = output {
                    cx.update(|_, cx| {
                        output.update(cx, |output, cx| output.append_line(&line, cx))
                    })
                    .log_err();
                }
                lines.push(line);
            }
            ProcessEvent::Exited(code) => {
                exit_code = code;
                break;
            }
        }
    }
    Ok((exit_code, lines))
}

/// Tells Roslyn the solution file changed, the way a file watcher would; a project that was added
/// is also new to it.
fn notify(project: &gpui::Entity<Project>, edit: &Edit, cx: &App) -> Result<()> {
    match edit.change {
        Change::Add { .. } => {
            notify_language_server(project, &edit.project_file, &edit.solution, cx)
        }
        Change::Remove { .. } => {
            let uri = lsp::Uri::from_file_path(&edit.solution)
                .map_err(|()| anyhow!("{} is not a file path", edit.solution.display()))?;
            for server in roslyn_servers(project.read(cx), cx) {
                server.notify::<lsp::notification::DidChangeWatchedFiles>(
                    lsp::DidChangeWatchedFilesParams {
                        changes: vec![lsp::FileEvent::new(
                            uri.clone(),
                            lsp::FileChangeType::CHANGED,
                        )],
                    },
                )?;
            }
            Ok(())
        }
    }
}
