use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use fs::{FakeFs, Fs as _, RemoveOptions};
use gpui::{Entity, TestAppContext, VisualTestContext};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::FakeLanguageServer;
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    endpoint_index::{EndpointIndex, EndpointIndexRegistry, IndexStatus},
    endpoint_links::resolve_endpoint_link,
    endpoint_picker::{EndpointPickerDelegate, FindEndpoint},
};
use dotnet::MAX_SOURCE_BYTES;
use editor::{CustomLinkRequest, Editor, HighlightKey};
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
    assert_eq!(
        index_of(&picker, cx).read_with(cx, |index, _| index.snapshot().endpoints.len()),
        FILES_COUNT + 1
    );
    assert_eq!(rows(&picker, cx).len(), FILES_COUNT);

    let wt2 = harness.workspace.read_with(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .nth(1)
            .unwrap()
            .read(cx)
            .id()
    });
    harness.workspace.update(cx, |workspace, cx| {
        workspace
            .project()
            .update(cx, |project, cx| project.set_active_worktree(wt2, cx));
    });
    cx.run_until_parked();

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

// R9: off-UI-thread incremental scanning, targeted Roslyn LSP resolution, and clickable HTTP
// client URL links.

fn full_walks(index: &Entity<EndpointIndex>, cx: &mut VisualTestContext) -> usize {
    index.read_with(cx, |index, _| index.full_walks.load(Ordering::Relaxed))
}

fn csharp_language() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "CSharp".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        },
        None,
    ))
}

struct InFlightGuard<'a>(&'a AtomicUsize);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct MockRoslynState {
    requests: Mutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    hover_markdown: Mutex<Option<String>>,
    definition_target: Mutex<Option<(String, u32, u32)>>,
    references_targets: Mutex<Vec<(String, u32, u32)>>,
}

#[derive(Clone, Default)]
struct MockRoslyn(Arc<MockRoslynState>);

impl MockRoslyn {
    fn set_hover(&self, markdown: Option<String>) {
        *self.0.hover_markdown.lock() = markdown;
    }

    fn set_definition(&self, target: Option<(String, u32, u32)>) {
        *self.0.definition_target.lock() = target;
    }

    fn set_references(&self, targets: Vec<(String, u32, u32)>) {
        *self.0.references_targets.lock() = targets;
    }

    fn request_count(&self, method: &str) -> usize {
        self.0
            .requests
            .lock()
            .iter()
            .filter(|recorded| recorded.as_str() == method)
            .count()
    }

    fn total_requests(&self) -> usize {
        self.0.requests.lock().len()
    }

    fn max_in_flight(&self) -> usize {
        self.0.max_in_flight.load(Ordering::SeqCst)
    }

    fn install(&self, server: &mut FakeLanguageServer) {
        let hover_state = self.0.clone();
        server.set_request_handler::<lsp::request::HoverRequest, _, _>(move |_params, _| {
            let state = hover_state.clone();
            async move {
                state.requests.lock().push("textDocument/hover".to_string());
                let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                state.max_in_flight.fetch_max(current, Ordering::SeqCst);
                let _guard = InFlightGuard(&state.in_flight);
                let markdown = state.hover_markdown.lock().clone();
                Ok(markdown.map(|value| lsp::Hover {
                    contents: lsp::HoverContents::Markup(lsp::MarkupContent {
                        kind: lsp::MarkupKind::Markdown,
                        value,
                    }),
                    range: None,
                }))
            }
        });

        let def_state = self.0.clone();
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(move |_params, _| {
            let state = def_state.clone();
            async move {
                state
                    .requests
                    .lock()
                    .push("textDocument/definition".to_string());
                let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                state.max_in_flight.fetch_max(current, Ordering::SeqCst);
                let _guard = InFlightGuard(&state.in_flight);
                let target = state.definition_target.lock().clone();
                Ok(target.and_then(|(file_path, line, character)| {
                    let uri = lsp::Uri::from_file_path(&file_path).ok()?;
                    let position = lsp::Position::new(line, character);
                    Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                        uri,
                        range: lsp::Range::new(position, position),
                    }))
                }))
            }
        });

        let refs_state = self.0.clone();
        server.set_request_handler::<lsp::request::References, _, _>(move |_params, _| {
            let state = refs_state.clone();
            async move {
                state
                    .requests
                    .lock()
                    .push("textDocument/references".to_string());
                let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                state.max_in_flight.fetch_max(current, Ordering::SeqCst);
                let _guard = InFlightGuard(&state.in_flight);
                let targets = state.references_targets.lock().clone();
                let locations: Vec<lsp::Location> = targets
                    .into_iter()
                    .filter_map(|(file_path, line, character)| {
                        let uri = lsp::Uri::from_file_path(&file_path).ok()?;
                        let position = lsp::Position::new(line, character);
                        Some(lsp::Location {
                            uri,
                            range: lsp::Range::new(position, position),
                        })
                    })
                    .collect();
                Ok(Some(locations))
            }
        });
    }
}

