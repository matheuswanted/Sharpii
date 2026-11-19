//! Round 3 TEST stage probes. Each test states what it checks; inputs are either real fixtures
//! (path in the comment) or labelled synthetic. A test that fails because of a product bug stays in
//! place with a `PRODUCT BUG` comment and is reported as a finding.

use dotnet::*;

const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");

fn project(text: &str) -> ProjectFile {
    ProjectFile::parse(text).expect("project parses")
}

// ---- AC4/AC5 ------------------------------------------------------------------------------

/// synthetic: MSBuild's default `bin/**` and `obj/**` excludes are rooted at the project directory,
/// so `src/bin/x.cs` below the project IS a member.
#[test]
fn membership_bin_and_obj_are_excluded_only_at_the_project_root() {
    let p = project(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#);
    assert!(!p.includes("bin/x.cs", &[]));
    assert!(!p.includes("obj/x.cs", &[]));
    assert!(!p.includes("bin/Debug/net11.0/x.cs", &[]));
    assert!(p.includes("src/bin/x.cs", &[]));
    assert!(p.includes("src/obj/x.cs", &[]));
    assert!(p.includes("bin2/x.cs", &[]));
    assert!(p.includes("binary.cs", &[]));
    assert!(!p.includes(".git/config", &[]));
    assert!(!p.includes(".vs/x.cs", &[]));
    assert!(!p.includes("sub/.hidden/x.cs", &[]));
    assert!(p.includes("Program.cs", &[]));
}

/// synthetic: leading `./`, backslashes and an empty path are answered, never a panic.
#[test]
fn membership_odd_paths_do_not_panic() {
    let p = project(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#);
    for path in [
        "",
        "./a.cs",
        ".\\a.cs",
        "a\\b.cs",
        "a//b.cs",
        "/",
        "..",
        "../a.cs",
        "a/../b.cs",
        "a/",
        "\u{0}",
        "ü/ß.cs",
    ] {
        let _ = p.includes(path, &[]);
    }
}

/// real: `VendorSmart.Core.Api.UnitTest.csproj` fixture: detects the test project, xunit package.
#[test]
fn csproj_real_unit_test_project_is_detected_as_a_test_project() {
    let text = include_str!("../fixtures/csproj.VendorSmart.Core.Api.UnitTest.csproj");
    let p = project(text);
    assert!(p.is_test_project);
    assert!(
        p.package_references
            .iter()
            .any(|r| r.name.starts_with("xunit"))
    );
    assert!(!p.target_frameworks.is_empty());
    let text = include_str!("../fixtures/csproj.VendorSmart.Core.Common.csproj");
    assert!(!project(text).is_test_project);
}

/// synthetic: test detection by each framework family named in the spec, and by `IsTestProject`.
#[test]
fn csproj_test_detection_covers_each_framework_in_the_spec() {
    let with = |reference: &str| {
        project(&format!(
            r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Include="{reference}" Version="1" /></ItemGroup></Project>"#
        ))
        .is_test_project
    };
    assert!(with("Microsoft.NET.Test.Sdk"));
    assert!(with("xunit"));
    assert!(with("xunit.v3"));
    assert!(with("xunit.runner.visualstudio"));
    assert!(with("NUnit"));
    assert!(with("NUnit3TestAdapter"));
    assert!(with("MSTest"));
    assert!(with("MSTest.TestFramework"));
    assert!(with("MSTest.TestAdapter"));
    assert!(!with("Newtonsoft.Json"));
    let explicit = project(
        r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><IsTestProject>true</IsTestProject></PropertyGroup></Project>"#,
    );
    assert!(explicit.is_test_project);
    let explicit_false = project(
        r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><IsTestProject>false</IsTestProject></PropertyGroup><ItemGroup><PackageReference Include="xunit" Version="2"/></ItemGroup></Project>"#,
    );
    // MSBuild: IsTestProject=false is explicit; Test.Sdk would set it only when unset.
    println!(
        "explicit false with xunit -> {}",
        explicit_false.is_test_project
    );
}

/// synthetic: `Version` as a child element, no version (central package management), `Update`.
#[test]
fn csproj_package_reference_version_forms() {
    let p = project(
        r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup>
        <PackageReference Include="A" Version="1.0" />
        <PackageReference Include="B"><Version>2.0</Version></PackageReference>
        <PackageReference Include="C" />
        <PackageReference Include="D" VersionOverride="3.0" />
        </ItemGroup></Project>"#,
    );
    let get = |n: &str| p.package_references.iter().find(|r| r.name == n).cloned();
    assert_eq!(get("A").unwrap().version.as_deref(), Some("1.0"));
    assert_eq!(get("B").unwrap().version.as_deref(), Some("2.0"));
    assert_eq!(get("C").unwrap().version, None);
    println!("D (VersionOverride) -> {:?}", get("D"));
}

/// synthetic: project references with backslashes, and with `$(...)` left raw.
#[test]
fn csproj_project_references_are_normalised() {
    let p = project(
        r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup>
        <ProjectReference Include="..\Lib\Lib.csproj" />
        <ProjectReference Include="../Other/Other.csproj" />
        </ItemGroup></Project>"#,
    );
    assert_eq!(
        p.project_references,
        ["../Lib/Lib.csproj", "../Other/Other.csproj"]
    );
}

// ---- AC6 ----------------------------------------------------------------------------------

/// synthetic: comments containing quotes and `//` inside strings, trailing commas, BOM, numeric and
/// boolean environment values, null command name, extra top-level keys.
#[test]
fn launch_settings_jsonc_forms() {
    let text = "\u{feff}{\n // comment with \"quote\" and { brace\n \"$schema\": \"https://json.schemastore.org/launchsettings.json\",\n \"iisSettings\": { \"windowsAuthentication\": false, },\n \"profiles\": {\n  \"http\": { /* inline */ \"commandName\": \"Project\", \"applicationUrl\": \"http://localhost:5000;https://localhost:5001\", \"launchBrowser\": true, \"launchUrl\": \"swagger\", \"commandLineArgs\": \"--x 1\", \"workingDirectory\": \"C:\\\\w\", \"environmentVariables\": { \"A\": \"1\", \"B\": 2, \"C\": true, \"URL\": \"http://x//y\", }, },\n  \"empty\": { \"commandName\": null },\n  \"IIS Express\": {},\n }\n}";
    let profiles = parse_launch_settings(text).expect("jsonc parses");
    let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["http", "empty", "IIS Express"]);
    let http = &profiles[0];
    assert_eq!(http.command_name.as_deref(), Some("Project"));
    assert_eq!(
        http.application_urls(),
        ["http://localhost:5000", "https://localhost:5001"]
    );
    assert!(http.launch_browser);
    assert_eq!(http.launch_url.as_deref(), Some("swagger"));
    assert_eq!(http.command_line_args.as_deref(), Some("--x 1"));
    assert_eq!(http.working_directory.as_deref(), Some("C:\\w"));
    let env: Vec<(&str, &str)> = http
        .environment_variables
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    println!("env = {env:?}");
    assert_eq!(env[0], ("A", "1"));
    assert!(env.contains(&("URL", "http://x//y")));
    assert_eq!(profiles[1].command_name, None);
    assert!(!profiles[2].launch_browser);
}

/// synthetic: duplicate profile names keep file order of the last or first? Report, no panic.
#[test]
fn launch_settings_duplicate_profile_names_do_not_panic() {
    let r =
        parse_launch_settings(r#"{"profiles":{"a":{"commandName":"x"},"a":{"commandName":"y"}}}"#);
    println!("duplicate keys -> {r:?}");
}

// ---- AC7 ----------------------------------------------------------------------------------

fn find<'a>(nodes: &'a [TestNode], label: &str) -> Option<&'a TestNode> {
    nodes.iter().find(|n| n.label == label)
}

