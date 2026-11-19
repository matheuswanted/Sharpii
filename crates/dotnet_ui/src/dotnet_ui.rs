mod solution_view;
mod test_lens;

use gpui::App;

pub fn init(cx: &mut App) {
    editor::register_client_command_handler(test_lens::handle_client_command, cx);
}

pub use dotnet::{ProjectFilesMode, RowState};
pub use solution_view::{
    LayoutRequest, RootToggle, RowInfo, RowRole, SelectChoice, SolutionChoice, SolutionLayouts,
    SolutionView, extend_context_menu, open_project_file, project_icon, render_root_toggle,
    root_label, solution_icon,
};
