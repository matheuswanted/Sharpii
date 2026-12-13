use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash as _, Hasher as _},
};

use collections::HashMap;
use dotnet::{TestRowKey, restored_display_offset, to_crlf};
use gpui::{App, AppContext as _, Context, Entity, WeakEntity, Window};
use settings::Settings as _;
use terminal::{Terminal, TerminalBuilder, terminal_settings::TerminalSettings};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use util::ResultExt as _;
use workspace::{Pane, Toast, Workspace, notifications::NotificationId};

/// How many rows keep the place the user had scrolled to.
const MAX_REMEMBERED_ROWS: usize = 64;

/// What the result pane is about: a row of the tree, or the raw output of a project's last run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetailsTarget {
    Row(TestRowKey),
    /// The csproj path of the project.
    Output(String),
}

/// What a Copy action puts on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyKind {
    Message,
    Stack,
    Output,
}

pub(crate) struct ResultPaneMissing;

struct Shown {
    target: DetailsTarget,
    title: String,
    text_hash: u64,
    /// Lines of a run output written so far, counted from the first line the log ever had.
    appended_lines: usize,
}

/// The terminal tab that shows a transcript or a run output, and nothing else: it knows nothing
/// about runs. The terminal has no process behind it; it is fed text.
pub(crate) struct ResultPane {
    terminal: Entity<Terminal>,
    view: WeakEntity<TerminalView>,
    shown: Option<Shown>,
    /// The distance from the top of the transcript of each row the user scrolled, so that a re-run
    /// or a trip to another row comes back to the same place.
    offsets: HashMap<TestRowKey, usize>,
}

