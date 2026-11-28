use crate::session::running::{RunningState, memory_view::MemoryView};

use super::stack_frame_list::{StackFrameList, StackFrameListEvent};
// dotnet-fork:
use super::variable_pins::{self, TogglePin, VisibleRows};
// dotnet-fork:
use super::watches::{self, EditWatchExpression};
use dap::{
    ScopePresentationHint, StackFrameId, VariablePresentationHint, VariablePresentationHintKind,
    VariableReference,
};
// dotnet-fork:
use dotnet::{Pins, is_bare_type_name, is_pinnable_member, type_suffix};
use editor::Editor;
use gpui::{
    Action, AnyElement, ClickEvent, ClipboardItem, Context, DismissEvent, Empty, Entity,
    FocusHandle, Focusable, Hsla, MouseDownEvent, Point, Subscription, TaskExt,
    TextStyleRefinement, UniformListScrollHandle, WeakEntity, actions, anchored, deferred,
    uniform_list,
};
use itertools::Itertools;
use menu::{SelectFirst, SelectLast, SelectNext, SelectPrevious};
use project::debugger::{
    dap_command::DataBreakpointContext,
    session::{Session, SessionEvent, ThreadStatus, Watcher},
};
use std::{collections::HashMap, ops::Range, sync::Arc};
// dotnet-fork:
use ui::{
    ContextMenu, Divider, ListItem, ScrollAxes, ScrollableHandle, Tooltip, WithScrollbar,
    prelude::*,
};
// dotnet-fork:
use util::{ResultExt as _, debug_panic, maybe};
// dotnet-fork:
use workspace::Workspace;

static INDENT_STEP_SIZE: Pixels = px(10.0);

