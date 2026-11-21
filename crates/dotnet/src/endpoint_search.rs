use std::cmp::Ordering;

use crate::endpoints::{Endpoint, extract_endpoints};
use crate::http_client_urls::HttpClientUrl;
use crate::route_template::{InterpolatedSegment, RouteTemplate};
use crate::solution::find_solution_files;

/// Files bigger than this are not read.
pub const MAX_SOURCE_BYTES: u64 = 1_048_576;

/// Attribute and method names `extract_endpoints` looks for. A file with none of them has no
/// endpoints, and checking the text first is cheaper than lexing it.
const ROUTING_WORDS: [&str; 16] = [
    "Route",
    "HttpGet",
    "HttpPost",
    "HttpPut",
    "HttpDelete",
    "HttpPatch",
    "HttpHead",
    "HttpOptions",
    "AcceptVerbs",
    "MapGet",
    "MapPost",
    "MapPut",
    "MapDelete",
    "MapPatch",
    "MapMethods",
    "MapGroup",
];

const VERBS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// A worktree-relative path (`/` separators) of a C# file to scan: it ends in `.cs` (ASCII case
/// insensitive), and no directory in it is named `bin`, `obj` or `node_modules` or starts with `.`.
pub fn is_endpoint_source(path: &str) -> bool {
    has_extension(path, "cs") && !in_excluded_directory(path)
}

/// The same for a project file: it ends in `.csproj` (ASCII case insensitive), same directory rule.
pub fn is_project_file(path: &str) -> bool {
    has_extension(path, "csproj") && !in_excluded_directory(path)
}

fn has_extension(path: &str, extension: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(stem, found)| !stem.is_empty() && found.eq_ignore_ascii_case(extension))
}

fn in_excluded_directory(path: &str) -> bool {
    let mut components = path.split('/');
    components.next_back();
    components.any(|directory| {
        matches!(directory, "bin" | "obj" | "node_modules") || directory.starts_with('.')
    })
}

/// Whether a directory whose entry names are `entry_names` holds .NET code: a solution file, or a
/// name ending in `.csproj` (ASCII case insensitive; `a.csproj.user` does not count).
pub fn is_dotnet_directory(entry_names: &[&str]) -> bool {
    !find_solution_files(entry_names).is_empty()
        || entry_names.iter().any(|name| has_extension(name, "csproj"))
}

/// `extract_endpoints`, but only for text that contains one of the routing words.
pub fn scan_source(text: &str) -> Vec<Endpoint> {
    if ROUTING_WORDS.iter().any(|word| text.contains(word)) {
        extract_endpoints(text)
    } else {
        Vec::new()
    }
}

/// One endpoint prepared for matching.
#[derive(Debug, Clone)]
pub struct IndexedEndpoint {
    pub endpoint: Endpoint,
    /// Worktree-relative path of the file, `/` separators.
    pub file: String,
    /// `None` when the route is unresolved or the template does not parse.
    checked: Option<Shapes>,
    ignoring_constraints: Option<Shapes>,
}

#[derive(Debug, Clone)]
struct Shapes {
    whole: RouteTemplate,
    /// `(n, template without its first n segments)` for n in 1..segment_count, only tails that
    /// hold a literal.
    tails: Vec<(usize, RouteTemplate)>,
}

impl Shapes {
    fn new(whole: RouteTemplate) -> Self {
        let tails = (1..whole.segment_count())
            .filter_map(|skipped| {
                let tail = whole.without_leading_segments(skipped)?;
                tail.has_literal().then_some((skipped, tail))
            })
            .collect();
        Self { whole, tails }
    }
}

impl IndexedEndpoint {
    pub fn new(endpoint: Endpoint, file: String) -> Self {
        let whole = if endpoint.unresolved {
            None
        } else {
            RouteTemplate::parse(&endpoint.route_template).ok()
        };
        let ignoring_constraints = whole
            .as_ref()
            .map(|whole| Shapes::new(whole.without_constraints()));
        Self {
            endpoint,
            file,
            checked: whole.map(Shapes::new),
            ignoring_constraints,
        }
    }

    /// GET first, then POST, PUT, PATCH, DELETE, HEAD, OPTIONS, and anything else (`ANY`) last.
    pub fn verb_rank(&self) -> usize {
        VERBS
            .iter()
            .position(|verb| *verb == self.endpoint.verb)
            .unwrap_or(VERBS.len())
    }
}

/// What the user typed, parsed once per keystroke.
#[derive(Debug, Clone)]
pub struct EndpointQuery {
    verb: Option<&'static str>,
    path: Vec<String>,
    text: String,
}

impl EndpointQuery {
    pub fn parse(input: &str) -> Self {
        let input = input.trim_start();
        let mut verb = None;
        let mut rest = input.trim_end();
        if let Some((first, tail)) = input.split_once(char::is_whitespace)
            && let Some(found) = VERBS
                .iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(first))
        {
            verb = Some(*found);
            rest = tail.trim();
        }

        let is_path = !rest.is_empty()
            && !rest.contains(char::is_whitespace)
            && (rest.contains('/') || rest.contains("://"));
        if !is_path {
            return Self {
                verb,
                path: Vec::new(),
                text: rest.split_whitespace().collect(),
            };
        }

        let path_text = without_authority(rest);
        let path_text = path_text.split(['?', '#']).next().unwrap_or_default();
        let path: Vec<String> = path_text
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect();
        let text = path
            .iter()
            .filter(|segment| !is_id(segment))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("/");
        Self { verb, path, text }
    }

    /// Text for the fuzzy tier: no whitespace, and for a path query without its id-shaped
    /// segments. Empty text means there is no fuzzy tier.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// True when there is neither a path nor text: list everything the verb allows. A path made
    /// only of ids (`/123`) does not browse: it has a path, so the URL tiers run, and no fuzzy
    /// text.
    pub fn browses(&self) -> bool {
        self.path.is_empty() && self.text.is_empty()
    }

    /// The verb is `None`, or the endpoint answers any verb, or the verbs are equal.
    pub fn allows(&self, endpoint: &Endpoint) -> bool {
        self.verb
            .is_none_or(|verb| endpoint.verb == "ANY" || endpoint.verb == verb)
    }
}

