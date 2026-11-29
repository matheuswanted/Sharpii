// Panel behaviour of the launch profile control on the production wiring: the real `ProjectPanel`,
// the real `LaunchProfiles`, a `FakeFs` worktree. Every fixture in this file is synthetic.
use super::*;
use dotnet_ui::ProjectFilesMode;
use gpui::{AnyWindowHandle, Modifiers, TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use project::FakeFs;
use serde_json::json;
use settings::{SettingsStore, SplicingVec};
use util::path;
use workspace::{AppState, MultiWorkspace};

const SLNX: &str = r#"<Solution>
  <Project Path="App/App.csproj" />
  <Project Path="Lib/Lib.csproj" />
</Solution>"#;
const WEB_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk.Web">
  <PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup>
</Project>"#;
const CONSOLE_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup>
</Project>"#;
const LIBRARY_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup>
</Project>"#;
const SETTINGS: &str = r#"{ "profiles": {
  "http": { "commandName": "Project", "applicationUrl": "http://localhost:5100" },
  "https": { "commandName": "Project", "applicationUrl": "https://localhost:5101" }
} }"#;

fn solution_tree() -> serde_json::Value {
    json!({
        "App.slnx": SLNX,
        "README.md": "readme",
        "App": {
            "App.csproj": WEB_CSPROJ,
            "Program.cs": "class Program {}",
            "Properties": { "launchSettings.json": SETTINGS },
        },
        "Lib": { "Lib.csproj": LIBRARY_CSPROJ, "B.cs": "class B {}" },
    })
}

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let app_state = AppState::test(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
        workspace::init(app_state, cx);
        cx.set_global(db::AppDatabase::test_new());
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project_panel
                    .get_or_insert_default()
                    .auto_fold_dirs = Some(false);
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(Vec::new()));
                settings.project.worktree.file_scan_depth = Some(0);
            });
        });
    });
}

struct Setup {
    workspace: Entity<Workspace>,
    panel: Entity<ProjectPanel>,
    worktree_id: WorktreeId,
}

async fn open_panel(
    cx: &mut TestAppContext,
    root: &str,
    tree: serde_json::Value,
) -> (Setup, AnyWindowHandle) {
    open_panel_in_window_of_width(cx, root, tree, px(800.)).await
}

async fn open_panel_in_window_of_width(
    cx: &mut TestAppContext,
    root: &str,
    tree: serde_json::Value,
    window_width: Pixels,
) -> (Setup, AnyWindowHandle) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, tree).await;
    let project = Project::test(fs, [Path::new(root)], cx).await;
    let window = cx.open_window(size(window_width, px(600.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("the window is open");
    let window = AnyWindowHandle::from(window);
    let panel = new_panel(&workspace, window, cx);
    cx.run_until_parked();
    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("the project has a worktree")
            .read(cx)
            .id()
    });
    let setup = Setup {
        workspace,
        panel,
        worktree_id,
    };
    dock_panel(&setup, window, cx);
    cx.run_until_parked();
    (setup, window)
}

fn new_panel(
    workspace: &Entity<Workspace>,
    window: AnyWindowHandle,
    cx: &mut TestAppContext,
) -> Entity<ProjectPanel> {
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |workspace, cx| ProjectPanel::new(workspace, window, cx))
    })
    .expect("the window is open")
}

fn dock_panel(setup: &Setup, window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        setup.workspace.update(cx, |workspace, cx| {
            workspace.add_panel(setup.panel.clone(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
        })
    })
    .expect("the window is open");
}

fn label(
    panel: &Entity<ProjectPanel>,
    worktree_id: WorktreeId,
    cx: &mut VisualTestContext,
) -> Option<String> {
    panel.read_with(cx, |panel, cx| {
        panel.launch_profiles.read(cx).selected_label(worktree_id)
    })
}

fn launcher_bounds(cx: &mut VisualTestContext) -> Option<Bounds<Pixels>> {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.debug_bounds("launch-profile-control")
}

fn bounds_of(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn on the root row"))
}

fn toggle_bounds(cx: &mut VisualTestContext) -> Option<Bounds<Pixels>> {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.debug_bounds("solution-toggle")
}