actions!(
    variable_list,
    [
        /// Expands the selected variable entry to show its children.
        ExpandSelectedEntry,
        /// Collapses the selected variable entry to hide its children.
        CollapseSelectedEntry,
        /// Copies the variable name to the clipboard.
        CopyVariableName,
        /// Copies the variable value to the clipboard.
        CopyVariableValue,
        /// Edits the value of the selected variable.
        EditVariable,
        /// Adds the selected variable to the watch list.
        AddWatch,
        /// Removes the selected variable from the watch list.
        RemoveWatch,
        /// Jump to variable's memory location.
        GoToMemory,
    ]
);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct EntryState {
    depth: usize,
    is_expanded: bool,
    has_children: bool,
    parent_reference: VariableReference,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub(crate) struct EntryPath {
    pub leaf_name: Option<SharedString>,
    pub indices: Arc<[SharedString]>,
}

impl EntryPath {
    fn for_watcher(expression: impl Into<SharedString>) -> Self {
        Self {
            leaf_name: Some(expression.into()),
            indices: Arc::new([]),
        }
    }

    fn for_scope(scope_name: impl Into<SharedString>) -> Self {
        Self {
            leaf_name: Some(scope_name.into()),
            indices: Arc::new([]),
        }
    }

    fn with_name(&self, name: SharedString) -> Self {
        Self {
            leaf_name: Some(name),
            indices: self.indices.clone(),
        }
    }

    /// Create a new child of this variable path
    fn with_child(&self, name: SharedString) -> Self {
        Self {
            leaf_name: None,
            indices: self
                .indices
                .iter()
                .cloned()
                .chain(std::iter::once(name))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum DapEntry {
    Watcher(Watcher),
    Variable(dap::Variable),
    Scope(dap::Scope),
}

impl DapEntry {
    fn as_watcher(&self) -> Option<&Watcher> {
        match self {
            DapEntry::Watcher(watcher) => Some(watcher),
            _ => None,
        }
    }

    fn as_variable(&self) -> Option<&dap::Variable> {
        match self {
            DapEntry::Variable(dap) => Some(dap),
            _ => None,
        }
    }

    fn as_scope(&self) -> Option<&dap::Scope> {
        match self {
            DapEntry::Scope(dap) => Some(dap),
            _ => None,
        }
    }

    #[cfg(test)]
    fn name(&self) -> &str {
        match self {
            DapEntry::Watcher(watcher) => &watcher.expression,
            DapEntry::Variable(dap) => &dap.name,
            DapEntry::Scope(dap) => &dap.name,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ListEntry {
    entry: DapEntry,
    path: EntryPath,
    // dotnet-fork:
    /// The DAP `type` of the object this entry is a member of, when it has one.
    parent_type: Option<SharedString>,
}

impl ListEntry {
    fn as_watcher(&self) -> Option<&Watcher> {
        self.entry.as_watcher()
    }

    fn as_variable(&self) -> Option<&dap::Variable> {
        self.entry.as_variable()
    }

    fn as_scope(&self) -> Option<&dap::Scope> {
        self.entry.as_scope()
    }

    fn item_id(&self) -> ElementId {
        use std::fmt::Write;
        let mut id = match &self.entry {
            DapEntry::Watcher(watcher) => format!("watcher-{}", watcher.expression),
            DapEntry::Variable(dap) => format!("variable-{}", dap.name),
            DapEntry::Scope(dap) => format!("scope-{}", dap.name),
        };
        for name in self.path.indices.iter() {
            _ = write!(id, "-{}", name);
        }
        SharedString::from(id).into()
    }

    // dotnet-fork:
    fn item_type_id(&self) -> ElementId {
        ElementId::NamedChild(Arc::new(self.item_value_id()), "type".into())
    }

    fn item_value_id(&self) -> ElementId {
        use std::fmt::Write;
        let mut id = match &self.entry {
            DapEntry::Watcher(watcher) => format!("watcher-{}", watcher.expression),
            DapEntry::Variable(dap) => format!("variable-{}", dap.name),
            DapEntry::Scope(dap) => format!("scope-{}", dap.name),
        };
        for name in self.path.indices.iter() {
            _ = write!(id, "-{}", name);
        }
        _ = write!(id, "-value");
        SharedString::from(id).into()
    }
}

// dotnet-fork:
/// A value is never drawn in the colour that marks an error: some themes (Catppuccin) give
/// `variable.special`, the colour of every object value, the same red as `error`.
pub(crate) fn not_the_error_color(color: Hsla, error: Hsla, text: Hsla) -> Hsla {
    if color == error { text } else { color }
}

// dotnet-fork:
pub(crate) const WATCH_UNAVAILABLE_WHILE_RUNNING: &str = "not available while running";

// dotnet-fork:
pub(crate) const WATCH_UNAVAILABLE: &str = "not available";

struct VariableColor {
    name: Option<Hsla>,
    value: Option<Hsla>,
}

// dotnet-fork:
#[derive(Default)]
struct RowDisplay {
    summary: Option<String>,
    suffix: Option<String>,
    pinned: bool,
}

pub struct VariableList {
    entries: Vec<ListEntry>,
    max_width_index: Option<usize>,
    entry_states: HashMap<EntryPath, EntryState>,
    selected_stack_frame_id: Option<StackFrameId>,
    list_handle: UniformListScrollHandle,
    session: Entity<Session>,
    selection: Option<EntryPath>,
    open_context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    focus_handle: FocusHandle,
    edited_path: Option<(EntryPath, Entity<Editor>)>,
    disabled: bool,
    memory_view: Entity<MemoryView>,
    weak_running: WeakEntity<RunningState>,
    // dotnet-fork:
    pins: Pins,
    // dotnet-fork:
    /// Writes of the pins that have not landed in the store yet; while there are any, `pins` is newer than the store.
    pin_writes: usize,
    // dotnet-fork:
    workspace: WeakEntity<Workspace>,
    // dotnet-fork:
    watch_input: Entity<Editor>,
    // dotnet-fork:
    /// The expression of the watch being edited, and its editor.
    edited_watch: Option<(SharedString, Entity<Editor>)>,
    // dotnet-fork:
    /// Saved watches waiting for the first stack frame, the first moment they can be evaluated.
    pending_watches: Vec<SharedString>,
    // dotnet-fork:
    /// The watch list last written to the store, to write only changes.
    saved_watches: Vec<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl VariableList {
    pub(crate) fn new(
        session: Entity<Session>,
        stack_frame_list: Entity<StackFrameList>,
        memory_view: Entity<MemoryView>,
        weak_running: WeakEntity<RunningState>,
        // dotnet-fork:
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let _subscriptions = vec![
            cx.subscribe(&stack_frame_list, Self::handle_stack_frame_list_events),
            cx.subscribe(&session, |this, _, event, cx| match event {
                SessionEvent::HistoricSnapshotSelected => {
                    this.selection.take();
                    this.edited_path.take();
                    // dotnet-fork:
                    this.edited_watch.take();
                    this.selected_stack_frame_id.take();
                    this.build_entries(cx);
                }
                SessionEvent::Stopped(_) => {
                    this.selection.take();
                    this.edited_path.take();
                    // dotnet-fork:
                    this.edited_watch.take();
                    this.selected_stack_frame_id.take();
                    // dotnet-fork:
                    // Another session of the project may have changed the pins.
                    if this.pin_writes == 0
                        && let Some(pins) = variable_pins::load_pins(&this.workspace, cx)
                    {
                        this.pins = pins;
                    }
                }
                SessionEvent::Variables | SessionEvent::Watchers => {
                    this.build_entries(cx);
                }
                // dotnet-fork:
                SessionEvent::WatchersChanged => {
                    this.serialize_watches(cx);
                    this.build_entries(cx);
                }
                _ => {}
            }),
            cx.on_focus_out(&focus_handle, window, |this, _, _, cx| {
                this.edited_path.take();
                // dotnet-fork:
                this.edited_watch.take();
                cx.notify();
            }),
        ];

        let list_state = UniformListScrollHandle::default();
        // dotnet-fork:
        let pins = variable_pins::load_pins(&workspace, cx).unwrap_or_default();
        // dotnet-fork:
        let pending_watches = watches::load_watches(&workspace, cx);
        // dotnet-fork:
        let watch_input = watches::create_watch_input(window, cx);

        Self {
            list_handle: list_state,
            session,
            focus_handle,
            _subscriptions,
            selected_stack_frame_id: None,
            selection: None,
            open_context_menu: None,
            disabled: false,
            edited_path: None,
            entries: Default::default(),
            max_width_index: None,
            entry_states: Default::default(),
            weak_running,
            memory_view,
            // dotnet-fork:
            pins,
            // dotnet-fork:
            pin_writes: 0,
            workspace,
            watch_input,
            edited_watch: None,
            saved_watches: pending_watches.clone(),
            pending_watches,
        }
    }

    pub(super) fn disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        let old_disabled = std::mem::take(&mut self.disabled);
        self.disabled = disabled;
        if old_disabled != disabled {
            cx.notify();
        }
    }

    pub(super) fn has_open_context_menu(&self) -> bool {
        self.open_context_menu.is_some()
    }

    fn build_entries(&mut self, cx: &mut Context<Self>) {
        let Some(stack_frame_id) = self.selected_stack_frame_id else {
            return;
        };

        let mut entries = vec![];

        let scopes: Vec<_> = self.session.update(cx, |session, cx| {
            session.scopes(stack_frame_id, cx).to_vec()
        });

        let mut contains_local_scope = false;

        let mut stack = scopes
            .into_iter()
            .rev()
            .filter(|scope| {
                if scope
                    .presentation_hint
                    .as_ref()
                    .map(|hint| *hint == ScopePresentationHint::Locals)
                    .unwrap_or(scope.name.to_lowercase().starts_with("local"))
                {
                    contains_local_scope = true;
                }

                scope.expensive
                    || self.session.update(cx, |session, cx| {
                        !session.variables(scope.variables_reference, cx).is_empty()
                    })
            })
            .map(|scope| {
                (
                    scope.variables_reference,
                    scope.variables_reference,
                    EntryPath::for_scope(&scope.name),
                    DapEntry::Scope(scope),
                    // dotnet-fork:
                    None::<SharedString>,
                )
            })
            .collect::<Vec<_>>();

        let watches = self.session.read(cx).watchers().clone();
        stack.extend(
            watches
                .into_values()
                // dotnet-fork:
                // The stack is popped from the end: reversed, watches are listed in the order they were added.
                .rev()
                .map(|watcher| {
                    (
                        watcher.variables_reference,
                        watcher.variables_reference,
                        EntryPath::for_watcher(watcher.expression.clone()),
                        DapEntry::Watcher(watcher),
                        // dotnet-fork:
                        None::<SharedString>,
                    )
                })
                .collect::<Vec<_>>(),
        );

        let scopes_count = stack.len();

        // dotnet-fork:
        while let Some((
            container_reference,
            variables_reference,
            mut path,
            dap_kind,
            parent_type,
        )) = stack.pop()
        {
            match &dap_kind {
                DapEntry::Watcher(watcher) => path = path.with_child(watcher.expression.clone()),
                DapEntry::Variable(dap) => path = path.with_name(dap.name.clone().into()),
                DapEntry::Scope(dap) => path = path.with_child(dap.name.clone().into()),
            }

            let var_state = self
                .entry_states
                .entry(path.clone())
                .and_modify(|state| {
                    state.parent_reference = container_reference;
                    state.has_children = variables_reference != 0;
                })
                .or_insert(EntryState {
                    depth: path.indices.len(),
                    is_expanded: dap_kind.as_scope().is_some_and(|scope| {
                        !scope.expensive
                            && ((scopes_count == 1 && !contains_local_scope)
                                || scope
                                    .presentation_hint
                                    .as_ref()
                                    .map(|hint| *hint == ScopePresentationHint::Locals)
                                    .unwrap_or(scope.name.to_lowercase().starts_with("local")))
                    }),
                    parent_reference: container_reference,
                    has_children: variables_reference != 0,
                });

            // dotnet-fork:
            let own_type: Option<SharedString> = match &dap_kind {
                DapEntry::Variable(dap) => dap.type_.clone(),
                DapEntry::Watcher(watcher) => watcher.type_.as_ref().map(ToString::to_string),
                DapEntry::Scope(_) => None,
            }
            .filter(|type_name| !type_name.is_empty())
            .map(Into::into);

            entries.push(ListEntry {
                entry: dap_kind,
                path: path.clone(),
                // dotnet-fork:
                parent_type,
            });

            if var_state.is_expanded {
                let children = self
                    .session
                    .update(cx, |session, cx| session.variables(variables_reference, cx));
                // dotnet-fork:
                let order = {
                    let names: Vec<&str> =
                        children.iter().map(|child| child.name.as_str()).collect();
                    self.pins.order(own_type.as_deref(), &names)
                };
                let mut children: Vec<Option<dap::Variable>> =
                    children.into_iter().map(Some).collect();
                let children: Vec<dap::Variable> = order
                    .into_iter()
                    .filter_map(|index| children.get_mut(index)?.take())
                    .collect();
                stack.extend(children.into_iter().rev().map(|child| {
                    (
                        variables_reference,
                        child.variables_reference,
                        path.with_child(child.name.clone().into()),
                        DapEntry::Variable(child),
                        // dotnet-fork:
                        own_type.clone(),
                    )
                }));
            }
        }

        self.entries = entries;

        let text_pixels = ui::TextSize::Default.pixels(cx).to_f64() as f32;
        let indent_size = INDENT_STEP_SIZE.to_f64() as f32;

        self.max_width_index = self
            .entries
            .iter()
            .map(|entry| match &entry.entry {
                DapEntry::Scope(scope) => scope.name.len() as f32 * text_pixels,
                DapEntry::Variable(variable) => {
                    (variable.value.len() + variable.name.len()) as f32 * text_pixels
                        + (entry.path.indices.len() as f32 * indent_size)
                }
                DapEntry::Watcher(watcher) => {
                    (watcher.value.len() + watcher.expression.len()) as f32 * text_pixels
                        + (entry.path.indices.len() as f32 * indent_size)
                }
            })
            .position_max_by(|left, right| left.total_cmp(right));

        cx.notify();
    }

    fn handle_stack_frame_list_events(
        &mut self,
        _: Entity<StackFrameList>,
        event: &StackFrameListEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            StackFrameListEvent::SelectedStackFrameChanged(stack_frame_id) => {
                self.selected_stack_frame_id = Some(*stack_frame_id);
                // dotnet-fork:
                let pending_watches = std::mem::take(&mut self.pending_watches);
                self.session.update(cx, |session, cx| {
                    session.refresh_watchers(*stack_frame_id, cx);
                    // dotnet-fork:
                    for expression in pending_watches {
                        if !session.watchers().contains_key(&expression) {
                            session
                                .add_watcher(expression, *stack_frame_id, cx)
                                .detach_and_log_err(cx);
                        }
                    }
                });
                // dotnet-fork: Sync `saved_watches` after restoring pending watches so loading stored
                // watches does not trigger a redundant write back to the store.
                self.saved_watches = self.session.read(cx).watchers().keys().cloned().collect();
                self.build_entries(cx);
            }
            StackFrameListEvent::BuiltEntries => {}
        }
    }

    pub fn completion_variables(&self, _cx: &mut Context<Self>) -> Vec<dap::Variable> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                DapEntry::Variable(dap) => Some(dap.clone()),
                DapEntry::Scope(_) | DapEntry::Watcher { .. } => None,
            })
            .collect()
    }

    fn render_entries(
        &mut self,
        ix: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        ix.into_iter()
            .filter_map(|ix| {
                let (entry, state) = self
                    .entries
                    .get(ix)
                    .and_then(|entry| Some(entry).zip(self.entry_states.get(&entry.path)))?;

                match &entry.entry {
                    DapEntry::Watcher { .. } => {
                        Some(self.render_watcher(entry, *state, window, cx))
                    }
                    DapEntry::Variable(_) => Some(self.render_variable(entry, *state, window, cx)),
                    DapEntry::Scope(_) => Some(self.render_scope(entry, *state, cx)),
                }
            })
            .collect()
    }

    pub(crate) fn toggle_entry(&mut self, var_path: &EntryPath, cx: &mut Context<Self>) {
        let Some(entry) = self.entry_states.get_mut(var_path) else {
            log::error!("Could not find variable list entry state to toggle");
            return;
        };

        entry.is_expanded = !entry.is_expanded;
        self.build_entries(cx);
    }

    fn select_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(&Default::default(), window, cx);
        if let Some(variable) = self.entries.first() {
            self.selection = Some(variable.path.clone());
            self.build_entries(cx);
        }
    }

    fn select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(&Default::default(), window, cx);
        if let Some(variable) = self.entries.last() {
            self.selection = Some(variable.path.clone());
            self.build_entries(cx);
        }
    }

    fn select_prev(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(&Default::default(), window, cx);
        if let Some(selection) = &self.selection {
            let index = self.entries.iter().enumerate().find_map(|(ix, var)| {
                if &var.path == selection && ix > 0 {
                    Some(ix.saturating_sub(1))
                } else {
                    None
                }
            });

            if let Some(new_selection) =
                index.and_then(|ix| self.entries.get(ix).map(|var| var.path.clone()))
            {
                self.selection = Some(new_selection);
                self.build_entries(cx);
            } else {
                self.select_last(&SelectLast, window, cx);
            }
        } else {
            self.select_last(&SelectLast, window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(&Default::default(), window, cx);
        if let Some(selection) = &self.selection {
            let index = self.entries.iter().enumerate().find_map(|(ix, var)| {
                if &var.path == selection {
                    Some(ix.saturating_add(1))
                } else {
                    None
                }
            });

            if let Some(new_selection) =
                index.and_then(|ix| self.entries.get(ix).map(|var| var.path.clone()))
            {
                self.selection = Some(new_selection);
                self.build_entries(cx);
            } else {
                self.select_first(&SelectFirst, window, cx);
            }
        } else {
            self.select_first(&SelectFirst, window, cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.edited_path.take();
        // dotnet-fork:
        self.edited_watch.take();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // dotnet-fork:
    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        // dotnet-fork:
        if let Some((old_expression, editor)) = self.edited_watch.take() {
            self.focus_handle.focus(window, cx);
            let expression = editor.read(cx).text(cx).trim().to_string();
            let Some(stack_frame_id) = self.selected_stack_frame_id else {
                return;
            };
            if expression.is_empty() {
                return;
            }
            self.session
                .update(cx, |session, cx| {
                    session.replace_watcher(&old_expression, expression.into(), stack_frame_id, cx)
                })
                .detach_and_log_err(cx);
            self.build_entries(cx);
            return;
        }

        // dotnet-fork:
        if self.watch_input.focus_handle(cx).is_focused(window) {
            self.add_watch_from_input(window, cx);
            return;
        }

        if let Some((var_path, editor)) = self.edited_path.take() {
            let Some(state) = self.entry_states.get(&var_path) else {
                return;
            };

            let variables_reference = state.parent_reference;
            let Some(name) = var_path.leaf_name else {
                return;
            };

            let Some(stack_frame_id) = self.selected_stack_frame_id else {
                return;
            };

            let value = editor.read(cx).text(cx);

            self.session.update(cx, |session, cx| {
                session.set_variable_value(
                    stack_frame_id,
                    variables_reference,
                    name.into(),
                    value,
                    cx,
                )
            });
        }
    }

    fn collapse_selected_entry(
        &mut self,
        _: &CollapseSelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref selected_entry) = self.selection {
            let Some(entry_state) = self.entry_states.get_mut(selected_entry) else {
                debug_panic!("Trying to toggle variable in variable list that has an no state");
                return;
            };

            if !entry_state.is_expanded || !entry_state.has_children {
                self.select_prev(&SelectPrevious, window, cx);
            } else {
                entry_state.is_expanded = false;
                self.build_entries(cx);
            }
        }
    }

    fn expand_selected_entry(
        &mut self,
        _: &ExpandSelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selected_entry) = &self.selection {
            let Some(entry_state) = self.entry_states.get_mut(selected_entry) else {
                debug_panic!("Trying to toggle variable in variable list that has an no state");
                return;
            };

            if entry_state.is_expanded || !entry_state.has_children {
                self.select_next(&SelectNext, window, cx);
            } else {
                entry_state.is_expanded = true;
                self.build_entries(cx);
            }
        }
    }

    fn jump_to_variable_memory(
        &mut self,
        _: &GoToMemory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        _ = maybe!({
            let selection = self.selection.as_ref()?;
            let entry = self.entries.iter().find(|entry| &entry.path == selection)?;
            let var = entry.entry.as_variable()?;
            let memory_reference = var.memory_reference.as_deref()?;

            let sizeof_expr = if var.type_.as_ref().is_some_and(|t| {
                t.chars()
                    .all(|c| c.is_whitespace() || c.is_alphabetic() || c == '*')
            }) {
                var.type_.as_deref()
            } else {
                var.evaluate_name
                    .as_deref()
                    .map(|name| name.strip_prefix("/nat ").unwrap_or_else(|| name))
            };
            self.memory_view.update(cx, |this, cx| {
                this.go_to_memory_reference(
                    memory_reference,
                    sizeof_expr,
                    self.selected_stack_frame_id,
                    cx,
                );
            });
            let weak_panel = self.weak_running.clone();

            window.defer(cx, move |window, cx| {
                _ = weak_panel.update(cx, |this, cx| {
                    this.activate_item(
                        crate::persistence::DebuggerPaneItem::MemoryView,
                        window,
                        cx,
                    );
                });
            });
            Some(())
        });
    }

    fn deploy_list_entry_context_menu(
        &mut self,
        entry: ListEntry,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (supports_set_variable, supports_data_breakpoints, supports_go_to_memory) =
            self.session.read_with(cx, |session, _| {
                (
                    session
                        .capabilities()
                        .supports_set_variable
                        .unwrap_or_default(),
                    session
                        .capabilities()
                        .supports_data_breakpoints
                        .unwrap_or_default(),
                    session
                        .capabilities()
                        .supports_read_memory_request
                        .unwrap_or_default(),
                )
            });
        // dotnet-fork:
        let pin_label = Self::pin_target(&entry).map(|(parent_type, name)| {
            if self.pins.is_pinned(parent_type, name) {
                "Unpin"
            } else {
                "Pin to Top"
            }
        });
        let can_toggle_data_breakpoint = entry
            .as_variable()
            .filter(|_| supports_data_breakpoints)
            .and_then(|variable| {
                let variables_reference = self
                    .entry_states
                    .get(&entry.path)
                    .map(|state| state.parent_reference)?;
                Some(self.session.update(cx, |session, cx| {
                    session.data_breakpoint_info(
                        Arc::new(DataBreakpointContext::Variable {
                            variables_reference,
                            name: variable.name.clone(),
                            bytes: None,
                        }),
                        None,
                        cx,
                    )
                }))
            });

        let focus_handle = self.focus_handle.clone();
        cx.spawn_in(window, async move |this, cx| {
            let can_toggle_data_breakpoint = if let Some(task) = can_toggle_data_breakpoint {
                task.await
            } else {
                None
            };
            cx.update(|window, cx| {
                let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
                    menu.when_some(entry.as_variable(), |menu, _| {
                        menu.action("Copy Name", CopyVariableName.boxed_clone())
                            .action("Copy Value", CopyVariableValue.boxed_clone())
                            .when(supports_set_variable, |menu| {
                                menu.action("Edit Value", EditVariable.boxed_clone())
                            })
                            .when(supports_go_to_memory, |menu| {
                                menu.action("Go To Memory", GoToMemory.boxed_clone())
                            })
                            .action("Watch Variable", AddWatch.boxed_clone())
                            // dotnet-fork:
                            .when_some(pin_label, |menu, label| {
                                menu.action(label, TogglePin.boxed_clone())
                            })
                            .when_some(can_toggle_data_breakpoint, |mut menu, data_info| {
                                menu = menu.separator();
                                if let Some(access_types) = data_info.access_types {
                                    for access in access_types {
                                        menu = menu.action(
                                            format!(
                                                "Toggle {} Data Breakpoint",
                                                match access {
                                                    dap::DataBreakpointAccessType::Read => "Read",
                                                    dap::DataBreakpointAccessType::Write => "Write",
                                                    dap::DataBreakpointAccessType::ReadWrite =>
                                                        "Read/Write",
                                                }
                                            ),
                                            crate::ToggleDataBreakpoint {
                                                access_type: Some(access),
                                            }
                                            .boxed_clone(),
                                        );
                                    }

                                    menu
                                } else {
                                    menu.action(
                                        "Toggle Data Breakpoint",
                                        crate::ToggleDataBreakpoint { access_type: None }
                                            .boxed_clone(),
                                    )
                                }
                            })
                    })
                    .when(entry.as_watcher().is_some(), |menu| {
                        menu.action("Copy Name", CopyVariableName.boxed_clone())
                            .action("Copy Value", CopyVariableValue.boxed_clone())
                            .when(supports_set_variable, |menu| {
                                menu.action("Edit Value", EditVariable.boxed_clone())
                            })
                            // dotnet-fork:
                            .action("Edit Expression", EditWatchExpression.boxed_clone())
                            .action("Remove Watch", RemoveWatch.boxed_clone())
                    })
                    .context(focus_handle.clone())
                });

                _ = this.update(cx, |this, cx| {
                    cx.focus_view(&context_menu, window);
                    let subscription = cx.subscribe_in(
                        &context_menu,
                        window,
                        |this, _, _: &DismissEvent, window, cx| {
                            if this.open_context_menu.as_ref().is_some_and(|context_menu| {
                                context_menu.0.focus_handle(cx).contains_focused(window, cx)
                            }) {
                                cx.focus_self(window);
                            }
                            this.open_context_menu.take();
                            cx.notify();
                        },
                    );

                    this.open_context_menu = Some((context_menu, position, subscription));
                });
            })
        })
        .detach();
    }

    fn toggle_data_breakpoint(
        &mut self,
        data_info: &crate::ToggleDataBreakpoint,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .selection
            .as_ref()
            .and_then(|selection| self.entries.iter().find(|entry| &entry.path == selection))
        else {
            return;
        };

        let Some((name, var_ref)) = entry.as_variable().map(|var| &var.name).zip(
            self.entry_states
                .get(&entry.path)
                .map(|state| state.parent_reference),
        ) else {
            return;
        };

        let context = Arc::new(DataBreakpointContext::Variable {
            variables_reference: var_ref,
            name: name.clone(),
            bytes: None,
        });
        let data_breakpoint = self.session.update(cx, |session, cx| {
            session.data_breakpoint_info(context.clone(), None, cx)
        });

        let session = self.session.downgrade();
        let access_type = data_info.access_type;
        cx.spawn(async move |_, cx| {
            let Some((data_id, access_types)) = data_breakpoint
                .await
                .and_then(|info| Some((info.data_id?, info.access_types)))
            else {
                return;
            };

            // Because user's can manually add this action to the keymap
            // we check if access type is supported
            let access_type = match access_types {
                None => None,
                Some(access_types) => {
                    if access_type.is_some_and(|access_type| access_types.contains(&access_type)) {
                        access_type
                    } else {
                        None
                    }
                }
            };
            _ = session.update(cx, |session, cx| {
                session.create_data_breakpoint(
                    context,
                    data_id.clone(),
                    dap::DataBreakpoint {
                        data_id,
                        access_type,
                        condition: None,
                        hit_condition: None,
                    },
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn copy_variable_name(
        &mut self,
        _: &CopyVariableName,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self.selection.as_ref() else {
            return;
        };

        let Some(entry) = self.entries.iter().find(|entry| &entry.path == selection) else {
            return;
        };

        let variable_name = match &entry.entry {
            DapEntry::Variable(dap) => dap.name.clone(),
            DapEntry::Watcher(watcher) => watcher.expression.to_string(),
            DapEntry::Scope(_) => return,
        };

        cx.write_to_clipboard(ClipboardItem::new_string(variable_name));
    }

    fn copy_variable_value(
        &mut self,
        _: &CopyVariableValue,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self.selection.as_ref() else {
            return;
        };

        let Some(entry) = self.entries.iter().find(|entry| &entry.path == selection) else {
            return;
        };

        match &entry.entry {
            DapEntry::Variable(dap) => {
                let fallback_value = dap.value.clone();
                let expression = dap
                    .evaluate_name
                    .clone()
                    .unwrap_or_else(|| dap.name.clone());
                let frame_id = self.selected_stack_frame_id;
                let task = self.session.update(cx, |session, cx| {
                    session.evaluate_variable_value(expression, frame_id, cx)
                });
                cx.spawn(async move |_, cx| {
                    let value = task.await.unwrap_or(fallback_value);
                    cx.update(|cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(value));
                    });
                })
                .detach();
            }
            DapEntry::Watcher(watcher) => {
                cx.write_to_clipboard(ClipboardItem::new_string(watcher.value.to_string()));
            }
            DapEntry::Scope(_) => return,
        }
    }

    fn edit_variable(&mut self, _: &EditVariable, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.as_ref() else {
            return;
        };

        let Some(entry) = self.entries.iter().find(|entry| &entry.path == selection) else {
            return;
        };

        let variable_value = match &entry.entry {
            DapEntry::Watcher(watcher) => watcher.value.to_string(),
            DapEntry::Variable(variable) => variable.value.clone(),
            DapEntry::Scope(_) => return,
        };

        let editor = Self::create_variable_editor(&variable_value, window, cx);
        self.edited_path = Some((entry.path.clone(), editor));

        cx.notify();
    }

    fn add_watcher(&mut self, _: &AddWatch, _: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.as_ref() else {
            return;
        };

        let Some(entry) = self.entries.iter().find(|entry| &entry.path == selection) else {
            return;
        };

        let Some(variable) = entry.as_variable() else {
            return;
        };

        let Some(stack_frame_id) = self.selected_stack_frame_id else {
            return;
        };

        let add_watcher_task = self.session.update(cx, |session, cx| {
            let expression = variable
                .evaluate_name
                .clone()
                .unwrap_or_else(|| variable.name.clone());

            session.add_watcher(expression.into(), stack_frame_id, cx)
        });

        cx.spawn(async move |this, cx| {
            add_watcher_task.await?;

            this.update(cx, |this, cx| {
                this.build_entries(cx);
            })
        })
        .detach_and_log_err(cx);
    }

    fn remove_watcher(&mut self, _: &RemoveWatch, _: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.as_ref() else {
            return;
        };

        let Some(entry) = self.entries.iter().find(|entry| &entry.path == selection) else {
            return;
        };

        let Some(watcher) = entry.as_watcher() else {
            return;
        };

        self.session.update(cx, |session, _| {
            session.remove_watcher(watcher.expression.clone());
        });
        // dotnet-fork:
        self.serialize_watches(cx);
        self.build_entries(cx);
    }

    // dotnet-fork:
    /// The type of the object `entry` is a member of and its own name, when the member can be pinned:
    /// rows of a scope (locals), of an object without a type, and `[0]` style rows cannot.
    fn pin_target(entry: &ListEntry) -> Option<(&str, &str)> {
        let variable = entry.as_variable()?;
        let parent_type = entry.parent_type.as_deref()?;
        is_pinnable_member(&variable.name).then_some((parent_type, variable.name.as_str()))
    }

    // dotnet-fork:
    fn selected_entry(&self) -> Option<&ListEntry> {
        let selection = self.selection.as_ref()?;
        self.entries.iter().find(|entry| &entry.path == selection)
    }

    // dotnet-fork:
    fn toggle_pin(&mut self, _: &TogglePin, _: &mut Window, cx: &mut Context<Self>) {
        let Some((parent_type, name)) = self
            .selected_entry()
            .and_then(Self::pin_target)
            .map(|(parent_type, name)| (parent_type.to_string(), name.to_string()))
        else {
            return;
        };

        // Read the store again so a pin made by another session of the project is not lost, unless a write
        // of ours is still running: the store would give back the list from before it.
        let mut pins = if self.pin_writes == 0 {
            variable_pins::load_pins(&self.workspace, cx).unwrap_or_else(|| self.pins.clone())
        } else {
            self.pins.clone()
        };
        pins.toggle(&parent_type, &name);
        self.write_pins(&pins, cx);
        self.pins = pins;
        self.build_entries(cx);
    }

    // dotnet-fork:
    fn write_pins(&mut self, pins: &Pins, cx: &mut Context<Self>) {
        let write = variable_pins::save_pins(&self.workspace, pins, cx);
        self.pin_writes += 1;
        cx.spawn(async move |this, cx| {
            write.await.log_err();
            this.update(cx, |this, _| this.pin_writes -= 1).log_err();
        })
        .detach();
    }

    // dotnet-fork:
    pub(crate) fn clear_pins(&mut self, cx: &mut Context<Self>) {
        self.pins.clear();
        self.build_entries(cx);
    }

    // dotnet-fork:
    fn edit_watch_expression(
        &mut self,
        _: &EditWatchExpression,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(expression) = self
            .selected_entry()
            .and_then(ListEntry::as_watcher)
            .map(|watcher| watcher.expression.clone())
        else {
            return;
        };
        self.start_watch_edit(expression, window, cx);
    }

    // dotnet-fork:
    fn start_watch_edit(
        &mut self,
        expression: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = Self::create_variable_editor(&expression, window, cx);
        self.edited_watch = Some((expression, editor));
        cx.notify();
    }

    // dotnet-fork:
    fn add_watch_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(stack_frame_id) = self.selected_stack_frame_id else {
            return;
        };
        let expression = self.watch_input.read(cx).text(cx).trim().to_string();
        if expression.is_empty() {
            return;
        }
        self.watch_input
            .update(cx, |editor, cx| editor.clear(window, cx));
        self.session
            .update(cx, |session, cx| {
                session.add_watcher(expression.into(), stack_frame_id, cx)
            })
            .detach_and_log_err(cx);
    }

    // dotnet-fork:
    /// Writes the watch list to the store when it changed.
    fn serialize_watches(&mut self, cx: &mut Context<Self>) {
        let expressions: Vec<SharedString> =
            self.session.read(cx).watchers().keys().cloned().collect();
        if expressions == self.saved_watches {
            return;
        }
        watches::save_watches(&self.workspace, &expressions, cx);
        self.saved_watches = expressions;
    }

    // dotnet-fork:
    /// The type and children reference of a collapsed object row whose value says nothing beyond its
    /// type and whose type has pinned members: such a row gets a summary of the pinned values.
    fn summary_target<'a>(
        &self,
        entry: &'a ListEntry,
        state: EntryState,
    ) -> Option<(&'a str, VariableReference)> {
        let (value, type_name, reference) = match &entry.entry {
            DapEntry::Variable(variable) => (
                variable.value.as_str(),
                variable.type_.as_deref()?,
                variable.variables_reference,
            ),
            DapEntry::Watcher(watcher) if watcher.error.is_none() => (
                watcher.value.as_ref(),
                watcher.type_.as_deref()?,
                watcher.variables_reference,
            ),
            _ => return None,
        };
        let wanted = reference != 0
            && !state.is_expanded
            && !type_name.is_empty()
            && self.pins.has_pins_for(type_name)
            && is_bare_type_name(value, type_name);
        wanted.then_some((type_name, reference))
    }

    // dotnet-fork:
    /// Asks the adapter for the children of the visible rows that need a pinned summary: one `variables`
    /// request per row, answered from the session's cache when it already has them.
    pub(super) fn fetch_pinned_summaries(&mut self, rows: Range<usize>, cx: &mut Context<Self>) {
        if self.pins.is_empty() {
            return;
        }
        let references: Vec<VariableReference> = rows
            .filter_map(|ix| {
                let entry = self.entries.get(ix)?;
                let state = *self.entry_states.get(&entry.path)?;
                self.summary_target(entry, state)
                    .map(|(_, reference)| reference)
            })
            .collect();
        if references.is_empty() {
            return;
        }
        self.session.update(cx, |session, cx| {
            for reference in references {
                session.variables(reference, cx);
            }
        });
    }

    // dotnet-fork:
    /// What the row shows besides the stock text: a pinned summary instead of the value, the type
    /// suffix and the pin mark. Read from the session's cache only: it never asks the adapter.
    fn row_display(&self, entry: &ListEntry, state: EntryState, cx: &App) -> RowDisplay {
        let (value, type_name) = match &entry.entry {
            DapEntry::Variable(variable) => (variable.value.as_str(), variable.type_.as_deref()),
            DapEntry::Watcher(watcher) if watcher.error.is_none() => {
                (watcher.value.as_ref(), watcher.type_.as_deref())
            }
            _ => return RowDisplay::default(),
        };
        let summary = self
            .summary_target(entry, state)
            .and_then(|(type_name, reference)| {
                let children = self.session.read(cx).cached_variables(reference)?;
                let members: Vec<(&str, &str)> = children
                    .iter()
                    .map(|child| (child.name.as_str(), child.value.as_str()))
                    .collect();
                self.pins.summary(type_name, &members)
            });
        let pinned = Self::pin_target(entry)
            .is_some_and(|(parent_type, name)| self.pins.is_pinned(parent_type, name));
        RowDisplay {
            summary,
            suffix: type_suffix(value, type_name),
            pinned,
        }
    }

    // dotnet-fork:
    fn render_type_suffix(entry: &ListEntry, suffix: String, show_tooltip: bool) -> AnyElement {
        h_flex()
            .id(entry.item_type_id())
            .flex_none()
            .max_w(gpui::relative(0.3))
            .min_w_0()
            .when(show_tooltip, |this| {
                this.tooltip(Tooltip::text(suffix.clone()))
            })
            .child(
                Label::new(suffix)
                    .single_line()
                    .truncate()
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    // dotnet-fork:
    fn render_watch_input(&self, cx: &Context<Self>) -> impl IntoElement {
        v_flex().child(Divider::horizontal()).child(
            h_flex()
                .p_1()
                .gap_1()
                .bg(cx.theme().colors().editor_background)
                .child(
                    div()
                        .px_1()
                        .flex_1()
                        .min_w_0()
                        .child(self.watch_input.clone()),
                ),
        )
    }

    #[track_caller]
    #[cfg(test)]
    pub(crate) fn assert_visual_entries(&self, expected: Vec<&str>) {
        const INDENT: &str = "    ";

        let entries = &self.entries;
        let mut visual_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            let state = self
                .entry_states
                .get(&entry.path)
                .expect("If there's a variable entry there has to be a state that goes with it");

            visual_entries.push(format!(
                "{}{} {}{}",
                INDENT.repeat(state.depth - 1),
                if state.is_expanded { "v" } else { ">" },
                entry.entry.name(),
                if self.selection.as_ref() == Some(&entry.path) {
                    " <=== selected"
                } else {
                    ""
                }
            ));
        }

        pretty_assertions::assert_eq!(expected, visual_entries);
    }

    #[track_caller]
    #[cfg(test)]
    pub(crate) fn scopes(&self) -> Vec<dap::Scope> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                DapEntry::Scope(scope) => Some(scope),
                _ => None,
            })
            .cloned()
            .collect()
    }

    #[track_caller]
    #[cfg(test)]
    pub(crate) fn variables_per_scope(&self) -> Vec<(dap::Scope, Vec<dap::Variable>)> {
        let mut scopes: Vec<(dap::Scope, Vec<_>)> = Vec::new();
        let mut idx = 0;

        for entry in self.entries.iter() {
            match &entry.entry {
                DapEntry::Watcher { .. } => continue,
                DapEntry::Variable(dap) => scopes[idx].1.push(dap.clone()),
                DapEntry::Scope(scope) => {
                    if !scopes.is_empty() {
                        idx += 1;
                    }

                    scopes.push((scope.clone(), Vec::new()));
                }
            }
        }

        scopes
    }

    #[track_caller]
    #[cfg(test)]
    pub(crate) fn variables(&self) -> Vec<dap::Variable> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                DapEntry::Variable(variable) => Some(variable),
                _ => None,
            })
            .cloned()
            .collect()
    }

    // dotnet-fork:
    /// What a watch row shows as its value. A failed watch shows the adapter's error, except while no
    /// thread is stopped: an answer to a frame that has gone says nothing about the expression.
    fn watcher_text(&self, watcher: &Watcher, cx: &App) -> String {
        match &watcher.error {
            Some(_) if self.disabled => {
                let running = self
                    .weak_running
                    .read_with(cx, |running, cx| running.thread_status(cx))
                    .ok()
                    .flatten()
                    .is_some_and(|status| {
                        matches!(status, ThreadStatus::Running | ThreadStatus::Stepping)
                    });
                if running {
                    WATCH_UNAVAILABLE_WHILE_RUNNING.to_string()
                } else {
                    WATCH_UNAVAILABLE.to_string()
                }
            }
            Some(error) => error.to_string(),
            None => watcher.value.to_string(),
        }
    }

    // dotnet-fork:
    /// The colour a value is drawn in, as `variable_color` picks it for the current theme.
    #[cfg(test)]
    pub(crate) fn value_color_of(&self, value: &str, cx: &Context<Self>) -> Option<Hsla> {
        self.variable_color(None, value, None, cx).value
    }

    // dotnet-fork:
    /// For each row: name, the value as shown (summary or value), the type suffix and the pin mark.
    #[cfg(test)]
    pub(crate) fn row_displays(&self, cx: &App) -> Vec<(String, String, Option<String>, bool)> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let state = *self.entry_states.get(&entry.path)?;
                let display = self.row_display(entry, state, cx);
                let value = match &entry.entry {
                    DapEntry::Variable(variable) => variable.value.clone(),
                    DapEntry::Watcher(watcher) => self.watcher_text(watcher, cx),
                    DapEntry::Scope(_) => String::new(),
                };
                Some((
                    entry.entry.name().to_string(),
                    display.summary.unwrap_or(value),
                    display.suffix,
                    display.pinned,
                ))
            })
            .collect()
    }

    // dotnet-fork:
    /// Watch rows as listed: expression, value, error.
    #[cfg(test)]
    pub(crate) fn watcher_rows(&self) -> Vec<(String, String, Option<String>)> {
        self.entries
            .iter()
            .filter_map(|entry| entry.as_watcher())
            .map(|watcher| {
                (
                    watcher.expression.to_string(),
                    watcher.value.to_string(),
                    watcher.error.as_ref().map(ToString::to_string),
                )
            })
            .collect()
    }

    // dotnet-fork:
    /// Selects the `occurrence`-th row (from the top, from zero) called `name`.
    #[cfg(test)]
    pub(crate) fn select_named(&mut self, name: &str, occurrence: usize, cx: &mut Context<Self>) {
        self.selection = self
            .entries
            .iter()
            .filter(|entry| entry.entry.name() == name)
            .nth(occurrence)
            .map(|entry| entry.path.clone());
        cx.notify();
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn can_pin_selected(&self) -> bool {
        self.selected_entry().and_then(Self::pin_target).is_some()
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn pins(&self) -> &Pins {
        &self.pins
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn set_pins(&mut self, pins: Pins, cx: &mut Context<Self>) {
        self.pins = pins;
        self.build_entries(cx);
    }

    // dotnet-fork:
    /// The text of the inline value editor, when one is open.
    #[cfg(test)]
    pub(crate) fn edited_text(&self, cx: &App) -> Option<String> {
        let (_, editor) = self.edited_path.as_ref()?;
        Some(editor.read(cx).text(cx))
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn set_edited_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, editor)) = &self.edited_path {
            editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
        }
    }

    // dotnet-fork:
    /// Types `text` into the editor of the watch being edited.
    #[cfg(test)]
    pub(crate) fn set_edited_watch_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, editor)) = &self.edited_watch {
            editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
        }
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn watch_input(&self) -> &Entity<Editor> {
        &self.watch_input
    }

    // dotnet-fork:
    #[cfg(test)]
    pub(crate) fn scroll_to(&self, ix: usize) {
        self.list_handle
            .scroll_to_item(ix, gpui::ScrollStrategy::Top);
    }

    fn create_variable_editor(default: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);

            let refinement = TextStyleRefinement {
                font_size: Some(
                    TextSize::XSmall
                        .rems(cx)
                        .to_pixels(window.rem_size())
                        .into(),
                ),
                ..Default::default()
            };
            editor.set_text_style_refinement(refinement);
            editor.set_text(default, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        editor
    }

    fn variable_color(
        &self,
        presentation_hint: Option<&VariablePresentationHint>,
        value: &str,
        type_hint: Option<&str>,
        cx: &Context<Self>,
    ) -> VariableColor {
        let syntax_color_for = |name| {
            cx.theme()
                .syntax()
                .style_for_name(name)
                .and_then(|style| style.color)
        };
        let name = if self.disabled {
            Some(Color::Disabled.color(cx))
        } else {
            match presentation_hint
                .as_ref()
                .and_then(|hint| hint.kind.as_ref())
                .unwrap_or(&VariablePresentationHintKind::Unknown)
            {
                VariablePresentationHintKind::Class
                | VariablePresentationHintKind::BaseClass
                | VariablePresentationHintKind::InnerClass
                | VariablePresentationHintKind::MostDerivedClass => syntax_color_for("type"),
                VariablePresentationHintKind::Data => syntax_color_for("variable"),
                VariablePresentationHintKind::Unknown | _ => syntax_color_for("variable"),
            }
        };
        let value = self
            .disabled
            .then(|| Color::Disabled.color(cx))
            .or_else(|| {
                syntax_color_for(Self::syntax_token_for_value(value, type_hint))
                    .or_else(|| syntax_color_for("variable.special"))
            })
            // dotnet-fork:
            .map(|color| {
                not_the_error_color(color, cx.theme().status().error, cx.theme().colors().text)
            });

        VariableColor { name, value }
    }

    // pattern match by variable value as types are called different things
    fn syntax_token_for_value(value: &str, type_hint: Option<&str>) -> &'static str {
        if let Some(hint) = type_hint {
            match hint.trim().to_ascii_lowercase().as_str() {
                "bool" | "boolean" => return "boolean",
                "nonetype" | "null" | "nil" | "none" | "undefined" | "void" => return "comment",
                "str" | "string" | "char" | "&str" | "string_view" | "std::string" => {
                    return "string";
                }
                "int" | "integer" | "long" | "short" | "byte" | "float" | "double" | "number"
                | "int8" | "int16" | "int32" | "int64" | "uint8" | "uint16" | "uint32"
                | "uint64" | "usize" | "isize" | "size_t" | "f32" | "f64" => return "number",
                _ => {}
            }
        }

        let trimmed = value.trim();
        let is_quoted = |quote: char| {
            trimmed.len() >= 2 && trimmed.starts_with(quote) && trimmed.ends_with(quote)
        };
        if is_quoted('"') || is_quoted('\'') {
            return "string";
        }
        match trimmed {
            "true" | "false" | "True" | "False" | "TRUE" | "FALSE" => "boolean",
            "nil" | "null" | "None" | "NULL" | "nullptr" | "undefined" | "NoneType" => "comment",
            _ if !trimmed.is_empty() && trimmed.parse::<f64>().is_ok() => "number",
            _ => "variable.special",
        }
    }

    fn render_variable_value(
        &self,
        entry: &ListEntry,
        variable_color: &VariableColor,
        value: String,
        // dotnet-fork:
        summary: Option<String>,
        // dotnet-fork:
        has_type_suffix: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // dotnet-fork:
        let shown = summary.unwrap_or_else(|| value.clone());
        let is_editing = self
            .edited_path
            .as_ref()
            .is_some_and(|(path, _)| path == &entry.path);
        if !shown.is_empty() || is_editing {
            div()
                // dotnet-fork:
                // A type suffix next to the value needs the value to shrink; rows without one keep the stock layout.
                .map(|this| {
                    if has_type_suffix && !is_editing {
                        this.min_w_0()
                    } else {
                        this.w_full()
                    }
                })
                .id(entry.item_value_id())
                .map(|this| {
                    if let Some((_, editor)) = self
                        .edited_path
                        .as_ref()
                        .filter(|(path, _)| path == &entry.path)
                    {
                        this.child(
                            div()
                                .size_full()
                                .px_2()
                                // dotnet-fork:
                                .debug_selector(|| "variable-value-editor".into())
                                .child(editor.clone()),
                        )
                    } else {
                        this.text_color(cx.theme().colors().text_muted)
                            .when(
                                !self.disabled
                                    && self
                                        .session
                                        .read(cx)
                                        .capabilities()
                                        .supports_set_variable
                                        .unwrap_or_default(),
                                |this| {
                                    let path = entry.path.clone();
                                    let variable_value = value.clone();
                                    this.on_click(cx.listener(
                                        move |this, click: &ClickEvent, window, cx| {
                                            if click.click_count() < 2 {
                                                return;
                                            }
                                            let editor = Self::create_variable_editor(
                                                &variable_value,
                                                window,
                                                cx,
                                            );
                                            this.edited_path = Some((path.clone(), editor));

                                            cx.notify();
                                        },
                                    ))
                                },
                            )
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .child(
                                        Label::new("=  ")
                                            .single_line()
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        // dotnet-fork:
                                        Label::new(shown.clone())
                                            .single_line()
                                            .truncate()
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .when_some(variable_color.value, |this, color| {
                                                this.color(Color::from(color))
                                            })
                                            .flex_1(),
                                    ),
                            )
                            // dotnet-fork:
                            .when(self.open_context_menu.is_none(), |this| {
                                this.tooltip(Tooltip::text(shown))
                            })
                    }
                })
                .into_any_element()
        } else {
            Empty.into_any_element()
        }
    }

    fn center_truncate_string(s: &str, mut max_chars: usize) -> String {
        const ELLIPSIS: &str = "...";
        const MIN_LENGTH: usize = 3;

        max_chars = max_chars.max(MIN_LENGTH);

        let char_count = s.chars().count();
        if char_count <= max_chars {
            return s.to_string();
        }

        if ELLIPSIS.len() + MIN_LENGTH > max_chars {
            return s.chars().take(MIN_LENGTH).collect();
        }

        let available_chars = max_chars - ELLIPSIS.len();

        let start_chars = available_chars / 2;
        let end_chars = available_chars - start_chars;
        let skip_chars = char_count - end_chars;

        let mut start_boundary = 0;
        let mut end_boundary = s.len();

        for (i, (byte_idx, _)) in s.char_indices().enumerate() {
            if i == start_chars {
                start_boundary = byte_idx.max(MIN_LENGTH);
            }

            if i == skip_chars {
                end_boundary = byte_idx;
            }
        }

        if start_boundary >= end_boundary {
            return s.chars().take(MIN_LENGTH).collect();
        }

        format!("{}{}{}", &s[..start_boundary], ELLIPSIS, &s[end_boundary..])
    }

    fn render_watcher(
        &self,
        entry: &ListEntry,
        state: EntryState,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(watcher) = &entry.as_watcher() else {
            debug_panic!("Called render watcher on non watcher variable list entry variant");
            return div().into_any_element();
        };

        // dotnet-fork:
        let mut variable_color =
            self.variable_color(watcher.presentation_hint.as_ref(), &watcher.value, None, cx);
        // dotnet-fork:
        if watcher.error.is_some() && !self.disabled {
            variable_color.value = Some(cx.theme().status().error);
        }
        // dotnet-fork:
        let display = self.row_display(entry, state, cx);

        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection == &entry.path);
        let var_ref = watcher.variables_reference;

        let colors = get_entry_color(cx);
        let bg_hover_color = if !is_selected {
            colors.hover
        } else {
            colors.default
        };
        let border_color = if is_selected {
            colors.marked_active
        } else {
            colors.default
        };
        let path = entry.path.clone();

        let weak = cx.weak_entity();
        let focus_handle = self.focus_handle.clone();
        let watcher_len = (f32::from(self.list_handle.content_size().width / 12.0).floor()) - 3.0;
        let watcher_len = watcher_len as usize;

        div()
            .id(entry.item_id())
            .group("variable_list_entry")
            .pl_2()
            .border_1()
            .border_r_2()
            .border_color(border_color)
            .flex()
            .w_full()
            .h_full()
            .hover(|style| style.bg(bg_hover_color))
            .on_click(cx.listener({
                let path = path.clone();
                move |this, _, _window, cx| {
                    this.selection = Some(path.clone());
                    cx.notify();
                }
            }))
            .child(
                ListItem::new(SharedString::from(format!(
                    "watcher-{}",
                    watcher.expression
                )))
                .selectable(false)
                .disabled(self.disabled)
                .selectable(false)
                .indent_level(state.depth)
                .indent_step_size(INDENT_STEP_SIZE)
                .always_show_disclosure_icon(true)
                .when(var_ref > 0, |list_item| {
                    list_item.toggle(state.is_expanded).on_toggle(cx.listener({
                        let var_path = entry.path.clone();
                        move |this, _, _, cx| {
                            this.session.update(cx, |session, cx| {
                                session.variables(var_ref, cx);
                            });

                            this.toggle_entry(&var_path, cx);
                        }
                    }))
                })
                .on_secondary_mouse_down(cx.listener({
                    let path = path.clone();
                    let entry = entry.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        this.selection = Some(path.clone());
                        this.deploy_list_entry_context_menu(
                            entry.clone(),
                            event.position,
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }))
                .child(
                    h_flex()
                        .gap_1()
                        .text_ui_sm(cx)
                        .w_full()
                        // dotnet-fork:
                        .child(self.render_watcher_name(
                            watcher,
                            Self::center_truncate_string(watcher.expression.as_ref(), watcher_len),
                            &variable_color,
                            cx,
                        ))
                        .child(self.render_variable_value(
                            entry,
                            &variable_color,
                            // dotnet-fork:
                            self.watcher_text(watcher, cx),
                            display.summary,
                            display.suffix.is_some(),
                            cx,
                        ))
                        // dotnet-fork:
                        .when_some(display.suffix, |row, suffix| {
                            row.child(Self::render_type_suffix(
                                entry,
                                suffix,
                                self.open_context_menu.is_none(),
                            ))
                        }),
                )
                .end_slot(
                    IconButton::new(
                        SharedString::from(format!("watcher-{}-remove-button", watcher.expression)),
                        IconName::Close,
                    )
                    .on_click({
                        move |_, window, cx| {
                            weak.update(cx, |variable_list, cx| {
                                variable_list.selection = Some(path.clone());
                                variable_list.remove_watcher(&RemoveWatch, window, cx);
                            })
                            .ok();
                        }
                    })
                    .tooltip(move |_window, cx| {
                        Tooltip::for_action_in("Remove Watch", &RemoveWatch, &focus_handle, cx)
                    })
                    .icon_size(ui::IconSize::Indicator),
                ),
            )
            .into_any()
    }

    // dotnet-fork:
    /// The expression of a watch, or its editor while the expression is being edited. A double click
    /// starts the edit.
    fn render_watcher_name(
        &self,
        watcher: &Watcher,
        label: String,
        variable_color: &VariableColor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some((_, editor)) = self
            .edited_watch
            .as_ref()
            .filter(|(expression, _)| *expression == watcher.expression)
        {
            return div()
                .min_w_32()
                .px_2()
                .child(editor.clone())
                .into_any_element();
        }
        let expression = watcher.expression.clone();
        div()
            .id(SharedString::from(format!(
                "watcher-{}-expression",
                watcher.expression
            )))
            .when(!self.disabled, |this| {
                this.on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                    if click.click_count() >= 2 {
                        this.start_watch_edit(expression.clone(), window, cx);
                    }
                }))
            })
            .child(
                Label::new(label).when_some(variable_color.name, |this, color| {
                    this.color(Color::from(color))
                }),
            )
            .into_any_element()
    }

    fn render_scope(
        &self,
        entry: &ListEntry,
        state: EntryState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(scope) = entry.as_scope() else {
            debug_panic!("Called render scope on non scope variable list entry variant");
            return div().into_any_element();
        };

        let var_ref = scope.variables_reference;
        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection == &entry.path);

        let colors = get_entry_color(cx);
        let bg_hover_color = if !is_selected {
            colors.hover
        } else {
            colors.default
        };
        let border_color = if is_selected {
            colors.marked_active
        } else {
            colors.default
        };
        let path = entry.path.clone();

        div()
            .id(var_ref as usize)
            .group("variable_list_entry")
            .pl_2()
            .border_1()
            .border_r_2()
            .border_color(border_color)
            .flex()
            .w_full()
            .h_full()
            .hover(|style| style.bg(bg_hover_color))
            .on_click(cx.listener({
                move |this, _, _window, cx| {
                    this.selection = Some(path.clone());
                    cx.notify();
                }
            }))
            .child(
                ListItem::new(SharedString::from(format!("scope-{}", var_ref)))
                    .selectable(false)
                    .disabled(self.disabled)
                    .indent_level(state.depth)
                    .indent_step_size(px(10.))
                    .always_show_disclosure_icon(true)
                    .toggle(state.is_expanded)
                    .on_toggle({
                        let var_path = entry.path.clone();
                        cx.listener(move |this, _, _, cx| this.toggle_entry(&var_path, cx))
                    })
                    .child(
                        div()
                            .text_ui(cx)
                            .w_full()
                            .truncate()
                            .when(self.disabled, |this| {
                                this.text_color(Color::Disabled.color(cx))
                            })
                            .child(scope.name.clone()),
                    ),
            )
            .into_any()
    }

    fn render_variable(
        &self,
        variable: &ListEntry,
        state: EntryState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(dap) = &variable.as_variable() else {
            debug_panic!("Called render variable on non variable variable list entry variant");
            return div().into_any_element();
        };

        let variable_color = self.variable_color(
            dap.presentation_hint.as_ref(),
            &dap.value,
            dap.type_.as_deref(),
            cx,
        );

        let var_ref = dap.variables_reference;
        // dotnet-fork:
        let display = self.row_display(variable, state, cx);
        let colors = get_entry_color(cx);
        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selected_path| *selected_path == variable.path);

        let bg_hover_color = if !is_selected {
            colors.hover
        } else {
            colors.default
        };
        let border_color = if is_selected && self.focus_handle.contains_focused(window, cx) {
            colors.marked_active
        } else {
            colors.default
        };
        let path = variable.path.clone();
        div()
            .id(variable.item_id())
            .group("variable_list_entry")
            .pl_2()
            .border_1()
            .border_r_2()
            .border_color(border_color)
            .h_4()
            .size_full()
            .hover(|style| style.bg(bg_hover_color))
            .on_click(cx.listener({
                let path = path.clone();
                move |this, _, _window, cx| {
                    this.selection = Some(path.clone());
                    cx.notify();
                }
            }))
            .child(
                ListItem::new(SharedString::from(format!(
                    "variable-item-{}-{}",
                    dap.name, state.depth
                )))
                .disabled(self.disabled)
                .selectable(false)
                .indent_level(state.depth)
                .indent_step_size(INDENT_STEP_SIZE)
                .always_show_disclosure_icon(true)
                .when(var_ref > 0, |list_item| {
                    list_item.toggle(state.is_expanded).on_toggle(cx.listener({
                        let var_path = variable.path.clone();
                        move |this, _, _, cx| {
                            this.session.update(cx, |session, cx| {
                                session.variables(var_ref, cx);
                            });

                            this.toggle_entry(&var_path, cx);
                        }
                    }))
                })
                .on_secondary_mouse_down(cx.listener({
                    let entry = variable.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        this.selection = Some(path.clone());
                        this.deploy_list_entry_context_menu(
                            entry.clone(),
                            event.position,
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }))
                .child(
                    h_flex()
                        .gap_1()
                        .text_ui_sm(cx)
                        .w_full()
                        .child(
                            Label::new(&dap.name).when_some(variable_color.name, |this, color| {
                                this.color(Color::from(color))
                            }),
                        )
                        // dotnet-fork:
                        .when(display.pinned, |row| {
                            row.child(
                                Icon::new(IconName::Pin)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        })
                        .child(self.render_variable_value(
                            variable,
                            &variable_color,
                            dap.value.clone(),
                            // dotnet-fork:
                            display.summary,
                            display.suffix.is_some(),
                            cx,
                        ))
                        // dotnet-fork:
                        .when_some(display.suffix, |row, suffix| {
                            row.child(Self::render_type_suffix(
                                variable,
                                suffix,
                                self.open_context_menu.is_none(),
                            ))
                        }),
                ),
            )
            .into_any()
    }
}

