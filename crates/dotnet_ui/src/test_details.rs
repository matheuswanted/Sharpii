use std::{collections::HashSet, time::Duration};

use dotnet::{
    ExpectedActual, FrameGroup, HistoryEntry, StackFrame, Summary, TestRowKey, TestState,
    format_duration,
};
use gpui::{
    Action, AnyElement, App, ClipboardItem, Context, DragMoveEvent, Entity, EventEmitter,
    FocusHandle, Focusable, HighlightStyle, IntoElement, Pixels, Render, ScrollHandle,
    SharedString, StyledText, Subscription, UniformListScrollHandle, WeakEntity, Window, px,
    uniform_list,
};
use language::DiffOptions;
use ui::{
    ContextMenu, IconButtonShape, IconName, IconSize, PopoverMenu, ToggleButtonGroup,
    ToggleButtonGroupSize, ToggleButtonGroupStyle, ToggleButtonSimple, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{Item, Workspace};

use crate::test_panel::{
    CopyFailureMessage, CopyOutput, CopyStackTrace, DebugTest, GoToTestSource, RerunTest,
    TestPanel, state_icon,
};

/// Smallest height the list and the details keep when the splitter is dragged.
const MIN_PANE: f32 = 96.;
/// Longest value the diff highlights: a word diff of two huge strings is slow and unreadable.
const MAX_DIFF_CHARS: usize = 4_000;
/// Direct children a group's details list.
pub const MAX_DETAIL_ROWS: usize = 200;

/// What a details view is about: a row of the tree, or the raw output of a project's last run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailsTarget {
    Row(TestRowKey),
    /// The csproj path of the project.
    Output(String),
}

/// What a Copy action of the details puts on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Message,
    Stack,
    Output,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DetailsTab {
    #[default]
    Result,
    Output,
    History,
}

/// A direct child of a group row: a theory's row, a class's method, a namespace's class.
#[derive(Debug, Clone)]
pub struct DetailRow {
    pub key: TestRowKey,
    pub label: String,
    pub summary: Summary,
    pub duration: Option<Duration>,
}

/// Everything one details view draws about one row, so the in-panel view and the tab draw the same
/// thing and a test reads it without rendering.
#[derive(Debug, Clone)]
pub struct DetailsData {
    /// `Test: Fails_WithExpectedActual`, `Tests: Demo.Tests`.
    pub title: String,
    pub full_name: String,
    /// Of the row's tests; a leaf has a total of 1.
    pub summary: Summary,
    pub duration: Option<Duration>,
    pub started: Option<String>,
    pub message: Option<String>,
    pub expected_actual: Option<ExpectedActual>,
    pub frames: Vec<FrameGroup>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    /// The direct children of a group row, failed first, at most `MAX_DETAIL_ROWS`.
    pub rows: Vec<DetailRow>,
    /// Children left out of `rows` by that limit.
    pub hidden_rows: usize,
    /// The earlier runs of a leaf, newest first.
    pub history: Vec<HistoryEntry>,
    pub is_group: bool,
    pub can_run: bool,
    pub has_source: bool,
}

impl DetailsData {
    pub fn empty(title: String, full_name: String) -> DetailsData {
        DetailsData {
            title,
            full_name,
            summary: Summary::default(),
            duration: None,
            started: None,
            message: None,
            expected_actual: None,
            frames: Vec::new(),
            stdout: None,
            stderr: None,
            rows: Vec::new(),
            hidden_rows: 0,
            history: Vec::new(),
            is_group: false,
            can_run: false,
            has_source: false,
        }
    }

