use std::{path::PathBuf, sync::Arc};

use fs::{FakeFs, Fs as _};
use gpui::{Entity, TestAppContext, VisualTestContext};
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, OpenOptions, Workspace};

use crate::namespace_sync::{
    AdjustNamespaces, NamespaceSyncModal, TestNamespaceModals, adjust_namespaces_for_path,
    prompt_namespace_sync_after_move,
};

struct NamespaceSyncHarness {
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
}

async fn setup_workspace(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
) -> (NamespaceSyncHarness, &mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        crate::namespace_sync::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), tree).await;
    let project = Project::test(fs.clone(), [std::path::Path::new(path!("/root"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (NamespaceSyncHarness { workspace, fs }, cx)
}

fn take_last_modal(cx: &mut VisualTestContext) -> Option<Entity<NamespaceSyncModal>> {
    cx.update(|_, cx| cx.default_global::<TestNamespaceModals>().0.pop())
}

#[gpui::test]
async fn prompt_after_move_offers_keep_existing_and_update_namespaces(cx: &mut TestAppContext) {
    let original_moved = "\
using System;

namespace Acme.Billing.OldFolder
{
    public class InvoiceService
    {
    }
}
";
    let original_consumer = "\
using Acme.Billing.OldFolder;

namespace Acme.Billing.Controllers
{
    public class InvoicesController
    {
        private readonly InvoiceService _service = new();
    }
}
";

    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Services": {
                    "InvoiceService.cs": original_moved,
                },
                "Controllers": {
                    "InvoicesController.cs": original_consumer,
                }
            }
        }),
    )
    .await;

    let moved_path = PathBuf::from(path!("/root/Billing/Services/InvoiceService.cs"));
    let consumer_path = PathBuf::from(path!("/root/Billing/Controllers/InvoicesController.cs"));

    // First, choose "Keep Existing" via menu::Cancel — files must stay untouched.
    harness.workspace.update_in(cx, |_, window, cx| {
        prompt_namespace_sync_after_move(
            harness.workspace.downgrade(),
            vec![moved_path.clone()],
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let _modal = take_last_modal(cx).expect("expected NamespaceSyncModal to open");
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();

    let is_closed = harness.workspace.read_with(cx, |ws, cx| {
        ws.active_modal::<NamespaceSyncModal>(cx).is_none()
    });
    assert!(is_closed, "Keep Existing should dismiss the modal");
    assert_eq!(harness.fs.load(&moved_path).await.unwrap(), original_moved);
    assert_eq!(
        harness.fs.load(&consumer_path).await.unwrap(),
        original_consumer
    );

    // Open consumer buffer so we exercise both open-buffer edits and closed-file writes.
    let open_task = harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_abs_path(consumer_path.clone(), OpenOptions::default(), window, cx)
    });
    let _ = open_task.await.expect("open consumer file");
    cx.run_until_parked();

    // Now trigger again and confirm "Update Namespaces" via menu::Confirm.
    harness.workspace.update_in(cx, |_, window, cx| {
        prompt_namespace_sync_after_move(
            harness.workspace.downgrade(),
            vec![moved_path.clone()],
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let modal = take_last_modal(cx).expect("expected NamespaceSyncModal on second prompt");
    let _ = modal;
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let updated_moved = harness.fs.load(&moved_path).await.unwrap();
    assert!(
        updated_moved.contains("namespace Acme.Billing.Services"),
        "expected updated namespace in moved file, got:\n{updated_moved}"
    );
    let updated_consumer = harness.fs.load(&consumer_path).await.unwrap();
    assert!(
        updated_consumer.contains("using Acme.Billing.Services;"),
        "expected updated using directive in consumer file, got:\n{updated_consumer}"
    );

    // Re-running now that namespaces already match must silently do nothing.
    harness.workspace.update_in(cx, |_, window, cx| {
        prompt_namespace_sync_after_move(
            harness.workspace.downgrade(),
            vec![moved_path.clone()],
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(
        take_last_modal(cx).is_none(),
        "expected no modal when namespaces already match folder structure"
    );
}

#[gpui::test]
async fn adjust_namespaces_command_and_folder_scan_update_mismatch(cx: &mut TestAppContext) {
    let mismatched = "\
namespace Wrong.Namespace;

public class OrderModel
{
}
";
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Billing": {
                "Billing.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
                "Models": {
                    "OrderModel.cs": mismatched,
                }
            }
        }),
    )
    .await;

    let models_dir = PathBuf::from(path!("/root/Billing/Models"));
    let order_path = models_dir.join("OrderModel.cs");

    harness.workspace.update_in(cx, |_, window, cx| {
        adjust_namespaces_for_path(harness.workspace.downgrade(), models_dir, window, cx);
    });
    cx.run_until_parked();

    let _modal = take_last_modal(cx).expect("expected NamespaceSyncModal from folder scan");
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let updated = harness.fs.load(&order_path).await.unwrap();
    assert!(
        updated.contains("namespace Acme.Billing.Models;"),
        "expected file-scoped namespace update, got:\n{updated}"
    );

    // Also verify AdjustNamespaces action runs cleanly on the active editor without panicking.
    let open_task = harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_abs_path(order_path, OpenOptions::default(), window, cx)
    });
    let _ = open_task.await.expect("open OrderModel.cs");
    cx.run_until_parked();
    cx.dispatch_action(AdjustNamespaces);
    cx.run_until_parked();
    assert!(take_last_modal(cx).is_none());
}