impl Focusable for VariableList {
    fn focus_handle(&self, _: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for VariableList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .track_focus(&self.focus_handle)
            .key_context("VariableList")
            .id("variable-list")
            .group("variable-list")
            .size_full()
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(Self::copy_variable_name))
            .on_action(cx.listener(Self::copy_variable_value))
            .on_action(cx.listener(Self::edit_variable))
            .on_action(cx.listener(Self::add_watcher))
            .on_action(cx.listener(Self::remove_watcher))
            .on_action(cx.listener(Self::toggle_data_breakpoint))
            .on_action(cx.listener(Self::jump_to_variable_memory))
            // dotnet-fork:
            .on_action(cx.listener(Self::toggle_pin))
            .on_action(cx.listener(Self::edit_watch_expression))
            .child(
                uniform_list(
                    "variable-list",
                    self.entries.len(),
                    cx.processor(move |this, range: Range<usize>, window, cx| {
                        this.render_entries(range, window, cx)
                    }),
                )
                .track_scroll(&self.list_handle)
                .with_width_from_item(self.max_width_index)
                .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
                .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
                // dotnet-fork:
                .with_decoration(VisibleRows(cx.weak_entity()))
                .gap_1_5()
                .size_full()
                .flex_grow_1(),
            )
            // dotnet-fork:
            .when(!self.disabled, |this| {
                this.child(self.render_watch_input(cx))
            })
            .children(self.open_context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
            // .vertical_scrollbar_for(&self.list_handle, window, cx)
            .custom_scrollbars(
                ui::Scrollbars::new(ScrollAxes::Both)
                    .tracked_scroll_handle(&self.list_handle)
                    .with_track_along(ScrollAxes::Both, cx.theme().colors().panel_background)
                    .tracked_entity(cx.entity_id()),
                window,
                cx,
            )
    }
}

