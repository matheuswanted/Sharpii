use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use dotnet::{
    NewArguments, ParameterForm, ParameterKind, SolutionAddOutcome, SolutionFormat,
    SolutionPlacement, Template, TemplateGroup, TemplateKind, TemplateParameter, classify_sln_add,
    command_line, effective_solution, group_templates, new_arguments, new_solution_arguments,
    parse_template_cache, parse_template_table, pick_template, sln_add_arguments, split_parameters,
    template_cache_path, validate_name,
};
use fs::Fs;
use futures::{StreamExt as _, channel::mpsc::UnboundedSender, future::Shared};
use gpui::{
    Action as _, App, AppContext as _, AsyncWindowContext, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, IntoElement, PromptLevel, SharedString, Subscription,
    Task, UniformListScrollHandle, WeakEntity, Window, actions, rems, uniform_list,
};
use project::Project;
use serde::Deserialize;
use ui::{
    Button, ButtonStyle, Checkbox, ContextMenu, ContextMenuEntry, Disclosure, DocumentationSide,
    DropdownMenu, DropdownStyle, IconPosition, ListItem, ListItemSpacing, Tooltip, prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{ModalView, OpenMode, Workspace, notifications::NotificationId};

use crate::{
    build_output_pane::BuildOutputPane,
    build_problems::{
        BuildAction, BuildTarget, RunBuildAction, ToastAction, dismiss_toast, output_for_workspace,
        show_toast,
    },
    restore::roslyn_servers,
    solution_view::{active_dotnet_worktree, active_solution_worktree, stored_solution_file},
    test_runner::{DotnetInvocation, ProcessEvent, TestLauncher, project_environment},
};

actions!(
    dotnet,
    [
        /// Opens the New Solution dialog: creates a solution, optionally with a first project
        /// from a `dotnet new` template, and offers to open it.
        NewSolution,
    ]
);

/// Opens the New Project dialog: adds a project from a `dotnet new` template to a solution. With
/// no data it targets the solution of the active .NET folder.
#[derive(
    Clone, Debug, Default, PartialEq, Deserialize, gpui::private::schemars::JsonSchema, gpui::Action,
)]
#[action(namespace = dotnet)]
#[serde(default)]
#[schemars(crate = "gpui::private::schemars")]
pub struct NewProject {
    /// The solution file the project is added to.
    pub solution: Option<PathBuf>,
    /// The solution folder, `/` separated, the project goes into. Without it the project goes to
    /// the root of `solution`.
    pub solution_folder: Option<String>,
}

pub(crate) struct NewProjectProgress;
pub(crate) struct NewProjectResult;
pub(crate) struct NewProjectMessage;

const LANGUAGE_ENGLISH: (&str, &str) = ("DOTNET_CLI_UI_LANGUAGE", "en");
const CLI_HOME_VARIABLE: &str = "DOTNET_CLI_HOME";
const FRAMEWORK_PARAMETER: &str = "Framework";
const TEMPLATE_LIST_ARGUMENTS: [&str; 3] = ["new", "list", "--columns-all"];

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace
            .register_action(|workspace, action: &NewProject, window, cx| {
                open_new_project(workspace, action, window, cx);
            })
            .register_action(|workspace, _: &NewSolution, window, cx| {
                open_new_solution(workspace, window, cx);
            });
    })
    .detach();
}

// ---------------------------------------------------------------------------------------------
// Opening the dialog
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// From the palette: no flag, the SDK mirrors the directory layout.
    Default,
    /// From the solution row.
    InRoot,
    /// From a solution folder row.
    Folder(String),
}