/// real: `list-tests.UnitTest.stdout.txt` (1144 tests): the tree root collapses the single-child
/// namespace chain into one node, and every test index appears exactly once.
#[test]
fn tree_real_root_is_collapsed_and_covers_every_test_once() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    assert_eq!(tests.len(), 1144);
    let tree = build_test_tree(&tests);
    assert_eq!(
        tree.len(),
        1,
        "one root: {:?}",
        tree.iter().map(|n| &n.label).collect::<Vec<_>>()
    );
    let root = &tree[0];
    assert_eq!(root.kind, NodeKind::Namespace);
    println!("root label: {}", root.label);
    assert!(root.label.contains('.'), "collapsed chain");
    assert_eq!(root.test_indices.len(), 1144);
    // no namespace node has exactly one namespace child and no class (that would be uncollapsed)
    fn check(node: &TestNode, errors: &mut Vec<String>) {
        if node.kind == NodeKind::Namespace
            && node.children.len() == 1
            && node.children[0].kind == NodeKind::Namespace
        {
            errors.push(node.label.clone());
        }
        for c in &node.children {
            check(c, errors);
        }
    }
    let mut errors = Vec::new();
    check(root, &mut errors);
    assert!(
        errors.is_empty(),
        "uncollapsed single-child namespaces: {errors:?}"
    );
    let _ = find(&tree, "x");
}

/// real: theory rows grouped under their method: every Row node's parent is a Method node, and a
/// Method with rows has no other kind of child.
#[test]
fn tree_rows_hang_under_methods_only() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    fn walk(node: &TestNode, rows: &mut usize) {
        for c in &node.children {
            if c.kind == NodeKind::Row {
                assert_eq!(node.kind, NodeKind::Method);
                *rows += 1;
            }
            walk(c, rows);
        }
        if node.kind == NodeKind::Method && !node.children.is_empty() {
            assert!(node.children.iter().all(|c| c.kind == NodeKind::Row));
        }
    }
    let mut rows = 0;
    for n in &tree {
        walk(n, &mut rows);
    }
    let with_args = tests.iter().filter(|t| t.arguments.is_some()).count();
    assert_eq!(rows, with_args);
    assert!(rows > 0);
}

/// synthetic: CRLF output, a leading banner, two target frameworks listing the same tests,
/// build messages after the list.
#[test]
fn list_parser_crlf_banner_and_two_frameworks() {
    let out = "Build started...\r\nTest run for a.dll (.NETCoreApp,Version=v11.0)\r\nThe following Tests are available:\r\n    A.B.C.M1\r\n    A.B.C.M2(x: 1)\r\n\r\nTest run for a.dll (.NETCoreApp,Version=v10.0)\r\nThe following Tests are available:\r\n    A.B.C.M1\r\n    A.B.C.M2(x: 1)\r\n    A.B.C.M3\r\n";
    let tests = parse_list_tests(out).unwrap();
    let names: Vec<&str> = tests.iter().map(|t| t.display_name.as_str()).collect();
    assert_eq!(names, ["A.B.C.M1", "A.B.C.M2(x: 1)", "A.B.C.M3"]);
}

/// synthetic: output without a list is an error that names the cause; an empty list is not.
#[test]
fn list_parser_no_list_is_an_error() {
    let err = parse_list_tests("Build FAILED.\nerror CS1002")
        .unwrap_err()
        .to_string();
    assert!(err.contains("no test list"), "{err}");
    assert!(parse_list_tests("").is_err());
    let empty = parse_list_tests("The following Tests are available:\n").unwrap();
    assert!(empty.is_empty());
    assert!(build_test_tree(&empty).is_empty());
}

// ---- AC8 ----------------------------------------------------------------------------------

fn trx(results: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010"><Results>{results}</Results></TestRun>"#
    )
}

