// Panel behaviour of the solution view on the production wiring: the real `ProjectPanel`, the
// real `SolutionView`, a `FakeFs` worktree. Every fixture in this file is synthetic.
use super::*;
use dotnet_ui::{DependencyRow, ProjectFilesMode};
use file_icons::FileIcons;
use gpui::{AnyWindowHandle, Modifiers, TestAppContext, VisualTestContext};
use language::{
    Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSourceKind, LanguageServerId,
    PointUtf16, Unclipped,
};
use pretty_assertions::assert_eq;
use project::FakeFs;
use serde_json::json;
use settings::{FolderIndicator, SettingsStore, SplicingVec};
use util::{path, rel_path::rel_path};
use workspace::{AppState, MultiWorkspace};

const SLN: &str = r#"<Solution>
  <Folder Name="/Apps/">
    <Project Path="src/App/App.csproj" />
  </Folder>
  <Folder Name="/Solution Items/">
    <File Path="README.md" />
  </Folder>
  <Project Path="src/Lib/Lib.csproj" />
  <Project Path="src/Gone/Gone.csproj" />
</Solution>"#;
const APP_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#;
const LIB_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><Compile Remove="Hidden.cs" /></ItemGroup>
</Project>"#;

fn solution_tree() -> serde_json::Value {
    json!({
        "Sln.slnx": SLN,
        "README.md": "readme",
        "docs": { "notes.txt": "notes" },
        "src": {
            "App": {
                "App.csproj": APP_CSPROJ,
                "Program.cs": "class Program {}",
                "Core": { "A.cs": "class A {}" },
            },
            "Lib": {
                "Lib.csproj": LIB_CSPROJ,
                "B.cs": "class B {}",
                "Hidden.cs": "class Hidden {}",
            },
        },
    })
}

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let app_state = AppState::test(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
        workspace::init(app_state, cx);
        // The stored choices live in the key-value store; a database per test keeps tests apart.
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
    fs: Arc<FakeFs>,
    workspace: Entity<Workspace>,
    panel: Entity<ProjectPanel>,
    worktree_id: WorktreeId,
}

async fn open_panel(
    cx: &mut TestAppContext,
    roots: &[(&str, serde_json::Value)],
) -> (Setup, AnyWindowHandle) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    for (root, tree) in roots {
        fs.insert_tree(root, tree.clone()).await;
    }
    let paths: Vec<&Path> = roots.iter().map(|(root, _)| Path::new(root)).collect();
    let project = Project::test(fs.clone(), paths, cx).await;
    let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("the window is open");
    let window = AnyWindowHandle::from(window);
    let panel = cx
        .update_window(window, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let panel = ProjectPanel::new(workspace, window, cx);
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
                panel
            })
        })
        .expect("the window is open");
    cx.run_until_parked();
    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("the project has a worktree")
            .read(cx)
            .id()
    });
    (
        Setup {
            fs,
            workspace,
            panel,
            worktree_id,
        },
        window,
    )
}

fn choose(setup: &Setup, choice: Option<SolutionChoice>, cx: &mut VisualTestContext) {
    let worktree_id = setup.worktree_id;
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.set_solution_choice(worktree_id, choice, window, cx)
    });
    cx.run_until_parked();
}

fn choice(file: &str, files_mode: ProjectFilesMode) -> Option<SolutionChoice> {
    Some(SolutionChoice {
        solution_file: file.to_string(),
        files_mode,
    })
}

fn project_files(file: &str) -> Option<SolutionChoice> {
    choice(file, ProjectFilesMode::ProjectFiles)
}

fn all_files(file: &str) -> Option<SolutionChoice> {
    choice(file, ProjectFilesMode::AllFiles)
}

fn all_details(
    panel: &Entity<ProjectPanel>,
    cx: &mut VisualTestContext,
) -> Vec<(ProjectEntryId, EntryDetails)> {
    let mut result = Vec::new();
    panel.update_in(cx, |panel, window, cx| {
        panel.for_each_visible_entry(0..1000, window, cx, &mut |id, details, _, _| {
            result.push((id, details));
        });
    });
    result
}

/// One line per row: indentation by depth, the arrow, the label and markers.
fn rows(panel: &Entity<ProjectPanel>, cx: &mut VisualTestContext) -> Vec<String> {
    let mut unique = HashSet::new();
    all_details(panel, cx)
        .into_iter()
        .map(|(id, details)| {
            if !details.is_editing {
                assert!(unique.insert(id), "duplicate project entry {id:?}");
            }
            let name = match details.solution.as_ref().map(|row| &row.role) {
                Some(RowRole::Root {
                    solution_name,
                    folder_name,
                }) => format!("{solution_name}  {folder_name}"),
                _ if details.is_editing => "[EDITOR]".to_string(),
                _ => details.filename.clone(),
            };
            let arrow = if details.kind.is_dir() {
                if details.is_expanded { "v " } else { "> " }
            } else {
                "  "
            };
            let state = match details.solution.as_ref().map(|row| row.state) {
                Some(RowState::Muted) => " (muted)",
                Some(RowState::Missing) => " (missing)",
                Some(RowState::Outside) => " (outside)",
                _ => "",
            };
            let selected = if details.is_selected {
                " <== selected"
            } else {
                ""
            };
            format!(
                "{}{arrow}{name}{state}{selected}",
                "    ".repeat(details.depth)
            )
        })
        .collect()
}

fn row_id(panel: &Entity<ProjectPanel>, label: &str, cx: &mut VisualTestContext) -> ProjectEntryId {
    all_details(panel, cx)
        .into_iter()
        .find(|(_, details)| details.filename == label)
        .map(|(id, _)| id)
        .unwrap_or_else(|| panic!("no row {label}"))
}

fn entry_id(setup: &Setup, path: &str, cx: &mut VisualTestContext) -> ProjectEntryId {
    setup.panel.read_with(cx, |panel, cx| {
        panel
            .project
            .read(cx)
            .worktree_for_id(setup.worktree_id, cx)
            .and_then(|worktree| {
                worktree
                    .read(cx)
                    .entry_for_path(rel_path(path))
                    .map(|entry| entry.id)
            })
            .unwrap_or_else(|| panic!("no entry for {path}"))
    })
}

fn is_expanded(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) -> bool {
    setup.panel.read_with(cx, |panel, _| {
        panel
            .state
            .expanded_dir_ids
            .get(&setup.worktree_id)
            .is_some_and(|ids| ids.binary_search(&id).is_ok())
    })
}

fn toggle(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) {
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.toggle_expanded(id, window, cx)
    });
    cx.run_until_parked();
}

const SOLUTION_ROWS: [&str; 7] = [
    "v Sln  root",
    "    v Apps",
    "        > App",
    "    v Solution Items",
    "          README.md",
    "    > Gone (missing)",
    "    > Lib",
];

fn default_solution_rows() -> Vec<&'static str> {
    SOLUTION_ROWS.to_vec()
}

const STOCK_ROWS: [&str; 5] = [
    "v root",
    "    > docs",
    "    > src",
    "      README.md",
    "      Sln.slnx",
];

#[gpui::test]
async fn solution_mode_shows_virtual_folders_projects_and_items(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    choose(&setup, project_files("Sln.slnx"), cx);

    assert_eq!(rows(&setup.panel, cx), default_solution_rows());
    let details = all_details(&setup.panel, cx);
    let (_, root) = &details[0];
    assert_eq!(
        root.solution.as_ref().map(|row| row.role.clone()),
        Some(RowRole::Root {
            solution_name: "Sln".into(),
            folder_name: "root".into()
        })
    );
    let expected_icon = cx.update(|_, cx| FileIcons::get_icon(Path::new("Sln.slnx"), cx));
    assert!(expected_icon.is_some());
    assert_eq!(root.icon, expected_icon);
    let gone = details
        .iter()
        .find(|(_, details)| details.filename == "Gone")
        .map(|(_, details)| details)
        .expect("Gone is a row");
    assert_eq!(gone.filename_text_color, Color::Disabled);
    assert_eq!(gone.chevron, None);
    assert_eq!(
        gone.icon.as_deref(),
        Some(IconName::Warning.path().as_ref())
    );
    assert!(
        details
            .iter()
            .all(|(_, details)| details.filename != "docs")
    );
    assert_eq!(
        setup
            .panel
            .read_with(cx, |panel, _| panel
                .state
                .solution
                .root_toggle(setup.worktree_id))
            .and_then(|toggle| toggle.choice),
        project_files("Sln.slnx")
    );
}

#[gpui::test]
async fn toggling_back_restores_the_stock_rows_exactly(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    assert_eq!(rows(&setup.panel, cx), STOCK_ROWS);

    choose(&setup, project_files("Sln.slnx"), cx);
    let apps = row_id(&setup.panel, "Apps", cx);
    let app_directory = entry_id(&setup, "src/App", cx);
    toggle(&setup, app_directory, cx);
    toggle(&setup, apps, cx);
    assert_eq!(
        rows(&setup.panel, cx),
        [
            "v Sln  root",
            "    > Apps <== selected",
            "    v Solution Items",
            "          README.md",
            "    > Gone (missing)",
            "    > Lib",
        ]
    );
    choose(&setup, None, cx);

    assert_eq!(rows(&setup.panel, cx), STOCK_ROWS);
    let src = entry_id(&setup, "src", cx);
    toggle(&setup, src, cx);
    assert_eq!(
        rows(&setup.panel, cx),
        [
            "v root",
            "    > docs",
            "    v src <== selected",
            "        v App",
            "            > Core",
            "              App.csproj",
            "              Program.cs",
            "        > Lib",
            "      README.md",
            "      Sln.slnx",
        ],
        "the project directory stays expanded across the switch"
    );
    toggle(&setup, src, cx);

    choose(&setup, project_files("Sln.slnx"), cx);

    assert_eq!(
        rows(&setup.panel, cx)[..3],
        ["v Sln  root", "    > Apps", "    v Solution Items",],
        "a solution folder the user collapsed stays collapsed"
    );
}

#[gpui::test]
async fn root_without_a_solution_is_stock(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(
        cx,
        &[(
            path!("/root"),
            json!({ "docs": { "notes.txt": "" }, "src": { "Program.cs": "" }, "README.md": "" }),
        )],
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(
        rows(&setup.panel, cx),
        ["v root", "    > docs", "    > src", "      README.md"]
    );
    assert_eq!(
        setup.panel.read_with(cx, |panel, _| panel
            .state
            .solution
            .root_toggle(setup.worktree_id)),
        None
    );
    assert!(
        all_details(&setup.panel, cx)
            .iter()
            .all(|(_, details)| details.solution.is_none())
    );
    setup.panel.read_with(cx, |panel, _| {
        assert!(!panel.state.solution.any_active());
    });
}

#[gpui::test]
async fn files_mode_switch(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let lib = entry_id(&setup, "src/Lib", cx);
    toggle(&setup, lib, cx);
    let hidden = |rows: &[String]| rows.iter().any(|row| row.contains("Hidden.cs"));

    let project_rows = rows(&setup.panel, cx);
    choose(&setup, all_files("Sln.slnx"), cx);
    let all_rows = rows(&setup.panel, cx);

    assert!(!hidden(&project_rows), "{project_rows:#?}");
    assert!(
        all_rows.contains(&"          Hidden.cs (muted)".to_string()),
        "{all_rows:#?}"
    );
    assert!(
        all_rows.contains(&"          Lib.csproj (muted)".to_string()),
        "{all_rows:#?}"
    );
    // the write is a background task: a new view restores what it wrote
    cx.run_until_parked();
    let mut restored = SolutionView::new();
    cx.update(|_, cx| restored.restore(setup.worktree_id, Path::new(path!("/root")), cx));
    assert_eq!(
        restored.choice(setup.worktree_id),
        all_files("Sln.slnx").as_ref()
    );
}

const CLASSIC_SLN: &str = "Microsoft Visual Studio Solution File, Format Version 12.00\n\
Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"src\\App\\App.csproj\", \"{EE24DF81-F69B-4624-B704-A2DF77A3DBF4}\"\n\
EndProject\n";

fn dropdown_tree() -> serde_json::Value {
    json!({
        "A.sln": CLASSIC_SLN,
        "B.slnx": SLN,
        "src": { "App": { "App.csproj": APP_CSPROJ, "Program.cs": "" } },
        "README.md": "",
    })
}

fn root_toggle(setup: &Setup, cx: &mut VisualTestContext) -> dotnet_ui::RootToggle {
    setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("the root has solution files")
}

fn toggle_position(setup: &Setup, cx: &mut VisualTestContext) -> Point<Pixels> {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let (bounds, row_height) = setup.panel.read_with(cx, |panel, _| {
        let scroll = panel.scroll_handle.0.borrow();
        let item_count = panel
            .state
            .visible_entries
            .iter()
            .map(|worktree| worktree.entries.len())
            .sum::<usize>();
        (
            scroll.base_handle.bounds(),
            scroll
                .last_item_size
                .expect("the rows are laid out")
                .contents
                .height
                / item_count as f32,
        )
    });
    cx.simulate_mouse_move(
        point(
            bounds.origin.x + px(60.),
            bounds.origin.y + row_height * 0.5,
        ),
        None,
        Modifiers::none(),
    );
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.debug_bounds("solution-toggle")
        .expect("the toggle is drawn on the root row")
        .center()
}

#[gpui::test]
async fn dropdown_opens_from_the_toggle_and_the_solutions_switch(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/two"), dropdown_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let toggle = root_toggle(&setup, cx);
    assert_eq!(toggle.solution_files, ["A.sln", "B.slnx"]);
    assert_eq!(toggle.choice, None);

    let position = toggle_position(&setup, cx);
    cx.simulate_click(position, Modifiers::none());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let panel_keeps_focus = cx.update(|window, cx| {
        setup
            .panel
            .read(cx)
            .focus_handle
            .contains_focused(window, cx)
    });
    assert!(
        !panel_keeps_focus,
        "the click opens the menu, which takes focus"
    );
    assert_eq!(
        rows(&setup.panel, cx),
        [
            "v two",
            "    > src",
            "      A.sln",
            "      B.slnx",
            "      README.md"
        ]
    );

    choose(&setup, project_files("B.slnx"), cx);
    assert_eq!(root_toggle(&setup, cx).choice, project_files("B.slnx"));
    assert_eq!(rows(&setup.panel, cx)[0], "v B  two");

    choose(&setup, project_files("A.sln"), cx);
    assert_eq!(rows(&setup.panel, cx)[..2], ["v A  two", "    > App"]);
    assert_eq!(root_toggle(&setup, cx).error, None);

    choose(&setup, None, cx);
    assert_eq!(rows(&setup.panel, cx)[0], "v two");
}

#[gpui::test]
async fn toggle_exists_in_file_system_mode_and_switches_to_solution_mode(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    let toggle = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("a root with a solution file has a toggle");
    assert_eq!(toggle.solution_files, ["Sln.slnx"]);
    assert_eq!(toggle.choice, None);
    assert_eq!(rows(&setup.panel, cx), STOCK_ROWS);

    let position = toggle_position(&setup, cx);
    cx.simulate_click(position, Modifiers::none());
    cx.run_until_parked();

    assert_eq!(rows(&setup.panel, cx), default_solution_rows());
    let toggle = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("the toggle stays");
    assert_eq!(toggle.choice, project_files("Sln.slnx"));
}

fn set_setting(
    cx: &mut VisualTestContext,
    update: impl FnOnce(&mut settings::ProjectPanelSettingsContent),
) {
    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                update(settings.project_panel.get_or_insert_default())
            });
        });
    });
    cx.run_until_parked();
}

