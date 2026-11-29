use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use dotnet::{
    NewArguments, ParameterForm, ParameterKind, SolutionAddOutcome, SolutionFormat,
    SolutionPlacement, Template, TemplateCategory, TemplateGroup, TemplateKind, TemplateParameter,
    classify_sln_add, command_line, command_path, display_path, effective_solution,
    group_templates, new_arguments, new_gitignore_arguments, new_solution_arguments,
    parameter_label, parse_template_cache, parse_template_table, pick_template,
    project_file_extension, restore_arguments, sln_add_arguments, sort_languages, split_parameters,
    template_cache_path, template_category, validate_name,
};
use fs::Fs;
use futures::{StreamExt as _, channel::mpsc::UnboundedSender, future::Shared};
use gpui::{
    Action as _, App, AppContext as _, AsyncWindowContext, Bounds, Context, DismissEvent, Div,
    DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, Global, IntoElement,
    KeystrokeEvent, MouseButton, Pixels, Point, PromptLevel, ScrollHandle, SharedString, Size,
    Stateful, Subscription, Task, WeakEntity, Window, actions, px, rems, size, transparent_black,
};
use project::Project;
use serde::Deserialize;
use ui::{
    Button, ButtonSize, ButtonStyle, Checkbox, ContextMenu, ContextMenuEntry, Disclosure,
    DocumentationSide, DropdownMenu, DropdownStyle, IconButton, IconPosition, PopoverMenuHandle,
    ScrollAxes, Scrollbars, Tooltip, WithScrollbar as _, prelude::*,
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

const BUTTON_CATEGORIES: &str = "new-project-categories";
const BUTTON_TEMPLATES: &str = "new-project-templates";

/// Tab order, top to bottom as drawn: the search box, the category list, the form, the footer.
/// New Solution draws the solution name (with the format to its right), the project name, the
/// directory and the two checkboxes; New Project draws the project name and the directory.
const TAB_SEARCH: isize = 1;
const TAB_CATEGORIES: isize = 2;
const TAB_FIRST_FIELD: isize = 3;
const TAB_FORMAT: isize = 4;
const TAB_SOLUTION_PROJECT_NAME: isize = 5;
const TAB_PROJECT_FOLDER: isize = 6;
const TAB_LOCATION: isize = 7;
const TAB_GIT: isize = 8;
const TAB_FRAMEWORK: isize = 10;
/// One stop per language button, from here up to `TAB_TEMPLATES`.
const TAB_LANGUAGE: isize = 20;
const TAB_TEMPLATES: isize = 30;
const TAB_PARAMETERS: isize = 100;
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

const MODAL_MAX_WIDTH: f32 = 1100.;
const MODAL_MAX_HEIGHT: f32 = 800.;
/// Left to the window edge and below the modal layer's top offset.
const MODAL_MARGIN: f32 = 80.;
const MODAL_MIN_WIDTH: f32 = 760.;
const MODAL_MIN_HEIGHT: f32 = 520.;
/// `ModalLayer` puts the top of a modal 5rem (`top_20`) below the top of the window.
const MODAL_TOP: f32 = 80.;
const SIDEBAR_WIDTH: f32 = 250.;
const LABEL_WIDTH: f32 = 150.;
const TEMPLATE_ROW_HEIGHT: f32 = 28.;
/// The width of the label of a dropdown trigger, before the chevron and the padding.
const DROPDOWN_MIN_WIDTH: f32 = 8.5;
/// The right padding of the footer: the 16 px grip plus a 16 px gap before the Create button.
const FOOTER_GRIP_CLEARANCE: f32 = 32.;
const TEMPLATE_ROWS_SHOWN: f32 = 8.;
const UNSUPPORTED_HEADER: &str = "Not supported for the selected target framework";

/// The size the dialog had when it was last resized, for the next one to open with.
struct NewProjectSize(Size<Pixels>);

impl Global for NewProjectSize {}

/// The size a dialog opens with: large, but with a margin inside the window.
fn default_size(viewport: Size<Pixels>) -> Size<Pixels> {
    size(
        px(MODAL_MAX_WIDTH).min(viewport.width - px(MODAL_MARGIN)),
        px(MODAL_MAX_HEIGHT).min(viewport.height - px(MODAL_MARGIN)),
    )
}

/// `requested` held between the minimum size and the window. The window wins when it is smaller
/// than the minimum. The height is measured from the top of the modal, not of the window.
pub(crate) fn clamp_size(requested: Size<Pixels>, viewport: Size<Pixels>) -> Size<Pixels> {
    let widest = viewport.width.max(px(0.));
    let tallest = (viewport.height - px(MODAL_TOP)).max(px(0.));
    size(
        requested.width.max(px(MODAL_MIN_WIDTH)).min(widest),
        requested.height.max(px(MODAL_MIN_HEIGHT)).min(tallest),
    )
}

/// The drag value of the grip in the bottom-right corner.
struct ResizeGrip;

/// What the pointer asks for while the grip is dragged. `ModalLayer` centres the dialog and
/// fixes its top, so the right edge is half the width from the centre and the bottom is the
/// height from the top.
pub(crate) fn dragged_size(pointer: Point<Pixels>, bounds: Bounds<Pixels>) -> Size<Pixels> {
    size(
        (pointer.x - bounds.center().x) * 2.,
        pointer.y - bounds.top(),
    )
}

struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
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
    /// The category of each group, in the order of `groups`.
    pub(crate) categories: Vec<TemplateCategory>,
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

fn project_groups(groups: Vec<TemplateGroup>) -> (Vec<TemplateGroup>, Vec<TemplateCategory>) {
    let groups: Vec<TemplateGroup> = groups
        .into_iter()
        .filter(|group| group.kind == TemplateKind::Project)
        .collect();
    let categories = groups.iter().map(template_category).collect();
    (groups, categories)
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
            let (groups, categories) = project_groups(group_templates(&catalog.templates));
            return Ok(Loaded {
                templates: catalog.templates,
                groups,
                categories,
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
    let (groups, categories) = project_groups(parse_template_table(&listing.lines.join("\n")));
    if listing.exit_code != Some(0) || groups.is_empty() {
        let detail = last_line(&listing.lines).unwrap_or("no output");
        return Err(format!(
            "`{list_command}` failed ({detail}). The template cache failed first: {cache_error}"
        ));
    }
    Ok(Loaded {
        templates: Vec::new(),
        groups,
        categories,
        options_available: false,
        folder_directory,
    })
}

// ---------------------------------------------------------------------------------------------
// The dialog
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    /// New Solution only: a solution with no project.
    EmptySolution,
    /// A category of the left pane. Only categories with a template to show are listed.
    Category(TemplateCategory),
}

/// One row of the Template list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplateRow {
    /// An index into `Loaded::groups`.
    pub(crate) group: usize,
    /// `false` when the template does not offer the chosen target framework.
    pub(crate) supported: bool,
}

/// What is selected when nothing is: Empty Solution when it is listed, else the category of the
/// first C# template of the list, else the first category.
fn default_entry(loaded: &Loaded, entries: &[Entry]) -> Option<Entry> {
    if entries.first() == Some(&Entry::EmptySolution) {
        return entries.first().copied();
    }
    loaded
        .groups
        .iter()
        .zip(&loaded.categories)
        .find(|(group, _)| group.languages.iter().any(|language| language == "C#"))
        .map(|(_, category)| Entry::Category(*category))
        .filter(|entry| entries.contains(entry))
        .or_else(|| entries.first().copied())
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
    /// The folder that holds the solution file in New Solution, the folder the project is
    /// created in (under its name) in New Project.
    pub(crate) location: Entity<InputField>,
    /// New Solution: the project folder, relative to the solution directory.
    pub(crate) project_folder: Entity<InputField>,
    /// The folder a New Solution directory is proposed under: `<default_location>/<name>`.
    default_location: PathBuf,
    /// What the dialog last wrote into the directory field; a field that still holds it counts as
    /// not edited and follows the solution name.
    applied_directory: String,
    /// The same for the project folder, which follows the project name.
    applied_folder: String,
    /// Under the project folder field: not a path the project can go into.
    pub(crate) folder_error: Option<SharedString>,
    /// Under the project folder field: the folder exists and is not empty.
    pub(crate) folder_exists_error: Option<SharedString>,
    /// The rows of the left pane, in order.
    pub(crate) entries: Vec<Entry>,
    pub(crate) selected: Option<Entry>,
    /// The Template list of the selected category: supported templates first, then the ones the
    /// chosen target framework rules out.
    pub(crate) template_rows: Vec<TemplateRow>,
    /// An index into `Loaded::groups`; always a supported row of `template_rows`.
    pub(crate) selected_template: Option<usize>,
    /// The languages among the templates of the selected category, C# first.
    pub(crate) language_choices: Vec<String>,
    pub(crate) framework_choices: Vec<String>,
    category_scroll: ScrollHandle,
    template_scroll: ScrollHandle,
    pub(crate) language: Option<String>,
    pub(crate) framework: Option<String>,
    /// `None` until the dialog is resized or a previous one was: then the default size.
    size: Option<Size<Pixels>>,
    pub(crate) template: Option<Template>,
    pub(crate) form: ParameterForm,
    /// What the user chose for bool and choice parameters, by symbol name.
    pub(crate) values: HashMap<String, String>,
    pub(crate) text_inputs: HashMap<String, Entity<InputField>>,
    pub(crate) advanced_open: bool,
    pub(crate) restore: bool,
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
                .tab_stop(true)
                .tab_index(TAB_FIRST_FIELD)
        });
        let name = cx.new(|cx| {
            InputField::new(window, cx, "Project name")
                .tab_stop(true)
                .tab_index(if mode == Mode::Solution {
                    TAB_SOLUTION_PROJECT_NAME
                } else {
                    TAB_FIRST_FIELD
                })
        });
        let project_folder = cx.new(|cx| {
            InputField::new(window, cx, "Project folder")
                .tab_stop(true)
                .tab_index(TAB_PROJECT_FOLDER)
        });
        let initial_location = location.to_string_lossy().into_owned();
        let location_field = cx.new(|cx| {
            InputField::new(window, cx, "Location")
                .tab_stop(true)
                .tab_index(TAB_LOCATION)
        });
        location_field.update(cx, |field, cx| {
            field.set_text(&initial_location, window, cx)
        });

        let mut subscriptions = Vec::new();
        for field in [
            &search,
            &solution_name,
            &name,
            &project_folder,
            &location_field,
        ] {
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
            project_folder,
            default_location: location.clone(),
            applied_directory: initial_location.clone(),
            applied_folder: String::new(),
            folder_error: None,
            folder_exists_error: None,
            entries: Vec::new(),
            selected: None,
            template_rows: Vec::new(),
            selected_template: None,
            language_choices: Vec::new(),
            framework_choices: Vec::new(),
            category_scroll: ScrollHandle::new(),
            template_scroll: ScrollHandle::new(),
            language: None,
            framework: None,
            size: cx.try_global::<NewProjectSize>().map(|saved| saved.0),
            template: None,
            form: ParameterForm {
                shown: Vec::new(),
                advanced: Vec::new(),
            },
            values: HashMap::default(),
            text_inputs: HashMap::default(),
            advanced_open: false,
            restore: true,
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

    /// The template group chosen in the Template list; `None` for Empty Solution.
    fn selected_group(&self) -> Option<(Arc<Loaded>, usize)> {
        let loaded = self.loaded_templates()?.clone();
        match self.selected? {
            Entry::Category(_) => Some((loaded, self.selected_template?)),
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
            self.follow_names(window, cx);
            self.revalidate(cx);
            self.schedule_target_check(window, cx);
        }
        cx.notify();
    }

    /// New Solution: the solution directory follows the solution name and the project folder
    /// follows the project name, each until the user edits it.
    fn follow_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Solution {
            return;
        }
        let solution_name = self.solution_name.read(cx).text(cx);
        let solution_name = solution_name.trim();
        let directory = if solution_name.is_empty() {
            self.default_location.clone()
        } else {
            self.default_location.join(solution_name)
        };
        follow(
            &self.location,
            &mut self.applied_directory,
            directory.to_string_lossy().into_owned(),
            window,
            cx,
        );
        let project_name = self.name.read(cx).text(cx).trim().to_string();
        follow(
            &self.project_folder,
            &mut self.applied_folder,
            project_name,
            window,
            cx,
        );
    }

    /// What the debounced check looks at, from the fields as they are. `None` while they cannot
    /// name a target.
    fn check(&self, cx: &App) -> Option<Check> {
        let location = self.location_path(cx).ok()?;
        let name = self.name.read(cx).text(cx);
        match self.mode {
            Mode::Project { .. } => {
                validate_name(&name).ok()?;
                Some(Check {
                    solution_file: None,
                    project: Some(ProjectCheck::Absent {
                        directory: location.join(&name),
                    }),
                })
            }
            Mode::Solution => {
                let solution_name = self.solution_name.read(cx).text(cx);
                validate_name(&solution_name).ok()?;
                let project = if self.has_project() && validate_name(&name).is_ok() {
                    self.project_output(&location, cx)
                        .ok()
                        .map(|directory| ProjectCheck::Empty {
                            is_solution_directory: directory == location,
                            label: self.project_folder.read(cx).text(cx).trim().to_string(),
                            directory,
                        })
                } else {
                    None
                };
                Some(Check {
                    solution_file: Some(
                        location.join(format!("{solution_name}.{}", self.format.as_str())),
                    ),
                    project,
                })
            }
        }
    }

    fn set_problems(&mut self, problems: Problems) {
        match self.mode {
            Mode::Project { .. } => {
                self.exists_error = problems.project;
                self.folder_exists_error = None;
            }
            Mode::Solution => {
                self.exists_error = problems.solution;
                self.folder_exists_error = problems.project;
            }
        }
    }

    /// Looks for the target shortly after the last keystroke, through `Fs`, and shows the
    /// problem under the field it belongs to the way a name error shows.
    fn schedule_target_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(check) = self.check(cx) else {
            self._target_check = None;
            if self.exists_error.is_some() || self.folder_exists_error.is_some() {
                self.set_problems(Problems::default());
                self.revalidate(cx);
            }
            return;
        };
        let fs = self.project.read(cx).fs().clone();
        self._target_check = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(TARGET_CHECK_DELAY).await;
            let problems = find_problems(&fs, &check).await;
            this.update(cx, |this, cx| {
                this.set_problems(problems);
                this.revalidate(cx);
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Rebuilds the category list from the query, keeping the selected category when it is still
    /// listed. A query selects the first category with a match instead.
    pub(crate) fn refresh_entries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loaded) = self.loaded_templates().cloned() else {
            return;
        };
        let query = self.search.read(cx).text(cx);
        let mut entries = Vec::new();
        if self.mode == Mode::Solution && group_matches_text("Empty solution", &query) {
            entries.push(Entry::EmptySolution);
        }
        for category in TemplateCategory::ALL {
            let has_match = loaded
                .groups
                .iter()
                .zip(&loaded.categories)
                .any(|(group, candidate)| *candidate == category && group_matches(group, &query));
            if has_match {
                entries.push(Entry::Category(category));
            }
        }
        let searching = !query.trim().is_empty();
        let first_category = entries
            .iter()
            .copied()
            .find(|entry| matches!(entry, Entry::Category(_)));
        let keep = self
            .selected
            .filter(|selected| !searching && entries.contains(selected));
        let next = keep
            .or(searching.then_some(first_category).flatten())
            .or_else(|| default_entry(&loaded, &entries));
        self.entries = entries;
        self.select_entry(next, window, cx);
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
            self.category_scroll.scroll_to_item(position);
        }
        self.rebuild_templates(window, cx);
    }

    /// Rebuilds everything below the selected category: the language and framework choices, the
    /// Template list and the template selected in it. The language, framework and template the
    /// user chose stay while they are still on offer.
    fn rebuild_templates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(loaded), Some(Entry::Category(category))) =
            (self.loaded_templates().cloned(), self.selected)
        else {
            self.language_choices.clear();
            self.framework_choices.clear();
            self.template_rows.clear();
            self.selected_template = None;
            self.language = None;
            self.framework = None;
            self.pick_template(window, cx);
            return;
        };
        let query = self.search.read(cx).text(cx);
        let in_category: Vec<usize> = loaded
            .groups
            .iter()
            .zip(&loaded.categories)
            .enumerate()
            .filter(|(_, (group, candidate))| {
                **candidate == category && group_matches(group, &query)
            })
            .map(|(index, _)| index)
            .collect();

        let mut languages: Vec<String> = Vec::new();
        for group in in_category
            .iter()
            .filter_map(|index| loaded.groups.get(*index))
        {
            for language in &group.languages {
                if !languages.contains(language) {
                    languages.push(language.clone());
                }
            }
        }
        sort_languages(&mut languages);
        if !self
            .language
            .as_ref()
            .is_some_and(|language| languages.contains(language))
        {
            self.language = languages.first().cloned();
        }
        let offers_language = |group: &TemplateGroup| {
            group.languages.is_empty()
                || self
                    .language
                    .as_ref()
                    .is_none_or(|language| group.languages.contains(language))
        };
        let listed: Vec<usize> = in_category
            .into_iter()
            .filter(|index| loaded.groups.get(*index).is_some_and(offers_language))
            .collect();

        let mut frameworks: Vec<String> = Vec::new();
        for group in listed.iter().filter_map(|index| loaded.groups.get(*index)) {
            for framework in &group.frameworks {
                if !frameworks.contains(framework) {
                    frameworks.push(framework.clone());
                }
            }
        }
        if !self
            .framework
            .as_ref()
            .is_some_and(|framework| frameworks.contains(framework))
        {
            self.framework = frameworks.first().cloned();
        }

        let (supported, unsupported): (Vec<usize>, Vec<usize>) =
            listed.into_iter().partition(|index| {
                loaded.groups.get(*index).is_some_and(|group| {
                    group.frameworks.is_empty()
                        || pick_template(
                            &loaded.templates,
                            group,
                            self.language.as_deref(),
                            self.framework.as_deref(),
                        )
                        .is_some()
                })
            });
        let first_supported = supported.first().copied();
        self.template_rows = supported
            .into_iter()
            .map(|group| TemplateRow {
                group,
                supported: true,
            })
            .chain(unsupported.into_iter().map(|group| TemplateRow {
                group,
                supported: false,
            }))
            .collect();
        self.language_choices = languages;
        self.framework_choices = frameworks;
        let keep = self.selected_template.filter(|selected| {
            self.template_rows
                .iter()
                .any(|row| row.supported && row.group == *selected)
        });
        self.selected_template = keep.or(first_supported);
        self.scroll_to_selected_template();
        self.pick_template(window, cx);
    }

    fn scroll_to_selected_template(&self) {
        if let Some(position) = self
            .template_rows
            .iter()
            .position(|row| Some(row.group) == self.selected_template)
        {
            self.template_scroll.scroll_to_item(position);
        }
    }

    /// Chooses a template of the Template list. A row the target framework rules out is left
    /// alone.
    pub(crate) fn select_template(
        &mut self,
        group: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .template_rows
            .iter()
            .any(|row| row.supported && row.group == group)
        {
            return;
        }
        self.selected_template = Some(group);
        self.scroll_to_selected_template();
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
        self.folder_error = if self.mode == Mode::Solution && self.has_project() {
            project_folder_path(&self.project_folder.read(cx).text(cx))
                .err()
                .map(SharedString::from)
        } else {
            None
        };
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
            (
                &self.project_folder,
                self.folder_error
                    .clone()
                    .or_else(|| self.folder_exists_error.clone()),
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
        self.rebuild_templates(window, cx);
    }

    pub(crate) fn choose_language(
        &mut self,
        language: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.language = Some(language);
        self.rebuild_templates(window, cx);
    }

    fn move_entry(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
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

    /// Moves through the supported rows of the Template list.
    fn move_template(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let supported: Vec<usize> = self
            .template_rows
            .iter()
            .filter(|row| row.supported)
            .map(|row| row.group)
            .collect();
        if supported.is_empty() {
            return;
        }
        let position = self
            .selected_template
            .and_then(|selected| supported.iter().position(|group| *group == selected));
        let next = match position {
            Some(position) => position
                .saturating_add_signed(step)
                .min(supported.len() - 1),
            None => 0,
        };
        if let Some(group) = supported.get(next).copied() {
            self.select_template(group, window, cx);
        }
    }

    /// Sets the size of the dialog to what was asked for, held between the minimum and the
    /// window, and remembers it for the dialogs that open later.
    pub(crate) fn resize_to(
        &mut self,
        requested: Size<Pixels>,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let clamped = clamp_size(requested, viewport);
        self.size = Some(clamped);
        cx.set_global(NewProjectSize(clamped));
        cx.notify();
    }

    pub(crate) fn current_size(&self, viewport: Size<Pixels>) -> Size<Pixels> {
        clamp_size(
            self.size.unwrap_or_else(|| default_size(viewport)),
            viewport,
        )
    }

    fn drag_resize(
        &mut self,
        event: &DragMoveEvent<ResizeGrip>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let requested = dragged_size(event.event.position, event.bounds);
        self.resize_to(requested, window.viewport_size(), cx);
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

    /// The folder a New Solution project is created in: the project folder under the solution
    /// directory, which is the solution directory itself for an empty folder or `.`.
    fn project_output(&self, solution_directory: &Path, cx: &App) -> Result<PathBuf, String> {
        let folder = project_folder_path(&self.project_folder.read(cx).text(cx))?;
        Ok(if folder.as_os_str().is_empty() {
            solution_directory.to_path_buf()
        } else {
            solution_directory.join(folder)
        })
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
                let solution_directory = location;
                let solution_file =
                    solution_directory.join(format!("{solution_name}.{}", self.format.as_str()));
                let solution_step = SolutionStep {
                    arguments: new_solution_arguments(
                        &solution_name,
                        self.format,
                        &command_path(&solution_directory, &solution_directory),
                    ),
                    working_directory: solution_directory.clone(),
                    directory: solution_directory.clone(),
                    file: solution_file.clone(),
                };
                let mut commands = vec![solution_step.arguments.clone()];
                let project = if self.has_project() {
                    validate_name(&name).map_err(|error| error.to_string())?;
                    let output_directory = self.project_output(&solution_directory, cx)?;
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
                if problem.any() {
                    this.set_problems(problem);
                    this.revalidate(cx);
                    cx.notify();
                } else {
                    cx.emit(DismissEvent);
                    start_run(
                        this.workspace.clone(),
                        this.project.clone(),
                        plan,
                        window,
                        cx,
                    );
                }
            })
            .log_err();
        }));
    }

    fn list_focused(&self, key: &str, window: &Window) -> bool {
        self.focus_handles
            .get(key)
            .is_some_and(|handle| handle.is_focused(window))
    }

    /// Enter creates from a text field or one of the two lists. On a button, checkbox or dropdown
    /// it is left to that control, which treats Enter as a click.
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
        let in_list = self.list_focused(BUTTON_CATEGORIES, window)
            || self.list_focused(BUTTON_TEMPLATES, window);
        if in_text_field || in_list {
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
    /// Shift-Tab move focus, Up and Down move the selection of the category list while the search
    /// box or that list is focused, and of the Template list while that is focused. Anything
    /// inside an open dropdown is left alone.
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
        let in_categories = self.search.focus_handle(cx).is_focused(window)
            || self.list_focused(BUTTON_CATEGORIES, window);
        let in_templates = self.list_focused(BUTTON_TEMPLATES, window);
        match (event.keystroke.key.as_str(), modifiers.shift) {
            ("tab", shift) => self.move_focus(!shift, window, cx),
            ("down", false) if in_categories => self.move_entry(1, window, cx),
            ("up", false) if in_categories => self.move_entry(-1, window, cx),
            ("down", false) if in_templates => self.move_template(1, window, cx),
            ("up", false) if in_templates => self.move_template(-1, window, cx),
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
            && self.folder_error.is_none()
            && self.folder_exists_error.is_none()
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
    /// The labels of the left pane, top to bottom.
    pub(crate) fn entry_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| match entry {
                Entry::EmptySolution => "Empty solution".to_string(),
                Entry::Category(category) => category.label().to_string(),
            })
            .collect()
    }

    fn group_names(&self, supported: bool) -> Vec<String> {
        let Some(loaded) = self.loaded_templates() else {
            return Vec::new();
        };
        self.template_rows
            .iter()
            .filter(|row| row.supported == supported)
            .filter_map(|row| loaded.groups.get(row.group).map(|group| group.name.clone()))
            .collect()
    }

    /// The names in the Template list that can be selected.
    pub(crate) fn template_names(&self) -> Vec<String> {
        self.group_names(true)
    }

    /// The names listed under "Not supported for the selected target framework".
    pub(crate) fn unsupported_template_names(&self) -> Vec<String> {
        self.group_names(false)
    }

    /// The index in `Loaded::groups` of the template with this short name.
    pub(crate) fn group_for(&self, short_name: &str) -> Option<usize> {
        self.loaded_templates()?
            .groups
            .iter()
            .position(|group| group.short_names.iter().any(|name| name == short_name))
    }

    pub(crate) fn category_of(&self, group: usize) -> Option<TemplateCategory> {
        self.loaded_templates()?.categories.get(group).copied()
    }

    /// Selects the category of the group and the group, the way a click on each would.
    pub(crate) fn choose_group(
        &mut self,
        group: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(category) = self.category_of(group) {
            self.select_entry(Some(Entry::Category(category)), window, cx);
        }
        self.select_template(group, window, cx);
    }

    /// Puts every template in one category, so that a category holds templates that differ in
    /// language and target framework.
    pub(crate) fn put_all_templates_in(
        &mut self,
        category: TemplateCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(loaded) = self.loaded_templates().cloned() else {
            return;
        };
        self.loading = Loading::Ready(Arc::new(Loaded {
            templates: loaded.templates.clone(),
            groups: loaded.groups.clone(),
            categories: vec![category; loaded.groups.len()],
            options_available: loaded.options_available,
            folder_directory: loaded.folder_directory.clone(),
        }));
        self.refresh_entries(window, cx);
    }

    pub(crate) fn selected_template_name(&self) -> Option<String> {
        let (loaded, index) = self.selected_group()?;
        loaded.groups.get(index).map(|group| group.name.clone())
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
        self.framework_choices.clone()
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

/// What the dialog has to look at on disk before it lets anything run.
struct Check {
    /// New Solution: the solution file, which must not exist. An existing solution directory is
    /// fine.
    solution_file: Option<PathBuf>,
    project: Option<ProjectCheck>,
}

enum ProjectCheck {
    /// New Project: the folder the project goes into must not exist.
    Absent { directory: PathBuf },
    /// New Solution: the folder may exist but must be empty. When the project goes directly into
    /// the solution directory, that directory must hold no project file instead.
    Empty {
        directory: PathBuf,
        is_solution_directory: bool,
        /// The project folder as the user wrote it.
        label: String,
    },
}

/// The messages for the two fields a check can fault.
#[derive(Default)]
struct Problems {
    solution: Option<SharedString>,
    project: Option<SharedString>,
}

impl Problems {
    fn any(&self) -> bool {
        self.solution.is_some() || self.project.is_some()
    }
}

async fn exists(fs: &Arc<dyn Fs>, path: &Path) -> bool {
    fs.metadata(path).await.ok().flatten().is_some()
}

async fn is_non_empty_folder(fs: &Arc<dyn Fs>, path: &Path) -> bool {
    if !exists(fs, path).await {
        return false;
    }
    match fs.read_dir(path).await {
        Ok(mut entries) => entries.next().await.is_some(),
        Err(_) => true,
    }
}

async fn find_problems(fs: &Arc<dyn Fs>, check: &Check) -> Problems {
    let mut problems = Problems::default();
    if let Some(file) = &check.solution_file
        && exists(fs, file).await
    {
        problems.solution = Some(
            format!(
                "A file named '{}' already exists in the solution directory.",
                folder_name(file)
            )
            .into(),
        );
    }
    match &check.project {
        Some(ProjectCheck::Absent { directory }) => {
            if exists(fs, directory).await {
                problems.project = Some(exists_message(&folder_name(directory)));
            }
        }
        Some(ProjectCheck::Empty {
            directory,
            is_solution_directory: true,
            ..
        }) => {
            if find_project_file(fs, directory, "").await.is_some() {
                problems.project =
                    Some("The solution directory already contains a project file.".into());
            }
        }
        Some(ProjectCheck::Empty {
            directory,
            is_solution_directory: false,
            label,
        }) => {
            if is_non_empty_folder(fs, directory).await {
                problems.project =
                    Some(format!("The folder '{label}' already exists and is not empty.").into());
            }
        }
        None => {}
    }
    problems
}

fn check_from_plan(plan: &Plan) -> Check {
    Check {
        solution_file: plan.solution.as_ref().map(|solution| solution.file.clone()),
        project: plan.project.as_ref().map(|project| match &plan.solution {
            None => ProjectCheck::Absent {
                directory: project.output_directory.clone(),
            },
            Some(solution) => ProjectCheck::Empty {
                is_solution_directory: project.output_directory == solution.directory,
                label: display_path(
                    &project.output_directory,
                    Some(&solution.directory),
                    paths::home_dir(),
                ),
                directory: project.output_directory.clone(),
            },
        }),
    }
}

/// What must hold before anything runs: nothing is overwritten.
async fn precheck(fs: &Arc<dyn Fs>, plan: &Plan) -> Problems {
    find_problems(fs, &check_from_plan(plan)).await
}

/// The project folder of New Solution as a path relative to the solution directory: empty for an
/// empty value or `.`. An absolute path, a `..` segment and a segment the name validator rejects
/// are errors.
pub(crate) fn project_folder_path(text: &str) -> Result<PathBuf, String> {
    let text = text.trim();
    if text.starts_with(['/', '\\']) || Path::new(text).is_absolute() {
        return Err("The project folder must be relative to the solution directory.".to_string());
    }
    let mut folder = PathBuf::new();
    for segment in text.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => return Err("The project folder cannot contain '..'.".to_string()),
            segment => {
                validate_name(segment).map_err(|error| error.to_string())?;
                folder.push(segment);
            }
        }
    }
    Ok(folder)
}