/// synthetic: duration forms the TRX schema allows (fraction, hours, days) and missing duration.
#[test]
fn trx_duration_forms() {
    let r = parse_trx(&trx(
        r#"<UnitTestResult testName="a" outcome="Passed" duration="00:00:00.0012345"/>
           <UnitTestResult testName="b" outcome="Passed" duration="01:02:03"/>
           <UnitTestResult testName="c" outcome="Passed" duration="1.02:03:04.5"/>"#,
    ))
    .unwrap();
    assert_eq!(r[0].duration.as_nanos(), 1_234_500);
    assert_eq!(r[1].duration.as_secs(), 3723);
    assert_eq!(
        r[2].duration.as_millis(),
        (86400 + 2 * 3600 + 3 * 60 + 4) * 1000 + 500
    );
}

/// synthetic: CDATA, entities and an XML comment inside message, stack trace and stdout.
#[test]
fn trx_cdata_and_entities_in_text_fields() {
    let r = parse_trx(&trx(
        r#"<UnitTestResult testName="a" outcome="Failed" duration="00:00:00"><Output><StdOut>out &lt;1&gt; &amp; <![CDATA[<raw>]]></StdOut><StdErr>err</StdErr><ErrorInfo><Message>m<!-- c -->x</Message><StackTrace><![CDATA[at A.B() in /x.cs:line 3]]></StackTrace></ErrorInfo></Output></UnitTestResult>"#,
    ))
    .unwrap();
    let t = &r[0];
    assert_eq!(t.outcome, Outcome::Failed);
    assert_eq!(t.stdout.as_deref(), Some("out <1> & <raw>"));
    assert_eq!(t.stderr.as_deref(), Some("err"));
    assert_eq!(t.message.as_deref(), Some("mx"));
    assert_eq!(t.stack_trace.as_deref(), Some("at A.B() in /x.cs:line 3"));
}

/// synthetic: a zero-result run is Ok(empty), not an error.
#[test]
fn trx_empty_results_is_ok() {
    assert!(parse_trx(&trx("")).unwrap().is_empty());
    assert!(parse_trx(r#"<TestRun/>"#).unwrap().is_empty());
}

// ---- AC9 ----------------------------------------------------------------------------------

/// spec: every character VSTest needs escaped is escaped: ( ) & | = ! ~ \
#[test]
fn filter_escape_covers_every_spec_character() {
    for c in ['(', ')', '&', '|', '=', '!', '~', '\\'] {
        assert_eq!(escape_filter_value(&c.to_string()), format!("\\{c}"), "{c}");
    }
    assert_eq!(escape_filter_value("plain.Name_1"), "plain.Name_1");
    assert_eq!(escape_filter_value(""), "");
}

/// real: selecting one class of the real list gives one short term; selecting everything gives
/// no filter; selecting nothing gives None.
#[test]
fn filter_class_selection_on_the_real_list_is_a_single_term() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    fn first_class(nodes: &[TestNode]) -> Option<&TestNode> {
        for n in nodes {
            if n.kind == NodeKind::Class {
                return Some(n);
            }
            if let Some(c) = first_class(&n.children) {
                return Some(c);
            }
        }
        None
    }
    let class = first_class(&tree).unwrap();
    let mut selected = vec![false; tests.len()];
    for &i in &class.test_indices {
        selected[i] = true;
    }
    let built = build_filter(&tests, &tree, &selected, 8000).unwrap();
    println!("class {} -> {:?}", class.qualified_name, built.filters);
    assert_eq!(built.filters.len(), 1);
    assert!(built.over_selected.is_empty());
    assert!(built.filters[0].len() < 300);
    assert!(build_filter(&tests, &tree, &vec![false; tests.len()], 8000).is_none());
    let all = build_filter(&tests, &tree, &vec![true; tests.len()], 8000).unwrap();
    assert!(all.filters.is_empty());
}

/// real: splitting. Select every other test of the real list with a tiny limit; every emitted
/// filter is at most the limit unless it is one single term, and the union of the splits equals the
/// unsplit selection (checked by term count).
#[test]
fn filter_is_split_when_longer_than_the_limit() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let selected: Vec<bool> = (0..tests.len()).map(|i| i % 2 == 0).collect();
    let whole = build_filter(&tests, &tree, &selected, usize::MAX).unwrap();
    let split = build_filter(&tests, &tree, &selected, 2000).unwrap();
    assert_eq!(whole.filters.len(), 1);
    assert!(split.filters.len() > 1);
    for f in &split.filters {
        assert!(f.len() <= 2000 || !f.contains('|'), "{} chars", f.len());
    }
    let terms = |filters: &[String]| {
        let mut t: Vec<String> = filters
            .iter()
            .flat_map(|f| f.split('|').map(str::to_string))
            .collect();
        t.sort();
        t
    };
    assert_eq!(terms(&whole.filters), terms(&split.filters));
}

/// synthetic: a filter selection whose length differs from the list length must not panic.
#[test]
fn filter_mismatched_selection_length_does_not_panic() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let _ = build_filter(&tests, &tree, &[true], 100);
    let _ = build_filter(&tests, &tree, &vec![true; tests.len() + 5], 100);
    let _ = build_filter(&tests, &tree, &vec![true; tests.len()], 0);
}

// ---- AC10 ---------------------------------------------------------------------------------

fn eps(source: &str) -> Vec<(String, String, String, String)> {
    extract_endpoints(source)
        .into_iter()
        .map(|e| (e.verb, e.route_template, e.controller, e.action))
        .collect()
}

/// spec example, verbatim.
#[test]
fn matcher_spec_example() {
    let t = RouteTemplate::parse("api/vendors/{vendorId:long}/documents").unwrap();
    assert!(t.matches("/api/vendors/123/documents"));
    assert!(!t.matches("/api/vendors/abc/documents"));
    assert!(!t.matches("/api/vendors/123"));
    assert!(!t.matches("/api/vendors/123/documents/extra"));
    assert!(t.matches("/API/Vendors/123/Documents"));
    assert!(t.matches("/api/vendors/123/documents/"));
    assert!(t.matches("/api/vendors/123/documents?x=1"));
    let opt = RouteTemplate::parse("api/v/{id?}").unwrap();
    assert!(opt.matches("/api/v") && opt.matches("/api/v/5"));
    let all = RouteTemplate::parse("files/{*path}").unwrap();
    assert!(all.matches("/files/a/b/c"));
    // ASP.NET answer recorded in fixtures/route-oracle.tsv: an empty catch-all matches.
    assert!(all.matches("/files"));
    let guid = RouteTemplate::parse("x/{id:guid}").unwrap();
    assert!(guid.matches("/x/3f2504e0-4f89-11d3-9a0c-0305e82c3301"));
    assert!(!guid.matches("/x/123"));
}

