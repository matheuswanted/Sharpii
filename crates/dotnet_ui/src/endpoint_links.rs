use std::{cell::RefCell, collections::VecDeque, ops::Range, sync::Arc, time::Duration};

use dotnet::{
    HttpClientUrl, InterpolatedSegment, extract_http_client_urls, is_dotnet_directory,
    match_client_url,
};
use editor::{
    CustomLinkRequest, CustomLinkResult, CustomLinkTarget, Editor, EditorEvent, HighlightKey,
    MultiBufferOffset,
};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, HighlightStyle, Subscription, Task,
    UnderlineStyle, WeakEntity, px,
};
use language::{Buffer, BufferEvent};
use project::Project;
use text::{BufferId, BufferSnapshot as TextBufferSnapshot, ToOffset as _};
use ui::prelude::ActiveTheme as _;
use util::ResultExt as _;
use workspace::Workspace;

use crate::{
    endpoint_index::{EndpointIndex, EndpointIndexRegistry},
    solution_view::root_file_names,
};

const HIGHLIGHT_DEBOUNCE: Duration = Duration::from_millis(250);
const URL_CACHE_CAPACITY: usize = 8;

struct CachedBufferUrls {
    buffer_id: BufferId,
    snapshot: TextBufferSnapshot,
    urls: Arc<Vec<HttpClientUrl>>,
}

/// Small per-`App` LRU cache of extracted HTTP client URLs keyed by `(BufferId, version)` so
/// hovering across a C# test file stays O(1).
#[derive(Default)]
struct UrlScanCache(RefCell<VecDeque<CachedBufferUrls>>);

impl Global for UrlScanCache {}

impl UrlScanCache {
    fn urls_for(snapshot: &TextBufferSnapshot, cx: &App) -> Arc<Vec<HttpClientUrl>> {
        let buffer_id = snapshot.remote_id();
        if let Some(cache) = cx.try_global::<Self>() {
            let mut entries = cache.0.borrow_mut();
            if let Some(position) = entries.iter().position(|entry| {
                entry.buffer_id == buffer_id && entry.snapshot.version() == snapshot.version()
            }) && let Some(entry) = entries.remove(position)
            {
                let urls = entry.urls.clone();
                entries.push_front(entry);
                return urls;
            }
            drop(entries);

            let text = snapshot.text();
            let urls = Arc::new(extract_http_client_urls(&text));

            let mut entries = cache.0.borrow_mut();
            entries.retain(|entry| entry.buffer_id != buffer_id);
            if entries.len() >= URL_CACHE_CAPACITY {
                entries.pop_back();
            }
            entries.push_front(CachedBufferUrls {
                buffer_id,
                snapshot: snapshot.clone(),
                urls: urls.clone(),
            });
            return urls;
        }

        let text = snapshot.text();
        Arc::new(extract_http_client_urls(&text))
    }
}

/// Registers clickable HTTP client URL links, ensures `.NET` workspaces eagerly attach a shared
/// `EndpointIndex`, and underlines matched HTTP client URL strings in open C# editors.
pub fn init(cx: &mut App) {
    cx.set_global(UrlScanCache::default());
    editor::register_custom_link_provider(resolve_endpoint_link, cx);

    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let project = workspace.project().clone();
        if !project.read(cx).is_local() {
            return;
        }
        let watcher = cx.new(|cx| WorkspaceEndpointWatcher::new(project, cx));
        cx.on_release(move |_, _| drop(watcher)).detach();
    })
    .detach();

    cx.observe_new(|editor: &mut Editor, _, cx| {
        let Some(project) = editor.project().cloned() else {
            return;
        };
        if !project.read(cx).is_local() {
            return;
        }
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return;
        };
        if !is_csharp_or_cs_file(&buffer, cx) {
            return;
        }
        let editor_entity = cx.entity();
        let highlighter =
            cx.new(|cx| EndpointLinkHighlighter::new(editor_entity, project, buffer, cx));
        cx.on_release(move |_, _| drop(highlighter)).detach();
    })
    .detach();
}