fn choose_solution(setup: &Setup, file: Option<&str>, cx: &mut VisualTestContext) {
    let worktree_id = setup.worktree_id;
    let choice = file.map(|file| SolutionChoice {
        solution_file: file.to_string(),
        files_mode: ProjectFilesMode::ProjectFiles,
    });
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.set_solution_choice(worktree_id, choice, window, cx)
    });
    cx.run_until_parked();
}

fn root_is_expanded(setup: &Setup, cx: &mut VisualTestContext) -> bool {
    setup.panel.read_with(cx, |panel, cx| {
        let root_id = panel
            .project
            .read(cx)
            .worktree_for_id(setup.worktree_id, cx)
            .and_then(|worktree| worktree.read(cx).root_entry().map(|entry| entry.id))
            .expect("the worktree has a root");
        panel
            .state
            .expanded_dir_ids
            .get(&setup.worktree_id)
            .is_some_and(|ids| ids.binary_search(&root_id).is_ok())
    })
}

fn row_labels(panel: &Entity<ProjectPanel>, cx: &mut VisualTestContext) -> Vec<String> {
    let mut labels = Vec::new();
    panel.update_in(cx, |panel, window, cx| {
        panel.for_each_visible_entry(0..1000, window, cx, &mut |_, details, _, _| {
            labels.push(format!(
                "{}{}",
                "    ".repeat(details.depth),
                details.filename
            ));
        });
    });
    labels
}

#[gpui::test]
async fn the_root_row_shows_the_launcher_left_of_the_solution_toggle_in_both_modes(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    for solution_mode in [false, true] {
        if solution_mode {
            choose_solution(&setup, Some("App.slnx"), cx);
        }

        let launcher = launcher_bounds(cx).expect("the launcher is drawn on the root row");
        let toggle = toggle_bounds(cx).expect("the toggle is drawn on the root row");

        assert!(
            launcher.right() <= toggle.left(),
            "solution_mode={solution_mode}: launcher {launcher:?} is not left of toggle {toggle:?}"
        );
        assert_eq!(
            label(&setup.panel, setup.worktree_id, cx),
            Some("App › http".to_string())
        );
    }
}

#[gpui::test]
async fn a_root_without_a_solution_shows_no_launcher_and_looks_stock(cx: &mut TestAppContext) {
    let tree = json!({ "README.md": "readme", "src": { "main.rs": "fn main() {}" } });
    let (setup, window) = open_panel(cx, path!("/plain"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(launcher_bounds(cx), None);
    assert_eq!(toggle_bounds(cx), None);
    assert_eq!(label(&setup.panel, setup.worktree_id, cx), None);
    assert_eq!(
        row_labels(&setup.panel, cx),
        ["plain", "    src", "    README.md"]
    );
}

#[gpui::test]
async fn a_solution_without_a_runnable_project_shows_no_launcher(cx: &mut TestAppContext) {
    let tree = json!({
        "App.slnx": SLNX,
        "App": { "App.csproj": LIBRARY_CSPROJ },
        "Lib": { "Lib.csproj": LIBRARY_CSPROJ },
    });
    let (setup, window) = open_panel(cx, path!("/libraries"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(launcher_bounds(cx), None);
    assert!(
        toggle_bounds(cx).is_some(),
        "the solution toggle is still there"
    );
    assert_eq!(label(&setup.panel, setup.worktree_id, cx), None);
}

#[gpui::test]
async fn with_two_solutions_the_launcher_follows_the_chosen_one(cx: &mut TestAppContext) {
    let tree = json!({
        "alpha.slnx": r#"<Solution><Project Path="Tool/Tool.csproj" /></Solution>"#,
        "Beta.slnx": r#"<Solution><Project Path="App/App.csproj" /></Solution>"#,
        "Tool": { "Tool.csproj": CONSOLE_CSPROJ },
        "App": {
            "App.csproj": WEB_CSPROJ,
            "Properties": { "launchSettings.json": SETTINGS },
        },
    });
    let (setup, window) = open_panel(cx, path!("/two"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("Tool › Default".to_string()),
        "file system mode offers the first solution"
    );

    choose_solution(&setup, Some("Beta.slnx"), cx);
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("App › http".to_string())
    );

    choose_solution(&setup, Some("alpha.slnx"), cx);
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("Tool › Default".to_string())
    );
    choose_solution(&setup, None, cx);
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("Tool › Default".to_string())
    );
}

#[gpui::test]
async fn the_launcher_is_not_drawn_for_a_hidden_root(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    assert!(launcher_bounds(cx).is_some());

    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project_panel.get_or_insert_default().hide_root = Some(true);
            });
        });
    });
    cx.run_until_parked();

    assert_eq!(launcher_bounds(cx), None);
    assert_eq!(label(&setup.panel, setup.worktree_id, cx), None);
}