async fn setup_with_links_and_roslyn(
    cx: &mut TestAppContext,
    tree: serde_json::Value,
    mock_roslyn: Option<MockRoslyn>,
) -> (
    Harness,
    Entity<Project>,
    Option<futures::channel::mpsc::UnboundedReceiver<FakeLanguageServer>>,
    &mut VisualTestContext,
) {
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        crate::endpoint_links::init(cx);
        crate::endpoint_picker::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), tree).await;
    let project = Project::test(fs.clone(), [std::path::Path::new(path!("/root"))], cx).await;

    let servers = {
        let registry = project.read_with(cx, |project, _| project.languages().clone());
        registry.add(csharp_language());
        mock_roslyn.map(|mock| {
            registry.register_fake_lsp(
                "CSharp",
                FakeLspAdapter {
                    name: "roslyn",
                    initializer: Some(Box::new(move |server| mock.install(server))),
                    ..FakeLspAdapter::default()
                },
            )
        })
    };

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (Harness { workspace, fs }, project, servers, cx)
}

async fn open_file_in_workspace(
    workspace: &Entity<Workspace>,
    project: &Entity<Project>,
    abs_path: &str,
    cx: &mut VisualTestContext,
) -> Entity<Editor> {
    let project_path = project
        .read_with(cx, |project, cx| project.find_project_path(abs_path, cx))
        .expect("path must be inside project");
    let item = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        })
        .await
        .expect("editor opens");
    cx.run_until_parked();
    item.downcast::<Editor>().expect("opened item is an Editor")
}

fn snapshot_routes(
    index: &Entity<EndpointIndex>,
    cx: &mut VisualTestContext,
) -> Vec<(String, String, bool)> {
    index.read_with(cx, |index, _| {
        index
            .snapshot()
            .endpoints
            .iter()
            .map(|indexed| {
                (
                    indexed.endpoint.verb.clone(),
                    indexed.endpoint.route_template.clone(),
                    indexed.endpoint.unresolved,
                )
            })
            .collect()
    })
}

#[gpui::test]
async fn editing_one_file_in_fifty_file_tree_reads_one_file_with_zero_extra_full_walks(
    cx: &mut TestAppContext,
) {
    let mut files = serde_json::Map::new();
    for number in 0..50 {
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

    assert_eq!(reads(&index, cx), 50);
    assert_eq!(full_walks(&index, cx), 1);
    assert_eq!(endpoint_count(&index, cx), 50);

    harness
        .fs
        .insert_file(
            path!("/root/Src/C17.cs"),
            synthetic_controller("C17", &[("HttpGet", "updated-17".to_string())]).into_bytes(),
        )
        .await;
    settle(cx);

    assert_eq!(reads(&index, cx), 51);
    assert_eq!(full_walks(&index, cx), 1);
    assert_eq!(endpoint_count(&index, cx), 50);
    let routes = snapshot_routes(&index, cx);
    assert!(routes.contains(&("GET".to_string(), "updated-17".to_string(), false)));
}

#[gpui::test]
async fn partial_class_routes_merge_across_files_and_update_on_edit(cx: &mut TestAppContext) {
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "OrdersController.Routes.cs": "using Microsoft.AspNetCore.Mvc;\n[Route(\"api/v1/[controller]\")]\npublic partial class OrdersController : ControllerBase { }\n",
            "OrdersController.Actions.cs": "using Microsoft.AspNetCore.Mvc;\npublic partial class OrdersController : ControllerBase\n{\n    [HttpGet(\"{id}\")]\n    public IActionResult Get(int id) => Ok();\n}\n",
        },
    });
    let (harness, cx) = setup(cx, vec![(path!("/root"), tree)]).await;
    let picker = open_picker(&harness.workspace, cx);
    let index = index_of(&picker, cx);
    settle(cx);

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v1/Orders/{id}".to_string(), false)]
    );

    harness
        .fs
        .insert_file(
            path!("/root/Api/OrdersController.Routes.cs"),
            b"using Microsoft.AspNetCore.Mvc;\n[Route(\"api/v2/[controller]\")]\npublic partial class OrdersController : ControllerBase { }\n"
                .to_vec(),
        )
        .await;
    settle(cx);

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v2/Orders/{id}".to_string(), false)]
    );
}

