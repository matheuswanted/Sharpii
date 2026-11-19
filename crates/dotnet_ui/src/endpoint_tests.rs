use std::{sync::Arc, time::Duration};

use fs::{FakeFs, Fs as _, RemoveOptions};
use gpui::{Entity, TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    endpoint_index::{EndpointIndex, IndexStatus},
    endpoint_picker::{EndpointPickerDelegate, FindEndpoint},
};
use dotnet::MAX_SOURCE_BYTES;
use editor::Editor;
use picker::{Picker, PickerDelegate as _};

// Real: zed-dotnet-target/VendorSmart.Core.Vendors/Endpoints/VendorsController.cs (21 endpoints),
// copied from zed-dotnet-plan/design/fixtures/W0/controllers/ into crates/dotnet/fixtures/controllers/.
const VENDORS: &str = include_str!("../../dotnet/fixtures/controllers/VendorsController.cs");
// Real: zed-dotnet-target/VendorCoreApi/Controllers/FilesController.cs (3 endpoints).
const FILES: &str = include_str!("../../dotnet/fixtures/controllers/FilesController.cs");
// Real: zed-dotnet-target/VendorSmart.Core.Vetting/Endpoints/VendorComplianceDocumentsController.cs
// (3 endpoints), copied from zed-dotnet-plan/design/fixtures/W5/.
const COMPLIANCE_DOCUMENTS: &str =
    include_str!("../../dotnet/fixtures/endpoint-search/VendorComplianceDocumentsController.cs");

const GUID: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";
const VENDORS_COUNT: usize = 21;
const FILES_COUNT: usize = 3;

struct Harness {
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
}

fn standard_tree() -> serde_json::Value {
    json!({
        "App.slnx": "<Solution><Project Path=\"Api/Api.csproj\" /></Solution>",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "VendorsController.cs": VENDORS,
            "FilesController.cs": FILES,
            "obj": { "Debug": { "Generated.cs": VENDORS } },
        },
    })
}

/// synthetic: a controller without a class-level route, one action per `(verb attribute, route)`.
fn synthetic_controller(name: &str, actions: &[(&str, String)]) -> String {
    let mut text = format!(
        "using Microsoft.AspNetCore.Mvc;\npublic class {name}Controller : ControllerBase\n{{\n"
    );
    for (index, (attribute, route)) in actions.iter().enumerate() {
        text.push_str(&format!(
            "    [{attribute}(\"{route}\")]\n    public IActionResult Action{index}() => Ok();\n"
        ));
    }
    text.push_str("}\n");
    text
}

