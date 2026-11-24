use std::{path::PathBuf, sync::Arc};

use dotnet::CSharpTemplateKind;
use editor::Editor;
use fs::{FakeFs, Fs as _};
use gpui::{Action, Entity, TestAppContext, VisualTestContext};
use picker::Picker;
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, OpenOptions, Workspace};

use crate::new_type::{NewClass, NewInterface, NewTypePickerDelegate};

struct NewTypeHarness {
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
}

async fn setup_workspace(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
) -> (NewTypeHarness, &mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        crate::new_type::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), tree).await;
    let project = Project::test(fs.clone(), [std::path::Path::new(path!("/root"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (NewTypeHarness { workspace, fs }, cx)
}

async fn open_file_in_workspace(
    harness: &NewTypeHarness,
    abs_path: &str,
    cx: &mut VisualTestContext,
) {
    let task = harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_abs_path(PathBuf::from(abs_path), OpenOptions::default(), window, cx)
    });
    let _ = task.await.expect("open existing workspace file");
    cx.run_until_parked();
}

fn open_modal_via<A: Action>(
    harness: &NewTypeHarness,
    action: A,
    cx: &mut VisualTestContext,
) -> Entity<Picker<NewTypePickerDelegate>> {
    cx.dispatch_action(action);
    cx.run_until_parked();
    harness
        .workspace
        .update(cx, |workspace, cx| {
            workspace.active_modal::<Picker<NewTypePickerDelegate>>(cx)
        })
        .expect("NewType modal should be open")
}

fn active_editor_cursor_and_path(
    harness: &NewTypeHarness,
    cx: &mut VisualTestContext,
) -> Option<(PathBuf, u32, u32)> {
    harness.workspace.update_in(cx, |workspace, _, cx| {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let path = editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()?
            .read(cx)
            .file()?
            .as_local()?
            .abs_path(cx);
        let point = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor.selections.newest::<text::Point>(&snapshot).head()
        });
        Some((path, point.row, point.column))
    })
}

#[gpui::test]
async fn new_class_creates_file_with_csproj_root_namespace_and_positions_cursor(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Services": {
                    "Existing.cs": "namespace Acme.Billing.Services;\n\npublic class Existing\n{\n}\n"
                }
            }
        }),
    )
    .await;

    open_file_in_workspace(&harness, path!("/root/Billing/Services/Existing.cs"), cx).await;

    let picker = open_modal_via(&harness, NewClass, cx);
    picker.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.delegate.selected_kind(), CSharpTemplateKind::Class);
        picker.set_query("OrderService", window, cx);
    });
    cx.run_until_parked();

    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let modal_still_open = harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<Picker<NewTypePickerDelegate>>(cx)
            .is_some()
    });
    assert!(!modal_still_open);

    let expected_path = PathBuf::from(path!("/root/Billing/Services/OrderService.cs"));
    let created = harness
        .fs
        .load(&expected_path)
        .await
        .expect("OrderService.cs created");
    assert_eq!(
        created,
        "namespace Acme.Billing.Services;\n\npublic class OrderService\n{\n    \n}\n"
    );

    assert_eq!(
        active_editor_cursor_and_path(&harness, cx),
        Some((expected_path, 4, 4))
    );
}

#[gpui::test]
async fn new_interface_supports_nested_subdirectories_and_block_scoped_editorconfig(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            ".editorconfig": "root = true\n\n[*.cs]\ncsharp_style_namespace_declarations = block_scoped:warning\n",
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Services": {
                    "Existing.cs": "namespace Acme.Billing.Services;\n\npublic class Existing\n{\n}\n"
                }
            }
        }),
    )
    .await;

    open_file_in_workspace(&harness, path!("/root/Billing/Services/Existing.cs"), cx).await;

    let picker = open_modal_via(&harness, NewInterface, cx);
    picker.update_in(cx, |picker, window, cx| {
        assert_eq!(
            picker.delegate.selected_kind(),
            CSharpTemplateKind::Interface
        );
        picker.set_query("Contracts/IOrderRepository", window, cx);
    });
    cx.run_until_parked();

    picker.read_with(cx, |picker, _| {
        assert_eq!(
            picker.delegate.selected_kind(),
            CSharpTemplateKind::Interface
        );
    });

    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let expected_path = PathBuf::from(path!(
        "/root/Billing/Services/Contracts/IOrderRepository.cs"
    ));
    let created = harness
        .fs
        .load(&expected_path)
        .await
        .expect("Contracts/IOrderRepository.cs created");
    assert_eq!(
        created,
        "namespace Acme.Billing.Services.Contracts\n{\n    public interface IOrderRepository\n    {\n        \n    }\n}\n"
    );

    assert_eq!(
        active_editor_cursor_and_path(&harness, cx),
        Some((expected_path, 4, 8))
    );
}