#[gpui::test]
async fn lsp_resolves_cross_file_constant_via_hover_and_invalidates_on_edit(
    cx: &mut TestAppContext,
) {
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "Constants.cs": "public static class ApiRoutes { public const string Base = \"api/v1/orders\"; }\n",
            "OrdersController.cs": "using Microsoft.AspNetCore.Mvc;\n[Route(ApiRoutes.Base)]\npublic class OrdersController : ControllerBase\n{\n    [HttpGet(\"{id}\")]\n    public IActionResult Get(int id) => Ok();\n}\n",
        },
    });
    let mock = MockRoslyn::default();
    mock.set_hover(Some(
        "```csharp\n(constant) string ApiRoutes.Base = \"api/v1/orders\"\n```".to_string(),
    ));
    let (harness, project, _servers, cx) =
        setup_with_links_and_roslyn(cx, tree, Some(mock.clone())).await;
    let _editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Api/OrdersController.cs"),
        cx,
    )
    .await;
    settle(cx);

    let project_id = project.entity_id();
    let index = project
        .read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx))
        .expect("endpoint index attached for .NET project");

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v1/orders/{id}".to_string(), false)]
    );
    assert_eq!(mock.request_count("textDocument/hover"), 1);
    assert_eq!(mock.request_count("textDocument/definition"), 0);
    assert!(mock.max_in_flight() <= 1);

    // Edit the defining constant file and update the mock server's hover result.
    mock.set_hover(Some(
        "```csharp\n(constant) string ApiRoutes.Base = \"api/v2/orders\"\n```".to_string(),
    ));
    harness
        .fs
        .insert_file(
            path!("/root/Api/Constants.cs"),
            b"public static class ApiRoutes { public const string Base = \"api/v2/orders\"; }\n"
                .to_vec(),
        )
        .await;
    settle(cx);

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v2/orders/{id}".to_string(), false)]
    );
    assert!(mock.max_in_flight() <= 1);
}

#[gpui::test]
async fn lsp_resolves_inherited_class_route_with_derived_controller_name(cx: &mut TestAppContext) {
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "BaseApiController.cs": "using Microsoft.AspNetCore.Mvc;\n[Route(\"api/v1/[controller]\")]\npublic abstract class BaseApiController : ControllerBase { }\n",
            "InvoicesController.cs": "using Microsoft.AspNetCore.Mvc;\npublic class InvoicesController : BaseApiController\n{\n    [HttpGet(\"{id}\")]\n    public IActionResult Get(int id) => Ok();\n}\n",
        },
    });
    let mock = MockRoslyn::default();
    mock.set_definition(Some((
        path!("/root/Api/BaseApiController.cs").to_string(),
        2,
        22,
    )));
    let (harness, project, _servers, cx) =
        setup_with_links_and_roslyn(cx, tree, Some(mock.clone())).await;
    let _editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Api/InvoicesController.cs"),
        cx,
    )
    .await;
    settle(cx);

    let project_id = project.entity_id();
    let index = project
        .read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx))
        .expect("endpoint index attached");

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v1/Invoices/{id}".to_string(), false)]
    );
    assert_eq!(mock.request_count("textDocument/definition"), 1);
    assert!(mock.max_in_flight() <= 1);

    // Editing BaseApiController invalidates InvoicesController via reverse_deps.
    harness
        .fs
        .insert_file(
            path!("/root/Api/BaseApiController.cs"),
            b"using Microsoft.AspNetCore.Mvc;\n[Route(\"api/v2/[controller]\")]\npublic abstract class BaseApiController : ControllerBase { }\n"
                .to_vec(),
        )
        .await;
    settle(cx);

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![("GET".to_string(), "api/v2/Invoices/{id}".to_string(), false)]
    );
}

