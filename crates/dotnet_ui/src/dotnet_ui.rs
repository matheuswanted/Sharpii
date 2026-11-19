mod test_lens;

use gpui::App;

pub fn init(cx: &mut App) {
    editor::register_client_command_handler(test_lens::handle_client_command, cx);
}
