// Panel behaviour of the solution view on the production wiring: the real `ProjectPanel`, the
// real `SolutionView`, a `FakeFs` worktree. Every fixture in this file is synthetic.
use super::*;
use dotnet_ui::ProjectFilesMode;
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

const SOLUTION_ROWS: [&str; 6] = [
    "v Sln  root",
    "    v Apps",
    "        > App",
    "    v Solution Items",
    "          README.md",
    "    > Lib",
];

fn default_solution_rows() -> Vec<&'static str> {
    let mut expected = SOLUTION_ROWS.to_vec();
    expected.push("    > Gone (missing)");
    expected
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
            "    > Lib",
            "    > Gone (missing)",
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
async fn arrow_toggles_and_label_opens_the_project_file(cx: &mut TestAppContext) {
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

        assert_eq!(
            active_path(&setup, cx).as_deref(),
            Some("src/App/App.csproj"),
            "auto_reveal {auto_reveal}"
        );
        assert!(
            !is_expanded(&setup, app_directory, cx),
            "the label click leaves the project collapsed (auto_reveal {auto_reveal})"
        );
        assert_eq!(selection(&setup, cx), Some(app));
        assert_eq!(marked(&setup, cx), [app]);
        assert_eq!(
            rows(&setup.panel, cx)[..3],
            ["v Sln  root", "    v Apps", "        > App <== selected",]
        );

        // Already expanded: the click keeps it expanded.
        click_arrow(&setup, app, cx);
        click_label(&setup, app, 1, cx);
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
        act!(|p, w, c| p.deploy_context_menu(
            ContextMenuPlacement::AtMouse(point(px(10.), px(10.))),
            virtual_id,
            w,
            c
        ));
        setup.panel.read_with(cx, |panel, _| {
            assert!(panel.context_menu.is_none(), "a virtual row has no menu")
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
        after_slnx.last().map(String::as_str),
        Some("    > App"),
        "{after_slnx:#?}"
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
            "    > Lib",
            "    > Gone (missing)",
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
                "    v Lib",
                "          B.cs",
                "    > Gone (missing)",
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