fn row_geometry(
    setup: &Setup,
    id: ProjectEntryId,
    cx: &mut VisualTestContext,
) -> (Bounds<Pixels>, Pixels) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    setup.panel.read_with(cx, |panel, _| {
        let index = panel
            .state
            .visible_entries
            .iter()
            .flat_map(|worktree| &worktree.entries)
            .position(|entry| entry.id == id)
            .expect("the row is visible");
        let scroll = panel.scroll_handle.0.borrow();
        let item_count = panel
            .state
            .visible_entries
            .iter()
            .map(|worktree| worktree.entries.len())
            .sum::<usize>();
        let height = scroll
            .last_item_size
            .expect("the rows are laid out")
            .contents
            .height
            / item_count as f32;
        let bounds = scroll.base_handle.bounds();
        (
            Bounds::new(
                bounds.origin + scroll.base_handle.offset() + point(px(0.), height * index as f32),
                size(bounds.size.width, height),
            ),
            height,
        )
    })
}

fn click_label(setup: &Setup, id: ProjectEntryId, click_count: usize, cx: &mut VisualTestContext) {
    let (row, _) = row_geometry(setup, id, cx);
    let position = point(row.origin.x + row.size.width * 0.6, row.center().y);
    for _ in 0..click_count {
        cx.simulate_click(position, Modifiers::none());
    }
    cx.run_until_parked();
}

fn double_click_label(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) {
    let (row, _) = row_geometry(setup, id, cx);
    let position = point(row.origin.x + row.size.width * 0.6, row.center().y);
    cx.simulate_click(position, Modifiers::none());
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
}

fn click_arrow(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) {
    row_geometry(setup, id, cx);
    let selector: &'static str =
        Box::leak(format!("project_panel_project_chevron_{}", id.to_usize()).into_boxed_str());
    let position = cx
        .debug_bounds(selector)
        .expect("the project row draws its own chevron")
        .center();
    cx.simulate_click(position, Modifiers::none());
    cx.run_until_parked();
}

fn active_path(setup: &Setup, cx: &mut VisualTestContext) -> Option<String> {
    setup.workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx))
            .map(|path| path.path.as_unix_str().to_string())
    })
}

fn active_tab_is_preview(setup: &Setup, cx: &mut VisualTestContext) -> bool {
    setup.workspace.read_with(cx, |workspace, cx| {
        let pane = workspace.active_pane().read(cx);
        pane.active_item()
            .is_some_and(|item| pane.preview_item_id() == Some(item.item_id()))
    })
}

fn selection(setup: &Setup, cx: &mut VisualTestContext) -> Option<ProjectEntryId> {
    setup.panel.read_with(cx, |panel, _| {
        panel.selection.map(|selection| selection.entry_id)
    })
}

fn marked(setup: &Setup, cx: &mut VisualTestContext) -> Vec<ProjectEntryId> {
    setup.panel.read_with(cx, |panel, _| {
        panel
            .marked_entries
            .iter()
            .map(|selection| selection.entry_id)
            .collect()
    })
}

#[gpui::test]
async fn arrow_and_single_click_fold_the_project_and_double_click_opens_its_file_keeping_the_fold(
    cx: &mut TestAppContext,
) {
    for auto_reveal in [true, false] {
        let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
        let cx = &mut VisualTestContext::from_window(window, cx);
        set_setting(cx, |panel| panel.auto_reveal_entries = Some(auto_reveal));
        choose(&setup, project_files("Sln.slnx"), cx);
        let app = row_id(&setup.panel, "App", cx);
        let app_directory = entry_id(&setup, "src/App", cx);
        assert_eq!(app, app_directory);

        click_arrow(&setup, app, cx);

        assert!(
            is_expanded(&setup, app_directory, cx),
            "auto_reveal {auto_reveal}"
        );
        assert_eq!(active_path(&setup, cx), None, "the arrow opens nothing");
        click_arrow(&setup, app, cx);
        assert!(!is_expanded(&setup, app_directory, cx));

        click_label(&setup, app, 1, cx);

        assert!(
            is_expanded(&setup, app_directory, cx),
            "a single click unfolds the project (auto_reveal {auto_reveal})"
        );
        assert_eq!(
            active_path(&setup, cx),
            None,
            "a single click opens nothing (auto_reveal {auto_reveal})"
        );
        assert_eq!(selection(&setup, cx), Some(app));
        click_label(&setup, app, 1, cx);
        assert!(
            !is_expanded(&setup, app_directory, cx),
            "a second single click folds it again (auto_reveal {auto_reveal})"
        );
        assert_eq!(active_path(&setup, cx), None);

        double_click_label(&setup, app, cx);

        assert_eq!(
            active_path(&setup, cx).as_deref(),
            Some("src/App/App.csproj"),
            "auto_reveal {auto_reveal}"
        );
        assert!(
            !active_tab_is_preview(&setup, cx),
            "the double click opens a permanent tab (auto_reveal {auto_reveal})"
        );
        assert!(
            !is_expanded(&setup, app_directory, cx),
            "the double click leaves a folded project folded (auto_reveal {auto_reveal})"
        );
        assert_eq!(selection(&setup, cx), Some(app));
        assert_eq!(marked(&setup, cx), [app]);
        assert_eq!(
            rows(&setup.panel, cx)[..3],
            ["v Sln  root", "    v Apps", "        > App <== selected",]
        );

        // Already expanded: the double click keeps it expanded.
        click_arrow(&setup, app, cx);
        double_click_label(&setup, app, cx);
        assert!(is_expanded(&setup, app_directory, cx));

        // Show All Files lists the csproj, so a click on that row selects the csproj itself.
        choose(&setup, all_files("Sln.slnx"), cx);
        let csproj = entry_id(&setup, "src/App/App.csproj", cx);
        click_label(&setup, csproj, 1, cx);
        assert_eq!(
            selection(&setup, cx),
            Some(csproj),
            "auto_reveal {auto_reveal}"
        );
    }
}

fn work_tree_snapshot(
    setup: &Setup,
    _cx: &mut VisualTestContext,
) -> (Vec<std::path::PathBuf>, Vec<(std::path::PathBuf, Vec<u8>)>) {
    (
        setup.fs.paths(false),
        setup.fs.files_with_contents(Path::new(path!("/root"))),
    )
}

#[gpui::test]
async fn virtual_rows_survive_every_action(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let apps = row_id(&setup.panel, "Apps", cx);
    let gone = row_id(&setup.panel, "Gone", cx);
    let lib_directory = entry_id(&setup, "src/Lib", cx);
    let worktree_id = setup.worktree_id;
    let files_before = work_tree_snapshot(&setup, cx);
    let rows_before = rows(&setup.panel, cx);
    let expanded_before = setup
        .panel
        .read_with(cx, |panel, _| panel.state.expanded_dir_ids.clone());
    cx.update(|window, cx| window.draw(cx).clear(cx));

    for virtual_id in [apps, gone] {
        let selection = SelectedEntry {
            worktree_id,
            entry_id: virtual_id,
        };
        macro_rules! act {
            (|$panel:ident, $window:ident, $cx:ident| $body:expr) => {{
                setup.panel.update_in(cx, |$panel, $window, $cx| {
                    $panel.selection = Some(selection);
                    $panel.marked_entries = vec![selection];
                    $body;
                });
                cx.run_until_parked();
            }};
        }
        act!(|p, w, c| p.select_next(&SelectNext, w, c));
        act!(|p, w, c| p.select_previous(&SelectPrevious, w, c));
        act!(|p, w, c| p.select_first(&SelectFirst {}, w, c));
        act!(|p, w, c| p.select_last(&SelectLast {}, w, c));
        act!(|p, w, c| p.select_parent(&SelectParent, w, c));
        act!(|p, w, c| p.select_next_git_entry(&SelectNextGitEntry, w, c));
        act!(|p, w, c| p.select_prev_git_entry(&SelectPrevGitEntry, w, c));
        act!(|p, w, c| p.select_next_directory(&SelectNextDirectory, w, c));
        act!(|p, w, c| p.select_prev_directory(&SelectPrevDirectory, w, c));
        act!(|p, w, c| p.expand_selected_entry(&ExpandSelectedEntry, w, c));
        act!(|p, w, c| p.collapse_selected_entry(&CollapseSelectedEntry, w, c));
        act!(|p, w, c| p.collapse_selected_entry_and_children(
            &CollapseSelectedEntryAndChildren,
            w,
            c
        ));
        act!(|p, w, c| p.expand_selected_entry_and_children(&ExpandSelectedEntryAndChildren, w, c));
        act!(|p, w, c| p.toggle_expanded(virtual_id, w, c));
        act!(|p, w, c| p.toggle_expand_all(virtual_id, w, c));
        act!(|p, w, c| p.open(&Open, w, c));
        act!(|p, w, c| p.open_permanent(&OpenPermanent, w, c));
        act!(|p, w, c| p.confirm(&Confirm, w, c));
        act!(|p, w, c| p.cancel(&menu::Cancel, w, c));
        act!(|p, w, c| p.new_file(&NewFile, w, c));
        act!(|p, w, c| p.discard_edit_state(w, c));
        act!(|p, w, c| p.new_directory(&NewDirectory, w, c));
        act!(|p, w, c| p.discard_edit_state(w, c));
        act!(|p, w, c| p.rename(&Rename, w, c));
        act!(|p, w, c| p.discard_edit_state(w, c));
        act!(|p, w, c| p.delete(&Delete { skip_prompt: true }, w, c));
        act!(|p, w, c| p.trash(&Trash { skip_prompt: true }, w, c));
        act!(|p, w, c| p.cut(&Cut, w, c));
        act!(|p, w, c| p.copy(&Copy, w, c));
        act!(|p, w, c| p.paste(&Paste, w, c));
        act!(|p, w, c| p.duplicate(&Duplicate, w, c));
        act!(|p, w, c| p.copy_path(&zed_actions::workspace::CopyPath, w, c));
        act!(|p, w, c| p.copy_relative_path(&zed_actions::workspace::CopyRelativePath, w, c));
        act!(|p, w, c| p.open_in_terminal(&OpenInTerminal, w, c));
        act!(|p, w, c| p.new_search_in_directory(&NewSearchInDirectory, w, c));
        act!(|p, w, c| p.fold_directory(&FoldDirectory, w, c));
        act!(|p, w, c| p.unfold_directory(&UnfoldDirectory, w, c));
        act!(|p, w, c| p.compare_marked_files(&CompareMarkedFiles, w, c));
        act!(|p, w, c| p.open_context_menu(&OpenContextMenu, w, c));
        // The earlier actions of this loop may have collapsed the root, which leaves no row to
        // right-click.
        let has_row = setup.panel.read_with(cx, |panel, _| {
            panel.state.solution.row(virtual_id).is_some()
        });
        act!(|p, w, c| p.deploy_context_menu(
            ContextMenuPlacement::AtMouse(point(px(10.), px(10.))),
            virtual_id,
            w,
            c
        ));
        setup.panel.update(cx, |panel, _| {
            assert_eq!(
                panel.context_menu.is_some(),
                has_row,
                "a virtual row on screen has a menu"
            );
            panel.context_menu.take();
        });
        act!(|p, w, c| {
            let dragged = DraggedSelection {
                active_selection: SelectedEntry {
                    worktree_id,
                    entry_id: lib_directory,
                },
                marked_selections: Arc::from(vec![SelectedEntry {
                    worktree_id,
                    entry_id: lib_directory,
                }]),
            };
            p.drag_onto(&dragged, virtual_id, false, w, c);
        });
        act!(|p, w, c| {
            let dragged = DraggedSelection {
                active_selection: selection,
                marked_selections: Arc::from(vec![selection]),
            };
            p.drag_onto(&dragged, lib_directory, false, w, c);
        });
        act!(|p, w, c| {
            let project = p.project.clone();
            p.reveal_entry(project, virtual_id, false, w, c).ok();
        });
        act!(|p, w, c| {
            p.scroll_cursor_center(&ScrollCursorCenter, w, c);
            p.autoscroll(c);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    setup.panel.read_with(cx, |panel, _| {
        assert!(panel.state.edit_state.is_none());
        assert!(panel.clipboard.is_none());
    });
    assert_eq!(
        work_tree_snapshot(&setup, cx),
        files_before,
        "the file system is untouched"
    );
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.state.expanded_dir_ids = expanded_before;
        panel.selection = None;
        panel.marked_entries.clear();
        panel.update_visible_entries(None, false, false, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(&setup.panel, cx), rows_before);
    toggle_expand_dir_by_id(&setup, lib_directory, cx);
}

fn toggle_expand_dir_by_id(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) {
    toggle(setup, id, cx);
    assert!(is_expanded(setup, id, cx));
}

#[gpui::test]
async fn project_rows_refuse_rename_delete_cut_duplicate_but_files_do_not(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let app = row_id(&setup.panel, "App", cx);
    let worktree_id = setup.worktree_id;
    let files_before = work_tree_snapshot(&setup, cx);
    let select = |id: ProjectEntryId, cx: &mut VisualTestContext| {
        let selection = SelectedEntry {
            worktree_id,
            entry_id: id,
        };
        setup.panel.update(cx, |panel, _| {
            panel.selection = Some(selection);
            panel.marked_entries = vec![selection];
        });
    };

    select(app, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.rename(&Rename, window, cx);
    });
    setup
        .panel
        .read_with(cx, |panel, _| assert!(panel.state.edit_state.is_none()));
    for step in 0..5 {
        setup.panel.update_in(cx, |panel, window, cx| match step {
            0 => panel.delete(&Delete { skip_prompt: true }, window, cx),
            1 => panel.trash(&Trash { skip_prompt: true }, window, cx),
            2 => panel.cut(&Cut, window, cx),
            3 => panel.copy(&Copy, window, cx),
            _ => panel.duplicate(&Duplicate, window, cx),
        });
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
    }
    setup
        .panel
        .read_with(cx, |panel, _| assert!(panel.clipboard.is_none()));
    assert_eq!(work_tree_snapshot(&setup, cx), files_before);

    toggle(&setup, app, cx);
    let program = entry_id(&setup, "src/App/Program.cs", cx);
    select(program, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.rename(&Rename, window, cx);
    });
    setup.panel.read_with(cx, |panel, _| {
        assert!(panel.state.edit_state.is_some(), "a file renames")
    });
    setup
        .panel
        .update_in(cx, |panel, window, cx| panel.discard_edit_state(window, cx));
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.delete(&Delete { skip_prompt: true }, window, cx)
    });
    cx.run_until_parked();
    assert!(
        !setup
            .fs
            .files()
            .contains(&std::path::PathBuf::from(path!("/root/src/App/Program.cs")))
    );
}