async fn setup<'a>(
    cx: &'a mut TestAppContext,
    trees: Vec<(&'static str, serde_json::Value)>,
) -> (Harness, &'a mut VisualTestContext) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        // Before the workspace exists, so `observe_new` creates the production index.
        crate::endpoint_picker::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    let mut roots = Vec::new();
    for (root, tree) in trees {
        fs.insert_tree(root, tree).await;
        roots.push(std::path::Path::new(root));
    }
    let project = Project::test(fs.clone(), roots, cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (Harness { workspace, fs }, cx)
}

async fn setup_standard(cx: &mut TestAppContext) -> (Harness, &mut VisualTestContext) {
    setup(cx, vec![(path!("/root"), standard_tree())]).await
}

/// The debounce does not run on `run_until_parked` alone.
fn settle(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
}

type EndpointPicker = Entity<Picker<EndpointPickerDelegate>>;

fn open_picker(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> EndpointPicker {
    cx.dispatch_action(FindEndpoint);
    workspace
        .update(cx, |workspace, cx| {
            workspace.active_modal::<Picker<EndpointPickerDelegate>>(cx)
        })
        .expect("the endpoint picker is open")
}

fn index_of(picker: &EndpointPicker, cx: &mut VisualTestContext) -> Entity<EndpointIndex> {
    picker.read_with(cx, |picker, _| picker.delegate.index.clone())
}

fn type_query(picker: &EndpointPicker, query: &str, cx: &mut VisualTestContext) {
    picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
    settle(cx);
}

/// `VERB route` of each row, in order.
fn rows(picker: &EndpointPicker, cx: &mut VisualTestContext) -> Vec<String> {
    picker.read_with(cx, |picker, _| {
        picker
            .delegate
            .matches
            .iter()
            .map(|found| {
                let endpoint = &picker.delegate.snapshot.endpoints[found.endpoint].endpoint;
                format!("{} {}", endpoint.verb, endpoint.route_template)
            })
            .collect()
    })
}

fn actions_of_rows(picker: &EndpointPicker, cx: &mut VisualTestContext) -> Vec<String> {
    picker.read_with(cx, |picker, _| {
        picker
            .delegate
            .matches
            .iter()
            .map(|found| {
                picker.delegate.snapshot.endpoints[found.endpoint]
                    .endpoint
                    .action
                    .clone()
            })
            .collect()
    })
}

fn empty_text(picker: &EndpointPicker, cx: &mut VisualTestContext) -> String {
    picker.update_in(cx, |picker, window, cx| {
        picker
            .delegate
            .no_matches_text(window, cx)
            .map(|text| text.to_string())
            .unwrap_or_default()
    })
}

fn endpoint_count(index: &Entity<EndpointIndex>, cx: &mut VisualTestContext) -> usize {
    index.read_with(cx, |index, _| index.snapshot().endpoints.len())
}

fn reads(index: &Entity<EndpointIndex>, cx: &mut VisualTestContext) -> usize {
    index.read_with(cx, |index, _| {
        index.reads.load(std::sync::atomic::Ordering::Relaxed)
    })
}

fn scans_started(index: &Entity<EndpointIndex>, cx: &mut VisualTestContext) -> usize {
    index.read_with(cx, |index, _| index.scans_started)
}

fn status(index: &Entity<EndpointIndex>, cx: &mut VisualTestContext) -> IndexStatus {
    index.read_with(cx, |index, _| index.status())
}

/// The characters of `"/" + route` at the match positions, lowercased.
fn spelled_positions(route: &str, positions: &[usize]) -> String {
    let text = format!("/{route}");
    positions
        .iter()
        .filter_map(|position| text.get(*position..)?.chars().next())
        .collect::<String>()
        .to_lowercase()
}

fn active_editor_cursor(
    harness: &Harness,
    cx: &mut VisualTestContext,
) -> Option<(std::path::PathBuf, u32, u32)> {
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
async fn find_endpoint_action_opens_a_picker_with_every_endpoint(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    let rows = rows(&picker, cx);
    assert_eq!(rows.len(), VENDORS_COUNT + FILES_COUNT);
    let routes: Vec<String> = rows
        .iter()
        .map(|row| row.split_once(' ').unwrap().1.to_ascii_lowercase())
        .collect();
    let mut sorted = routes.clone();
    sorted.sort();
    assert_eq!(routes, sorted);
    picker.read_with(cx, |picker, _| {
        assert!(
            picker
                .delegate
                .snapshot
                .origins
                .iter()
                .all(|origin| origin.project.as_ref() == "Api")
        );
    });
}

#[gpui::test]
async fn typing_a_full_url_puts_the_endpoint_first(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    type_query(
        &picker,
        &format!("GET http://localhost:5000/api/v1/vendors/{GUID}/management-companies?x=1"),
        cx,
    );
    assert_eq!(
        actions_of_rows(&picker, cx).first().map(String::as_str),
        Some("GetVendorManagementCompanies")
    );
    picker.read_with(cx, |picker, _| {
        assert!(picker.delegate.matches[0].positions.is_empty());
    });

    type_query(&picker, "vendors manage", cx);
    picker.read_with(cx, |picker, _| {
        assert!(!picker.delegate.matches.is_empty());
        for found in &picker.delegate.matches {
            let route = &picker.delegate.snapshot.endpoints[found.endpoint]
                .endpoint
                .route_template;
            let text = format!("/{route}");
            assert!(!found.positions.is_empty());
            assert!(found.positions.iter().all(|at| text.is_char_boundary(*at)));
            assert_eq!(spelled_positions(route, &found.positions), "vendorsmanage");
        }
    });
}

#[gpui::test]
async fn a_url_with_a_concrete_id_still_gets_fuzzy_rows(cx: &mut TestAppContext) {
    let mut tree = standard_tree();
    tree["Api"]["VendorComplianceDocumentsController.cs"] = json!(COMPLIANCE_DOCUMENTS);
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    type_query(&picker, "/api/vendors/123/documents", cx);
    let route = "api/v1/vendors/{vendorUuid:guid}/compliance-documents";
    assert!(rows(&picker, cx).contains(&format!("GET {route}")));
    picker.read_with(cx, |picker, _| {
        let found = picker
            .delegate
            .matches
            .iter()
            .find(|found| {
                let endpoint = &picker.delegate.snapshot.endpoints[found.endpoint].endpoint;
                endpoint.verb == "GET" && endpoint.route_template == route
            })
            .unwrap();
        assert_eq!(
            spelled_positions(route, &found.positions),
            "api/vendors/documents"
        );
    });

    type_query(&picker, "/123", cx);
    assert_eq!(rows(&picker, cx), Vec::<String>::new());
    assert_eq!(empty_text(&picker, cx), "No matching endpoints.");
}

#[gpui::test]
async fn a_url_with_a_path_base_still_finds_the_endpoint(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    type_query(
        &picker,
        &format!("/pathbase/api/v1/vendors/{GUID}/registration"),
        cx,
    );
    assert_eq!(
        actions_of_rows(&picker, cx).first().map(String::as_str),
        Some("CompleteVendorRegistration")
    );
}

#[gpui::test]
async fn an_overlap_url_finds_the_endpoint(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    type_query(&picker, &format!("/api/v2/vendors/{GUID}/registration"), cx);
    assert_eq!(
        actions_of_rows(&picker, cx).first().map(String::as_str),
        Some("CompleteVendorRegistration")
    );
}

#[gpui::test]
async fn a_verb_filter_is_applied_before_the_result_cap(cx: &mut TestAppContext) {
    let mut actions: Vec<(&str, String)> = (0..350)
        .map(|number| ("HttpGet", format!("item-{number}")))
        .collect();
    actions.push(("HttpDelete", "zzz-item".to_string()));
    let tree = json!({
        "App.slnx": "<Solution />",
        "ItemsController.cs": synthetic_controller("Items", &actions),
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    assert_eq!(rows(&picker, cx).len(), 351);

    type_query(&picker, "DELETE item", cx);
    assert_eq!(rows(&picker, cx), ["DELETE zzz-item"]);
}

#[gpui::test]
async fn a_change_of_the_index_while_a_query_is_typed_keeps_every_row_consistent(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    type_query(&picker, "vendors", cx);
    assert!(rows(&picker, cx).len() > VENDORS_COUNT / 2);

    let check = |cx: &mut VisualTestContext| {
        let count = picker.read_with(cx, |picker, _| picker.delegate.matches.len());
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            for found in &delegate.matches {
                assert!(found.endpoint < delegate.snapshot.endpoints.len());
                if !found.positions.is_empty() {
                    let route = &delegate.snapshot.endpoints[found.endpoint]
                        .endpoint
                        .route_template;
                    assert_eq!(spelled_positions(route, &found.positions), "vendors");
                }
            }
        });
        for row in 0..count {
            let rendered = picker.update_in(cx, |picker, window, cx| {
                picker
                    .delegate
                    .render_match(row, false, window, cx)
                    .is_some()
            });
            assert!(rendered, "row {row} of {count} does not render");
        }
    };

    harness
        .fs
        .remove_file(
            std::path::Path::new(path!("/root/Api/VendorsController.cs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    // `advance_clock` runs every task to the end, so the window between the index changing and the
    // picker finishing its query would never be seen. The debounce timer stays unfired and the
    // refresh it would run is called here, which changes the index and notifies the picker in
    // one step; the ticks that follow run the picker's background work one task at a time.
    cx.run_until_parked();
    let index = index_of(&picker, cx);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);
    index.update(cx, |index, cx| index.refresh(cx));
    assert_eq!(endpoint_count(&index, cx), FILES_COUNT);
    check(cx);
    while cx.executor().tick() {
        check(cx);
    }
    cx.run_until_parked();
    check(cx);

    picker.read_with(cx, |picker, cx| {
        let delegate = &picker.delegate;
        assert!(Arc::ptr_eq(
            &delegate.snapshot,
            &delegate.index.read(cx).snapshot()
        ));
        for found in &delegate.matches {
            assert_ne!(
                delegate.snapshot.endpoints[found.endpoint].file,
                "Api/VendorsController.cs"
            );
        }
    });
    assert_eq!(endpoint_count(&index, cx), FILES_COUNT);
}

#[gpui::test]
async fn enter_opens_the_action_line(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    type_query(
        &picker,
        &format!("GET /api/v1/vendors/{GUID}/management-companies"),
        cx,
    );

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();

    // Line 169 of VendorsController.cs is `GetVendorManagementCompanies`.
    assert_eq!(
        active_editor_cursor(&harness, cx),
        Some((
            std::path::PathBuf::from(path!("/root/Api/VendorsController.cs")),
            168,
            0
        ))
    );
    harness.workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .active_modal::<Picker<EndpointPickerDelegate>>(cx)
                .is_none()
        );
    });
}

#[gpui::test]
async fn a_picker_opened_before_the_scan_ends_follows_the_index(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);

    assert_eq!(rows(&picker, cx).len(), 0);
    assert_eq!(empty_text(&picker, cx), "Indexing endpoints...");

    settle(cx);
    assert_eq!(rows(&picker, cx).len(), VENDORS_COUNT + FILES_COUNT);

    harness
        .fs
        .insert_file(
            path!("/root/Api/VendorComplianceDocumentsController.cs"),
            COMPLIANCE_DOCUMENTS.as_bytes().to_vec(),
        )
        .await;
    settle(cx);
    assert_eq!(rows(&picker, cx).len(), VENDORS_COUNT + FILES_COUNT + 3);
}

#[gpui::test]
async fn an_edited_file_is_read_again_and_only_that_file(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);
    // The two controllers; `obj/` is skipped.
    assert_eq!(reads(&index, cx), 2);

    let replacement = synthetic_controller("Files", &[("HttpGet", "only".to_string())]);
    harness
        .fs
        .insert_file(
            path!("/root/Api/FilesController.cs"),
            replacement.into_bytes(),
        )
        .await;
    settle(cx);

    assert_eq!(reads(&index, cx), 3);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + 1);
}