#[gpui::test]
async fn new_type_refuses_overwrite_and_invalid_name(cx: &mut TestAppContext) {
    let original_content =
        "namespace Acme.Billing;\n\npublic class Existing\n{\n    // untouched\n}\n";
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Existing.cs": original_content
            }
        }),
    )
    .await;

    open_file_in_workspace(&harness, path!("/root/Billing/Existing.cs"), cx).await;

    let picker = open_modal_via(&harness, NewClass, cx);
    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("123Bad", window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    picker.read_with(cx, |picker, _| {
        assert!(
            picker
                .delegate
                .footer_error()
                .is_some_and(|message| message.contains("Invalid C# identifier"))
        );
    });
    assert!(harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<Picker<NewTypePickerDelegate>>(cx)
            .is_some()
    }));

    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("Existing", window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    picker.read_with(cx, |picker, _| {
        assert_eq!(
            picker.delegate.footer_error(),
            Some("File already exists: Existing.cs")
        );
    });
    assert!(harness.workspace.update(cx, |workspace, cx| {
        workspace
            .active_modal::<Picker<NewTypePickerDelegate>>(cx)
            .is_some()
    }));

    let current_content = harness
        .fs
        .load(std::path::Path::new(path!("/root/Billing/Existing.cs")))
        .await
        .expect("Existing.cs still present");
    assert_eq!(current_content, original_content);
}

#[gpui::test]
async fn new_type_uses_active_worktree_over_open_editor_from_other_solution(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Billing.slnx": "<Solution><Project Path=\"Billing/Billing.csproj\" /></Solution>",
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Existing.cs": "namespace Acme.Billing;\n\npublic class Existing {}\n"
            }
        }),
    )
    .await;

    harness
        .fs
        .insert_tree(
            path!("/second"),
            json!({
                "Catalog.slnx": "<Solution><Project Path=\"Catalog.csproj\" /></Solution>",
                "Catalog.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Catalog</RootNamespace></PropertyGroup></Project>",
                "Product.cs": "namespace Acme.Catalog;\n\npublic class Product {}\n"
            }),
        )
        .await;
    let project = harness
        .workspace
        .read_with(cx, |workspace, _| workspace.project().clone());
    let wt2_task = project.update(cx, |project, cx| {
        project.find_or_create_worktree(std::path::Path::new(path!("/second")), true, cx)
    });
    let (wt2, _) = wt2_task.await.expect("add second worktree");
    let wt2_id = wt2.read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    // Open a file in the first worktree, then explicitly switch the top-left folder to wt2.
    open_file_in_workspace(&harness, path!("/root/Billing/Existing.cs"), cx).await;
    project.update(cx, |project, cx| {
        project.set_active_worktree(wt2_id, cx);
    });
    cx.run_until_parked();

    let picker = open_modal_via(&harness, NewClass, cx);
    picker.update_in(cx, |picker, window, cx| {
        picker.set_query("SecondModel", window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let created_path = std::path::Path::new(path!("/second/SecondModel.cs"));
    let created = harness
        .fs
        .load(created_path)
        .await
        .expect("SecondModel.cs created in active second worktree");
    assert!(
        created.contains("namespace Acme.Catalog;"),
        "expected namespace from second worktree, got:\n{created}"
    );
    assert!(
        harness
            .fs
            .load(std::path::Path::new(path!("/root/SecondModel.cs")))
            .await
            .is_err(),
        "must not create file in inactive first worktree"
    );
}