impl Placement {
    fn as_solution_placement(&self) -> SolutionPlacement<'_> {
        match self {
            Self::Default => SolutionPlacement::Default,
            Self::InRoot => SolutionPlacement::InRoot,
            Self::Folder(folder) => SolutionPlacement::Folder(folder),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    Project {
        solution: PathBuf,
        placement: Placement,
    },
    Solution,
}

/// The solution file the build commands would use for the active .NET folder.
fn active_solution(project: &Project, cx: &App) -> Option<PathBuf> {
    let (_, snapshot, files) = active_solution_worktree(project, cx)?;
    let root = snapshot.abs_path().to_path_buf();
    let chosen = stored_solution_file(&root, cx);
    let file = effective_solution(&files, chosen.as_deref())?;
    Some(root.join(file))
}

fn say(
    workspace: &Workspace,
    message: &str,
    action: Option<(&'static str, ToastAction)>,
    cx: &mut Context<Workspace>,
) {
    let weak = cx.weak_entity();
    let _ = workspace;
    show_toast(
        &weak,
        NotificationId::unique::<NewProjectMessage>(),
        message,
        action.is_none(),
        action,
        cx,
    );
}

fn open_new_project(
    workspace: &mut Workspace,
    action: &NewProject,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    if !project.read(cx).is_local() {
        return say(
            workspace,
            "New Project works on local projects only.",
            None,
            cx,
        );
    }
    let (solution, placement) = match &action.solution {
        Some(solution) => {
            let placement = match &action.solution_folder {
                Some(folder) if !folder.is_empty() => Placement::Folder(folder.clone()),
                _ => Placement::InRoot,
            };
            (solution.clone(), placement)
        }
        None => match active_solution(project.read(cx), cx) {
            Some(solution) => (solution, Placement::Default),
            None => {
                let new_solution: ToastAction = Arc::new(|window, cx| {
                    window.dispatch_action(NewSolution.boxed_clone(), cx);
                });
                return say(
                    workspace,
                    "No solution found in this project. Create one first.",
                    Some(("New Solution", new_solution)),
                    cx,
                );
            }
        },
    };
    let Some(solution_directory) = solution.parent().map(Path::to_path_buf) else {
        return say(workspace, "The solution file has no directory.", None, cx);
    };
    let folder_directory = match &placement {
        Placement::Folder(folder) => Some(
            folder
                .split('/')
                .filter(|segment| !segment.is_empty())
                .fold(solution_directory.clone(), |directory, segment| {
                    directory.join(segment)
                }),
        ),
        _ => None,
    };
    let location = solution_directory;
    let mode = Mode::Project {
        solution,
        placement,
    };
    open_modal(workspace, mode, location, folder_directory, window, cx);
}

fn open_new_solution(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().clone();
    if !project.read(cx).is_local() {
        return say(
            workspace,
            "New Solution works on local projects only.",
            None,
            cx,
        );
    }
    let location = active_dotnet_worktree(project.read(cx), cx)
        .or_else(|| project.read(cx).visible_worktrees(cx).next())
        .and_then(|worktree| worktree.read(cx).abs_path().parent().map(Path::to_path_buf))
        .unwrap_or_else(|| paths::home_dir().clone());
    open_modal(workspace, Mode::Solution, location, None, window, cx);
}

fn open_modal(
    workspace: &mut Workspace,
    mode: Mode,
    location: PathBuf,
    folder_directory: Option<PathBuf>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let weak_workspace = cx.weak_entity();
    let project = workspace.project().clone();
    workspace.toggle_modal(window, cx, move |window, cx| {
        NewProjectModal::new(
            weak_workspace,
            project,
            mode,
            location,
            folder_directory,
            window,
            cx,
        )
    });
}

// ---------------------------------------------------------------------------------------------
// Template data
// ---------------------------------------------------------------------------------------------

/// What the dialog knows about the templates of the SDK in force.
#[derive(Debug)]
pub(crate) struct Loaded {
    pub(crate) templates: Vec<Template>,
    /// Project templates only.
    pub(crate) groups: Vec<TemplateGroup>,
    /// `false` when the cache could not be read and the list comes from `dotnet new list`.
    pub(crate) options_available: bool,
    /// The folder on disk that corresponds to the solution folder the dialog was opened on.
    pub(crate) folder_directory: Option<PathBuf>,
}

enum Loading {
    Loading,
    Failed(String),
    Ready(Arc<Loaded>),
}

fn last_line(lines: &[String]) -> Option<&str> {
    lines
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
}

struct Finished {
    lines: Vec<String>,
    /// `None` when the process was killed.
    exit_code: Option<i32>,
}

/// Starts `invocation` through the launcher and reads it to the end. `control` gets the killer,
/// so that Stop reaches the process.
async fn run_process(
    launcher: &TestLauncher,
    invocation: DotnetInvocation,
    control: Option<&Arc<Mutex<RunControl>>>,
    cx: &mut AsyncWindowContext,
    mut on_line: impl FnMut(&str, &mut AsyncWindowContext),
) -> Result<Finished> {
    let mut process = cx.update(|_, cx| launcher.0.launch(invocation, cx))??;
    if let Some(control) = control {
        if let Ok(mut control) = control.lock() {
            control.attach(process.killer());
        }
    }
    let mut lines = Vec::new();
    let mut exit_code = None;
    while let Some(event) = process.events.next().await {
        match event {
            ProcessEvent::Line(line) => {
                on_line(&line, cx);
                lines.push(line);
            }
            ProcessEvent::Exited(code) => {
                exit_code = code;
                break;
            }
        }
    }
    Ok(Finished { lines, exit_code })
}

fn invocation(
    arguments: Vec<String>,
    directory: &Path,
    environment: &HashMap<String, String>,
) -> DotnetInvocation {
    DotnetInvocation {
        arguments,
        directory: directory.to_path_buf(),
        environment: environment.clone(),
    }
}

async fn read_cache(
    fs: &Arc<dyn Fs>,
    version: &str,
    environment: &HashMap<String, String>,
) -> Result<dotnet::TemplateCatalog> {
    let cli_home = environment.get(CLI_HOME_VARIABLE).map(PathBuf::from);
    let path = template_cache_path(version, paths::home_dir(), cli_home.as_deref());
    let text = fs
        .load(&path)
        .await
        .with_context(|| format!("could not read {}", path.display()))?;
    Ok(parse_template_cache(&text)?)
}

fn project_groups(groups: Vec<TemplateGroup>) -> Vec<TemplateGroup> {
    groups
        .into_iter()
        .filter(|group| group.kind == TemplateKind::Project)
        .collect()
}

/// The SDK version in force for `directory` (`dotnet --version` honours `global.json`), the
/// cache file of that version, and `dotnet new list` when the cache cannot be used.
async fn load_templates(
    launcher: Option<TestLauncher>,
    environment: Shared<Task<HashMap<String, String>>>,
    fs: Arc<dyn Fs>,
    directory: PathBuf,
    folder_directory: Option<PathBuf>,
    cx: &mut AsyncWindowContext,
) -> Result<Loaded, String> {
    let launcher = launcher.ok_or_else(|| ".NET support is not set up.".to_string())?;
    let mut environment = environment.await;
    environment.insert(LANGUAGE_ENGLISH.0.into(), LANGUAGE_ENGLISH.1.into());
    let folder_directory = match folder_directory {
        Some(candidate) if fs.is_dir(&candidate).await => Some(candidate),
        _ => None,
    };

    let version_arguments = vec!["--version".to_string()];
    let version_command = command_line("dotnet", &[], &version_arguments);
    let version = run_process(
        &launcher,
        invocation(version_arguments, &directory, &environment),
        None,
        cx,
        |_, _| {},
    )
    .await;
    let version = match version {
        Ok(finished) if finished.exit_code == Some(0) => {
            last_line(&finished.lines).map(str::to_string)
        }
        _ => None,
    };
    let cache = match &version {
        Some(version) => read_cache(&fs, version, &environment).await,
        None => Err(anyhow!("`{version_command}` did not print a version")),
    };
    let cache_error = match cache {
        Ok(catalog) => {
            let groups = project_groups(group_templates(&catalog.templates));
            return Ok(Loaded {
                templates: catalog.templates,
                groups,
                options_available: true,
                folder_directory,
            });
        }
        Err(error) => format!("{error:#}"),
    };

    let list_arguments: Vec<String> = TEMPLATE_LIST_ARGUMENTS.map(str::to_string).to_vec();
    let list_command = command_line("dotnet", &[], &list_arguments);
    let listing = run_process(
        &launcher,
        invocation(list_arguments, &directory, &environment),
        None,
        cx,
        |_, _| {},
    )
    .await
    .map_err(|error| format!("`{list_command}` could not run: {error:#}"))?;
    let groups = project_groups(parse_template_table(&listing.lines.join("\n")));
    if listing.exit_code != Some(0) || groups.is_empty() {
        let detail = last_line(&listing.lines).unwrap_or("no output");
        return Err(format!(
            "`{list_command}` failed ({detail}). The template cache failed first: {cache_error}"
        ));
    }
    Ok(Loaded {
        templates: Vec::new(),
        groups,
        options_available: false,
        folder_directory,
    })
}

// ---------------------------------------------------------------------------------------------
// The dialog
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanguageFilter {
    CSharp,
    FSharp,
    VisualBasic,
    All,
}

impl LanguageFilter {
    const ALL: [Self; 4] = [Self::CSharp, Self::FSharp, Self::VisualBasic, Self::All];

    fn label(self) -> &'static str {
        match self {
            Self::CSharp => "C#",
            Self::FSharp => "F#",
            Self::VisualBasic => "VB",
            Self::All => "All languages",
        }
    }

    fn language(self) -> Option<&'static str> {
        match self {
            Self::CSharp => Some("C#"),
            Self::FSharp => Some("F#"),
            Self::VisualBasic => Some("VB"),
            Self::All => None,
        }
    }

