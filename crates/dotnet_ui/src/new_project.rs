use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use dotnet::{
    NewArguments, ParameterForm, ParameterKind, SolutionAddOutcome, SolutionFormat,
    SolutionPlacement, Template, TemplateGroup, TemplateKind, TemplateParameter, classify_sln_add,
    command_line, command_path, display_path, effective_solution, group_templates, new_arguments,
    new_gitignore_arguments, new_solution_arguments, parameter_label, parse_template_cache,
    parse_template_table, pick_template, project_file_extension, restore_arguments,
    sln_add_arguments, split_parameters, template_cache_path, validate_name,
};
use fs::Fs;
use futures::{StreamExt as _, channel::mpsc::UnboundedSender, future::Shared};
use gpui::{
    Action as _, App, AppContext as _, AsyncWindowContext, Context, DismissEvent, Div, Entity,
    EventEmitter, FocusHandle, Focusable, IntoElement, KeystrokeEvent, PromptLevel, ScrollHandle,
    SharedString, Stateful, Subscription, Task, UniformListScrollHandle, WeakEntity, Window,
    actions, px, rems, transparent_black, uniform_list,
};
use gpui::{MouseMoveEvent, PlatformInput};
use project::Project;
use serde::Deserialize;
use ui::{
    Button, ButtonSize, ButtonStyle, Checkbox, ContextMenu, ContextMenuEntry, Disclosure,
    DocumentationSide, DropdownMenu, DropdownStyle, IconButton, IconPosition, ListItem,
    ListItemSpacing, PopoverMenuHandle, ScrollAxes, Scrollbars, Tooltip, WithScrollbar as _,
    prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{ModalView, OpenMode, Workspace, notifications::NotificationId};

use crate::{
    build_output_pane::BuildOutputPane,
    build_problems::{ToastAction, dismiss_toast, output_for_workspace, show_toast},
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
const TARGET_CHECK_DELAY: Duration = Duration::from_millis(250);
/// A description shorter than this also shows as muted text under its option.
const SHORT_DESCRIPTION: usize = 80;
const BUTTON_CANCEL: &str = "new-project-cancel";
const BUTTON_CREATE: &str = "new-project-create";

/// Tab order, top to bottom as drawn. The solution fields come before the project name in New
/// Solution mode, which draws them in that order.
const TAB_SEARCH: isize = 1;
const TAB_FIRST_FIELD: isize = 2;
const TAB_LOCATION: isize = 3;
const TAB_FORMAT: isize = 4;
const TAB_SAME_DIRECTORY: isize = 5;
const TAB_GIT: isize = 6;
const TAB_SOLUTION_PROJECT_NAME: isize = 7;
const TAB_LANGUAGE: isize = 10;
const TAB_FRAMEWORK: isize = 11;
const TAB_PARAMETERS: isize = 20;
const TAB_RESTORE: isize = 1000;
const TAB_CANCEL: isize = 1001;
const TAB_CREATE: isize = 1002;

/// The tab stops of the option controls: the shown ones, the Advanced header, then the advanced
/// ones.
fn parameter_tab_index(form: &ParameterForm, name: &str) -> isize {
    if let Some(position) = form
        .shown
        .iter()
        .position(|parameter| parameter.name == name)
    {
        return TAB_PARAMETERS + position as isize;
    }
    let position = form
        .advanced
        .iter()
        .position(|parameter| parameter.name == name)
        .unwrap_or(0);
    TAB_PARAMETERS + form.shown.len() as isize + 1 + position as isize
}

fn advanced_tab_index(form: &ParameterForm) -> isize {
    TAB_PARAMETERS + form.shown.len() as isize
}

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
    pub(crate) advanced_open: bool,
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
    /// The folder the project (New Project) or solution (New Solution) would create exists.
    pub(crate) exists_error: Option<SharedString>,
    pub(crate) message: Option<SharedString>,
    pub(crate) form_scroll: ScrollHandle,
    /// The tab index of each form control and the position of its row among the children of the
    /// scrolling form, filled by `render_form`.
    form_tab_children: Vec<(isize, usize)>,
    root_focus: FocusHandle,
    menu_handles: HashMap<SharedString, PopoverMenuHandle<ContextMenu>>,
    focus_handles: HashMap<SharedString, FocusHandle>,
    creating: Option<Task<()>>,
    _target_check: Option<Task<()>>,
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
                .tab_stop(true)
                .tab_index(TAB_SEARCH)
        });
        let solution_name = cx.new(|cx| {
            InputField::new(window, cx, "Solution name")
                .label("Solution name")
                .tab_stop(true)
                .tab_index(TAB_FIRST_FIELD)
        });
        let name = cx.new(|cx| {
            InputField::new(window, cx, "Project name")
                .label(if mode == Mode::Solution {
                    "Project name"
                } else {
                    "Name"
                })
                .tab_stop(true)
                .tab_index(if mode == Mode::Solution {
                    TAB_SOLUTION_PROJECT_NAME
                } else {
                    TAB_FIRST_FIELD
                })
        });
        let initial_location = location.to_string_lossy().into_owned();
        let location_field = cx.new(|cx| {
            InputField::new(window, cx, "Location")
                .label("Location")
                .tab_stop(true)
                .tab_index(TAB_LOCATION)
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

        let weak = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            weak.update(cx, |this, cx| this.intercept_keystroke(event, window, cx))
                .ok();
        }));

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
            exists_error: None,
            message: None,
            form_scroll: ScrollHandle::new(),
            form_tab_children: Vec::new(),
            root_focus: cx.focus_handle(),
            menu_handles: HashMap::default(),
            focus_handles: HashMap::default(),
            creating: None,
            _target_check: None,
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
                self.schedule_target_check(window, cx);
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
            self.schedule_target_check(window, cx);
        }
        cx.notify();
    }

    /// The folder the run would create and its name: the project folder in New Project, the
    /// solution folder in New Solution. `None` while the fields cannot name one.
    fn target(&self, cx: &App) -> Option<(PathBuf, String)> {
        let location = self.location_path(cx).ok()?;
        let name = match self.mode {
            Mode::Project { .. } => self.name.read(cx).text(cx),
            Mode::Solution => self.solution_name.read(cx).text(cx),
        };
        validate_name(&name).ok()?;
        Some((location.join(&name), name))
    }

    /// Looks for the target folder shortly after the last keystroke, through `Fs`, and shows the
    /// problem under the name field the way a name error shows.
    fn schedule_target_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((directory, name)) = self.target(cx) else {
            self._target_check = None;
            if self.exists_error.take().is_some() {
                self.revalidate(cx);
            }
            return;
        };
        let fs = self.project.read(cx).fs().clone();
        self._target_check = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(TARGET_CHECK_DELAY).await;
            let exists = fs.metadata(&directory).await.ok().flatten().is_some();
            this.update(cx, |this, cx| {
                this.exists_error = exists.then(|| exists_message(&name));
                this.revalidate(cx);
                cx.notify();
            })
            .log_err();
        }));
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
        if self.selected != entry {
            self.form_scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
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
        for parameter in parameters {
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
            let tab_index = parameter_tab_index(&self.form, &parameter.name);
            let input = cx.new(|cx| {
                InputField::new(window, cx, &placeholder)
                    .label(label)
                    .tab_stop(true)
                    .tab_index(tab_index)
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
        let exists = self.exists_error.clone();
        let (name_exists, solution_exists) = match self.mode {
            Mode::Project { .. } => (exists, None),
            Mode::Solution => (None, exists),
        };
        for (field, error) in [
            (&self.name, self.name_error.clone().or(name_exists)),
            (
                &self.solution_name,
                self.solution_name_error.clone().or(solution_exists),
            ),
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
        let Some(language) = filter.language() else {
            return;
        };
        let has_language = self.selected_group().is_some_and(|(loaded, index)| {
            loaded.groups.get(index).is_some_and(|group| {
                group
                    .languages
                    .iter()
                    .any(|candidate| candidate == language)
            })
        });
        if has_language && self.language.as_deref() != Some(language) {
            self.language = Some(language.to_string());
            self.pick_template(window, cx);
        }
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
        working_directory: &Path,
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
        let output = command_path(output_directory, working_directory);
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
        let language = self.language.as_deref();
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
                let arguments =
                    self.project_arguments(&name, &output_directory, &working_directory, true, cx)?;
                let expected_file =
                    output_directory.join(format!("{name}.{}", project_file_extension(language)));
                let mut commands = vec![arguments.clone()];
                commands.push(sln_add_arguments(
                    &command_path(solution, &working_directory),
                    &command_path(&expected_file, &working_directory),
                    placement.as_solution_placement(),
                ));
                if self.restore {
                    commands.push(restore_arguments(&command_path(
                        &expected_file,
                        &working_directory,
                    )));
                }
                Ok(Plan {
                    title: format!("New project {name}"),
                    base: working_directory.clone(),
                    solution: None,
                    git_init: None,
                    project: Some(ProjectStep {
                        name,
                        arguments,
                        working_directory,
                        output_directory,
                        solution: solution.clone(),
                        placement: placement.clone(),
                        restore: self.restore,
                        notify_language_server: true,
                    }),
                    open: None,
                    commands: command_lines(commands),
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
                        &command_path(&solution_directory, &location),
                    ),
                    working_directory: location,
                    directory: solution_directory.clone(),
                    file: solution_file.clone(),
                };
                let mut commands = vec![solution_step.arguments.clone()];
                let project = if self.has_project() {
                    validate_name(&name).map_err(|error| error.to_string())?;
                    let output_directory = if self.same_directory {
                        solution_directory.clone()
                    } else {
                        solution_directory.join(&name)
                    };
                    let arguments = self.project_arguments(
                        &name,
                        &output_directory,
                        &solution_directory,
                        !self.restore,
                        cx,
                    )?;
                    let expected_file = output_directory
                        .join(format!("{name}.{}", project_file_extension(language)));
                    commands.push(arguments.clone());
                    commands.push(sln_add_arguments(
                        &command_path(&solution_file, &solution_directory),
                        &command_path(&expected_file, &solution_directory),
                        SolutionPlacement::Default,
                    ));
                    Some(ProjectStep {
                        name,
                        arguments,
                        working_directory: solution_directory.clone(),
                        output_directory,
                        solution: solution_file,
                        placement: Placement::Default,
                        restore: false,
                        notify_language_server: false,
                    })
                } else {
                    None
                };
                let git = self.create_git;
                let mut lines = command_lines(commands);
                if git {
                    lines.insert(1, command_line("dotnet", &[], &new_gitignore_arguments()));
                    lines.insert(2, "git init".to_string());
                }
                Ok(Plan {
                    title: format!("New solution {solution_name}"),
                    base: solution_directory.clone(),
                    git_init: git.then(|| solution_directory.clone()),
                    open: Some(solution_directory),
                    solution: Some(solution_step),
                    project,
                    commands: lines,
                })
            }
        }
    }

    /// What the dialog shows at the bottom: every command the run starts, one per line, and the
    /// full text for the tooltip.
    fn preview(&self, cx: &App) -> Option<Preview> {
        let plan = self.plan(cx).ok()?;
        if plan.commands.is_empty() {
            return None;
        }
        let output = match (&plan.project, &plan.solution) {
            (Some(project), _) => project.output_directory.clone(),
            (None, Some(solution)) => solution.directory.clone(),
            (None, None) => return None,
        };
        let tooltip = format!(
            "{}\nin {}\nCreates {}",
            plan.commands.join("\n"),
            plan.base.display(),
            output.display()
        );
        Some(Preview {
            lines: plan.commands,
            tooltip: tooltip.into(),
        })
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
                    Some(Precheck::Location(problem)) => {
                        this.target_error = Some(problem.into());
                        this.revalidate(cx);
                        cx.notify();
                    }
                    Some(Precheck::Exists(name)) => {
                        this.exists_error = Some(exists_message(&name));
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

    /// Enter creates from a text field. On a button, checkbox or dropdown it is left to that
    /// control, which treats Enter as a click.
    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let in_text_field = [
            &self.search,
            &self.name,
            &self.solution_name,
            &self.location,
        ]
        .into_iter()
        .chain(self.text_inputs.values())
        .any(|field| field.focus_handle(cx).is_focused(window));
        if in_text_field {
            self.create(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    /// Whether the window's focus is somewhere in this dialog: the tab stops of the workspace
    /// behind it are in the same order, so Tab must not run off the end into them.
    fn focus_is_inside(&self, window: &Window, cx: &App) -> bool {
        self.root_focus.contains_focused(window, cx)
    }

    /// Scrolls the form so the control that has focus is in view; a control outside the form
    /// (search, buttons) leaves the scroll alone.
    fn reveal_focused(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(focused) = window.focused(cx) else {
            return;
        };
        if let Some((_, index)) = self
            .form_tab_children
            .iter()
            .find(|(tab_index, _)| *tab_index == focused.tab_index)
        {
            self.form_scroll.scroll_to_item(*index);
        }
        cx.notify();
    }

    fn move_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.move_focus_unrevealed(forward, window, cx);
        self.reveal_focused(window, cx);
    }

    fn move_focus_unrevealed(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if forward {
            window.focus_next(cx);
            if !self.focus_is_inside(window, cx) {
                self.search.focus_handle(cx).focus(window, cx);
            }
        } else {
            window.focus_prev(cx);
            if !self.focus_is_inside(window, cx) {
                let last = if self.can_create() {
                    BUTTON_CREATE
                } else {
                    BUTTON_CANCEL
                };
                if let Some(handle) = self.focus_handles.get(last) {
                    handle.focus(window, cx);
                }
            }
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(true, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_focus(false, window, cx);
    }

    /// Tab and Down are both `menu::SelectNext` in the keymap, and keymap contexts cannot tell
    /// them apart, so the dialog reads the keystroke before an action is chosen: Tab and
    /// Shift-Tab move focus, Up and Down move the template selection while the search box is
    /// focused. Anything inside an open dropdown is left alone.
    fn intercept_keystroke(
        &mut self,
        event: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = &event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        if !self.focus_is_inside(window, cx)
            || event
                .context_stack
                .iter()
                .any(|context| context.contains("menu"))
        {
            return;
        }
        let in_search = self.search.focus_handle(cx).is_focused(window);
        match (event.keystroke.key.as_str(), modifiers.shift) {
            ("tab", shift) => self.move_focus(!shift, window, cx),
            ("down", false) if in_search => self.move_selection(1, window, cx),
            ("up", false) if in_search => self.move_selection(-1, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn can_create(&self) -> bool {
        self.loaded_templates().is_some()
            && self.creating.is_none()
            && self.name_error.is_none()
            && self.solution_name_error.is_none()
            && self.exists_error.is_none()
            && self.target_error.is_none()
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

    /// Whether the row of the focused form control lies inside the scrolling viewport; `None`
    /// when focus is not on a control of the form.
    pub(crate) fn focused_form_row_visible(&self, window: &Window, cx: &App) -> Option<bool> {
        let focused = window.focused(cx)?;
        let (_, index) = self
            .form_tab_children
            .iter()
            .find(|(tab_index, _)| *tab_index == focused.tab_index)?;
        let row = self.form_scroll.bounds_for_item(*index)?;
        let viewport = self.form_scroll.bounds();
        let offset = self.form_scroll.offset();
        Some(
            row.top() + offset.y >= viewport.top() - px(1.)
                && row.bottom() + offset.y <= viewport.bottom() + px(1.),
        )
    }

    pub(crate) fn preview_tooltip(&self, cx: &App) -> Option<String> {
        self.preview(cx).map(|preview| preview.tooltip.to_string())
    }

    pub(crate) fn menu_handle_named(&self, key: &str) -> Option<PopoverMenuHandle<ContextMenu>> {
        self.menu_handles.get(key).cloned()
    }

    pub(crate) fn focus_handle_named(&self, key: &str) -> Option<FocusHandle> {
        self.focus_handles.get(key).cloned()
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

fn command_lines(commands: Vec<Vec<String>>) -> Vec<String> {
    commands
        .iter()
        .map(|arguments| command_line("dotnet", &[], arguments))
        .collect()
}

fn exists_message(name: &str) -> SharedString {
    format!("A folder named '{name}' already exists here.").into()
}

enum Precheck {
    /// The folder the solution is created in is missing.
    Location(String),
    /// The folder to create exists; carries its name.
    Exists(String),
}

/// What must hold before anything runs: nothing is overwritten, and the folder the solution is
/// created in exists.
async fn precheck(fs: &Arc<dyn Fs>, plan: &Plan) -> Option<Precheck> {
    if let Some(solution) = &plan.solution {
        if !fs.is_dir(&solution.working_directory).await {
            return Some(Precheck::Location(format!(
                "{} does not exist.",
                solution.working_directory.display()
            )));
        }
        return fs
            .metadata(&solution.directory)
            .await
            .ok()
            .flatten()
            .map(|_| Precheck::Exists(folder_name(&solution.directory)));
    }
    let project = plan.project.as_ref()?;
    fs.metadata(&project.output_directory)
        .await
        .ok()
        .flatten()
        .map(|_| Precheck::Exists(folder_name(&project.output_directory)))
}

fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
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
    /// Run `dotnet restore` on the project after it is in the solution.
    restore: bool,
    notify_language_server: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    title: String,
    /// The solution directory: messages show paths relative to it.
    base: PathBuf,
    pub(crate) solution: Option<SolutionStep>,
    git_init: Option<PathBuf>,
    pub(crate) project: Option<ProjectStep>,
    /// The solution folder to offer to open when everything worked.
    open: Option<PathBuf>,
    /// The commands the run starts, as the dialog previews them.
    pub(crate) commands: Vec<String>,
}

struct Preview {
    lines: Vec<String>,
    tooltip: SharedString,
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
    /// Created, with a step after it that failed.
    DoneWithProblem(String),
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

    fn shown(&self, path: &Path) -> String {
        display_path(path, Some(&self.plan.base), paths::home_dir())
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
                        self.shown(&solution.directory)
                    ));
                }
            }
            if let Some(directory) = &self.plan.git_init {
                git_note = self.git_setup(directory, cx).await;
            }
        }
        let Some(project) = &self.plan.project else {
            let message = match &self.plan.solution {
                Some(solution) => format!(
                    "Created solution {}.\n{}",
                    solution_name(solution),
                    self.shown(&solution.directory)
                ),
                None => String::new(),
            };
            return Outcome::Done(with_note(message, git_note));
        };
        let solution_left = self
            .plan
            .solution
            .as_ref()
            .map_or(String::new(), |solution| {
                format!(" The solution {} was created.", solution_name(solution))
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
                    self.shown(&project.output_directory)
                ));
            }
        }
        let Some(project_file) =
            find_project_file(&self.fs, &project.output_directory, &project.name).await
        else {
            return Outcome::Failed(format!(
                "dotnet new finished, but no project file was found in {}. Nothing was added to the solution.{solution_left}",
                self.shown(&project.output_directory)
            ));
        };
        let arguments = sln_add_arguments(
            &command_path(&project.solution, &project.working_directory),
            &command_path(&project_file, &project.working_directory),
            project.placement.as_solution_placement(),
        );
        let not_in_solution = |detail: &str| {
            format!(
                "The project exists on disk at {} but is not in the solution {}.{detail}",
                self.shown(&project_file),
                self.shown(&project.solution)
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
        let mut restore_problem = None;
        if project.restore {
            let arguments =
                restore_arguments(&command_path(&project_file, &project.working_directory));
            match self.step(arguments, &project.working_directory, cx).await {
                StepEnd::Exited { code: 0, .. } => {}
                StepEnd::Exited { code, lines } => {
                    restore_problem = Some(
                        last_error_line(&lines)
                            .unwrap_or_else(|| format!("dotnet restore exited with code {code}")),
                    );
                }
                StepEnd::FailedToStart(error) => {
                    restore_problem = Some(format!("Could not start dotnet: {error}"));
                }
                StepEnd::Stopped => {
                    return Outcome::Stopped(format!(
                        "Stopped. The project {} was created and added to {}; restore did not finish.",
                        project.name,
                        self.shown(&project.solution)
                    ));
                }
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
        let message = match &self.plan.solution {
            Some(solution) => format!(
                "Created solution {} with the project {}.\n{}",
                solution_name(solution),
                project.name,
                self.shown(&solution.directory)
            ),
            None => format!(
                "Created project {}.\n{} added to {}.",
                project.name,
                self.shown(&project_file),
                self.shown(&project.solution)
            ),
        };
        match restore_problem {
            Some(problem) => Outcome::DoneWithProblem(with_note(
                format!(
                    "Project {} was created and added, but restore failed.\n{problem}",
                    project.name
                ),
                git_note,
            )),
            None => Outcome::Done(with_note(message, git_note)),
        }
    }

    /// `dotnet new gitignore`, then `git init`, in the solution directory. The first problem is
    /// the note; the solution counts as created either way.
    async fn git_setup(&self, directory: &Path, cx: &mut AsyncWindowContext) -> Option<String> {
        let ignore = match self.step(new_gitignore_arguments(), directory, cx).await {
            StepEnd::Exited { code: 0, .. } => None,
            StepEnd::Exited { code, lines } => Some(format!(
                ".gitignore was not written: {}",
                last_error_line(&lines).unwrap_or_else(|| format!("exit code {code}"))
            )),
            StepEnd::FailedToStart(error) => Some(format!(".gitignore was not written: {error}")),
            StepEnd::Stopped => return Some("Stopped before git init.".to_string()),
        };
        let init = self.git_init(directory, cx).await.err();
        match (ignore, init) {
            (Some(ignore), Some(init)) => Some(format!("{ignore} {init}")),
            (note, None) | (None, note) => note,
        }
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
        let (message, succeeded, created) = match &outcome {
            Outcome::Done(message) => (message.clone(), true, true),
            Outcome::DoneWithProblem(message) => (message.clone(), false, true),
            Outcome::Failed(message) | Outcome::Stopped(message) => (message.clone(), false, false),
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
        if let (true, Some(directory)) = (created, &self.plan.open) {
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
            Some(&display_path(directory, None, paths::home_dir())),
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

fn solution_name(solution: &SolutionStep) -> String {
    solution
        .file
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The last line that reports an error, else the last line with text.
fn last_error_line(lines: &[String]) -> Option<String> {
    lines
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| line.to_lowercase().contains("error"))
        .or_else(|| last_line(lines))
        .map(str::to_string)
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

/// What the preview shows of the commands: all of them up to three, else the first, a line
/// counting the hidden ones, and the last. The tooltip has the full list.
pub(crate) fn collapsed_preview(lines: Vec<String>) -> Vec<String> {
    const SHOWN: usize = 3;
    if lines.len() <= SHOWN {
        return lines;
    }
    let hidden = lines.len() - 2;
    let mut lines = lines.into_iter();
    let first = lines.next();
    let last = lines.next_back();
    first
        .into_iter()
        .chain(std::iter::once(format!(
            "... {hidden} more commands (hover for all)"
        )))
        .chain(last)
        .collect()
}

/// A tooltip stays where it was drawn until the mouse moves, so after the content scrolls under a
/// still mouse it would describe a row that is somewhere else. A synthetic move over the next
/// frame lets every tooltip check again whether its element is still hovered.
fn refresh_hover_after_scroll(window: &mut Window) {
    window.on_next_frame(|window, cx| {
        let position = window.mouse_position();
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers: window.modifiers(),
            }),
            cx,
        );
    });
    window.refresh();
}

impl NewProjectModal {
    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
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
        let track_color = cx.theme().colors().elevated_surface_background;
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll(|_, window, _| refresh_hover_after_scroll(window))
            .child(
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
                                let full_name = title.clone();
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
                                                .id(("new-project-template-text", position))
                                                .w_full()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .tooltip(Tooltip::text(full_name))
                                                .child(Label::new(title).truncate())
                                                .child(
                                                    Label::new(subtitle)
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted)
                                                        .truncate(),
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
                .size_full(),
            )
            .custom_scrollbars(
                Scrollbars::always_visible(ScrollAxes::Vertical)
                    .tracked_scroll_handle(&self.scroll_handle)
                    .with_track_along(ScrollAxes::Vertical, track_color),
                window,
                cx,
            )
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
    }

    fn choice_menu(
        &mut self,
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
        let id = id.into();
        let handle = self.menu_handles.entry(id.clone()).or_default().clone();
        DropdownMenu::new(
            id,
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
        .handle(handle)
        .tab_index(tab_index)
    }

    /// A rounded border in the focus colour around a footer button while Tab has focus on it. The
    /// stock button only tints its background for a focused filled or subtle style.
    fn focus_ring(focused: bool, button: Button, focus_color: gpui::Hsla) -> gpui::Div {
        div()
            .rounded_md()
            .border_1()
            .border_color(if focused {
                focus_color
            } else {
                transparent_black()
            })
            .child(button)
    }

    fn labelled(label: impl Into<SharedString>, control: impl IntoElement) -> gpui::Div {
        v_flex()
            .w_full()
            .gap_1()
            .items_start()
            .child(Label::new(label.into()).size(LabelSize::Small))
            .child(control)
    }

    /// The tab stop that `render` wraps around a control that is not focusable by itself.
    fn focus_handle_for(
        &mut self,
        key: impl Into<SharedString>,
        tab_index: isize,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        self.focus_handles
            .entry(key.into())
            .or_insert_with(|| cx.focus_handle())
            .clone()
            .tab_index(tab_index)
            .tab_stop(true)
    }

    fn focusable_row(
        &mut self,
        id: impl Into<SharedString>,
        tab_index: isize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = id.into();
        let handle = self.focus_handle_for(id.clone(), tab_index, cx);
        let focus_color = cx.theme().colors().border_focused;
        div()
            .id(id)
            .track_focus(&handle)
            .rounded_sm()
            .border_1()
            .border_color(transparent_black())
            .focus_visible(move |style| style.border_color(focus_color))
            .cursor_pointer()
    }

    /// A stock checkbox in a row that Tab reaches; a click, Space or Enter-as-click toggles it.
    fn checkbox_row(
        &mut self,
        id: impl Into<SharedString>,
        tab_index: isize,
        checked: bool,
        label: impl Into<SharedString>,
        description: Option<String>,
        on_toggle: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = id.into();
        let short = description
            .clone()
            .filter(|description| description.chars().count() < SHORT_DESCRIPTION);
        self.focusable_row(id.clone(), tab_index, cx)
            .on_click(cx.listener(move |this, _, window, cx| on_toggle(this, window, cx)))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(
                        Checkbox::new(
                            SharedString::from(format!("{id}-box")),
                            ToggleState::from(checked),
                        )
                        .label(label),
                    )
                    .when_some(short, |this, short| {
                        this.child(
                            div().pl(rems(1.75)).child(
                                Label::new(short)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                        )
                    }),
            )
            .when_some(description, |this, description| {
                this.tooltip(Tooltip::text(description))
            })
            .into_any_element()
    }

    fn render_parameter(
        &mut self,
        parameter: &TemplateParameter,
        tab_index: isize,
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
                let toggled = name.clone();
                self.checkbox_row(
                    format!("new-project-parameter-{name}"),
                    tab_index,
                    current,
                    label,
                    (!description.is_empty()).then_some(description),
                    move |this, _, cx| {
                        let value = if current { "false" } else { "true" };
                        this.set_value(&toggled, value, cx);
                    },
                    cx,
                )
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
                    tab_index,
                    window,
                    cx,
                );
                let short = (!description.is_empty()
                    && description.chars().count() < SHORT_DESCRIPTION)
                    .then(|| description.clone());
                v_flex()
                    .id(SharedString::from(format!("new-project-choice-{name}")))
                    .w_full()
                    .gap_1()
                    .when(!description.is_empty(), |this| {
                        this.tooltip(Tooltip::text(description.clone()))
                    })
                    .child(Self::labelled(label, menu))
                    .when_some(short, |this, short| {
                        this.child(
                            Label::new(short)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .into_any_element()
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
    ) -> Vec<(isize, gpui::AnyElement)> {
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
                TAB_LANGUAGE,
                window,
                cx,
            );
            elements.push((
                TAB_LANGUAGE,
                Self::labelled("Language", menu).into_any_element(),
            ));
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
                TAB_FRAMEWORK,
                window,
                cx,
            );
            elements.push((
                TAB_FRAMEWORK,
                Self::labelled("Framework", menu).into_any_element(),
            ));
        }
        let shown = self.form.shown.clone();
        for parameter in &shown {
            let tab_index = parameter_tab_index(&self.form, &parameter.name);
            let element = self.render_parameter(parameter, tab_index, window, cx);
            elements.push((tab_index, element));
        }
        if !self.form.advanced.is_empty() {
            let advanced = self.form.advanced.clone();
            let open = self.advanced_open;
            let hover = cx.theme().colors().element_hover;
            let tab_index = advanced_tab_index(&self.form);
            let advanced_row = self
                .focusable_row("new-project-advanced", tab_index, cx)
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.advanced_open = !this.advanced_open;
                    cx.notify();
                }))
                .child(
                    h_flex()
                        .gap_1()
                        .px_1()
                        .child(Disclosure::new("new-project-advanced-chevron", open))
                        .child(
                            Label::new("Advanced")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .into_any_element();
            elements.push((tab_index, advanced_row));
            if open {
                for parameter in &advanced {
                    let tab_index = parameter_tab_index(&self.form, &parameter.name);
                    let element = self.render_parameter(parameter, tab_index, window, cx);
                    elements.push((tab_index, element));
                }
            }
        }
        elements
    }

    /// The scrolling form: its direct children are the rows `reveal_focused` scrolls to, so the
    /// position of each control's row is recorded with its tab index.
    fn render_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut rows: Vec<(Option<isize>, gpui::AnyElement)> = Vec::new();
        let title = match (&self.mode, self.selected) {
            (_, Some(Entry::EmptySolution)) => Some(("Empty solution".to_string(), String::new())),
            (_, Some(Entry::Group(index))) => self
                .loaded_templates()
                .and_then(|loaded| loaded.groups.get(index))
                .map(|group| (group.name.clone(), group.description.clone())),
            _ => None,
        };
        if let Some((name, description)) = title {
            rows.push((
                None,
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_0p5()
                    .child(Label::new(name).size(LabelSize::Large))
                    .when(!description.is_empty(), |this| {
                        this.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .into_any_element(),
            ));
        }
        if self
            .loaded_templates()
            .is_some_and(|loaded| !loaded.options_available)
        {
            rows.push((
                None,
                Label::new(
                    "Template options are unavailable: the template cache could not be read.",
                )
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            ));
        }
        if self.mode == Mode::Solution {
            rows.push((
                Some(TAB_FIRST_FIELD),
                self.solution_name.clone().into_any_element(),
            ));
        }
        let location = |this: &Self, cx: &mut Context<Self>| {
            h_flex()
                .w_full()
                .gap_1()
                .items_start()
                .child(div().flex_1().min_w_0().child(this.location.clone()))
                .when(this.mode == Mode::Solution, |row| {
                    row.child(
                        div().mt(rems(1.5)).child(
                            IconButton::new("new-project-browse", IconName::Folder)
                                .icon_size(IconSize::Small)
                                .size(ButtonSize::Large)
                                .style(ButtonStyle::Subtle)
                                .tooltip(Tooltip::text("Choose folder…"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.browse(window, cx)),
                                ),
                        ),
                    )
                })
                .into_any_element()
        };
        if self.mode == Mode::Solution {
            rows.push((Some(TAB_LOCATION), location(self, cx)));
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
                TAB_FORMAT,
                window,
                cx,
            );
            rows.push((
                Some(TAB_FORMAT),
                Self::labelled("Format", menu).into_any_element(),
            ));
            if self.has_project() {
                let row = self.checkbox_row(
                    "new-project-same-directory",
                    TAB_SAME_DIRECTORY,
                    self.same_directory,
                    "Put solution and project in the same directory",
                    None,
                    |this, _, cx| {
                        this.same_directory = !this.same_directory;
                        cx.notify();
                    },
                    cx,
                );
                rows.push((Some(TAB_SAME_DIRECTORY), row));
            }
            let row = self.checkbox_row(
                "new-project-git",
                TAB_GIT,
                self.create_git,
                "Create Git repository",
                None,
                |this, _, cx| {
                    this.create_git = !this.create_git;
                    cx.notify();
                },
                cx,
            );
            rows.push((Some(TAB_GIT), row));
        }
        if self.has_project() {
            let name_tab_index = if self.mode == Mode::Solution {
                TAB_SOLUTION_PROJECT_NAME
            } else {
                TAB_FIRST_FIELD
            };
            rows.push((Some(name_tab_index), self.name.clone().into_any_element()));
            if self.mode != Mode::Solution {
                rows.push((Some(TAB_LOCATION), location(self, cx)));
            }
            for (tab_index, element) in self.render_template_form(window, cx) {
                rows.push((Some(tab_index), element));
            }
        }
        self.form_tab_children = rows
            .iter()
            .enumerate()
            .filter_map(|(position, (tab_index, _))| {
                tab_index.map(|tab_index| (tab_index, position))
            })
            .collect();
        v_flex()
            .id("new-project-form")
            .gap_3()
            .p_3()
            .size_full()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.form_scroll)
            .on_scroll(|_, window, _| refresh_hover_after_scroll(window))
            .children(rows.into_iter().map(|(_, element)| element))
            .into_any_element()
    }

    fn render_preview(&self, preview: Option<Preview>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(Preview { lines, tooltip }) = preview else {
            return v_flex()
                .child(
                    Label::new("Fill in the form to see the command.")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .into_any_element();
        };
        v_flex()
            .id("new-project-preview")
            .w_full()
            .min_w_0()
            .gap_0p5()
            .tooltip(Tooltip::text(tooltip))
            .children(collapsed_preview(lines).into_iter().map(|line| {
                let wraps = line.starts_with("dotnet new ") && !line.starts_with("dotnet new sln");
                let label = Label::new(line)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .buffer_font(cx);
                if wraps {
                    label.line_clamp(3)
                } else {
                    label.truncate()
                }
            }))
            .into_any_element()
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
        let viewport = window.viewport_size();
        let max_width = (viewport.width - px(48.)).max(px(320.));
        let max_height = (viewport.height - px(120.)).max(px(240.));
        let preview = self.preview(cx);
        let preview = self.render_preview(preview, cx);
        let list = self.render_list(window, cx);
        let filter = self.language_filter_menu(window, cx);
        let form = self.render_form(window, cx);
        let can_create = self.can_create();
        let cancel_focus = self.focus_handle_for(BUTTON_CANCEL, TAB_CANCEL, cx);
        let create_focus = self
            .focus_handle_for(BUTTON_CREATE, TAB_CREATE, cx)
            .tab_stop(can_create);
        let footer_message = self.message.clone().filter(|message| !message.is_empty());
        let cancel_focused = cancel_focus.is_focused(window);
        let create_focused = create_focus.is_focused(window);
        let focus_color = colors.border_focused;
        let restore_row = self.has_project().then(|| {
            self.checkbox_row(
                "new-project-restore",
                TAB_RESTORE,
                self.restore,
                "Restore packages after creating",
                None,
                |this, _, cx| {
                    this.restore = !this.restore;
                    cx.notify();
                },
                cx,
            )
        });

        v_flex()
            .id("new-project-modal")
            .key_context("NewProjectModal")
            .track_focus(&self.root_focus)
            .tab_group()
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.create(window, cx);
            }))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .elevation_3(cx)
            .overflow_hidden()
            .w(rems(40.))
            .h(rems(32.))
            .max_w(max_width)
            .max_h(max_height)
            .child(
                h_flex()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(Label::new(title).truncate()),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .w(rems(15.))
                            .flex_none()
                            .h_full()
                            .min_h_0()
                            .p_2()
                            .gap_2()
                            .border_r_1()
                            .border_color(colors.border_variant)
                            .child(self.search.clone())
                            .child(div().flex_none().child(filter))
                            .child(list),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .min_h_0()
                            .child(form)
                            .custom_scrollbars(
                                Scrollbars::always_visible(ScrollAxes::Vertical)
                                    .tracked_scroll_handle(&self.form_scroll)
                                    .with_track_along(
                                        ScrollAxes::Vertical,
                                        colors.elevated_surface_background,
                                    ),
                                window,
                                cx,
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(preview)
                    .when_some(footer_message, |this, message| {
                        this.child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Error)
                                .line_clamp(2),
                        )
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "new-project-footer-restore".into())
                                    .children(restore_row),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_2()
                                    .child(Self::focus_ring(
                                        cancel_focused,
                                        Button::new(BUTTON_CANCEL, "Cancel")
                                            .style(ButtonStyle::Subtle)
                                            .track_focus(&cancel_focus)
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(DismissEvent);
                                            })),
                                        focus_color,
                                    ))
                                    .child(Self::focus_ring(
                                        create_focused,
                                        Button::new(BUTTON_CREATE, "Create")
                                            .style(ButtonStyle::Filled)
                                            .track_focus(&create_focus)
                                            .disabled(!can_create)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.create(window, cx);
                                            })),
                                        focus_color,
                                    )),
                            ),
                    ),
            )
    }
}