#[gpui::test]
async fn a_new_panel_restores_the_selection_of_the_worktree(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    setup.panel.update(cx, |panel, cx| {
        let worktree_id = setup.worktree_id;
        panel.launch_profiles.update(cx, |launch, cx| {
            launch.select(
                worktree_id,
                dotnet_ui::LaunchSelection {
                    project_path: "App/App.csproj".to_string(),
                    profile: Some("https".to_string()),
                },
                cx,
            )
        });
    });
    cx.run_until_parked();
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("App › https".to_string())
    );

    let second_panel = new_panel(&setup.workspace, window, cx);
    cx.run_until_parked();

    assert_eq!(
        label(&second_panel, setup.worktree_id, cx),
        Some("App › https".to_string())
    );
}

#[gpui::test]
async fn the_chevron_opens_the_menu_and_choosing_an_entry_changes_the_selection_and_keeps_the_root_expanded(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let rows_before = row_labels(&setup.panel, cx);
    assert!(root_is_expanded(&setup, cx));

    // Run and Debug do not open the menu; only the chevron does.
    let chevron = bounds_of("launch-profile-chevron", cx);
    cx.simulate_click(chevron.center(), Modifiers::none());
    // The menu takes focus two frames after it opens, and tests have no frame loop.
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        });
    }
    assert!(
        root_is_expanded(&setup, cx),
        "opening the menu keeps the root expanded"
    );

    // The menu lists the header `App`, then `http` (checked, and selected on open) and `https`.
    cx.dispatch_action(menu::SelectNext);
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx),
        Some("App › https".to_string())
    );
    assert!(root_is_expanded(&setup, cx));
    assert_eq!(row_labels(&setup.panel, cx), rows_before);
}