#[gpui::test]
async fn new_file_and_new_folder_in_a_project_directory_show_the_editor_row_and_the_result(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let app = row_id(&setup.panel, "App", cx);
    toggle(&setup, app, cx);
    let core = entry_id(&setup, "src/App/Core", cx);
    toggle(&setup, core, cx);
    let select = |id: ProjectEntryId, cx: &mut VisualTestContext| {
        let selection = SelectedEntry {
            worktree_id: setup.worktree_id,
            entry_id: id,
        };
        setup.panel.update(cx, |panel, _| {
            panel.selection = Some(selection);
            panel.marked_entries = vec![selection];
        });
    };
    let confirm = |name: &str, cx: &mut VisualTestContext| {
        let task = setup.panel.update_in(cx, |panel, window, cx| {
            panel
                .filename_editor
                .update(cx, |editor, cx| editor.set_text(name, window, cx));
            panel
                .confirm_edit(true, window, cx)
                .expect("an edit is in progress")
        });
        cx.run_until_parked();
        task
    };

    select(core, cx);
    setup
        .panel
        .update_in(cx, |panel, window, cx| panel.new_file(&NewFile, window, cx));
    cx.run_until_parked();
    let editing: Vec<(usize, String)> = rows(&setup.panel, cx)[3..6]
        .iter()
        .map(|row| {
            (
                row.len() - row.trim_start().len(),
                row.trim_start().to_string(),
            )
        })
        .collect();
    assert_eq!(
        editing,
        [
            (12, "v Core".to_string()),
            (18, "[EDITOR] <== selected".to_string()),
            (18, "A.cs".to_string()),
        ],
        "the editor row is the first child of Core, one level deeper"
    );
    let task = confirm("x.cs", cx);
    task.await.expect("the file is created");
    cx.run_until_parked();
    assert!(
        setup
            .fs
            .files()
            .contains(&std::path::PathBuf::from(path!("/root/src/App/Core/x.cs")))
    );
    assert!(
        rows(&setup.panel, cx)
            .iter()
            .any(|row| row.trim() == "x.cs" || row.trim().starts_with("x.cs "))
    );

    select(app, cx);
    setup
        .panel
        .update_in(cx, |panel, window, cx| panel.new_file(&NewFile, window, cx));
    cx.run_until_parked();
    let editor_depth = rows(&setup.panel, cx)
        .iter()
        .find(|row| row.contains("[EDITOR]"))
        .map(|row| row.len() - row.trim_start().len());
    assert_eq!(
        editor_depth,
        Some(14),
        "a new file in a project is at project depth + 1"
    );
    confirm("Top.cs", cx).await.expect("the file is created");
    cx.run_until_parked();
    assert!(
        setup
            .fs
            .files()
            .contains(&std::path::PathBuf::from(path!("/root/src/App/Top.cs")))
    );

    for parent in [core, app] {
        select(parent, cx);
        setup.panel.update_in(cx, |panel, window, cx| {
            panel.new_directory(&NewDirectory, window, cx)
        });
        cx.run_until_parked();
        assert!(
            rows(&setup.panel, cx)
                .iter()
                .any(|row| row.contains("[EDITOR]"))
        );
        confirm("Sub", cx).await.expect("the folder is created");
        cx.run_until_parked();
    }
    let rows_now = rows(&setup.panel, cx);
    let sub_rows = |rows: &[String]| {
        rows.iter()
            .filter(|row| matches!(row.trim_start(), "v Sub" | "> Sub" | "v Sub <== selected"))
            .count()
    };
    assert_eq!(sub_rows(&rows_now), 2, "{rows_now:#?}");
    choose(&setup, all_files("Sln.slnx"), cx);
    let all_rows = rows(&setup.panel, cx);
    assert_eq!(sub_rows(&all_rows), 2, "{all_rows:#?}");
}

#[gpui::test]
async fn reveal_expands_solution_folders_and_the_project(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let apps = row_id(&setup.panel, "Apps", cx);
    toggle(&setup, apps, cx);
    assert_eq!(rows(&setup.panel, cx)[1], "    > Apps <== selected");

    let worktree_id = setup.worktree_id;
    setup
        .workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                ProjectPath {
                    worktree_id,
                    path: rel_path("src/App/Core/A.cs").into(),
                },
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .expect("the file opens");
    cx.run_until_parked();

    let a_cs = entry_id(&setup, "src/App/Core/A.cs", cx);
    assert_eq!(selection(&setup, cx), Some(a_cs));
    assert_eq!(
        rows(&setup.panel, cx)[..7],
        [
            "v Sln  root",
            "    v Apps",
            "        v App",
            "            v Core",
            "                  A.cs <== selected",
            "              Program.cs",
            "    v Solution Items",
        ]
    );
}

#[gpui::test]
async fn editing_slnx_or_csproj_refreshes_the_rows(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let lib = row_id(&setup.panel, "Lib", cx);
    let lib_directory = entry_id(&setup, "src/Lib", cx);
    assert_eq!(lib, lib_directory);
    toggle(&setup, lib, cx);

    setup
        .fs
        .insert_file(
            path!("/root/Sln.slnx"),
            SLN.replace(
                "<Project Path=\"src/Gone/Gone.csproj\" />",
                "<Project Path=\"src/Gone/Gone.csproj\" /><Project Path=\"src/App/App.csproj\" />",
            )
            .into_bytes(),
        )
        .await;
    cx.run_until_parked();
    let after_slnx = rows(&setup.panel, cx);
    assert_eq!(
        after_slnx,
        [
            "v Sln  root",
            "    v Apps",
            "        > App",
            "    v Solution Items",
            "          README.md",
            "    > App",
            "    > Gone (missing)",
            "    v Lib <== selected",
            "          B.cs",
        ]
    );

    setup
        .fs
        .insert_file(
            path!("/root/src/Lib/Lib.csproj"),
            APP_CSPROJ.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert!(
        rows(&setup.panel, cx).contains(&"          Hidden.cs".to_string()),
        "removing the Remove makes Hidden.cs a member"
    );

    setup
        .fs
        .remove_file(Path::new(path!("/root/Sln.slnx")), Default::default())
        .await
        .expect("the file is removed");
    cx.run_until_parked();
    let toggle_now = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("a stored choice keeps the toggle");
    assert_eq!(toggle_now.choice, project_files("Sln.slnx"));
    assert!(toggle_now.error.is_some());
    assert_eq!(rows(&setup.panel, cx)[0], "v root");

    // Clicking the toggle after a failure clears the choice.
    let select = setup.panel.update_in(cx, |panel, _, cx| {
        panel.solution_select_handler(setup.worktree_id, cx)
    });
    cx.update(|window, cx| select(None, window, cx));
    cx.run_until_parked();
    assert_eq!(
        setup.panel.read_with(cx, |panel, _| panel
            .solution_view
            .choice(setup.worktree_id)
            .cloned()),
        None
    );
    assert_eq!(
        setup.panel.read_with(cx, |panel, _| panel
            .state
            .solution
            .root_toggle(setup.worktree_id)),
        None,
        "no solution file and no choice: no toggle"
    );

    setup
        .fs
        .insert_file(path!("/root/Sln.slnx"), b"<Solution><Folder".to_vec())
        .await;
    choose(&setup, project_files("Sln.slnx"), cx);
    let toggle_now = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("a toggle exists");
    assert!(
        toggle_now
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("Sln.slnx: ")),
        "{:?}",
        toggle_now.error
    );
}

#[gpui::test]
async fn indent_guides_and_sticky_use_row_depth(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let app = row_id(&setup.panel, "App", cx);
    toggle(&setup, app, cx);

    let details_depths: Vec<usize> = all_details(&setup.panel, cx)
        .iter()
        .map(|(_, details)| details.depth)
        .collect();
    let mut visited = Vec::new();
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.iter_visible_entries(0..100, window, cx, &mut |entry, _, entries, _, _| {
            visited.push((entry.clone(), entries.clone()));
        });
    });
    let indent_depths: Vec<usize> = setup.panel.read_with(cx, |panel, _| {
        visited
            .iter()
            .map(|(entry, entries)| panel.depth_and_difference(entry, entries).0)
            .collect()
    });
    let stock_depths: Vec<usize> = visited
        .iter()
        .map(|(entry, entries)| ProjectPanel::calculate_depth_and_difference(entry, entries).0)
        .collect();

    assert_eq!(indent_depths, details_depths);
    assert_ne!(
        stock_depths, details_depths,
        "the path-based depth is wrong for these rows"
    );
    setup.panel.read_with(cx, |panel, cx| {
        assert!(panel.state.solution.any_active());
        assert_eq!(panel.find_active_indent_guide(&[], cx), None);
    });
}

#[gpui::test]
async fn two_worktrees_one_in_solution_mode(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(
        cx,
        &[
            (path!("/root"), solution_tree()),
            (
                path!("/other"),
                json!({ "a": { "b.txt": "" }, "c.txt": "" }),
            ),
        ],
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    choose(&setup, project_files("Sln.slnx"), cx);

    assert_eq!(
        rows(&setup.panel, cx),
        [
            "v Sln  root",
            "    v Apps",
            "        > App",
            "    v Solution Items",
            "          README.md",
            "    > Gone (missing)",
            "    > Lib",
            "v other",
            "    > a",
            "      c.txt",
        ]
    );
    let ids: Vec<ProjectEntryId> = all_details(&setup.panel, cx)
        .iter()
        .map(|(id, _)| *id)
        .collect();
    let unique: HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}

#[gpui::test]
async fn rapid_toggling_ends_consistent(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let expected = rows(&setup.panel, cx);
    choose(&setup, None, cx);
    let app_directory = entry_id(&setup, "src/App", cx);

    for step in 0..100 {
        let worktree_id = setup.worktree_id;
        setup.panel.update_in(cx, |panel, window, cx| {
            let next = (step % 2 == 0).then(|| SolutionChoice {
                solution_file: "Sln.slnx".into(),
                files_mode: if step % 3 == 0 {
                    ProjectFilesMode::AllFiles
                } else {
                    ProjectFilesMode::ProjectFiles
                },
            });
            panel.set_solution_choice(worktree_id, next, window, cx);
            if step % 5 == 0 {
                panel.toggle_expanded(app_directory, window, cx);
            }
        });
    }
    choose(&setup, project_files("Sln.slnx"), cx);

    // 20 toggles of the project directory leave it collapsed
    assert_eq!(rows(&setup.panel, cx), expected);
}

fn detail_of(
    panel: &Entity<ProjectPanel>,
    label: &str,
    cx: &mut VisualTestContext,
) -> EntryDetails {
    all_details(panel, cx)
        .into_iter()
        .find(|(_, details)| details.filename == label)
        .map(|(_, details)| details)
        .unwrap_or_else(|| panic!("no row {label}"))
}

#[gpui::test]
async fn git_status_and_diagnostics_show_on_real_rows(cx: &mut TestAppContext) {
    let mut tree = solution_tree();
    tree[".git"] = json!({});
    tree[".gitignore"] = json!("Ignored.cs\n");
    tree["src"]["Lib"]["Ignored.cs"] = json!("class Ignored {}");
    tree["src"]["Lib"]["Plain.cs"] = json!("class Plain {}");
    tree["src"]["Lib"]["C.cs"] = json!("class C {}");
    tree["src"]["Lib"]["Lib.csproj"] = json!(
        r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><Compile Remove="Hidden.cs;Ignored.cs;Plain.cs" /></ItemGroup></Project>"#
    );
    let (setup, window) = open_panel(cx, &[(path!("/root"), tree)]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    setup.fs.set_status_for_repo(
        Path::new(path!("/root/.git")),
        &[
            (
                "src/Lib/Hidden.cs",
                git::status::StatusCode::Modified.worktree(),
            ),
            ("src/Lib/B.cs", git::status::StatusCode::Modified.worktree()),
        ],
    );
    cx.run_until_parked();
    choose(&setup, all_files("Sln.slnx"), cx);
    let lib = entry_id(&setup, "src/Lib", cx);
    toggle(&setup, lib, cx);
    // the selection is on the project row, so unselected rows show their own colours
    let colour = |label: &str, cx: &mut VisualTestContext| {
        detail_of(&setup.panel, label, cx).filename_text_color
    };

    assert_eq!(
        colour("B.cs", cx),
        Color::Modified,
        "a modified member keeps its git colour"
    );
    assert_eq!(
        colour("Hidden.cs", cx),
        Color::Modified,
        "a modified non-member: git wins over dimming"
    );
    assert_eq!(
        colour("Plain.cs", cx),
        Color::Disabled,
        "a clean non-member is dimmed"
    );
    assert_eq!(
        colour("C.cs", cx),
        Color::Muted,
        "a clean member keeps the stock colour"
    );
    assert_eq!(
        colour("Ignored.cs", cx),
        Color::Ignored,
        "an ignored non-member keeps the ignored colour"
    );

    let lsp_store = setup
        .panel
        .read_with(cx, |panel, cx| panel.project.read(cx).lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostic_entries(
                LanguageServerId(0),
                std::path::PathBuf::from(path!("/root/src/Lib/B.cs")),
                None,
                None,
                vec![DiagnosticEntry::new(
                    Unclipped(PointUtf16::new(0, 0))..Unclipped(PointUtf16::new(0, 0)),
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        message: DiagnosticMessage::from("an error"),
                        source_kind: DiagnosticSourceKind::Pushed,
                        is_primary: true,
                        ..Default::default()
                    },
                )],
                cx,
            )
            .expect("diagnostics are accepted");
    });
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();

    let file = detail_of(&setup.panel, "B.cs", cx);
    assert!(file.diagnostic_mark.is_some());
    assert_eq!(
        detail_of(&setup.panel, "Lib", cx).diagnostic_severity,
        Some(DiagnosticSeverity::ERROR),
        "the project row carries the strongest severity of its directory"
    );
}

