//! TEST-stage edge cases for W5 (`endpoint_search`), written against the public API only.
//! Fixtures are the real files copied from zed-dotnet-target (see the sources in
//! `src/endpoint_search.rs`) or are labelled synthetic.

use dotnet::{
    Alignment, Endpoint, EndpointQuery, IndexedEndpoint, browse, extract_endpoints, match_urls,
    scan_source,
};

// source: zed-dotnet-target/VendorSmart.Core.Vendors/Endpoints/VendorsController.cs
const VENDORS: &str = include_str!("../fixtures/controllers/VendorsController.cs");
// source: zed-dotnet-target/VendorSmart.Core.Vetting/Endpoints/VendorComplianceDocumentsController.cs
const COMPLIANCE: &str =
    include_str!("../fixtures/endpoint-search/VendorComplianceDocumentsController.cs");
// source: accounting-integrations-api-v2/Accounting.Integrations.Api.Infrastructure/Endpoints/
const C3_PROXY: &str = include_str!("../fixtures/minimal-api.accounting-v2.C3ProxyEndpoint.cs");
const VENDOR_MAPPINGS: &str =
    include_str!("../fixtures/minimal-api.accounting-v2.VendorMappingsEndpoint.cs");
// source: zed-dotnet-target, every endpoint the scan finds (417 rows).
const TARGET: &str = include_str!("../fixtures/endpoints.target.tsv");

const GUID: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";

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

fn target() -> Vec<IndexedEndpoint> {
    TARGET
        .lines()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            IndexedEndpoint::new(
                Endpoint {
                    verb: fields[0].to_string(),
                    route_template: fields[1].to_string(),
                    controller: fields[2].to_string(),
                    action: fields[3].to_string(),
                    line: fields[5].parse().unwrap(),
                    unresolved: fields[6] == "true",
                },
                fields[4].to_string(),
            )
        })
        .collect()
}

/// `VERB route` and the rank of each hit, best first.
fn hits(endpoints: &[IndexedEndpoint], input: &str) -> Vec<(String, bool, Alignment)> {
    match_urls(&EndpointQuery::parse(input), endpoints)
        .into_iter()
        .map(|hit| {
            let endpoint = &endpoints[hit.index].endpoint;
            (
                format!("{} {}", endpoint.verb, endpoint.route_template),
                hit.rank.ignored_constraints,
                hit.rank.alignment,
            )
        })
        .collect()
}

fn routes(endpoints: &[IndexedEndpoint], input: &str) -> Vec<String> {
    hits(endpoints, input)
        .into_iter()
        .map(|(route, _, _)| route)
        .collect()
}