#[gpui::test]
async fn lsp_resolves_external_route_group_and_updates_when_program_changes(
    cx: &mut TestAppContext,
) {
    let program_v1 = concat!(
        "var app = builder.Build();\n",
        "var apiGroup = app.MapGroup(\"/api/v1\");\n",
        "apiGroup.MapChatEndpoints();\n",
    );
    let chat_endpoints = concat!(
        "public static class ChatEndpoints\n",
        "{\n",
        "    public static RouteGroupBuilder MapChatEndpoints(this RouteGroupBuilder group)\n",
        "    {\n",
        "        group.MapGet(\"/chats\", GetChats);\n",
        "        group.MapGet(\"/chats/{id}\", GetChat);\n",
        "        return group;\n",
        "    }\n",
        "}\n",
    );
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "Program.cs": program_v1,
            "ChatEndpoints.cs": chat_endpoints,
        },
    });
    let mock = MockRoslyn::default();
    mock.set_references(vec![(path!("/root/Api/Program.cs").to_string(), 2, 9)]);
    let (harness, project, _servers, cx) =
        setup_with_links_and_roslyn(cx, tree, Some(mock.clone())).await;
    let _editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Api/ChatEndpoints.cs"),
        cx,
    )
    .await;
    settle(cx);

    let project_id = project.entity_id();
    let index = project
        .read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx))
        .expect("endpoint index attached");

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![
            ("GET".to_string(), "api/v1/chats".to_string(), false),
            ("GET".to_string(), "api/v1/chats/{id}".to_string(), false),
        ]
    );
    assert_eq!(mock.request_count("textDocument/references"), 1);
    assert!(mock.max_in_flight() <= 1);

    // Edit Program.cs prefix from /api/v1 to /api/v2 -> ChatEndpoints updates via reverse_deps.
    let program_v2 = concat!(
        "var app = builder.Build();\n",
        "var apiGroup = app.MapGroup(\"/api/v2\");\n",
        "apiGroup.MapChatEndpoints();\n",
    );
    harness
        .fs
        .insert_file(
            path!("/root/Api/Program.cs"),
            program_v2.as_bytes().to_vec(),
        )
        .await;
    settle(cx);

    assert_eq!(
        snapshot_routes(&index, cx),
        vec![
            ("GET".to_string(), "api/v2/chats".to_string(), false),
            ("GET".to_string(), "api/v2/chats/{id}".to_string(), false),
        ]
    );
}

#[gpui::test]
async fn zero_unresolved_sites_issues_zero_lsp_rpcs(cx: &mut TestAppContext) {
    let mock = MockRoslyn::default();
    let (harness, project, _servers, cx) =
        setup_with_links_and_roslyn(cx, standard_tree(), Some(mock.clone())).await;
    let _editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Api/FilesController.cs"),
        cx,
    )
    .await;
    settle(cx);

    let project_id = project.entity_id();
    let index = project
        .read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx))
        .expect("endpoint index attached");
    assert_eq!(endpoint_count(&index, cx), VENDORS_COUNT + FILES_COUNT);
    assert_eq!(mock.total_requests(), 0);
}