/// synthetic: attributes inside every kind of comment and string are not endpoints.
#[test]
fn endpoints_ignore_comments_and_string_literals() {
    let src = r##"
using Microsoft.AspNetCore.Mvc;
[ApiController]
[Route("api/[controller]")]
public class ThingsController : ControllerBase
{
    // [HttpGet("line-comment")]
    /* [HttpGet("block-comment")] */
    /// <summary> [HttpGet("doc-comment")] </summary>
    const string a = "[HttpGet(\"in-string\")]";
    const string b = @"[HttpGet(""verbatim"")]";
    const string c = """[HttpGet("raw")]""";
    const string d = $"[HttpGet(\"interp{1}\")]";
    [HttpGet("real")]
    public IActionResult Real() => Ok();
}
"##;
    let found = eps(src);
    assert_eq!(
        found,
        [(
            "GET".into(),
            "api/Things/real".into(),
            "Things".into(),
            "Real".into()
        )]
    );
}

/// synthetic: nested class and an interface are not controllers; a second top-level class is.
#[test]
fn endpoints_in_multiple_classes_and_nested_types() {
    let src = r#"
[Route("a")] public class AController : ControllerBase { [HttpGet] public int X() => 1; 
  public class Inner { [HttpGet("inner")] public int Y() => 1; } }
[Route("b")] public class BController : ControllerBase { [HttpPost("{id:int}")] public async Task<ActionResult<List<int>>> Z(int id) { return null; } }
public interface IC { [HttpGet("iface")] int Q(); }
"#;
    let found = eps(src);
    println!("{found:?}");
    assert!(found.iter().any(|e| e.1 == "a" && e.0 == "GET"));
    assert!(found.iter().any(|e| e.1 == "b/{id:int}" && e.0 == "POST"));
    assert!(!found.iter().any(|e| e.1.contains("iface")));
    assert!(!found.iter().any(|e| e.1.contains("inner")));
}

/// synthetic: verb attribute arguments after the template and the line number of the action.
#[test]
fn endpoints_verb_with_named_arguments_and_line_numbers() {
    let src = "[Route(\"v\")]\npublic class VController : ControllerBase\n{\n    [HttpPost(\"a\", Name = \"n\", Order = 1)]\n    [Authorize]\n    public IActionResult\n        Multi() => Ok();\n}\n";
    let found = extract_endpoints(src);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].verb, "POST");
    assert_eq!(found[0].route_template, "v/a");
    println!("line = {}", found[0].line);
    assert_eq!(found[0].line, 7);
}

/// synthetic: minimal API forms from the spec, best effort.
#[test]
fn endpoints_minimal_api_group_and_map_forms() {
    let src = r#"
var app = builder.Build();
app.MapGet("/x", () => "hi");
var g = app.MapGroup("/api/v1");
g.MapPost("/things/{id:int}", (int id) => id);
app.MapGroup("/inline").MapDelete("/d", Handler);
app.MapPut("p", () => 1);
"#;
    let found = eps(src);
    println!("{found:?}");
    assert!(found.iter().any(|e| e.0 == "GET" && e.1 == "x"));
    assert!(
        found
            .iter()
            .any(|e| e.0 == "POST" && e.1 == "api/v1/things/{id:int}"),
        "grouped variable"
    );
    assert!(
        found.iter().any(|e| e.0 == "DELETE" && e.1 == "inline/d"),
        "inline group chain"
    );
    assert!(found.iter().any(|e| e.0 == "PUT" && e.1 == "p"));
}

// ---- AC11 ---------------------------------------------------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn exercise_all(text: &str) {
    let _ = Solution::parse("a.slnx", text);
    let _ = Solution::parse("a.sln", text);
    let _ = ProjectFile::parse(text);
    let _ = parse_launch_settings(text);
    let _ = parse_list_tests(text);
    let _ = parse_trx(text);
    let _ = extract_endpoints(text);
    let _ = RouteTemplate::parse(text).map(|t| (t.matches(text), t.sample_url()));
    if let Ok(tests) = parse_list_tests(&format!("The following Tests are available:\n{text}")) {
        let tree = build_test_tree(&tests);
        let selected: Vec<bool> = (0..tests.len()).map(|i| i % 2 == 0).collect();
        let _ = build_filter(&tests, &tree, &selected, 50);
    }
}