    pub fn stack_text(&self) -> String {
        self.frames
            .iter()
            .flat_map(|group| match group {
                FrameGroup::User(frame) => std::slice::from_ref(frame).iter(),
                FrameGroup::Hidden(frames) => frames.iter(),
            })
            .map(|frame| frame.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn output_text(&self) -> String {
        [self.stdout.as_deref(), self.stderr.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The height of the details area for a drag that ended at `requested`, with at least `MIN_PANE`
/// left for the list above it and for the details.
pub fn clamp_details_height(container: Pixels, requested: Pixels) -> Pixels {
    let largest = (f32::from(container) - MIN_PANE).max(MIN_PANE);
    px(f32::from(requested).clamp(MIN_PANE, largest))
}

pub struct DraggedDetailsHandle;

/// One view of one row's details (or of one project's raw output), used inline by the panel and as
/// a centre tab. It holds no copy of the result: every render reads the panel, so a re-run shows in
/// an open tab.
pub struct TestDetailsView {
    panel: WeakEntity<TestPanel>,
    target: DetailsTarget,
    tab: DetailsTab,
    /// Folded groups the user opened, by position and first frame: a re-run that changes the
    /// frames does not open another group by accident.
    open_frames: HashSet<(usize, String)>,
    /// `None` until the user toggles the message: it is open when there is no diff.
    message_open: Option<bool>,
    in_tab: bool,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    output_scroll: UniformListScrollHandle,
    _observe: Subscription,
}

impl TestDetailsView {
    pub fn new(
        panel: Entity<TestPanel>,
        target: DetailsTarget,
        in_tab: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel: panel.downgrade(),
            target,
            tab: DetailsTab::default(),
            open_frames: HashSet::default(),
            message_open: None,
            in_tab,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            output_scroll: UniformListScrollHandle::new(),
            _observe: observe,
        }
    }

    pub fn target(&self) -> &DetailsTarget {
        &self.target
    }

    #[cfg(test)]
    pub fn tab(&self) -> DetailsTab {
        self.tab
    }

    #[cfg(test)]
    pub fn set_tab(&mut self, tab: DetailsTab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    pub fn set_target(&mut self, target: DetailsTarget, cx: &mut Context<Self>) {
        if self.target == target {
            return;
        }
        self.target = target;
        self.open_frames.clear();
        self.message_open = None;
        cx.notify();
    }

    fn title(&self, cx: &App) -> SharedString {
        self.panel
            .upgrade()
            .map_or_else(
                || "Test".to_string(),
                |panel| panel.read(cx).target_title(&self.target),
            )
            .into()
    }

    fn data(&self, cx: &App) -> Option<DetailsData> {
        self.panel.upgrade()?.read(cx).details_data(&self.target)
    }

    /// The details actions run against this view's own target, never against the panel's
    /// selection: a tab keeps acting on its test when another row is selected.
    pub fn rerun(&mut self, debug: bool, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.target.clone();
        self.panel
            .update(cx, |panel, cx| {
                panel.rerun_target(&target, debug, window, cx)
            })
            .log_err();
    }

    pub fn go_to_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.target.clone();
        self.panel
            .update(cx, |panel, cx| {
                panel.go_to_target_source(&target, window, cx)
            })
            .log_err();
    }

    pub fn copy_message(&mut self, cx: &mut Context<Self>) {
        self.copy(CopyKind::Message, cx);
    }

    pub fn copy_stack(&mut self, cx: &mut Context<Self>) {
        self.copy(CopyKind::Stack, cx);
    }

    pub fn copy_output(&mut self, cx: &mut Context<Self>) {
        self.copy(CopyKind::Output, cx);
    }

    fn copy(&self, kind: CopyKind, cx: &mut Context<Self>) {
        let text = self
            .panel
            .upgrade()
            .and_then(|panel| panel.read(cx).copy_text(&self.target, kind));
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn open_in_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.target.clone();
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let workspace = panel.read(cx).workspace().clone();
        workspace
            .update(cx, |workspace, cx| {
                open_in_tab(workspace, panel, target, window, cx)
            })
            .log_err();
    }

    /// The click runs inside this view's update. Selecting a row sets the target of the inline view,
    /// which may be this one, so the panel is updated after the click has finished.
    fn select_row(&mut self, key: TestRowKey, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.panel.clone();
        window.defer(cx, move |_, cx| {
            panel
                .update(cx, |panel, cx| panel.select(key, cx))
                .log_err();
        });
    }

    fn open_frame(&mut self, frame: &StackFrame, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = frame.location.clone() else {
            return;
        };
        self.panel
            .update(cx, |panel, cx| panel.open_location(&location, window, cx))
            .log_err();
    }
}

impl EventEmitter<()> for TestDetailsView {}

impl Focusable for TestDetailsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for TestDetailsView {
    type Event = ();

    fn to_item_events(_: &Self::Event, _: &mut dyn FnMut(workspace::item::ItemEvent)) {}

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.title(cx)
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::TodoComplete))
    }

    fn can_split(&self) -> bool {
        false
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }
}

impl Render for TestDetailsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = v_flex()
            .id("test-details-view")
            .key_context("TestDetails")
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &RerunTest, window, cx| this.rerun(false, window, cx)))
            .on_action(cx.listener(|this, _: &DebugTest, window, cx| this.rerun(true, window, cx)))
            .on_action(
                cx.listener(|this, _: &GoToTestSource, window, cx| this.go_to_source(window, cx)),
            )
            .on_action(cx.listener(|this, _: &CopyFailureMessage, _, cx| this.copy_message(cx)))
            .on_action(cx.listener(|this, _: &CopyStackTrace, _, cx| this.copy_stack(cx)))
            .on_action(cx.listener(|this, _: &CopyOutput, _, cx| this.copy_output(cx)));
        match self.target.clone() {
            DetailsTarget::Output(project) => root
                .child(self.render_output_header(&project, cx))
                .child(self.render_output(&project, cx))
                .into_any_element(),
            DetailsTarget::Row(key) => match self.data(cx) {
                Some(data) => root
                    .child(self.render_header(&data, cx))
                    .when(!data.is_group, |root| root.child(self.render_tabs(cx)))
                    .child(self.render_body(&data, cx))
                    .into_any_element(),
                None => {
                    let text = match key {
                        TestRowKey::Node {
                            kind: dotnet::NodeKind::Method | dotnet::NodeKind::Row,
                            ..
                        } => "This test is no longer listed.",
                        _ => "This group is no longer listed.",
                    };
                    root.p_2()
                        .child(Label::new(text).color(Color::Muted))
                        .into_any_element()
                }
            },
        }
    }
}

