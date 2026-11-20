mod build_problems;
#[cfg(test)]
mod build_problems_tests;
mod endpoint_index;
mod endpoint_picker;
#[cfg(test)]
mod endpoint_tests;
mod launch_profiles;
mod restore;
#[cfg(test)]
mod restore_tests;
mod solution_view;
mod test_details;
mod test_lens;
mod test_panel;
mod test_runner;
#[cfg(test)]
mod test_support;

use gpui::App;

pub fn init(cx: &mut App) {
    editor::register_client_command_handler(test_lens::handle_client_command, cx);
    cx.set_global(test_runner::TestLauncher(std::sync::Arc::new(
        test_runner::SystemLauncher,
    )));
    test_panel::init(cx);
    endpoint_picker::init(cx);
    build_problems::init(cx);
}

pub use dotnet::{LaunchSelection, ProjectFilesMode, RowState};
pub use launch_profiles::{LaunchProfiles, render_launch_control};
pub use solution_view::{
    LayoutRequest, RootToggle, RowInfo, RowRole, SelectChoice, SolutionChoice, SolutionLayouts,
    SolutionView, extend_context_menu, open_project_file, project_icon, render_root_toggle,
    root_label, solution_icon,
};
pub use test_panel::TestPanel;