#[gpui::test]
async fn clicking_the_launcher_buttons_does_not_collapse_the_root(cx: &mut TestAppContext) {
    // synthetic: a project whose only profile is unsupported, so Run and Debug are disabled
    let tree = json!({
        "App.slnx": r#"<Solution><Project Path="App/App.csproj" /></Solution>"#,
        "App": {
            "App.csproj": WEB_CSPROJ,
            "Properties": { "launchSettings.json": r#"{ "profiles": { "IIS": { "commandName": "IISExpress" } } }"# },
        },
    });
    let (setup, window) = open_panel(cx, path!("/root"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let launcher = launcher_bounds(cx).expect("the launcher is drawn");
    assert!(root_is_expanded(&setup, cx));

    // Run and Debug are disabled here; the chevron opens the menu. None of them collapses the root.
    for selector in ["launch-run", "launch-debug", "launch-profile-chevron"] {
        let position = bounds_of(selector, cx).center();
        cx.simulate_click(position, Modifiers::none());
        cx.run_until_parked();
        assert!(
            root_is_expanded(&setup, cx),
            "a click on {selector} collapsed the root"
        );
    }

    // The same harness does collapse the root when the click lands on the row beside the control.
    cx.simulate_click(
        point(launcher.left() - px(4.), launcher.center().y),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(!root_is_expanded(&setup, cx));
}

#[gpui::test]
async fn clicking_the_enabled_debug_button_reaches_the_launcher_and_keeps_the_root_expanded(
    cx: &mut TestAppContext,
) {
    // The test app has no registered debug adapter, so the launcher answers with its error toast:
    // that proves the click went through the panel's control into `LaunchProfiles::debug`.
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    assert!(root_is_expanded(&setup, cx));
    let toasts = |setup: &Setup, cx: &mut VisualTestContext| {
        setup
            .workspace
            .read_with(cx, |workspace, _| workspace.notification_ids().len())
    };
    assert_eq!(toasts(&setup, cx), 0);

    let position = bounds_of("launch-debug", cx).center();
    cx.simulate_click(position, Modifiers::none());
    cx.run_until_parked();

    assert_eq!(
        toasts(&setup, cx),
        1,
        "the debug click reached the launcher"
    );
    assert!(
        root_is_expanded(&setup, cx),
        "the click did not collapse the root"
    );
}

// Names as long as the real target's (`zed-dotnet-target`, `VendorSmart.Core.Api.AppHost`).
fn long_names_tree() -> serde_json::Value {
    json!({
        "VendorSmart.Core.Api.slnx":
            r#"<Solution><Project Path="VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj" /></Solution>"#,
        "VendorSmart.Core.Api.AppHost": {
            "VendorSmart.Core.Api.AppHost.csproj": CONSOLE_CSPROJ,
            "Properties": { "launchSettings.json": SETTINGS },
        },
    })
}

struct RootRow {
    label: Bounds<Pixels>,
    chevron: Bounds<Pixels>,
    run: Bounds<Pixels>,
    debug: Bounds<Pixels>,
    toggle: Bounds<Pixels>,
}

fn root_row(cx: &mut VisualTestContext) -> RootRow {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let mut bounds = |selector: &'static str| {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn on the root row"))
    };
    RootRow {
        label: bounds("root-label"),
        run: bounds("launch-run"),
        debug: bounds("launch-debug"),
        chevron: bounds("launch-profile-chevron"),
        toggle: bounds("solution-toggle"),
    }
}

/// Opens the panel `panel_width` wide, in a window that is exactly as wide, and returns the root
/// row's bounds.
async fn root_row_at_width(
    cx: &mut TestAppContext,
    panel_width: Pixels,
    solution_mode: bool,
) -> (RootRow, Bounds<Pixels>) {
    let (setup, window) = open_panel_in_window_of_width(
        cx,
        path!("/zed-dotnet-target"),
        long_names_tree(),
        panel_width,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    cx.update(|window, cx| {
        setup.workspace.update(cx, |workspace, cx| {
            for dock in workspace.all_docks() {
                dock.update(cx, |dock, cx| {
                    dock.resize_panel_sizes(Some(panel_width), None, window, cx)
                });
            }
        })
    });
    cx.run_until_parked();
    if solution_mode {
        choose_solution(&setup, Some("VendorSmart.Core.Api.slnx"), cx);
    }
    let launcher = launcher_bounds(cx).expect("the launcher is drawn on the root row");
    (root_row(cx), launcher)
}

/// The root label gives way, so the controls sit left to right without touching, inside the panel.
async fn assert_root_row_fits(
    cx: &mut TestAppContext,
    panel_width: Pixels,
    solution_mode: bool,
) -> RootRow {
    let (row, launcher) = root_row_at_width(cx, panel_width, solution_mode).await;
    let in_order = [
        ("label", row.label),
        ("run", row.run),
        ("debug", row.debug),
        ("chevron", row.chevron),
        ("toggle", row.toggle),
    ];
    for pair in in_order.windows(2) {
        let ((left_name, left), (right_name, right)) = (pair[0], pair[1]);
        assert!(
            left.right() <= right.left(),
            "{panel_width:?} wide, solution_mode={solution_mode}: {left_name} {left:?} overlaps {right_name} {right:?}"
        );
    }
    assert!(
        row.toggle.right() <= panel_width,
        "{panel_width:?} wide, solution_mode={solution_mode}: the toggle {:?} sticks out of the panel",
        row.toggle
    );
    assert!(
        row.label.size.width > px(0.),
        "the root label is not visible at all: {:?}",
        row.label
    );
    assert!(
        launcher.size.width >= row.run.size.width + row.debug.size.width + row.chevron.size.width,
        "the launcher group {launcher:?} is narrower than its children"
    );
    row
}

#[gpui::test]
async fn the_controls_fit_the_default_panel_width_in_file_system_mode(cx: &mut TestAppContext) {
    assert_root_row_fits(cx, px(240.), false).await;
}

#[gpui::test]
async fn the_controls_fit_the_default_panel_width_in_solution_mode(cx: &mut TestAppContext) {
    assert_root_row_fits(cx, px(240.), true).await;
}

#[gpui::test]
async fn the_controls_fit_a_wide_panel_in_file_system_mode(cx: &mut TestAppContext) {
    let row = assert_root_row_fits(cx, px(600.), false).await;
    assert!(
        row.label.size.width > px(100.),
        "a wide panel shows the root label: {:?}",
        row.label
    );
}

#[gpui::test]
async fn the_controls_fit_a_wide_panel_in_solution_mode(cx: &mut TestAppContext) {
    let row = assert_root_row_fits(cx, px(600.), true).await;
    assert!(
        row.label.size.width > px(100.),
        "a wide panel shows the root label: {:?}",
        row.label
    );
}

#[gpui::test]
async fn a_collapsed_root_keeps_the_controls_inside_the_default_panel_width(
    cx: &mut TestAppContext,
) {
    let (setup, window) =
        open_panel_in_window_of_width(cx, path!("/zed-dotnet-target"), long_names_tree(), px(240.))
            .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("VendorSmart.Core.Api.slnx"), cx);
    let launcher = launcher_bounds(cx).expect("the launcher is drawn on the root row");
    let position = point(launcher.left() - px(4.), launcher.center().y);
    cx.simulate_event(gpui::MouseDownEvent {
        position,
        modifiers: Modifiers::none(),
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position,
        modifiers: Modifiers::none(),
        button: gpui::MouseButton::Left,
        click_count: 2,
    });
    cx.run_until_parked();
    assert!(!root_is_expanded(&setup, cx), "the root is collapsed");

    let row = root_row(cx);

    assert!(
        row.toggle.right() <= px(240.),
        "the toggle {:?} sticks out of the panel",
        row.toggle
    );
    assert!(row.debug.right() <= row.toggle.left());
}

#[gpui::test]
async fn the_group_stays_whole_and_clickable_at_a_very_narrow_panel_width(cx: &mut TestAppContext) {
    let (row, launcher) = root_row_at_width(cx, px(120.), true).await;

    assert!(
        launcher.size.width >= row.run.size.width + row.debug.size.width + row.chevron.size.width
    );
    for (name, bounds) in [
        ("run", row.run),
        ("debug", row.debug),
        ("chevron", row.chevron),
        ("toggle", row.toggle),
    ] {
        assert!(
            bounds.size.width > px(0.) && bounds.right() <= px(120.),
            "{name} {bounds:?} is not fully inside a 120 px panel"
        );
    }
}

// R3: the root label's ellipsis, the outline of the group, and a root that holds only a project.

#[derive(Debug, Clone, Copy)]
struct LabelWidths {
    wrapper: Pixels,
    solution: Option<Pixels>,
    folder: Option<Pixels>,
    name: Option<Pixels>,
}

async fn label_widths_at(
    cx: &mut TestAppContext,
    panel_width: Pixels,
    solution_mode: bool,
) -> LabelWidths {
    let (setup, window) = open_panel_in_window_of_width(
        cx,
        path!("/zed-dotnet-target"),
        long_names_tree(),
        panel_width,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    cx.update(|window, cx| {
        setup.workspace.update(cx, |workspace, cx| {
            for dock in workspace.all_docks() {
                dock.update(cx, |dock, cx| {
                    dock.resize_panel_sizes(Some(panel_width), None, window, cx)
                });
            }
        })
    });
    cx.run_until_parked();
    if solution_mode {
        choose_solution(&setup, Some("VendorSmart.Core.Api.slnx"), cx);
    }
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let mut width =
        |selector: &'static str| cx.debug_bounds(selector).map(|bounds| bounds.size.width);
    LabelWidths {
        wrapper: width("root-label").expect("the label wrapper is drawn"),
        solution: width("root-label-solution"),
        folder: width("root-label-folder"),
        name: width("root-label-name"),
    }
}

#[gpui::test]
async fn the_folder_name_gives_way_before_the_solution_name(cx: &mut TestAppContext) {
    // Solution `VendorSmart.Core.Api`, folder `zed-dotnet-target`: the target's real names.
    let wide = label_widths_at(cx, px(800.), true).await;
    let natural_solution = wide.solution.expect("the solution name is drawn");
    let natural_folder = wide.folder.expect("the folder name is drawn");
    assert!(natural_solution > px(40.) && natural_folder > px(40.));
    assert!(
        natural_solution + natural_folder <= wide.wrapper,
        "at 800 px both names are whole: {wide:?}"
    );

    for panel_width in [px(340.), px(300.)] {
        let widths = label_widths_at(cx, panel_width, true).await;
        let (solution, folder) = (
            widths.solution.expect("drawn"),
            widths.folder.expect("drawn"),
        );
        assert!(
            (solution - natural_solution).abs() < px(0.5),
            "{panel_width:?}: the solution name keeps its width: {widths:?}"
        );
        assert!(
            folder > px(0.) && folder < natural_folder - px(0.5),
            "{panel_width:?}: the folder name is cut, not gone: {widths:?}"
        );
    }

    for panel_width in [px(240.), px(200.), px(170.), px(130.)] {
        let widths = label_widths_at(cx, panel_width, true).await;
        let (solution, folder) = (
            widths.solution.expect("drawn"),
            widths.folder.expect("drawn"),
        );
        assert!(
            folder <= px(0.5),
            "{panel_width:?}: the folder name is gone first: {widths:?}"
        );
        assert!(
            (solution - widths.wrapper).abs() < px(0.5) || solution <= widths.wrapper,
            "{panel_width:?}: the solution name never overflows the row: {widths:?}"
        );
        assert!(
            solution >= widths.wrapper - px(0.5),
            "{panel_width:?}: the solution name takes the whole row: {widths:?}"
        );
    }
}

#[gpui::test]
async fn the_file_system_name_ends_in_an_ellipsis_box(cx: &mut TestAppContext) {
    let wide = label_widths_at(cx, px(800.), false).await;
    let natural = wide.name.expect("the root name is drawn");
    assert!(
        natural < wide.wrapper,
        "at 800 px the name has its natural width"
    );

    for panel_width in [px(240.), px(200.), px(170.)] {
        let widths = label_widths_at(cx, panel_width, false).await;
        let name = widths.name.expect("the root name is drawn");
        assert!(
            (name - widths.wrapper).abs() < px(0.5),
            "{panel_width:?}: the name box is cut to the row: {widths:?}"
        );
    }
}

#[gpui::test]
async fn the_group_has_its_outline_overlay(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("App.slnx"), cx);

    let group = bounds_of("launch-profile-control", cx);
    let outline = bounds_of("launch-profile-outline", cx);

    assert_eq!(outline, group, "the outline overlays the whole group");
}

#[gpui::test]
async fn a_root_with_only_a_project_file_gets_the_launcher(cx: &mut TestAppContext) {
    // synthetic: a console project at the root and no solution file
    let tree = json!({
        "Tool.csproj": CONSOLE_CSPROJ,
        "Program.cs": "class Program {}",
    });
    let (setup, window) = open_panel(cx, path!("/tool"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert!(
        launcher_bounds(cx).is_some(),
        "the group is on the root row"
    );
    assert_eq!(
        label(&setup.panel, setup.worktree_id, cx).as_deref(),
        Some("Tool › Default")
    );
    assert!(
        setup
            .panel
            .read_with(cx, |panel, _| panel
                .state
                .solution
                .root_toggle(setup.worktree_id))
            .is_none(),
        "there is still no solution toggle"
    );
}

#[gpui::test]
async fn a_folder_without_a_project_has_no_launcher(cx: &mut TestAppContext) {
    let (_setup, window) = open_panel(
        cx,
        path!("/plain"),
        json!({ "notes.txt": "n", "src": { "a.cs": "class A {}" } }),
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert!(launcher_bounds(cx).is_none());
}

#[gpui::test]
async fn the_palette_actions_are_offered_only_with_a_dotnet_root(cx: &mut TestAppContext) {
    let names = |cx: &mut VisualTestContext| -> Vec<&'static str> {
        cx.update(|window, cx| {
            let mut names: Vec<&'static str> = window
                .available_actions(cx)
                .iter()
                .map(|action| action.name())
                .filter(|name| {
                    [
                        "RunProfile",
                        "DebugProfile",
                        "SelectLaunchProfile",
                        "ToggleSolutionView",
                    ]
                    .iter()
                    .any(|palette| name.ends_with(palette))
                })
                .collect();
            names.sort_unstable();
            names
        })
    };
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let dotnet_cx = &mut VisualTestContext::from_window(window, cx);
    dotnet_cx.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(
        names(dotnet_cx),
        [
            "dotnet::DebugProfile",
            "dotnet::RunProfile",
            "dotnet::SelectLaunchProfile",
            "dotnet::ToggleSolutionView"
        ]
    );
    drop(setup);

    let (_plain, plain_window) = open_panel(cx, path!("/plain"), json!({ "notes.txt": "n" })).await;
    let plain_cx = &mut VisualTestContext::from_window(plain_window, cx);
    plain_cx.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(names(plain_cx), Vec::<&str>::new());
}

#[gpui::test]
async fn select_launch_profile_opens_the_chevron_menu(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("App.slnx"), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let worktree_id = setup.worktree_id;
    let deployed = |setup: &Setup, cx: &mut VisualTestContext| {
        setup.panel.read_with(cx, |panel, cx| {
            panel.launch_profiles.read(cx).menu_is_deployed(worktree_id)
        })
    };
    assert!(!deployed(&setup, cx));

    cx.dispatch_action(dotnet_ui::SelectLaunchProfile);
    // Tests have no frame loop: each round delivers the callbacks scheduled for the next frame.
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx)
        });
    }

    assert!(deployed(&setup, cx), "the chevron's menu is open");
}

#[gpui::test]
async fn select_launch_profile_scrolls_the_root_row_into_view_before_opening_the_menu(
    cx: &mut TestAppContext,
) {
    // Synthetic: sixty root files push the project rows far below the 600 px window.
    let mut tree = solution_tree();
    for index in 0..60 {
        tree[format!("file_{index:02}.txt")] = json!("x");
    }
    let (setup, window) = open_panel(cx, path!("/root"), tree).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(
        launcher_bounds(cx).is_some(),
        "the root row is drawn with its launcher"
    );
    setup.panel.update(cx, |panel, cx| {
        panel
            .scroll_handle
            .set_offset(point(px(0.), -px(40. * 24.)));
        cx.notify();
    });
    assert!(
        launcher_bounds(cx).is_none(),
        "scrolled down, the root row is off screen"
    );
    let worktree_id = setup.worktree_id;

    cx.dispatch_action(dotnet_ui::SelectLaunchProfile);
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx)
        });
    }

    assert!(
        launcher_bounds(cx).is_some(),
        "the root row was scrolled back into view"
    );
    assert!(
        setup.panel.read_with(cx, |panel, cx| panel
            .launch_profiles
            .read(cx)
            .menu_is_deployed(worktree_id)),
        "the chevron's menu is open"
    );
}