    fn accepts(self, group: &TemplateGroup) -> bool {
        self.language().is_none_or(|language| {
            group
                .languages
                .iter()
                .any(|candidate| candidate == language)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    /// New Solution only: a solution with no project.
    EmptySolution,
    /// An index into `Loaded::groups`.
    Group(usize),
}

fn group_matches(group: &TemplateGroup, query: &str) -> bool {
    let haystack = format!(
        "{} {} {}",
        group.name,
        group.short_names.join(" "),
        group.classifications.join(" ")
    )
    .to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|word| haystack.contains(word))
}

pub(crate) struct NewProjectModal {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    pub(crate) mode: Mode,
    loading: Loading,
    pub(crate) search: Entity<InputField>,
    pub(crate) name: Entity<InputField>,
    pub(crate) solution_name: Entity<InputField>,
    pub(crate) location: Entity<InputField>,
    pub(crate) language_filter: LanguageFilter,
    pub(crate) entries: Vec<Entry>,
    pub(crate) selected: Option<Entry>,
    scroll_handle: UniformListScrollHandle,
    pub(crate) language: Option<String>,
    pub(crate) framework: Option<String>,
    pub(crate) template: Option<Template>,
    pub(crate) form: ParameterForm,
    /// What the user chose for bool and choice parameters, by symbol name.
    pub(crate) values: HashMap<String, String>,
    pub(crate) text_inputs: HashMap<String, Entity<InputField>>,
    advanced_open: bool,
    pub(crate) restore: bool,
    pub(crate) same_directory: bool,
    pub(crate) create_git: bool,
    pub(crate) format: SolutionFormat,
    initial_location: String,
    /// The name the template proposed; a name equal to it counts as not edited.
    applied_name: String,
    pub(crate) name_error: Option<SharedString>,
    pub(crate) solution_name_error: Option<SharedString>,
    pub(crate) target_error: Option<SharedString>,
    pub(crate) message: Option<SharedString>,
    creating: Option<Task<()>>,
    _load_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for NewProjectModal {}
impl ModalView for NewProjectModal {}

impl Focusable for NewProjectModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}

impl NewProjectModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        mode: Mode,
        location: PathBuf,
        folder_directory: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputField::new(window, cx, "Search templates")
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(1)
        });
        let solution_name = cx.new(|cx| {
            InputField::new(window, cx, "Solution name")
                .label("Solution name")
                .tab_index(2)
        });
        let name = cx.new(|cx| {
            InputField::new(window, cx, "Project name")
                .label(if mode == Mode::Solution {
                    "Project name"
                } else {
                    "Name"
                })
                .tab_index(3)
        });
        let initial_location = location.to_string_lossy().into_owned();
        let location_field = cx.new(|cx| {
            InputField::new(window, cx, "Location")
                .label("Location")
                .tab_index(4)
        });
        location_field.update(cx, |field, cx| {
            field.set_text(&initial_location, window, cx)
        });

        let mut subscriptions = Vec::new();
        for field in [&search, &solution_name, &name, &location_field] {
            let editor = field.read(cx).editor().clone();
            let weak = cx.weak_entity();
            let field = field.clone();
            subscriptions.push(editor.subscribe(
                Box::new(move |event, window, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        let field = field.clone();
                        weak.update(cx, |this, cx| this.field_edited(&field, window, cx))
                            .ok();
                    }
                }),
                window,
                cx,
            ));
        }

        let mut this = Self {
            workspace,
            project,
            mode,
            loading: Loading::Loading,
            search,
            name,
            solution_name,
            location: location_field,
            language_filter: LanguageFilter::CSharp,
            entries: Vec::new(),
            selected: None,
            scroll_handle: UniformListScrollHandle::new(),
            language: None,
            framework: None,
            template: None,
            form: ParameterForm {
                shown: Vec::new(),
                advanced: Vec::new(),
            },
            values: HashMap::default(),
            text_inputs: HashMap::default(),
            advanced_open: false,
            restore: true,
            same_directory: false,
            create_git: false,
            format: SolutionFormat::Slnx,
            initial_location,
            applied_name: String::new(),
            name_error: None,
            solution_name_error: None,
            target_error: None,
            message: None,
            creating: None,
            _load_task: None,
            _subscriptions: subscriptions,
        };
        this.start_loading(location, folder_directory, window, cx);
        this
    }

    fn start_loading(
        &mut self,
        directory: PathBuf,
        folder_directory: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let launcher = cx.try_global::<TestLauncher>().cloned();
        let environment = project_environment(&self.project, &directory.join("dotnet"), cx);
        let fs = self.project.read(cx).fs().clone();
        self._load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result =
                load_templates(launcher, environment, fs, directory, folder_directory, cx).await;
            this.update_in(cx, |this, window, cx| this.loaded(result, window, cx))
                .log_err();
        }));
    }

    fn loaded(
        &mut self,
        result: Result<Loaded, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Err(error) => self.loading = Loading::Failed(error),
            Ok(loaded) => {
                if let Some(directory) = &loaded.folder_directory
                    && self.location.read(cx).text(cx) == self.initial_location
                {
                    let text = directory.to_string_lossy().into_owned();
                    self.location
                        .update(cx, |field, cx| field.set_text(&text, window, cx));
                }
                self.loading = Loading::Ready(Arc::new(loaded));
                self.refresh_entries(window, cx);
            }
        }
        cx.notify();
    }

    fn loaded_templates(&self) -> Option<&Arc<Loaded>> {
        match &self.loading {
            Loading::Ready(loaded) => Some(loaded),
            _ => None,
        }
    }

    fn selected_group(&self) -> Option<(Arc<Loaded>, usize)> {
        let loaded = self.loaded_templates()?.clone();
        match self.selected? {
            Entry::Group(index) => Some((loaded, index)),
            Entry::EmptySolution => None,
        }
    }

    fn field_edited(
        &mut self,
        field: &Entity<InputField>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *field == self.search {
            self.refresh_entries(window, cx);
        } else {
            self.target_error = None;
            self.message = None;
            self.revalidate(cx);
        }
        cx.notify();
    }

    /// Rebuilds the visible list from the query and the language filter, keeping the selection
    /// when it is still listed.
    pub(crate) fn refresh_entries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loaded) = self.loaded_templates().cloned() else {
            return;
        };
        let query = self.search.read(cx).text(cx);
        let mut entries = Vec::new();
        if self.mode == Mode::Solution && group_matches_text("Empty solution", &query) {
            entries.push(Entry::EmptySolution);
        }
        for (index, group) in loaded.groups.iter().enumerate() {
            if self.language_filter.accepts(group) && group_matches(group, &query) {
                entries.push(Entry::Group(index));
            }
        }
        let keep = self.selected.filter(|selected| entries.contains(selected));
        let next = keep.or_else(|| entries.first().copied());
        self.entries = entries;
        if next != self.selected || self.template.is_none() {
            self.select_entry(next, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn select_entry(
        &mut self,
        entry: Option<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = entry;
        if let Some(position) =
            entry.and_then(|entry| self.entries.iter().position(|e| *e == entry))
        {
            self.scroll_handle
                .scroll_to_item(position, gpui::ScrollStrategy::Nearest);
        }
        if let Some((loaded, index)) = self.selected_group()
            && let Some(group) = loaded.groups.get(index)
        {
            self.language = self
                .language_filter
                .language()
                .filter(|language| {
                    group
                        .languages
                        .iter()
                        .any(|candidate| candidate == language)
                })
                .map(str::to_string)
                .or_else(|| group.default_language.clone());
            if !self
                .framework
                .as_ref()
                .is_some_and(|framework| group.frameworks.contains(framework))
            {
                self.framework = group.frameworks.first().cloned();
            }
        } else {
            self.language = None;
            self.framework = None;
        }
        self.pick_template(window, cx);
    }

    /// Picks the identity for the language and framework and rebuilds the parameter list. Values
    /// the user changed stay for the parameters that the new identity still has.
    pub(crate) fn pick_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for parameter in self.form.shown.iter().chain(&self.form.advanced) {
            if let Some(input) = self.text_inputs.get(&parameter.name) {
                let text = input.read(cx).text(cx).trim().to_string();
                if !text.is_empty() && parameter.default_value.as_deref() != Some(text.as_str()) {
                    self.values.insert(parameter.name.clone(), text);
                }
            }
        }
        let template = self.selected_group().and_then(|(loaded, index)| {
            let group = loaded.groups.get(index)?;
            pick_template(
                &loaded.templates,
                group,
                self.language.as_deref(),
                self.framework.as_deref(),
            )
            .cloned()
        });
        self.form = template
            .as_ref()
            .map(split_parameters)
            .unwrap_or(ParameterForm {
                shown: Vec::new(),
                advanced: Vec::new(),
            });
        let names: Vec<&str> = self
            .form
            .shown
            .iter()
            .chain(&self.form.advanced)
            .map(|parameter| parameter.name.as_str())
            .collect();
        self.values.retain(|name, _| names.contains(&name.as_str()));

        let mut text_inputs = HashMap::default();
        let parameters: Vec<TemplateParameter> = self
            .form
            .shown
            .iter()
            .chain(&self.form.advanced)
            .filter(|parameter| {
                matches!(parameter.kind, ParameterKind::Text | ParameterKind::Integer)
            })
            .cloned()
            .collect();
        for (offset, parameter) in parameters.into_iter().enumerate() {
            let label = parameter_label(&parameter);
            let placeholder = parameter
                .default_value
                .clone()
                .unwrap_or_else(|| parameter.name.clone());
            let initial = self
                .values
                .get(&parameter.name)
                .cloned()
                .or_else(|| parameter.default_value.clone())
                .unwrap_or_default();
            let input = cx.new(|cx| {
                InputField::new(window, cx, &placeholder)
                    .label(label)
                    .tab_index(20 + offset as isize)
            });
            input.update(cx, |input, cx| input.set_text(&initial, window, cx));
            text_inputs.insert(parameter.name.clone(), input);
        }
        self.text_inputs = text_inputs;

        let proposed = template
            .as_ref()
            .map(|template| template.default_name.clone())
            .unwrap_or_default();
        let current = self.name.read(cx).text(cx);
        if (current.is_empty() || current == self.applied_name) && current != proposed {
            self.name
                .update(cx, |field, cx| field.set_text(&proposed, window, cx));
        }
        self.applied_name = proposed;
        self.template = template;
        self.revalidate(cx);
        cx.notify();
    }

    fn revalidate(&mut self, cx: &mut Context<Self>) {
        let name = self.name.read(cx).text(cx);
        self.name_error = (!name.is_empty())
            .then(|| validate_name(&name).err())
            .flatten()
            .map(|error| SharedString::from(error.to_string()));
        let solution_name = self.solution_name.read(cx).text(cx);
        self.solution_name_error = (!solution_name.is_empty())
            .then(|| validate_name(&solution_name).err())
            .flatten()
            .map(|error| SharedString::from(error.to_string()));
        for (field, error) in [
            (&self.name, self.name_error.clone()),
            (&self.solution_name, self.solution_name_error.clone()),
            (&self.location, self.target_error.clone()),
        ] {
            field.update(cx, |field, cx| field.set_error(error, cx));
        }
    }

    fn has_project(&self) -> bool {
        self.selected_group().is_some()
    }

    pub(crate) fn set_value(&mut self, name: &str, value: &str, cx: &mut Context<Self>) {
        self.values.insert(name.to_string(), value.to_string());
        self.message = None;
        cx.notify();
    }

    pub(crate) fn choose_framework(
        &mut self,
        framework: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.framework = Some(framework);
        self.pick_template(window, cx);
    }

    pub(crate) fn choose_language(
        &mut self,
        language: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.language = Some(language);
        self.pick_template(window, cx);
    }

    pub(crate) fn choose_language_filter(
        &mut self,
        filter: LanguageFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.language_filter = filter;
        self.refresh_entries(window, cx);
    }

    fn move_selection(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let position = self
            .selected
            .and_then(|selected| self.entries.iter().position(|entry| *entry == selected));
        let next = match position {
            Some(position) => position
                .saturating_add_signed(step)
                .min(self.entries.len() - 1),
            None => 0,
        };
        let entry = self.entries.get(next).copied();
        self.select_entry(entry, window, cx);
    }

    // -----------------------------------------------------------------------------------------
    // The plan: what Create runs
    // -----------------------------------------------------------------------------------------

    fn location_path(&self, cx: &App) -> Result<PathBuf, String> {
        let text = self.location.read(cx).text(cx);
        let text = text.trim();
        if text.is_empty() {
            return Err("Choose a location.".to_string());
        }
        let path = PathBuf::from(text);
        if !path.is_absolute() {
            return Err("The location must be an absolute path.".to_string());
        }
        Ok(path)
    }

    /// The parameters the user set, in form order: bool and choice values from the controls, text
    /// from the fields. `new_arguments` drops the ones equal to the default.
    fn chosen_parameters(&self, cx: &App) -> Result<Vec<(TemplateParameter, String)>, String> {
        let mut chosen = Vec::new();
        for parameter in self.form.shown.iter().chain(&self.form.advanced) {
            let value = match parameter.kind {
                ParameterKind::Bool | ParameterKind::Choice => {
                    self.values.get(&parameter.name).cloned()
                }
                ParameterKind::Text | ParameterKind::Integer => self
                    .text_inputs
                    .get(&parameter.name)
                    .map(|input| input.read(cx).text(cx).trim().to_string()),
            };
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                continue;
            };
            if parameter.kind == ParameterKind::Integer && value.parse::<i64>().is_err() {
                return Err(format!(
                    "{} must be a whole number.",
                    parameter_label(parameter)
                ));
            }
            chosen.push((parameter.clone(), value));
        }
        Ok(chosen)
    }

    fn project_arguments(
        &self,
        name: &str,
        output_directory: &Path,
        no_restore: bool,
        cx: &App,
    ) -> Result<Vec<String>, String> {
        let (loaded, index) = self
            .selected_group()
            .ok_or_else(|| "Choose a template.".to_string())?;
        let group = loaded
            .groups
            .get(index)
            .ok_or_else(|| "Choose a template.".to_string())?;
        let short_name = self
            .template
            .as_ref()
            .and_then(|template| template.short_names.first().map(String::as_str))
            .unwrap_or_else(|| group.short_name());
        let language = self
            .language
            .as_deref()
            .filter(|language| group.default_language.as_deref() != Some(*language));
        // What `dotnet new` runs without `-f`: the newest identity for the language.
        let default_framework =
            pick_template(&loaded.templates, group, self.language.as_deref(), None).and_then(
                |template| {
                    template
                        .parameters
                        .iter()
                        .find(|parameter| parameter.name == FRAMEWORK_PARAMETER)
                        .and_then(|parameter| parameter.default_value.as_deref())
                },
            );
        let framework = self
            .framework
            .as_deref()
            .filter(|framework| Some(*framework) != default_framework);
        let chosen = self.chosen_parameters(cx)?;
        let output = output_directory.to_string_lossy();
        Ok(new_arguments(&NewArguments {
            short_name,
            name: Some(name),
            output: Some(&output),
            language,
            framework,
            parameters: chosen
                .iter()
                .map(|(parameter, value)| (parameter, value.as_str()))
                .collect(),
            no_restore,
            dry_run: false,
            force: false,
        }))
    }

    pub(crate) fn plan(&self, cx: &App) -> Result<Plan, String> {
        if self.loaded_templates().is_none() {
            return Err("The templates are still loading.".to_string());
        }
        let location = self.location_path(cx)?;
        let name = self.name.read(cx).text(cx);
        match &self.mode {
            Mode::Project {
                solution,
                placement,
            } => {
                validate_name(&name).map_err(|error| error.to_string())?;
                let working_directory = solution
                    .parent()
                    .ok_or_else(|| "The solution file has no directory.".to_string())?
                    .to_path_buf();
                let output_directory = location.join(&name);
                let arguments = self.project_arguments(&name, &output_directory, true, cx)?;
                Ok(Plan {
                    title: format!("New project {name}"),
                    solution: None,
                    git_init: None,
                    project: Some(ProjectStep {
                        name,
                        arguments,
                        working_directory,
                        output_directory,
                        solution: solution.clone(),
                        placement: placement.clone(),
                        restore_with_language_server: self.restore,
                        notify_language_server: true,
                    }),
                    open: None,
                })
            }
            Mode::Solution => {
                let solution_name = self.solution_name.read(cx).text(cx);
                validate_name(&solution_name).map_err(|error| error.to_string())?;
                let solution_directory = location.join(&solution_name);
                let solution_file =
                    solution_directory.join(format!("{solution_name}.{}", self.format.as_str()));
                let solution_step = SolutionStep {
                    arguments: new_solution_arguments(
                        &solution_name,
                        self.format,
                        &solution_directory.to_string_lossy(),
                    ),
                    working_directory: location,
                    directory: solution_directory.clone(),
                    file: solution_file.clone(),
                };
                let project = if self.has_project() {
                    validate_name(&name).map_err(|error| error.to_string())?;
                    let output_directory = if self.same_directory {
                        solution_directory.clone()
                    } else {
                        solution_directory.join(&name)
                    };
                    let arguments =
                        self.project_arguments(&name, &output_directory, !self.restore, cx)?;
                    Some(ProjectStep {
                        name,
                        arguments,
                        working_directory: solution_directory.clone(),
                        output_directory,
                        solution: solution_file,
                        placement: Placement::Default,
                        restore_with_language_server: false,
                        notify_language_server: false,
                    })
                } else {
                    None
                };
                Ok(Plan {
                    title: format!("New solution {solution_name}"),
                    git_init: self.create_git.then(|| solution_directory.clone()),
                    open: Some(solution_directory),
                    solution: Some(solution_step),
                    project,
                })
            }
        }
    }

    /// The command the dialog shows at the bottom, and where its result lands.
    fn preview(&self, cx: &App) -> Option<(String, String)> {
        let plan = self.plan(cx).ok()?;
        let (arguments, path) = match (&plan.project, &plan.solution) {
            (Some(project), _) => (&project.arguments, &project.output_directory),
            (None, Some(solution)) => (&solution.arguments, &solution.directory),
            (None, None) => return None,
        };
        Some((
            command_line("dotnet", &[], arguments),
            path.to_string_lossy().into_owned(),
        ))
    }

    // -----------------------------------------------------------------------------------------
    // Create
    // -----------------------------------------------------------------------------------------

    pub(crate) fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating.is_some() {
            return;
        }
        let plan = match self.plan(cx) {
            Ok(plan) => plan,
            Err(message) => {
                self.message = Some(message.into());
                cx.notify();
                return;
            }
        };
        self.message = None;
        let fs = self.project.read(cx).fs().clone();
        self.creating = Some(cx.spawn_in(window, async move |this, cx| {
            let problem = precheck(&fs, &plan).await;
            this.update_in(cx, |this, window, cx| {
                this.creating = None;
                match problem {
                    Some(problem) => {
                        this.target_error = Some(problem.into());
                        this.revalidate(cx);
                        cx.notify();
                    }
                    None => {
                        cx.emit(DismissEvent);
                        start_run(
                            this.workspace.clone(),
                            this.project.clone(),
                            plan,
                            window,
                            cx,
                        );
                    }
                }
            })
            .log_err();
        }));
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.create(window, cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.focus_handle(cx).is_focused(window) {
            self.move_selection(1, window, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search.focus_handle(cx).is_focused(window) {
            self.move_selection(-1, window, cx);
        } else {
            cx.propagate();
        }
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select as Solution Location".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(mut paths) = paths.await.ok().and_then(Result::ok).flatten() else {
                return;
            };
            let Some(path) = paths.pop() else { return };
            this.update_in(cx, |this, window, cx| {
                let text = path.to_string_lossy().into_owned();
                this.location
                    .update(cx, |field, cx| field.set_text(&text, window, cx));
            })
            .log_err();
        })
        .detach();
    }
}