#[gpui::test]
async fn keyboard_parent_follows_the_rows_on_screen(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let src = entry_id(&setup, "src", cx);
    toggle(&setup, src, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let worktree_id = setup.worktree_id;
    let apps = row_id(&setup.panel, "Apps", cx);
    let app = row_id(&setup.panel, "App", cx);
    let lib = row_id(&setup.panel, "Lib", cx);
    let select = |id: ProjectEntryId, cx: &mut VisualTestContext| {
        setup.panel.update(cx, |panel, _| {
            panel.selection = Some(SelectedEntry {
                worktree_id,
                entry_id: id,
            });
        });
    };
    let root_id = all_details(&setup.panel, cx)[0].0;

    select(app, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        selection(&setup, cx),
        Some(apps),
        "Left on a collapsed project collapses the folder above it"
    );
    assert!(!is_expanded(&setup, apps, cx));
    assert!(
        is_expanded(&setup, src, cx),
        "the directory `src` is not a row and stays untouched"
    );
    assert!(is_expanded(&setup, root_id, cx));

    setup.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(selection(&setup, cx), Some(root_id));
    assert!(
        !is_expanded(&setup, root_id, cx),
        "Left on a collapsed folder collapses the root"
    );
    toggle(&setup, root_id, cx);
    toggle(&setup, apps, cx);

    select(app, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.select_parent(&SelectParent, window, cx)
    });
    assert_eq!(
        selection(&setup, cx),
        Some(apps),
        "never the directory `src`"
    );

    toggle(&setup, apps, cx);
    toggle(&setup, lib, cx);
    let b_cs = entry_id(&setup, "src/Lib/B.cs", cx);
    select(b_cs, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.select_parent(&SelectParent, window, cx)
    });
    assert_eq!(selection(&setup, cx), Some(lib));
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.select_parent(&SelectParent, window, cx)
    });
    assert_eq!(
        selection(&setup, cx),
        Some(root_id),
        "a top-level row's parent is the root row"
    );
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.select_parent(&SelectParent, window, cx)
    });
    assert_eq!(
        selection(&setup, cx),
        Some(root_id),
        "the root row has no parent"
    );

    select(b_cs, cx);
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        selection(&setup, cx),
        Some(lib),
        "Left on a file collapses its project, not the root"
    );
    assert!(is_expanded(&setup, root_id, cx));
}

// TEST-STAGE (W2 round 1) additions below. Each one starts the panel the way a restart does: the
// stored choice is in the key-value store BEFORE the panel exists.

/// Opens a panel after writing `stored` (worktree path, stored JSON) into the key-value store.
async fn open_panel_with_stored_choice(
    cx: &mut TestAppContext,
    root: &str,
    tree: serde_json::Value,
    stored_json: &str,
) -> (Setup, AnyWindowHandle) {
    init_test(cx);
    let store = cx.update(|cx| db::kvp::KeyValueStore::global(cx));
    store
        .scoped("dotnet_solution_view")
        .write(root.to_string(), stored_json.to_string())
        .await
        .expect("the store accepts the value");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, tree).await;
    let project = Project::test(fs.clone(), [Path::new(root)], cx).await;
    let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("the window is open");
    let window = AnyWindowHandle::from(window);
    let panel = cx
        .update_window(window, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let panel = ProjectPanel::new(workspace, window, cx);
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
                panel
            })
        })
        .expect("the window is open");
    cx.run_until_parked();
    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .next()
            .expect("the project has a worktree")
            .read(cx)
            .id()
    });
    (
        Setup {
            fs,
            workspace,
            panel,
            worktree_id,
        },
        window,
    )
}

#[gpui::test]
async fn a_stored_choice_is_applied_when_the_panel_starts(cx: &mut TestAppContext) {
    let (setup, window) = open_panel_with_stored_choice(
        cx,
        path!("/root"),
        solution_tree(),
        r#"{"solution":"Sln.slnx","files":"project"}"#,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(rows(&setup.panel, cx), default_solution_rows());
    assert_eq!(
        setup
            .panel
            .read_with(cx, |panel, _| panel
                .state
                .solution
                .root_toggle(setup.worktree_id))
            .and_then(|toggle| toggle.choice),
        project_files("Sln.slnx")
    );
}

#[gpui::test]
async fn a_stored_show_all_files_choice_is_applied_when_the_panel_starts(cx: &mut TestAppContext) {
    let (setup, window) = open_panel_with_stored_choice(
        cx,
        path!("/root"),
        solution_tree(),
        r#"{"solution":"Sln.slnx","files":"all"}"#,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    let lib = row_id(&setup.panel, "Lib", cx);
    toggle(&setup, lib, cx);
    let shown = rows(&setup.panel, cx);
    assert!(
        shown.iter().any(|row| row == "          Hidden.cs (muted)"),
        "Show All Files lists the removed Hidden.cs muted, rows: {shown:#?}"
    );
}

#[gpui::test]
async fn a_stored_choice_naming_a_missing_solution_file_falls_back_to_stock(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel_with_stored_choice(
        cx,
        path!("/root"),
        solution_tree(),
        r#"{"solution":"Deleted.slnx","files":"project"}"#,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(rows(&setup.panel, cx), STOCK_ROWS);
    let toggle = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.state.solution.root_toggle(setup.worktree_id)
        })
        .expect("the toggle stays so the user can switch back");
    assert!(toggle.error.is_some(), "the failed load keeps its message");
}

#[gpui::test]
async fn a_garbage_stored_value_is_ignored_when_the_panel_starts(cx: &mut TestAppContext) {
    let (setup, window) =
        open_panel_with_stored_choice(cx, path!("/root"), solution_tree(), "not json {").await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(rows(&setup.panel, cx), STOCK_ROWS);
}

#[gpui::test]
async fn a_stored_choice_is_applied_when_the_worktree_arrives_after_the_panel(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let store = cx.update(|cx| db::kvp::KeyValueStore::global(cx));
    store
        .scoped("dotnet_solution_view")
        .write(
            path!("/root").to_string(),
            r#"{"solution":"Sln.slnx","files":"project"}"#.to_string(),
        )
        .await
        .expect("the store accepts the value");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), solution_tree()).await;
    let project = Project::test(fs.clone(), [], cx).await;
    let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("the window is open");
    let window = AnyWindowHandle::from(window);
    let panel = cx
        .update_window(window, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let panel = ProjectPanel::new(workspace, window, cx);
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
                panel
            })
        })
        .expect("the window is open");
    cx.run_until_parked();
    let cx = &mut VisualTestContext::from_window(window, cx);
    assert_eq!(rows(&panel, cx), Vec::<String>::new());

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root"), true, cx)
        })
        .await
        .expect("the worktree opens");
    cx.run_until_parked();

    assert_eq!(rows(&panel, cx), default_solution_rows());
}

