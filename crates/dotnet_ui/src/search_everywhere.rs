use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use dotnet::EndpointQuery;
use editor::{Bias, Editor, SelectionEffects, scroll::Autoscroll, styled_runs_for_code_label};
use file_icons::FileIcons;
use fuzzy::{StringMatch, StringMatchCandidate};
use fuzzy_nucleo::{MaxResults, PathMatch, PathMatchOptions};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    HighlightStyle, Render, SharedString, StyledText, Subscription, Task, TaskExt as _, TextStyle,
    WeakEntity, Window, actions, relative, rems,
};
use picker::{ErasedEditor, Picker, PickerDelegate, PreviewUpdate};
use project::{PathMatchCandidateSet, Project, ProjectPath, Symbol, WorktreeId, lsp_store};
use settings::{Settings, SettingsStore};
use theme_settings::ThemeSettings;
use ui::{
    Divider, HighlightedLabel, LabelLike, ListItem, ListItemSpacing, ListSubHeader, prelude::*,
};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{MAX_RECENT_SELECTIONS, ModalView, Workspace, item::PreviewTabsSettings};

use crate::{
    build_problems::has_dotnet_root,
    endpoint_index::{EndpointIndex, EndpointSnapshot, IndexStatus},
    endpoint_picker::{
        EndpointMatch, active_worktree_filter, browse_endpoints, endpoint_empty_text,
        endpoint_path, endpoint_row, open_endpoint, search_endpoints,
    },
    restore::{ROSLYN_SERVER_NAME, RoslynHost},
};

actions!(
    dotnet,
    [
        /// Opens Search Everywhere: one query for types, symbols, files and endpoints.
        SearchEverywhere,
        /// Switches Search Everywhere to the next tab.
        SearchEverywhereNextTab,
        /// Switches Search Everywhere to the previous tab.
        SearchEverywherePreviousTab
    ]
);

const SYMBOL_DEBOUNCE: Duration = Duration::from_millis(100);
const SYMBOL_LIMIT: usize = 100;
/// Rows of one section on the All tab, before "N more…".
const SYMBOL_SECTION_CAP: usize = 5;
const FILE_SECTION_CAP: usize = 10;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        // Created with the workspace so that it sees every language server start.
        RoslynHost::get_or_create(workspace.project(), cx);
        let held_index: Rc<RefCell<Option<Entity<EndpointIndex>>>> = Rc::new(RefCell::new(None));
        workspace.register_action(move |workspace, _: &SearchEverywhere, window, cx| {
            // Another dialog keeps what was typed into it: a double Shift there opens nothing.
            if workspace.has_active_modal(window, cx)
                && workspace
                    .active_modal::<SearchEverywhereModal>(cx)
                    .is_none()
            {
                return;
            }
            let project = workspace.project().clone();
            let roslyn = RoslynHost::get_or_create(&project, cx);
            let is_dotnet = has_dotnet_root(project.read(cx), cx);
            if is_dotnet {
                roslyn.update(cx, |roslyn, cx| roslyn.ensure_started(&project, cx));
            }
            let index = is_dotnet.then(|| {
                held_index
                    .borrow_mut()
                    .get_or_insert_with(|| EndpointIndex::get_or_create(project.clone(), cx))
                    .clone()
            });
            let recent_files = workspace
                .recent_navigation_history(Some(MAX_RECENT_SELECTIONS), cx)
                .into_iter()
                .map(|(project_path, _)| project_path)
                .collect();
            let weak_workspace = cx.entity().downgrade();
            workspace.toggle_modal(window, cx, move |window, cx| {
                SearchEverywhereModal::new(
                    weak_workspace,
                    project,
                    index,
                    roslyn,
                    recent_files,
                    window,
                    cx,
                )
            });
        });
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tab {
    All,
    Types,
    Symbols,
    Files,
    Endpoints,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::All => "All",
            Tab::Types => "Types",
            Tab::Symbols => "Symbols",
            Tab::Files => "Files",
            Tab::Endpoints => "Endpoints",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Tab::All => "Search everywhere...",
            Tab::Types => "Search types...",
            Tab::Symbols => "Search symbols...",
            Tab::Files => "Search files...",
            Tab::Endpoints => "Find endpoint by URL or path...",
        }
    }

    fn includes_symbols(self) -> bool {
        matches!(self, Tab::All | Tab::Types | Tab::Symbols)
    }

    fn includes_files(self) -> bool {
        matches!(self, Tab::All | Tab::Files)
    }

    fn includes_endpoints(self) -> bool {
        matches!(self, Tab::All | Tab::Endpoints)
    }
}