#[cfg(test)]
impl NewProjectModal {
    pub(crate) fn entry_names(&self) -> Vec<String> {
        let groups = self.loaded_templates().map(|loaded| loaded.groups.clone());
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::EmptySolution => Some("Empty solution".to_string()),
                Entry::Group(index) => groups.as_ref()?.get(*index).map(|group| group.name.clone()),
            })
            .collect()
    }

    pub(crate) fn entry_for(&self, short_name: &str) -> Option<Entry> {
        let loaded = self.loaded_templates()?;
        self.entries.iter().copied().find(|entry| match entry {
            Entry::EmptySolution => false,
            Entry::Group(index) => loaded
                .groups
                .get(*index)
                .is_some_and(|group| group.short_names.iter().any(|name| name == short_name)),
        })
    }

    pub(crate) fn options_available(&self) -> Option<bool> {
        self.loaded_templates()
            .map(|loaded| loaded.options_available)
    }

    pub(crate) fn load_error(&self) -> Option<&str> {
        match &self.loading {
            Loading::Failed(error) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn frameworks(&self) -> Vec<String> {
        self.selected_group()
            .and_then(|(loaded, index)| {
                loaded
                    .groups
                    .get(index)
                    .map(|group| group.frameworks.clone())
            })
            .unwrap_or_default()
    }
}

fn group_matches_text(haystack: &str, query: &str) -> bool {
    let haystack = haystack.to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|word| haystack.contains(word))
}