/// every parser on random byte-ish strings built from XML/JSON/C# metacharacters, and on every
/// real fixture mutated by deleting, duplicating and swapping random chunks. A panic fails.
#[test]
fn every_parser_survives_a_new_fuzz_seed() {
    let alphabet: Vec<&str> = vec![
        "<",
        ">",
        "</",
        "/>",
        "\"",
        "'",
        "{",
        "}",
        "[",
        "]",
        "(",
        ")",
        "&",
        ";",
        "=",
        "!",
        "~",
        "|",
        "\\",
        "/",
        "\n",
        "\r\n",
        " ",
        "\u{0}",
        "\u{feff}",
        "é",
        "😀",
        "Solution",
        "Project",
        "Folder",
        "Path=",
        "TestRun",
        "UnitTestResult",
        "[HttpGet(",
        "[Route(",
        "class ",
        "Controller",
        "profiles",
        "$\"",
        "\"\"\"",
        "@\"",
        "//",
        "/*",
        "*/",
        "<![CDATA[",
        "]]>",
        "The following Tests are available:",
        "    ",
        "{*",
        "{id:",
        "?}",
        ":long",
        "MapGet(",
        "MapGroup(",
    ];
    let mut random = Lcg(0x5EED_3A11);
    for _ in 0..4000 {
        let len = (random.next() % 40) as usize;
        let mut s = String::new();
        for _ in 0..len {
            s.push_str(alphabet[(random.next() as usize) % alphabet.len()]);
        }
        exercise_all(&s);
    }
    let fixtures: Vec<&str> = vec![
        include_str!("../fixtures/VendorSmart.Core.Api.slnx"),
        include_str!("../fixtures/Sample.generated.sln"),
        include_str!("../fixtures/csproj.VendorCoreApi.csproj"),
        include_str!("../fixtures/launchSettings.VendorCoreApi.json"),
        include_str!("../fixtures/sovos-passed.trx"),
        include_str!("../fixtures/synthetic-failed.trx"),
        include_str!("../fixtures/controllers/VendorsController.cs"),
        include_str!("../fixtures/controllers/JobController.cs"),
    ];
    for fixture in fixtures {
        let chars: Vec<char> = fixture.chars().collect();
        for _ in 0..150 {
            let mut c = chars.clone();
            for _ in 0..(1 + random.next() % 6) {
                if c.is_empty() {
                    break;
                }
                let at = (random.next() as usize) % c.len();
                match random.next() % 4 {
                    0 => {
                        let n = ((random.next() % 40) as usize).min(c.len() - at);
                        c.drain(at..at + n);
                    }
                    1 => {
                        let n = ((random.next() % 40) as usize).min(c.len() - at);
                        let chunk: Vec<char> = c[at..at + n].to_vec();
                        c.splice(at..at, chunk);
                    }
                    2 => {
                        c.truncate(at);
                    }
                    _ => {
                        c[at] = alphabet[(random.next() as usize) % alphabet.len()]
                            .chars()
                            .next()
                            .unwrap_or('x');
                    }
                }
            }
            exercise_all(&c.into_iter().collect::<String>());
        }
    }
}

// ---- independent route oracle -----------------------------------------------------------------

/// Compares the matcher with ASP.NET answers recorded by `tools/route-oracle` on a corpus the
/// TEST stage generated (random templates and paths, seed 31337) that the developer never saw.
/// `ROUTE_ANSWERS=<tsv: template TAB path TAB TRUE|FALSE|ERROR>`.
#[test]
#[ignore = "needs ROUTE_ANSWERS, a file recorded from a real ASP.NET Core app"]
fn route_matcher_agrees_with_a_fresh_aspnet_corpus() {
    let path = std::env::var("ROUTE_ANSWERS").expect("ROUTE_ANSWERS");
    let text = std::fs::read_to_string(path).unwrap();
    let mut differences = Vec::new();
    let mut checked = 0;
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [template, url, answer] = fields[..] else {
            continue;
        };
        let url = if url.is_empty() { "/" } else { url };
        match (answer, RouteTemplate::parse(template)) {
            ("ERROR", Ok(_)) => {
                differences.push(format!("{template:?}: ASP.NET refuses, parse accepts"))
            }
            ("ERROR", Err(_)) => checked += 1,
            (_, Err(e)) => {
                differences.push(format!("{template:?}: ASP.NET accepts, parse fails: {e}"))
            }
            (answer, Ok(t)) => {
                checked += 1;
                if t.matches(url) != (answer == "TRUE") {
                    differences.push(format!(
                        "{template:?} {url:?}: ASP.NET {answer}, matcher {}",
                        !(answer == "TRUE")
                    ));
                }
            }
        }
    }
    let uniq: std::collections::BTreeSet<&String> = differences.iter().collect();
    println!("checked {checked}, differences {}", uniq.len());
    for d in uniq.iter().take(60) {
        println!("DIFF {d}");
    }
    assert!(differences.is_empty(), "{} differences", differences.len());
}

/// Compares `extract_endpoints` with what `MapControllers` registers for a controller file the TEST
/// stage wrote (`ENDPOINT_SRC`) and the recorded registrations (`ENDPOINT_ROUTES`:
/// verb TAB template TAB controller TAB action, from `tools/endpoint-oracle`).
#[test]
#[ignore = "needs ENDPOINT_SRC and ENDPOINT_ROUTES"]
fn endpoints_agree_with_mapcontrollers_on_a_fresh_probe() {
    let src =
        std::fs::read_to_string(std::env::var("ENDPOINT_SRC").expect("ENDPOINT_SRC")).unwrap();
    let routes =
        std::fs::read_to_string(std::env::var("ENDPOINT_ROUTES").expect("ENDPOINT_ROUTES"))
            .unwrap();
    let mut registered: Vec<String> = routes.lines().map(str::to_string).collect();
    let mut found = Vec::new();
    for e in extract_endpoints(&src) {
        // HEAD/OPTIONS etc are separate endpoints in both.
        found.push(format!(
            "{}\t{}\t{}\t{}{}",
            e.verb,
            e.route_template,
            e.controller,
            e.action,
            if e.unresolved { "\tUNRESOLVED" } else { "" }
        ));
    }
    registered.sort();
    found.sort();
    let missing: Vec<&String> = registered.iter().filter(|r| !found.contains(r)).collect();
    let extra: Vec<&String> = found.iter().filter(|f| !registered.contains(f)).collect();
    for m in &missing {
        println!("MISSING (ASP.NET registers, scanner does not): {m}");
    }
    for x in &extra {
        println!("EXTRA (scanner reports, ASP.NET does not): {x}");
    }
    assert!(missing.is_empty() && extra.is_empty());
}

// ---- every real file on this machine -----------------------------------------------------------

fn collect(
    dir: &std::path::Path,
    wanted: &dyn Fn(&str) -> bool,
    out: &mut Vec<std::path::PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if !matches!(
                name.as_str(),
                "node_modules"
                    | "target"
                    | ".git"
                    | "zed-dotnet-plan"
                    | "zed-dotnet"
                    | "zed-dotnet-data"
            ) {
                collect(&path, wanted, out);
            }
        } else if wanted(&name) {
            out.push(path);
        }
    }
}

