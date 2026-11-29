use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, Subscription, Task,
    WeakEntity, Window,
};
use language::Buffer;
use lsp::{LanguageServer, LanguageServerId};
use project::{LanguageServerLogType, Project, ProjectPath, lsp_store::OpenLspBufferHandle};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;
use workspace::{Workspace, notifications::NotificationId};

use crate::{
    build_problems::{BuildTarget, ToastAction, dismiss_toast, output_for_workspace, show_toast},
    endpoint_lsp::roslyn_server_for_worktree,
    solution_view::active_dotnet_worktree,
};

/// How long a start that was asked for may take to produce a server before the picker stops
/// saying it is starting.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// Roslyn sends `workspace/projectInitializationComplete` about 3 s after it starts on a large
/// solution. If the notification never comes (it was sent before the handler existed), the server
/// counts as loaded after this long.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const ROSLYN_SERVER_NAME: &str = "roslyn";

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
/// dependencies`. The result is the path.
fn unresolved_project(message: &str) -> Option<&str> {
    // Opening a migration designer while it is still excluded from MSBuild makes Roslyn load it
    // momentarily under its miscellaneous file-based project system before the pin reload lands.
    if message.contains("[FileBasedProgramsProjectSystem]")
        || message.contains("roslyn-canonical-misc")
    {
        return None;
    }
    let (_, after) = message.split_once("Project ")?;
    let (path, _) = after.split_once(" has unresolved dependencies")?;
    Some(path)
}

/// The project files a restore from a row covers: `None` is every project of the solution.
pub(crate) fn restore_paths(target: &BuildTarget) -> Option<Vec<String>> {
    match target {
        BuildTarget::Solution(_) => None,
        BuildTarget::Project(project) => Some(vec![project.to_string_lossy().into_owned()]),
        BuildTarget::Folder {
            solution, projects, ..
        } => {
            let directory = solution.parent().unwrap_or(solution);
            Some(
                projects
                    .iter()
                    .map(|project| directory.join(project).to_string_lossy().into_owned())
                    .collect(),
            )
        }
    }
}

/// The worktrees that were already offered a restore in this process. Never reset: the offer
/// comes once per session per worktree, not at every start.
#[derive(Default)]
struct OfferedRestores(HashSet<PathBuf>);