/// Resolves an HTTP client URL string at `request.position` in a C# buffer to its matching
/// ASP.NET endpoint definition(s).
pub(crate) fn resolve_endpoint_link(
    request: &CustomLinkRequest<'_>,
    cx: &App,
) -> Option<CustomLinkResult> {
    let buffer = request.buffer.read(cx);
    if !is_csharp_language(buffer) {
        return None;
    }

    let index = EndpointIndexRegistry::get(request.project.entity_id(), cx)?;
    let snapshot = index.read(cx).snapshot();
    if snapshot.endpoints.is_empty() {
        return None;
    }

    let text_snapshot = buffer.text_snapshot();
    let offset = request.position.to_offset(&text_snapshot);
    let urls = UrlScanCache::urls_for(&text_snapshot, cx);

    let url = urls.iter().find(|candidate| {
        candidate.byte_range.contains(&offset)
            && !candidate
                .hole_ranges
                .iter()
                .any(|hole| hole.contains(&offset))
    })?;

    let mut matched_indices = match_client_url(url, &snapshot.endpoints);
    if matched_indices.is_empty() {
        return None;
    }
    if let Some(buffer_worktree_id) = buffer.file().map(|file| file.worktree_id(cx)) {
        let same_worktree: Vec<usize> = matched_indices
            .iter()
            .copied()
            .filter(|&endpoint_index| {
                snapshot
                    .origins
                    .get(endpoint_index)
                    .is_some_and(|origin| origin.worktree_id == buffer_worktree_id)
            })
            .collect();
        if !same_worktree.is_empty() {
            matched_indices = same_worktree;
        }
    }

    let mut targets = Vec::with_capacity(matched_indices.len());
    let mut valid_indices = Vec::with_capacity(matched_indices.len());
    for &endpoint_index in &matched_indices {
        let (Some(indexed), Some(origin)) = (
            snapshot.endpoints.get(endpoint_index),
            snapshot.origins.get(endpoint_index),
        ) else {
            continue;
        };
        if origin.abs_path.as_os_str().is_empty() {
            continue;
        }
        valid_indices.push(endpoint_index);
        targets.push(CustomLinkTarget {
            abs_path: origin.abs_path.clone(),
            row: indexed.endpoint.line.saturating_sub(1),
            column: 0,
        });
    }
    if targets.is_empty() {
        return None;
    }

    let tooltip = build_tooltip(url, &valid_indices, &snapshot);
    let range = text_snapshot.anchor_before(url.byte_range.start)
        ..text_snapshot.anchor_after(url.byte_range.end);

    Some(CustomLinkResult {
        range,
        targets,
        tooltip: Some(tooltip.into()),
    })
}

fn endpoint_file_uri(abs_path: &std::path::Path, line: u32) -> Option<String> {
    let mut uri = url::Url::from_file_path(abs_path).ok()?;
    let one_based_line = line.max(1);
    uri.set_fragment(Some(&format!("L{one_based_line}")));
    Some(uri.to_string())
}

fn endpoint_handler_label(indexed: &dotnet::IndexedEndpoint) -> String {
    let endpoint = &indexed.endpoint;
    if !endpoint.controller.is_empty() {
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
    }
}

fn build_tooltip(
    url: &HttpClientUrl,
    matched_indices: &[usize],
    snapshot: &crate::endpoint_index::EndpointSnapshot,
) -> String {
    if matched_indices.len() == 1
        && let Some(indexed) = snapshot.endpoints.get(matched_indices[0])
        && let Some(origin) = snapshot.origins.get(matched_indices[0])
    {
        let endpoint = &indexed.endpoint;
        let handler = endpoint_handler_label(indexed);
        let handler_markdown = match endpoint_file_uri(&origin.abs_path, endpoint.line) {
            Some(uri) => format!("[`{handler}`]({uri})"),
            None => format!("`{handler}`"),
        };
        let details = if origin.project.is_empty() {
            handler_markdown
        } else {
            format!("{handler_markdown} · `{}`", origin.project)
        };
        return format!(
            "**Endpoint** `{} /{}`\n{details} *(click link or ⌘+Click string to open)*",
            endpoint.verb, endpoint.route_template
        );
    }

    let display_path = format_url_segments(&url.segments);
    let request_label = match &url.verb {
        Some(verb) => format!("{verb} {display_path}"),
        None => display_path,
    };
    const MAX_TOOLTIP_MATCHES: usize = 8;
    let mut lines = vec![format!(
        "**{} matching endpoints** for `{request_label}` *(click link or ⌘+Click string to choose)*",
        matched_indices.len()
    )];
    for &endpoint_index in matched_indices.iter().take(MAX_TOOLTIP_MATCHES) {
        let (Some(indexed), Some(origin)) = (
            snapshot.endpoints.get(endpoint_index),
            snapshot.origins.get(endpoint_index),
        ) else {
            continue;
        };
        let endpoint = &indexed.endpoint;
        let handler = endpoint_handler_label(indexed);
        let handler_markdown = match endpoint_file_uri(&origin.abs_path, endpoint.line) {
            Some(uri) => format!("[`{handler}`]({uri})"),
            None => format!("`{handler}`"),
        };
        lines.push(format!(
            "- `{} /{}` — {handler_markdown}",
            endpoint.verb, endpoint.route_template
        ));
    }
    if matched_indices.len() > MAX_TOOLTIP_MATCHES {
        lines.push(format!(
            "- *…and {} more*",
            matched_indices.len() - MAX_TOOLTIP_MATCHES
        ));
    }
    lines.join("\n")
}