impl ResultPane {
    /// Builds the display-only terminal and the read-only view and adds the view as a tab to the
    /// terminal panel's first pane. The dock is not opened here (`reveal` does), so the panel is
    /// never empty when it becomes active and so spawns no shell. `None`, and a toast, when the
    /// workspace has no terminal panel. Called only from inside a Workspace update.
    pub(crate) fn open(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<ResultPane> {
        let Some(host) = terminal_host(workspace, None, cx) else {
            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<ResultPaneMissing>(),
                    "The terminal panel is not available",
                )
                .autohide(),
                cx,
            );
            return None;
        };
        let settings = TerminalSettings::get_global(cx).clone();
        let builder = TerminalBuilder::new_display_only(
            settings.cursor_shape,
            settings.alternate_scroll,
            settings.max_scroll_history_lines,
            window.window_handle().window_id().as_u64(),
            cx.background_executor(),
            workspace.path_style(cx),
        );
        let terminal = cx.new(|cx| builder.subscribe(cx));
        let view = cx.new(|cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.weak_handle(),
                None,
                workspace.project().downgrade(),
                window,
                cx,
            )
            .with_read_only(true)
        });
        let weak_view = view.downgrade();
        host.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, false, None, window, cx);
        });
        Some(ResultPane {
            terminal,
            view: weak_view,
            shown: None,
            offsets: HashMap::default(),
        })
    }

    /// The tab is alive: the user may have closed it, and then the view is gone, or is about to be.
    pub(crate) fn is_open(&self, cx: &App) -> bool {
        self.view
            .upgrade()
            .is_some_and(|view| view.read(cx).terminal() == &self.terminal)
    }

    /// A pane of the terminal panel holds the tab.
    pub(crate) fn is_in_a_pane(&self, workspace: &Workspace, cx: &App) -> bool {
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

    #[cfg(test)]
    pub(crate) fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    /// Replaces the text when it differs from what is shown. Remembers where the Row target it
    /// leaves was scrolled to and goes back there when it enters a Row target it knows; a Row
    /// target nobody scrolled starts at the top, a run output at its end.
    pub(crate) fn show(
        &mut self,
        target: &DetailsTarget,
        title: &str,
        text: &str,
        appended_lines: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let text_hash = hasher.finish();
        if let Some(shown) = &mut self.shown
            && shown.target == *target
            && shown.text_hash == text_hash
            && shown.appended_lines == appended_lines
        {
            if shown.title != title {
                shown.title = title.to_string();
                self.set_title(title, cx);
            }
            return;
        }
        self.remember_position(window, cx);
        self.terminal
            .update(cx, |terminal, cx| {
                terminal.replace_display_output(to_crlf(text).as_bytes(), cx)
            })
            .log_err();
        match target {
            DetailsTarget::Row(key) => {
                let saved = self.offsets.get(key).copied();
                self.terminal.update(cx, |terminal, _| match saved {
                    Some(distance) => {
                        let offset = restored_display_offset(
                            distance,
                            terminal.viewport_lines(),
                            terminal.total_lines(),
                        );
                        terminal.scroll_up_by(offset);
                    }
                    None => terminal.scroll_to_top(),
                });
            }
            DetailsTarget::Output(_) => {
                self.terminal
                    .update(cx, |terminal, _| terminal.scroll_to_bottom());
            }
        }
        self.set_title(title, cx);
        self.shown = Some(Shown {
            target: target.clone(),
            title: title.to_string(),
            text_hash,
            appended_lines,
        });
    }

    /// A run output that grows: the lines are written after what is there, all in one write.
    pub(crate) fn append_run_lines(&mut self, lines: &[String], cx: &mut App) {
        if lines.is_empty() {
            return;
        }
        let mut text = lines.join("\n");
        text.push('\n');
        self.terminal.update(cx, |terminal, cx| {
            terminal.write_output(text.as_bytes(), cx)
        });
        if let Some(shown) = &mut self.shown {
            shown.appended_lines += lines.len();
        }
    }

    /// How many lines of the run output are in the terminal, when it shows one.
    pub(crate) fn appended_lines(&self) -> Option<usize> {
        self.shown
            .as_ref()
            .filter(|shown| matches!(shown.target, DetailsTarget::Output(_)))
            .map(|shown| shown.appended_lines)
    }

    pub(crate) fn current_target(&self) -> Option<&DetailsTarget> {
        self.shown.as_ref().map(|shown| &shown.target)
    }

    /// Makes the tab the active one of its pane. The dock is opened when it is closed, and left
    /// alone when it is open with another panel active (the debugger, during a Debug run): the
    /// tab is ready when the user switches. `focus` always shows the terminal panel and focuses
    /// the tab.
    pub(crate) fn reveal(
        &self,
        workspace: &mut Workspace,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(view) = self.view.upgrade() else {
            return;
        };
        if focus {
            workspace.focus_panel::<TerminalPanel>(window, cx);
        } else if should_open_dock(workspace, cx) {
            workspace.open_panel::<TerminalPanel>(window, cx);
        }
        if let Some(host) = terminal_host(workspace, Some(view.entity_id()), cx) {
            host.update(cx, |pane, cx| {
                let index = pane
                    .items()
                    .position(|item| item.item_id() == view.entity_id());
                if let Some(index) = index {
                    pane.activate_item(index, focus, focus, window, cx);
                }
            });
        }
    }

    fn set_title(&self, title: &str, cx: &mut App) {
        if let Some(view) = self.view.upgrade() {
            view.update(cx, |view, cx| {
                view.set_custom_title(Some(title.to_string()), cx)
            });
        }
    }

    /// Saves the distance from the top of the Row target on show, as the terminal last painted it.
    fn remember_position(&mut self, window: &mut Window, cx: &mut App) {
        let Some(DetailsTarget::Row(key)) = self.shown.as_ref().map(|shown| shown.target.clone())
        else {
            return;
        };
        let (scrollable, distance) = self.terminal.update(cx, |terminal, cx| {
            terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
            let content = terminal.last_content();
            let scrollable = content.total_lines.saturating_sub(content.screen_lines);
            (
                scrollable,
                scrollable.saturating_sub(content.display_offset),
            )
        });
        if scrollable == 0 {
            return;
        }
        if self.offsets.len() >= MAX_REMEMBERED_ROWS && !self.offsets.contains_key(&key) {
            self.offsets.clear();
        }
        if distance == 0 {
            self.offsets.remove(&key);
        } else {
            self.offsets.insert(key, distance);
        }
    }
}

/// The pane of the terminal panel that holds the tab `item`, else its first pane. `None` when the
/// workspace has no terminal panel.
fn terminal_host(
    workspace: &Workspace,
    item: Option<gpui::EntityId>,
    cx: &App,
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

/// The terminal panel's dock is opened when it is closed; one that is open with some other panel
/// showing is left as it is.
fn should_open_dock(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .all_docks()
        .into_iter()
        .find(|dock| dock.read(cx).panel::<TerminalPanel>().is_some())
        .is_some_and(|dock| !dock.read(cx).is_open())
}