impl Global for OfferedRestores {}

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
        let Some(unresolved) = unresolved_project(message) else {
            return;
        };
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
        let unresolved = Path::new(unresolved);
        let key = self
            .project
            .read(cx)
            .find_worktree(unresolved, cx)
            .map_or_else(
                || unresolved.to_path_buf(),
                |(worktree, _)| worktree.read(cx).abs_path().to_path_buf(),
            );
        if !cx.default_global::<OfferedRestores>().0.insert(key) {
            return;
        }
        let weak_restorer = cx.weak_entity();
        let action: ToastAction = Arc::new(move |window, cx| {
            weak_restorer
                .update(cx, |restorer, cx| restorer.run(None, Some(window), cx))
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

    /// `only` limits the restore to these project files; `None` restores every project the
    /// language server lists.
    pub(crate) fn run(
        &mut self,
        only: Option<Vec<String>>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.running {
            return self.say("A restore is already running.", cx);
        }
        let servers = roslyn_servers(self.project.read(cx), cx);
        if servers.is_empty() {
            return self.say("The C# language server (roslyn) is not running.", cx);
        }
        let root_filter = if only.is_none() {
            let project = self.project.read(cx);
            (project.visible_worktrees(cx).count() > 1)
                .then(|| active_dotnet_worktree(project, cx))
                .flatten()
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        } else {
            None
        };
        self.running = true;
        let output = output_for_workspace(&self.workspace, cx);
        if let Some(output) = &output {
            let scope = match &only {
                Some(paths) if !paths.is_empty() => paths.join(", "),
                _ => root_filter
                    .as_ref()
                    .and_then(|root| root.file_name())
                    .map(|name| format!("{} projects", name.to_string_lossy()))
                    .unwrap_or_else(|| "all solution projects".to_string()),
            };
            output.update(cx, |output, cx| {
                output.begin_run(
                    "Restoring packages",
                    "workspace/_roslyn_restore",
                    window,
                    cx,
                );
                output.append_info_line(&format!("Target: {scope}"), cx);
            });
        }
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
                match restore(server, only.as_deref(), root_filter.as_deref()).await {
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
                dismiss_toast(&this.workspace, NotificationId::unique::<Restoring>(), cx);
                let succeeded = error.is_none() && !failed;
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
                if let Some(output) = output_for_workspace(&this.workspace, cx) {
                    output.update(cx, |output, cx| {
                        output.finish_run(&message, succeeded, cx);
                    });
                }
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

/// Roslyn sends this once it has loaded the solution; until then `workspace/symbol` answers with
/// nothing.
struct ProjectInitializationComplete;

impl lsp::notification::Notification for ProjectInitializationComplete {
    type Params = serde_json::Value;
    const METHOD: &'static str = "workspace/projectInitializationComplete";
}

/// Starts Roslyn without an open editor, keeps the file that did it open until the solution
/// loaded, and knows which Roslyn servers finished loading their solution. One per project,
/// created with its workspace.
pub(crate) struct RoslynHost {
    held: Option<(Entity<Buffer>, OpenLspBufferHandle)>,
    starting: Option<Task<()>>,
    loaded: HashSet<LanguageServerId>,
    _subscription: Subscription,
}

#[derive(Default)]
struct RoslynHosts(HashMap<EntityId, Entity<RoslynHost>>);

impl Global for RoslynHosts {}

impl RoslynHost {
    pub(crate) fn get_or_create(project: &Entity<Project>, cx: &mut App) -> Entity<Self> {
        let project_id = project.entity_id();
        if let Some(existing) = cx
            .try_global::<RoslynHosts>()
            .and_then(|hosts| hosts.0.get(&project_id))
        {
            return existing.clone();
        }
        let host = cx.new(|cx| Self::new(project, cx));
        cx.default_global::<RoslynHosts>()
            .0
            .insert(project_id, host.clone());
        cx.observe_release(project, move |_, cx| {
            cx.global_mut::<RoslynHosts>().0.remove(&project_id);
        })
        .detach();
        host
    }

    fn new(project: &Entity<Project>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(project, Self::on_project_event);
        // A server that runs before the host exists sent its notification unseen.
        let loaded = roslyn_server_ids(project.read(cx), cx).collect();
        Self {
            held: None,
            starting: None,
            loaded,
            _subscription: subscription,
        }
    }

    fn on_project_event(
        &mut self,
        project: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            project::Event::LanguageServerAdded(id, name, _)
                if name.0.as_ref() == ROSLYN_SERVER_NAME =>
            {
                let id = *id;
                self.starting = None;
                let server = project
                    .read(cx)
                    .lsp_store()
                    .read(cx)
                    .language_server_for_id(id);
                if let Some(server) = server {
                    let host = cx.weak_entity();
                    server
                        .on_notification::<ProjectInitializationComplete, _>(move |_, cx| {
                            host.update(cx, |host, cx| host.mark_loaded(id, cx))
                                .log_err();
                        })
                        .detach();
                }
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(LOAD_TIMEOUT).await;
                    this.update(cx, |this, cx| this.mark_loaded(id, cx))
                        .log_err();
                })
                .detach();
                cx.notify();
            }
            project::Event::LanguageServerRemoved(id) => {
                self.loaded.remove(id);
                cx.notify();
            }
            _ => {}
        }
    }

    fn mark_loaded(&mut self, id: LanguageServerId, cx: &mut Context<Self>) {
        if self.loaded.insert(id) {
            self.held = None;
            cx.notify();
        }
    }

    pub(crate) fn is_loaded(&self, id: LanguageServerId) -> bool {
        self.loaded.contains(&id)
    }

    /// True from the moment a start was asked for until the server shows up or the wait ran out.
    pub(crate) fn is_starting(&self) -> bool {
        self.starting.is_some()
    }

    /// Starts Roslyn for the active .NET worktree when none runs for it, by opening one of its
    /// `.cs` files. Does nothing when a start is under way, a server runs, no C# language is
    /// registered yet, or the worktree has no `.cs` file.
    pub(crate) fn ensure_started(&mut self, project: &Entity<Project>, cx: &mut Context<Self>) {
        if self.starting.is_some() {
            return;
        }
        let Some(worktree) = active_dotnet_worktree(project.read(cx), cx) else {
            return;
        };
        let worktree_id = worktree.read(cx).id();
        if roslyn_server_for_worktree(project.read(cx), worktree_id, cx).is_some() {
            return;
        }
        let snapshot = worktree.read(cx).snapshot();
        let Some(path) = snapshot
            .files(false, 0)
            .find(|entry| {
                !entry.is_ignored
                    && !entry.is_external
                    && entry.path.extension() == Some("cs")
                    && !entry
                        .path
                        .components()
                        .any(|component| component == "bin" || component == "obj")
            })
            .map(|entry| entry.path.clone())
        else {
            return;
        };
        let project_path = ProjectPath { worktree_id, path };
        let covered = project
            .read(cx)
            .absolute_path(&project_path, cx)
            .is_some_and(|absolute| {
                project
                    .read(cx)
                    .languages()
                    .language_for_file_path(&absolute)
                    .is_some()
            });
        if !covered {
            return;
        }
        let start = Self::start_with_file(project, project_path, cx);
        self.starting = Some(cx.spawn(async move |this, cx| {
            if start.await.log_err().is_some() {
                cx.background_executor().timer(START_TIMEOUT).await;
                log::warn!(
                    "dotnet: no roslyn server after {} s",
                    START_TIMEOUT.as_secs()
                );
            }
            this.update(cx, |this, cx| {
                this.starting = None;
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    /// Opens `path` and registers it with the language servers, which starts the ones for its
    /// language. The project's host keeps the file open until a Roslyn server finished loading.
    pub(crate) fn start_with_file(
        project: &Entity<Project>,
        path: ProjectPath,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let host = Self::get_or_create(project, cx);
        let opening = project.update(cx, |project, cx| project.open_buffer(path, cx));
        let project = project.clone();
        cx.spawn(async move |cx| hold_opened(opening, project, host, cx).await)
    }
}

async fn hold_opened(
    opening: Task<Result<Entity<Buffer>>>,
    project: Entity<Project>,
    host: Entity<RoslynHost>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let buffer = opening.await?;
    let handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&buffer, cx)
    });
    host.update(cx, |host, _| {
        if host.loaded.is_empty() {
            host.held = Some((buffer, handle));
        }
    });
    Ok(())
}

fn roslyn_server_ids(project: &Project, cx: &App) -> impl Iterator<Item = LanguageServerId> {
    project
        .lsp_store()
        .read(cx)
        .language_server_statuses()
        .filter(|(_, status)| status.name.0.as_ref() == ROSLYN_SERVER_NAME)
        .map(|(id, _)| id)
        .collect::<Vec<_>>()
        .into_iter()
}

/// Every running server named `roslyn`.
pub(crate) fn roslyn_servers(project: &Project, cx: &App) -> Vec<Arc<LanguageServer>> {
    let store = project.lsp_store().read(cx);
    store
        .language_server_statuses()
        .filter(|(_, status)| status.name.0.as_ref() == ROSLYN_SERVER_NAME)
        .filter_map(|(id, _)| store.language_server_for_id(id))
        .collect()
}

/// The project files are poked only after the restore succeeded: reloading after a failed restore
/// would load the same stale state.
async fn restore(
    server: Arc<LanguageServer>,
    only: Option<&[String]>,
    root_filter: Option<&Path>,
) -> Result<RestoreOutcome> {
    let mut projects = server
        .request::<RestorableProjects>((), Duration::from_secs(60))
        .await
        .into_response()?;
    if let Some(only) = only {
        projects.retain(|project| only.contains(project));
    } else if let Some(root) = root_filter {
        let matching: Vec<String> = projects
            .iter()
            .filter(|project| Path::new(project.as_str()).starts_with(root))
            .cloned()
            .collect();
        if !matching.is_empty() {
            projects = matching;
        }
    }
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
    fn unresolved_dependencies_message_names_the_project() {
        let messages: Vec<&str> = LOG_MESSAGES.lines().collect();

        assert!(
            unresolved_project(messages[0]).is_some_and(|path| path.ends_with("/App/App.csproj")),
            "{}",
            messages[0]
        );
        assert!(
            unresolved_project(messages[1]).is_some_and(|path| path.ends_with("/Lib/Lib.csproj")),
            "{}",
            messages[1]
        );
        for message in &messages[2..] {
            assert_eq!(
                unresolved_project(message),
                None,
                "should not offer a restore for: {message}"
            );
        }
        assert_eq!(
            unresolved_project("Successfully completed load of /p/App.csproj"),
            None
        );
    }

    #[test]
    fn unresolved_project_ignores_misc_file_based_programs() {
        assert_eq!(
            unresolved_project(
                "[initialized] [FileBasedProgramsProjectSystem] Project /tmp/roslyn-canonical-misc/20240101_Init.Designer.cs has unresolved dependencies"
            ),
            None
        );
        assert_eq!(
            unresolved_project(
                "[initialized] [LanguageServerProjectSystem] Project /tmp/roslyn-canonical-misc/Misc.csproj has unresolved dependencies"
            ),
            None
        );
        assert_eq!(
            unresolved_project(
                "[initialized] [FileBasedProgramsProjectSystem] Project /repo/App/Migrations/20240101_Init.Designer.cs has unresolved dependencies"
            ),
            None
        );
    }

    #[test]
    fn restore_paths_follow_the_target() {
        // synthetic
        assert_eq!(
            restore_paths(&BuildTarget::Solution(PathBuf::from("/r/S.slnx"))),
            None
        );
        assert_eq!(
            restore_paths(&BuildTarget::Project(PathBuf::from("/r/A/A.csproj"))),
            Some(vec!["/r/A/A.csproj".to_string()])
        );
        assert_eq!(
            restore_paths(&BuildTarget::Folder {
                solution: PathBuf::from("/r/S.slnx"),
                projects: vec!["A/A.csproj".to_string(), "B/B.csproj".to_string()],
                name: "Src".to_string(),
            }),
            Some(vec![
                "/r/A/A.csproj".to_string(),
                "/r/B/B.csproj".to_string()
            ])
        );
    }
}
