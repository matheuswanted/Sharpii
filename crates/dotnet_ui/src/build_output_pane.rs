use std::{collections::VecDeque, time::Duration};

use gpui::{App, AppContext as _, Context, Entity, WeakEntity, Window, actions};
use settings::Settings as _;
use terminal::{Terminal, TerminalBuilder, terminal_settings::TerminalSettings};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use util::ResultExt as _;
use workspace::{Pane, Toast, Workspace, notifications::NotificationId};

actions!(
    dotnet,
    [
        /// Opens and focuses the Build Output terminal tab in the bottom dock.
        ShowBuildOutput,
    ]
);

const MAX_BUILD_OUTPUT_LINES: usize = 50_000;
const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
const TAB_TITLE: &str = "Build Output";

pub(crate) struct BuildOutputMissing;

/// Workspace-scoped reusable display-only terminal tab that streams live `dotnet` build, rebuild,
/// clean, and restore output without spawning an interactive shell.
pub(crate) struct BuildOutputPane {
    workspace: WeakEntity<Workspace>,
    terminal: Option<Entity<Terminal>>,
    view: WeakEntity<TerminalView>,
    lines: VecDeque<String>,
    pending_chunk: String,
    flush_task: Option<gpui::Task<()>>,
}

impl BuildOutputPane {
    pub(crate) fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self {
            workspace,
            terminal: None,
            view: WeakEntity::new_invalid(),
            lines: VecDeque::new(),
            pending_chunk: String::new(),
            flush_task: None,
        }
    }

    /// Formats a single build/restore output line with subtle ANSI severity coloring and CRLF.
    pub(crate) fn format_line(line: &str) -> String {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.contains(": error ") {
            format!("\x1b[31m{trimmed}\x1b[0m\r\n")
        } else if trimmed.contains(": warning ") {
            format!("\x1b[33m{trimmed}\x1b[0m\r\n")
        } else {
            format!("{trimmed}\r\n")
        }
    }

    pub(crate) fn begin_run(
        &mut self,
        title: &str,
        command_line: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.flush_task = None;
        self.pending_chunk.clear();
        self.lines.clear();

        self.push_history(format!("\x1b[1;36m=== {title} ===\x1b[0m\r\n"));
        if !command_line.is_empty() {
            self.push_history(format!("\x1b[2m$ {command_line}\x1b[0m\r\n"));
        }

        if let Some(window) = window {
            cx.defer_in(window, |this, window, cx| {
                this.ensure_tab_and_reveal(false, false, window, cx);
            });
        }
        self.replace_terminal_contents(cx);
    }

    pub(crate) fn append_line(&mut self, line: &str, cx: &mut Context<Self>) {
        let formatted = Self::format_line(line);
        self.push_history(formatted.clone());
        self.pending_chunk.push_str(&formatted);
        self.schedule_flush(cx);
    }

    pub(crate) fn append_info_line(&mut self, line: &str, cx: &mut Context<Self>) {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        let formatted = format!("{trimmed}\r\n");
        self.push_history(formatted.clone());
        self.pending_chunk.push_str(&formatted);
        self.schedule_flush(cx);
    }

    pub(crate) fn finish_run(&mut self, summary: &str, succeeded: bool, cx: &mut Context<Self>) {
        self.flush_task = None;
        let color = if succeeded { "32" } else { "31" };
        let footer = format!("\r\n\x1b[{color}m{summary}\x1b[0m\r\n");
        self.push_history(footer.clone());
        self.pending_chunk.push_str(&footer);
        self.flush_pending(cx);
    }

    pub(crate) fn reveal(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_tab_and_reveal(focus, true, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn history_text(&self) -> String {
        self.lines.iter().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn terminal(&self) -> Option<&Entity<Terminal>> {
        self.terminal.as_ref()
    }

    fn push_history(&mut self, formatted: String) {
        if self.lines.len() >= MAX_BUILD_OUTPUT_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(formatted);
    }

    fn schedule_flush(&mut self, cx: &mut Context<Self>) {
        if self.flush_task.is_some() || self.terminal.is_none() {
            return;
        }
        self.flush_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OUTPUT_FLUSH_INTERVAL).await;
            this.update(cx, |this, cx| {
                this.flush_task = None;
                this.flush_pending(cx);
            })
            .ok();
        }));
    }

    fn flush_pending(&mut self, cx: &mut Context<Self>) {
        if self.pending_chunk.is_empty() {
            return;
        }
        let chunk = std::mem::take(&mut self.pending_chunk);
        if let Some(terminal) = self.terminal.as_ref()
            && self.is_open(cx)
        {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(chunk.as_bytes(), cx);
                terminal.scroll_to_bottom();
            });
        }
    }

    fn replace_terminal_contents(&mut self, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminal.as_ref() else {
            return;
        };
        if !self.is_open(cx) {
            return;
        }
        let text: String = self.lines.iter().cloned().collect();
        self.pending_chunk.clear();
        terminal.update(cx, |terminal, cx| {
            terminal
                .replace_display_output(text.as_bytes(), cx)
                .log_err();
            terminal.scroll_to_bottom();
        });
    }

    fn is_open(&self, cx: &App) -> bool {
        let Some(terminal) = self.terminal.as_ref() else {
            return false;
        };
        self.view
            .upgrade()
            .is_some_and(|view| view.read(cx).terminal() == terminal)
    }

    fn is_in_a_pane(&self, workspace: &Workspace, cx: &App) -> bool {
        self.view.upgrade().is_some_and(|view| {
            workspace.panel::<TerminalPanel>(cx).is_some_and(|panel| {
                panel.read(cx).panes().into_iter().any(|pane| {
                    pane.read(cx)
                        .items()
                        .any(|item| item.item_id() == view.entity_id())
                })
            })
        })
    }

    fn ensure_tab_and_reveal(
        &mut self,
        focus: bool,
        toast_on_missing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prior_focus = (!focus).then(|| window.focused(cx)).flatten();
        let initial_text: String = self.lines.iter().cloned().collect();
        let mut created_or_reused = None;

        let ok = self.workspace.update(cx, |workspace, workspace_cx| {
            let Some(host) = terminal_host(
                workspace,
                self.view.upgrade().map(|view| view.entity_id()),
                workspace_cx,
            ) else {
                if toast_on_missing {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<BuildOutputMissing>(),
                            "The terminal panel is not available",
                        )
                        .autohide(),
                        workspace_cx,
                    );
                }
                return;
            };

            let view = if self.is_in_a_pane(workspace, workspace_cx)
                && let Some(existing_view) = self.view.upgrade()
            {
                existing_view
            } else {
                let settings = TerminalSettings::get_global(workspace_cx).clone();
                let builder = TerminalBuilder::new_display_only(
                    settings.cursor_shape,
                    settings.alternate_scroll,
                    settings.max_scroll_history_lines,
                    window.window_handle().window_id().as_u64(),
                    workspace_cx.background_executor(),
                    workspace.path_style(workspace_cx),
                );
                let terminal = workspace_cx.new(|cx| builder.subscribe(cx));
                if !initial_text.is_empty() {
                    terminal.update(workspace_cx, |terminal, cx| {
                        terminal
                            .replace_display_output(initial_text.as_bytes(), cx)
                            .log_err();
                        terminal.scroll_to_bottom();
                    });
                }
                let view = workspace_cx.new(|cx| {
                    let mut terminal_view = TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        None,
                        workspace.project().downgrade(),
                        window,
                        cx,
                    )
                    .with_read_only(true);
                    terminal_view.set_custom_title(Some(TAB_TITLE.to_string()), cx);
                    terminal_view
                });
                let weak_view = view.downgrade();
                host.update(workspace_cx, |pane, cx| {
                    pane.add_item(Box::new(view.clone()), true, focus, None, window, cx);
                });
                created_or_reused = Some((terminal, weak_view));
                view
            };

            if focus {
                workspace.focus_panel::<TerminalPanel>(window, workspace_cx);
            } else {
                workspace.open_panel::<TerminalPanel>(window, workspace_cx);
            }

            if let Some(host) = terminal_host(workspace, Some(view.entity_id()), workspace_cx) {
                host.update(workspace_cx, |pane, cx| {
                    let index = pane
                        .items()
                        .position(|item| item.item_id() == view.entity_id());
                    if let Some(index) = index {
                        pane.activate_item(index, focus, focus, window, cx);
                    }
                });
            }
        });

        if ok.is_err() {
            return;
        }
        if let Some((terminal, weak_view)) = created_or_reused {
            self.terminal = Some(terminal);
            self.view = weak_view;
            self.pending_chunk.clear();
        }
        if let Some(prior_focus) = prior_focus {
            window.focus(&prior_focus, cx);
        }
    }
}

fn terminal_host(
    workspace: &Workspace,
    item: Option<gpui::EntityId>,
    cx: &gpui::App,
) -> Option<Entity<Pane>> {
    let panel = workspace.panel::<TerminalPanel>(cx)?;
    let panel = panel.read(cx);
    let panes = panel.panes();
    item.and_then(|item| {
        panes
            .iter()
            .find(|pane| pane.read(cx).items().any(|held| held.item_id() == item))
    })
    .or_else(|| panes.first())
    .map(|pane| (*pane).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_line_highlights_errors_and_warnings() {
        assert_eq!(
            BuildOutputPane::format_line("Program.cs(10,5): error CS0103: Name does not exist\n"),
            "\x1b[31mProgram.cs(10,5): error CS0103: Name does not exist\x1b[0m\r\n"
        );
        assert_eq!(
            BuildOutputPane::format_line("Program.cs(4,2): warning CS8618: Nullable\r\n"),
            "\x1b[33mProgram.cs(4,2): warning CS8618: Nullable\x1b[0m\r\n"
        );
        assert_eq!(
            BuildOutputPane::format_line("  Determining projects to restore..."),
            "  Determining projects to restore...\r\n"
        );
    }
}