fn parameter_label(parameter: &TemplateParameter) -> String {
    if parameter.display_name.is_empty() {
        parameter.name.clone()
    } else {
        parameter.display_name.clone()
    }
}

/// What must hold before anything runs: nothing is overwritten, and the folder the solution is
/// created in exists.
async fn precheck(fs: &Arc<dyn Fs>, plan: &Plan) -> Option<String> {
    if let Some(solution) = &plan.solution {
        if !fs.is_dir(&solution.working_directory).await {
            return Some(format!(
                "{} does not exist.",
                solution.working_directory.display()
            ));
        }
        if fs
            .metadata(&solution.directory)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return Some(format!(
                "{} already exists. Choose another name or location.",
                solution.directory.display()
            ));
        }
        return None;
    }
    let project = plan.project.as_ref()?;
    fs.metadata(&project.output_directory)
        .await
        .ok()
        .flatten()
        .map(|_| {
            format!(
                "{} already exists. Choose another name or location.",
                project.output_directory.display()
            )
        })
}

// ---------------------------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SolutionStep {
    pub(crate) arguments: Vec<String>,
    /// Where `dotnet new sln` runs: the location.
    pub(crate) working_directory: PathBuf,
    /// The folder `-o` creates.
    pub(crate) directory: PathBuf,
    pub(crate) file: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectStep {
    pub(crate) name: String,
    pub(crate) arguments: Vec<String>,
    /// The solution directory, so that its `global.json` applies.
    pub(crate) working_directory: PathBuf,
    pub(crate) output_directory: PathBuf,
    pub(crate) solution: PathBuf,
    placement: Placement,
    restore_with_language_server: bool,
    notify_language_server: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    title: String,
    pub(crate) solution: Option<SolutionStep>,
    git_init: Option<PathBuf>,
    pub(crate) project: Option<ProjectStep>,
    /// The solution folder to offer to open when everything worked.
    open: Option<PathBuf>,
}

#[derive(Default)]
struct RunControl {
    stopped: bool,
    kill: Option<UnboundedSender<()>>,
}

impl RunControl {
    fn stop(&mut self) {
        self.stopped = true;
        if let Some(kill) = &self.kill {
            kill.unbounded_send(()).ok();
        }
    }

    fn attach(&mut self, killer: UnboundedSender<()>) {
        if self.stopped {
            killer.unbounded_send(()).ok();
        }
        self.kill = Some(killer);
    }
}

enum StepEnd {
    Exited { code: i32, lines: Vec<String> },
    Stopped,
    FailedToStart(String),
}

enum Outcome {
    Done(String),
    Failed(String),
    Stopped(String),
}

struct Run {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    launcher: TestLauncher,
    control: Arc<Mutex<RunControl>>,
    output: Option<Entity<BuildOutputPane>>,
    environment: HashMap<String, String>,
    fs: Arc<dyn Fs>,
    plan: Plan,
}

fn start_run(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    plan: Plan,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(launcher) = cx.try_global::<TestLauncher>().cloned() else {
        show_toast(
            &workspace,
            NotificationId::unique::<NewProjectResult>(),
            ".NET support is not set up.",
            true,
            None,
            cx,
        );
        return;
    };
    let control = Arc::new(Mutex::new(RunControl::default()));
    let anchor = plan
        .solution
        .as_ref()
        .map(|solution| &solution.working_directory)
        .or_else(|| {
            plan.project
                .as_ref()
                .map(|project| &project.working_directory)
        })
        .map(|directory| directory.join("dotnet"))
        .unwrap_or_default();
    let environment = project_environment(&project, &anchor, cx);
    let output = output_for_workspace(&workspace, cx);
    if let Some(output) = &output {
        output.update(cx, |output, cx| {
            output.begin_run(&plan.title, "", Some(&mut *window), cx);
        });
    }
    let stop: ToastAction = Arc::new({
        let control = control.clone();
        move |_, _| {
            if let Ok(mut control) = control.lock() {
                control.stop();
            }
        }
    });
    show_toast(
        &workspace,
        NotificationId::unique::<NewProjectProgress>(),
        format!("{}...", plan.title),
        false,
        Some(("Stop", stop)),
        cx,
    );
    let fs = project.read(cx).fs().clone();
    window
        .spawn(cx, async move |cx| {
            let mut environment = environment.await;
            environment.insert(LANGUAGE_ENGLISH.0.into(), LANGUAGE_ENGLISH.1.into());
            let run = Run {
                workspace,
                project,
                launcher,
                control,
                output,
                environment,
                fs,
                plan,
            };
            let outcome = run.execute(cx).await;
            run.finish(outcome, cx).await;
        })
        .detach();
}

impl Run {
    fn note(&self, line: &str, cx: &mut AsyncWindowContext) {
        if let Some(output) = &self.output {
            cx.update(|_, cx| {
                output.update(cx, |output, cx| output.append_info_line(line, cx));
            })
            .log_err();
        }
    }