#[gpui::test]
async fn clickable_http_client_url_links_resolve_skip_holes_and_disambiguate_verbs(
    cx: &mut TestAppContext,
) {
    let controller = concat!(
        "using Microsoft.AspNetCore.Mvc;\n",
        "[Route(\"api/v1/tickets\")]\n",
        "public class TicketsController : ControllerBase\n",
        "{\n",
        "    [HttpGet(\"{ticketUuid:guid}/assignment\")]\n",
        "    public IActionResult GetAssignment(Guid ticketUuid) => Ok();\n",
        "\n",
        "    [HttpPut(\"{ticketUuid:guid}/assignment\")]\n",
        "    public IActionResult UpdateAssignment(Guid ticketUuid) => Ok();\n",
        "\n",
        "    [HttpDelete(\"{ticketUuid:guid}/assignment\")]\n",
        "    public IActionResult DeleteAssignment(Guid ticketUuid) => Ok();\n",
        "}\n",
    );
    let tests_source = concat!(
        "public class TicketsTests\n",
        "{\n",
        "    public async Task Test(HttpClient client, Ticket ticket)\n",
        "    {\n",
        "        await client.PutAsJsonAsync($\"api/v1/tickets/{ticket.Uuid}/assignment\", new { });\n",
        "        await client.GetAsync($\"api/v1/tickets/{ticket.Uuid}/assignment\");\n",
        "        await client.DeleteAsync($\"api/v1/tickets/{ticket.Uuid}/assignment\");\n",
        "        var bad = e.Source == $\"VendorSmart/api/v1/tickets/{ticket.Uuid}/assignment\";\n",
        "        server.Given(Request.Create().WithPath($\"/api/v1/tickets/{ticket.Uuid}/assignment\"));\n",
        "    }\n",
        "}\n",
    );
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "TicketsController.cs": controller,
        },
        "Tests": {
            "Tests.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\" />",
            "TicketsTests.cs": tests_source,
        },
    });
    let (harness, project, _servers, cx) = setup_with_links_and_roslyn(cx, tree, None).await;
    let editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Tests/TicketsTests.cs"),
        cx,
    )
    .await;
    // Settle both the EndpointIndex debounce (150ms) and EndpointLinkHighlighter debounce (250ms).
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();

    let buffer = editor
        .read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
        .expect("singleton buffer");

    let resolve_at = |needle: &str, cx: &mut VisualTestContext| {
        let offset = tests_source
            .find(needle)
            .expect("needle exists in test source")
            + 1;
        buffer.read_with(cx, |buf, cx| {
            let anchor = buf.text_snapshot().anchor_before(offset);
            resolve_endpoint_link(
                &CustomLinkRequest {
                    project: &project,
                    buffer: &buffer,
                    position: anchor,
                },
                cx,
            )
        })
    };

    // PUT on literal segment resolves to UpdateAssignment (line 9 -> 0-based row 8).
    let put_offset = tests_source
        .find("PutAsJsonAsync")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("PUT assignment offset");
    let put_link = buffer
        .read_with(cx, |buf, cx| {
            let anchor = buf.text_snapshot().anchor_before(put_offset);
            resolve_endpoint_link(
                &CustomLinkRequest {
                    project: &project,
                    buffer: &buffer,
                    position: anchor,
                },
                cx,
            )
        })
        .expect("PUT URL resolves to endpoint");
    assert_eq!(put_link.targets.len(), 1);
    assert_eq!(
        put_link.targets[0].abs_path,
        std::path::PathBuf::from(path!("/root/Api/TicketsController.cs"))
    );
    assert_eq!(put_link.targets[0].row, 8);
    let tooltip = put_link.tooltip.expect("tooltip present");
    assert!(tooltip.contains("PUT /api/v1/tickets/{ticketUuid:guid}/assignment"));
    assert!(tooltip.contains("Tickets.UpdateAssignment"));

    // Hovering inside `{ticket.Uuid}` interpolation hole returns None so C# navigation works!
    let hole_offset = tests_source
        .find("ticket.Uuid")
        .expect("interpolation hole exists")
        + 3;
    let hole_link = buffer.read_with(cx, |buf, cx| {
        let anchor = buf.text_snapshot().anchor_before(hole_offset);
        resolve_endpoint_link(
            &CustomLinkRequest {
                project: &project,
                buffer: &buffer,
                position: anchor,
            },
            cx,
        )
    });
    assert!(
        hole_link.is_none(),
        "interpolation holes must not be hijacked"
    );

    // GET disambiguates to GetAssignment (line 6 -> row 5).
    let get_offset = tests_source
        .find("GetAsync")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("GET assignment offset");
    let get_link = buffer
        .read_with(cx, |buf, cx| {
            let anchor = buf.text_snapshot().anchor_before(get_offset);
            resolve_endpoint_link(
                &CustomLinkRequest {
                    project: &project,
                    buffer: &buffer,
                    position: anchor,
                },
                cx,
            )
        })
        .expect("GET URL resolves");
    assert_eq!(get_link.targets.len(), 1);
    assert_eq!(get_link.targets[0].row, 5);

    // DELETE disambiguates to DeleteAssignment (line 12 -> row 11).
    let delete_offset = tests_source
        .find("DeleteAsync")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("DELETE assignment offset");
    let delete_link = buffer
        .read_with(cx, |buf, cx| {
            let anchor = buf.text_snapshot().anchor_before(delete_offset);
            resolve_endpoint_link(
                &CustomLinkRequest {
                    project: &project,
                    buffer: &buffer,
                    position: anchor,
                },
                cx,
            )
        })
        .expect("DELETE URL resolves");
    assert_eq!(delete_link.targets.len(), 1);
    assert_eq!(delete_link.targets[0].row, 11);

    // Non-HTTP strings (`e.Source == ...`) and WireMock `.WithPath(...)` return None.
    assert!(resolve_at("VendorSmart/api/v1", cx).is_none());
    let wiremock_offset = tests_source
        .find("WithPath")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("WireMock assignment offset");
    let wiremock_link = buffer.read_with(cx, |buf, cx| {
        let anchor = buf.text_snapshot().anchor_before(wiremock_offset);
        resolve_endpoint_link(
            &CustomLinkRequest {
                project: &project,
                buffer: &buffer,
                position: anchor,
            },
            cx,
        )
    });
    assert!(wiremock_link.is_none());

    // Subtle underline highlights are attached to the 3 matched HTTP client URLs.
    let highlight_count = editor.read_with(cx, |editor, cx| {
        editor
            .text_highlights(HighlightKey::DotnetEndpointLink, cx)
            .map(|(_, ranges)| ranges.len())
            .unwrap_or(0)
    });
    assert_eq!(highlight_count, 3);
}