impl TestDetailsView {
    fn render_header(&self, data: &DetailsData, cx: &mut Context<Self>) -> impl IntoElement {
        let (icon, color) = state_icon(data.summary.state());
        let mut facts = Vec::new();
        if !data.is_group {
            facts.push(
                match data.summary.state() {
                    TestState::Passed => "Passed",
                    TestState::Failed => "Failed",
                    TestState::Skipped => "Skipped",
                    TestState::Running => "Running",
                    TestState::NotRun => "Not run",
                }
                .to_string(),
            );
        }
        if let Some(duration) = data.duration {
            facts.push(format_duration(duration));
        }
        if let Some(started) = &data.started {
            facts.push(started.clone());
        }
        if data.is_group {
            facts.push(data.summary.describe());
        }
        let can_act = data.can_run;
        let focus_handle = self.focus_handle.clone();
        let full_name = data.full_name.clone();
        h_flex()
            .id("details-header")
            .debug_selector(|| "details-header".into())
            .p_2()
            .gap_1()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(Icon::new(icon).size(IconSize::Small).color(color))
            .child(
                v_flex()
                    .id("details-title")
                    .min_w_0()
                    .flex_1()
                    .tooltip(Tooltip::text(full_name))
                    .child(
                        Label::new(data.title.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        Label::new(facts.join(" · "))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                IconButton::new("details-rerun", IconName::HistoryRerun)
                    .shape(IconButtonShape::Square)
                    .disabled(!can_act)
                    .tooltip(Tooltip::text("Re-run"))
                    .on_click(cx.listener(|this, _, window, cx| this.rerun(false, window, cx))),
            )
            .child(
                IconButton::new("details-debug", IconName::Debug)
                    .shape(IconButtonShape::Square)
                    .disabled(!can_act)
                    .tooltip(Tooltip::text("Debug"))
                    .on_click(cx.listener(|this, _, window, cx| this.rerun(true, window, cx))),
            )
            .child(
                IconButton::new("details-source", IconName::FileCode)
                    .shape(IconButtonShape::Square)
                    .disabled(!data.has_source)
                    .tooltip(Tooltip::text("Go to Source"))
                    .on_click(cx.listener(|this, _, window, cx| this.go_to_source(window, cx))),
            )
            .child(
                PopoverMenu::new("details-copy")
                    .trigger(
                        IconButton::new("details-copy-trigger", IconName::Copy)
                            .shape(IconButtonShape::Square)
                            .tooltip(Tooltip::text("Copy")),
                    )
                    .menu(move |window, cx| {
                        let focus_handle = focus_handle.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            menu.context(focus_handle)
                                .action("Copy Message", CopyFailureMessage.boxed_clone())
                                .action("Copy Stack Trace", CopyStackTrace.boxed_clone())
                                .action("Copy Output", CopyOutput.boxed_clone())
                        }))
                    }),
            )
            .when(!self.in_tab, |header| {
                header.child(
                    div().debug_selector(|| "details-open-in-tab".into()).child(
                        IconButton::new("details-open-in-tab", IconName::Maximize)
                            .shape(IconButtonShape::Square)
                            .tooltip(Tooltip::text("Open in Tab"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_in_tab(window, cx)),
                            ),
                    ),
                )
            })
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = |label: &'static str, tab: DetailsTab| {
            ToggleButtonSimple::new(
                label,
                cx.listener(move |this, _, _, cx| {
                    this.tab = tab;
                    cx.notify();
                }),
            )
        };
        h_flex().p_2().flex_shrink_0().child(
            ToggleButtonGroup::single_row(
                "details-tabs",
                [
                    tab("Result", DetailsTab::Result),
                    tab("Output", DetailsTab::Output),
                    tab("History", DetailsTab::History),
                ],
            )
            .style(ToggleButtonGroupStyle::Outlined)
            .size(ToggleButtonGroupSize::Default)
            .label_size(LabelSize::Small)
            .auto_width()
            .selected_index(match self.tab {
                DetailsTab::Result => 0,
                DetailsTab::Output => 1,
                DetailsTab::History => 2,
            }),
        )
    }

    fn render_body(&self, data: &DetailsData, cx: &mut Context<Self>) -> impl IntoElement {
        let content = if data.is_group {
            self.render_group(data, cx).into_any_element()
        } else {
            match self.tab {
                DetailsTab::Result => self.render_result(data, cx).into_any_element(),
                DetailsTab::Output => self.render_test_output(data, cx).into_any_element(),
                DetailsTab::History => self.render_history(data).into_any_element(),
            }
        };
        v_flex()
            .id("test-details-body")
            .flex_1()
            .min_h_0()
            .p_2()
            .gap_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .child(content)
    }

    fn render_group(&self, data: &DetailsData, cx: &mut Context<Self>) -> impl IntoElement {
        if data.rows.is_empty() {
            let text = match &data.message {
                Some(message) => message.clone(),
                None => "There are no tests here yet.".to_string(),
            };
            let color = if data.message.is_some() {
                Color::Error
            } else {
                Color::Muted
            };
            return v_flex().child(Label::new(text).size(LabelSize::Small).color(color));
        }
        let hidden_rows = data.hidden_rows;
        v_flex().children(
            data.rows
                .iter()
                .enumerate()
                .map(|(index, row)| {
                    let (icon, color) = state_icon(row.summary.state());
                    let key = row.key.clone();
                    let end = match row.duration {
                        Some(duration) if row.summary.total == 1 => format_duration(duration),
                        _ => row.summary.describe(),
                    };
                    h_flex()
                        .id(("detail-row", index))
                        .debug_selector(|| format!("detail-row-{index}"))
                        .gap_1p5()
                        .py_0p5()
                        .cursor_pointer()
                        .rounded_sm()
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_row(key.clone(), window, cx)
                        }))
                        .child(Icon::new(icon).size(IconSize::Small).color(color))
                        .child(
                            div().min_w_0().flex_1().child(
                                Label::new(row.label.clone())
                                    .size(LabelSize::Small)
                                    .truncate(),
                            ),
                        )
                        .child(Label::new(end).size(LabelSize::XSmall).color(Color::Muted))
                        .into_any_element()
                })
                .chain((hidden_rows > 0).then(|| {
                    Label::new(format!("and {hidden_rows} more"))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .into_any_element()
                })),
        )
    }

    fn render_result(&self, data: &DetailsData, cx: &mut Context<Self>) -> impl IntoElement {
        let mut content = v_flex().gap_1();
        if data.summary.state() == TestState::NotRun && data.message.is_none() {
            return content.child(
                Label::new("This test has not run yet.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        if let Some(pair) = &data.expected_actual {
            content = content.child(self.render_diff(pair, cx));
        }
        if let Some(message) = &data.message {
            let open = self.message_open.unwrap_or(data.expected_actual.is_none());
            content = content.child(self.render_message(
                message,
                open,
                data.expected_actual.is_some(),
                cx,
            ));
        } else if data.frames.is_empty() {
            content = content.child(
                Label::new(match data.summary.state() {
                    TestState::Passed => "The test passed.",
                    TestState::Skipped => "The test was skipped.",
                    _ => "The test reported nothing.",
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        for (index, group) in data.frames.iter().enumerate() {
            content = content.child(self.render_frame_group(index, group, cx));
        }
        content
    }

    fn render_message(
        &self,
        message: &str,
        open: bool,
        collapsible: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let text = Label::new(message.to_string())
            .size(LabelSize::Small)
            .buffer_font(cx);
        if !collapsible {
            return v_flex().child(text).into_any_element();
        }
        v_flex()
            .child(
                h_flex()
                    .id("details-message")
                    .debug_selector(|| "details-message".into())
                    .gap_1()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.message_open = Some(!open);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new("Message")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .when(open, |this| this.child(text))
            .into_any_element()
    }

    fn render_diff(&self, pair: &ExpectedActual, cx: &mut Context<Self>) -> impl IntoElement {
        let (expected_ranges, actual_ranges) = if pair.expected.chars().count() > MAX_DIFF_CHARS
            || pair.actual.chars().count() > MAX_DIFF_CHARS
        {
            (Vec::new(), Vec::new())
        } else {
            language::word_diff_ranges(&pair.expected, &pair.actual, DiffOptions::default())
        };
        let status = cx.theme().status();
        let line =
            |label: &'static str, text: &str, ranges: Vec<std::ops::Range<usize>>, background| {
                let highlight = HighlightStyle {
                    background_color: Some(background),
                    ..Default::default()
                };
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .w(px(56.))
                            .flex_shrink_0()
                            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
                    )
                    .child(
                        div().min_w_0().text_buffer(cx).text_ui_sm(cx).child(
                            StyledText::new(text.to_string()).with_highlights(
                                ranges.into_iter().map(|range| (range, highlight)),
                            ),
                        ),
                    )
            };
        v_flex()
            .id("details-diff")
            .debug_selector(|| "details-diff".into())
            .gap_0p5()
            .child(line(
                "Expected",
                &pair.expected,
                expected_ranges,
                status.deleted_background,
            ))
            .child(line(
                "Actual",
                &pair.actual,
                actual_ranges,
                status.created_background,
            ))
    }

    fn render_frame_group(
        &self,
        index: usize,
        group: &FrameGroup,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match group {
            FrameGroup::User(frame) => {
                let clicked = frame.clone();
                let tooltip = frame
                    .location
                    .as_ref()
                    .map(|location| format!("{}:{}", location.path, location.line));
                div()
                    .id(("details-frame", index))
                    .debug_selector(|| format!("details-frame-{index}"))
                    .cursor_pointer()
                    .when_some(tooltip, |this, tooltip| {
                        this.tooltip(Tooltip::text(tooltip))
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.open_frame(&clicked, window, cx)
                        }),
                    )
                    .child(
                        Label::new(frame_label(frame))
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                    .into_any_element()
            }
            FrameGroup::Hidden(frames) => {
                let key = (
                    index,
                    frames
                        .first()
                        .map(|frame| frame.text.clone())
                        .unwrap_or_default(),
                );
                let open = self.open_frames.contains(&key);
                v_flex()
                    .child(
                        h_flex()
                            .id(("details-hidden-frames", index))
                            .debug_selector(|| format!("details-hidden-frames-{index}"))
                            .gap_1()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.open_frames.remove(&key) {
                                    this.open_frames.insert(key.clone());
                                }
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::Small)
                                .color(Color::Muted),
                            )
                            .child(
                                Label::new(match frames.len() {
                                    1 => "1 frame hidden".to_string(),
                                    count => format!("{count} frames hidden"),
                                })
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            ),
                    )
                    .when(open, |this| {
                        this.children(frames.iter().map(|frame| {
                            div().pl_4().child(
                                Label::new(frame.text.clone())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }))
                    })
                    .into_any_element()
            }
        }
    }

    fn render_test_output(&self, data: &DetailsData, cx: &mut Context<Self>) -> impl IntoElement {
        let section = |heading: Option<&'static str>, text: &str| {
            v_flex()
                .gap_0p5()
                .children(heading.map(|heading| {
                    Label::new(heading)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                }))
                .child(
                    Label::new(text.to_string())
                        .size(LabelSize::Small)
                        .buffer_font(cx),
                )
        };
        let has_both = data.stdout.is_some() && data.stderr.is_some();
        let mut content = v_flex().gap_2();
        if let Some(stdout) = &data.stdout {
            content = content.child(section(has_both.then_some("Standard output"), stdout));
        }
        if let Some(stderr) = &data.stderr {
            content = content.child(section(Some("Standard error"), stderr));
        }
        if data.stdout.is_none() && data.stderr.is_none() {
            content = content.child(
                Label::new("This test wrote no output.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        content
    }

    fn render_history(&self, data: &DetailsData) -> impl IntoElement {
        if data.history.is_empty() {
            return v_flex().child(
                Label::new("No earlier runs this session.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        v_flex().children(data.history.iter().map(|entry| {
            let (icon, color) = state_icon(entry.state);
            h_flex()
                .gap_1p5()
                .py_0p5()
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(Label::new(format_duration(entry.duration)).size(LabelSize::Small))
                .children(entry.started.clone().map(|started| {
                    Label::new(started)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }))
        }))
    }

    fn render_output_header(&self, project: &str, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("output-header")
            .debug_selector(|| "output-header".into())
            .p_2()
            .gap_1()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::Terminal)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(Label::new(self.title(cx)).size(LabelSize::Small).truncate()),
            )
            .child(
                IconButton::new("output-copy", IconName::Copy)
                    .shape(IconButtonShape::Square)
                    .disabled(
                        self.panel
                            .upgrade()
                            .is_none_or(|panel| panel.read(cx).log_text(project).is_none()),
                    )
                    .tooltip(Tooltip::text("Copy Output"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_output(cx))),
            )
            .when(!self.in_tab, |header| {
                header.child(
                    IconButton::new("output-open-in-tab", IconName::Maximize)
                        .shape(IconButtonShape::Square)
                        .tooltip(Tooltip::text("Open in Tab"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_in_tab(window, cx))),
                )
            })
    }

    fn render_output(&self, project: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(panel) = self.panel.upgrade() else {
            return div().into_any_element();
        };
        let panel = panel.read(cx);
        if !panel.has_project(project) {
            return div()
                .p_2()
                .child(Label::new("This project is no longer listed.").color(Color::Muted))
                .into_any_element();
        }
        let Some(log) = panel.log_of(project) else {
            return div()
                .p_2()
                .child(Label::new("This project has not run anything yet.").color(Color::Muted))
                .into_any_element();
        };
        let exit = match log.exit_code {
            None => "running".to_string(),
            Some(Some(code)) => format!("exit code {code}"),
            Some(None) => "stopped by a signal".to_string(),
        };
        let count = log.lines.len();
        let project = project.to_string();
        v_flex()
            .size_full()
            .min_h_0()
            .child(
                v_flex()
                    .p_2()
                    .gap_0p5()
                    .flex_shrink_0()
                    .child(
                        Label::new(format!("$ {}", log.command))
                            .size(LabelSize::XSmall)
                            .buffer_font(cx),
                    )
                    .child(
                        Label::new(format!("in {}", log.directory))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .buffer_font(cx),
                    )
                    .child(
                        Label::new(exit)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .buffer_font(cx),
                    ),
            )
            .child(
                uniform_list(
                    "output-lines",
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        let lines: Vec<String> = this
                            .panel
                            .upgrade()
                            .and_then(|panel| {
                                let log = panel.read(cx).log_of(&project)?;
                                Some(
                                    log.lines
                                        .iter()
                                        .skip(range.start)
                                        .take(range.len())
                                        .cloned()
                                        .collect(),
                                )
                            })
                            .unwrap_or_default();
                        lines
                            .into_iter()
                            .enumerate()
                            .map(|(offset, line)| {
                                let index = range.start + offset;
                                div()
                                    .debug_selector(|| format!("output-line-{index}"))
                                    .px_2()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(
                                        Label::new(line)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted)
                                            .buffer_font(cx)
                                            .single_line(),
                                    )
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.output_scroll)
                .flex_1()
                .min_h_0(),
            )
            .into_any_element()
    }
}

/// `at Ns.C.M() SampleTests.cs:21`: the frame without the directory of its file.
fn frame_label(frame: &StackFrame) -> String {
    let Some(location) = &frame.location else {
        return frame.text.clone();
    };
    let head = frame
        .text
        .rsplit_once(" in ")
        .map_or(frame.text.as_str(), |(head, _)| head);
    let file = location
        .path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&location.path);
    format!("{head}  {file}:{}", location.line)
}

/// Opens `target` in a centre tab, or shows the tab that already holds it.
pub fn open_in_tab(
    workspace: &mut Workspace,
    panel: Entity<TestPanel>,
    target: DetailsTarget,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let pane = workspace.active_pane().clone();
    let existing = pane
        .read(cx)
        .items_of_type::<TestDetailsView>()
        .find(|view| view.read(cx).target() == &target);
    if let Some(existing) = existing {
        let index = pane.read(cx).index_for_item(&existing);
        if let Some(index) = index {
            pane.update(cx, |pane, cx| {
                pane.activate_item(index, true, true, window, cx)
            });
            return;
        }
    }
    let view = cx.new(|cx| TestDetailsView::new(panel, target, true, cx));
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

/// The splitter handle that sits on the border between the list and the details.
pub fn render_splitter(cx: &mut Context<TestPanel>) -> AnyElement {
    const HANDLE_HEIGHT: f32 = 8.;
    div()
        .id("test-details-resize-container")
        .relative()
        .w_full()
        .flex_shrink_0()
        .h(px(1.))
        .bg(cx.theme().colors().border_variant)
        .child(
            div()
                .id("test-details-resize-handle")
                .absolute()
                .top(px(-HANDLE_HEIGHT / 2.))
                .h(px(HANDLE_HEIGHT))
                .w_full()
                .cursor_row_resize()
                .block_mouse_except_scroll()
                .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.reset_details_height(cx);
                    }
                    cx.stop_propagation();
                }))
                .on_drag(DraggedDetailsHandle, |_, _, _, cx| cx.new(|_| gpui::Empty)),
        )
        .into_any_element()
}