#[gpui::test]
async fn adjust_namespaces_command_follows_active_worktree_over_other_editor(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "First": {
                "First.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.First</RootNamespace></PropertyGroup></Project>",
                "Ok.cs": "namespace Acme.First;\n\npublic class Ok {}\n"
            }
        }),
    )
    .await;

    harness
        .fs
        .insert_tree(
            path!("/second"),
            json!({
                "Second": {
                    "Second.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Second</RootNamespace></PropertyGroup></Project>",
                    "Item.cs": "namespace Wrong.Old;\n\npublic class Item {}\n"
                }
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

    // Open an already-valid file in worktree 1, then switch active worktree to worktree 2.
    let open_task = harness.workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_abs_path(
            PathBuf::from(path!("/root/First/Ok.cs")),
            OpenOptions::default(),
            window,
            cx,
        )
    });
    let _ = open_task.await.expect("open Ok.cs");
    cx.run_until_parked();

    project.update(cx, |project, cx| {
        project.set_active_worktree(wt2_id, cx);
    });
    cx.run_until_parked();

    cx.dispatch_action(AdjustNamespaces);
    cx.run_until_parked();

    let _modal = take_last_modal(cx).expect("expected NamespaceSyncModal for active worktree");
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    let updated = harness
        .fs
        .load(std::path::Path::new(path!("/second/Second/Item.cs")))
        .await
        .expect("Item.cs updated");
    assert!(
        updated.contains("namespace Acme.Second;"),
        "expected namespace updated in active second worktree, got:\n{updated}"
    );
}

#[gpui::test]
async fn moving_one_type_out_of_a_namespace_only_touches_files_that_use_it(
    cx: &mut TestAppContext,
) {
    let program = "using System;\nusing Lib.Models;\n\nvar order = new Order();\nvar customer = new Customer();\nvar line = new OrderLine();\n";
    let checkout = "using Lib.Models;\n\nnamespace Lib.Checkout;\n\npublic class Checkout\n{\n    Order order;\n    Pricing pricing;\n}\n";
    let pricing = "namespace Lib.Models;\n\npublic class Pricing\n{\n}\n";

    let (harness, cx) = setup_workspace(
        cx,
        json!({
            "Lib": {
                "Lib.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Lib</RootNamespace></PropertyGroup></Project>",
                "Program.cs": program,
                "Checkout": { "Checkout.cs": checkout },
                "Models": {
                    "Order.cs": "namespace Lib.Models;\n\npublic class Order {}\n",
                    "Customer.cs": "namespace Lib.Models;\n\npublic class Customer {}\n",
                    "OrderLine.cs": "namespace Lib.Models;\n\npublic class OrderLine {}\n",
                },
                "Services": { "Pricing.cs": pricing },
            }
        }),
    )
    .await;

    let pricing_path = PathBuf::from(path!("/root/Lib/Services/Pricing.cs"));
    harness.workspace.update_in(cx, |_, window, cx| {
        prompt_namespace_sync_after_move(
            harness.workspace.downgrade(),
            vec![pricing_path.clone()],
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let modal = take_last_modal(cx).expect("expected NamespaceSyncModal");
    modal.read_with(cx, |modal, _| {
        assert_eq!(modal.plan.using_changes.len(), 1);
        assert_eq!(modal.plan.total_using_edits(), 1);
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();

    assert_eq!(
        harness.fs.load(&pricing_path).await.unwrap(),
        "namespace Lib.Services;\n\npublic class Pricing\n{\n}\n"
    );
    assert_eq!(
        harness
            .fs
            .load(std::path::Path::new(path!("/root/Lib/Program.cs")))
            .await
            .unwrap(),
        program
    );
    assert_eq!(
        harness
            .fs
            .load(std::path::Path::new(path!(
                "/root/Lib/Checkout/Checkout.cs"
            )))
            .await
            .unwrap(),
        "using Lib.Models;\nusing Lib.Services;\n\nnamespace Lib.Checkout;\n\npublic class Checkout\n{\n    Order order;\n    Pricing pricing;\n}\n"
    );
}
