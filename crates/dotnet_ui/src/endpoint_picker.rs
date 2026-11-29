use std::{cell::RefCell, collections::HashSet, rc::Rc, sync::Arc};

use dotnet::{EndpointQuery, browse, match_urls};
use gpui::{
    App, BackgroundExecutor, Context, DismissEvent, Entity, SharedString, Subscription, Task,
    TaskExt as _, WeakEntity, Window, actions, rems,
};
use picker::{Picker, PickerDelegate};
use project::{Project, WorktreeId};
use text::PointUtf16;
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

use crate::{
    endpoint_index::{EndpointIndex, EndpointSnapshot, IndexStatus},
    solution_view::active_dotnet_worktree,
    test_panel::open_location,
};

actions!(
    dotnet,
    [
        /// Finds an ASP.NET endpoint by URL or path and opens its action.
        FindEndpoint
    ]
);

/// One shared index per project (retrieved from `EndpointIndexRegistry` or lazily created when
/// opened) held by the action handler so it lives and dies with the workspace.
pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _cx| {
        let held_index: Rc<RefCell<Option<Entity<EndpointIndex>>>> = Rc::new(RefCell::new(None));
        workspace.register_action(move |workspace, _: &FindEndpoint, window, cx| {
            let project = workspace.project().clone();
            let index = held_index
                .borrow_mut()
                .get_or_insert_with(|| EndpointIndex::get_or_create(project.clone(), cx))
                .clone();
            let weak_workspace = cx.entity().downgrade();
            workspace.toggle_modal(window, cx, move |window, cx| {
                let delegate = EndpointPickerDelegate::new(weak_workspace, project, index.clone());
                let mut picker =
                    Picker::uniform_list(delegate, window, cx).initial_width(rems(48.));
                picker.delegate.index_subscription =
                    Some(cx.observe_in(&index, window, |picker, _, window, cx| {
                        picker.refresh(window, cx)
                    }));
                picker.delegate.project_subscription = Some(cx.subscribe_in(
                    &picker.delegate.project.clone(),
                    window,
                    |picker, _, event: &project::Event, window, cx| {
                        if matches!(event, project::Event::ActiveWorktreeChanged(_)) {
                            picker.refresh(window, cx);
                        }
                    },
                ));
                picker
            });
        });
    })
    .detach();
}

pub(crate) struct EndpointPickerDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    pub(crate) index: Entity<EndpointIndex>,
    /// The snapshot `matches` index into. Assigned only together with `matches`: the picker
    /// renders right after the delegate returns, and a new snapshot with old matches would send
    /// `render_match` to rows that no longer exist.
    pub(crate) snapshot: Arc<EndpointSnapshot>,
    pub(crate) matches: Vec<EndpointMatch>,
    selected_index: usize,
    index_subscription: Option<Subscription>,
    project_subscription: Option<Subscription>,
}

#[derive(Clone)]
pub(crate) struct EndpointMatch {
    /// Index into `snapshot.endpoints`.
    pub(crate) endpoint: usize,
    /// Byte offsets in `"/" + route_template`; empty for URL matches and the browse list.
    pub(crate) positions: Vec<usize>,
}

impl EndpointPickerDelegate {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        index: Entity<EndpointIndex>,
    ) -> Self {
        Self {
            workspace,
            project,
            index,
            snapshot: Arc::default(),
            matches: Vec::new(),
            selected_index: 0,
            index_subscription: None,
            project_subscription: None,
        }
    }
}

