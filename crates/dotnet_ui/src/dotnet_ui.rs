mod launch_profiles;
mod solution_view;
mod test_lens;
#[cfg(test)]
mod test_support;

use gpui::App;

pub fn init(cx: &mut App) {
    editor::register_client_command_handler(test_lens::handle_client_command, cx);
}

pub use dotnet::{LaunchSelection, ProjectFilesMode, RowState};
pub use launch_profiles::{LaunchProfiles, render_launch_control};
pub use solution_view::{
    LayoutRequest, RootToggle, RowInfo, RowRole, SelectChoice, SolutionChoice, SolutionLayouts,
    SolutionView, extend_context_menu, open_project_file, project_icon, render_root_toggle,
    root_label, solution_icon,
};