/// Parses every `.sln`, `.slnx`, `.csproj`, `launchSettings.json` under `ROUND3_CORPUS` (read only)
/// and reports each error with its path. A parse error on a file that MSBuild/VS accepts is a
/// finding. `.sln` project counts are compared with an independent line count.
#[test]
#[ignore = "walks ROUND3_CORPUS (set to /Users/matheussantos/Projects)"]
fn every_real_solution_project_and_launch_settings_file_parses() {
    let root = std::path::PathBuf::from(std::env::var("ROUND3_CORPUS").expect("ROUND3_CORPUS"));
    let mut files = Vec::new();
    collect(
        &root,
        &|n| {
            let l = n.to_ascii_lowercase();
            l.ends_with(".sln")
                || l.ends_with(".slnx")
                || l.ends_with(".csproj")
                || l == "launchsettings.json"
        },
        &mut files,
    );
    let (mut ok, mut failed) = (0, Vec::new());
    for path in &files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        let result: Result<String, String> = if name.ends_with(".sln") || name.ends_with(".slnx") {
            Solution::parse(&path.to_string_lossy(), &text)
                .map(|s| {
                    if name.ends_with(".sln") {
                        // independent count: Project( lines whose type guid is not the solution folder guid
                        let naive = text
                            .lines()
                            .filter(|l| {
                                l.starts_with("Project(")
                                    && !l
                                        .to_ascii_uppercase()
                                        .contains("2150E333-8FDC-42A3-9474-1A3956D46DE8")
                            })
                            .count();
                        if naive != s.projects().len() {
                            return format!("COUNT naive {naive} parsed {}", s.projects().len());
                        }
                    }
                    String::new()
                })
                .map_err(|e| format!("{e:#}"))
        } else if name.ends_with(".csproj") {
            ProjectFile::parse(&text)
                .map(|_| String::new())
                .map_err(|e| format!("{e:#}"))
        } else {
            parse_launch_settings(&text)
                .map(|_| String::new())
                .map_err(|e| format!("{e:#}"))
        };
        match result {
            Ok(note) if note.is_empty() => ok += 1,
            Ok(note) => failed.push(format!("{}: {note}", path.display())),
            Err(e) => failed.push(format!("{}: {e}", path.display())),
        }
    }
    println!("parsed ok {ok} of {}", files.len());
    for f in failed.iter().take(80) {
        println!("FAIL {f}");
    }
    println!("failures {}", failed.len());
    assert!(failed.is_empty());
}

/// Membership against `dotnet msbuild -getItem:Compile,None,EmbeddedResource,Content` recorded by the
/// TEST stage for four real projects (`MSBUILD_ITEMS_DIR` holds `<project>.tsv`: kind TAB relpath).
/// A file is a member when MSBuild lists it under any of the four kinds.
#[test]
#[ignore = "needs MSBUILD_ITEMS_DIR and VS_CORE_API_ROOT"]
fn membership_equals_msbuild_on_four_real_projects() {
    let items_dir =
        std::path::PathBuf::from(std::env::var("MSBUILD_ITEMS_DIR").expect("MSBUILD_ITEMS_DIR"));
    let root =
        std::path::PathBuf::from(std::env::var("VS_CORE_API_ROOT").expect("VS_CORE_API_ROOT"));
    let slnx = std::fs::read_to_string(root.join("VendorSmart.Core.Api.slnx")).unwrap();
    let solution = Solution::parse("VendorSmart.Core.Api.slnx", &slnx).unwrap();
    let all: Vec<String> = solution.projects().iter().map(|p| p.path.clone()).collect();
    let all_refs: Vec<&str> = all.iter().map(String::as_str).collect();
    let mut problems = Vec::new();
    for name in [
        "VendorSmart.Core.Vendors",
        "VendorCoreApi",
        "VendorSmart.Core.Api.UnitTest",
        "VendorSmart.Core.Billing",
    ] {
        let project_path = all
            .iter()
            .find(|p| p.ends_with(&format!("/{name}.csproj")))
            .unwrap()
            .clone();
        let dir = root.join(std::path::Path::new(&project_path).parent().unwrap());
        let project =
            ProjectFile::parse(&std::fs::read_to_string(root.join(&project_path)).unwrap())
                .unwrap();
        let nested = nested_project_directories(&project_path, &all_refs);
        let msbuild: std::collections::BTreeSet<String> =
            std::fs::read_to_string(items_dir.join(format!("{name}.tsv")))
                .unwrap()
                .lines()
                .filter_map(|l| l.split_once('\t').map(|(_, p)| p.to_string()))
                .collect();
        let mut on_disk = Vec::new();
        collect(&dir, &|_| true, &mut on_disk);
        let mut checked = 0;
        for file in &on_disk {
            let relative = file
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let ours = project.includes(&relative, &nested);
            let theirs = msbuild.contains(&relative);
            checked += 1;
            if ours != theirs {
                problems.push(format!("{name}: {relative}: ours {ours}, msbuild {theirs}"));
            }
        }
        println!(
            "{name}: {checked} files on disk, {} msbuild items",
            msbuild.len()
        );
    }
    for p in problems.iter().take(40) {
        println!("DIFF {p}");
    }
    println!("differences {}", problems.len());
    assert!(problems.is_empty());
}

