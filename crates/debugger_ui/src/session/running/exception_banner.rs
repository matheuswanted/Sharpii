use dap::{ExceptionDetails, ExceptionInfoResponse, StoppedEventReason};
use gpui::{ClipboardItem, Context, Empty, Entity, Subscription, Task};
use project::debugger::session::{Session, SessionEvent, ThreadId, ThreadStatus};
use ui::{Banner, Tooltip, prelude::*};
use util::ResultExt as _;

/// One exception and the ones it wraps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExceptionNode {
    pub type_name: String,
    pub message: String,
    pub stack_trace: Option<String>,
    pub inner: Vec<ExceptionNode>,
}

impl ExceptionNode {
    /// The type is `details.fullTypeName`, else `details.typeName`, else `exceptionId` without a `CLR/`
    /// prefix; the message is `details.message`, else `description`, else empty.
    pub(crate) fn from_response(response: &ExceptionInfoResponse) -> Self {
        let mut node = response
            .details
            .as_ref()
            .map(Self::from_details)
            .unwrap_or_else(|| Self {
                type_name: String::new(),
                message: String::new(),
                stack_trace: None,
                inner: Vec::new(),
            });
        if node.type_name.is_empty() {
            let id = response.exception_id.as_str();
            node.type_name = id.strip_prefix("CLR/").unwrap_or(id).to_string();
        }
        if node.message.is_empty() {
            node.message = response.description.clone().unwrap_or_default();
        }
        node
    }

    fn from_details(details: &ExceptionDetails) -> Self {
        Self {
            type_name: details
                .full_type_name
                .clone()
                .or_else(|| details.type_name.clone())
                .unwrap_or_default(),
            message: details.message.clone().unwrap_or_default(),
            stack_trace: details.stack_trace.clone(),
            inner: details
                .inner_exception
                .iter()
                .flatten()
                .map(Self::from_details)
                .collect(),
        }
    }

    /// `Type: message`, or just `Type` for an empty message.
    pub(crate) fn headline(&self) -> String {
        if self.message.is_empty() {
            self.type_name.clone()
        } else {
            format!("{}: {}", self.type_name, self.message)
        }
    }

    /// The headline, then the stack trace, then each inner exception as `\n ---> ` and its own text.
    /// A readable form, not byte-identical to `Exception.ToString()`.
    pub(crate) fn copy_text(&self) -> String {
        let mut text = self.headline();
        if let Some(stack_trace) = self.stack_trace.as_deref().map(str::trim_end)
            && !stack_trace.is_empty()
        {
            text.push('\n');
            text.push_str(stack_trace);
        }
        for inner in &self.inner {
            text.push_str("\n ---> ");
            text.push_str(&inner.copy_text());
        }
        text
    }

    /// The headline of this exception, then `Caused by <headline>` for every wrapped one, outermost first.
    fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.headline()];
        self.push_causes(&mut lines);
        lines
    }

    fn push_causes(&self, lines: &mut Vec<String>) {
        for inner in &self.inner {
            lines.push(format!("Caused by {}", inner.headline()));
            inner.push_causes(lines);
        }
    }
}

/// Shows what exception the program is stopped on, above the panes of a debug session.
pub(crate) struct ExceptionBanner {
    session: Entity<Session>,
    stop: Option<(ThreadId, ExceptionNode)>,
    dismissed: bool,
    // Replacing the task cancels an older request.
    request: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ExceptionBanner {
    pub(crate) fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let _subscriptions = vec![
            cx.subscribe(&session, |this, _, event, cx| {
                if matches!(event, SessionEvent::Stopped(_)) {
                    this.on_stopped(cx);
                }
            }),
            // Continuing or stepping changes the thread status without a `Stopped` event.
            cx.observe(&session, |_, _, cx| cx.notify()),
        ];
        Self {
            session,
            stop: None,
            dismissed: false,
            request: Task::ready(()),
            _subscriptions,
        }
    }

    /// Forgets the previous stop. Asks for the exception only when the adapter stopped for one and can
    /// describe it: SharpDbg answers `exceptionInfo` at any other stop with the previous exception.
    fn on_stopped(&mut self, cx: &mut Context<Self>) {
        self.stop = None;
        self.dismissed = false;
        self.request = Task::ready(());
        cx.notify();

        let request = self.session.update(cx, |session, _| {
            let thread_id = session.last_stop_thread()?;
            (session.last_stop_reason() == Some(&StoppedEventReason::Exception)
                && session
                    .capabilities()
                    .supports_exception_info_request
                    .unwrap_or_default())
            .then(|| (thread_id, session.exception_info(thread_id)))
        });
        let Some((thread_id, request)) = request else {
            return;
        };

        self.request = cx.spawn(async move |this, cx| {
            let Some(response) = request.await.log_err() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.stop = Some((thread_id, ExceptionNode::from_response(&response)));
                cx.notify();
            })
            .log_err();
        });
    }

    fn visible_node(&self, cx: &App) -> Option<&ExceptionNode> {
        let (thread_id, node) = self.stop.as_ref()?;
        (!self.dismissed
            && self.session.read(cx).thread_status(*thread_id) == ThreadStatus::Stopped)
            .then_some(node)
    }

    #[cfg(test)]
    pub(crate) fn visible_text(&self, cx: &App) -> Option<String> {
        self.visible_node(cx).map(|node| node.lines().join("\n"))
    }

    pub(crate) fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.dismissed = true;
        cx.notify();
    }

    pub(crate) fn copy_details(&self, cx: &mut App) {
        if let Some((_, node)) = &self.stop {
            cx.write_to_clipboard(ClipboardItem::new_string(node.copy_text()));
        }
    }
}

impl Render for ExceptionBanner {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(node) = self.visible_node(cx) else {
            return Empty.into_any_element();
        };
        let lines = node.lines();

        div()
            .p_1()
            .child(
                Banner::new()
                    .severity(Severity::Error)
                    .children(lines.into_iter().enumerate().map(|(index, line)| {
                        div()
                            .id(("exception-line", index))
                            .min_w_0()
                            .tooltip(Tooltip::text(line.clone()))
                            .child(
                                Label::new(line)
                                    .single_line()
                                    .truncate()
                                    .size(LabelSize::Small)
                                    .when(index > 0, |label| label.color(Color::Muted)),
                            )
                            .into_any_element()
                    }))
                    .action_slot(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("exception-copy-details", "Copy Details")
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|this, _, _, cx| this.copy_details(cx))),
                            )
                            .child(
                                IconButton::new("exception-dismiss", IconName::Close)
                                    .icon_size(IconSize::Indicator)
                                    .tooltip(Tooltip::text("Dismiss"))
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            ),
                    ),
            )
            .into_any_element()
    }
}