#[derive(Clone)]
pub(crate) enum Row {
    Header(SharedString),
    Endpoint {
        found: EndpointMatch,
        snapshot: Arc<EndpointSnapshot>,
    },
    Symbol {
        symbol: Symbol,
        /// Byte offsets in `symbol.label.text`.
        positions: Vec<usize>,
    },
    File(PathMatch),
    /// The last row of a capped section on the All tab; confirming it opens that section's tab.
    More {
        tab: Tab,
        count: usize,
    },
    Notice(SharedString),
}

impl Row {
    fn is_selectable(&self) -> bool {
        !matches!(self, Row::Header(_) | Row::Notice(_))
    }

    /// What identifies the row across rebuilds, so the selection can stay on it.
    fn key(&self) -> Option<String> {
        match self {
            Row::Header(_) | Row::Notice(_) => None,
            Row::Endpoint { found, snapshot } => {
                let indexed = snapshot.endpoints.get(found.endpoint)?;
                let origin = snapshot.origins.get(found.endpoint)?;
                Some(format!(
                    "endpoint {} {} {} {}",
                    origin.abs_path.display(),
                    indexed.endpoint.line,
                    indexed.endpoint.verb,
                    indexed.endpoint.route_template
                ))
            }
            Row::Symbol { symbol, .. } => Some(format!(
                "symbol {} {:?} {:?}",
                symbol.label.text, symbol.path, symbol.range.start
            )),
            Row::File(found) => Some(format!(
                "file {} {}",
                found.worktree_id,
                found.path.as_unix_str()
            )),
            Row::More { tab, .. } => Some(format!("more {tab:?}")),
        }
    }
}

pub(crate) struct SearchEverywhereModal {
    pub(crate) picker: Entity<Picker<SearchEverywhereDelegate>>,
    picker_focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ModalView for SearchEverywhereModal {}

impl EventEmitter<DismissEvent> for SearchEverywhereModal {}

impl Focusable for SearchEverywhereModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.picker_focus_handle.clone()
    }
}

impl SearchEverywhereModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        index: Option<Entity<EndpointIndex>>,
        roslyn: Entity<RoslynHost>,
        recent_files: Vec<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = SearchEverywhereDelegate::new(
            cx.entity().downgrade(),
            workspace,
            project.clone(),
            index.clone(),
            roslyn.clone(),
            recent_files,
        );
        let preview = picker_preview::editor_preview(project.clone(), window, cx);
        let picker = cx.new(|cx| {
            Picker::list_with_preview(delegate, preview, window, cx).initial_width(rems(48.))
        });
        let picker_focus_handle = picker.focus_handle(cx);

        let mut subscriptions = vec![
            cx.subscribe_in(
                &project,
                window,
                |this, _, event: &project::Event, window, cx| match event {
                    project::Event::ActiveWorktreeChanged(_) => this.refresh(window, cx),
                    project::Event::LanguageServerAdded(..)
                    | project::Event::LanguageServerRemoved(_) => this.refresh_symbols(window, cx),
                    _ => {}
                },
            ),
            cx.observe_in(&roslyn, window, |this, _, window, cx| {
                this.refresh_symbols(window, cx)
            }),
        ];
        if let Some(index) = &index {
            subscriptions.push(cx.observe_in(index, window, |this, _, window, cx| {
                this.refresh(window, cx)
            }));
        }
        Self {
            picker,
            picker_focus_handle,
            _subscriptions: subscriptions,
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker
            .update(cx, |picker, cx| picker.refresh(window, cx));
    }

    /// A language server came, went or finished loading: when that changes what the symbol
    /// tabs can say, the query is asked again without the user typing.
    fn refresh_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            if picker.delegate.symbol_state(cx) == picker.delegate.symbol_state {
                return;
            }
            picker.delegate.symbols_for = None;
            picker.delegate.symbol_request = None;
            picker.refresh(window, cx);
        });
    }

    fn cycle_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            let tabs = picker.delegate.tabs();
            let position = tabs
                .iter()
                .position(|tab| *tab == picker.delegate.tab)
                .unwrap_or(0);
            let next = (position as isize + step).rem_euclid(tabs.len() as isize) as usize;
            select_tab(picker, tabs[next], window, cx);
        });
    }

    fn next_tab(
        &mut self,
        _: &SearchEverywhereNextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_tab(1, window, cx);
    }

    fn previous_tab(
        &mut self,
        _: &SearchEverywherePreviousTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_tab(-1, window, cx);
    }
}

impl Render for SearchEverywhereModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("SearchEverywhere")
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::previous_tab))
            .child(self.picker.clone())
    }
}