#[gpui::test]
async fn added_removed_and_touched_files_update_the_index(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);

    harness
        .fs
        .insert_file(
            path!("/root/Api/VendorComplianceDocumentsController.cs"),
            COMPLIANCE_DOCUMENTS.as_bytes().to_vec(),
        )
        .await;
    settle(cx);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT + 3);

    harness
        .fs
        .remove_file(
            std::path::Path::new(path!("/root/Api/VendorsController.cs")),
            RemoveOptions::default(),
        )
        .await
        .unwrap();
    settle(cx);
    assert_eq!(endpoint_count(&index, cx), FILES_COUNT + 3);

    let reads_before = reads(&index, cx);
    harness
        .fs
        .touch_path(path!("/root/Api/FilesController.cs"))
        .await;
    settle(cx);
    assert_eq!(reads(&index, cx), reads_before + 1);
    assert_eq!(endpoint_count(&index, cx), FILES_COUNT + 3);
}

#[gpui::test]
async fn bin_and_obj_files_are_not_read(cx: &mut TestAppContext) {
    let mut tree = standard_tree();
    tree["Api"]["bin"] = json!({ "x.cs": VENDORS });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(reads(&index, cx), 2);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);
}

#[gpui::test]
async fn fifty_changes_in_one_burst_cause_one_scan(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);
    let scans_before = scans_started(&index, cx);

    for number in 0..50 {
        harness
            .fs
            .insert_file(
                format!("/root/Api/Burst{number}.cs"),
                synthetic_controller(
                    &format!("Burst{number}"),
                    &[("HttpGet", format!("burst-{number}"))],
                )
                .into_bytes(),
            )
            .await;
    }
    settle(cx);

    assert_eq!(scans_started(&index, cx), scans_before + 1);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT + 50);
}