struct EntryColors {
    default: Hsla,
    hover: Hsla,
    marked_active: Hsla,
}

fn get_entry_color(cx: &Context<VariableList>) -> EntryColors {
    let colors = cx.theme().colors();

    EntryColors {
        default: colors.panel_background,
        hover: colors.ghost_element_hover,
        marked_active: colors.ghost_element_selected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_center_truncate_string() {
        // Test string shorter than limit - should not be truncated
        assert_eq!(VariableList::center_truncate_string("short", 10), "short");

        // Test exact length - should not be truncated
        assert_eq!(
            VariableList::center_truncate_string("exactly_10", 10),
            "exactly_10"
        );

        // Test simple truncation
        assert_eq!(
            VariableList::center_truncate_string("value->value2->value3->value4", 20),
            "value->v...3->value4"
        );

        // Test with very long expression
        assert_eq!(
            VariableList::center_truncate_string(
                "object->property1->property2->property3->property4->property5",
                30
            ),
            "object->prope...ty4->property5"
        );

        // Test edge case with limit equal to ellipsis length
        assert_eq!(VariableList::center_truncate_string("anything", 3), "any");

        // Test edge case with limit less than ellipsis length
        assert_eq!(VariableList::center_truncate_string("anything", 2), "any");

        // Test with UTF-8 characters
        assert_eq!(
            VariableList::center_truncate_string("café->résumé->naïve->voilà", 15),
            "café->...>voilà"
        );

        // Test with emoji (multi-byte UTF-8)
        assert_eq!(
            VariableList::center_truncate_string("😀->happy->face->😎->cool", 15),
            "😀->hap...->cool"
        );
    }
}