/// Makes `tab` the one that is searched, keeping the query, and keeps the focus in the query box.
fn select_tab(
    picker: &mut Picker<SearchEverywhereDelegate>,
    tab: Tab,
    window: &mut Window,
    cx: &mut Context<Picker<SearchEverywhereDelegate>>,
) {
    if picker.delegate.set_tab(tab) {
        picker.refresh_placeholder(window, cx);
        picker.refresh(window, cx);
    }
    picker.focus(window, cx);
}

pub(crate) struct SearchEverywhereDelegate {
    search: WeakEntity<SearchEverywhereModal>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    /// Present when the project has a .NET root; without it the Endpoints tab does not exist.
    index: Option<Entity<EndpointIndex>>,
    roslyn: Entity<RoslynHost>,
    recent_files: Vec<ProjectPath>,
    pub(crate) tab: Tab,
    query: String,
    /// Set when the query or the tab changed: the selection moves to the first row once the new
    /// results are in. Results that only grow (symbols arriving) keep the selected row.
    pending_reset: bool,
    snapshot: Arc<EndpointSnapshot>,
    endpoint_matches: Vec<EndpointMatch>,
    file_matches: Vec<PathMatch>,
    file_cancel: Arc<AtomicBool>,
    /// What the language servers answered for `symbols_for`; later queries filter it until the
    /// answer to theirs arrives.
    symbols: Vec<Symbol>,
    pub(crate) symbols_for: Option<String>,
    symbol_matches: Vec<(Symbol, Vec<usize>)>,
    /// The query whose answer is awaited (debounce included). An answer for any other is dropped.
    pub(crate) symbol_request: Option<String>,
    symbol_failed: bool,
    symbol_state: SymbolState,
    symbol_task: Task<()>,
    show_worktree_root_name: bool,
    pub(crate) rows: Vec<Row>,
    selected_index: usize,
}

impl SearchEverywhereDelegate {
    fn new(
        search: WeakEntity<SearchEverywhereModal>,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        index: Option<Entity<EndpointIndex>>,
        roslyn: Entity<RoslynHost>,
        recent_files: Vec<ProjectPath>,
    ) -> Self {
        Self {
            search,
            workspace,
            project,
            index,
            roslyn,
            recent_files,
            tab: Tab::All,
            query: String::new(),
            pending_reset: true,
            snapshot: Arc::default(),
            endpoint_matches: Vec::new(),
            file_matches: Vec::new(),
            file_cancel: Arc::default(),
            symbols: Vec::new(),
            symbols_for: None,
            symbol_matches: Vec::new(),
            symbol_request: None,
            symbol_failed: false,
            symbol_state: SymbolState::Ready,
            symbol_task: Task::ready(()),
            show_worktree_root_name: false,
            rows: Vec::new(),
            selected_index: 0,
        }
    }