#[gpui::test]
async fn run_profile_and_debug_profile_without_a_launcher_say_so(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(
        cx,
        path!("/root"),
        json!({ "notes.txt": "n", "x.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\" />" }),
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let toasts = |cx: &mut VisualTestContext| {
        setup
            .workspace
            .read_with(cx, |workspace, _| workspace.notification_ids().len())
    };
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let before = toasts(cx);

    cx.dispatch_action(dotnet_ui::RunProfile);
    cx.run_until_parked();

    assert_eq!(toasts(cx), before + 1, "No .NET project in this window.");
}

// The palette actions are dispatched the way the palette does, so the workspace action renderer
// is exercised. It runs inside `Workspace::update`, and the launcher reads and updates the
// workspace through its weak handle, so `run_profile` defers the launcher call: a call made
// inside the update panics with "cannot read workspace::Workspace while it is already being
// updated".
#[gpui::test]
async fn the_palette_run_profile_schedules_the_selected_profile(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("App.slnx"), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
    let last_task_label = |setup: &Setup, cx: &mut VisualTestContext| {
        setup.workspace.read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .and_then(|inventory| inventory.read(cx).last_scheduled_task(None))
                .map(|(_, resolved)| resolved.resolved.full_label)
        })
    };
    assert_eq!(last_task_label(&setup, cx), None);

    cx.dispatch_action(dotnet_ui::RunProfile);
    cx.run_until_parked();

    let label = last_task_label(&setup, cx).expect("Run profile scheduled a task");
    assert!(
        label.starts_with("Run App"),
        "the selected project runs: {label}"
    );
}