fn format_url_segments(segments: &[InterpolatedSegment]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    let mut formatted = String::new();
    for segment in segments {
        formatted.push('/');
        match segment {
            InterpolatedSegment::Literal(literal) => formatted.push_str(literal),
            InterpolatedSegment::Wildcard => formatted.push_str("{…}"),
        }
    }
    formatted
}

fn is_csharp_language(buffer: &Buffer) -> bool {
    buffer
        .language()
        .is_some_and(|language| language.name().as_ref() == "CSharp")
}

fn is_csharp_or_cs_file(buffer: &Entity<Buffer>, cx: &App) -> bool {
    let buffer_ref = buffer.read(cx);
    if is_csharp_language(buffer_ref) {
        return true;
    }
    buffer_ref.file().is_some_and(|file| {
        file.path()
            .as_unix_str()
            .rsplit_once('.')
            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("cs"))
    })
}

fn project_has_dotnet_root(project: &Entity<Project>, cx: &App) -> bool {
    project.read(cx).visible_worktrees(cx).any(|worktree| {
        let snapshot = worktree.read(cx).snapshot();
        is_dotnet_directory(&root_file_names(&snapshot))
    })
}

/// Lazily creates and holds the shared `EndpointIndex` for a workspace only when at least one
/// worktree root contains a `.sln`, `.slnx`, or `.csproj`. Performs zero work on non-.NET
/// workspaces.
struct WorkspaceEndpointWatcher {
    index: Option<Entity<EndpointIndex>>,
    _subscription: Option<Subscription>,
}

impl WorkspaceEndpointWatcher {
    fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        if project_has_dotnet_root(&project, cx) {
            let index = EndpointIndex::get_or_create(project, cx);
            return Self {
                index: Some(index),
                _subscription: None,
            };
        }

        let subscription = cx.subscribe(&project, |this, project, event, cx| {
            if this.index.is_some() {
                return;
            }
            let maybe_dotnet = match event {
                project::Event::WorktreeAdded(_) => project_has_dotnet_root(&project, cx),
                project::Event::WorktreeUpdatedEntries(_, changes) => {
                    changes.iter().any(|(path, _, _)| {
                        let name = path.as_unix_str();
                        !name.contains('/') && is_dotnet_directory(&[name])
                    }) && project_has_dotnet_root(&project, cx)
                }
                _ => false,
            };
            if maybe_dotnet {
                this.index = Some(EndpointIndex::get_or_create(project, cx));
                this._subscription = None;
            }
        });

        Self {
            index: None,
            _subscription: Some(subscription),
        }
    }
}

/// Debounced subtle underline highlighter for matched HTTP client URL strings in one open C#
/// editor.
struct EndpointLinkHighlighter {
    editor: WeakEntity<Editor>,
    project_id: EntityId,
    buffer: Entity<Buffer>,
    index_subscription: Option<Subscription>,
    refresh_task: Option<Task<()>>,
    last_scan: Option<(
        Arc<crate::endpoint_index::EndpointSnapshot>,
        TextBufferSnapshot,
    )>,
    _subscriptions: Vec<Subscription>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static HIGHLIGHT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl EndpointLinkHighlighter {
    fn new(
        editor: Entity<Editor>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let project_id = project.entity_id();
        let subscriptions = vec![
            cx.subscribe(&editor, |this, _, event, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.schedule_refresh(cx);
                }
            }),
            cx.subscribe(&buffer, |this, _, event, cx| {
                if matches!(event, BufferEvent::LanguageChanged(_)) {
                    this.schedule_refresh(cx);
                }
            }),
            cx.subscribe(&project, |this, _, event, cx| {
                if this.index_subscription.is_none()
                    && matches!(
                        event,
                        project::Event::WorktreeAdded(_)
                            | project::Event::WorktreeUpdatedEntries(_, _)
                    )
                {
                    this.schedule_refresh(cx);
                }
            }),
        ];