    async fn step(
        &self,
        arguments: Vec<String>,
        directory: &Path,
        cx: &mut AsyncWindowContext,
    ) -> StepEnd {
        if self.control.lock().is_ok_and(|control| control.stopped) {
            return StepEnd::Stopped;
        }
        self.note(
            &format!("$ {}", command_line("dotnet", &[], &arguments)),
            cx,
        );
        let output = self.output.clone();
        let finished = run_process(
            &self.launcher,
            invocation(arguments, directory, &self.environment),
            Some(&self.control),
            cx,
            |line, cx| {
                if let Some(output) = &output {
                    cx.update(|_, cx| output.update(cx, |output, cx| output.append_line(line, cx)))
                        .log_err();
                }
            },
        )
        .await;
        match finished {
            Err(error) => StepEnd::FailedToStart(format!("{error:#}")),
            Ok(Finished {
                exit_code: None, ..
            }) => StepEnd::Stopped,
            Ok(Finished {
                lines,
                exit_code: Some(code),
            }) => StepEnd::Exited { code, lines },
        }
    }

    async fn execute(&self, cx: &mut AsyncWindowContext) -> Outcome {
        let mut git_note = None;
        if let Some(solution) = &self.plan.solution {
            match self
                .step(solution.arguments.clone(), &solution.working_directory, cx)
                .await
            {
                StepEnd::Exited { code: 0, .. } => {}
                StepEnd::Exited { code, .. } => {
                    return Outcome::Failed(format!(
                        "dotnet new sln failed (exit code {code}). See the Build Output tab."
                    ));
                }
                StepEnd::FailedToStart(error) => {
                    return Outcome::Failed(format!("Could not start dotnet: {error}"));
                }
                StepEnd::Stopped => {
                    return Outcome::Stopped(format!(
                        "Stopped. {} may be partly created.",
                        solution.directory.display()
                    ));
                }
            }
            if let Some(directory) = &self.plan.git_init {
                git_note = self.git_init(directory, cx).await.err();
            }
        }
        let Some(project) = &self.plan.project else {
            let solution = self.plan.solution.as_ref();
            let message = format!(
                "Created the solution {}.",
                solution
                    .map(|solution| solution.file.display().to_string())
                    .unwrap_or_default()
            );
            return Outcome::Done(with_note(message, git_note));
        };
        let solution_left = self
            .plan
            .solution
            .as_ref()
            .map_or(String::new(), |solution| {
                format!(" The solution {} was created.", solution.file.display())
            });
        match self
            .step(project.arguments.clone(), &project.working_directory, cx)
            .await
        {
            StepEnd::Exited { code: 0, .. } => {}
            StepEnd::Exited { code, .. } => {
                return Outcome::Failed(format!(
                    "dotnet new failed (exit code {code}). Nothing was added to the solution.{solution_left} See the Build Output tab."
                ));
            }
            StepEnd::FailedToStart(error) => {
                return Outcome::Failed(format!("Could not start dotnet: {error}"));
            }
            StepEnd::Stopped => {
                return Outcome::Stopped(format!(
                    "Stopped. {} may be partly created and was not added to the solution.{solution_left}",
                    project.output_directory.display()
                ));
            }
        }
        let Some(project_file) =
            find_project_file(&self.fs, &project.output_directory, &project.name).await
        else {
            return Outcome::Failed(format!(
                "dotnet new finished, but no project file was found in {}. Nothing was added to the solution.{solution_left}",
                project.output_directory.display()
            ));
        };
        let arguments = sln_add_arguments(
            &project.solution.to_string_lossy(),
            &project_file.to_string_lossy(),
            project.placement.as_solution_placement(),
        );
        let not_in_solution = |detail: &str| {
            format!(
                "The project exists on disk at {} but is not in the solution {}.{detail}",
                project_file.display(),
                project.solution.display()
            )
        };
        match self.step(arguments, &project.working_directory, cx).await {
            StepEnd::Exited { code, lines } => match classify_sln_add(code, &lines.join("\n")) {
                SolutionAddOutcome::Added | SolutionAddOutcome::AlreadyPresent => {}
                SolutionAddOutcome::NotFound => {
                    return Outcome::Failed(not_in_solution(
                        " dotnet sln could not find the project file.",
                    ));
                }
                SolutionAddOutcome::OtherFailure(detail) => {
                    let detail = last_line(&[detail]).map(str::to_string).unwrap_or_default();
                    return Outcome::Failed(not_in_solution(&format!(
                        " dotnet sln said: {detail}"
                    )));
                }
            },
            StepEnd::FailedToStart(error) => {
                return Outcome::Failed(not_in_solution(&format!(
                    " Could not start dotnet: {error}"
                )));
            }
            StepEnd::Stopped => {
                return Outcome::Stopped(format!("Stopped. {}", not_in_solution("")));
            }
        }
        if project.notify_language_server {
            let project_entity = self.project.clone();
            let solution = project.solution.clone();
            let project_file = project_file.clone();
            cx.update(|_, cx| {
                notify_language_server(&project_entity, &project_file, &solution, cx).log_err();
            })
            .log_err();
        }
        if project.restore_with_language_server {
            let target = BuildTarget::Project(project_file.clone());
            cx.update(|window, cx| {
                window.dispatch_action(
                    Box::new(RunBuildAction {
                        action: BuildAction::Restore,
                        target,
                    }),
                    cx,
                );
            })
            .log_err();
        }
        let message = match &self.plan.solution {
            Some(solution) => format!(
                "Created the solution {} with the project {}.",
                solution.file.display(),
                project_file.display()
            ),
            None => format!(
                "Created the project {} and added it to {}.",
                project_file.display(),
                project.solution.display()
            ),
        };
        Outcome::Done(with_note(message, git_note))
    }

    async fn git_init(&self, directory: &Path, cx: &mut AsyncWindowContext) -> Result<(), String> {
        self.note("$ git init", cx);
        let mut command = util::command::new_command("git");
        command
            .arg("init")
            .current_dir(directory)
            .envs(&self.environment);
        match command.output().await {
            Ok(output) if output.status.success() => {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    self.note(line, cx);
                }
                Ok(())
            }
            Ok(output) => {
                let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
                self.note(&error, cx);
                Err(format!("git init failed: {error}"))
            }
            Err(error) => Err(format!("Could not run git: {error}")),
        }
    }

    async fn finish(&self, outcome: Outcome, cx: &mut AsyncWindowContext) {
        let (message, succeeded) = match &outcome {
            Outcome::Done(message) => (message.clone(), true),
            Outcome::Failed(message) | Outcome::Stopped(message) => (message.clone(), false),
        };
        let workspace = self.workspace.clone();
        let output = self.output.clone();
        cx.update(|_, cx| {
            if let Some(output) = &output {
                output.update(cx, |output, cx| output.finish_run(&message, succeeded, cx));
            }
            dismiss_toast(
                &workspace,
                NotificationId::unique::<NewProjectProgress>(),
                cx,
            );
            show_toast(
                &workspace,
                NotificationId::unique::<NewProjectResult>(),
                message.clone(),
                succeeded,
                None,
                cx,
            );
        })
        .log_err();
        if let (true, Some(directory)) = (succeeded, &self.plan.open) {
            self.offer_to_open(directory, cx).await;
        }
    }

    async fn offer_to_open(&self, directory: &Path, cx: &mut AsyncWindowContext) {
        let name = directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let answer = cx.prompt(
            PromptLevel::Info,
            &format!("Open {name}?"),
            Some(&directory.to_string_lossy()),
            &["Add to this window", "Open in new window", "Don't open"],
        );
        let Ok(choice) = answer.await else { return };
        let directory = directory.to_path_buf();
        match choice {
            0 => {
                self.workspace
                    .update(cx, |workspace, cx| {
                        workspace
                            .project()
                            .update(cx, |project, cx| {
                                project.create_worktree(&directory, true, cx)
                            })
                            .detach_and_log_err(cx);
                    })
                    .log_err();
            }
            1 => {
                self.workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace
                            .open_workspace_for_paths(
                                OpenMode::NewWindow,
                                vec![directory],
                                window,
                                cx,
                            )
                            .detach_and_log_err(cx);
                    })
                    .log_err();
            }
            _ => {}
        }
    }
}