#[gpui::test]
async fn a_project_without_dotnet_code_reads_nothing(cx: &mut TestAppContext) {
    let tree = json!({ "notes.txt": "not a .NET folder", "a.cs": VENDORS });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(status(&index, cx), IndexStatus::NotDotnet);
    assert_eq!(reads(&index, cx), 0);
    assert_eq!(
        empty_text(&picker, cx),
        "No .NET code found in this project."
    );

    harness
        .fs
        .insert_file(path!("/root/a.cs"), VENDORS.as_bytes().to_vec())
        .await;
    harness
        .fs
        .insert_file(path!("/root/b.txt"), b"x".to_vec())
        .await;
    settle(cx);
    assert_eq!(scans_started(&index, cx), 0);
    assert_eq!(reads(&index, cx), 0);
}

#[gpui::test]
async fn index_starts_when_a_solution_appears_later(cx: &mut TestAppContext) {
    let tree = json!({ "Api": { "VendorsController.cs": VENDORS } });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);
    assert_eq!(status(&index, cx), IndexStatus::NotDotnet);

    harness
        .fs
        .insert_file(path!("/root/App.slnx"), b"<Solution />".to_vec())
        .await;
    settle(cx);

    assert_eq!(status(&index, cx), IndexStatus::Ready);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT);
}

