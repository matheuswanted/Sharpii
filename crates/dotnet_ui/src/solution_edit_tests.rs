use std::path::{Path, PathBuf};

use fs::{FakeFs, Fs as _};
use gpui::{Entity, TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::solution_edit::{NewSolutionFolderModal, new_solution_folder};

async fn setup(
    cx: &mut TestAppContext,
) -> (
    std::sync::Arc<FakeFs>,
    Entity<Workspace>,
    &mut VisualTestContext,
) {
    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
    });
    fs.insert_tree(
        path!("/root"),
        json!({
            "Demo.slnx": "<Solution>\n  <Folder Name=\"/Apps/\" />\n</Solution>\n",
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (fs, workspace, cx)
}

fn create(
    workspace: &Entity<Workspace>,
    parent: Option<&str>,
    name: &str,
    cx: &mut VisualTestContext,
) -> Option<Entity<NewSolutionFolderModal>> {
    let weak_workspace = workspace.downgrade();
    let parent = parent.map(str::to_string);
    cx.update(|window, cx| {
        new_solution_folder(
            weak_workspace,
            PathBuf::from(path!("/root/Demo.slnx")),
            parent,
            window,
            cx,
        )
    });
    let modal = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<NewSolutionFolderModal>(cx)
        })
        .expect("the dialog is open");
    modal.update_in(cx, |modal, window, cx| {
        let field = modal.name.clone();
        field.update(cx, |field, cx| field.set_text(name, window, cx));
        modal.confirm(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        workspace.active_modal::<NewSolutionFolderModal>(cx)
    })
}

#[gpui::test]
async fn a_new_solution_folder_is_written_at_the_root_and_inside_a_folder(cx: &mut TestAppContext) {
    let (fs, workspace, cx) = setup(cx).await;

    assert!(create(&workspace, None, "Docs", cx).is_none());
    assert!(create(&workspace, Some("Apps"), "Web", cx).is_none());

    assert_eq!(
        fs.load(Path::new(path!("/root/Demo.slnx"))).await.unwrap(),
        "<Solution>\n  <Folder Name=\"/Apps/\" />\n  <Folder Name=\"/Docs/\" />\n  <Folder Name=\"/Apps/Web/\" />\n</Solution>\n"
    );
}

#[gpui::test]
async fn a_name_that_cannot_be_used_keeps_the_dialog_open_with_the_reason(cx: &mut TestAppContext) {
    let (fs, workspace, cx) = setup(cx).await;

    let modal = create(&workspace, None, "apps", cx).expect("the dialog stays open");

    assert_eq!(
        modal
            .read_with(cx, |modal, _| modal.error.clone())
            .as_deref(),
        Some("A folder named apps already exists here.")
    );
    assert_eq!(
        fs.load(Path::new(path!("/root/Demo.slnx"))).await.unwrap(),
        "<Solution>\n  <Folder Name=\"/Apps/\" />\n</Solution>\n"
    );
}

#[gpui::test]
async fn removing_an_empty_solution_folder_writes_the_file_without_asking(cx: &mut TestAppContext) {
    let (fs, workspace, cx) = setup(cx).await;

    let weak_workspace = workspace.downgrade();
    cx.update(|window, cx| {
        crate::solution_edit::remove_solution_folder(
            weak_workspace,
            PathBuf::from(path!("/root/Demo.slnx")),
            "Apps".to_string(),
            window,
            cx,
        )
    });
    cx.run_until_parked();

    assert!(cx.pending_prompt().is_none());
    assert_eq!(
        fs.load(Path::new(path!("/root/Demo.slnx"))).await.unwrap(),
        "<Solution>\n</Solution>\n"
    );
}

#[gpui::test]
async fn removing_a_solution_folder_with_a_project_asks_first(cx: &mut TestAppContext) {
    let (fs, workspace, cx) = setup(cx).await;
    let with_project = "<Solution>\n  <Folder Name=\"/Apps/\">\n    <Project Path=\"App/App.csproj\" />\n  </Folder>\n</Solution>\n";
    fs.atomic_write(
        PathBuf::from(path!("/root/Demo.slnx")),
        with_project.to_string(),
    )
    .await
    .unwrap();
    let remove = |cx: &mut VisualTestContext| {
        let weak_workspace = workspace.downgrade();
        cx.update(|window, cx| {
            crate::solution_edit::remove_solution_folder(
                weak_workspace,
                PathBuf::from(path!("/root/Demo.slnx")),
                "Apps".to_string(),
                window,
                cx,
            )
        });
        cx.run_until_parked();
    };

    remove(cx);
    let prompt = cx.pending_prompt().expect("a folder with a project asks");
    assert_eq!(prompt.0, "Remove Apps from the solution?");
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(
        fs.load(Path::new(path!("/root/Demo.slnx"))).await.unwrap(),
        with_project
    );

    remove(cx);
    cx.simulate_prompt_answer("Remove");
    cx.run_until_parked();
    assert_eq!(
        fs.load(Path::new(path!("/root/Demo.slnx"))).await.unwrap(),
        "<Solution>\n</Solution>\n"
    );
}