    pub(crate) fn tabs(&self) -> &'static [Tab] {
        if self.index.is_some() {
            &[
                Tab::All,
                Tab::Types,
                Tab::Symbols,
                Tab::Files,
                Tab::Endpoints,
            ]
        } else {
            &[Tab::All, Tab::Types, Tab::Symbols, Tab::Files]
        }
    }

    fn set_tab(&mut self, tab: Tab) -> bool {
        if self.tab == tab || !self.tabs().contains(&tab) {
            return false;
        }
        self.tab = tab;
        self.pending_reset = true;
        true
    }

    fn dismiss(&self, cx: &mut Context<Picker<Self>>) {
        self.search
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn query_is_empty(&self) -> bool {
        self.query.trim().is_empty()
    }

    /// What the language servers of the project can do for `workspace/symbol` right now.
    fn symbol_state(&self, cx: &App) -> SymbolState {
        let project = self.project.read(cx);
        let roslyn = self.roslyn.read(cx);
        let lsp_store = project.lsp_store().read(cx);
        let mut loading = false;
        for (id, status) in lsp_store.language_server_statuses() {
            match lsp_store.language_server_for_id(id) {
                // Servers of a remote project cannot be asked, so they count as capable.
                None => return SymbolState::Ready,
                Some(server) => {
                    let provides = match server.capabilities().workspace_symbol_provider {
                        Some(lsp::OneOf::Left(supported)) => supported,
                        Some(lsp::OneOf::Right(_)) => true,
                        None => false,
                    };
                    if !provides {
                        continue;
                    }
                    if status.name.0.as_ref() == ROSLYN_SERVER_NAME && !roslyn.is_loaded(id) {
                        loading = true;
                    } else {
                        return SymbolState::Ready;
                    }
                }
            }
        }
        if loading {
            SymbolState::Loading
        } else if roslyn.is_starting() {
            SymbolState::Starting
        } else {
            SymbolState::Missing
        }
    }

    fn symbol_notice(&self) -> Option<SharedString> {
        let waiting = match self.symbol_state {
            SymbolState::Missing => {
                return matches!(self.tab, Tab::Types | Tab::Symbols)
                    .then(|| "No language server in this project provides symbols.".into());
            }
            SymbolState::Starting => Some("Starting the C# language server…"),
            SymbolState::Loading => Some("Loading the solution…"),
            SymbolState::Ready => None,
        };
        if let Some(text) = waiting {
            return (matches!(self.tab, Tab::Types | Tab::Symbols)
                || (self.tab == Tab::All && !self.query_is_empty()))
            .then(|| text.into());
        }
        if self.query_is_empty() {
            None
        } else if self.symbol_failed {
            Some("Symbol search failed. See the log.".into())
        } else if self.symbol_request.is_some() {
            Some("Searching symbols...".into())
        } else {
            None
        }
    }

    fn rebuild_rows(&mut self) {
        let selected_key = if self.pending_reset {
            None
        } else {
            self.rows.get(self.selected_index).and_then(|row| row.key())
        };

        let tab = self.tab;
        let sectioned = tab == Tab::All;
        let mut rows = Vec::new();
        let mut push_section =
            |title: &str, section_tab: Tab, items: Vec<Row>, cap: usize, extra: Option<Row>| {
                if items.is_empty() && extra.is_none() {
                    return;
                }
                if !sectioned {
                    rows.extend(items);
                } else {
                    let hidden = items.len().saturating_sub(cap);
                    rows.push(Row::Header(title.to_string().into()));
                    rows.extend(items.into_iter().take(cap));
                    if hidden > 0 {
                        rows.push(Row::More {
                            tab: section_tab,
                            count: hidden,
                        });
                    }
                }
                rows.extend(extra);
            };

        let endpoints = self
            .endpoint_matches
            .iter()
            .map(|found| Row::Endpoint {
                found: found.clone(),
                snapshot: self.snapshot.clone(),
            })
            .collect();
        push_section(
            "Endpoints",
            Tab::Endpoints,
            endpoints,
            SYMBOL_SECTION_CAP,
            None,
        );

        let notice = self.symbol_notice().map(Row::Notice);
        let symbol_rows = |wanted: bool| -> Vec<Row> {
            self.symbol_matches
                .iter()
                .filter(|(symbol, _)| is_type(symbol) == wanted)
                .map(|(symbol, positions)| Row::Symbol {
                    symbol: symbol.clone(),
                    positions: positions.clone(),
                })
                .collect()
        };
        match tab {
            Tab::All => {
                push_section(
                    "Types",
                    Tab::Types,
                    symbol_rows(true),
                    SYMBOL_SECTION_CAP,
                    None,
                );
                push_section(
                    "Symbols",
                    Tab::Symbols,
                    symbol_rows(false),
                    SYMBOL_SECTION_CAP,
                    notice,
                );
            }
            Tab::Types => push_section("Types", Tab::Types, symbol_rows(true), 0, notice),
            Tab::Symbols => push_section(
                "Symbols",
                Tab::Symbols,
                self.symbol_matches
                    .iter()
                    .map(|(symbol, positions)| Row::Symbol {
                        symbol: symbol.clone(),
                        positions: positions.clone(),
                    })
                    .collect(),
                0,
                notice,
            ),
            Tab::Files | Tab::Endpoints => {}
        }

        let files = self.file_matches.iter().cloned().map(Row::File).collect();
        let files_title = if self.query_is_empty() {
            "Recent files"
        } else {
            "Files"
        };
        push_section(files_title, Tab::Files, files, FILE_SECTION_CAP, None);

        self.rows = rows;
        self.selected_index = selected_key
            .and_then(|key| {
                self.rows
                    .iter()
                    .position(|row| row.key().as_ref() == Some(&key))
            })
            .or_else(|| self.rows.iter().position(Row::is_selectable))
            .unwrap_or(0);
    }

    fn recent_file_matches(&self, cx: &App) -> Vec<PathMatch> {
        let project = self.project.read(cx);
        let include_root_name = !should_hide_root(project, cx);
        self.recent_files
            .iter()
            .filter(|project_path| {
                project
                    .entry_for_path(project_path, cx)
                    .is_some_and(|entry| entry.is_file())
            })
            .filter_map(|project_path| {
                let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
                let path_prefix = if include_root_name {
                    Arc::from(worktree.read(cx).root_name())
                } else {
                    RelPath::empty_arc()
                };
                Some(PathMatch {
                    score: 0.,
                    positions: Vec::new(),
                    worktree_id: project_path.worktree_id.to_usize(),
                    path: project_path.path.clone(),
                    path_prefix,
                    is_dir: false,
                    distance_to_relative_ancestor: usize::MAX,
                })
            })
            .collect()
    }

    /// Ranks the symbols of the last answer against `query`. Types and the other symbols are
    /// ranked and limited apart: a language server answers a short query with thousands of
    /// members, and one shared limit would leave the Types tab with the few types that outrank
    /// every method and property.
    fn filter_symbols(&mut self, query: &str, cx: &mut Context<Picker<Self>>) {
        let project = self.project.read(cx);
        let symbols = &self.symbols;
        let is_visible = |id: usize| {
            matches!(
                &symbols[id].path,
                lsp_store::SymbolLocation::InProject(path)
                    if project.entry_for_path(path, cx).is_some_and(|entry| !entry.is_ignored)
            )
        };
        let mut ranked: Vec<(bool, StringMatch)> = Vec::new();
        for wanted_type in [true, false] {
            let (visible, external): (Vec<_>, Vec<_>) = symbols
                .iter()
                .enumerate()
                .filter(|(_, symbol)| is_type(symbol) == wanted_type)
                .map(|(id, symbol)| StringMatchCandidate::new(id, symbol.label.filter_text()))
                .partition(|candidate| is_visible(candidate.id));
            let visible_matches = cx.foreground_executor().block_on(fuzzy::match_strings(
                &visible,
                query,
                false,
                true,
                SYMBOL_LIMIT,
                &Default::default(),
                cx.background_executor().clone(),
            ));
            let external_matches = cx.foreground_executor().block_on(fuzzy::match_strings(
                &external,
                query,
                false,
                true,
                SYMBOL_LIMIT - visible_matches.len().min(SYMBOL_LIMIT),
                &Default::default(),
                cx.background_executor().clone(),
            ));
            ranked.extend(visible_matches.into_iter().map(|found| (false, found)));
            ranked.extend(external_matches.into_iter().map(|found| (true, found)));
        }
        ranked.sort_unstable_by(|(left_external, left), (right_external, right)| {
            left_external
                .cmp(right_external)
                .then_with(|| right.score.total_cmp(&left.score))
                .then_with(|| {
                    symbols[left.candidate_id]
                        .label
                        .filter_text()
                        .cmp(symbols[right.candidate_id].label.filter_text())
                })
        });

        self.symbol_matches = ranked
            .into_iter()
            .map(|(_, found)| {
                let symbol = symbols[found.candidate_id].clone();
                let filter_start = symbol.label.filter_range.start;
                let positions = found
                    .positions
                    .into_iter()
                    .map(|position| position + filter_start)
                    .collect();
                (symbol, positions)
            })
            .collect();
    }

    fn request_symbols(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.symbol_request = Some(query.clone());
        self.symbol_failed = false;
        self.symbol_task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SYMBOL_DEBOUNCE).await;
            let Ok(request) = this.update(cx, |this, cx| {
                this.delegate
                    .project
                    .update(cx, |project, cx| project.symbols(&query, cx))
            }) else {
                return;
            };
            let symbols = request.await.log_err();
            this.update_in(cx, |this, window, cx| {
                let delegate = &mut this.delegate;
                if delegate.symbol_request.as_deref() != Some(query.as_str()) {
                    return;
                }
                delegate.symbol_request = None;
                delegate.symbols_for = Some(query);
                delegate.symbol_failed = symbols.is_none();
                delegate.symbols = symbols.unwrap_or_default();
                this.refresh(window, cx);
            })
            .log_err();
        });
    }

    fn open_file(
        &self,
        found: &PathMatch,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let project_path = project_path_for_match(self.project.read(cx), found, cx);
        let allow_preview = PreviewTabsSettings::get_global(cx).enable_preview_from_file_finder;
        self.workspace
            .update(cx, |workspace, cx| {
                if secondary {
                    workspace
                        .split_path_preview(project_path, allow_preview, None, window, cx)
                        .detach_and_log_err(cx);
                } else {
                    workspace
                        .open_path_preview(
                            project_path,
                            None,
                            true,
                            allow_preview,
                            true,
                            window,
                            cx,
                        )
                        .detach_and_log_err(cx);
                }
            })
            .log_err();
    }

    fn open_symbol(
        &self,
        symbol: Symbol,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let buffer = self.project.update(cx, |project, cx| {
            project.open_buffer_for_symbol(&symbol, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let buffer = buffer.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let position = buffer
                    .read(cx)
                    .clip_point_utf16(symbol.range.start, Bias::Left);
                let pane = if secondary {
                    workspace.adjacent_pane(window, cx)
                } else {
                    workspace.active_pane().clone()
                };
                let editor = workspace.open_project_item::<Editor>(
                    secondary.then_some(pane),
                    buffer,
                    true,
                    true,
                    true,
                    true,
                    window,
                    cx,
                );
                editor.update(cx, |editor, cx| {
                    let multibuffer_snapshot = editor.buffer().read(cx).snapshot(cx);
                    let Some(buffer_snapshot) = multibuffer_snapshot.as_singleton() else {
                        return;
                    };
                    let text_anchor = buffer_snapshot.anchor_before(position);
                    let Some(anchor) = multibuffer_snapshot.anchor_in_buffer(text_anchor) else {
                        return;
                    };
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |selections| selections.select_ranges([anchor..anchor]),
                    );
                });
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn render_symbol(
        &self,
        ix: usize,
        selected: bool,
        symbol: &Symbol,
        positions: &[usize],
        cx: &App,
    ) -> ListItem {
        let path_style = self.project.read(cx).path_style(cx);
        let theme = cx.theme();
        let local_player = theme.players().local();
        let syntax_runs = styled_runs_for_code_label(&symbol.label, theme.syntax(), &local_player);

        let path = match &symbol.path {
            lsp_store::SymbolLocation::InProject(project_path) => {
                let project = self.project.read(cx);
                let mut path = project_path.path.to_rel_path_buf();
                if self.show_worktree_root_name
                    && let Some(worktree) = project.worktree_for_id(project_path.worktree_id, cx)
                {
                    path = worktree.read(cx).root_name().join(&path);
                }
                path.display(path_style).into_owned()
            }
            lsp_store::SymbolLocation::OutsideProject { abs_path, .. } => {
                abs_path.to_string_lossy().into_owned()
            }
        };
        let label = symbol.label.text.clone();
        let line_number = symbol.range.start.0.row + 1;

        let settings = ThemeSettings::get_global(cx);
        let text_style = TextStyle {
            color: theme.colors().text,
            font_family: settings.buffer_font.family.clone(),
            font_features: settings.buffer_font.features.clone(),
            font_fallbacks: settings.buffer_font.fallbacks.clone(),
            font_size: settings.buffer_font_size(cx).into(),
            font_weight: settings.buffer_font.weight,
            line_height: relative(1.),
            ..Default::default()
        };
        let highlight_style = HighlightStyle {
            background_color: Some(theme.colors().text_accent.alpha(0.3)),
            ..Default::default()
        };
        let custom_highlights = positions.iter().map(|position| {
            (
                *position..label.ceil_char_boundary(position + 1),
                highlight_style,
            )
        });
        let highlights = gpui::combine_highlights(custom_highlights, syntax_runs);

        ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .child(
                v_flex()
                    .child(
                        LabelLike::new().child(
                            StyledText::new(label.clone())
                                .with_default_highlights(&text_style, highlights),
                        ),
                    )
                    .child(
                        h_flex()
                            .child(Label::new(path).size(LabelSize::Small).color(Color::Muted))
                            .child(
                                Label::new(format!(":{line_number}"))
                                    .size(LabelSize::Small)
                                    .color(Color::Placeholder),
                            ),
                    ),
            )
    }

    fn render_file(&self, ix: usize, selected: bool, found: &PathMatch, cx: &App) -> ListItem {
        let path_style = self.project.read(cx).path_style(cx);
        let full_path = found.path_prefix.join(&found.path);
        let file_name = full_path.file_name().unwrap_or("").to_string();
        let file_name_start = full_path.as_unix_str().len() - file_name.len();
        let file_name_positions = found
            .positions
            .iter()
            .filter_map(|position| position.checked_sub(file_name_start))
            .collect::<Vec<_>>();
        let directory = full_path
            .display(path_style)
            .trim_end_matches(&file_name)
            .to_string();
        let directory_positions = found
            .positions
            .iter()
            .copied()
            .filter(|position| *position < directory.len())
            .collect::<Vec<_>>();
        let icon = FileIcons::get_icon(std::path::Path::new(&file_name), cx)
            .map(|icon| Icon::from_path(icon).color(Color::Muted));

        ListItem::new(ix)
            .spacing(ListItemSpacing::Sparse)
            .inset(true)
            .toggle_state(selected)
            .start_slot::<Icon>(icon)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        HighlightedLabel::new(file_name, file_name_positions)
                            .flex_none()
                            .truncate_middle(),
                    )
                    .child(
                        HighlightedLabel::new(directory, directory_positions)
                            .color(Color::Muted)
                            .flex_1()
                            .truncate_start(),
                    ),
            )
    }
}