impl PickerDelegate for EndpointPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "find endpoint"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Find endpoint by URL or path...".into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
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

    fn no_matches_text(&self, _window: &mut Window, cx: &mut App) -> Option<SharedString> {
        Some(endpoint_empty_text(
            self.index.read(cx).status(),
            &self.snapshot,
        ))
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let snapshot = self.index.read(cx).snapshot();
        let active_worktree_id = active_worktree_filter(self.project.read(cx), cx);
        let parsed = EndpointQuery::parse(&query);
        if parsed.browses() {
            self.matches = browse_endpoints(&parsed, &snapshot, active_worktree_id);
            self.snapshot = snapshot;
            self.selected_index = 0;
            return Task::ready(());
        }

        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let matches =
                search_endpoints(parsed, snapshot.clone(), active_worktree_id, executor).await;
            this.update_in(cx, |this, _, cx| {
                let delegate = &mut this.delegate;
                delegate.snapshot = snapshot;
                delegate.matches = matches;
                delegate.selected_index = 0;
                cx.notify();
            })
            .log_err();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(found) = self.matches.get(self.selected_index) else {
            return;
        };
        open_endpoint(
            &self.workspace,
            &self.project,
            &self.snapshot,
            found,
            window,
            cx,
        );
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        endpoint_row(ix, selected, self.matches.get(ix)?, &self.snapshot)
    }
}

/// The worktree whose endpoints are listed: the active .NET folder, or every folder when none is.
pub(crate) fn active_worktree_filter(project: &Project, cx: &App) -> Option<WorktreeId> {
    active_dotnet_worktree(project, cx).map(|worktree| worktree.read(cx).id())
}

fn in_worktree(snapshot: &EndpointSnapshot, endpoint: usize, worktree: Option<WorktreeId>) -> bool {
    worktree.is_none_or(|id| {
        snapshot
            .origins
            .get(endpoint)
            .is_some_and(|origin| origin.worktree_id == id)
    })
}

/// Every endpoint a query without text lists (all of them, or those of one verb).
pub(crate) fn browse_endpoints(
    parsed: &EndpointQuery,
    snapshot: &EndpointSnapshot,
    worktree: Option<WorktreeId>,
) -> Vec<EndpointMatch> {
    browse(parsed, &snapshot.endpoints)
        .into_iter()
        .filter(|&endpoint| in_worktree(snapshot, endpoint, worktree))
        .map(|endpoint| EndpointMatch {
            endpoint,
            positions: Vec::new(),
        })
        .collect()
}

/// URL matches first, then fuzzy matches on the route template.
pub(crate) async fn search_endpoints(
    parsed: EndpointQuery,
    snapshot: Arc<EndpointSnapshot>,
    worktree: Option<WorktreeId>,
    executor: BackgroundExecutor,
) -> Vec<EndpointMatch> {
    let urls = executor
        .spawn({
            let snapshot = snapshot.clone();
            let parsed = parsed.clone();
            async move { match_urls(&parsed, &snapshot.endpoints) }
        })
        .await;
    // The result cap is the candidate count: the verb filter runs after the cap, so a
    // smaller cap could drop every row of the wanted verb.
    let fuzzy_matches = if parsed.text().is_empty() {
        Vec::new()
    } else {
        fuzzy::match_strings(
            &snapshot.candidates,
            parsed.text(),
            false,
            true,
            snapshot.candidates.len(),
            &Default::default(),
            executor,
        )
        .await
    };

    let urls: Vec<_> = urls
        .into_iter()
        .filter(|found| in_worktree(&snapshot, found.index, worktree))
        .collect();
    let already_listed: HashSet<usize> = urls.iter().map(|found| found.index).collect();
    let mut fuzzy_matches: Vec<_> = fuzzy_matches
        .into_iter()
        .filter(|found| {
            !already_listed.contains(&found.candidate_id)
                && in_worktree(&snapshot, found.candidate_id, worktree)
                && snapshot
                    .endpoints
                    .get(found.candidate_id)
                    .is_some_and(|indexed| parsed.allows(&indexed.endpoint))
        })
        .collect();
    fuzzy_matches.sort_by(|left, right| {
        let key = |found: &fuzzy::StringMatch| {
            snapshot.endpoints.get(found.candidate_id).map(|indexed| {
                (
                    indexed.endpoint.route_template.to_ascii_lowercase(),
                    indexed.verb_rank(),
                )
            })
        };
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| key(left).cmp(&key(right)))
    });

    urls.into_iter()
        .map(|found| EndpointMatch {
            endpoint: found.index,
            positions: Vec::new(),
        })
        .chain(fuzzy_matches.into_iter().map(|found| EndpointMatch {
            endpoint: found.candidate_id,
            positions: found.positions,
        }))
        .collect()
}