#[gpui::test]
async fn non_dotnet_workspace_does_not_create_endpoint_index(cx: &mut TestAppContext) {
    let tree = json!({
        "notes.txt": "plain workspace",
        "a.cs": VENDORS,
    });
    let (_harness, project, _servers, cx) = setup_with_links_and_roslyn(cx, tree, None).await;
    settle(cx);

    let project_id = project.entity_id();
    let registered = project.read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx));
    assert!(registered.is_none());
}

#[gpui::test]
async fn endpoint_tooltip_link_and_cmd_click_navigate_to_endpoint_definition(
    cx: &mut TestAppContext,
) {
    let controller = concat!(
        "using Microsoft.AspNetCore.Mvc;\n",
        "[Route(\"api/v1/tickets\")]\n",
        "public class TicketsController : ControllerBase\n",
        "{\n",
        "    [HttpGet(\"{ticketUuid:guid}/assignment\")]\n",
        "    public IActionResult GetAssignment(Guid ticketUuid) => Ok();\n",
        "\n",
        "    [HttpPut(\"{ticketUuid:guid}/assignment\")]\n",
        "    public IActionResult UpdateAssignment(Guid ticketUuid) => Ok();\n",
        "}\n",
    );
    let tests_source = concat!(
        "public class TicketsTests\n",
        "{\n",
        "    public async Task Test(HttpClient client, Ticket ticket)\n",
        "    {\n",
        "        await client.PutAsJsonAsync($\"api/v1/tickets/{ticket.Uuid}/assignment\", new { });\n",
        "        await client.GetAsync($\"api/v1/tickets/{ticket.Uuid}/assignment\");\n",
        "    }\n",
        "}\n",
    );
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "TicketsController.cs": controller,
        },
        "Tests": {
            "Tests.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\" />",
            "TicketsTests.cs": tests_source,
        },
    });
    let (harness, project, _servers, cx) = setup_with_links_and_roslyn(cx, tree, None).await;
    let tests_editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Tests/TicketsTests.cs"),
        cx,
    )
    .await;
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();

    let buffer = tests_editor
        .read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
        .expect("singleton buffer");
    let put_offset = tests_source
        .find("PutAsJsonAsync")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("PUT assignment offset");
    let link = buffer
        .read_with(cx, |buf, cx| {
            let anchor = buf.text_snapshot().anchor_before(put_offset);
            resolve_endpoint_link(
                &CustomLinkRequest {
                    project: &project,
                    buffer: &buffer,
                    position: anchor,
                },
                cx,
            )
        })
        .expect("PUT link resolves");
    let tooltip = link.tooltip.expect("tooltip present");
    let uri_start = tooltip
        .find("](file://")
        .expect("markdown file link in tooltip")
        + 2;
    let uri_end = tooltip[uri_start..]
        .find(')')
        .map(|rel| uri_start + rel)
        .expect("closing paren for markdown link");
    let popup_uri = tooltip[uri_start..uri_end].to_string();
    assert!(popup_uri.contains("TicketsController.cs#L9"), "{popup_uri}");

    // 1. Clicking the link inside the popup navigates to TicketsController.cs line 9 (0-based row 8).
    cx.update(|window, cx| {
        editor::hover_popover::open_markdown_url(
            Some(harness.workspace.clone()),
            popup_uri.into(),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let active_editor = harness
        .workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("active editor after clicking popup link");
    let (opened_path, opened_row) = active_editor.update(cx, |editor, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        let path = buffer
            .read(cx)
            .file()
            .unwrap()
            .path()
            .as_unix_str()
            .to_string();
        let snapshot = editor.display_snapshot(cx);
        let row = editor
            .selections
            .newest::<text::Point>(&snapshot)
            .head()
            .row;
        (path, row)
    });
    assert_eq!(opened_path, "Api/TicketsController.cs");
    assert_eq!(opened_row, 8);

    // 2. Cmd+Click (secondary modifier click) directly on the URL string in TicketsTests.cs navigates to GetAssignment (row 5).
    let tests_editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Tests/TicketsTests.cs"),
        cx,
    )
    .await;
    cx.run_until_parked();
    let get_offset = tests_source
        .find("GetAsync")
        .and_then(|start| {
            tests_source[start..]
                .find("assignment")
                .map(|rel| start + rel + 2)
        })
        .expect("GET assignment offset");
    let click_position = tests_editor.update_in(cx, |editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        let point = snapshot
            .buffer_snapshot()
            .offset_to_point(editor::MultiBufferOffset(get_offset));
        let display_point = snapshot.point_to_display_point(point, language::Bias::Left);
        let text_origin = editor
            .test_text_origin()
            .expect("editor text origin painted");
        let pixel_point = editor
            .display_to_pixel_point(display_point, &snapshot, window, cx)
            .expect("display point in viewport");
        let line_height = editor
            .style(cx)
            .text
            .line_height_in_pixels(window.rem_size());
        gpui::point(
            text_origin.x + pixel_point.x + gpui::px(2.),
            text_origin.y + pixel_point.y + line_height / 2.,
        )
    });
    let secondary_modifiers = cx.update(|_, cx| gpui::Modifiers::secondary_key(cx));
    cx.simulate_click(click_position, secondary_modifiers);
    cx.run_until_parked();

    let active_editor = harness
        .workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .expect("active editor after Cmd+Click");
    let (opened_path, opened_row) = active_editor.update(cx, |editor, cx| {
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        let path = buffer
            .read(cx)
            .file()
            .unwrap()
            .path()
            .as_unix_str()
            .to_string();
        let snapshot = editor.display_snapshot(cx);
        let row = editor
            .selections
            .newest::<text::Point>(&snapshot)
            .head()
            .row;
        (path, row)
    });
    assert_eq!(opened_path, "Api/TicketsController.cs");
    assert_eq!(opened_row, 5);
}