/// Writes `desired` into `field` while the field still holds what was last written to it.
fn follow(
    field: &Entity<InputField>,
    applied: &mut String,
    desired: String,
    window: &mut Window,
    cx: &mut App,
) {
    let current = field.read(cx).text(cx);
    if current != *applied {
        return;
    }
    *applied = desired.clone();
    if current != desired {
        field.update(cx, |field, cx| field.set_text(&desired, window, cx));
    }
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
    /// Where `dotnet new sln` runs: the solution directory, which the run creates first.
    pub(crate) working_directory: PathBuf,
    /// The folder that holds the solution file.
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
            self.note(&format!("$ mkdir -p {}", solution.directory.display()), cx);
            if let Err(error) = self.fs.create_dir(&solution.directory).await {
                return Outcome::Failed(format!(
                    "Could not create {}: {error:#}",
                    display_path(&solution.directory, None, paths::home_dir())
                ));
            }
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

fn category_icon(category: TemplateCategory) -> IconName {
    match category {
        TemplateCategory::Console => IconName::Terminal,
        TemplateCategory::ClassLibrary => IconName::Book,
        TemplateCategory::Web => IconName::Public,
        TemplateCategory::AiExtensions => IconName::Sparkle,
        TemplateCategory::Services => IconName::Server,
        TemplateCategory::UnitTest => IconName::CheckDouble,
        TemplateCategory::Aspire => IconName::Blocks,
        TemplateCategory::Desktop => IconName::Screen,
        TemplateCategory::Other => IconName::Ellipsis,
    }
}

type FormRow = (Vec<isize>, gpui::AnyElement);

impl NewProjectModal {
    fn render_categories(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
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
        let handle = self.focus_handle_for(BUTTON_CATEGORIES, TAB_CATEGORIES, cx);
        let colors = cx.theme().colors().clone();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let mut section: Option<&'static str> = None;
        for (position, entry) in self.entries.iter().copied().enumerate() {
            let (label, icon, entry_section) = match entry {
                Entry::EmptySolution => ("Empty Solution", IconName::FileTree, None),
                Entry::Category(category) => (
                    category.label(),
                    category_icon(category),
                    Some(category.section()),
                ),
            };
            if entry_section != section {
                if let Some(header) = entry_section {
                    rows.push(
                        div()
                            .px_2()
                            .pt_2()
                            .pb_1()
                            .child(
                                Label::new(header)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .into_any_element(),
                    );
                }
                section = entry_section;
            }
            let hover = colors.element_hover;
            rows.push(
                h_flex()
                    .id(("new-project-category", position))
                    .w_full()
                    .h(px(TEMPLATE_ROW_HEIGHT))
                    .flex_none()
                    .px_2()
                    .gap_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(self.selected == Some(entry), |row| {
                        row.bg(colors.element_selected)
                    })
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_entry(Some(entry), window, cx);
                    }))
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .child(Label::new(label).truncate())
                    .into_any_element(),
            );
        }
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                div()
                    .id("new-project-category-list")
                    .track_focus(&handle)
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.category_scroll)
                    .rounded_sm()
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible({
                        let focus_color = colors.border_focused;
                        move |style| style.border_color(focus_color)
                    })
                    .children(rows),
            )
            .custom_scrollbars(
                Scrollbars::always_visible(ScrollAxes::Vertical)
                    .tracked_scroll_handle(&self.category_scroll)
                    .with_track_along(ScrollAxes::Vertical, colors.elevated_surface_background),
                window,
                cx,
            )
            .into_any_element()
    }

    /// The bordered Template list: the templates that offer the chosen target framework, then
    /// under a divider the ones that do not, dimmed and not selectable.
    fn render_template_list(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(loaded) = self.loaded_templates().cloned() else {
            return div().into_any_element();
        };
        let handle = self.focus_handle_for(BUTTON_TEMPLATES, TAB_TEMPLATES, cx);
        let colors = cx.theme().colors().clone();
        let mut children: Vec<gpui::AnyElement> = Vec::new();
        let mut divider_added = false;
        for (position, row) in self.template_rows.iter().copied().enumerate() {
            let Some(group) = loaded.groups.get(row.group) else {
                continue;
            };
            if !row.supported && !divider_added {
                divider_added = true;
                children.push(
                    div()
                        .w_full()
                        .flex_none()
                        .mt_1()
                        .px_2()
                        .py_1()
                        .border_t_1()
                        .border_color(colors.border_variant)
                        .child(
                            Label::new(UNSUPPORTED_HEADER)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .into_any_element(),
                );
            }
            let text_color = if row.supported {
                Color::Default
            } else {
                Color::Disabled
            };
            let hover = colors.element_hover;
            let group_index = row.group;
            children.push(
                h_flex()
                    .id(("new-project-template", position))
                    .w_full()
                    .h(px(TEMPLATE_ROW_HEIGHT))
                    .flex_none()
                    .px_2()
                    .gap_2()
                    .when(self.selected_template == Some(row.group), |row| {
                        row.bg(colors.element_selected)
                    })
                    .when(row.supported, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_template(group_index, window, cx);
                            }))
                    })
                    .child(Icon::new(IconName::FileCode).size(IconSize::Small).color(
                        if row.supported {
                            Color::Muted
                        } else {
                            Color::Disabled
                        },
                    ))
                    .child(Label::new(group.name.clone()).color(text_color).truncate())
                    .into_any_element(),
            );
        }
        if children.is_empty() {
            children.push(
                div()
                    .p_2()
                    .child(Label::new("No templates match.").color(Color::Muted))
                    .into_any_element(),
            );
        }
        let focused = handle.contains_focused(window, cx);
        div()
            .relative()
            .w_full()
            .h(px(TEMPLATE_ROW_HEIGHT * TEMPLATE_ROWS_SHOWN + 2.))
            .debug_selector(|| "new-project-template-list".into())
            .rounded_md()
            .border_1()
            .border_color(if focused {
                colors.border_focused
            } else {
                colors.border_variant
            })
            .child(
                div()
                    .id("new-project-template-list")
                    .track_focus(&handle)
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.template_scroll)
                    .children(children),
            )
            .custom_scrollbars(
                Scrollbars::always_visible(ScrollAxes::Vertical)
                    .tracked_scroll_handle(&self.template_scroll)
                    .with_track_along(ScrollAxes::Vertical, colors.elevated_surface_background),
                window,
                cx,
            )
            .into_any_element()
    }

    /// Adjacent buttons, the chosen language filled; one tab stop each.
    fn language_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        h_flex()
            .gap_1()
            .children(self.language_choices.iter().cloned().enumerate().map(
                |(position, language)| {
                    let selected = self.language.as_deref() == Some(language.as_str());
                    let chosen = language.clone();
                    Button::new(("new-project-language", position), language)
                        .style(if selected {
                            ButtonStyle::Filled
                        } else {
                            ButtonStyle::Subtle
                        })
                        .toggle_state(selected)
                        .tab_index(TAB_LANGUAGE + position as isize)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_language(chosen.clone(), window, cx);
                        }))
                },
            ))
            .into_any_element()
    }

    /// Where the project (or the solution and its project) will be created, from the fields as
    /// they are.
    pub(crate) fn creation_hint(&self, cx: &App) -> Option<String> {
        let directory = self.location_path(cx).ok()?;
        let name = self.name.read(cx).text(cx);
        let name = name.trim();
        let shown = |path: &Path| display_path(path, None, paths::home_dir());
        match self.mode {
            Mode::Project { .. } => {
                if name.is_empty() {
                    return None;
                }
                Some(format!(
                    "Project will be created in {}",
                    shown(&directory.join(name))
                ))
            }
            Mode::Solution => {
                let solution_name = self.solution_name.read(cx).text(cx);
                let solution_name = solution_name.trim();
                if solution_name.is_empty() {
                    return None;
                }
                let file = directory.join(format!("{solution_name}.{}", self.format.as_str()));
                let mut hint = format!("Solution: {}", shown(&file));
                if self.has_project()
                    && !name.is_empty()
                    && let Ok(output) = self.project_output(&directory, cx)
                {
                    hint.push_str(&format!(" · Project: {}", shown(&output)));
                }
                Some(hint)
            }
        }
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
        // The trigger is as wide as its text needs, at least `DROPDOWN_MIN_WIDTH`, and keeps its
        // text at the left: `full_width` would stretch it over the whole column and centre the
        // text.
        let label = h_flex()
            .min_w(rems(DROPDOWN_MIN_WIDTH))
            .child(Label::new(current))
            .into_any_element();
        DropdownMenu::new_with_element(
            id,
            label,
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

    /// The label in a column of fixed width at the left, the control in the column beside it.
    fn labelled(label: impl Into<SharedString>, control: impl IntoElement) -> gpui::Div {
        h_flex()
            .w_full()
            .gap_3()
            .items_start()
            .child(
                h_flex()
                    .w(px(LABEL_WIDTH))
                    .h_8()
                    .flex_none()
                    .child(Label::new(label.into()).size(LabelSize::Small).truncate()),
            )
            .child(div().flex_1().min_w_0().child(control))
    }

    /// A control in the second column with no label, for checkboxes and hints.
    fn indented(control: impl IntoElement) -> gpui::Div {
        h_flex()
            .w_full()
            .gap_3()
            .items_start()
            .child(div().w(px(LABEL_WIDTH)).flex_none())
            .child(div().flex_1().min_w_0().child(control))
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
                let row = self.checkbox_row(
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
                );
                Self::indented(row).into_any_element()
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
                let control = v_flex()
                    .w_full()
                    .gap_1()
                    .items_start()
                    .child(menu)
                    .when_some(short, |this, short| {
                        this.child(
                            Label::new(short)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    });
                div()
                    .id(SharedString::from(format!("new-project-choice-{name}")))
                    .w_full()
                    .when(!description.is_empty(), |this| {
                        this.tooltip(Tooltip::text(description.clone()))
                    })
                    .child(Self::labelled(label, control))
                    .into_any_element()
            }
            ParameterKind::Text | ParameterKind::Integer => match self.text_inputs.get(&name) {
                Some(input) => Self::labelled(label, input.clone()).into_any_element(),
                None => div().into_any_element(),
            },
        }
    }

    /// The rows for the target framework, the language and the template list.
    fn render_target_rows(
        &mut self,
        rows: &mut Vec<FormRow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.framework_choices.is_empty() {
            let choices = self
                .framework_choices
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
            rows.push((
                vec![TAB_FRAMEWORK],
                Self::labelled(
                    "Target framework",
                    h_flex().child(
                        div()
                            .debug_selector(|| "new-project-framework-trigger".into())
                            .child(menu),
                    ),
                )
                .into_any_element(),
            ));
        }
        if !self.language_choices.is_empty() {
            let tab_indexes = (0..self.language_choices.len())
                .map(|position| TAB_LANGUAGE + position as isize)
                .collect();
            rows.push((
                tab_indexes,
                Self::labelled("Language", self.language_toggle(cx)).into_any_element(),
            ));
        }
        let description = self
            .selected_group()
            .and_then(|(loaded, index)| {
                loaded
                    .groups
                    .get(index)
                    .map(|group| group.description.clone())
            })
            .filter(|description| !description.is_empty());
        let list = self.render_template_list(window, cx);
        let control =
            v_flex()
                .w_full()
                .gap_2()
                .child(list)
                .when_some(description, |this, description| {
                    this.child(
                        Label::new(description)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                });
        rows.push((
            vec![TAB_TEMPLATES],
            Self::labelled("Template", control).into_any_element(),
        ));
    }

    /// The options of the selected template: the shown ones, then the Advanced header and, when
    /// it is open, the advanced ones.
    fn render_option_rows(
        &mut self,
        rows: &mut Vec<FormRow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.form.shown.clone();
        for parameter in &shown {
            let tab_index = parameter_tab_index(&self.form, &parameter.name);
            let element = self.render_parameter(parameter, tab_index, window, cx);
            rows.push((vec![tab_index], element));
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
                );
            rows.push((
                vec![tab_index],
                Self::indented(advanced_row).into_any_element(),
            ));
            if open {
                for parameter in &advanced {
                    let tab_index = parameter_tab_index(&self.form, &parameter.name);
                    let element = self.render_parameter(parameter, tab_index, window, cx);
                    rows.push((vec![tab_index], element));
                }
            }
        }
    }

    /// The solution directory (or project directory) field with its browse button.
    fn directory_row(&self, cx: &mut Context<Self>) -> FormRow {
        let label = if self.mode == Mode::Solution {
            "Solution directory"
        } else {
            "Project directory"
        };
        let control = h_flex()
            .w_full()
            .gap_1()
            .items_start()
            .child(div().flex_1().min_w_0().child(self.location.clone()))
            .child(
                IconButton::new("new-project-browse", IconName::Folder)
                    .icon_size(IconSize::Small)
                    .size(ButtonSize::Large)
                    .style(ButtonStyle::Subtle)
                    .tooltip(Tooltip::text("Choose folder…"))
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
            );
        (
            vec![TAB_LOCATION],
            Self::labelled(label, control).into_any_element(),
        )
    }

    /// The scrolling form: its direct children are the rows `reveal_focused` scrolls to, so the
    /// tab indexes of the controls of each row are recorded with its position.
    fn render_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut rows: Vec<FormRow> = Vec::new();
        if self
            .loaded_templates()
            .is_some_and(|loaded| !loaded.options_available)
        {
            rows.push((
                Vec::new(),
                Label::new(
                    "Template options are unavailable: the template cache could not be read.",
                )
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            ));
        }
        let has_project = self.has_project();
        if self.mode == Mode::Solution {
            let format_menu = self.choice_menu(
                "new-project-format",
                SharedString::from(self.format.as_str()),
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
            let solution_row = h_flex()
                .w_full()
                .gap_2()
                .items_start()
                .child(div().flex_1().min_w_0().child(self.solution_name.clone()))
                .child(format_menu);
            rows.push((
                vec![TAB_FIRST_FIELD, TAB_FORMAT],
                Self::labelled("Solution name", solution_row).into_any_element(),
            ));
            if has_project {
                rows.push((
                    vec![TAB_SOLUTION_PROJECT_NAME],
                    Self::labelled("Project name", self.name.clone()).into_any_element(),
                ));
                rows.push((
                    vec![TAB_PROJECT_FOLDER],
                    Self::labelled("Project folder", self.project_folder.clone())
                        .into_any_element(),
                ));
            }
            rows.push(self.directory_row(cx));
        } else if has_project {
            rows.push((
                vec![TAB_FIRST_FIELD],
                Self::labelled("Project name", self.name.clone()).into_any_element(),
            ));
            rows.push(self.directory_row(cx));
        }
        if self.mode == Mode::Solution || has_project {
            if let Some(hint) = self.creation_hint(cx) {
                rows.push((
                    Vec::new(),
                    Self::indented(Label::new(hint).size(LabelSize::XSmall).color(Color::Muted))
                        .into_any_element(),
                ));
            }
        }
        if self.mode == Mode::Solution {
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
            rows.push((vec![TAB_GIT], Self::indented(row).into_any_element()));
        }
        if has_project {
            self.render_target_rows(&mut rows, window, cx);
            self.render_option_rows(&mut rows, window, cx);
            let row = self.checkbox_row(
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
            );
            rows.push((
                vec![TAB_RESTORE],
                Self::indented(row)
                    .debug_selector(|| "new-project-restore-row".into())
                    .into_any_element(),
            ));
        }
        let preview = self.preview(cx);
        rows.push((
            Vec::new(),
            Self::indented(self.render_preview(preview, cx)).into_any_element(),
        ));
        self.form_tab_children = rows
            .iter()
            .enumerate()
            .flat_map(|(position, (tab_indexes, _))| {
                tab_indexes
                    .iter()
                    .map(move |tab_index| (*tab_index, position))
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
        let modal_size = self.current_size(window.viewport_size());
        let categories = self.render_categories(window, cx);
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
            .on_drag_move(cx.listener(Self::drag_resize))
            .elevation_3(cx)
            .relative()
            .overflow_hidden()
            .w(modal_size.width)
            .h(modal_size.height)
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
                            .w(px(SIDEBAR_WIDTH))
                            .flex_none()
                            .h_full()
                            .min_h_0()
                            .p_2()
                            .gap_2()
                            .border_r_1()
                            .border_color(colors.border_variant)
                            .child(self.search.clone())
                            .child(categories),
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
                h_flex()
                    .flex_none()
                    .pl_3()
                    .pr(px(FOOTER_GRIP_CLEARANCE))
                    .py_2()
                    .gap_2()
                    .justify_between()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(footer_message.map(|message| {
                                Label::new(message)
                                    .size(LabelSize::Small)
                                    .color(Color::Error)
                                    .line_clamp(2)
                            })),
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
                            .child(
                                Self::focus_ring(
                                    create_focused,
                                    Button::new(BUTTON_CREATE, "Create")
                                        .style(ButtonStyle::Filled)
                                        .track_focus(&create_focus)
                                        .disabled(!can_create)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.create(window, cx);
                                        })),
                                    focus_color,
                                )
                                .debug_selector(|| "new-project-create".into()),
                            ),
                    ),
            )
            .child(
                div()
                    .id("new-project-resize-grip")
                    .debug_selector(|| "new-project-resize-grip".into())
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .size_4()
                    .cursor_nwse_resize()
                    .on_drag(ResizeGrip, |_, _, _, cx| cx.new(|_| DragGhost))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Icon::new(IconName::ArrowDownRight)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
    }
}
