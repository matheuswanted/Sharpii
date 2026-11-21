use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow};
use dotnet::{
    Endpoint, FileEndpointScan, GroupHelperCall, SourcePosition, UnresolvedKind, UnresolvedSite,
    combine_route_parts, extract_constant_initializer, extract_endpoints_detailed,
    is_endpoint_source, parse_constant_from_hover,
};
use fs::Fs;
use gpui::App;
use lsp::{LanguageServer, LanguageServerId};
use project::{Project, WorktreeId};

use crate::{
    endpoint_index::{Key, Stamp},
    restore::ROSLYN_SERVER_NAME,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESOLVE_DEPTH: usize = 4;

/// One file's unresolved endpoints queued for Stage 2 Roslyn LSP resolution.
pub(crate) struct UnresolvedFileItem {
    pub(crate) key: Key,
    pub(crate) abs_path: PathBuf,
    pub(crate) stamp: Stamp,
    pub(crate) endpoints: Vec<Endpoint>,
    pub(crate) sites: Vec<UnresolvedSite>,
}

/// All unresolved items belonging to one worktree and its running Roslyn server.
pub(crate) struct WorktreeLspBatch {
    pub(crate) worktree_id: WorktreeId,
    pub(crate) worktree_root: PathBuf,
    pub(crate) server: Arc<LanguageServer>,
    pub(crate) items: Vec<UnresolvedFileItem>,
}

/// Resolved overrides for one file, paired with its reverse dependencies.
pub(crate) struct FileLspResolution {
    pub(crate) key: Key,
    pub(crate) stamp: Stamp,
    pub(crate) overrides: HashMap<usize, Vec<Endpoint>>,
    /// Exact worktree file keys this file depended on (`Constants.cs`, `BaseApiController.cs`,
    /// `Program.cs`).
    pub(crate) dependency_keys: Vec<Key>,
    /// True when at least one `NonLiteralExpr` was resolved via `HoverRequest` (which does not
    /// return the defining file's path), so edits to `.cs` files in the same worktree should
    /// re-validate this file's hover-resolved endpoints.
    pub(crate) used_hover_resolution: bool,
}

/// Finds the running Roslyn language server for `worktree_id`, matching the lookup pattern in
/// `test_source_discovery.rs`.
pub(crate) fn roslyn_server_for_worktree(
    project: &Project,
    worktree_id: WorktreeId,
    cx: &App,
) -> Option<(LanguageServerId, Arc<LanguageServer>)> {
    let store = project.lsp_store().read(cx);
    store
        .language_server_statuses()
        .filter(|(_, status)| {
            status.name.0.as_ref() == ROSLYN_SERVER_NAME && status.worktree == Some(worktree_id)
        })
        .find_map(|(id, _)| Some((id, store.language_server_for_id(id)?)))
        .or_else(|| {
            store
                .language_server_statuses()
                .filter(|(_, status)| {
                    status.name.0.as_ref() == ROSLYN_SERVER_NAME && status.worktree.is_none()
                })
                .find_map(|(id, _)| Some((id, store.language_server_for_id(id)?)))
        })
}

/// Resolves all batches strictly serially (at most one LSP request in flight at any time).
pub(crate) async fn resolve_batches(
    batches: Vec<WorktreeLspBatch>,
    fs: Arc<dyn Fs>,
) -> Vec<FileLspResolution> {
    let mut results = Vec::new();
    for batch in batches {
        let mut resolver = BatchResolver {
            worktree_id: batch.worktree_id,
            worktree_root: batch.worktree_root,
            server: batch.server,
            fs: fs.clone(),
            file_cache: HashMap::new(),
            constant_cache: HashMap::new(),
            base_route_cache: HashMap::new(),
            group_prefix_cache: HashMap::new(),
        };
        for item in batch.items {
            let resolution = resolver.resolve_file(item).await;
            results.push(resolution);
        }
    }
    results
}

#[derive(Clone)]
struct ResolvedConstant {
    value: String,
    dependency_key: Option<Key>,
    used_hover: bool,
}

struct BatchResolver {
    worktree_id: WorktreeId,
    worktree_root: PathBuf,
    server: Arc<LanguageServer>,
    fs: Arc<dyn Fs>,
    file_cache: HashMap<PathBuf, Option<(String, FileEndpointScan)>>,
    constant_cache: HashMap<(PathBuf, u32, u32), Option<ResolvedConstant>>,
    base_route_cache: HashMap<(PathBuf, u32, u32), (Vec<String>, Vec<Key>)>,
    group_prefix_cache: HashMap<(PathBuf, u32, u32), (Vec<String>, Vec<Key>)>,
}

impl BatchResolver {
    async fn resolve_file(&mut self, item: UnresolvedFileItem) -> FileLspResolution {
        let mut overrides: HashMap<usize, Vec<Endpoint>> = HashMap::new();
        let mut dependency_keys: HashSet<Key> = HashSet::new();
        let mut used_hover_resolution = false;

        for site in &item.sites {
            let Some(endpoint) = item.endpoints.get(site.endpoint_index) else {
                continue;
            };
            match &site.kind {
                UnresolvedKind::NonLiteralExpr {
                    expr_template,
                    ident_positions,
                } => {
                    if let Some((resolved_endpoint, deps, used_hover)) = self
                        .resolve_non_literal_expr(
                            &item.abs_path,
                            endpoint,
                            expr_template,
                            ident_positions,
                        )
                        .await
                    {
                        dependency_keys.extend(deps);
                        used_hover_resolution |= used_hover;
                        overrides.insert(site.endpoint_index, vec![resolved_endpoint]);
                    }
                }
                UnresolvedKind::InheritedClassRoute {
                    base_type_name,
                    base_type_pos,
                    method_template,
                    ..
                } => {
                    let (base_routes, deps) = self
                        .resolve_inherited_routes(&item.abs_path, base_type_name, *base_type_pos)
                        .await;
                    dependency_keys.extend(deps);
                    if !base_routes.is_empty() {
                        let resolved: Vec<Endpoint> = base_routes
                            .into_iter()
                            .map(|base_route| {
                                let route_template = combine_route_parts(
                                    &base_route,
                                    method_template,
                                    &endpoint.controller,
                                    &endpoint.action,
                                );
                                Endpoint {
                                    route_template,
                                    unresolved: false,
                                    ..endpoint.clone()
                                }
                            })
                            .collect();
                        overrides.insert(site.endpoint_index, resolved);
                    }
                }
                UnresolvedKind::ExternalRouteGroup {
                    helper_method_name,
                    helper_method_pos,
                    local_template,
                } => {
                    let (prefixes, deps) = self
                        .resolve_external_group_prefixes(
                            &item.abs_path,
                            helper_method_name,
                            *helper_method_pos,
                        )
                        .await;
                    dependency_keys.extend(deps);
                    if !prefixes.is_empty() {
                        let resolved: Vec<Endpoint> = prefixes
                            .into_iter()
                            .map(|prefix| {
                                let route_template = combine_route_parts(
                                    &prefix,
                                    local_template,
                                    &endpoint.controller,
                                    &endpoint.action,
                                );
                                Endpoint {
                                    route_template,
                                    unresolved: false,
                                    ..endpoint.clone()
                                }
                            })
                            .collect();
                        overrides.insert(site.endpoint_index, resolved);
                    }
                }
            }
        }

        // Remove self-dependency if a file referenced itself.
        dependency_keys.remove(&item.key);

        FileLspResolution {
            key: item.key,
            stamp: item.stamp,
            overrides,
            dependency_keys: dependency_keys.into_iter().collect(),
            used_hover_resolution,
        }
    }

    async fn resolve_non_literal_expr(
        &mut self,
        file_path: &Path,
        endpoint: &Endpoint,
        expr_template: &str,
        ident_positions: &[(String, SourcePosition)],
    ) -> Option<(Endpoint, Vec<Key>, bool)> {
        if ident_positions.is_empty() {
            return None;
        }
        let mut substituted = expr_template.to_string();
        let mut dependencies = Vec::new();
        let mut used_hover = false;

        for (index, (ident_name, position)) in ident_positions.iter().enumerate() {
            let resolved = self
                .resolve_constant(file_path, ident_name, *position)
                .await?;
            if let Some(dependency) = resolved.dependency_key {
                dependencies.push(dependency);
            }
            used_hover |= resolved.used_hover;
            substituted = substituted.replace(&format!("{{__expr:{index}}}"), &resolved.value);
        }

        let route_template =
            combine_route_parts(&substituted, "", &endpoint.controller, &endpoint.action);
        Some((
            Endpoint {
                route_template,
                unresolved: false,
                ..endpoint.clone()
            },
            dependencies,
            used_hover,
        ))
    }

    async fn resolve_constant(
        &mut self,
        file_path: &Path,
        ident_name: &str,
        position: SourcePosition,
    ) -> Option<ResolvedConstant> {
        let cache_key = (file_path.to_path_buf(), position.line, position.character);
        if let Some(cached) = self.constant_cache.get(&cache_key) {
            return cached.clone();
        }

        // Primary path: single `textDocument/hover` RPC (~1–5 ms).
        let mut resolved = None;
        match hover_request(&self.server, file_path, position).await {
            Ok(Some(hover_markdown)) => {
                if let Some(value) = parse_constant_from_hover(&hover_markdown) {
                    resolved = Some(ResolvedConstant {
                        value,
                        dependency_key: None,
                        used_hover: true,
                    });
                }
            }
            Ok(None) => {}
            Err(error) => {
                log::debug!(
                    "endpoint lsp: hover failed for {}:{}:{}: {error:#}",
                    file_path.display(),
                    position.line,
                    position.character
                );
            }
        }

        // Fallback: `textDocument/definition` + parse initializer in defining file.
        if resolved.is_none() {
            match goto_definition(&self.server, file_path, position).await {
                Ok(locations) => {
                    for (definition_uri, definition_position) in locations {
                        let Ok(definition_path) = definition_uri.to_file_path() else {
                            continue;
                        };
                        let Some((source_text, _)) = self.load_and_scan(&definition_path).await
                        else {
                            continue;
                        };
                        if let Some(value) = extract_constant_initializer(
                            &source_text,
                            definition_position.line,
                            ident_name,
                        ) {
                            let dependency_key = self.key_for_path(&definition_path);
                            resolved = Some(ResolvedConstant {
                                value,
                                dependency_key,
                                used_hover: false,
                            });
                            break;
                        }
                    }
                }
                Err(error) => {
                    log::debug!(
                        "endpoint lsp: definition fallback failed for {}:{}:{}: {error:#}",
                        file_path.display(),
                        position.line,
                        position.character
                    );
                }
            }
        }

        self.constant_cache.insert(cache_key, resolved.clone());
        resolved
    }

    async fn resolve_inherited_routes(
        &mut self,
        file_path: &Path,
        base_type_name: &str,
        base_type_pos: SourcePosition,
    ) -> (Vec<String>, Vec<Key>) {
        let cache_key = (
            file_path.to_path_buf(),
            base_type_pos.line,
            base_type_pos.character,
        );
        if let Some(cached) = self.base_route_cache.get(&cache_key) {
            return cached.clone();
        }

        let mut visited = HashSet::new();
        let mut dependencies = Vec::new();
        let routes = self
            .resolve_inherited_routes_recursive(
                file_path,
                base_type_name,
                base_type_pos,
                0,
                &mut visited,
                &mut dependencies,
            )
            .await;

        self.base_route_cache
            .insert(cache_key, (routes.clone(), dependencies.clone()));
        (routes, dependencies)
    }

    async fn resolve_inherited_routes_recursive(
        &mut self,
        file_path: &Path,
        base_type_name: &str,
        base_type_pos: SourcePosition,
        depth: usize,
        visited: &mut HashSet<(PathBuf, u32, u32)>,
        dependencies: &mut Vec<Key>,
    ) -> Vec<String> {
        if depth >= MAX_RESOLVE_DEPTH {
            return Vec::new();
        }
        let visit_key = (
            file_path.to_path_buf(),
            base_type_pos.line,
            base_type_pos.character,
        );
        if !visited.insert(visit_key) {
            return Vec::new();
        }

        let locations = match goto_definition(&self.server, file_path, base_type_pos).await {
            Ok(locations) => locations,
            Err(error) => {
                log::debug!(
                    "endpoint lsp: base type definition failed for {}:{}:{}: {error:#}",
                    file_path.display(),
                    base_type_pos.line,
                    base_type_pos.character
                );
                return Vec::new();
            }
        };

        let target_base_name = strip_generic_arguments(base_type_name);
        let mut collected_routes = Vec::new();

        for (definition_uri, definition_position) in locations {
            let Ok(definition_path) = definition_uri.to_file_path() else {
                continue;
            };
            if let Some(dependency_key) = self.key_for_path(&definition_path) {
                dependencies.push(dependency_key);
            }
            let Some((source_text, scan)) = self.load_and_scan(&definition_path).await else {
                continue;
            };

            let mut matched_routes = Vec::new();
            for (class_name, routes) in &scan.class_routes {
                if class_names_match(class_name, target_base_name) {
                    matched_routes.extend(routes.iter().cloned());
                }
            }
            if !matched_routes.is_empty() {
                collected_routes.extend(matched_routes);
                continue;
            }

            // If the base class itself has no literal `[Route]` attribute, check whether it
            // inherits from a further base class (via `unresolved_sites` or its class header).
            let next_base = scan
                .unresolved_sites
                .iter()
                .find_map(|site| match &site.kind {
                    UnresolvedKind::InheritedClassRoute {
                        class_name,
                        base_type_name: next_name,
                        base_type_pos: next_pos,
                        ..
                    } if class_names_match(class_name, target_base_name) => {
                        Some((next_name.clone(), *next_pos))
                    }
                    _ => None,
                })
                .or_else(|| find_base_type_in_declaration(&source_text, definition_position.line));

            if let Some((next_base_name, next_base_pos)) = next_base {
                let ancestor_routes = Box::pin(self.resolve_inherited_routes_recursive(
                    &definition_path,
                    &next_base_name,
                    next_base_pos,
                    depth + 1,
                    visited,
                    dependencies,
                ))
                .await;
                collected_routes.extend(ancestor_routes);
            }
        }

        dedup_preserve_order(collected_routes)
    }

    async fn resolve_external_group_prefixes(
        &mut self,
        helper_file_path: &Path,
        helper_method_name: &str,
        helper_method_pos: SourcePosition,
    ) -> (Vec<String>, Vec<Key>) {
        let cache_key = (
            helper_file_path.to_path_buf(),
            helper_method_pos.line,
            helper_method_pos.character,
        );
        if let Some(cached) = self.group_prefix_cache.get(&cache_key) {
            return cached.clone();
        }

        let mut visited = HashSet::new();
        let mut dependencies = Vec::new();
        let prefixes = self
            .resolve_external_group_prefixes_recursive(
                helper_file_path,
                helper_method_name,
                helper_method_pos,
                0,
                &mut visited,
                &mut dependencies,
            )
            .await;

        self.group_prefix_cache
            .insert(cache_key, (prefixes.clone(), dependencies.clone()));
        (prefixes, dependencies)
    }

    async fn resolve_external_group_prefixes_recursive(
        &mut self,
        helper_file_path: &Path,
        helper_method_name: &str,
        helper_method_pos: SourcePosition,
        depth: usize,
        visited: &mut HashSet<(PathBuf, u32, u32)>,
        dependencies: &mut Vec<Key>,
    ) -> Vec<String> {
        if depth >= MAX_RESOLVE_DEPTH {
            return Vec::new();
        }
        let visit_key = (
            helper_file_path.to_path_buf(),
            helper_method_pos.line,
            helper_method_pos.character,
        );
        if !visited.insert(visit_key) {
            return Vec::new();
        }

        let locations =
            match references_request(&self.server, helper_file_path, helper_method_pos).await {
                Ok(locations) => locations,
                Err(error) => {
                    log::debug!(
                        "endpoint lsp: references failed for {}:{}:{}: {error:#}",
                        helper_file_path.display(),
                        helper_method_pos.line,
                        helper_method_pos.character
                    );
                    return Vec::new();
                }
            };

        let mut prefixes = Vec::new();
        for location in locations {
            let Ok(caller_path) = location.uri.to_file_path() else {
                continue;
            };
            if is_excluded_path(&caller_path, &self.worktree_root) {
                continue;
            }
            if caller_path == helper_file_path
                && location.range.start.line == helper_method_pos.line
            {
                continue;
            }
            if let Some(dependency_key) = self.key_for_path(&caller_path) {
                dependencies.push(dependency_key);
            }
            let Some((_, caller_scan)) = self.load_and_scan(&caller_path).await else {
                continue;
            };

            let matching_calls = find_matching_group_calls(
                &caller_scan.group_calls,
                helper_method_name,
                location.range.start.line,
            );

            for call in matching_calls {
                match &call.enclosing_helper {
                    None => {
                        if let Some(prefix) = &call.prefix {
                            prefixes.push(prefix.clone());
                        }
                    }
                    Some((parent_method_name, parent_method_pos)) => {
                        let parent_prefixes =
                            Box::pin(self.resolve_external_group_prefixes_recursive(
                                &caller_path,
                                parent_method_name,
                                *parent_method_pos,
                                depth + 1,
                                visited,
                                dependencies,
                            ))
                            .await;
                        let local_prefix = call.prefix.as_deref().unwrap_or("");
                        for parent_prefix in parent_prefixes {
                            prefixes.push(combine_route_parts(
                                &parent_prefix,
                                local_prefix,
                                "",
                                "",
                            ));
                        }
                    }
                }
            }
        }

        dedup_preserve_order(prefixes)
    }

    async fn load_and_scan(&mut self, path: &Path) -> Option<(String, FileEndpointScan)> {
        if let Some(cached) = self.file_cache.get(path) {
            return cached.clone();
        }
        let loaded = match self.fs.load_bytes(path).await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let scan = extract_endpoints_detailed(&text);
                Some((text, scan))
            }
            Err(error) => {
                log::debug!("endpoint lsp: cannot read {}: {error:#}", path.display());
                None
            }
        };
        self.file_cache.insert(path.to_path_buf(), loaded.clone());
        loaded
    }

    fn key_for_path(&self, abs_path: &Path) -> Option<Key> {
        let relative = abs_path.strip_prefix(&self.worktree_root).ok()?;
        let unix = relative.to_string_lossy().replace('\\', "/");
        if unix.is_empty() {
            return None;
        }
        Some((self.worktree_id, unix))
    }
}