#[gpui::test]
async fn endpoint_picker_filters_by_active_worktree(cx: &mut TestAppContext) {
    let first_controller = synthetic_controller("First", &[("HttpGet", "first/items".into())]);
    let second_controller = synthetic_controller("Second", &[("HttpGet", "second/orders".into())]);
    let (harness, cx) = setup(
        cx,
        vec![
            (
                path!("/first"),
                json!({
                    "First.slnx": "<Solution><Project Path=\"Api/Api.csproj\" /></Solution>",
                    "Api": {
                        "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
                        "FirstController.cs": first_controller,
                    },
                }),
            ),
            (
                path!("/second"),
                json!({
                    "Second.slnx": "<Solution><Project Path=\"Api2/Api2.csproj\" /></Solution>",
                    "Api2": {
                        "Api2.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
                        "SecondController.cs": second_controller,
                    },
                }),
            ),
        ],
    )
    .await;

    let project = harness
        .workspace
        .read_with(cx, |workspace, _| workspace.project().clone());
    let (wt1, wt2) = project.read_with(cx, |project, cx| {
        let mut worktrees = project.visible_worktrees(cx);
        let first = worktrees.next().expect("first worktree").read(cx).id();
        let second = worktrees.next().expect("second worktree").read(cx).id();
        (first, second)
    });

    let picker = open_picker(&harness.workspace, cx);
    type_query(&picker, "", cx);
    assert_eq!(rows(&picker, cx), vec!["GET first/items"]);

    project.update(cx, |project, cx| {
        project.set_active_worktree(wt2, cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(&picker, cx), vec!["GET second/orders"]);

    project.update(cx, |project, cx| {
        project.set_active_worktree(wt1, cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(&picker, cx), vec!["GET first/items"]);
}

const NEVER_RESOLVING_TREE_CONTROLLER: &str = "using Microsoft.AspNetCore.Mvc;\n[Route(ApiRoutes.Base)]\npublic class OrdersController : ControllerBase\n{\n    [HttpGet(\"{id}\")]\n    public IActionResult Get(int id) => Ok();\n}\n";

#[gpui::test]
async fn a_site_the_server_cannot_resolve_is_requested_once_until_its_file_or_the_server_changes(
    cx: &mut TestAppContext,
) {
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "Other.cs": "public class Other { }\n",
            "OrdersController.cs": NEVER_RESOLVING_TREE_CONTROLLER,
        },
    });
    let mock = MockRoslyn::default();
    let (harness, project, _servers, cx) =
        setup_with_links_and_roslyn(cx, tree, Some(mock.clone())).await;
    let _editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Api/OrdersController.cs"),
        cx,
    )
    .await;
    settle(cx);
    assert_eq!(mock.request_count("textDocument/hover"), 1);

    harness
        .fs
        .insert_file(
            path!("/root/Api/Other.cs"),
            b"public class Other { public int Field; }\n".to_vec(),
        )
        .await;
    settle(cx);
    assert_eq!(mock.request_count("textDocument/hover"), 1);

    harness
        .fs
        .insert_file(
            path!("/root/Api/OrdersController.cs"),
            format!("{NEVER_RESOLVING_TREE_CONTROLLER}// edited\n").into_bytes(),
        )
        .await;
    settle(cx);
    assert_eq!(mock.request_count("textDocument/hover"), 2);

    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            lsp_store.restart_all_language_servers(cx)
        });
    });
    settle(cx);
    assert_eq!(mock.request_count("textDocument/hover"), 3);
}