pub(crate) fn endpoint_empty_text(
    status: IndexStatus,
    snapshot: &EndpointSnapshot,
) -> SharedString {
    match status {
        IndexStatus::NotDotnet => "No .NET code found in this project.".into(),
        IndexStatus::Indexing => "Indexing endpoints...".into(),
        IndexStatus::Ready if snapshot.endpoints.is_empty() => "No endpoints found.".into(),
        IndexStatus::Ready => "No matching endpoints.".into(),
    }
}

/// Opens the file of `found` at the line of its action.
pub(crate) fn open_endpoint<D: PickerDelegate>(
    workspace: &WeakEntity<Workspace>,
    project: &Entity<Project>,
    snapshot: &EndpointSnapshot,
    found: &EndpointMatch,
    window: &mut Window,
    cx: &mut Context<Picker<D>>,
) {
    let (Some(indexed), Some(origin)) = (
        snapshot.endpoints.get(found.endpoint),
        snapshot.origins.get(found.endpoint),
    ) else {
        return;
    };
    let Some(worktree) = project.read(cx).worktree_for_id(origin.worktree_id, cx) else {
        return;
    };
    let absolute = worktree.read(cx).abs_path().join(&indexed.file);
    let position = PointUtf16::new(indexed.endpoint.line.saturating_sub(1), 0);
    open_location(workspace.clone(), absolute, Some(position), window, cx).detach_and_log_err(cx);
}

/// The file an endpoint is defined in, for previews.
pub(crate) fn endpoint_path(
    project: &Entity<Project>,
    snapshot: &EndpointSnapshot,
    found: &EndpointMatch,
    cx: &App,
) -> Option<std::path::PathBuf> {
    let indexed = snapshot.endpoints.get(found.endpoint)?;
    let origin = snapshot.origins.get(found.endpoint)?;
    let worktree = project.read(cx).worktree_for_id(origin.worktree_id, cx)?;
    Some(worktree.read(cx).abs_path().join(&indexed.file))
}

pub(crate) fn endpoint_row(
    ix: usize,
    selected: bool,
    found: &EndpointMatch,
    snapshot: &EndpointSnapshot,
) -> Option<ListItem> {
    let indexed = snapshot.endpoints.get(found.endpoint)?;
    let origin = snapshot.origins.get(found.endpoint)?;
    let endpoint = &indexed.endpoint;

    let route = if endpoint.unresolved {
        let label = if endpoint.route_template.is_empty() {
            "route not resolved".to_string()
        } else {
            format!("…/{} (prefix unresolved)", endpoint.route_template)
        };
        Label::new(label).color(Color::Muted).into_any_element()
    } else {
        HighlightedLabel::new(
            format!("/{}", endpoint.route_template),
            found.positions.clone(),
        )
        .into_any_element()
    };

    let handler = if !endpoint.controller.is_empty() {
        format!("{}.{}", endpoint.controller, endpoint.action)
    } else if !endpoint.action.is_empty() {
        endpoint.action.clone()
    } else {
        indexed
            .file
            .rsplit('/')
            .next()
            .unwrap_or(&indexed.file)
            .to_string()
    };
    let details = if origin.project.is_empty() {
        handler
    } else {
        format!("{handler}  -  {}", origin.project)
    };

    Some(
        ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .child(
                v_flex()
                    .child(
                        h_flex()
                            .child(
                                div().w(rems(4.)).child(
                                    Label::new(endpoint.verb.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Accent),
                                ),
                            )
                            .child(route),
                    )
                    .child(
                        h_flex().child(div().w(rems(4.))).child(
                            Label::new(details)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    ),
            ),
    )
}