fn find_matching_group_calls<'a>(
    group_calls: &'a [GroupHelperCall],
    helper_method_name: &str,
    ref_line_zero_based: u32,
) -> Vec<&'a GroupHelperCall> {
    let one_based = ref_line_zero_based.saturating_add(1);
    let exact_one_based: Vec<&GroupHelperCall> = group_calls
        .iter()
        .filter(|call| call.method_name == helper_method_name && call.line == one_based)
        .collect();
    if !exact_one_based.is_empty() {
        return exact_one_based;
    }
    group_calls
        .iter()
        .filter(|call| call.method_name == helper_method_name && call.line == ref_line_zero_based)
        .collect()
}

fn strip_generic_arguments(type_name: &str) -> &str {
    type_name
        .split('<')
        .next()
        .unwrap_or(type_name)
        .rsplit('.')
        .next()
        .unwrap_or(type_name)
        .trim()
}

fn class_names_match(candidate: &str, target: &str) -> bool {
    let candidate = strip_generic_arguments(candidate);
    let target = strip_generic_arguments(target);
    if candidate == target {
        return true;
    }
    let candidate_short = candidate.strip_suffix("Controller").unwrap_or(candidate);
    let target_short = target.strip_suffix("Controller").unwrap_or(target);
    !candidate_short.is_empty() && candidate_short == target_short
}