#[gpui::test]
async fn the_link_highlighter_does_not_rescan_an_unchanged_buffer_and_index(
    cx: &mut TestAppContext,
) {
    let tree = json!({
        "App.slnx": "<Solution />",
        "Api": {
            "Api.csproj": "<Project Sdk=\"Microsoft.NET.Sdk.Web\" />",
            "TicketsController.cs": "using Microsoft.AspNetCore.Mvc;\n[Route(\"api/v1/tickets\")]\npublic class TicketsController : ControllerBase\n{\n    [HttpGet(\"all\")]\n    public IActionResult All() => Ok();\n}\n",
        },
        "Tests": {
            "Tests.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\" />",
            "TicketsTests.cs": "public class TicketsTests\n{\n    public async Task Test(HttpClient client)\n    {\n        await client.GetAsync(\"api/v1/tickets/all\");\n    }\n}\n",
        },
    });
    let (harness, project, _servers, cx) = setup_with_links_and_roslyn(cx, tree, None).await;
    let editor = open_file_in_workspace(
        &harness.workspace,
        &project,
        path!("/root/Tests/TicketsTests.cs"),
        cx,
    )
    .await;
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();

    let scans = || crate::endpoint_links::HIGHLIGHT_SCANS.with(|scans| scans.get());
    let after_open = scans();
    assert!(after_open >= 1);

    let project_id = project.entity_id();
    let index = project
        .read_with(cx, |_, cx| EndpointIndexRegistry::get(project_id, cx))
        .expect("endpoint index attached");
    index.update(cx, |_, cx| cx.notify());
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert_eq!(scans(), after_open);

    editor.update_in(cx, |editor, window, cx| editor.insert("// x\n", window, cx));
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert_eq!(scans(), after_open + 1);
}