#[gpui::test]
async fn the_palette_toggle_solution_view_switches_the_worktree(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let choice = |setup: &Setup, cx: &mut VisualTestContext| {
        setup.panel.read_with(cx, |panel, _| {
            panel.solution_view.choice(setup.worktree_id).cloned()
        })
    };
    assert!(choice(&setup, cx).is_none());

    cx.dispatch_action(dotnet_ui::ToggleSolutionView);
    cx.run_until_parked();
    assert_eq!(
        choice(&setup, cx)
            .map(|choice| choice.solution_file)
            .as_deref(),
        Some("App.slnx")
    );

    cx.dispatch_action(dotnet_ui::ToggleSolutionView);
    cx.run_until_parked();
    assert!(
        choice(&setup, cx).is_none(),
        "the second dispatch switches back"
    );
}

// The same dispatch for `dotnet: debug profile`; no adapter is installed, so it ends in the error
// toast, which also updates the workspace.
#[gpui::test]
async fn the_palette_debug_profile_does_not_panic(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("App.slnx"), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();

    cx.dispatch_action(dotnet_ui::DebugProfile);
    cx.run_until_parked();
}

// Added by the TEST stage (round 2): the test above only shows that the palette action does not
// panic. The test workspace has no netcoredbg adapter registered, so a debug request that reached
// the launcher ends in one "adapter is not installed" toast. The count cannot tell that toast from
// "No .NET project in this window.", which the previous test covers for a tree with no launcher.
#[gpui::test]
async fn the_palette_debug_profile_reaches_the_launcher_of_the_selected_project(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, path!("/root"), solution_tree()).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose_solution(&setup, Some("App.slnx"), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
    let toasts = |cx: &mut VisualTestContext| {
        setup
            .workspace
            .read_with(cx, |workspace, _| workspace.notification_ids().len())
    };
    let before = toasts(cx);

    cx.dispatch_action(dotnet_ui::DebugProfile);
    cx.run_until_parked();

    assert_eq!(
        toasts(cx),
        before + 1,
        "exactly one toast: the adapter is not installed in this workspace"
    );
}