/// Best-effort scan of a class declaration line (when a base class has no action methods of its
/// own) to find `: SuperBase` and its 0-based UTF-16 position for recursive `GotoDefinition`.
fn find_base_type_in_declaration(
    source_text: &str,
    declaration_line_zero_based: u32,
) -> Option<(String, SourcePosition)> {
    let line_index = declaration_line_zero_based as usize;
    let lines: Vec<&str> = source_text.lines().collect();
    for offset in 0..=2 {
        let current_index = line_index + offset;
        let line_text = lines.get(current_index)?;
        let Some(colon_byte) = line_text.find(':') else {
            if line_text.contains('{') {
                return None;
            }
            continue;
        };
        let after_colon = &line_text[colon_byte + 1..];
        let trimmed_offset = after_colon
            .char_indices()
            .find(|(_, character)| !character.is_whitespace())
            .map(|(byte_index, _)| byte_index)?;
        let rest = &after_colon[trimmed_offset..];
        let ident_len = rest
            .char_indices()
            .take_while(|(_, character)| character.is_alphanumeric() || *character == '_')
            .last()
            .map(|(byte_index, character)| byte_index + character.len_utf8())?;
        let base_name = &rest[..ident_len];
        if matches!(base_name, "ControllerBase" | "Controller" | "object") {
            return None;
        }
        let ident_start_byte = colon_byte + 1 + trimmed_offset;
        let utf16_col: u32 = line_text[..ident_start_byte]
            .encode_utf16()
            .count()
            .try_into()
            .ok()?;
        return Some((
            base_name.to_string(),
            SourcePosition {
                line: current_index as u32,
                character: utf16_col,
            },
        ));
    }
    None
}