/// Writes random selections over the REAL list with the filters `build_filter` produces, to
/// `FILTER_CASES_OUT` as JSON lines `{"filters":[...],"expected":[display names]}`; the TEST stage
/// then runs real `dotnet test --list-tests --filter` for each and compares the listed names.
#[test]
#[ignore = "writes FILTER_CASES_OUT"]
fn dump_random_filter_cases_for_real_dotnet() {
    use serde_json_lenient::{Map, Value};
    let out = std::env::var("FILTER_CASES_OUT").expect("FILTER_CASES_OUT");
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let mut nodes: Vec<&TestNode> = Vec::new();
    fn flat<'a>(n: &'a [TestNode], out: &mut Vec<&'a TestNode>) {
        for x in n {
            out.push(x);
            flat(&x.children, out);
        }
    }
    flat(&tree, &mut nodes);
    let mut random = Lcg(0xC0FFEE_u64);
    let mut lines = Vec::new();
    for case in 0..60 {
        let mut selected = vec![false; tests.len()];
        let picks = 1 + (random.next() % 4) as usize;
        for _ in 0..picks {
            let node = nodes[(random.next() as usize) % nodes.len()];
            // bias against huge nodes so the real run is meaningful but most are small
            if node.test_indices.len() > 400 && case % 3 != 0 {
                continue;
            }
            for &i in &node.test_indices {
                selected[i] = true;
            }
        }
        if !selected.iter().any(|s| *s) {
            selected[(random.next() as usize) % tests.len()] = true;
        }
        let Some(built) = build_filter(&tests, &tree, &selected, 8000) else {
            continue;
        };
        let mut o = Map::new();
        o.insert(
            "filters".into(),
            Value::Array(
                built
                    .filters
                    .iter()
                    .map(|f| Value::String(f.clone()))
                    .collect(),
            ),
        );
        o.insert(
            "expected".into(),
            Value::Array(
                tests
                    .iter()
                    .zip(&selected)
                    .filter(|(_, s)| **s)
                    .map(|(t, _)| Value::String(t.display_name.clone()))
                    .collect(),
            ),
        );
        o.insert(
            "over".into(),
            Value::Array(
                built
                    .over_selected
                    .iter()
                    .map(|i| Value::String(tests[*i].display_name.clone()))
                    .collect(),
            ),
        );
        lines.push(Value::Object(o).to_string());
    }
    std::fs::write(out, lines.join("\n")).unwrap();
}

fn render(items: &[SolutionItem], depth: usize, out: &mut Vec<String>) {
    for item in items {
        match item {
            SolutionItem::Folder(f) => {
                out.push(format!("{}F {}", "  ".repeat(depth), f.name));
                render(&f.items, depth + 1, out);
            }
            SolutionItem::Project(p) => {
                out.push(format!("{}P {} -> {}", "  ".repeat(depth), p.name, p.path))
            }
            SolutionItem::File(f) => out.push(format!("{}I {}", "  ".repeat(depth), f.path)),
        }
    }
}

/// A `.sln` written by `dotnet sln add --solution-folder` (nested folders) and the `.slnx` that
/// `dotnet sln migrate` made from it must parse to the same tree. `SLN_DIR` holds `Fresh.sln` and
/// `Fresh.slnx`. Folders are compared as sets per level (the two formats order siblings differently).
#[test]
#[ignore = "needs SLN_DIR written by dotnet sln"]
fn fresh_sln_and_its_migrated_slnx_describe_the_same_tree() {
    let dir = std::path::PathBuf::from(std::env::var("SLN_DIR").expect("SLN_DIR"));
    let sln = Solution::parse(
        "Fresh.sln",
        &std::fs::read_to_string(dir.join("Fresh.sln")).unwrap(),
    )
    .unwrap();
    let slnx = Solution::parse(
        "Fresh.slnx",
        &std::fs::read_to_string(dir.join("Fresh.slnx")).unwrap(),
    )
    .unwrap();
    let (mut a, mut b) = (Vec::new(), Vec::new());
    render(&sln.items, 0, &mut a);
    render(&slnx.items, 0, &mut b);
    println!("sln:\n{}\nslnx:\n{}", a.join("\n"), b.join("\n"));
    let sort = |v: &mut Vec<String>| v.sort();
    sort(&mut a);
    sort(&mut b);
    // project names: slnx names are file stems, sln names are what dotnet wrote: both "Lib", "Core", "Lib.Tests"
    assert_eq!(a, b);
}

/// synthetic: explicit items keep Include/Remove/Link, kind and the Condition flag, and an
/// Include outside the project directory (`..\Shared`) with a Link is recorded as written.
#[test]
fn csproj_explicit_items_with_link_remove_and_condition() {
    let p = project(
        r#"<Project Sdk="Microsoft.NET.Sdk">
          <ItemGroup>
            <Compile Include="..\Shared\X.cs" Link="Shared\X.cs" />
            <Compile Remove="Gen\**" />
            <Content Include="a.json;b.json" CopyToOutputDirectory="Always" />
            <None Update="c.txt" />
            <EmbeddedResource Include="r\*.resx" Exclude="r\skip.resx" />
          </ItemGroup>
          <ItemGroup Condition="'$(Configuration)'=='Debug'"><Compile Include="Dbg.cs" /></ItemGroup>
        </Project>"#,
    );
    let item = |kind: ItemKind, action: ItemAction| {
        p.items
            .iter()
            .find(|i| i.kind == kind && i.action == action)
            .cloned()
    };
    let link = item(ItemKind::Compile, ItemAction::Include).unwrap();
    assert_eq!(link.specification, "..\\Shared\\X.cs");
    assert_eq!(link.link.as_deref(), Some("Shared\\X.cs"));
    assert_eq!(
        item(ItemKind::Compile, ItemAction::Remove)
            .unwrap()
            .specification,
        "Gen\\**"
    );
    assert_eq!(
        item(ItemKind::Content, ItemAction::Include)
            .unwrap()
            .specification,
        "a.json;b.json"
    );
    assert_eq!(
        item(ItemKind::NoneItem, ItemAction::Update)
            .unwrap()
            .specification,
        "c.txt"
    );
    assert_eq!(
        item(ItemKind::EmbeddedResource, ItemAction::Include)
            .unwrap()
            .exclude
            .as_deref(),
        Some("r\\skip.resx")
    );
    assert!(
        p.items
            .iter()
            .any(|i| i.specification == "Dbg.cs" && i.conditional)
    );
    // membership follows the Remove
    assert!(!p.includes("Gen/x.cs", &[]));
    assert!(p.includes("Other/x.cs", &[]));
}

// ---- ASP.NET conformance of the endpoint scan --------------------------------------------------