#[gpui::test]
async fn a_csproj_alone_marks_the_folder_as_dotnet(cx: &mut TestAppContext) {
    let tree = json!({
        "Api.csproj": "<Project />",
        "VendorsController.cs": VENDORS,
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(status(&index, cx), IndexStatus::Ready);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT);
    picker.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.snapshot.origins[0].project.as_ref(), "Api");
    });
}

#[gpui::test]
async fn an_empty_solution_says_no_endpoints_found(cx: &mut TestAppContext) {
    // synthetic: a solution and a .cs without routes.
    let tree = json!({
        "App.slnx": "<Solution />",
        "Plain.cs": "namespace A { public class Plain { } }",
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(status(&index, cx), IndexStatus::Ready);
    assert_eq!(endpoint_count(&index, cx), 0);
    assert_eq!(empty_text(&picker, cx), "No endpoints found.");
    type_query(&picker, "vendors", cx);
    assert_eq!(empty_text(&picker, cx), "No endpoints found.");
}

#[gpui::test]
async fn a_query_without_a_match_says_no_matching_endpoints(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    type_query(&picker, "qqqqzzzz", cx);

    assert_eq!(rows(&picker, cx).len(), 0);
    assert_eq!(empty_text(&picker, cx), "No matching endpoints.");
}

#[gpui::test]
async fn unresolved_endpoints_are_listed_only_without_a_query(cx: &mut TestAppContext) {
    // synthetic: the route group arrives as a parameter, so the prefix is unknown.
    let tree = json!({
        "App.slnx": "<Solution />",
        "E.cs": "static class E { public static RouteGroupBuilder Map(this RouteGroupBuilder g) { g.MapGet(\"/x\", H); return g; } }",
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);

    assert_eq!(rows(&picker, cx).len(), 1);
    picker.update_in(cx, |picker, window, cx| {
        assert!(picker.delegate.render_match(0, false, window, cx).is_some());
    });
    type_query(&picker, "x", cx);
    assert_eq!(rows(&picker, cx).len(), 0);
    type_query(&picker, "/x", cx);
    assert_eq!(rows(&picker, cx).len(), 0);
}

#[gpui::test]
async fn huge_and_unreadable_files_are_skipped(cx: &mut TestAppContext) {
    let (harness, cx) = setup(
        cx,
        vec![(path!("/root"), json!({ "App.slnx": "<Solution />" }))],
    )
    .await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    let controller = synthetic_controller("Big", &[("HttpGet", "big".to_string())]);
    let mut huge = controller.clone().into_bytes();
    huge.resize(MAX_SOURCE_BYTES as usize + 1, b' ');
    harness.fs.insert_file(path!("/root/Big.cs"), huge).await;
    // synthetic: bytes that are not UTF-8 inside a comment, the file is still scanned.
    let mut invalid = b"// \xff\xfe\n".to_vec();
    invalid.extend(synthetic_controller("Bad", &[("HttpGet", "bad".to_string())]).into_bytes());
    harness.fs.insert_file(path!("/root/Bad.cs"), invalid).await;
    settle(cx);

    assert_eq!(reads(&index, cx), 1);
    assert_eq!(rows(&picker, cx), ["GET bad"]);
}

#[gpui::test]
async fn a_second_worktree_gets_its_own_origin(cx: &mut TestAppContext) {
    let first = json!({
        "App.slnx": "<Solution />",
        "Api": { "Api.csproj": "<Project />", "FilesController.cs": FILES },
    });
    let second = json!({
        "Other.slnx": "<Solution />",
        "Web": {
            "Web.csproj": "<Project />",
            "FilesController.cs": synthetic_controller("Files", &[("HttpGet", "second-only".to_string())]),
        },
    });
    let (harness, cx) = setup(
        cx,
        vec![(path!("/root"), first), (path!("/second"), second)],
    )
    .await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    assert_eq!(rows(&picker, cx).len(), FILES_COUNT + 1);

    type_query(&picker, "/second-only", cx);
    picker.read_with(cx, |picker, _| {
        let found = &picker.delegate.matches[0];
        let origin = &picker.delegate.snapshot.origins[found.endpoint];
        assert_eq!(origin.project.as_ref(), "Web");
        let other = picker
            .delegate
            .snapshot
            .origins
            .iter()
            .find(|candidate| candidate.project.as_ref() == "Api")
            .unwrap();
        assert_ne!(origin.worktree_id, other.worktree_id);
    });

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        active_editor_cursor(&harness, cx).map(|(path, _, _)| path),
        Some(std::path::PathBuf::from(path!(
            "/second/Web/FilesController.cs"
        )))
    );
}

#[gpui::test]
async fn index_applies_chunks_progressively(cx: &mut TestAppContext) {
    let mut files = serde_json::Map::new();
    for number in 0..200 {
        files.insert(
            format!("C{number}.cs"),
            json!(synthetic_controller(
                &format!("C{number}"),
                &[("HttpGet", format!("route-{number}"))]
            )),
        );
    }
    let mut tree = serde_json::Map::new();
    tree.insert("App.slnx".to_string(), json!("<Solution />"));
    tree.insert("Src".to_string(), serde_json::Value::Object(files));
    let (harness, cx) = setup(cx, vec![(path!("/root"), serde_json::Value::Object(tree))]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(reads(&index, cx), 200);
    assert_eq!(endpoint_count(&index, cx), 200);
    assert_eq!(status(&index, cx), IndexStatus::Ready);
}

#[gpui::test]
#[ignore = "reads a .NET working tree: set VS_CORE_API_ROOT"]
async fn real_target_index_reaches_417_endpoints(cx: &mut TestAppContext) {
    let root = std::env::var("VS_CORE_API_ROOT")
        .expect("VS_CORE_API_ROOT must name a .NET working tree such as zed-dotnet-target");
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        crate::endpoint_picker::init(cx);
    });
    cx.executor().allow_parking();
    let fs = fs::RealFs::new(None, cx.executor());
    let project = Project::test(fs, [std::path::Path::new(&root)], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let picker = open_picker(&workspace, cx);
    let index = index_of(&picker, cx);

    for _ in 0..600 {
        settle(cx);
        if status(&index, cx) == IndexStatus::Ready && endpoint_count(&index, cx) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let snapshot = index.read_with(cx, |index, _| index.snapshot());
    assert_eq!(snapshot.endpoints.len(), 417);
    assert_eq!(status(&index, cx), IndexStatus::Ready);
    for indexed in &snapshot.endpoints {
        let components: Vec<&str> = indexed.file.split('/').collect();
        assert!(
            !components.contains(&"obj") && !components.contains(&"bin"),
            "{}",
            indexed.file
        );
    }
}

// TEST stage (W5, round 1): edge cases added by the tester.

#[gpui::test]
async fn enter_on_an_unresolved_endpoint_opens_its_line(cx: &mut TestAppContext) {
    // synthetic: the route group arrives as a parameter, so the route is unknown. The row is
    // listed in the empty query and Enter must still open the file at the `MapGet` line.
    let tree = json!({
        "App.slnx": "<Solution />",
        "E.cs": "static class E {\n    public static RouteGroupBuilder Map(this RouteGroupBuilder g)\n    {\n        g.MapGet(\"/x\", H);\n        return g;\n    }\n}\n",
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    assert_eq!(rows(&picker, cx).len(), 1);

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();

    assert_eq!(
        active_editor_cursor(&harness, cx),
        Some((std::path::PathBuf::from(path!("/root/E.cs")), 3, 0))
    );
}

#[gpui::test]
async fn enter_with_no_rows_does_nothing(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    type_query(&picker, "zzzzqqqq/does/not/exist", cx);
    assert_eq!(rows(&picker, cx).len(), 0);
    assert_eq!(empty_text(&picker, cx), "No matching endpoints.");

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();

    assert_eq!(active_editor_cursor(&harness, cx), None);
    harness.workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .active_modal::<Picker<EndpointPickerDelegate>>(cx)
                .is_some(),
            "the picker stays open when there is nothing to open"
        );
    });
}

#[gpui::test]
async fn a_verb_no_endpoint_answers_says_no_matching_endpoints(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    type_query(&picker, "OPTIONS ", cx);
    assert_eq!(rows(&picker, cx).len(), 0);
    assert_eq!(empty_text(&picker, cx), "No matching endpoints.");
    type_query(&picker, "", cx);
    assert_eq!(rows(&picker, cx).len(), VENDORS_COUNT + FILES_COUNT);
}

#[gpui::test]
async fn enter_opens_files_with_spaces_and_non_ascii_names(cx: &mut TestAppContext) {
    // synthetic: the absolute path is built from the worktree path and the relative path.
    let tree = json!({
        "App.slnx": "<Solution />",
        "My Api": {
            "Ünï Controller.cs": synthetic_controller(
                "Odd",
                &[("HttpGet", "odd/route".to_string())],
            ),
        },
    });
    let (harness, cx) = setup(cx, vec![(path!("/my root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    settle(cx);
    type_query(&picker, "/odd/route", cx);
    assert_eq!(rows(&picker, cx), ["GET odd/route"]);

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.confirm(false, window, cx)
    });
    cx.run_until_parked();

    assert_eq!(
        active_editor_cursor(&harness, cx),
        Some((
            std::path::PathBuf::from(path!("/my root/My Api/Ünï Controller.cs")),
            4,
            0
        ))
    );
}

#[gpui::test]
async fn a_renamed_file_keeps_its_endpoints_under_the_new_path(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);

    harness
        .fs
        .rename(
            std::path::Path::new(path!("/root/Api/FilesController.cs")),
            std::path::Path::new(path!("/root/Api/Renamed.cs")),
            fs::RenameOptions::default(),
        )
        .await
        .unwrap();
    settle(cx);

    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);
    let files: Vec<String> = index.read_with(cx, |index, _| {
        index
            .snapshot()
            .endpoints
            .iter()
            .map(|indexed| indexed.file.clone())
            .filter(|file| file.contains("Files") || file.contains("Renamed"))
            .collect()
    });
    assert_eq!(files, ["Api/Renamed.cs"; FILES_COUNT]);
}

#[gpui::test]
async fn a_truncated_file_does_not_stop_the_index(cx: &mut TestAppContext) {
    // Real VendorsController.cs cut in the middle of an attribute, next to a whole file.
    let cut = VENDORS
        .find("[HttpGet(\"{vendorUuid:guid}")
        .map(|at| at + "[HttpGet(\"{vendorUu".len())
        .unwrap_or(VENDORS.len() / 2);
    let tree = json!({
        "App.slnx": "<Solution />",
        "Cut.cs": &VENDORS[..cut],
        "FilesController.cs": FILES,
        "Garbage.cs": "[Route(\"api/[HttpGet(\"\n\u{0}\u{0}[[[[",
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(status(&index, cx), IndexStatus::Ready);
    assert!(endpoint_count(&index, cx) >= FILES_COUNT);
    type_query(&picker, "/api/Files", cx);
    assert!(!rows(&picker, cx).is_empty());
}

#[gpui::test]
async fn opening_and_dismissing_the_picker_many_times_reuses_one_index(cx: &mut TestAppContext) {
    let (harness, cx) = setup_standard(cx).await;
    let first = open_picker(&harness.workspace, cx);
    let index = index_of(&first, cx);
    settle(cx);
    let reads_after_scan = reads(&index, cx);
    let scans = scans_started(&index, cx);
    // The action toggles the modal: close the first picker before the loop reopens it.
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();

    for round in 0..25 {
        let picker = open_picker(&harness.workspace, cx);
        if round % 2 == 0 {
            type_query(&picker, "GET vendors", cx);
        }
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        harness.workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<Picker<EndpointPickerDelegate>>(cx)
                    .is_none(),
                "round {round}: the picker did not close"
            );
        });
    }

    assert_eq!(reads(&index, cx), reads_after_scan);
    assert_eq!(scans_started(&index, cx), scans);
    let picker = open_picker(&harness.workspace, cx);
    assert_eq!(rows(&picker, cx).len(), VENDORS_COUNT + FILES_COUNT);
}