/// What a drag of the splitter does to the panel's details height.
pub fn drag_details_height(event: &DragMoveEvent<DraggedDetailsHandle>) -> Pixels {
    clamp_details_height(
        event.bounds.size.height,
        event.bounds.bottom() - event.event.position.y,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_details_height_follows_the_drag_and_stays_inside_the_panel() {
        // A normal drag keeps what was asked for.
        assert_eq!(clamp_details_height(px(600.), px(280.)), px(280.));
        // Below the minimum: the details keep MIN_PANE.
        assert_eq!(clamp_details_height(px(600.), px(10.)), px(MIN_PANE));
        assert_eq!(clamp_details_height(px(600.), Pixels::ZERO), px(MIN_PANE));
        // Above the maximum: the list keeps MIN_PANE.
        assert_eq!(
            clamp_details_height(px(600.), px(900.)),
            px(600. - MIN_PANE)
        );
        // A container too small for both panes gives the details the minimum, never a negative size.
        assert_eq!(clamp_details_height(px(100.), px(50.)), px(MIN_PANE));
        assert_eq!(clamp_details_height(Pixels::ZERO, px(50.)), px(MIN_PANE));
        assert_eq!(clamp_details_height(px(600.), px(-40.)), px(MIN_PANE));
    }

    #[test]
    fn word_diff_marks_the_words_that_changed() {
        let ranges =
            |old: &str, new: &str| language::word_diff_ranges(old, new, DiffOptions::default());
        assert_eq!(
            ranges("hello there", "hello world"),
            (vec![6..11], vec![6..11])
        );
        assert_eq!(ranges("3", "2"), (vec![0..1], vec![0..1]));
        assert_eq!(ranges("[1, 2, 3]", "[1, 2, 4]"), (vec![7..8], vec![7..8]));
        assert_eq!(ranges("same", "same"), (vec![], vec![]));
        assert_eq!(ranges("say \"ho\"", "say \"hi\""), (vec![5..7], vec![5..7]));
        // xunit's two records: only the age differs.
        assert_eq!(
            ranges(
                "Person { Name = Ada, Age = 36 }",
                "Person { Name = Ada, Age = 37 }"
            ),
            (vec![27..29], vec![27..29])
        );
    }

    #[test]
    fn a_frame_is_shown_without_the_directory_of_its_file() {
        let frame = StackFrame {
            text: "at Demo.Tests.SampleTests.Fails() in /work/Demo/SampleTests.cs:line 21"
                .to_string(),
            location: Some(dotnet::SourceLocation {
                path: "/work/Demo/SampleTests.cs".to_string(),
                line: 21,
            }),
        };
        assert_eq!(
            frame_label(&frame),
            "at Demo.Tests.SampleTests.Fails()  SampleTests.cs:21"
        );
        let hidden = StackFrame {
            text: "at Xunit.Assert.Equal()".to_string(),
            location: None,
        };
        assert_eq!(frame_label(&hidden), "at Xunit.Assert.Equal()");
    }
}