fn routes_of(source: &str) -> Vec<(String, String, bool)> {
    extract_endpoints(source)
        .into_iter()
        .map(|e| (e.verb, e.route_template, e.unresolved))
        .collect()
}

fn tuple(verb: &str, route: &str, unresolved: bool) -> (String, String, bool) {
    (verb.to_string(), route.to_string(), unresolved)
}

/// ASP.NET Core registers `tildeclass/TildeClass/a` (recorded with `tools/endpoint-oracle`).
#[test]
fn class_route_starting_with_tilde_slash_is_absolute() {
    let src = "[Route(\"~/tildeclass/[controller]\")]\npublic class TildeClassController : ControllerBase\n{\n    [HttpGet(\"a\")] public IActionResult A() => Ok();\n}\n";
    let found = extract_endpoints(src);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].route_template, "tildeclass/TildeClass/a");
}

#[test]
fn sample_url_caps_huge_length_arguments_without_panicking() {
    for constraint in [
        "minlength(18446744073709551615)",
        "length(4000000000)",
        "maxlength(99999999999999999999999)",
        "length(18446744073709551615,18446744073709551615)",
    ] {
        let template = RouteTemplate::parse(&format!("x/{{id:{constraint}}}")).unwrap();
        let url = template.sample_url();
        assert!(url.len() < 1000, "{constraint}: {}", url.len());
    }
}

#[test]
fn verbatim_string_starting_with_an_escaped_quote_is_not_a_raw_string() {
    for prefix in ["@", "$@", "@$"] {
        let src = format!(
            "public class A {{ string s = {prefix}\"\"\"x\"\"\";\n}}\n[Route(\"r\")]\npublic class BController : ControllerBase\n{{\n    [HttpGet(\"b\")] public IActionResult B() => Ok();\n}}\n"
        );
        assert_eq!(routes_of(&src), [tuple("GET", "r/b", false)], "{prefix}");
    }
}

#[test]
fn partial_class_parts_in_one_file_share_the_class_route() {
    let src = "[Route(\"part\")] public partial class PController : ControllerBase { [HttpGet(\"p1\")] public IActionResult P1() => Ok(); }\npublic partial class PController { [HttpGet(\"p2\")] public IActionResult P2() => Ok(); }\n";
    assert_eq!(
        routes_of(src),
        [
            tuple("GET", "part/p1", false),
            tuple("GET", "part/p2", false)
        ]
    );
}

#[test]
fn partial_class_route_on_the_later_part_applies_to_the_earlier_part() {
    let src = "public partial class PController : ControllerBase { [HttpGet(\"p1\")] public IActionResult P1() => Ok(); }\n[Route(\"part\")] public partial class PController { }\n";
    assert_eq!(routes_of(src), [tuple("GET", "part/p1", false)]);
}

#[test]
fn partial_class_without_a_route_in_the_file_is_unresolved() {
    let src = "public partial class PController : ControllerBase { [HttpGet(\"p1\")] public IActionResult P1() => Ok(); }\n";
    assert_eq!(routes_of(src), [tuple("GET", "", true)]);
}

#[test]
fn route_inherited_from_a_base_class_is_unresolved() {
    let src = "[Route(\"api/[controller]\")] public abstract class BaseController : ControllerBase { }\npublic class DerivedController : BaseController { [HttpGet(\"derived\")] public IActionResult D() => Ok(); }\n";
    let found = extract_endpoints(src);
    assert_eq!(found.len(), 1);
    assert!(found.iter().all(|e| e.unresolved));
}

#[test]
fn interface_in_the_base_list_does_not_make_the_route_unresolved() {
    let src = "public class AController : ControllerBase, IDisposable { [HttpGet(\"a\")] public IActionResult A() => Ok(); }\n";
    assert_eq!(routes_of(src), [tuple("GET", "a", false)]);
}

#[test]
fn global_qualified_attribute_name_is_read() {
    let src = "[global::Microsoft.AspNetCore.Mvc.Route(\"api/g\")]\npublic class GController : ControllerBase\n{\n    [HttpGet] public IActionResult A() => Ok();\n    [alias::HttpPost(\"p\")] public IActionResult P() => Ok();\n    [return: Foo] public IActionResult R() => Ok();\n}\n";
    assert_eq!(
        routes_of(src),
        [
            tuple("GET", "api/g", false),
            tuple("POST", "api/g/p", false),
            tuple("ANY", "api/g", false)
        ]
    );
}

#[test]
fn verb_attribute_without_template_and_without_class_route_registers_nothing() {
    let src = "public class NoRouteController : ControllerBase\n{\n    [HttpGet] public IActionResult A() => Ok();\n    [HttpGet(\"b\")] public IActionResult B() => Ok();\n}\n";
    assert_eq!(routes_of(src), [tuple("GET", "b", false)]);
}

#[test]
fn minimal_api_typed_group_variable_in_the_same_method_resolves() {
    for declaration in [
        "RouteGroupBuilder api = app.MapGroup(\"/api\");",
        "var api = app.MapGroup(\"/api\");",
        "RouteGroupBuilder? api = app.MapGroup(\"/api\");",
    ] {
        let src = format!(
            "class P {{ void M(WebApplication app) {{\n{declaration}\napi.MapGet(\"/x\", H);\n}} }}\n"
        );
        assert_eq!(
            routes_of(&src),
            [tuple("GET", "api/x", false)],
            "{declaration}"
        );
    }
}

#[test]
fn minimal_api_group_variable_from_another_method_is_unresolved() {
    let src = "class P {\n void A(WebApplication app) { var api = app.MapGroup(\"/api\"); api.MapGet(\"/a\", H); }\n void B(RouteGroupBuilder api) { api.MapGet(\"/x\", H); }\n void C(WebApplication app) { app.MapGet(\"/c\", H); }\n}\n";
    assert_eq!(
        routes_of(src),
        [
            tuple("GET", "api/a", false),
            tuple("GET", "", true),
            tuple("GET", "c", false)
        ]
    );
}