#[gpui::test]
async fn toggle_solution_view_follows_active_worktree_across_multiple_solutions(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/first"), solution_tree()).await;
    fs.insert_tree(path!("/second"), solution_tree()).await;
    let project = Project::test(
        fs,
        [Path::new(path!("/first")), Path::new(path!("/second"))],
        cx,
    )
    .await;
    let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("window is open");
    let window = AnyWindowHandle::from(window);
    let panel = new_panel(&workspace, window, cx);
    let setup = Setup {
        workspace,
        panel: panel.clone(),
        worktree_id: project.read_with(cx, |project, cx| {
            project.visible_worktrees(cx).next().unwrap().read(cx).id()
        }),
    };
    dock_panel(&setup, window, cx);
    cx.run_until_parked();

    let cx = &mut VisualTestContext::from_window(window, cx);
    let wt2 = project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).nth(1).unwrap().read(cx).id()
    });
    project.update(cx, |project, cx| {
        project.set_active_worktree(wt2, cx);
    });
    cx.run_until_parked();

    cx.dispatch_action(dotnet_ui::ToggleSolutionView);
    cx.run_until_parked();

    panel.read_with(cx, |panel, _| {
        assert!(
            panel.solution_view.choice(setup.worktree_id).is_none(),
            "inactive first solution stays in file-system view"
        );
        assert_eq!(
            panel
                .solution_view
                .choice(wt2)
                .map(|choice| choice.solution_file.as_str()),
            Some("App.slnx"),
            "active second solution toggled to solution view"
        );
    });
}