        let mut highlighter = Self {
            editor: editor.downgrade(),
            project_id,
            buffer,
            index_subscription: None,
            refresh_task: None,
            last_scan: None,
            _subscriptions: subscriptions,
        };
        highlighter.attach_index_if_present(cx);
        highlighter.schedule_refresh(cx);
        highlighter
    }

    fn attach_index_if_present(&mut self, cx: &mut Context<Self>) -> Option<Entity<EndpointIndex>> {
        let index = EndpointIndexRegistry::get(self.project_id, cx)?;
        if self.index_subscription.is_none() {
            self.index_subscription = Some(cx.observe(&index, |this, _, cx| {
                this.schedule_refresh(cx);
            }));
        }
        Some(index)
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HIGHLIGHT_DEBOUNCE).await;
            let work = this
                .update(cx, |this, cx| this.prepare_highlight_scan(cx))
                .log_err()
                .flatten();
            let Some((text_snapshot, snapshot)) = work else {
                return;
            };
            let matched_ranges: Vec<Range<usize>> = cx
                .background_spawn({
                    let text_snapshot = text_snapshot.clone();
                    async move {
                        let text = text_snapshot.text();
                        extract_http_client_urls(&text)
                            .into_iter()
                            .filter(|url| !match_client_url(url, &snapshot.endpoints).is_empty())
                            .map(|url| url.byte_range)
                            .collect()
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_highlights(&text_snapshot, matched_ranges, cx);
            })
            .log_err();
        }));
    }

    fn prepare_highlight_scan(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(
        TextBufferSnapshot,
        Arc<crate::endpoint_index::EndpointSnapshot>,
    )> {
        let (is_csharp, text_snapshot) = {
            let buffer = self.buffer.read(cx);
            (is_csharp_language(buffer), buffer.text_snapshot())
        };
        if !is_csharp {
            self.last_scan = None;
            self.clear_highlights(cx);
            return None;
        }
        let Some(index) = self.attach_index_if_present(cx) else {
            self.last_scan = None;
            self.clear_highlights(cx);
            return None;
        };
        let snapshot = index.read(cx).snapshot();
        if snapshot.endpoints.is_empty() {
            self.last_scan = None;
            self.clear_highlights(cx);
            return None;
        }
        if let Some((last_snapshot, last_text)) = &self.last_scan
            && Arc::ptr_eq(last_snapshot, &snapshot)
            && last_text.version() == text_snapshot.version()
        {
            return None;
        }
        self.last_scan = Some((snapshot.clone(), text_snapshot.clone()));
        #[cfg(test)]
        HIGHLIGHT_SCANS.with(|scans| scans.set(scans.get() + 1));
        Some((text_snapshot, snapshot))
    }

    fn clear_highlights(&self, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| {
                editor.clear_highlights(HighlightKey::DotnetEndpointLink, cx);
            })
            .ok();
    }

    fn apply_highlights(
        &self,
        scanned_snapshot: &TextBufferSnapshot,
        matched_ranges: Vec<Range<usize>>,
        cx: &mut Context<Self>,
    ) {
        let current_snapshot = self.buffer.read(cx).text_snapshot();
        if current_snapshot.version() != scanned_snapshot.version() {
            return;
        }

        self.editor
            .update(cx, |editor, cx| {
                if matched_ranges.is_empty() {
                    editor.clear_highlights(HighlightKey::DotnetEndpointLink, cx);
                    return;
                }
                let multi_snapshot = editor.buffer().read(cx).snapshot(cx);
                let max_len = multi_snapshot.len().0;
                let anchors: Vec<Range<editor::Anchor>> = matched_ranges
                    .into_iter()
                    .filter(|range| range.start < range.end && range.end <= max_len)
                    .map(|range| {
                        multi_snapshot.anchor_before(MultiBufferOffset(range.start))
                            ..multi_snapshot.anchor_after(MultiBufferOffset(range.end))
                    })
                    .collect();
                if anchors.is_empty() {
                    editor.clear_highlights(HighlightKey::DotnetEndpointLink, cx);
                    return;
                }
                let underline_color = cx.theme().colors().text_muted.opacity(0.6);
                let style = HighlightStyle {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(underline_color),
                        wavy: false,
                    }),
                    ..HighlightStyle::default()
                };
                editor.highlight_text(HighlightKey::DotnetEndpointLink, anchors, style, cx);
            })
            .ok();
    }
}
