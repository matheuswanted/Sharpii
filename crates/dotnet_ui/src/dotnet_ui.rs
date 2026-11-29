mod build_output_pane;
mod build_problems;
mod build_problems_panel;
#[cfg(test)]
mod build_problems_tests;
mod endpoint_index;
mod endpoint_links;
mod endpoint_lsp;
mod endpoint_picker;
#[cfg(test)]
mod endpoint_tests;
mod launch_profiles;
mod migrations;
#[cfg(test)]
mod migrations_tests;
mod namespace_sync;
#[cfg(test)]
mod namespace_sync_tests;
mod new_project;
#[cfg(test)]
mod new_project_tests;
mod new_type;
#[cfg(test)]
mod new_type_tests;
mod nuget_client;
mod nuget_page;
#[cfg(test)]
mod nuget_tests;
mod restore;
#[cfg(test)]
mod restore_tests;
mod result_pane;
mod search_everywhere;
#[cfg(test)]
mod search_everywhere_tests;
mod snippets;
mod solution_edit;
#[cfg(test)]
mod solution_edit_tests;
mod solution_view;
mod test_lens;
mod test_marks;
mod test_panel;
mod test_problems;
mod test_runner;
#[cfg(test)]
mod test_support;

use gpui::App;

pub fn init(cx: &mut App) {
    editor::register_client_command_handler(test_lens::handle_client_command, cx);
    editor::register_code_lens_decorator(test_marks::decorate, cx);
    cx.set_global(test_runner::TestLauncher(std::sync::Arc::new(
        test_runner::SystemLauncher,
    )));
    test_panel::init(cx);
    endpoint_links::init(cx);
    endpoint_picker::init(cx);
    search_everywhere::init(cx);
    build_problems::init(cx);
    build_problems_panel::init(cx);
    migrations::init(cx);
    namespace_sync::init(cx);
    new_project::init(cx);
    new_type::init(cx);
    nuget_page::init(cx);
    snippets::init(cx);
}

pub use build_output_pane::ShowBuildOutput;
#[cfg(any(test, feature = "test-support"))]
pub use build_problems::{BuildAction, RunBuildAction};
pub use build_problems::{BuildTarget, has_dotnet_root};
pub use build_problems_panel::{BuildProblemsPanel, ToggleBuildProblemsFocus};
pub use dotnet::{LaunchSelection, ProjectFilesMode, RowState, effective_solution};
pub use launch_profiles::{
    DebugProfile, LaunchProfiles, RunProfile, SelectLaunchProfile, ToggleSolutionView,
    render_launch_control,
};
pub use namespace_sync::{
    AdjustNamespaces, adjust_namespaces_for_path, prompt_namespace_sync_after_move,
};
pub use new_project::{NewProject, NewSolution};
pub use new_type::{
    NewCSharpFile, NewClass, NewEnum, NewInterface, NewRecord, NewStruct,
    open_new_csharp_file_modal,
};
pub use nuget_page::ManageNugetPackages;
pub use solution_view::{
    DependencyRow, LayoutRequest, RootToggle, RowInfo, RowRole, SelectChoice, SolutionChoice,
    SolutionEntry, SolutionLayouts, SolutionView, activate_dependency, extend_context_menu,
    extend_row_menu, has_virtual_row_menu, launch_sources, missing_path, open_project_file,
    open_solution_file, package_label, project_icon, render_root_toggle, root_label,
    root_solution_file, solution_icon, virtual_row_menu,
};
pub use test_panel::{TestPanel, run_project_tests};