fn is_excluded_path(path: &Path, worktree_root: &Path) -> bool {
    if let Ok(relative) = path.strip_prefix(worktree_root) {
        let unix = relative.to_string_lossy().replace('\\', "/");
        return !is_endpoint_source(&unix);
    }
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some("bin" | "obj" | "node_modules")
        )
    })
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            unique.push(item);
        }
    }
    unique
}

fn position_params(uri: lsp::Uri, position: SourcePosition) -> lsp::TextDocumentPositionParams {
    lsp::TextDocumentPositionParams {
        text_document: lsp::TextDocumentIdentifier { uri },
        position: lsp::Position::new(position.line, position.character),
    }
}

fn hover_to_markdown(hover: lsp::Hover) -> String {
    match hover.contents {
        lsp::HoverContents::Markup(markup) => markup.value,
        lsp::HoverContents::Scalar(marked) => marked_string_to_text(marked),
        lsp::HoverContents::Array(items) => items
            .into_iter()
            .map(marked_string_to_text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn marked_string_to_text(marked: lsp::MarkedString) -> String {
    match marked {
        lsp::MarkedString::String(text) => text,
        lsp::MarkedString::LanguageString(language_string) => language_string.value,
    }
}

fn locations_of(response: Option<lsp::GotoDefinitionResponse>) -> Vec<(lsp::Uri, lsp::Position)> {
    match response {
        None => Vec::new(),
        Some(lsp::GotoDefinitionResponse::Scalar(location)) => {
            vec![(location.uri, location.range.start)]
        }
        Some(lsp::GotoDefinitionResponse::Array(locations)) => locations
            .into_iter()
            .map(|location| (location.uri, location.range.start))
            .collect(),
        Some(lsp::GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| (link.target_uri, link.target_selection_range.start))
            .collect(),
    }
}

async fn hover_request(
    server: &LanguageServer,
    path: &Path,
    position: SourcePosition,
) -> Result<Option<String>> {
    let uri = lsp::Uri::from_file_path(path)
        .map_err(|()| anyhow!("{} is not a file path", path.display()))?;
    let response = server
        .request::<lsp::request::HoverRequest>(
            lsp::HoverParams {
                text_document_position_params: position_params(uri, position),
                work_done_progress_params: Default::default(),
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(response.map(hover_to_markdown))
}

async fn goto_definition(
    server: &LanguageServer,
    path: &Path,
    position: SourcePosition,
) -> Result<Vec<(lsp::Uri, lsp::Position)>> {
    let uri = lsp::Uri::from_file_path(path)
        .map_err(|()| anyhow!("{} is not a file path", path.display()))?;
    let response = server
        .request::<lsp::request::GotoDefinition>(
            lsp::GotoDefinitionParams {
                text_document_position_params: position_params(uri, position),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(locations_of(response))
}

async fn references_request(
    server: &LanguageServer,
    path: &Path,
    position: SourcePosition,
) -> Result<Vec<lsp::Location>> {
    let uri = lsp::Uri::from_file_path(path)
        .map_err(|()| anyhow!("{} is not a file path", path.display()))?;
    let response = server
        .request::<lsp::request::References>(
            lsp::ReferenceParams {
                text_document_position: position_params(uri, position),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: lsp::ReferenceContext {
                    include_declaration: false,
                },
            },
            REQUEST_TIMEOUT,
        )
        .await
        .into_response()?;
    Ok(response.unwrap_or_default())
}
