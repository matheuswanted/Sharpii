use std::{sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use gpui::{App, Context, Entity, Subscription, WeakEntity};
use lsp::LanguageServer;
use project::{LanguageServerLogType, Project};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;
use workspace::{Workspace, notifications::NotificationId};

use crate::build_problems::{ToastAction, dismiss_toast, show_toast};

const ROSLYN_SERVER_NAME: &str = "roslyn";

pub(crate) struct RestorableProjects;

impl lsp::request::Request for RestorableProjects {
    type Params = ();
    type Result = Vec<String>;
    const METHOD: &'static str = "workspace/_roslyn_restorableProjects";
}

pub(crate) struct RestoreProjects;

impl lsp::request::Request for RestoreProjects {
    type Params = RestoreParams;
    type Result = RestoreResult;
    const METHOD: &'static str = "workspace/_roslyn_restore";
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreParams {
    pub(crate) project_file_paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RestoreResult {
    pub(crate) success: bool,
}

/// `window/logMessage` text of Roslyn's project system: `... Project <path> has unresolved
/// dependencies`.
fn is_unresolved_dependencies_message(message: &str) -> bool {
    message.contains(" has unresolved dependencies")
}

enum RestoreOutcome {
    Restored,
    Failed,
    NothingToRestore,
}

pub(crate) struct Restoring;
pub(crate) struct RestoreResultToast;
pub(crate) struct UnresolvedDependencies;

/// Asks the C# language server to restore its projects and then reload them. A finished restore
/// alone changes nothing for the server: it does not watch `obj/project.assets.json`, but it does
/// reload a project when told that the project file changed.
pub(crate) struct Restorer {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    running: bool,
    offered: bool,
    _subscription: Subscription,
}

impl Restorer {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&project, Self::on_project_event);
        Self {
            project,
            workspace,
            running: false,
            offered: false,
            _subscription: subscription,
        }
    }

    fn on_project_event(
        &mut self,
        _: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::LanguageServerLog(server_id, LanguageServerLogType::Log(_), message) =
            event
        else {
            return;
        };
        if self.offered || !is_unresolved_dependencies_message(message) {
            return;
        }
        let is_roslyn = self
            .project
            .read(cx)
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .any(|(id, status)| id == *server_id && status.name.0.as_ref() == ROSLYN_SERVER_NAME);
        if !is_roslyn {
            return;
        }
        self.offered = true;
        let weak_restorer = cx.weak_entity();
        let action: ToastAction = Arc::new(move |_, cx| {
            weak_restorer
                .update(cx, |restorer, cx| restorer.run(cx))
                .log_err();
        });
        show_toast(
            &self.workspace,
            NotificationId::unique::<UnresolvedDependencies>(),
            "The C# language server found projects with unresolved dependencies.",
            false,
            Some(("Restore", action)),
            cx,
        );
    }

    pub(crate) fn run(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return self.say("A restore is already running.", cx);
        }
        let servers = roslyn_servers(self.project.read(cx), cx);
        if servers.is_empty() {
            return self.say("The C# language server (roslyn) is not running.", cx);
        }
        self.running = true;
        dismiss_toast(
            &self.workspace,
            NotificationId::unique::<UnresolvedDependencies>(),
            cx,
        );
        show_toast(
            &self.workspace,
            NotificationId::unique::<Restoring>(),
            "Restoring packages...",
            false,
            None,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let mut failed = false;
            let mut restored = false;
            let mut error = None;
            for server in servers {
                match restore(server).await {
                    Ok(RestoreOutcome::Restored) => restored = true,
                    Ok(RestoreOutcome::NothingToRestore) => {}
                    Ok(RestoreOutcome::Failed) => failed = true,
                    Err(request_error) => {
                        error = Some(request_error);
                        break;
                    }
                }
            }
            this.update(cx, |this, cx| {
                this.running = false;
                this.offered = false;
                dismiss_toast(&this.workspace, NotificationId::unique::<Restoring>(), cx);
                let message = match (error, failed, restored) {
                    (Some(error), _, _) => format!("Restore failed: {error:#}"),
                    (None, true, _) => {
                        "Restore failed. The language server log has the details.".to_string()
                    }
                    (None, false, true) => {
                        "Restore finished. The language server is reloading the projects."
                            .to_string()
                    }
                    (None, false, false) => "Nothing to restore.".to_string(),
                };
                this.say(&message, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn say(&self, message: &str, cx: &mut Context<Self>) {
        show_toast(
            &self.workspace,
            NotificationId::unique::<RestoreResultToast>(),
            message,
            true,
            None,
            cx,
        );
    }
}

/// Every running server named `roslyn`.
fn roslyn_servers(project: &Project, cx: &App) -> Vec<Arc<LanguageServer>> {
    let store = project.lsp_store().read(cx);
    store
        .language_server_statuses()
        .filter(|(_, status)| status.name.0.as_ref() == ROSLYN_SERVER_NAME)
        .filter_map(|(id, _)| store.language_server_for_id(id))
        .collect()
}

/// The project files are poked only after the restore succeeded: reloading after a failed restore
/// would load the same stale state.
async fn restore(server: Arc<LanguageServer>) -> Result<RestoreOutcome> {
    let projects = server
        .request::<RestorableProjects>((), Duration::from_secs(60))
        .await
        .into_response()?;
    if projects.is_empty() {
        return Ok(RestoreOutcome::NothingToRestore);
    }
    let result = server
        .request::<RestoreProjects>(
            RestoreParams {
                project_file_paths: projects.clone(),
            },
            Duration::from_secs(600),
        )
        .await
        .into_response()?;
    if !result.success {
        return Ok(RestoreOutcome::Failed);
    }
    let changes = projects
        .iter()
        .map(|path| {
            let uri = lsp::Uri::from_file_path(path)
                .map_err(|()| anyhow!("{path} is not a file path"))?;
            Ok(lsp::FileEvent::new(uri, lsp::FileChangeType::CHANGED))
        })
        .collect::<Result<Vec<_>>>()?;
    server.notify::<lsp::notification::DidChangeWatchedFiles>(
        lsp::DidChangeWatchedFilesParams { changes },
    )?;
    Ok(RestoreOutcome::Restored)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    // Real: Roslyn LS 5.14 answering `workspace/_roslyn_restorableProjects`,
    // `workspace/_roslyn_restore` (success and failure), captured by
    // zed-dotnet-plan/design/proof/W7/lsp_probe.py (the file wraps the exchange as
    // `{params, result, error, ms}`). Sources: design/fixtures/W7/roslyn-restorableProjects.response.json,
    // roslyn-restore.success.json, roslyn-restore.failure.json.
    const RESTORABLE: &str =
        include_str!("../../dotnet/fixtures/roslyn-restorableProjects.response.json");
    const SUCCESS: &str = include_str!("../../dotnet/fixtures/roslyn-restore.success.json");
    const FAILURE: &str = include_str!("../../dotnet/fixtures/roslyn-restore.failure.json");
    // Real: the `window/logMessage` texts of a cold start of Roslyn in a solution with no `obj/`;
    // source: design/fixtures/W7/roslyn-log-messages.window-logMessage.txt.
    const LOG_MESSAGES: &str =
        include_str!("../../dotnet/fixtures/roslyn-log-messages.window-logMessage.txt");

    fn field(text: &str, name: &str) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(text)
            .expect("the fixture is JSON")
            .get(name)
            .cloned()
            .expect("the fixture has the field")
    }

    #[test]
    fn restorable_projects_response_is_a_list_of_paths() {
        let paths: Vec<String> =
            serde_json::from_value(field(RESTORABLE, "result")).expect("a list of paths");

        assert_eq!(paths.len(), 2);
        assert!(paths[0].ends_with("App/App.csproj"), "{paths:?}");
        assert!(paths[1].ends_with("Lib/Lib.csproj"), "{paths:?}");
    }

    #[test]
    fn restore_params_use_camel_case() {
        let params = RestoreParams {
            project_file_paths: vec!["/p/A.csproj".to_string(), "/p/B.csproj".to_string()],
        };

        assert_eq!(
            serde_json::to_string(&params).expect("serializes"),
            r#"{"projectFilePaths":["/p/A.csproj","/p/B.csproj"]}"#
        );
        let recorded = field(SUCCESS, "params");
        assert_eq!(
            serde_json::to_value(RestoreParams {
                project_file_paths: serde_json::from_value(recorded["projectFilePaths"].clone())
                    .expect("paths"),
            })
            .expect("serializes"),
            recorded,
            "the params of the recorded request have this shape"
        );
    }

    #[test]
    fn restore_result_success_and_failure() {
        let success: RestoreResult =
            serde_json::from_value(field(SUCCESS, "result")).expect("a result");
        let failure: RestoreResult =
            serde_json::from_value(field(FAILURE, "result")).expect("a result");

        assert!(success.success);
        assert!(!failure.success);
    }

    #[test]
    fn unresolved_dependencies_message_is_detected() {
        let messages: Vec<&str> = LOG_MESSAGES.lines().collect();

        assert!(
            is_unresolved_dependencies_message(messages[0]),
            "{}",
            messages[0]
        );
        assert!(
            is_unresolved_dependencies_message(messages[1]),
            "{}",
            messages[1]
        );
        for message in &messages[2..] {
            assert!(
                !is_unresolved_dependencies_message(message),
                "should not offer a restore for: {message}"
            );
        }
        assert!(!is_unresolved_dependencies_message(
            "Successfully completed load of /p/App.csproj"
        ));
    }
}