/// Drops `scheme://authority`, leaving what starts at the next `/`; nothing if no `/` follows.
fn without_authority(text: &str) -> &str {
    let Some((scheme, after)) = text.split_once("://") else {
        return text;
    };
    let is_scheme = !scheme.is_empty()
        && scheme
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character));
    if !is_scheme {
        return text;
    }
    after.find('/').and_then(|at| after.get(at..)).unwrap_or("")
}

/// All ASCII digits, or a guid (`8-4-4-4-12` hex digits with dashes, or 32 hex digits).
fn is_id(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    if segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    match segment.len() {
        32 => segment.bytes().all(|byte| byte.is_ascii_hexdigit()),
        36 => segment.bytes().enumerate().all(|(position, byte)| {
            if matches!(position, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        }),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Alignment {
    /// The whole URL path matches the whole template.
    Exact,
    /// The URL has `n` extra leading segments (path base, `/v2` prefix); the rest matches the
    /// whole template. Smaller `n` ranks first.
    SkippedUrlSegments(usize),
    /// The URL starts later than the template: it matches the template without its first `n`
    /// segments. Smaller `n` ranks first.
    SkippedTemplateSegments(usize),
    /// Both ends cut: the URL has `n` extra leading segments and the rest matches a tail of the
    /// template that has a literal (`/api/v2/vendors/5` against `api/vendors/{id}`; a gateway that
    /// rewrites the prefix). Smaller `n` means a longer matched suffix and ranks first. Ranked after
    /// every other alignment.
    Overlap(usize),
}

/// The field order is the sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MatchRank {
    /// The URL matched only after the constraints of the template were dropped (a wrong id).
    pub ignored_constraints: bool,
    pub alignment: Alignment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlMatch {
    /// Index into the slice given to `match_urls`.
    pub index: usize,
    pub rank: MatchRank,
}

/// Endpoints whose template matches `query.path`, best first. Empty when the query has no path.
/// Unresolved endpoints are never returned. Respects `query.allows`.
pub fn match_urls(query: &EndpointQuery, endpoints: &[IndexedEndpoint]) -> Vec<UrlMatch> {
    if query.path.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(UrlMatch, bool, usize)> = endpoints
        .iter()
        .enumerate()
        .filter(|(_, indexed)| query.allows(&indexed.endpoint))
        .filter_map(|(index, indexed)| {
            let checked = indexed.checked.as_ref()?;
            let ignoring_constraints = indexed.ignoring_constraints.as_ref()?;
            // Strict before overlap for each shape set: a one-segment overlap such as the URL
            // tail `registration` would otherwise beat the endpoint's own constraint-ignoring
            // `Exact` match.
            let (ignored_constraints, alignment) = strict_alignment(checked, &query.path)
                .map(|alignment| (false, alignment))
                .or_else(|| {
                    strict_alignment(ignoring_constraints, &query.path)
                        .map(|alignment| (true, alignment))
                })
                .or_else(|| {
                    overlap_alignment(checked, &query.path).map(|alignment| (false, alignment))
                })
                .or_else(|| {
                    overlap_alignment(ignoring_constraints, &query.path)
                        .map(|alignment| (true, alignment))
                })?;
            let rank = MatchRank {
                ignored_constraints,
                alignment,
            };
            let is_overlap = matches!(alignment, Alignment::Overlap(_));
            Some((
                UrlMatch { index, rank },
                is_overlap,
                checked.whole.parameter_count(),
            ))
        })
        .collect();
    found.sort_by(
        |(left, left_overlap, left_parameters), (right, right_overlap, right_parameters)| {
            left_overlap
                .cmp(right_overlap)
                .then_with(|| left.rank.cmp(&right.rank))
                .then_with(|| left_parameters.cmp(right_parameters))
                .then_with(|| order(&endpoints[left.index], &endpoints[right.index]))
        },
    );
    found.into_iter().map(|(found, _, _)| found).collect()
}

fn url(segments: &[String]) -> String {
    format!("/{}", segments.join("/"))
}

fn strict_alignment(shapes: &Shapes, path: &[String]) -> Option<Alignment> {
    if shapes.whole.matches(&url(path)) {
        return Some(Alignment::Exact);
    }
    // Never skip URL segments for a template made only of parameters: it would match any tail.
    if shapes.whole.has_literal() {
        for skipped in 1..path.len() {
            if shapes.whole.matches(&url(&path[skipped..])) {
                return Some(Alignment::SkippedUrlSegments(skipped));
            }
        }
    }
    let whole_url = url(path);
    shapes
        .tails
        .iter()
        .find(|(_, tail)| tail.matches(&whole_url))
        .map(|(skipped, _)| Alignment::SkippedTemplateSegments(*skipped))
}

/// Both ends cut. `tails` holds only tails with a literal, so a tail of parameters never matches
/// a suffix of the URL.
fn overlap_alignment(shapes: &Shapes, path: &[String]) -> Option<Alignment> {
    // Longest URL suffix first; skipping nothing is the strict case.
    for skipped in 1..path.len() {
        let suffix = url(&path[skipped..]);
        if shapes.tails.iter().any(|(_, tail)| tail.matches(&suffix)) {
            return Some(Alignment::Overlap(skipped));
        }
    }
    None
}

/// Route (ignoring case), then verb, then file and line.
fn order(left: &IndexedEndpoint, right: &IndexedEndpoint) -> Ordering {
    left.endpoint
        .route_template
        .to_ascii_lowercase()
        .cmp(&right.endpoint.route_template.to_ascii_lowercase())
        .then_with(|| left.verb_rank().cmp(&right.verb_rank()))
        .then_with(|| left.file.cmp(&right.file))
        .then_with(|| left.endpoint.line.cmp(&right.endpoint.line))
}

/// Indexes of all endpoints `query.allows`: resolved ones first by route (ignoring case), verb,
/// file and line; unresolved ones last by file and line.
pub fn browse(query: &EndpointQuery, endpoints: &[IndexedEndpoint]) -> Vec<usize> {
    let (mut resolved, mut unresolved): (Vec<usize>, Vec<usize>) = (0..endpoints.len())
        .filter(|index| query.allows(&endpoints[*index].endpoint))
        .partition(|index| !endpoints[*index].endpoint.unresolved);
    resolved.sort_by(|left, right| order(&endpoints[*left], &endpoints[*right]));
    unresolved.sort_by(|left, right| {
        let (left, right) = (&endpoints[*left], &endpoints[*right]);
        left.file
            .cmp(&right.file)
            .then_with(|| left.endpoint.line.cmp(&right.endpoint.line))
    });
    resolved.extend(unresolved);
    resolved
}

/// Strictly matches an extracted HTTP client URL against indexed endpoints in four tiers:
/// 1. Exact template match with parameter constraints checked.
/// 2. Exact template match ignoring parameter constraints (e.g. negative tests with invalid IDs).
/// 3. (`is_client_call` only) Exact match allowing wildcards to match literal segments.
/// 4. (`is_client_call` only) Skipped leading URL segments `1..=3` (path base) where the remaining
///    tail still has at least one literal segment and the template has a literal segment.
///
/// Non-client-call literals (`!url.is_client_call`) require `segments.len() >= 2` and only run
/// Tiers 1 and 2. Fuzzy overlap matching is never performed.
pub fn match_client_url(url: &HttpClientUrl, endpoints: &[IndexedEndpoint]) -> Vec<usize> {
    if url.segments.is_empty() {
        return Vec::new();
    }
    if !url.is_client_call && url.segments.len() < 2 {
        return Vec::new();
    }
    if !url
        .segments
        .iter()
        .any(|segment| matches!(segment, InterpolatedSegment::Literal(_)))
    {
        return Vec::new();
    }

    let candidates: Vec<(usize, &IndexedEndpoint, &RouteTemplate)> = endpoints
        .iter()
        .enumerate()
        .filter_map(|(index, indexed)| {
            if indexed.endpoint.unresolved {
                return None;
            }
            let verb_ok = match &url.verb {
                None => true,
                Some(verb) => {
                    indexed.endpoint.verb == "ANY"
                        || indexed.endpoint.verb.eq_ignore_ascii_case(verb)
                }
            };
            if !verb_ok {
                return None;
            }
            let whole = &indexed.checked.as_ref()?.whole;
            Some((index, indexed, whole))
        })
        .collect();

    if candidates.is_empty() {
        return Vec::new();
    }

    let sort_matches = |mut matches: Vec<(usize, usize)>| -> Vec<usize> {
        matches.sort_by(|(left_index, left_params), (right_index, right_params)| {
            left_params
                .cmp(right_params)
                .then_with(|| order(&endpoints[*left_index], &endpoints[*right_index]))
        });
        matches.into_iter().map(|(index, _)| index).collect()
    };

    // Tier 1: Exact with constraints.
    let tier1: Vec<(usize, usize)> = candidates
        .iter()
        .filter(|(_, _, whole)| whole.matches_interpolated(&url.segments, true, false))
        .map(|(index, _, whole)| (*index, whole.parameter_count()))
        .collect();
    if !tier1.is_empty() {
        return sort_matches(tier1);
    }

    // Tier 2: Exact ignoring constraints.
    let tier2: Vec<(usize, usize)> = candidates
        .iter()
        .filter(|(_, _, whole)| whole.matches_interpolated(&url.segments, false, false))
        .map(|(index, _, whole)| (*index, whole.parameter_count()))
        .collect();
    if !tier2.is_empty() {
        return sort_matches(tier2);
    }

    if !url.is_client_call {
        return Vec::new();
    }

    // Tier 3: Allow wildcards to match literal segments (checked first, then unconstrained).
    let tier3_checked: Vec<(usize, usize)> = candidates
        .iter()
        .filter(|(_, _, whole)| whole.matches_interpolated(&url.segments, true, true))
        .map(|(index, _, whole)| (*index, whole.parameter_count()))
        .collect();
    if !tier3_checked.is_empty() {
        return sort_matches(tier3_checked);
    }
    let tier3_unconstrained: Vec<(usize, usize)> = candidates
        .iter()
        .filter(|(_, _, whole)| whole.matches_interpolated(&url.segments, false, true))
        .map(|(index, _, whole)| (*index, whole.parameter_count()))
        .collect();
    if !tier3_unconstrained.is_empty() {
        return sort_matches(tier3_unconstrained);
    }

    // Tier 4: Skipped leading URL segments `1..=3` (requiring at least one Literal segment in tail).
    for skipped in 1..=3 {
        let Some(tail) = url.segments.get(skipped..) else {
            break;
        };
        if tail.is_empty()
            || !tail
                .iter()
                .any(|segment| matches!(segment, InterpolatedSegment::Literal(_)))
        {
            break;
        }
        let tier4_checked: Vec<(usize, usize)> = candidates
            .iter()
            .filter(|(_, _, whole)| {
                whole.has_literal() && whole.matches_interpolated(tail, true, false)
            })
            .map(|(index, _, whole)| (*index, whole.parameter_count()))
            .collect();
        if !tier4_checked.is_empty() {
            return sort_matches(tier4_checked);
        }
        let tier4_unconstrained: Vec<(usize, usize)> = candidates
            .iter()
            .filter(|(_, _, whole)| {
                whole.has_literal() && whole.matches_interpolated(tail, false, false)
            })
            .map(|(index, _, whole)| (*index, whole.parameter_count()))
            .collect();
        if !tier4_unconstrained.is_empty() {
            return sort_matches(tier4_unconstrained);
        }
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    // source: every endpoint `extract_endpoints` finds in the 2149 non-bin/obj .cs files of
    // /Users/matheussantos/Projects/zed-dotnet-target (417 rows), produced by
    // zed-dotnet-plan/design/proof/W5/runner `scan`, copied from
    // zed-dotnet-plan/design/fixtures/W5/target-endpoints.tsv. Columns: verb, route template,
    // controller, action, file, 1-based line, unresolved.
    const TARGET: &str = include_str!("../fixtures/endpoints.target.tsv");
    // source: what ASP.NET Core registers (EndpointDataSource of the built assemblies) for the
    // target, copied from zed-dotnet-plan/design/fixtures/W5/ground-truth.target-endpoints.tsv.
    // Columns: verb, route, controller class, action, file, first body line (not comparable).
    const GROUND_TRUTH: &str = include_str!("../fixtures/endpoints.target.ground-truth.tsv");
    // source: `extract_endpoints` over /Users/matheussantos/Projects/accounting-integrations-api-v2
    // (45 minimal API rows), copied from
    // zed-dotnet-plan/design/fixtures/W5/accounting-v2-endpoints.tsv.
    const ACCOUNTING: &str = include_str!("../fixtures/endpoints.accounting-v2.tsv");
    // source: accounting-integrations-api-v2/Accounting.Integrations.Api.Infrastructure/Endpoints/
    const VENDOR_MAPPINGS: &str =
        include_str!("../fixtures/minimal-api.accounting-v2.VendorMappingsEndpoint.cs");
    const C3_PROXY: &str = include_str!("../fixtures/minimal-api.accounting-v2.C3ProxyEndpoint.cs");

    const GUID: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";

    fn load(tsv: &str) -> Vec<IndexedEndpoint> {
        tsv.lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                let [verb, route, controller, action, file, line, unresolved] = fields.as_slice()
                else {
                    panic!("seven columns expected: {line:?}");
                };
                IndexedEndpoint::new(
                    Endpoint {
                        verb: verb.to_string(),
                        route_template: route.to_string(),
                        controller: controller.to_string(),
                        action: action.to_string(),
                        line: line.parse().unwrap(),
                        unresolved: *unresolved == "true",
                    },
                    file.to_string(),
                )
            })
            .collect()
    }

    fn target() -> Vec<IndexedEndpoint> {
        load(TARGET)
    }

    fn synthetic(verb: &str, route: &str) -> IndexedEndpoint {
        IndexedEndpoint::new(
            Endpoint {
                verb: verb.to_string(),
                route_template: route.to_string(),
                controller: "C".to_string(),
                action: "A".to_string(),
                line: 1,
                unresolved: false,
            },
            "C.cs".to_string(),
        )
    }

    fn unresolved(file: &str, line: u32) -> IndexedEndpoint {
        IndexedEndpoint::new(
            Endpoint {
                verb: "GET".to_string(),
                route_template: String::new(),
                controller: String::new(),
                action: "Handler".to_string(),
                line,
                unresolved: true,
            },
            file.to_string(),
        )
    }

    /// `verb route` of every match, in order, with its rank.
    fn found(endpoints: &[IndexedEndpoint], input: &str) -> Vec<(String, MatchRank)> {
        match_urls(&EndpointQuery::parse(input), endpoints)
            .into_iter()
            .map(|hit| {
                let endpoint = &endpoints[hit.index].endpoint;
                (
                    format!("{} {}", endpoint.verb, endpoint.route_template),
                    hit.rank,
                )
            })
            .collect()
    }

    /// The rows before the first `Overlap` row. Checks that no strict row follows an overlap row.
    /// The weak overlap rows that real URLs also get are the subject of the overlap tests.
    fn found_strict(endpoints: &[IndexedEndpoint], input: &str) -> Vec<(String, MatchRank)> {
        let all = found(endpoints, input);
        let strict_rows = all
            .iter()
            .take_while(|(_, rank)| !matches!(rank.alignment, Alignment::Overlap(_)))
            .count();
        assert!(
            all[strict_rows..]
                .iter()
                .all(|(_, rank)| matches!(rank.alignment, Alignment::Overlap(_))),
            "{all:?}"
        );
        all.into_iter().take(strict_rows).collect()
    }

    fn rank(ignored_constraints: bool, alignment: Alignment) -> MatchRank {
        MatchRank {
            ignored_constraints,
            alignment,
        }
    }

    fn strict(alignment: Alignment) -> MatchRank {
        rank(false, alignment)
    }

    #[test]
    fn parse_verb_filter_needs_a_space_after_the_verb() {
        // synthetic
        let query = EndpointQuery::parse("GET ");
        assert_eq!(query.verb, Some("GET"));
        assert_eq!(query.text(), "");
        assert!(query.browses());

        let query = EndpointQuery::parse("get /api/x");
        assert_eq!(query.verb, Some("GET"));
        assert_eq!(query.path, ["api", "x"]);

        let query = EndpointQuery::parse("GET");
        assert_eq!(query.verb, None);
        assert_eq!(query.text(), "GET");

        assert_eq!(EndpointQuery::parse("GETX /a").verb, None);
    }

    #[test]
    fn parse_full_url_keeps_only_the_path() {
        // synthetic
        let query = EndpointQuery::parse(&format!(
            "http://localhost:5000/api/v1/vendors/{GUID}/management-companies?x=1&y=2#top"
        ));
        assert_eq!(
            query.path,
            ["api", "v1", "vendors", GUID, "management-companies"]
        );
        assert_eq!(query.text(), "api/v1/vendors/management-companies");

        let query = EndpointQuery::parse("https://host");
        assert!(query.path.is_empty());
        assert_eq!(query.text(), "");

        let query = EndpointQuery::parse("localhost:5000/api/x");
        assert_eq!(query.path, ["localhost:5000", "api", "x"]);

        let query = EndpointQuery::parse("/api/x?redirect=http://other/y");
        assert_eq!(query.path, ["api", "x"]);
    }

    #[test]
    fn parse_words_without_slash_are_text_only() {
        // synthetic
        let query = EndpointQuery::parse("vendors documents");
        assert!(query.path.is_empty());
        assert_eq!(query.text(), "vendorsdocuments");

        let query = EndpointQuery::parse("  /  ");
        assert!(query.path.is_empty());
        assert_eq!(query.text(), "");

        let query = EndpointQuery::parse("GET vendors documents");
        assert_eq!(query.verb, Some("GET"));
        assert!(query.path.is_empty());
        assert_eq!(query.text(), "vendorsdocuments");
    }

    #[test]
    fn parse_path_text_leaves_out_ids() {
        // synthetic
        let query = EndpointQuery::parse("/api/vendors/123/documents");
        assert_eq!(query.path, ["api", "vendors", "123", "documents"]);
        assert_eq!(query.text(), "api/vendors/documents");

        let query = EndpointQuery::parse(&format!("/api/v1/vendors/{GUID}/regi"));
        assert_eq!(query.text(), "api/v1/vendors/regi");

        for id in ["0", "2024", "6f9619ff8b86d011b42d00c04fc964ff", GUID] {
            assert!(is_id(id), "{id} is an id");
        }
        for word in [
            "v1",
            "abc",
            "6f9619ff-8b86-d011-b42d-00c04fc964fz",
            "6f9619ff-8b",
            "6f9619ff8b86d011b42d00c04fc964fz",
            "",
        ] {
            assert!(!is_id(word), "{word:?} is not an id");
        }
    }

    #[test]
    fn parse_a_path_of_only_ids_does_not_browse() {
        // synthetic
        let query = EndpointQuery::parse("/123");
        assert_eq!(query.path, ["123"]);
        assert_eq!(query.text(), "");
        assert!(!query.browses());

        assert!(EndpointQuery::parse("/").browses());
        assert!(EndpointQuery::parse("https://host").browses());
        assert!(EndpointQuery::parse("").browses());
    }

    #[test]
    fn match_exact_url_ranks_first_and_respects_the_verb() {
        let endpoints = target();
        let route = "api/v1/vendors/{id:guid}/management-companies";
        let url = format!("/api/v1/vendors/{GUID}/management-companies");

        assert_eq!(
            found_strict(&endpoints, &format!("GET {url}")),
            [(format!("GET {route}"), strict(Alignment::Exact))]
        );
        assert_eq!(found(&endpoints, &format!("DELETE {url}")), []);
        assert_eq!(
            found_strict(&endpoints, &url),
            [(format!("GET {route}"), strict(Alignment::Exact))]
        );
    }

    #[test]
    fn match_url_with_query_string_equals_the_path_match() {
        let endpoints = target();
        let path = format!("/api/v1/vendors/{GUID}/management-companies");

        let plain = found_strict(&endpoints, &path);
        let full = found_strict(
            &endpoints,
            &format!("http://localhost:5000{path}?x=1&y=2#top"),
        );

        assert_eq!(plain.len(), 1);
        assert_eq!(full, plain);
    }

    #[test]
    fn match_path_base_is_found_by_the_longest_suffix() {
        let endpoints = target();
        let route = "POST api/v1/vendors/{vendorUuid:guid}/registration".to_string();

        assert_eq!(
            found_strict(
                &endpoints,
                &format!("/pathbase/api/v1/vendors/{GUID}/registration")
            ),
            [(route.clone(), strict(Alignment::SkippedUrlSegments(1)))]
        );
        assert_eq!(
            found_strict(
                &endpoints,
                &format!("/a/b/api/v1/vendors/{GUID}/registration")
            ),
            [(route, strict(Alignment::SkippedUrlSegments(2)))]
        );
    }

    #[test]
    fn match_overlap_when_both_ends_are_cut() {
        // synthetic
        assert_eq!(
            found(&[synthetic("GET", "api/vendors/{id}")], "/api/v2/vendors/5"),
            [(
                "GET api/vendors/{id}".to_string(),
                strict(Alignment::Overlap(2))
            )]
        );

        let endpoints = target();
        let route = "POST api/v1/vendors/{vendorUuid:guid}/registration".to_string();
        for (url, skipped) in [
            (format!("/api/v2/vendors/{GUID}/registration"), 2),
            (format!("/api/vendors/{GUID}/registration"), 1),
            (format!("/gateway/core/vendors/{GUID}/registration"), 2),
        ] {
            assert_eq!(
                found(&endpoints, &url),
                [(route.clone(), strict(Alignment::Overlap(skipped)))],
                "{url}"
            );
        }
    }

    #[test]
    fn match_overlap_ranks_after_every_strict_match_and_longest_suffix_first() {
        // synthetic
        let endpoints = [
            synthetic("GET", "x/items/{id}/y/{z}"),
            synthetic("GET", "items/{id}"),
            synthetic("GET", "v1/items/{id}"),
            synthetic("GET", "q/v1/items/{id}"),
        ];
        let hits = found(&endpoints, "/g/v1/items/5");
        assert_eq!(
            hits,
            [
                (
                    "GET v1/items/{id}".to_string(),
                    strict(Alignment::SkippedUrlSegments(1))
                ),
                (
                    "GET items/{id}".to_string(),
                    strict(Alignment::SkippedUrlSegments(2))
                ),
                (
                    "GET q/v1/items/{id}".to_string(),
                    strict(Alignment::Overlap(1))
                ),
            ]
        );

        // Two overlap rows order by the smaller n, not by the route text.
        let endpoints = [
            synthetic("GET", "a/items/{id}/c"),
            synthetic("GET", "a/b/items/{id}/c"),
        ];
        let hits = found(&endpoints, "/z/b/items/5/c");
        assert_eq!(
            hits,
            [
                (
                    "GET a/b/items/{id}/c".to_string(),
                    strict(Alignment::Overlap(1))
                ),
                (
                    "GET a/items/{id}/c".to_string(),
                    strict(Alignment::Overlap(2))
                ),
            ]
        );

        // The target: an ignored-constraint Exact row ranks before a checked Overlap row.
        let endpoints = target();
        let hits = found(&endpoints, "/api/v1/vendors/12345/registration");
        assert_eq!(
            hits.first(),
            Some(&(
                "POST api/v1/vendors/{vendorUuid:guid}/registration".to_string(),
                rank(true, Alignment::Exact)
            ))
        );
        let first_overlap = hits
            .iter()
            .position(|(_, rank)| matches!(rank.alignment, Alignment::Overlap(_)));
        let last_strict = hits
            .iter()
            .rposition(|(_, rank)| !matches!(rank.alignment, Alignment::Overlap(_)));
        assert!(first_overlap.is_none_or(|first| last_strict.is_none_or(|last| last < first)));
    }

    #[test]
    fn match_overlap_needs_a_literal_in_the_tail() {
        // synthetic
        let endpoints = [synthetic("GET", "{a}/{b}"), synthetic("GET", "{a}/{b}/{c}")];
        assert_eq!(found(&endpoints, "/x/1/2/3"), []);
        assert_eq!(
            found(&endpoints, "/x/1/2"),
            [("GET {a}/{b}/{c}".to_string(), strict(Alignment::Exact))]
        );

        // The tails `{a}/{b}` and `{b}` of `api/{a}/{b}` have no literal, so they match nothing.
        let endpoints = [synthetic("GET", "api/{a}/{b}")];
        assert_eq!(found(&endpoints, "/gw/5/6"), []);
        assert_eq!(found(&endpoints, "/gw/5/6/7"), []);

        let endpoints = [synthetic("GET", "api/{a}/list")];
        assert_eq!(
            found(&endpoints, "/gw/5/list"),
            [(
                "GET api/{a}/list".to_string(),
                strict(Alignment::Overlap(1))
            )]
        );
    }

    #[test]
    fn match_prefers_the_smaller_skip() {
        // synthetic
        let endpoints = [
            synthetic("GET", "items/{id}"),
            synthetic("GET", "v1/items/{id}"),
        ];
        assert_eq!(
            found(&endpoints, "/x/v1/items/5"),
            [
                (
                    "GET v1/items/{id}".to_string(),
                    strict(Alignment::SkippedUrlSegments(1))
                ),
                (
                    "GET items/{id}".to_string(),
                    strict(Alignment::SkippedUrlSegments(2))
                ),
            ]
        );
    }

    #[test]
    fn match_wrong_constraint_falls_back_to_ignoring_constraints() {
        let endpoints = target();
        let route = "POST api/v1/vendors/{vendorUuid:guid}/registration".to_string();

        assert_eq!(
            found_strict(&endpoints, "/api/v1/vendors/12345/registration"),
            [(route.clone(), rank(true, Alignment::Exact))]
        );

        let right = found_strict(&endpoints, &format!("/api/v1/vendors/{GUID}/registration"));
        assert_eq!(right, [(route, strict(Alignment::Exact))]);

        // synthetic: a checked SkippedTemplateSegments match ranks before an ignored Exact one.
        let endpoints = [
            synthetic("GET", "t/{id:int}"),
            synthetic("GET", "r/s/{id:int}/page"),
        ];
        assert_eq!(
            found(&endpoints, "/s/5/page"),
            [(
                "GET r/s/{id:int}/page".to_string(),
                strict(Alignment::SkippedTemplateSegments(1))
            )]
        );
        let endpoints = [
            synthetic("GET", "s/{id:int}/page"),
            synthetic("GET", "r/s/{id}/page"),
        ];
        assert_eq!(
            found(&endpoints, "/s/five/page"),
            [
                (
                    "GET r/s/{id}/page".to_string(),
                    strict(Alignment::SkippedTemplateSegments(1))
                ),
                (
                    "GET s/{id:int}/page".to_string(),
                    rank(true, Alignment::Exact)
                ),
            ]
        );
    }

    #[test]
    fn match_template_suffix_when_the_url_omits_the_start() {
        let endpoints = target();

        assert_eq!(
            found_strict(&endpoints, &format!("POST vendors/{GUID}/registration")),
            [(
                "POST api/v1/vendors/{vendorUuid:guid}/registration".to_string(),
                strict(Alignment::SkippedTemplateSegments(2))
            )]
        );
        let hits = found(&endpoints, "/documents");
        assert_eq!(
            hits.iter().take(2).cloned().collect::<Vec<_>>(),
            [
                (
                    "GET api/Documents".to_string(),
                    strict(Alignment::SkippedTemplateSegments(1))
                ),
                (
                    "GET api/v1/sales/reminders/documents".to_string(),
                    strict(Alignment::SkippedTemplateSegments(4))
                ),
            ]
        );
    }

    #[test]
    fn match_never_skips_through_templates_with_no_literal() {
        // synthetic
        let endpoints = [synthetic("GET", "{id}")];
        assert_eq!(found(&endpoints, "/123").len(), 1);
        assert_eq!(found(&endpoints, "/x/123"), []);
        let endpoints = [synthetic("GET", "{a}/{b}")];
        assert_eq!(found(&endpoints, "/x/1/2"), []);
        assert_eq!(found(&endpoints, "/x/y/z/1/2"), []);

        // The target has no template without a literal, and nothing matches `/123`.
        assert_eq!(found(&target(), "/123"), []);
    }

    #[test]
    fn match_orders_by_parameters_then_route_then_verb() {
        let endpoints = target();
        assert_eq!(
            found(&endpoints, "/api/v1/proposals/55")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            [
                "GET api/v1/Proposals/{id}",
                "PUT api/v1/Proposals/{proposalId}",
                "DELETE api/v1/Proposals/{proposalId}",
            ]
        );

        // synthetic: fewer parameters first, then the route text, then the verb.
        let endpoints = [
            synthetic("GET", "a/{x}/{y}"),
            synthetic("GET", "{p}/b"),
            synthetic("DELETE", "a/b"),
            synthetic("GET", "a/b"),
        ];
        assert_eq!(
            found(&endpoints, "/a/b")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            ["GET a/b", "DELETE a/b", "GET {p}/b"]
        );
    }

    #[test]
    fn match_catch_all_and_group_prefix_of_a_minimal_api() {
        // The route templates come from accounting-integrations-api-v2, copied as the fixture.
        let endpoints = load(ACCOUNTING);
        assert_eq!(endpoints.len(), 45);

        assert_eq!(
            found_strict(&endpoints, &format!("DELETE /api/v1/c3-proxy/{GUID}/a/b/c")),
            [(
                "DELETE api/v1/c3-proxy/{clientUuid:guid}/{*c3Path}".to_string(),
                strict(Alignment::Exact)
            )]
        );
        assert_eq!(
            found_strict(&endpoints, "/api/v1/vendor-mappings")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            ["GET api/v1/vendor-mappings", "POST api/v1/vendor-mappings"]
        );
    }

    #[test]
    fn match_any_verb_endpoint_passes_every_verb_filter() {
        // synthetic
        let endpoints = [synthetic("ANY", "x")];
        assert_eq!(found(&endpoints, "GET /x").len(), 1);
        assert_eq!(found(&endpoints, "POST /x").len(), 1);
        assert_eq!(found(&endpoints, "/x").len(), 1);
    }

    #[test]
    fn match_never_returns_an_unresolved_endpoint() {
        // synthetic
        let endpoints = [unresolved("E.cs", 3)];
        for input in ["/", "/x", "x", "GET /x", "/a/b"] {
            assert_eq!(found(&endpoints, input), [], "{input}");
        }
    }

    #[test]
    fn match_every_target_endpoint_finds_itself() {
        // Every row of endpoints.target.tsv (417): its own sample URL, with a path base, and
        // three perturbations that a gateway or a pasted URL would make.
        let endpoints = target();
        assert_eq!(endpoints.len(), 417);

        let contains = |input: &str, wanted: &IndexedEndpoint| {
            match_urls(&EndpointQuery::parse(input), &endpoints)
                .iter()
                .map(|hit| (&endpoints[hit.index], hit.rank))
                .find(|(indexed, _)| {
                    indexed.endpoint.verb == wanted.endpoint.verb
                        && indexed.endpoint.route_template == wanted.endpoint.route_template
                })
                .map(|(_, rank)| rank)
        };
        let is_version = |segment: &str| {
            segment.strip_prefix('v').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
        };

        let mut counts = [0usize; 3];
        for wanted in &endpoints {
            let sample = RouteTemplate::parse(&wanted.endpoint.route_template)
                .unwrap()
                .sample_url();
            assert_eq!(
                contains(&sample, wanted),
                Some(strict(Alignment::Exact)),
                "{sample}"
            );
            assert_eq!(
                contains(&format!("/pathbase{sample}"), wanted),
                Some(strict(Alignment::SkippedUrlSegments(1))),
                "{sample}"
            );

            let segments: Vec<&str> = sample.split('/').filter(|s| !s.is_empty()).collect();
            let gateway = format!("/gateway/core/{}", segments[1..].join("/"));
            assert!(contains(&gateway, wanted).is_some(), "{gateway}");
            counts[0] += 1;
            if segments.iter().any(|segment| is_version(segment)) {
                let changed: Vec<&str> = segments
                    .iter()
                    .map(|segment| if is_version(segment) { "v2" } else { segment })
                    .collect();
                let changed = format!("/{}", changed.join("/"));
                assert!(contains(&changed, wanted).is_some(), "{changed}");
                counts[1] += 1;
                let removed: Vec<&str> = segments
                    .iter()
                    .copied()
                    .filter(|segment| !is_version(segment))
                    .collect();
                let removed = format!("/{}", removed.join("/"));
                assert!(contains(&removed, wanted).is_some(), "{removed}");
                counts[2] += 1;
            }
        }
        assert_eq!(counts, [417, 384, 384]);
    }

    #[test]
    fn target_fixture_equals_what_aspnet_registers() {
        // Verb, lowercased route and file of the scan fixture equal the ground truth, 417 each
        // (the lines differ by design: the scan has the action-name line).
        let columns = |tsv: &str, route: usize, file: usize| {
            let mut rows: Vec<(String, String, String)> = tsv
                .lines()
                .map(|line| {
                    let fields: Vec<&str> = line.split('\t').collect();
                    (
                        fields[0].to_string(),
                        fields[route].to_ascii_lowercase(),
                        fields[file].to_string(),
                    )
                })
                .collect();
            rows.sort();
            rows
        };
        let scanned = columns(TARGET, 1, 4);
        assert_eq!(scanned.len(), 417);
        assert_eq!(scanned, columns(GROUND_TRUTH, 1, 4));
    }

    #[test]
    fn browse_lists_resolved_by_route_then_verb_and_unresolved_last() {
        // synthetic
        let endpoints = [
            unresolved("B.cs", 9),
            synthetic("POST", "b"),
            synthetic("DELETE", "A"),
            unresolved("A.cs", 20),
            synthetic("GET", "a"),
        ];
        let order = browse(&EndpointQuery::parse(""), &endpoints);
        // `A` and `a` tie on the route ignoring case, then GET before DELETE.
        assert_eq!(order, [4, 2, 1, 3, 0]);
    }

    #[test]
    fn browse_applies_the_verb_filter() {
        // synthetic
        let endpoints = [
            synthetic("POST", "a"),
            synthetic("GET", "b"),
            synthetic("ANY", "c"),
            synthetic("DELETE", "d"),
        ];
        assert_eq!(browse(&EndpointQuery::parse("GET "), &endpoints), [1, 2]);
    }

    #[test]
    fn scan_source_equals_extract_endpoints_on_every_fixture() {
        // source: the ten controllers copied from the target (see endpoints.rs), the minimal API
        // files from accounting-integrations-api-v2, and the revision-1 controller
        // VendorSmart.Core.Vetting/Endpoints/VendorComplianceDocumentsController.cs.
        let controllers = [
            include_str!("../fixtures/controllers/AdministrationServiceCategoriesController.cs"),
            include_str!("../fixtures/controllers/CommunityRelationshipsController.cs"),
            include_str!("../fixtures/controllers/ComplianceDocumentsControllerV2.cs"),
            include_str!("../fixtures/controllers/EmailSupressionStatusController.cs"),
            include_str!("../fixtures/controllers/FilesController.cs"),
            include_str!("../fixtures/controllers/JobController.cs"),
            include_str!("../fixtures/controllers/ProposalsController.cs"),
            include_str!("../fixtures/controllers/VendorReportController.cs"),
            include_str!("../fixtures/controllers/VendorsController.cs"),
            include_str!("../fixtures/controllers/VendorsV2Controller.cs"),
            include_str!("../fixtures/endpoint-search/VendorComplianceDocumentsController.cs"),
        ];
        for text in controllers {
            let scanned = scan_source(text);
            assert!(!scanned.is_empty());
            assert_eq!(scanned, extract_endpoints(text));
        }
        assert_eq!(
            scan_source(VENDOR_MAPPINGS),
            extract_endpoints(VENDOR_MAPPINGS)
        );
        assert_eq!(scan_source(VENDOR_MAPPINGS).len(), 6);
        assert_eq!(scan_source(C3_PROXY), extract_endpoints(C3_PROXY));
        assert_eq!(scan_source(C3_PROXY).len(), 5);
    }

    #[test]
    fn scan_source_returns_nothing_for_text_without_routing_words() {
        // synthetic
        let plain = "namespace A { public class Plain { public int Value() => 1; } }";
        let commented = "// Route and HttpGet are only named here\nclass C { void M() {} }";
        for text in [plain, commented] {
            assert_eq!(scan_source(text), []);
            assert_eq!(extract_endpoints(text), []);
        }
    }

    #[test]
    fn endpoint_source_paths() {
        // synthetic
        for path in ["A/B.cs", "X.CS", "Api/Controllers/V.cs"] {
            assert!(is_endpoint_source(path), "{path}");
        }
        for path in [
            "A/obj/x.cs",
            "bin/x.cs",
            "A/node_modules/x.cs",
            ".git/x.cs",
            "a/.hidden/x.cs",
            "x.csx",
            "x.cs.bak",
            "cs",
            ".cs",
        ] {
            assert!(!is_endpoint_source(path), "{path}");
        }
        for path in ["A/A.csproj", "B.CSPROJ"] {
            assert!(is_project_file(path), "{path}");
        }
        for path in ["A/obj/A.csproj", "A.csproj.user", "A.cs", "bin/A.csproj"] {
            assert!(!is_project_file(path), "{path}");
        }
        // A file may start with a dot; only directories are excluded.
        assert!(is_endpoint_source("A/.x.cs"));
    }

    #[test]
    fn dotnet_directory_detection() {
        // synthetic
        for names in [
            vec!["a.sln"],
            vec!["App.slnx"],
            vec!["Api.csproj"],
            vec!["Api.CSPROJ"],
            vec!["readme.md", "Api.csproj"],
        ] {
            assert!(is_dotnet_directory(&names), "{names:?}");
        }
        for names in [
            vec!["readme.md", "package.json"],
            vec!["a.csproj.user"],
            vec![],
        ] {
            assert!(!is_dotnet_directory(&names), "{names:?}");
        }
    }

    #[test]
    fn match_client_url_four_strict_tiers_and_no_fuzzy_overlap() {
        use crate::http_client_urls::extract_http_client_urls;

        let endpoints = vec![
            synthetic("PUT", "api/v1/tickets/{ticketUuid:guid}/assignment"),
            synthetic("GET", "api/v1/tickets/{ticketUuid:guid}"),
            synthetic("PATCH", "api/v1/events/attendees/{uuid:guid}/hidden"),
            synthetic("POST", "api/v1/auth/login"),
            synthetic("GET", "api/v1/admin/users"),
            synthetic("ANY", "api/v1/ping"),
            unresolved("Broken.cs", 10),
        ];

        // Tier 1: exact match with wildcard + verb filter
        let urls = extract_http_client_urls(
            r#"await client.PutAsJsonAsync($"api/v1/tickets/{ticket.Uuid}/assignment", req);"#,
        );
        assert_eq!(match_client_url(&urls[0], &endpoints), vec![0]);

        // Verb mismatch rejects endpoint
        let wrong_verb = extract_http_client_urls(
            r#"await client.DeleteAsync($"api/v1/tickets/{ticket.Uuid}/assignment");"#,
        );
        assert_eq!(
            match_client_url(&wrong_verb[0], &endpoints),
            Vec::<usize>::new()
        );

        // Tier 2: negative test with invalid guid literal falls back to ignoring constraints
        let invalid_guid =
            extract_http_client_urls(r#"await client.GetAsync("api/v1/tickets/not-a-guid");"#);
        assert_eq!(match_client_url(&invalid_guid[0], &endpoints), vec![1]);

        // Tier 3: wildcard matches literal segment (client call only)
        let wildcard_literal =
            extract_http_client_urls(r#"await client.GetAsync($"api/v1/{section}/users");"#);
        assert_eq!(match_client_url(&wildcard_literal[0], &endpoints), vec![4]);

        // Non-client-call constant does NOT use Tier 3 or Tier 4, only Tier 1/2
        let const_wildcard = HttpClientUrl {
            byte_range: 0..1,
            hole_ranges: Vec::new(),
            verb: None,
            segments: vec![
                InterpolatedSegment::Literal("api".to_string()),
                InterpolatedSegment::Literal("v1".to_string()),
                InterpolatedSegment::Wildcard,
                InterpolatedSegment::Literal("users".to_string()),
            ],
            is_client_call: false,
        };
        assert_eq!(
            match_client_url(&const_wildcard, &endpoints),
            Vec::<usize>::new()
        );

        // Tier 4: skipped leading URL segments (1..=3) for path-base prefix (client call only)
        let path_base = extract_http_client_urls(
            r#"await client.PostAsync("/gateway/v2/api/v1/auth/login", content);"#,
        );
        assert_eq!(match_client_url(&path_base[0], &endpoints), vec![3]);

        // More than 3 skipped leading segments does NOT match
        let too_deep = extract_http_client_urls(
            r#"await client.PostAsync("/a/b/c/d/api/v1/auth/login", content);"#,
        );
        assert_eq!(
            match_client_url(&too_deep[0], &endpoints),
            Vec::<usize>::new()
        );

        // Never fuzzy overlap (different prefix `/api/v2/auth/login` must NOT match `api/v1/auth/login`)
        let overlap_only =
            extract_http_client_urls(r#"await client.PostAsync("/api/v2/auth/login", content);"#);
        assert_eq!(
            match_client_url(&overlap_only[0], &endpoints),
            Vec::<usize>::new()
        );

        // ANY verb matches any client verb
        let any_verb = extract_http_client_urls(r#"await client.GetAsync("api/v1/ping");"#);
        assert_eq!(match_client_url(&any_verb[0], &endpoints), vec![5]);

        // Non-client-call with < 2 segments never matches
        let single_segment_const = HttpClientUrl {
            byte_range: 0..1,
            hole_ranges: Vec::new(),
            verb: None,
            segments: vec![InterpolatedSegment::Literal("ping".to_string())],
            is_client_call: false,
        };
        assert_eq!(
            match_client_url(&single_segment_const, &[synthetic("GET", "ping")]),
            Vec::<usize>::new()
        );
    }
}