fn with_note(message: String, note: Option<String>) -> String {
    match note {
        Some(note) => format!("{message} {note}"),
        None => message,
    }
}

/// The project file `dotnet new` wrote to `directory`. Found by listing the folder: no second
/// process, and it works for templates that name the file differently from the project.
async fn find_project_file(fs: &Arc<dyn Fs>, directory: &Path, name: &str) -> Option<PathBuf> {
    let mut entries = fs.read_dir(directory).await.ok()?;
    let mut found = Vec::new();
    while let Some(entry) = entries.next().await {
        let path = entry.ok()?;
        let is_project = path.extension().is_some_and(|extension| {
            ["csproj", "fsproj", "vbproj"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
        if is_project {
            found.push(path);
        }
    }
    found.sort();
    let same_name = found
        .iter()
        .position(|path| path.file_stem().is_some_and(|stem| stem == name));
    match same_name {
        Some(index) => Some(found.swap_remove(index)),
        None => found.into_iter().next(),
    }
}

/// Tells Roslyn about the new project and the changed solution file, the way a file watcher
/// would.
pub(crate) fn notify_language_server(
    project: &Entity<Project>,
    project_file: &Path,
    solution: &Path,
    cx: &App,
) -> Result<()> {
    let uri = |path: &Path| {
        lsp::Uri::from_file_path(path)
            .map_err(|()| anyhow!("{} is not a file path", path.display()))
    };
    let changes = vec![
        lsp::FileEvent::new(uri(project_file)?, lsp::FileChangeType::CREATED),
        lsp::FileEvent::new(uri(solution)?, lsp::FileChangeType::CHANGED),
    ];
    for server in roslyn_servers(project.read(cx), cx) {
        server.notify::<lsp::notification::DidChangeWatchedFiles>(
            lsp::DidChangeWatchedFilesParams {
                changes: changes.clone(),
            },
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

impl NewProjectModal {
    fn render_list(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        match &self.loading {
            Loading::Loading => {
                return h_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        Icon::new(IconName::ArrowCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new("Loading templates...").color(Color::Muted))
                    .into_any_element();
            }
            Loading::Failed(error) => {
                return v_flex()
                    .p_2()
                    .gap_1()
                    .child(Label::new("The templates could not be loaded.").color(Color::Error))
                    .child(
                        Label::new(error.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element();
            }
            Loading::Ready(_) => {}
        }
        if self.entries.is_empty() {
            return div()
                .p_2()
                .child(Label::new("No templates match.").color(Color::Muted))
                .into_any_element();
        }
        uniform_list(
            "new-project-templates",
            self.entries.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let Some(loaded) = this.loaded_templates().cloned() else {
                    return Vec::new();
                };
                range
                    .filter_map(|position| {
                        let entry = *this.entries.get(position)?;
                        let selected = this.selected == Some(entry);
                        let (title, subtitle, detail) = match entry {
                            Entry::EmptySolution => (
                                "Empty solution".to_string(),
                                String::new(),
                                "No project".to_string(),
                            ),
                            Entry::Group(index) => {
                                let group = loaded.groups.get(index)?;
                                (
                                    group.name.clone(),
                                    group.short_names.join(", "),
                                    group.classifications.join(" / "),
                                )
                            }
                        };
                        Some(
                            ListItem::new(("new-project-template", position))
                                .inset(true)
                                .spacing(ListItemSpacing::Sparse)
                                .toggle_state(selected)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_entry(Some(entry), window, cx);
                                }))
                                .child(
                                    v_flex()
                                        .w_full()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(Label::new(title).truncate())
                                                .child(
                                                    Label::new(subtitle)
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                ),
                                        )
                                        .child(
                                            Label::new(detail)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted)
                                                .truncate(),
                                        ),
                                ),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll_handle)
        .flex_1()
        .min_h_0()
        .into_any_element()
    }

    fn language_filter_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> DropdownMenu {
        let weak = cx.weak_entity();
        let current = self.language_filter;
        DropdownMenu::new(
            "new-project-language-filter",
            current.label(),
            ContextMenu::build(window, cx, move |mut menu, _, _| {
                for filter in LanguageFilter::ALL {
                    let weak = weak.clone();
                    menu = menu.item(
                        ContextMenuEntry::new(filter.label())
                            .toggleable(IconPosition::End, filter == current)
                            .handler(move |window, cx| {
                                weak.update(cx, |this, cx| {
                                    this.choose_language_filter(filter, window, cx);
                                })
                                .ok();
                            }),
                    );
                }
                menu
            }),
        )
        .style(DropdownStyle::Outlined)
        .full_width(true)
    }

    fn choice_menu(
        &self,
        id: impl Into<SharedString>,
        current: SharedString,
        choices: Vec<(String, String, String)>,
        selected: Option<String>,
        on_choose: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + Clone + 'static,
        tab_index: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DropdownMenu {
        let weak = cx.weak_entity();
        DropdownMenu::new(
            id.into(),
            current,
            ContextMenu::build(window, cx, move |mut menu, _, _| {
                for (value, label, description) in choices {
                    let weak = weak.clone();
                    let on_choose = on_choose.clone();
                    let chosen = value.clone();
                    let mut entry = ContextMenuEntry::new(label)
                        .toggleable(
                            IconPosition::End,
                            selected.as_deref() == Some(value.as_str()),
                        )
                        .handler(move |window, cx| {
                            let chosen = chosen.clone();
                            let on_choose = on_choose.clone();
                            weak.update(cx, |this, cx| on_choose(this, chosen, window, cx))
                                .ok();
                        });
                    if !description.is_empty() {
                        entry = entry.documentation_aside(DocumentationSide::Right, move |_| {
                            Label::new(description.clone())
                                .size(LabelSize::Small)
                                .into_any_element()
                        });
                    }
                    menu = menu.item(entry);
                }
                menu
            }),
        )
        .style(DropdownStyle::Outlined)
        .full_width(true)
        .tab_index(tab_index)
    }

    fn labelled(label: impl Into<SharedString>, control: impl IntoElement) -> gpui::Div {
        v_flex()
            .w_full()
            .gap_1()
            .child(Label::new(label.into()).size(LabelSize::Small))
            .child(control)
    }

    fn render_parameter(
        &self,
        parameter: &TemplateParameter,
        offset: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let name = parameter.name.clone();
        let label = parameter_label(parameter);
        let description = parameter.description.clone();
        match parameter.kind {
            ParameterKind::Bool => {
                let current = self
                    .values
                    .get(&name)
                    .or(parameter.default_value.as_ref())
                    .is_some_and(|value| value.eq_ignore_ascii_case("true"));
                let weak = cx.weak_entity();
                let mut checkbox = Checkbox::new(
                    SharedString::from(format!("new-project-parameter-{name}")),
                    ToggleState::from(current),
                )
                .label(label)
                .on_click(move |state, _, cx| {
                    let value = if state.selected() { "true" } else { "false" };
                    weak.update(cx, |this, cx| this.set_value(&name, value, cx))
                        .ok();
                });
                if !description.is_empty() {
                    checkbox = checkbox.tooltip(Tooltip::text(description));
                }
                checkbox.into_any_element()
            }
            ParameterKind::Choice => {
                let selected = self
                    .values
                    .get(&name)
                    .cloned()
                    .or_else(|| parameter.default_value.clone())
                    .or_else(|| parameter.choices.first().map(|choice| choice.value.clone()));
                let choices: Vec<(String, String, String)> = parameter
                    .choices
                    .iter()
                    .map(|choice| {
                        let shown = if choice.display_name.is_empty() {
                            choice.value.clone()
                        } else {
                            choice.display_name.clone()
                        };
                        (choice.value.clone(), shown, choice.description.clone())
                    })
                    .collect();
                let current = choices
                    .iter()
                    .find(|(value, _, _)| Some(value) == selected.as_ref())
                    .map(|(_, shown, _)| shown.clone())
                    .unwrap_or_default();
                let parameter_name = name.clone();
                let menu = self.choice_menu(
                    format!("new-project-parameter-{name}"),
                    current.into(),
                    choices,
                    selected,
                    move |this, value, _, cx| this.set_value(&parameter_name, &value, cx),
                    10 + offset,
                    window,
                    cx,
                );
                Self::labelled(label, menu).into_any_element()
            }
            ParameterKind::Text | ParameterKind::Integer => match self.text_inputs.get(&name) {
                Some(input) => input.clone().into_any_element(),
                None => div().into_any_element(),
            },
        }
    }

    fn render_template_form(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let mut elements = Vec::new();
        let Some((loaded, index)) = self.selected_group() else {
            return elements;
        };
        let Some(group) = loaded.groups.get(index) else {
            return elements;
        };
        if group.languages.len() > 1 {
            let choices = group
                .languages
                .iter()
                .map(|language| (language.clone(), language.clone(), String::new()))
                .collect();
            let menu = self.choice_menu(
                "new-project-language",
                self.language.clone().unwrap_or_default().into(),
                choices,
                self.language.clone(),
                |this, language, window, cx| this.choose_language(language, window, cx),
                5,
                window,
                cx,
            );
            elements.push(Self::labelled("Language", menu).into_any_element());
        }
        if !group.frameworks.is_empty() {
            let choices = group
                .frameworks
                .iter()
                .map(|framework| (framework.clone(), framework.clone(), String::new()))
                .collect();
            let menu = self.choice_menu(
                "new-project-framework",
                self.framework.clone().unwrap_or_default().into(),
                choices,
                self.framework.clone(),
                |this, framework, window, cx| this.choose_framework(framework, window, cx),
                6,
                window,
                cx,
            );
            elements.push(Self::labelled("Framework", menu).into_any_element());
        }
        let shown = self.form.shown.clone();
        for (offset, parameter) in shown.iter().enumerate() {
            elements.push(self.render_parameter(parameter, offset as isize, window, cx));
        }
        if !self.form.advanced.is_empty() {
            let advanced = self.form.advanced.clone();
            let open = self.advanced_open;
            elements.push(
                h_flex()
                    .gap_1()
                    .child(
                        Disclosure::new("new-project-advanced", open).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.advanced_open = !this.advanced_open;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Label::new("Advanced")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            );
            if open {
                let base = shown.len() as isize;
                for (offset, parameter) in advanced.iter().enumerate() {
                    elements.push(self.render_parameter(
                        parameter,
                        base + offset as isize,
                        window,
                        cx,
                    ));
                }
            }
        }
        elements
    }

    fn render_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut form = v_flex().tab_group().gap_3().p_3().w_full();
        let title = match (&self.mode, self.selected) {
            (_, Some(Entry::EmptySolution)) => Some(("Empty solution".to_string(), String::new())),
            (_, Some(Entry::Group(index))) => self
                .loaded_templates()
                .and_then(|loaded| loaded.groups.get(index))
                .map(|group| (group.name.clone(), group.description.clone())),
            _ => None,
        };
        if let Some((name, description)) = title {
            form = form.child(
                v_flex()
                    .gap_0p5()
                    .child(Label::new(name).size(LabelSize::Large))
                    .when(!description.is_empty(), |this| {
                        this.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            );
        }
        if self
            .loaded_templates()
            .is_some_and(|loaded| !loaded.options_available)
        {
            form = form.child(
                Label::new(
                    "Template options are unavailable: the template cache could not be read.",
                )
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        if self.mode == Mode::Solution {
            form = form.child(self.solution_name.clone());
        }
        let location = |cx: &mut Context<Self>| {
            h_flex()
                .w_full()
                .gap_1()
                .items_end()
                .child(div().flex_1().child(self.location.clone()))
                .when(self.mode == Mode::Solution, |this| {
                    this.child(
                        Button::new("new-project-browse", "...")
                            .style(ButtonStyle::Subtle)
                            .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                    )
                })
        };
        if self.mode == Mode::Solution {
            form = form.child(location(cx));
            let current = SharedString::from(self.format.as_str());
            let menu = self.choice_menu(
                "new-project-format",
                current,
                [SolutionFormat::Slnx, SolutionFormat::Sln]
                    .map(|format| {
                        (
                            format.as_str().to_string(),
                            format.as_str().to_string(),
                            String::new(),
                        )
                    })
                    .to_vec(),
                Some(self.format.as_str().to_string()),
                |this, value, _, cx| {
                    this.format = if value == "sln" {
                        SolutionFormat::Sln
                    } else {
                        SolutionFormat::Slnx
                    };
                    cx.notify();
                },
                7,
                window,
                cx,
            );
            form = form.child(Self::labelled("Format", menu));
            if self.has_project() {
                form = form.child(
                    Checkbox::new(
                        "new-project-same-directory",
                        ToggleState::from(self.same_directory),
                    )
                    .label("Put solution and project in the same directory")
                    .on_click(cx.listener(
                        |this, state: &ToggleState, _, cx| {
                            this.same_directory = state.selected();
                            cx.notify();
                        },
                    )),
                );
            }
            form = form.child(
                Checkbox::new("new-project-git", ToggleState::from(self.create_git))
                    .label("Create Git repository")
                    .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                        this.create_git = state.selected();
                        cx.notify();
                    })),
            );
        }
        if self.has_project() {
            form = form.child(self.name.clone());
            if self.mode != Mode::Solution {
                form = form.child(location(cx));
            }
            for element in self.render_template_form(window, cx) {
                form = form.child(element);
            }
            form = form.child(
                Checkbox::new("new-project-restore", ToggleState::from(self.restore))
                    .label("Restore packages after creating")
                    .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                        this.restore = state.selected();
                        cx.notify();
                    })),
            );
        }
        form.into_any_element()
    }
}

impl Render for NewProjectModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let title = match &self.mode {
            Mode::Project { solution, .. } => format!(
                "New Project in {}",
                solution
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
            Mode::Solution => "New Solution".to_string(),
        };
        let preview = self.preview(cx);
        let list = self.render_list(cx);
        let filter = self.language_filter_menu(window, cx);
        let form = self.render_form(window, cx);
        let can_create = self.loaded_templates().is_some() && self.creating.is_none();
        let footer_message = self.message.clone();
        let focus_handle = self.search.focus_handle(cx);

        v_flex()
            .id("new-project-modal")
            .key_context("NewProjectModal")
            .track_focus(&focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.create(window, cx);
            }))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .elevation_3(cx)
            .overflow_hidden()
            .w(rems(54.))
            .h(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(Label::new(title)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .w(rems(19.))
                            .h_full()
                            .p_2()
                            .gap_2()
                            .border_r_1()
                            .border_color(colors.border_variant)
                            .child(self.search.clone())
                            .child(filter)
                            .child(list),
                    )
                    .child(
                        div()
                            .id("new-project-form")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .child(form),
                    ),
            )
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(match preview {
                        Some((command, path)) => v_flex()
                            .gap_0p5()
                            .child(
                                Label::new(command)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .buffer_font(cx)
                                    .truncate(),
                            )
                            .child(
                                Label::new(path)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .buffer_font(cx)
                                    .truncate(),
                            ),
                        None => v_flex().child(
                            Label::new("Fill in the form to see the command.")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(footer_message.unwrap_or_default())
                                    .size(LabelSize::Small)
                                    .color(Color::Error)
                                    .truncate(),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("new-project-cancel", "Cancel")
                                            .style(ButtonStyle::Subtle)
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(DismissEvent);
                                            })),
                                    )
                                    .child(
                                        Button::new("new-project-create", "Create")
                                            .style(ButtonStyle::Filled)
                                            .disabled(!can_create)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.create(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
    }
}