/// Class, struct, interface and enum. Roslyn reports records as classes or structs; a delegate
/// has no kind of its own in the protocol and is not told apart from other symbols.
fn is_type(symbol: &Symbol) -> bool {
    use language::SymbolKind;
    matches!(
        symbol.kind,
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Enum
    )
}

/// The same rule as the file finder: the root folder name is left out of paths only with the
/// project panel setting `hide_root` and a single folder.
fn should_hide_root(project: &Project, cx: &App) -> bool {
    let multiple_worktrees = project
        .visible_worktrees(cx)
        .filter(|worktree| !worktree.read(cx).is_single_file())
        .nth(1)
        .is_some();
    let hide_root = cx
        .global::<SettingsStore>()
        .merged_settings()
        .project_panel
        .as_ref()
        .and_then(|project_panel| project_panel.hide_root)
        .unwrap_or(false);
    hide_root && !multiple_worktrees
}

fn project_path_for_match(project: &Project, found: &PathMatch, cx: &App) -> ProjectPath {
    let worktree_id = WorktreeId::from_usize(found.worktree_id);
    let single_file = project
        .worktree_for_id(worktree_id, cx)
        .is_some_and(|worktree| worktree.read(cx).is_single_file());
    ProjectPath {
        worktree_id,
        path: if single_file {
            RelPath::empty_arc()
        } else {
            found.path.clone()
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SymbolState {
    /// Some server answers `workspace/symbol`.
    Ready,
    /// Roslyn runs but has not loaded the solution: it would answer with nothing.
    Loading,
    /// A Roslyn start was asked for and no server is there yet.
    Starting,
    /// No server provides symbols and none is being started.
    Missing,
}

impl PickerDelegate for SearchEverywhereDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "search everywhere"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        self.tab.placeholder().into()
    }

    fn match_count(&self) -> usize {
        self.rows.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        self.rows.get(ix).is_some_and(Row::is_selectable)
    }

    fn no_matches_text(&self, _window: &mut Window, cx: &mut App) -> Option<SharedString> {
        Some(match self.tab {
            Tab::Endpoints => {
                let status = self
                    .index
                    .as_ref()
                    .map_or(IndexStatus::NotDotnet, |index| index.read(cx).status());
                endpoint_empty_text(status, &self.snapshot)
            }
            _ if self.query_is_empty() => match self.tab {
                Tab::All => "Search types, symbols, files and endpoints.".into(),
                Tab::Types => "Type a name to search types.".into(),
                Tab::Symbols => "Type a name to search symbols.".into(),
                _ => "Type a name to search files.".into(),
            },
            _ => "No matches.".into(),
        })
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let tab = self.tab;
        self.pending_reset |= query != self.query;
        self.query = query.clone();
        let query_is_empty = self.query_is_empty();
        self.show_worktree_root_name = self.project.read(cx).visible_worktrees(cx).count() > 1;
        self.symbol_state = self.symbol_state(cx);

        if tab.includes_symbols() && !query_is_empty && self.symbol_state == SymbolState::Ready {
            self.filter_symbols(&query, cx);
            if self.symbols_for.as_deref() != Some(query.as_str())
                && self.symbol_request.as_deref() != Some(query.as_str())
            {
                self.request_symbols(query.clone(), window, cx);
            }
        } else {
            self.symbol_matches.clear();
            self.symbol_request = None;
            self.symbol_task = Task::ready(());
        }

        let parsed = EndpointQuery::parse(&query);
        let search_endpoints_now = tab.includes_endpoints()
            && self.index.is_some()
            && !(tab == Tab::All && query_is_empty)
            && !parsed.browses();
        let active_worktree = active_worktree_filter(self.project.read(cx), cx);
        match &self.index {
            Some(index) if tab.includes_endpoints() && !(tab == Tab::All && query_is_empty) => {
                if parsed.browses() {
                    let snapshot = index.read(cx).snapshot();
                    self.endpoint_matches = browse_endpoints(&parsed, &snapshot, active_worktree);
                    self.snapshot = snapshot;
                }
            }
            _ => self.endpoint_matches.clear(),
        }

        let search_files_now = tab.includes_files() && !query_is_empty;
        if !tab.includes_files() {
            self.file_matches.clear();
        } else if query_is_empty {
            self.file_matches = self.recent_file_matches(cx);
        }

        self.rebuild_rows();
        if !search_endpoints_now && !search_files_now {
            self.pending_reset = false;
            return Task::ready(());
        }

        let snapshot = self.index.as_ref().map(|index| index.read(cx).snapshot());
        let executor = cx.background_executor().clone();
        let file_search = search_files_now.then(|| {
            self.file_cancel.store(true, Ordering::Release);
            self.file_cancel = Arc::new(AtomicBool::new(false));
            let project = self.project.read(cx);
            let include_root_name = !should_hide_root(project, cx);
            let candidate_sets = project
                .worktree_store()
                .read(cx)
                .visible_worktrees_and_single_files(cx)
                .map(|worktree| {
                    let worktree = worktree.read(cx);
                    PathMatchCandidateSet {
                        snapshot: worktree.snapshot(),
                        include_ignored: worktree
                            .root_entry()
                            .is_some_and(|entry| entry.is_ignored),
                        include_root_name,
                        candidates: project::Candidates::Files,
                    }
                })
                .collect::<Vec<_>>();
            (candidate_sets, self.file_cancel.clone())
        });

        cx.spawn_in(window, async move |this, cx| {
            let endpoints = async {
                let snapshot = snapshot.filter(|_| search_endpoints_now)?;
                let matches =
                    search_endpoints(parsed, snapshot.clone(), active_worktree, executor.clone())
                        .await;
                Some((snapshot, matches))
            };
            let files = async {
                let (candidate_sets, cancel) = file_search?;
                let matches = fuzzy_nucleo::match_path_sets(
                    candidate_sets.as_slice(),
                    &query,
                    &None,
                    PathMatchOptions {
                        max_results: MaxResults::limit::<100>(),
                        cancel_flag: Some(&cancel),
                        ..Default::default()
                    },
                    executor.clone(),
                )
                .await;
                (!cancel.load(Ordering::Acquire)).then_some(matches)
            };
            let (endpoints, files) = futures::join!(endpoints, files);
            this.update_in(cx, |this, _, cx| {
                let delegate = &mut this.delegate;
                if let Some((snapshot, matches)) = endpoints {
                    delegate.snapshot = snapshot;
                    delegate.endpoint_matches = matches;
                }
                if let Some(matches) = files {
                    delegate.file_matches = matches;
                }
                delegate.rebuild_rows();
                delegate.pending_reset = false;
                cx.notify();
            })
            .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(row) = self.rows.get(self.selected_index).cloned() else {
            return;
        };
        match row {
            Row::Endpoint { found, snapshot } => {
                open_endpoint(
                    &self.workspace,
                    &self.project,
                    &snapshot,
                    &found,
                    window,
                    cx,
                );
                self.dismiss(cx);
            }
            Row::Symbol { symbol, .. } => {
                self.open_symbol(symbol, secondary, window, cx);
                self.dismiss(cx);
            }
            Row::File(found) => {
                self.open_file(&found, secondary, window, cx);
                self.dismiss(cx);
            }
            Row::More { tab, .. } => {
                self.set_tab(tab);
                cx.defer_in(window, |picker, window, cx| {
                    picker.refresh_placeholder(window, cx);
                    picker.refresh(window, cx);
                });
            }
            Row::Header(_) | Row::Notice(_) => {}
        }
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.dismiss(cx);
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        match self.rows.get(self.selected_index)? {
            Row::Endpoint { found, snapshot } => Some(PreviewUpdate::from_path(endpoint_path(
                &self.project,
                snapshot,
                found,
                cx,
            )?)),
            Row::Symbol { symbol, .. } => Some(PreviewUpdate::from_symbol(symbol.clone())),
            Row::File(found) => {
                let worktree = self
                    .project
                    .read(cx)
                    .worktree_for_id(WorktreeId::from_usize(found.worktree_id), cx)?;
                let absolute: PathBuf = worktree.read(cx).absolutize(&found.path);
                Some(PreviewUpdate::from_path(absolute))
            }
            Row::Header(_) | Row::More { .. } | Row::Notice(_) => None,
        }
    }

    fn render_editor(
        &self,
        editor: &Arc<dyn ErasedEditor>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<gpui::Div> {
        let tabs = self.tabs().iter().map(|&tab| {
            Button::new(("search-everywhere-tab", tab as usize), tab.label())
                .style(ButtonStyle::Subtle)
                .label_size(LabelSize::Small)
                .toggle_state(tab == self.tab)
                .on_click(cx.listener(move |picker, _, window, cx| {
                    select_tab(picker, tab, window, cx);
                }))
        });
        Some(
            v_flex()
                .child(
                    h_flex()
                        .h_9()
                        .px_2p5()
                        .flex_none()
                        .overflow_hidden()
                        .child(div().flex_1().child(editor.render(window, cx))),
                )
                .child(h_flex().px_2().pb_1().gap_1().children(tabs))
                .child(Divider::horizontal()),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        Some(match self.rows.get(ix)? {
            Row::Header(title) => ListSubHeader::new(title.clone())
                .inset(true)
                .into_any_element(),
            Row::Notice(text) => ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .disabled(true)
                .child(Label::new(text.clone()).color(Color::Muted))
                .into_any_element(),
            Row::More { count, .. } => ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(format!("{count} more…")).color(Color::Muted))
                .into_any_element(),
            Row::Endpoint { found, snapshot } => {
                endpoint_row(ix, selected, found, snapshot)?.into_any_element()
            }
            Row::Symbol { symbol, positions } => self
                .render_symbol(ix, selected, symbol, positions, cx)
                .into_any_element(),
            Row::File(found) => self.render_file(ix, selected, found, cx).into_any_element(),
        })
    }
}