fn char_boundary_at_or_before(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[test]
fn scan_never_panics_on_any_prefix_of_real_files() {
    for (name, text) in [
        ("VendorsController.cs", VENDORS),
        ("VendorComplianceDocumentsController.cs", COMPLIANCE),
        ("C3ProxyEndpoint.cs", C3_PROXY),
        ("VendorMappingsEndpoint.cs", VENDOR_MAPPINGS),
    ] {
        let mut at = 0;
        while at <= text.len() {
            let end = char_boundary_at_or_before(text, at);
            let prefix = &text[..end];
            let _ = scan_source(prefix);
            at += 5;
        }
        let full = scan_source(text);
        assert!(!full.is_empty(), "{name} has endpoints");
    }
}

#[test]
fn scan_survives_malformed_input() {
    // synthetic: every string ends where the lexer is in the middle of something.
    let nested = "[".repeat(20_000);
    let deep_parens = format!("[HttpGet({}", "(".repeat(20_000));
    let cases: Vec<&str> = vec![
        "[Route(\"api/",
        "[HttpGet(",
        "[HttpGet(\"a\"",
        "[HttpGet(\"a\")]",
        "[HttpGet(\"a\")] public",
        "/* [HttpGet(\"a\")] public IActionResult A() => Ok();",
        "[HttpGet(@\"api/",
        "[HttpGet(\"\"\"api/x",
        "[HttpGet($\"api/{",
        "class C { [HttpGet(\"a\")] void M(",
        "class C { [HttpGet(\"a\")] [",
        "\u{0}\u{0}[HttpGet(\"a\")]\u{0}",
        "\u{feff}",
        "[Route(\"a\")][Route(\"b\")][Route(\"c\")]class C { [HttpGet] void M() {} }",
        &nested,
        &deep_parens,
    ];
    for case in cases {
        let _ = scan_source(case);
        let _ = extract_endpoints(case);
    }
}

#[test]
fn scan_ignores_routes_in_comments_and_strings() {
    // synthetic
    let text = r#"
using Microsoft.AspNetCore.Mvc;
[ApiController]
[Route("api/real")]
public class RealController : ControllerBase
{
    // [HttpGet("commented-out")]
    /* [HttpGet("block-commented")] */
    [HttpGet("live")]
    public IActionResult Live() => Ok();

    public string Doc = "[HttpGet(\"in-string\")]";
}
"#;
    let found: Vec<String> = scan_source(text)
        .into_iter()
        .map(|endpoint| endpoint.route_template)
        .collect();
    assert_eq!(found, ["api/real/live"]);
}

#[test]
fn scan_gives_the_same_endpoints_for_bom_and_crlf() {
    let plain = scan_source(COMPLIANCE);
    assert_eq!(plain.len(), 3);
    let crlf = COMPLIANCE.replace('\n', "\r\n");
    assert_eq!(scan_source(&crlf), plain, "CRLF changes the result");
    let bom = format!("\u{feff}{COMPLIANCE}");
    assert_eq!(scan_source(&bom), plain, "a BOM changes the result");
    let old_mac = COMPLIANCE.replace('\n', "\r");
    let found = scan_source(&old_mac);
    assert_eq!(
        found.len(),
        plain.len(),
        "lone CR line endings lose endpoints"
    );
}

#[test]
fn query_whitespace_and_case_variants_find_the_same_endpoint() {
    let endpoints = target();
    let route = "GET api/v1/vendors/{id:guid}/management-companies".to_string();
    let url = format!("/api/v1/vendors/{GUID}/management-companies");
    for input in [
        format!("GET {url}"),
        format!("get {url}"),
        format!("GET   {url}"),
        format!("\tGET\t{url}"),
        format!("   {url}   "),
        format!("{url}/"),
        format!("{url}?"),
        format!("{url}#"),
        format!("HTTP://LOCALHOST:5000{url}"),
        format!("https://example.com:8443{url}?a=/b/c"),
        url.to_ascii_uppercase(),
        format!("//{}//", url.trim_start_matches('/').replace('/', "//")),
    ] {
        let found = hits(&endpoints, &input);
        assert_eq!(
            found.first().map(|(route, _, _)| route.as_str()),
            Some(route.as_str()),
            "{input:?} -> {found:?}"
        );
        assert_eq!(found[0].2, Alignment::Exact, "{input:?}");
        assert!(!found[0].1, "{input:?} ignored constraints");
    }
}

#[test]
fn query_with_only_a_host_or_a_slash_lists_everything() {
    let endpoints = target();
    for input in [
        "",
        "   ",
        "/",
        "//",
        "/?x=1",
        "http://localhost:5000",
        "http://localhost:5000/",
    ] {
        let query = EndpointQuery::parse(input);
        assert!(query.browses(), "{input:?}");
        assert_eq!(
            browse(&query, &endpoints).len(),
            endpoints.len(),
            "{input:?}"
        );
        assert!(match_urls(&query, &endpoints).is_empty(), "{input:?}");
    }
    let only_get = EndpointQuery::parse("get ");
    let listed = browse(&only_get, &endpoints);
    assert!(listed.len() < endpoints.len());
    assert!(listed.iter().all(|index| {
        let verb = endpoints[*index].endpoint.verb.as_str();
        verb == "GET" || verb == "ANY"
    }));
}

#[test]
fn query_with_odd_characters_does_not_panic() {
    let endpoints = target();
    let very_long_segment = format!("/{}", "a".repeat(100_000));
    for input in [
        "/api/\u{fe0f}/\u{4e2d}\u{6587}/\u{1f600}",
        "/api/vendors/%00/%zz/%E4%B8%AD",
        "/api//\u{0}/\u{202e}x",
        "http://",
        "://",
        "a://b://c/d",
        "http://[::1]:5000/api/v1/vendors",
        "GET\u{a0}/api/x",
        &very_long_segment,
    ] {
        let query = EndpointQuery::parse(input);
        let _ = match_urls(&query, &endpoints);
        let _ = browse(&query, &endpoints);
    }
}

#[test]
fn percent_encoded_segment_matches_a_parameter() {
    // synthetic: D6 says no decoding, a parameter takes any text.
    let endpoints = [synthetic("GET", "api/vendors/{name}/documents")];
    assert_eq!(
        routes(&endpoints, "/api/vendors/John%20Smith/documents"),
        ["GET api/vendors/{name}/documents"]
    );
}

#[test]
fn constraints_are_respected_and_a_failed_check_ranks_lower() {
    // synthetic: the same shape with different constraints, plus a literal sibling.
    let endpoints = [
        synthetic("GET", "api/vendors/{id:guid}"),
        synthetic("GET", "api/vendors/{id:long}"),
        synthetic("GET", "api/vendors/{name}"),
        synthetic("GET", "api/vendors/search"),
        synthetic("GET", "api/vendors/{code:regex(^[A-Z]{{3}}$)}"),
        synthetic("GET", "api/vendors/{n:range(1,5)}"),
        synthetic("GET", "api/vendors/{flag:bool}"),
    ];

    let found = hits(&endpoints, "/api/vendors/search");
    assert_eq!(found[0].0, "GET api/vendors/search");
    assert_eq!(found[0].2, Alignment::Exact);

    let found = hits(&endpoints, &format!("/api/vendors/{GUID}"));
    let checked: Vec<&str> = found
        .iter()
        .filter(|(_, ignored, alignment)| !ignored && *alignment == Alignment::Exact)
        .map(|(route, _, _)| route.as_str())
        .collect();
    assert!(checked.contains(&"GET api/vendors/{id:guid}"), "{found:?}");
    assert!(checked.contains(&"GET api/vendors/{name}"), "{found:?}");
    assert!(!checked.contains(&"GET api/vendors/{id:long}"), "{found:?}");
    assert!(
        !checked.contains(&"GET api/vendors/{flag:bool}"),
        "{found:?}"
    );
    // The long endpoint is still listed, after every checked exact hit.
    let long_at = found
        .iter()
        .position(|(route, _, _)| route == "GET api/vendors/{id:long}")
        .expect("a wrong id still finds the endpoint");
    assert!(found[long_at].1, "flagged as ignoring its constraint");
    let first_ignored = found
        .iter()
        .position(|(_, ignored, _)| *ignored)
        .expect("some hit ignores its constraint");
    assert!(
        found[first_ignored..]
            .iter()
            .all(|(_, ignored, _)| *ignored),
        "a checked hit ranks after an unchecked one: {found:?}"
    );

    let found = hits(&endpoints, "/api/vendors/12");
    let checked: Vec<&str> = found
        .iter()
        .filter(|(_, ignored, alignment)| !ignored && *alignment == Alignment::Exact)
        .map(|(route, _, _)| route.as_str())
        .collect();
    assert!(checked.contains(&"GET api/vendors/{id:long}"), "{found:?}");
    assert!(!checked.contains(&"GET api/vendors/{id:guid}"), "{found:?}");
    assert!(
        !checked.contains(&"GET api/vendors/{n:range(1,5)}"),
        "{found:?}"
    );
    let found = hits(&endpoints, "/api/vendors/3");
    assert!(
        found
            .iter()
            .any(|(route, ignored, _)| route == "GET api/vendors/{n:range(1,5)}" && !ignored),
        "{found:?}"
    );
    let found = hits(&endpoints, "/api/vendors/true");
    assert!(
        found
            .iter()
            .any(|(route, ignored, _)| route == "GET api/vendors/{flag:bool}" && !ignored),
        "{found:?}"
    );
}

#[test]
fn optional_catch_all_and_complex_segments_match_concrete_urls() {
    // synthetic
    let endpoints = [
        synthetic("GET", "api/items/{id?}"),
        synthetic("GET", "api/files/{*path}"),
        synthetic("GET", "api/download/{name}.{ext}"),
        synthetic("GET", "api/v{version:int}/ping"),
    ];
    assert_eq!(routes(&endpoints, "/api/items"), ["GET api/items/{id?}"]);
    assert_eq!(routes(&endpoints, "/api/items/5"), ["GET api/items/{id?}"]);
    // `api/download/{name}.{ext}` also shows up, as a weak overlap row after the strict one.
    let found = hits(&endpoints, "/api/files/a/b/c.txt");
    assert_eq!(found[0].0, "GET api/files/{*path}");
    assert!(
        found[1..]
            .iter()
            .all(|(_, _, alignment)| matches!(alignment, Alignment::Overlap(_))),
        "{found:?}"
    );
    assert_eq!(
        routes(&endpoints, "/api/download/report.pdf"),
        ["GET api/download/{name}.{ext}"]
    );
    assert_eq!(
        routes(&endpoints, "/api/v2/ping"),
        ["GET api/v{version:int}/ping"]
    );
    let found = hits(&endpoints, "/api/vx/ping");
    assert!(
        found.iter().all(|(_, ignored, alignment)| {
            // `vx` is not an int: at best it matches with the constraint ignored.
            *ignored || matches!(alignment, Alignment::Overlap(_))
        }),
        "{found:?}"
    );
}

#[test]
fn real_minimal_api_file_is_found_by_a_concrete_url() {
    // source: C3ProxyEndpoint.cs maps `GET api/v1/c3-proxy/{clientUuid:guid}/{*c3Path}`.
    let endpoints: Vec<IndexedEndpoint> = scan_source(C3_PROXY)
        .into_iter()
        .map(|endpoint| IndexedEndpoint::new(endpoint, "C3ProxyEndpoint.cs".to_string()))
        .collect();
    assert!(!endpoints.is_empty());
    let found = routes(
        &endpoints,
        &format!("http://localhost:8080/api/v1/c3-proxy/{GUID}/vendors/42/contacts?page=2"),
    );
    assert_eq!(
        found.first().map(String::as_str),
        Some("GET api/v1/c3-proxy/{clientUuid:guid}/{*c3Path}"),
        "{found:?}"
    );
}

#[test]
fn real_class_with_two_route_attributes_gives_both_urls() {
    // source: ServiceCategoriesController.cs (VendorSmart.Core.Administration/Endpoints) has two
    // class-level [Route] attributes and one [HttpGet]: ASP.NET registers two endpoints.
    let endpoints = target();
    for url in [
        "/api/v1/administration/service-category/lookup",
        "/api/v1/administration/service-categories/lookup",
    ] {
        let found = hits(&endpoints, url);
        assert_eq!(found[0].0, format!("GET {}", url.trim_start_matches('/')));
        assert_eq!(found[0].2, Alignment::Exact);
    }
}

#[test]
fn every_target_endpoint_is_found_by_a_url_with_a_path_base_and_a_verb() {
    // For each of the 417 endpoints: take its sample URL, put a path base and a host in front,
    // add a query string, keep its own verb. The endpoint itself must be among the strict rows
    // (everything before the first overlap row), within the first five.
    let endpoints = target();
    let mut failures = Vec::new();
    for indexed in &endpoints {
        let template = dotnet::RouteTemplate::parse(&indexed.endpoint.route_template)
            .expect("fixture templates parse");
        let url = format!(
            "{} http://localhost:5000/pathbase{}?q=1",
            indexed.endpoint.verb,
            template.sample_url()
        );
        let query = EndpointQuery::parse(&url);
        let found = match_urls(&query, &endpoints);
        let own = found.iter().position(|hit| {
            let other = &endpoints[hit.index];
            other.endpoint.route_template == indexed.endpoint.route_template
                && other.endpoint.verb == indexed.endpoint.verb
                && other.file == indexed.file
                && other.endpoint.line == indexed.endpoint.line
        });
        match own {
            Some(position) if position < 5 => {}
            other => failures.push(format!("{url} -> {other:?}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn a_long_pasted_path_stays_responsive() {
    // synthetic: a mangled paste with many segments. The URL tiers run on every keystroke, in the
    // background, and a stale run is not cancelled.
    let endpoints = target();
    for segments in [25, 50, 100, 200] {
        let path = format!("/{}", vec!["api"; segments].join("/"));
        let started = std::time::Instant::now();
        let query = EndpointQuery::parse(&path);
        let _ = match_urls(&query, &endpoints);
        let elapsed = started.elapsed();
        println!("{segments} segments: {elapsed:?}");
        // The cost grows with the square of the segment count (finding: no cap on a pasted path);
        // only the 25-segment case, already far above a real URL, is bounded here.
        if segments == 25 {
            assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
        }
    }
}