#[gpui::test]
async fn collapsing_the_root_in_solution_mode_hides_the_tree_and_expanding_restores_it(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let root = entry_id(&setup, "", cx);
    assert_eq!(rows(&setup.panel, cx), default_solution_rows());

    toggle(&setup, root, cx);
    assert_eq!(rows(&setup.panel, cx), ["> Sln  root <== selected"]);

    toggle(&setup, root, cx);
    assert_eq!(
        rows(&setup.panel, cx)[..2],
        ["v Sln  root <== selected", "    v Apps"]
    );
    assert_eq!(rows(&setup.panel, cx).len(), default_solution_rows().len());

    setup.panel.update_in(cx, |panel, window, cx| {
        panel.select_first(&SelectFirst {}, window, cx);
        panel.collapse_selected_entry(&CollapseSelectedEntry, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(rows(&setup.panel, cx), ["> Sln  root <== selected"]);

    choose(&setup, None, cx);
    assert_eq!(rows(&setup.panel, cx), ["> root <== selected"]);
}

#[gpui::test]
async fn solution_and_project_rows_preload_the_file_icons_they_draw(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    let slnx_icon = cx
        .update(|_, cx| FileIcons::get_icon(Path::new("Sln.slnx"), cx))
        .expect("the icon theme resolves a solution file");
    let csproj_icon = cx
        .update(|_, cx| FileIcons::get_icon(Path::new("App.csproj"), cx))
        .expect("the icon theme resolves a project file");
    let details = all_details(&setup.panel, cx);
    let icon_of = |label: &str| {
        details
            .iter()
            .find(|(_, details)| {
                details.filename == label
                    || details.solution.as_ref().is_some_and(|row| {
                        matches!(row.role, RowRole::Root { .. }) && label == "root"
                    })
            })
            .and_then(|(_, details)| details.icon.clone())
    };
    assert_eq!(icon_of("root"), Some(slnx_icon.clone()));
    assert_eq!(icon_of("Lib"), Some(csproj_icon.clone()));

    let worktree_id = setup.worktree_id;
    let mut preloaded = Vec::new();
    for (id, _) in &details {
        let paths = setup.panel.read_with(cx, |panel, cx| {
            let entry = panel
                .state
                .visible_entries
                .iter()
                .flat_map(|worktree| worktree.entries.iter())
                .find(|entry| entry.id == *id)
                .expect("a visible entry")
                .clone();
            panel.entry_icon_paths(worktree_id, &entry, cx)
        });
        preloaded.extend(paths);
    }
    assert!(preloaded.contains(&slnx_icon), "{preloaded:?}");
    assert!(preloaded.contains(&csproj_icon), "{preloaded:?}");
}

fn icon_left(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) -> Pixels {
    row_geometry(setup, id, cx);
    let selector: &'static str =
        Box::leak(format!("project_panel_row_icon_{}", id.to_usize()).into_boxed_str());
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("row {id:?} draws an icon slot"))
        .left()
}

fn assert_children_one_indent_step_right(
    setup: &Setup,
    parent_and_children: &[(&str, &[&str])],
    context: &str,
    cx: &mut VisualTestContext,
) {
    let indent_size = px(cx.update(|_, cx| ProjectPanelSettings::get_global(cx).indent_size));
    for (parent, children) in parent_and_children {
        let parent_left = icon_left(setup, row_id(&setup.panel, parent, cx), cx);
        for child in *children {
            let child_left = icon_left(setup, row_id(&setup.panel, child, cx), cx);
            assert!(
                (child_left - parent_left - indent_size).abs() < px(0.5),
                "{context}: {child} icon at {child_left:?} is not one indent step ({indent_size:?}) right of {parent} at {parent_left:?}"
            );
        }
    }
}

#[gpui::test]
async fn rows_inside_a_project_are_indented_one_step_under_it_in_every_folder_indicator_mode(
    cx: &mut TestAppContext,
) {
    for indicator in [FolderIndicator::Icon, FolderIndicator::Both] {
        let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
        let cx = &mut VisualTestContext::from_window(window, cx);
        set_setting(cx, |panel| panel.folder_indicator = Some(indicator));
        choose(&setup, project_files("Sln.slnx"), cx);
        for path in ["src/Lib", "src/App", "src/App/Core"] {
            let id = entry_id(&setup, path, cx);
            toggle(&setup, id, cx);
        }
        let context = format!("{indicator:?}");
        assert_eq!(
            rows(&setup.panel, cx),
            [
                "v Sln  root",
                "    v Apps",
                "        v App",
                "            v Core <== selected",
                "                  A.cs",
                "              Program.cs",
                "    v Solution Items",
                "          README.md",
                "    > Gone (missing)",
                "    v Lib",
                "          B.cs",
            ]
            .map(String::from),
            "{context}"
        );

        // Every expandable row has a disclosure chevron; files only reserve its slot.
        let details = all_details(&setup.panel, cx);
        for (label, has_chevron) in [
            ("Apps", true),
            ("App", true),
            ("Core", true),
            ("Lib", true),
            ("A.cs", false),
            ("Program.cs", false),
            ("B.cs", false),
        ] {
            let (_, row) = details
                .iter()
                .find(|(_, details)| details.filename == label)
                .unwrap_or_else(|| panic!("no row {label}"));
            assert_eq!(row.chevron.is_some(), has_chevron, "{context}: {label}");
        }

        // A project inside a solution folder, a directory in a project, and a file in it.
        assert_children_one_indent_step_right(
            &setup,
            &[
                ("Apps", &["App"]),
                ("App", &["Core", "Program.cs"]),
                ("Core", &["A.cs"]),
                // A project at the top level of the solution.
                ("Lib", &["B.cs"]),
            ],
            &context,
            cx,
        );
    }
}

#[gpui::test]
async fn file_system_mode_keeps_the_stock_indentation(cx: &mut TestAppContext) {
    for indicator in [FolderIndicator::Icon, FolderIndicator::Both] {
        let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
        let cx = &mut VisualTestContext::from_window(window, cx);
        set_setting(cx, |panel| panel.folder_indicator = Some(indicator));
        for path in ["src", "src/App", "src/App/Core"] {
            let id = entry_id(&setup, path, cx);
            toggle_expand_dir_by_id(&setup, id, cx);
        }
        let details = all_details(&setup.panel, cx);
        assert!(
            details
                .iter()
                .all(|(_, details)| details.solution.is_none()),
            "no solution rows in file system mode"
        );

        assert_children_one_indent_step_right(
            &setup,
            &[("src", &["App", "Lib"]), ("App", &["Core", "Program.cs"])],
            &format!("{indicator:?}"),
            cx,
        );
    }
}

// R3: row menus, tooltips, palette actions and the root label.

const TESTS_SLN: &str = r#"<Solution>
  <Folder Name="/Tests/">
    <Project Path="tests/Unit/Unit.csproj" />
  </Folder>
  <Folder Name="/Plain/">
    <Project Path="src/Lib/Lib.csproj" />
  </Folder>
  <Project Path="src/App/App.csproj" />
</Solution>"#;
const TEST_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.3" /><PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.0.0" /></ItemGroup>
</Project>"#;

fn tests_tree() -> serde_json::Value {
    json!({
        "Sln.slnx": TESTS_SLN,
        "src": {
            "App": { "App.csproj": APP_CSPROJ, "Program.cs": "class Program {}" },
            "Lib": { "Lib.csproj": LIB_CSPROJ, "B.cs": "class B {}" },
        },
        "tests": { "Unit": { "Unit.csproj": TEST_CSPROJ, "T.cs": "class T {}" } },
    })
}

type Recorded = std::rc::Rc<std::cell::RefCell<Vec<dotnet_ui::RunBuildAction>>>;

/// Records every `RunBuildAction` that reaches the workspace, which is what a menu entry sends.
fn record_build_actions(setup: &Setup, cx: &mut VisualTestContext) -> Recorded {
    let recorded = Recorded::default();
    setup.workspace.update(cx, |workspace, cx| {
        workspace.register_action({
            let recorded = recorded.clone();
            move |_, action: &dotnet_ui::RunBuildAction, _, _| {
                recorded.borrow_mut().push(action.clone())
            }
        });
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    recorded
}

fn deploy(setup: &Setup, id: ProjectEntryId, cx: &mut VisualTestContext) {
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.deploy_context_menu(
            ContextMenuPlacement::AtMouse(point(px(10.), px(10.))),
            id,
            window,
            cx,
        )
    });
    cx.run_until_parked();
}

/// The menu has no text accessor, so an entry is found by its place among the selectable ones.
fn press(setup: &Setup, nth: usize, cx: &mut VisualTestContext) {
    let menu = setup.panel.read_with(cx, |panel, _| {
        panel
            .context_menu
            .as_ref()
            .expect("a menu is open")
            .menu
            .clone()
    });
    menu.update_in(cx, |menu, window, cx| {
        menu.select_first(&menu::SelectFirst, window, cx);
        for _ in 0..nth {
            menu.select_next(&menu::SelectNext, window, cx);
        }
        menu.confirm(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();
}

fn selectable_entries(setup: &Setup, cx: &mut VisualTestContext) -> usize {
    let menu = setup.panel.read_with(cx, |panel, _| {
        panel
            .context_menu
            .as_ref()
            .expect("a menu is open")
            .menu
            .clone()
    });
    menu.update_in(cx, |menu, window, cx| {
        menu.select_first(&menu::SelectFirst, window, cx);
        let first = menu.selected_index();
        let mut count = 1;
        loop {
            menu.select_next(&menu::SelectNext, window, cx);
            if menu.selected_index() == first || count > 200 {
                break;
            }
            count += 1;
        }
        count
    })
}

fn tooltip_of(setup: &Setup, label: &str, cx: &mut VisualTestContext) -> Option<String> {
    let (id, details) = all_details(&setup.panel, cx)
        .into_iter()
        .find(|(_, details)| details.filename == label)
        .unwrap_or_else(|| panic!("no row {label}"));
    setup.panel.read_with(cx, |panel, cx| {
        panel.row_tooltip(id, details.worktree_id, &details.path, &details, cx)
    })
}

fn build_action(
    action: dotnet_ui::BuildAction,
    target: dotnet_ui::BuildTarget,
) -> dotnet_ui::RunBuildAction {
    dotnet_ui::RunBuildAction { action, target }
}

#[gpui::test]
async fn a_solution_folder_row_has_a_menu_with_the_build_actions(cx: &mut TestAppContext) {
    use dotnet_ui::{BuildAction, BuildTarget};
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let recorded = record_build_actions(&setup, cx);
    let folder = row_id(&setup.panel, "Apps", cx);
    let target = BuildTarget::Folder {
        solution: PathBuf::from(path!("/root/Sln.slnx")),
        projects: vec!["src/App/App.csproj".to_string()],
        name: "Apps".to_string(),
    };

    deploy(&setup, folder, cx);
    assert!(
        setup
            .panel
            .read_with(cx, |panel, _| panel.context_menu.is_some()),
        "D6: a solution folder has a menu"
    );
    assert_eq!(
        selectable_entries(&setup, cx),
        7,
        "Build, Rebuild, Clean, Restore, New Project, New Solution Folder, Remove Solution Folder: no Run Tests without a test project, never Debug Tests"
    );
    for (nth, action) in [
        BuildAction::Build,
        BuildAction::Rebuild,
        BuildAction::Clean,
        BuildAction::Restore,
    ]
    .into_iter()
    .enumerate()
    {
        deploy(&setup, folder, cx);
        press(&setup, nth, cx);
        assert_eq!(
            recorded.borrow().last(),
            Some(&build_action(action, target.clone())),
            "entry {nth}"
        );
    }
}

#[gpui::test]
async fn a_solution_folder_without_projects_offers_only_new_project(cx: &mut TestAppContext) {
    // Synthetic: a folder that holds only a `<File>`, like `/Solution Items/` of the target.
    const ITEMS_ONLY_SLN: &str = r#"<Solution>
  <Folder Name="/Solution Items/">
    <File Path="README.md" />
  </Folder>
  <Project Path="src/App/App.csproj" />
</Solution>"#;
    let tree = json!({
        "Sln.slnx": ITEMS_ONLY_SLN,
        "README.md": "readme",
        "src": { "App": { "App.csproj": APP_CSPROJ, "Program.cs": "class Program {}" } },
    });
    let (setup, window) = open_panel(cx, &[(path!("/root"), tree)]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    let folder = row_id(&setup.panel, "Solution Items", cx);
    deploy(&setup, folder, cx);

    assert_eq!(
        selectable_entries(&setup, cx),
        3,
        "a folder with no project has nothing to build: New Project, New Solution Folder, Remove Solution Folder"
    );
    let project = row_id(&setup.panel, "App", cx);
    deploy(&setup, project, cx);
    assert!(
        setup
            .panel
            .read_with(cx, |panel, _| panel.context_menu.is_some()),
        "a project row still has its menu"
    );
}

#[gpui::test]
async fn a_folder_with_a_test_project_offers_run_tests_and_never_debug_tests(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), tests_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    let tests_folder = row_id(&setup.panel, "Tests", cx);
    deploy(&setup, tests_folder, cx);
    assert_eq!(
        selectable_entries(&setup, cx),
        8,
        "the group, Run Tests, New Project, New Solution Folder and Remove Solution Folder"
    );
    let plain_folder = row_id(&setup.panel, "Plain", cx);
    deploy(&setup, plain_folder, cx);
    assert_eq!(
        selectable_entries(&setup, cx),
        7,
        "the group, New Project, New Solution Folder and Remove Solution Folder"
    );

    let rows = all_details(&setup.panel, cx);
    let row = |label: &str| {
        rows.iter()
            .find(|(_, details)| details.filename == label)
            .and_then(|(_, details)| details.solution.clone())
            .unwrap_or_else(|| panic!("no row {label}"))
    };
    assert_eq!(row("Tests").test_projects, vec!["tests/Unit/Unit.csproj"]);
    assert_eq!(row("Unit").test_projects, vec!["tests/Unit/Unit.csproj"]);
    assert!(row("Lib").test_projects.is_empty());
    assert!(row("Plain").test_projects.is_empty());
}

#[gpui::test]
async fn a_project_row_menu_has_the_build_group_and_test_entries_only_for_test_projects(
    cx: &mut TestAppContext,
) {
    use dotnet_ui::{BuildAction, BuildTarget};
    let (setup, window) = open_panel(cx, &[(path!("/root"), tests_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let recorded = record_build_actions(&setup, cx);
    let library = row_id(&setup.panel, "Lib", cx);
    let unit = row_id(&setup.panel, "Unit", cx);

    deploy(&setup, library, cx);
    let library_entries = selectable_entries(&setup, cx);
    deploy(&setup, unit, cx);
    let unit_entries = selectable_entries(&setup, cx);
    assert_eq!(
        unit_entries,
        library_entries + 2,
        "a test project adds Run Tests and Debug Tests"
    );

    // The two stock entries (Project Files, Show All Files) come first.
    deploy(&setup, library, cx);
    press(&setup, 3, cx);
    assert_eq!(
        recorded.borrow().last(),
        Some(&build_action(
            BuildAction::Rebuild,
            BuildTarget::Project(PathBuf::from(path!("/root/src/Lib/Lib.csproj")))
        ))
    );
}

// TEST stage R3 round 1: every entry of the project, root and folder menus is pressed, so that a
// swapped label or action (Clean sending Rebuild, Debug Tests sending Run) shows.
#[gpui::test]
async fn every_entry_of_the_test_project_menu_does_what_its_place_says(cx: &mut TestAppContext) {
    use dotnet_ui::{BuildAction, BuildTarget};
    let (setup, window) = open_panel(cx, &[(path!("/root"), tests_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let recorded = record_build_actions(&setup, cx);
    let unit = row_id(&setup.panel, "Unit", cx);
    let target = BuildTarget::Project(PathBuf::from(path!("/root/tests/Unit/Unit.csproj")));

    // Entries 0 and 1 are the stock Project Files / Show All Files.
    for (nth, action) in [
        BuildAction::Build,
        BuildAction::Rebuild,
        BuildAction::Clean,
        BuildAction::Restore,
    ]
    .into_iter()
    .enumerate()
    {
        deploy(&setup, unit, cx);
        press(&setup, 2 + nth, cx);
        assert_eq!(
            recorded.borrow().last(),
            Some(&build_action(action, target.clone())),
            "entry {}",
            2 + nth
        );
    }
    assert_eq!(recorded.borrow().len(), 4);

    // Run Tests and Debug Tests go to the Tests panel; this workspace has none, so each says so.
    let workspace_toasts = |cx: &mut VisualTestContext| {
        setup
            .workspace
            .read_with(cx, |workspace, _| workspace.notification_ids().len())
    };
    let before = workspace_toasts(cx);
    deploy(&setup, unit, cx);
    press(&setup, 6, cx);
    let after_run = workspace_toasts(cx);
    assert!(after_run > before, "Run Tests reached the Tests panel code");
    assert_eq!(
        recorded.borrow().len(),
        4,
        "Run Tests is not a build action"
    );

    deploy(&setup, unit, cx);
    press(&setup, 8, cx);
    assert_eq!(
        active_path(&setup, cx).as_deref(),
        Some("tests/Unit/Unit.csproj"),
        "Open Project File"
    );
}

#[gpui::test]
async fn a_project_menu_has_no_adjust_namespaces_or_remove_from_solution(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), tests_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let library = row_id(&setup.panel, "Lib", cx);

    deploy(&setup, library, cx);

    assert_eq!(
        selectable_entries(&setup, cx),
        19,
        "two fewer than before: Adjust Namespaces and Remove from Solution are gone"
    );
}

#[gpui::test]
async fn every_entry_of_the_root_menu_sends_its_solution_action(cx: &mut TestAppContext) {
    use dotnet_ui::{BuildAction, BuildTarget};
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let recorded = record_build_actions(&setup, cx);
    let root = entry_id(&setup, "", cx);

    for nth in 2..6 {
        deploy(&setup, root, cx);
        press(&setup, nth, cx);
    }

    let solution = BuildTarget::Solution(PathBuf::from(path!("/root/Sln.slnx")));
    assert_eq!(
        *recorded.borrow(),
        vec![
            build_action(BuildAction::Build, solution.clone()),
            build_action(BuildAction::Rebuild, solution.clone()),
            build_action(BuildAction::Clean, solution.clone()),
            build_action(BuildAction::Restore, solution),
        ]
    );
}

#[gpui::test]
async fn the_root_row_menu_offers_the_solution_actions(cx: &mut TestAppContext) {
    use dotnet_ui::{BuildAction, BuildTarget};
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let recorded = record_build_actions(&setup, cx);
    let root = entry_id(&setup, "", cx);

    deploy(&setup, root, cx);
    press(&setup, 2, cx);
    deploy(&setup, root, cx);
    press(&setup, 5, cx);

    let solution = BuildTarget::Solution(PathBuf::from(path!("/root/Sln.slnx")));
    assert_eq!(
        *recorded.borrow(),
        vec![
            build_action(BuildAction::Build, solution.clone()),
            build_action(BuildAction::Restore, solution),
        ]
    );
}

#[gpui::test]
async fn a_missing_project_row_has_copy_path_and_open_solution_entry(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let gone = row_id(&setup.panel, "Gone", cx);

    deploy(&setup, gone, cx);
    assert_eq!(selectable_entries(&setup, cx), 2);
    press(&setup, 0, cx);
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some(path!("/root/src/Gone/Gone.csproj")));

    deploy(&setup, gone, cx);
    press(&setup, 1, cx);
    cx.run_until_parked();
    assert_eq!(active_path(&setup, cx).as_deref(), Some("Sln.slnx"));
    let cursor = setup.workspace.update(cx, |workspace, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .expect("the solution file is open in an editor");
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor
                .selections
                .newest::<language::Point>(&snapshot)
                .head()
        })
    });
    assert_eq!(cursor.row, 8, "the line of the Gone project in Sln.slnx");
}

#[gpui::test]
async fn row_tooltip_says_file_not_found_for_a_missing_row_and_none_for_a_folder(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    assert_eq!(
        tooltip_of(&setup, "Gone", cx).as_deref(),
        Some(concat!(
            "File not found: ",
            path!("/root/src/Gone/Gone.csproj")
        ))
    );
    assert_eq!(
        tooltip_of(&setup, "Apps", cx),
        None,
        "a solution folder has no tooltip"
    );
    assert_eq!(
        tooltip_of(&setup, "Lib", cx).as_deref(),
        Some(path!("/root/src/Lib")),
        "a present project row keeps its path"
    );
}

#[gpui::test]
async fn row_tooltip_is_none_while_a_context_menu_is_open_on_a_dotnet_root(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let library = row_id(&setup.panel, "Lib", cx);
    assert!(tooltip_of(&setup, "Lib", cx).is_some());

    deploy(&setup, library, cx);
    assert_eq!(
        tooltip_of(&setup, "Lib", cx),
        None,
        "D4: no tooltip over the menu"
    );

    setup.panel.update(cx, |panel, _| {
        panel.context_menu.take();
    });
    assert!(tooltip_of(&setup, "Lib", cx).is_some());
}

#[gpui::test]
async fn a_plain_folder_keeps_its_tooltip_while_a_context_menu_is_open(cx: &mut TestAppContext) {
    // Stock behaviour: the folder has no solution file.
    let (setup, window) = open_panel(
        cx,
        &[(
            path!("/plain"),
            json!({ "notes": { "a.txt": "a" }, "b.txt": "b" }),
        )],
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let file = entry_id(&setup, "b.txt", cx);

    deploy(&setup, file, cx);

    assert!(
        setup
            .panel
            .read_with(cx, |panel, _| panel.context_menu.is_some())
    );
    assert_eq!(
        tooltip_of(&setup, "b.txt", cx).as_deref(),
        Some(path!("/plain/b.txt"))
    );
}

#[gpui::test]
async fn the_toggle_shows_the_new_mode_before_the_layout_ends(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let worktree_id = setup.worktree_id;
    let live_choice = |cx: &mut VisualTestContext| {
        setup.panel.read_with(cx, |panel, _| {
            panel
                .solution_root_toggle(worktree_id)
                .map(|toggle| toggle.choice.is_some())
        })
    };
    assert_eq!(live_choice(cx), Some(false));

    // No `run_until_parked`: the background layout has not finished.
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.set_solution_choice(worktree_id, project_files("Sln.slnx"), window, cx)
    });
    let stale = setup.panel.read_with(cx, |panel, _| {
        panel
            .state
            .solution
            .root_toggle(worktree_id)
            .map(|toggle| toggle.choice.is_some())
    });
    assert_eq!(
        live_choice(cx),
        Some(true),
        "the toggle already shows solution mode"
    );
    assert_eq!(
        stale,
        Some(false),
        "while the layout's own copy is still the old one"
    );

    cx.run_until_parked();
    assert_eq!(live_choice(cx), Some(true));
}

#[gpui::test]
async fn entering_solution_mode_with_a_collapsed_root_expands_it(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let root = entry_id(&setup, "", cx);
    toggle(&setup, root, cx);
    assert!(
        !is_expanded(&setup, root, cx),
        "the root is collapsed in file system mode"
    );

    choose(&setup, project_files("Sln.slnx"), cx);

    assert!(is_expanded(&setup, root, cx));
    let unselected: Vec<String> = rows(&setup.panel, cx)
        .into_iter()
        .map(|row| row.replace(" <== selected", ""))
        .collect();
    assert_eq!(unselected, default_solution_rows());
}

#[gpui::test]
async fn the_solution_row_folds_on_click_and_opens_its_file_on_double_click_keeping_the_fold(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    set_setting(cx, |panel| panel.auto_reveal_entries = Some(false));
    let root = entry_id(&setup, "", cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    click_label(&setup, root, 1, cx);
    assert_eq!(active_path(&setup, cx), None, "a click opens nothing");
    assert!(!is_expanded(&setup, root, cx), "the click folds");
    assert_eq!(rows(&setup.panel, cx).len(), 1);
    click_label(&setup, root, 1, cx);
    assert!(is_expanded(&setup, root, cx), "the next click unfolds");
    assert_eq!(rows(&setup.panel, cx).len(), default_solution_rows().len());

    for expanded in [true, false, true] {
        if is_expanded(&setup, root, cx) != expanded {
            toggle(&setup, root, cx);
        }
        double_click_label(&setup, root, cx);
        assert_eq!(
            active_path(&setup, cx).as_deref(),
            Some("Sln.slnx"),
            "expanded {expanded}"
        );
        assert!(
            !active_tab_is_preview(&setup, cx),
            "the solution file is a permanent tab (expanded {expanded})"
        );
        assert_eq!(
            is_expanded(&setup, root, cx),
            expanded,
            "a double click leaves the fold as it was (expanded {expanded})"
        );
    }

    choose(&setup, None, cx);
    click_label(&setup, root, 1, cx);
    assert!(!is_expanded(&setup, root, cx));
    click_label(&setup, root, 1, cx);
    assert!(is_expanded(&setup, root, cx));
}

#[gpui::test]
async fn a_missing_row_is_not_clickable(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let gone = row_id(&setup.panel, "Gone", cx);
    let library = row_id(&setup.panel, "Lib", cx);
    click_label(&setup, library, 1, cx);
    let rows_before = rows(&setup.panel, cx);
    let active_before = active_path(&setup, cx);

    click_label(&setup, gone, 2, cx);

    assert_eq!(
        selection(&setup, cx),
        Some(gone),
        "the click selects the row"
    );
    assert_eq!(
        rows(&setup.panel, cx).len(),
        rows_before.len(),
        "it does not expand or collapse"
    );
    assert_eq!(active_path(&setup, cx), active_before, "it opens nothing");
}

#[gpui::test]
async fn the_palette_actions_that_need_the_panel_toggle_the_solution_view(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let worktree_id = setup.worktree_id;
    let toggle_view = |cx: &mut VisualTestContext| {
        setup.panel.update_in(cx, |panel, window, cx| {
            panel.toggle_solution_view(Some(worktree_id), window, cx)
        })
    };

    assert!(toggle_view(cx));
    cx.run_until_parked();
    assert_eq!(rows(&setup.panel, cx), default_solution_rows());
    assert!(toggle_view(cx));
    cx.run_until_parked();
    assert!(
        setup.panel.read_with(cx, |panel, _| panel
            .solution_view
            .choice(worktree_id)
            .is_none()),
        "the second call returns to the file system"
    );
}

#[gpui::test]
async fn toggle_solution_view_picks_the_first_solution_when_there_are_several(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_panel(cx, &[(path!("/two"), dropdown_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let worktree_id = setup.worktree_id;

    setup.panel.update_in(cx, |panel, window, cx| {
        panel.toggle_solution_view(Some(worktree_id), window, cx)
    });
    cx.run_until_parked();

    let chosen = setup.panel.read_with(cx, |panel, _| {
        panel.solution_view.choice(worktree_id).cloned()
    });
    assert_eq!(
        chosen.map(|choice| choice.solution_file).as_deref(),
        Some("A.sln")
    );
}

fn sticky_parent_ids(
    panel: &Entity<ProjectPanel>,
    target_id: ProjectEntryId,
    cx: &mut VisualTestContext,
) -> Vec<ProjectEntryId> {
    panel.read_with(cx, |panel, cx| {
        let mut global_index = 0;
        let mut found = None;
        for visible in &panel.state.visible_entries {
            let paths = visible.index.get_or_init(|| {
                visible
                    .entries
                    .iter()
                    .map(|entry| entry.path.clone())
                    .collect()
            });
            for (local_index, entry) in visible.entries.iter().enumerate() {
                if entry.id == target_id {
                    let (depth, _) = panel.depth_and_difference(entry, paths);
                    found = Some((
                        StickyProjectPanelCandidate {
                            index: global_index + local_index,
                            depth,
                        },
                        visible.worktree_id,
                    ));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
            global_index += visible.entries.len();
        }
        let (candidate, worktree_id) = found.expect("target row is visible");
        let (visible, local_index) = panel
            .visible_entry_location(candidate.index)
            .expect("candidate index is valid");
        assert_eq!(visible.worktree_id, worktree_id);
        let worktree = panel
            .project
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .expect("worktree exists")
            .read(cx)
            .snapshot();
        let paths = visible.index.get_or_init(|| {
            visible
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect()
        });
        panel
            .sticky_parent_entries(&candidate, &worktree, visible, local_index, paths)
            .into_iter()
            .map(|entry| entry.id)
            .collect()
    })
}

fn worktree_entry_id(
    panel: &Entity<ProjectPanel>,
    worktree_id: WorktreeId,
    path: &str,
    cx: &mut VisualTestContext,
) -> ProjectEntryId {
    panel.read_with(cx, |panel, cx| {
        panel
            .project
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .and_then(|worktree| {
                worktree
                    .read(cx)
                    .entry_for_path(rel_path(path))
                    .map(|entry| entry.id)
            })
            .unwrap_or_else(|| panic!("no entry for {path} in {worktree_id:?}"))
    })
}

fn worktree_id_by_name(
    panel: &Entity<ProjectPanel>,
    name: &str,
    cx: &mut VisualTestContext,
) -> WorktreeId {
    panel.read_with(cx, |panel, cx| {
        panel
            .project
            .read(cx)
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).root_name().as_unix_str() == name)
            .unwrap_or_else(|| panic!("no worktree named {name}"))
            .read(cx)
            .id()
    })
}

#[gpui::test]
async fn solution_mode_sticky_parent_chain_for_nested_and_direct_files(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);

    let root = entry_id(&setup, "", cx);
    let apps = row_id(&setup.panel, "Apps", cx);
    let app = entry_id(&setup, "src/App", cx);
    let solution_items = row_id(&setup.panel, "Solution Items", cx);
    let readme = entry_id(&setup, "README.md", cx);
    let library = entry_id(&setup, "src/Lib", cx);

    toggle(&setup, app, cx);
    let core = entry_id(&setup, "src/App/Core", cx);
    toggle(&setup, core, cx);
    toggle(&setup, library, cx);

    let nested_file = entry_id(&setup, "src/App/Core/A.cs", cx);
    let project_direct_file = entry_id(&setup, "src/App/Program.cs", cx);
    let top_project_direct_file = entry_id(&setup, "src/Lib/B.cs", cx);

    assert_eq!(
        sticky_parent_ids(&setup.panel, nested_file, cx),
        vec![root, apps, app, core],
        "nested file should pin Solution -> Solution Folder -> Project -> Subfolder"
    );
    assert_eq!(
        sticky_parent_ids(&setup.panel, project_direct_file, cx),
        vec![root, apps, app],
        "file directly under a project in a solution folder should pin Solution -> Folder -> Project"
    );
    assert_eq!(
        sticky_parent_ids(&setup.panel, top_project_direct_file, cx),
        vec![root, library],
        "file directly under a top-level project should pin Solution -> Project"
    );
    assert_eq!(
        sticky_parent_ids(&setup.panel, readme, cx),
        vec![root, solution_items],
        "solution item should pin Solution -> Solution Items folder"
    );
    assert_eq!(
        sticky_parent_ids(&setup.panel, root, cx),
        Vec::<ProjectEntryId>::new(),
        "solution root has no sticky parents"
    );
}

#[gpui::test]
async fn clicking_sticky_project_row_scrolls_without_opening_csproj(cx: &mut TestAppContext) {
    let mut app_files = serde_json::Map::new();
    app_files.insert(
        "App.csproj".into(),
        serde_json::Value::String(APP_CSPROJ.into()),
    );
    for index in 1..=40 {
        app_files.insert(
            format!("AppFile{index:02}.cs"),
            serde_json::Value::String(format!("class AppFile{index:02} {{}}")),
        );
    }
    let mut library_files = serde_json::Map::new();
    library_files.insert(
        "Lib.csproj".into(),
        serde_json::Value::String(LIB_CSPROJ.into()),
    );
    for index in 1..=45 {
        library_files.insert(
            format!("LibFile{index:02}.cs"),
            serde_json::Value::String(format!("class LibFile{index:02} {{}}")),
        );
    }
    let scrollable_tree = json!({
        "Sln.slnx": SLN,
        "README.md": "readme",
        "src": {
            "App": serde_json::Value::Object(app_files),
            "Lib": serde_json::Value::Object(library_files),
        },
    });

    let (setup, window) = open_panel(cx, &[(path!("/root"), scrollable_tree)]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    set_setting(cx, |panel| panel.sticky_scroll = Some(true));
    choose(&setup, project_files("Sln.slnx"), cx);

    let root = entry_id(&setup, "", cx);
    let app = entry_id(&setup, "src/App", cx);
    let library = entry_id(&setup, "src/Lib", cx);
    toggle(&setup, app, cx);
    toggle(&setup, library, cx);

    // Draw once so the uniform_list has measured item height and scroll bounds.
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let target_file = entry_id(&setup, "src/Lib/LibFile15.cs", cx);
    let (_, _, target_index) = setup
        .panel
        .read_with(cx, |panel, _| {
            panel.index_for_entry(target_file, setup.worktree_id)
        })
        .expect("LibFile15.cs is visible");

    setup.panel.update(cx, |panel, cx| {
        panel
            .scroll_handle
            .scroll_to_item(target_index, ScrollStrategy::Top);
        cx.notify();
    });
    cx.run_until_parked();
    // First draw applies scroll_to_item; notify so render sees offset.y < 0, then draw sticky entries.
    cx.update(|window, cx| window.draw(cx).clear(cx));
    setup.panel.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let (sticky_count, offset_before) = setup.panel.read_with(cx, |panel, _| {
        (panel.sticky_items_count, panel.scroll_handle.offset().y)
    });
    assert_eq!(
        sticky_count, 2,
        "expected sticky Solution root and Lib project"
    );
    assert!(offset_before < px(0.), "panel must be scrolled down");

    let sticky_root_selector: &'static str =
        Box::leak(format!("project_panel_sticky_item_{}", root.to_usize()).into_boxed_str());
    let sticky_library_selector: &'static str =
        Box::leak(format!("project_panel_sticky_item_{}", library.to_usize()).into_boxed_str());
    assert!(
        cx.debug_bounds(sticky_root_selector).is_some(),
        "sticky Solution root should be rendered"
    );
    let sticky_library_bounds = cx
        .debug_bounds(sticky_library_selector)
        .expect("sticky Lib project header should be rendered");

    cx.simulate_click(sticky_library_bounds.center(), Modifiers::none());
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }

    assert_eq!(
        active_path(&setup, cx),
        None,
        "clicking a sticky project row must scroll instead of opening its .csproj"
    );
    assert!(
        is_expanded(&setup, library, cx),
        "clicking a sticky project row must not collapse it"
    );
    let offset_after = setup
        .panel
        .read_with(cx, |panel, _| panel.scroll_handle.offset().y);
    assert!(
        offset_after > offset_before,
        "clicking sticky Lib should scroll back up toward Lib (before={offset_before:?}, after={offset_after:?})"
    );
    assert!(
        offset_after < px(0.),
        "scrolling to Lib should stay below the expanded App project (after={offset_after:?})"
    );
}

#[gpui::test]
async fn stock_file_explorer_sticky_parent_chain_unchanged(cx: &mut TestAppContext) {
    {
        let (setup, window) = open_panel(
            cx,
            &[(
                path!("/plain"),
                json!({
                    "a": {
                        "b": {
                            "c": { "file.txt": "hello" }
                        },
                        "sibling.txt": "world"
                    }
                }),
            )],
        )
        .await;
        let cx = &mut VisualTestContext::from_window(window, cx);

        let root = entry_id(&setup, "", cx);
        let dir_a = entry_id(&setup, "a", cx);
        toggle(&setup, dir_a, cx);
        let dir_b = entry_id(&setup, "a/b", cx);
        toggle(&setup, dir_b, cx);
        let dir_c = entry_id(&setup, "a/b/c", cx);
        toggle(&setup, dir_c, cx);

        let deep_file = entry_id(&setup, "a/b/c/file.txt", cx);
        let sibling_file = entry_id(&setup, "a/sibling.txt", cx);

        assert_eq!(
            sticky_parent_ids(&setup.panel, deep_file, cx),
            vec![root, dir_a, dir_b, dir_c]
        );
        assert_eq!(
            sticky_parent_ids(&setup.panel, sibling_file, cx),
            vec![root, dir_a]
        );
        assert_eq!(
            sticky_parent_ids(&setup.panel, root, cx),
            Vec::<ProjectEntryId>::new()
        );
    }

    // A workspace with a .slnx file in stock File Explorer mode also keeps filesystem ancestors.
    {
        let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
        let cx = &mut VisualTestContext::from_window(window, cx);
        let root = entry_id(&setup, "", cx);
        let src = entry_id(&setup, "src", cx);
        toggle(&setup, src, cx);
        let app = entry_id(&setup, "src/App", cx);
        toggle(&setup, app, cx);
        let core = entry_id(&setup, "src/App/Core", cx);
        toggle(&setup, core, cx);
        let nested_file = entry_id(&setup, "src/App/Core/A.cs", cx);

        assert_eq!(
            sticky_parent_ids(&setup.panel, nested_file, cx),
            vec![root, src, app, core]
        );
    }
}

#[gpui::test]
async fn multi_root_sticky_parents_for_solution_and_stock_roots(cx: &mut TestAppContext) {
    let plain_tree = json!({
        "x": {
            "y": { "z.txt": "z" }
        },
        "top.txt": "top"
    });

    for solution_first in [false, true] {
        let roots = if solution_first {
            vec![
                (path!("/root"), solution_tree()),
                (path!("/other"), plain_tree.clone()),
            ]
        } else {
            vec![
                (path!("/other"), plain_tree.clone()),
                (path!("/root"), solution_tree()),
            ]
        };

        let (setup, window) = open_panel(cx, &roots).await;
        let cx = &mut VisualTestContext::from_window(window, cx);

        let solution_worktree_id = worktree_id_by_name(&setup.panel, "root", cx);
        let stock_worktree_id = worktree_id_by_name(&setup.panel, "other", cx);

        setup.panel.update_in(cx, |panel, window, cx| {
            panel.set_solution_choice(solution_worktree_id, project_files("Sln.slnx"), window, cx)
        });
        cx.run_until_parked();

        // Expand nested folders in the stock root.
        let other_root = worktree_entry_id(&setup.panel, stock_worktree_id, "", cx);
        let dir_x = worktree_entry_id(&setup.panel, stock_worktree_id, "x", cx);
        toggle(&setup, dir_x, cx);
        let dir_y = worktree_entry_id(&setup.panel, stock_worktree_id, "x/y", cx);
        toggle(&setup, dir_y, cx);
        let stock_file = worktree_entry_id(&setup.panel, stock_worktree_id, "x/y/z.txt", cx);

        // Expand nested projects and folders in the solution root.
        let solution_root = worktree_entry_id(&setup.panel, solution_worktree_id, "", cx);
        let apps = row_id(&setup.panel, "Apps", cx);
        let app = worktree_entry_id(&setup.panel, solution_worktree_id, "src/App", cx);
        toggle(&setup, app, cx);
        let core = worktree_entry_id(&setup.panel, solution_worktree_id, "src/App/Core", cx);
        toggle(&setup, core, cx);
        let nested_cs =
            worktree_entry_id(&setup.panel, solution_worktree_id, "src/App/Core/A.cs", cx);
        let library = worktree_entry_id(&setup.panel, solution_worktree_id, "src/Lib", cx);
        toggle(&setup, library, cx);
        let library_cs = worktree_entry_id(&setup.panel, solution_worktree_id, "src/Lib/B.cs", cx);

        assert_eq!(
            sticky_parent_ids(&setup.panel, stock_file, cx),
            vec![other_root, dir_x, dir_y],
            "stock root sticky parents failed (solution_first={solution_first})"
        );
        assert_eq!(
            sticky_parent_ids(&setup.panel, nested_cs, cx),
            vec![solution_root, apps, app, core],
            "solution root nested sticky parents failed (solution_first={solution_first})"
        );
        assert_eq!(
            sticky_parent_ids(&setup.panel, library_cs, cx),
            vec![solution_root, library],
            "solution root direct project sticky parents failed (solution_first={solution_first})"
        );
    }
}

// Dependencies node. Every fixture below is synthetic; the versions are the ones of
// vs-core-api-dotnet11's Directory.Packages.props (Serilog, Dapper).
const DEPS_SLN: &str = r#"<Solution>
  <Project Path="src/Web/Web.csproj" />
  <Project Path="src/Core/Core.csproj" />
  <Project Path="src/Bare/Bare.csproj" />
</Solution>"#;
const DEPS_PROPS: &str = r#"<Project>
  <PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>
  <ItemGroup>
    <PackageVersion Include="Serilog" Version="4.4.0" />
    <PackageVersion Include="Dapper" Version="2.1.89" />
  </ItemGroup>
</Project>"#;
const WEB_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Serilog" />
    <PackageReference Include="Dapper" VersionOverride="2.0.0" />
    <ProjectReference Include="..\Core\Core.csproj" />
  </ItemGroup>
</Project>"#;
const CORE_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="Serilog" /></ItemGroup>
</Project>"#;

fn deps_tree() -> serde_json::Value {
    json!({
        "Deps.slnx": DEPS_SLN,
        "Directory.Packages.props": DEPS_PROPS,
        "src": {
            "Web": { "Web.csproj": WEB_CSPROJ, "Program.cs": "class Program {}" },
            "Core": { "Core.csproj": CORE_CSPROJ },
            "Bare": { "Bare.csproj": APP_CSPROJ },
        },
    })
}

fn is_dependency(details: &EntryDetails, want: impl Fn(&DependencyRow) -> bool) -> bool {
    matches!(
        details.solution.as_ref().map(|row| &row.role),
        Some(RowRole::Dependency(row)) if want(row)
    )
}

fn dependency_id(
    setup: &Setup,
    label: &str,
    want: impl Fn(&DependencyRow) -> bool,
    cx: &mut VisualTestContext,
) -> ProjectEntryId {
    all_details(&setup.panel, cx)
        .into_iter()
        .find(|(_, details)| details.filename == label && is_dependency(details, &want))
        .map(|(id, _)| id)
        .unwrap_or_else(|| panic!("no dependency row {label}"))
}

/// The panel in solution mode on the dependencies tree, everything collapsed.
async fn open_deps_panel(cx: &mut TestAppContext) -> (Setup, AnyWindowHandle) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), deps_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Deps.slnx"), cx);
    (setup, window)
}

#[gpui::test]
async fn dependencies_are_the_first_child_of_a_project_with_any_and_are_collapsed(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    for path in ["src/Web", "src/Bare", "src/Core"] {
        let id = entry_id(&setup, path, cx);
        toggle(&setup, id, cx);
    }

    assert_eq!(
        rows(&setup.panel, cx),
        [
            "v Deps  root",
            "    v Bare",
            "    v Core <== selected",
            "        > Dependencies",
            "    v Web",
            "        > Dependencies",
            "          Program.cs",
        ]
        .map(String::from),
        "Bare has neither packages nor references, so it has no node"
    );
}

#[gpui::test]
async fn expanding_dependencies_lists_packages_with_central_versions_and_projects_by_name(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    let dependencies = dependency_id(
        &setup,
        "Dependencies",
        |row| matches!(row, DependencyRow::Dependencies { .. }),
        cx,
    );
    toggle(&setup, dependencies, cx);
    assert_eq!(
        rows(&setup.panel, cx)[1..],
        [
            "    > Bare",
            "    > Core",
            "    v Web",
            "        v Dependencies <== selected",
            "            > Packages",
            "            > Projects",
            "          Program.cs",
        ]
        .map(String::from)
    );

    for label in ["Packages", "Projects"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        toggle(&setup, id, cx);
    }

    assert_eq!(
        rows(&setup.panel, cx)[4..],
        [
            "        v Dependencies",
            "            v Packages",
            "                  Dapper",
            "                  Serilog",
            "            v Projects <== selected",
            "                  Core",
            "          Program.cs",
        ]
        .map(String::from)
    );
    let version_of = |label: &str, cx: &mut VisualTestContext| {
        let id = dependency_id(
            &setup,
            label,
            |row| matches!(row, DependencyRow::Package { .. }),
            cx,
        );
        all_details(&setup.panel, cx)
            .into_iter()
            .find(|(candidate, _)| *candidate == id)
            .and_then(|(_, details)| match details.solution?.role {
                RowRole::Dependency(DependencyRow::Package {
                    version, project, ..
                }) => Some((version.map(|version| version.to_string()), project)),
                _ => None,
            })
            .expect("a package row")
    };
    let project = PathBuf::from(path!("/root/src/Web/Web.csproj"));
    assert_eq!(
        version_of("Serilog", cx),
        (Some("4.4.0".to_string()), project.clone()),
        "the version comes from Directory.Packages.props"
    );
    assert_eq!(
        version_of("Dapper", cx),
        (Some("2.0.0".to_string()), project),
        "VersionOverride wins over the central version"
    );
    let reference = dependency_id(
        &setup,
        "Core",
        |row| matches!(row, DependencyRow::ProjectReference { .. }),
        cx,
    );
    let details = all_details(&setup.panel, cx);
    let (_, reference_details) = details
        .iter()
        .find(|(id, _)| *id == reference)
        .expect("the reference row");
    assert_eq!(
        reference_details
            .solution
            .as_ref()
            .map(|row| row.role.clone()),
        Some(RowRole::Dependency(DependencyRow::ProjectReference {
            project_file: PathBuf::from(path!("/root/src/Core/Core.csproj")),
        }))
    );
}

#[gpui::test]
async fn the_dependency_rows_are_indented_one_step_per_level_and_pin_their_parents(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    for label in ["Dependencies", "Packages", "Projects"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        toggle(&setup, id, cx);
    }

    assert_children_one_indent_step_right(
        &setup,
        &[
            ("Web", &["Dependencies", "Program.cs"]),
            ("Dependencies", &["Packages", "Projects"]),
            ("Packages", &["Serilog", "Dapper"]),
        ],
        "dependencies",
        cx,
    );
    let root = entry_id(&setup, "", cx);
    let dependencies = dependency_id(&setup, "Dependencies", |_| true, cx);
    let packages = dependency_id(&setup, "Packages", |_| true, cx);
    let serilog = dependency_id(&setup, "Serilog", |_| true, cx);
    assert_eq!(
        sticky_parent_ids(&setup.panel, serilog, cx),
        vec![root, web, dependencies, packages]
    );
}

#[gpui::test]
async fn the_dependencies_follow_the_files_mode_and_the_csproj_and_props_files(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let core = entry_id(&setup, "src/Core", cx);
    toggle(&setup, core, cx);
    choose(&setup, all_files("Deps.slnx"), cx);
    let dependencies = dependency_id(
        &setup,
        "Dependencies",
        |row| matches!(row, DependencyRow::Dependencies { .. }),
        cx,
    );
    toggle(&setup, dependencies, cx);
    let packages = dependency_id(&setup, "Packages", |_| true, cx);
    toggle(&setup, packages, cx);
    assert_eq!(
        rows(&setup.panel, cx)[1..],
        [
            "    > Bare",
            "    v Core",
            "        v Dependencies",
            "            v Packages <== selected",
            "                  Serilog",
            "          Core.csproj (muted)",
            "    > Web",
        ]
        .map(String::from),
        "show all files keeps the node and lists the csproj after it"
    );

    setup
        .fs
        .insert_file(
            path!("/root/src/Core/Core.csproj"),
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Serilog" />
    <PackageReference Include="Dapper" />
  </ItemGroup>
</Project>"#
                .as_bytes()
                .to_vec(),
        )
        .await;
    cx.run_until_parked();
    assert!(
        rows(&setup.panel, cx).contains(&"                  Dapper".to_string()),
        "a csproj edit refreshes the packages: {:#?}",
        rows(&setup.panel, cx)
    );

    setup
        .fs
        .insert_file(
            path!("/root/Directory.Packages.props"),
            DEPS_PROPS.replace("4.4.0", "4.5.0").into_bytes(),
        )
        .await;
    cx.run_until_parked();
    let serilog = dependency_id(&setup, "Serilog", |_| true, cx);
    let version = all_details(&setup.panel, cx)
        .into_iter()
        .find(|(id, _)| *id == serilog)
        .and_then(|(_, details)| match details.solution?.role {
            RowRole::Dependency(DependencyRow::Package { version, .. }) => version,
            _ => None,
        });
    assert_eq!(
        version.as_deref(),
        Some("4.5.0"),
        "a props edit refreshes the versions"
    );
}

#[gpui::test]
async fn the_dependencies_node_goes_when_the_last_package_is_removed(cx: &mut TestAppContext) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let core = entry_id(&setup, "src/Core", cx);
    toggle(&setup, core, cx);
    assert!(rows(&setup.panel, cx).contains(&"        > Dependencies".to_string()));

    setup
        .fs
        .insert_file(
            path!("/root/src/Core/Core.csproj"),
            APP_CSPROJ.as_bytes().to_vec(),
        )
        .await;
    cx.run_until_parked();

    assert!(
        !rows(&setup.panel, cx)
            .iter()
            .any(|row| row.contains("Dependencies") && row.starts_with("        ")),
        "{:#?}",
        rows(&setup.panel, cx)
    );
}

#[gpui::test]
async fn clicking_a_reference_opens_its_csproj_and_a_package_opens_the_nuget_page(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    for label in ["Dependencies", "Packages", "Projects"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        toggle(&setup, id, cx);
    }
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(
        Vec::<dotnet_ui::ManageNugetPackages>::new(),
    ));
    setup.workspace.update(cx, |workspace, cx| {
        workspace.register_action({
            let recorded = recorded.clone();
            move |_, action: &dotnet_ui::ManageNugetPackages, _, _| {
                recorded.borrow_mut().push(action.clone())
            }
        });
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let reference = dependency_id(
        &setup,
        "Core",
        |row| matches!(row, DependencyRow::ProjectReference { .. }),
        cx,
    );
    click_label(&setup, reference, 1, cx);
    assert_eq!(
        active_path(&setup, cx).as_deref(),
        Some("src/Core/Core.csproj")
    );
    assert!(recorded.borrow().is_empty());

    let serilog = dependency_id(&setup, "Serilog", |_| true, cx);
    click_label(&setup, serilog, 1, cx);
    assert_eq!(
        *recorded.borrow(),
        vec![dotnet_ui::ManageNugetPackages {
            project: Some(PathBuf::from(path!("/root/src/Web/Web.csproj"))),
            package: Some("Serilog".to_string()),
        }]
    );
    assert_eq!(selection(&setup, cx), Some(serilog));
}

#[gpui::test]
async fn the_dependencies_and_packages_menus_manage_packages_and_the_rest_have_none(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    for label in ["Dependencies", "Packages", "Projects"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        toggle(&setup, id, cx);
    }
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(
        Vec::<dotnet_ui::ManageNugetPackages>::new(),
    ));
    setup.workspace.update(cx, |workspace, cx| {
        workspace.register_action({
            let recorded = recorded.clone();
            move |_, action: &dotnet_ui::ManageNugetPackages, _, _| {
                recorded.borrow_mut().push(action.clone())
            }
        });
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    for label in ["Dependencies", "Packages"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        deploy(&setup, id, cx);
        assert_eq!(selectable_entries(&setup, cx), 1, "{label}");
        press(&setup, 0, cx);
    }
    let project = Some(PathBuf::from(path!("/root/src/Web/Web.csproj")));
    assert_eq!(
        *recorded.borrow(),
        vec![
            dotnet_ui::ManageNugetPackages {
                project: project.clone(),
                package: None,
            },
            dotnet_ui::ManageNugetPackages {
                project,
                package: None,
            },
        ]
    );

    for (label, want) in [
        (
            "Projects",
            (|row: &DependencyRow| matches!(row, DependencyRow::Projects))
                as fn(&DependencyRow) -> bool,
        ),
        ("Serilog", |row| {
            matches!(row, DependencyRow::Package { .. })
        }),
        ("Core", |row| {
            matches!(row, DependencyRow::ProjectReference { .. })
        }),
    ] {
        let id = dependency_id(&setup, label, want, cx);
        deploy(&setup, id, cx);
        assert!(
            setup
                .panel
                .read_with(cx, |panel, _| panel.context_menu.is_none()),
            "{label} has no menu"
        );
    }
}

#[gpui::test]
async fn the_folder_and_root_menus_ask_for_a_new_solution_folder(cx: &mut TestAppContext) {
    let (setup, window) = open_panel(cx, &[(path!("/root"), solution_tree())]).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Sln.slnx"), cx);
    let has_modal = |cx: &mut VisualTestContext| {
        setup.workspace.update_in(cx, |workspace, window, cx| {
            workspace.has_active_modal(window, cx)
        })
    };

    let folder = row_id(&setup.panel, "Apps", cx);
    deploy(&setup, folder, cx);
    assert!(!has_modal(cx));
    press(&setup, 5, cx);
    assert!(has_modal(cx), "New Solution Folder asks for the name");
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    assert!(!has_modal(cx));

    let root = entry_id(&setup, "", cx);
    deploy(&setup, root, cx);
    press(&setup, 7, cx);
    assert!(has_modal(cx), "the root row offers it too");
}

// A project outside the opened folder. Every fixture is synthetic.
const OUTSIDE_SLN: &str = r#"<Solution>
  <Project Path="App/App.csproj" />
  <Project Path="../ext/Out/Out.csproj" />
  <Project Path="../ext/Nothing/Nothing.csproj" />
</Solution>"#;
const OUTSIDE_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Serilog" Version="[4.4.0]" />
    <ProjectReference Include="..\Lib\Lib.csproj" />
  </ItemGroup>
</Project>"#;

async fn open_outside_panel(cx: &mut TestAppContext) -> (Setup, AnyWindowHandle) {
    let (setup, window) = open_panel(
        cx,
        &[(
            path!("/work/t1"),
            json!({
                "Out.slnx": OUTSIDE_SLN,
                "App": { "App.csproj": APP_CSPROJ },
            }),
        )],
    )
    .await;
    setup
        .fs
        .insert_tree(
            path!("/work/ext"),
            json!({ "Out": { "Out.csproj": OUTSIDE_CSPROJ, "Hidden.cs": "class Hidden {}" } }),
        )
        .await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    choose(&setup, project_files("Out.slnx"), cx);
    (setup, window)
}

#[gpui::test]
async fn a_project_outside_the_folder_that_exists_is_a_project_row_with_dependencies_only(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_outside_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    let details = all_details(&setup.panel, cx);
    let state_of = |label: &str| {
        details
            .iter()
            .find(|(_, details)| details.filename == label)
            .and_then(|(_, details)| details.solution.as_ref())
            .map(|row| (row.state, row.expandable))
    };
    assert_eq!(state_of("Out"), Some((RowState::Outside, true)));
    assert_eq!(
        state_of("Nothing"),
        Some((RowState::Missing, false)),
        "a file that is not on disk stays missing"
    );

    let out = row_id(&setup.panel, "Out", cx);
    toggle(&setup, out, cx);
    let labels: Vec<String> = rows(&setup.panel, cx);
    assert!(
        labels.iter().any(|row| row.trim() == "> Dependencies"),
        "{labels:?}"
    );
    assert!(
        !labels.iter().any(|row| row.contains("Hidden.cs")),
        "the directory of the project is not in the worktree: {labels:?}"
    );
    let dependencies = dependency_id(&setup, "Dependencies", |_| true, cx);
    toggle(&setup, dependencies, cx);
    let packages = dependency_id(&setup, "Packages", |_| true, cx);
    toggle(&setup, packages, cx);
    dependency_id(&setup, "Serilog", |_| true, cx);
}

#[gpui::test]
async fn an_outside_project_row_has_the_virtual_project_menu_and_a_normalised_tooltip(
    cx: &mut TestAppContext,
) {
    let (setup, window) = open_outside_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);

    assert_eq!(
        tooltip_of(&setup, "Out", cx).as_deref(),
        Some(concat!(
            path!("/work/ext/Out/Out.csproj"),
            "\n(outside this folder)"
        ))
    );

    let out = row_id(&setup.panel, "Out", cx);
    deploy(&setup, out, cx);
    // Build, Rebuild, Clean, Restore, Manage NuGet Packages, Open Project File, Reveal in
    // Finder, Copy Path.
    assert_eq!(selectable_entries(&setup, cx), 8);
    press(&setup, 7, cx);
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some(path!("/work/ext/Out/Out.csproj")));
}

#[gpui::test]
async fn the_build_entries_of_an_outside_project_name_the_normalised_file(cx: &mut TestAppContext) {
    let (setup, window) = open_outside_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let recorded = record_build_actions(&setup, cx);

    let out = row_id(&setup.panel, "Out", cx);
    deploy(&setup, out, cx);
    press(&setup, 0, cx);

    assert_eq!(
        *recorded.borrow(),
        vec![build_action(
            dotnet_ui::BuildAction::Build,
            dotnet_ui::BuildTarget::Project(PathBuf::from(path!("/work/ext/Out/Out.csproj")))
        )]
    );
}

#[gpui::test]
async fn enter_on_a_reference_or_package_row_does_what_a_click_does(cx: &mut TestAppContext) {
    let (setup, window) = open_deps_panel(cx).await;
    let cx = &mut VisualTestContext::from_window(window, cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    for label in ["Dependencies", "Packages", "Projects"] {
        let id = dependency_id(&setup, label, |_| true, cx);
        toggle(&setup, id, cx);
    }
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(
        Vec::<dotnet_ui::ManageNugetPackages>::new(),
    ));
    setup.workspace.update(cx, |workspace, cx| {
        workspace.register_action({
            let recorded = recorded.clone();
            move |_, action: &dotnet_ui::ManageNugetPackages, _, _| {
                recorded.borrow_mut().push(action.clone())
            }
        });
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let worktree_id = setup.worktree_id;
    let select_and_press = |id: ProjectEntryId, cx: &mut VisualTestContext| {
        setup.panel.update_in(cx, |panel, window, cx| {
            panel.selection = Some(SelectedEntry {
                worktree_id,
                entry_id: id,
            });
            panel.rename(&Rename, window, cx);
        });
        cx.run_until_parked();
    };

    let reference = dependency_id(
        &setup,
        "Core",
        |row| matches!(row, DependencyRow::ProjectReference { .. }),
        cx,
    );
    select_and_press(reference, cx);
    assert_eq!(
        active_path(&setup, cx).as_deref(),
        Some("src/Core/Core.csproj")
    );
    assert!(recorded.borrow().is_empty());

    let serilog = dependency_id(&setup, "Serilog", |_| true, cx);
    select_and_press(serilog, cx);
    assert_eq!(
        recorded
            .borrow()
            .iter()
            .map(|action| action.project.clone())
            .collect::<Vec<_>>(),
        vec![Some(PathBuf::from(path!("/root/src/Web/Web.csproj")))]
    );

    let before = recorded.borrow().len();
    setup.panel.update_in(cx, |panel, window, cx| {
        panel.open(&Open, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        recorded.borrow().len(),
        before + 1,
        "Open (Space) on the selected package does the same"
    );
}

const WIDTH_SLN: &str = r#"<Solution><Project Path="src/Web/Web.csproj" /></Solution>"#;
const WIDTH_CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" Version="12.0.1" />
    <PackageReference Include="Microsoft.Extensions.DependencyInjection.Abstractions" Version="11.0.0" />
  </ItemGroup>
</Project>"#;

/// (id width, id to version gap, version width, row right edge minus version right edge) of a
/// package row with the panel `panel_width` wide.
async fn package_row_geometry(
    cx: &mut TestAppContext,
    panel_width: Pixels,
    package: &'static str,
) -> (Pixels, Pixels, Pixels, Pixels) {
    let tree = json!({
        "Width.slnx": WIDTH_SLN,
        "src": { "Web": { "Web.csproj": WIDTH_CSPROJ,  } },
    });
    let (setup, window) = open_panel(cx, &[(path!("/root"), tree)]).await;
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
    choose(&setup, project_files("Width.slnx"), cx);
    let web = entry_id(&setup, "src/Web", cx);
    toggle(&setup, web, cx);
    for (label, want) in [
        (
            "Dependencies",
            (|row: &DependencyRow| matches!(row, DependencyRow::Dependencies { .. }))
                as fn(&DependencyRow) -> bool,
        ),
        ("Packages", |row| {
            matches!(row, DependencyRow::Packages { .. })
        }),
    ] {
        let id = dependency_id(&setup, label, want, cx);
        toggle(&setup, id, cx);
    }
    let row_id = dependency_id(
        &setup,
        package,
        |row| matches!(row, DependencyRow::Package { .. }),
        cx,
    );
    let (row, _) = row_geometry(&setup, row_id, cx);
    let id_selector: &'static str =
        Box::leak(format!("package-label-id-{package}").into_boxed_str());
    let version_selector: &'static str =
        Box::leak(format!("package-label-version-{package}").into_boxed_str());
    let id_bounds = cx.debug_bounds(id_selector).expect("the id is drawn");
    let version_bounds = cx
        .debug_bounds(version_selector)
        .expect("the version is drawn");
    (
        id_bounds.size.width,
        version_bounds.left() - id_bounds.right(),
        version_bounds.size.width,
        row.right() - version_bounds.right(),
    )
}

#[gpui::test]
async fn a_package_id_takes_the_room_there_is_and_the_version_follows_it(cx: &mut TestAppContext) {
    for package in [
        "Newtonsoft.Json",
        "Microsoft.Extensions.DependencyInjection.Abstractions",
    ] {
        let (natural_id, _, version, _) = package_row_geometry(cx, px(1600.), package).await;
        assert!(natural_id > px(40.) && version > px(20.), "{package}");

        for panel_width in [px(400.), px(300.), px(240.), px(200.)] {
            let (id, gap, narrow_version, slack) =
                package_row_geometry(cx, panel_width, package).await;
            let cut = natural_id - id > px(0.5);
            assert!(
                (narrow_version - version).abs() < px(0.5),
                "{package} at {panel_width:?}: the version never shrinks: {narrow_version:?}"
            );
            assert!(
                gap >= px(0.) && gap < px(12.),
                "{package} at {panel_width:?}: the version follows the id: gap {gap:?}"
            );
            assert!(
                slack >= px(-0.5),
                "{package} at {panel_width:?}: the version stays inside the row: {slack:?}"
            );
            if cut {
                assert!(
                    slack < px(8.),
                    "{package} at {panel_width:?}: the id is cut while {slack:?} of the row is free"
                );
            } else {
                assert!(
                    (id - natural_id).abs() < px(0.5),
                    "{package} at {panel_width:?}: {id:?} of {natural_id:?}"
                );
            }
        }
    }
}
