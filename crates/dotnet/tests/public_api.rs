//! Checks of the public API of `dotnet` from the outside: odd inputs for each parser, scale, and
//! the route matcher and endpoint scan against ASP.NET Core's own answers. Real inputs are the
//! fixtures in `fixtures/`. The tests that read the live `vs-core-api-net11` working tree are
//! ignored by default; run them with `VS_CORE_API_ROOT=<path> cargo test -p dotnet -- --ignored`.

use std::fs;

use dotnet::*;

const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
// source: what ASP.NET Core 11 registers (`MapControllers`) for the compiled VendorCoreApi.dll of
// vs-core-api-net11 on 2026-11-18, `verb TAB route TAB controller` per endpoint
// (zed-dotnet-plan/reports/W0-round2-test/real-routes)
const REAL_REPO_ROUTES: &str = include_str!("../fixtures/real-repo-routes.tsv");

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }
}

fn flatten<'a>(nodes: &'a [TestNode], out: &mut Vec<&'a TestNode>) {
    for node in nodes {
        out.push(node);
        flatten(&node.children, out);
    }
}

fn endpoint_lines(source: &str) -> Vec<(String, String, String, String, u32)> {
    extract_endpoints(source)
        .into_iter()
        .map(|e| (e.verb, e.route_template, e.controller, e.action, e.line))
        .collect()
}

fn one(
    verb: &str,
    route: &str,
    controller: &str,
    action: &str,
    line: u32,
) -> (String, String, String, String, u32) {
    (
        verb.into(),
        route.into(),
        controller.into(),
        action.into(),
        line,
    )
}

#[test]
fn endpoints_lexer_survives_tricky_literals_before_the_attribute() {
    // synthetic
    let source = "public class AController : ControllerBase\n{\n    const string Q = @\"he said \"\"[HttpGet(\\\"x\\\")]\"\" \";\n    const char C = '\"';\n    const string R = $@\"{{ [HttpPost(\"\"y\"\")] }} {C}\";\n    const string W = \"\"\"\n        [HttpPut(\"z\")]\n        \"\"\";\n    // [HttpDelete(\"c\")]\n    /* [HttpPatch(\"d\")] */\n    [HttpGet(\"real\")]\n    public IActionResult Real() => null;\n}\n";
    assert_eq!(
        endpoint_lines(source),
        vec![one("GET", "real", "A", "Real", 12)]
    );
}

#[test]
fn endpoints_crlf_and_lone_cr_line_numbers() {
    // synthetic
    let crlf = "[Route(\"a\")]\r\npublic class XController : ControllerBase {\r\n[HttpGet]\r\npublic int M() => 1;\r\n}\r\n";
    assert_eq!(endpoint_lines(crlf), vec![one("GET", "a", "X", "M", 4)]);
}

#[test]
fn endpoints_attribute_arguments_other_than_the_template() {
    // synthetic
    let source = "[Route(\"api/[controller]\")]\npublic class UsersController : ControllerBase\n{\n    [HttpGet(\"{id}\", Name = \"GetUser\", Order = 2)]\n    public int Get(int id) => 1;\n\n    [HttpGet(Name = \"List\")]\n    public int List() => 1;\n\n    [HttpPost(template: \"named\")]\n    public int Named() => 1;\n}\n";
    assert_eq!(
        endpoint_lines(source),
        vec![
            one("GET", "api/Users/{id}", "Users", "Get", 5),
            one("GET", "api/Users", "Users", "List", 8),
            one("POST", "api/Users/named", "Users", "Named", 11),
        ]
    );
}

#[test]
fn endpoints_truncated_at_every_byte_of_a_real_controller_never_panics() {
    let source = include_str!("../fixtures/controllers/VendorsController.cs");
    for end in (0..source.len())
        .filter(|i| source.is_char_boundary(*i))
        .step_by(7)
    {
        let _ = extract_endpoints(&source[..end]);
    }
}

#[test]
fn endpoints_real_controllers_have_plausible_lines() {
    // Every endpoint line must point at a line that contains the action name.
    for (name, source) in [
        (
            "Vendors",
            include_str!("../fixtures/controllers/VendorsController.cs"),
        ),
        (
            "VendorsV2",
            include_str!("../fixtures/controllers/VendorsV2Controller.cs"),
        ),
        (
            "Files",
            include_str!("../fixtures/controllers/FilesController.cs"),
        ),
        (
            "Job",
            include_str!("../fixtures/controllers/JobController.cs"),
        ),
        (
            "Proposals",
            include_str!("../fixtures/controllers/ProposalsController.cs"),
        ),
    ] {
        let lines: Vec<&str> = source.lines().collect();
        let endpoints = extract_endpoints(source);
        assert!(!endpoints.is_empty(), "{name}");
        for endpoint in endpoints {
            let text = lines[endpoint.line as usize - 1];
            assert!(
                text.contains(&endpoint.action),
                "{name}: line {} is {text:?}, action {}",
                endpoint.line,
                endpoint.action
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Solutions
// ---------------------------------------------------------------------------------------------

#[test]
fn slnx_backslash_paths_entities_and_nested_elements() {
    // synthetic
    let text = "<Solution>\n  <Folder Name=\"/Tom &amp; Jerry/\">\n    <Project Path=\"src\\App\\App.csproj\">\n      <BuildType Solution=\"Debug|*\" Project=\"Debug\" />\n      <Platform Solution=\"*|x64\" Project=\"x64\" />\n    </Project>\n    <File Path=\"docs\\a.md\" />\n  </Folder>\n  <Properties Name=\"Foo\"><Property Name=\"a\" Value=\"b\" /></Properties>\n  <Project Path=\"./Lib/Lib.csproj\" Id=\"{abc}\" />\n</Solution>";
    let solution = Solution::parse("/x/My.slnx", text).unwrap();
    assert_eq!(solution.name, "My");
    let paths: Vec<&str> = solution
        .projects()
        .iter()
        .map(|p| p.path.as_str())
        .collect();
    assert_eq!(paths, vec!["src/App/App.csproj", "Lib/Lib.csproj"]);
    let SolutionItem::Folder(folder) = &solution.items[0] else {
        panic!("first item is not a folder: {:?}", solution.items[0]);
    };
    assert_eq!(folder.name, "Tom & Jerry");
    assert!(
        folder
            .items
            .iter()
            .any(|item| matches!(item, SolutionItem::File(file) if file.path == "docs/a.md"))
    );
}

#[test]
fn slnx_project_name_is_the_file_stem_even_with_dots() {
    // synthetic
    let text = "<Solution><Project Path=\"A.B.C/A.B.C.csproj\" /><Project Path=\"x/Weird.Name.fsproj\" /></Solution>";
    let solution = Solution::parse("s.slnx", text).unwrap();
    let names: Vec<&str> = solution
        .projects()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, vec!["A.B.C", "Weird.Name"]);
}

#[test]
fn sln_quotes_commas_and_parentheses_in_names() {
    // synthetic
    let text = "\nMicrosoft Visual Studio Solution File, Format Version 12.00\r\nProject(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Name, with (odd) chars\", \"src\\Odd, Dir\\Odd.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\r\nEndProject\r\nGlobal\r\nEndGlobal\r\n";
    let solution = Solution::parse("a/b.sln", text).unwrap();
    let projects = solution.projects();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "Name, with (odd) chars");
    assert_eq!(projects[0].path, "src/Odd, Dir/Odd.csproj");
}

#[test]
fn solution_parse_on_garbage_and_empty_input_is_an_error_not_a_panic() {
    for text in [
        "",
        "\0\0\0",
        "<Solution",
        "<Solution></Solution",
        "Project(",
        "Project(\"{}\") = ",
        "\u{feff}",
    ] {
        for path in ["a.slnx", "a.sln"] {
            let _ = Solution::parse(path, text);
        }
    }
    assert!(Solution::parse("a.slnx", "").is_err());
    assert!(Solution::parse("a.sln", "").is_err());
    assert!(Solution::parse("a.txt", "<Solution/>").is_err());
}

// ---------------------------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------------------------

#[test]
fn csproj_semicolon_lists_wildcards_and_updates() {
    // synthetic
    let text = "<Project Sdk=\"Microsoft.NET.Sdk\">\n<PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup>\n<ItemGroup>\n<Compile Remove=\"a.cs;b\\*.cs\" />\n<None Update=\"c.json\" CopyToOutputDirectory=\"Always\" />\n<PackageReference Include=\"X\" Version=\"1.0\" />\n<PackageReference Update=\"Y\" Version=\"2.0\" />\n</ItemGroup></Project>";
    let project = ProjectFile::parse(text).unwrap();
    assert!(!project.includes("a.cs", &[]));
    assert!(!project.includes("b/z.cs", &[]));
    assert!(project.includes("b/z.txt", &[]));
    assert!(project.includes("c.json", &[]));
    assert!(project.includes("keep.cs", &[]));
    assert_eq!(project.target_frameworks, vec!["net11.0".to_string()]);
    assert!(
        project
            .package_references
            .iter()
            .any(|p| p.name == "X" && p.version.as_deref() == Some("1.0"))
    );
}

#[test]
fn csproj_membership_dot_dirs_bin_obj_and_case() {
    // synthetic
    let project = ProjectFile::parse("<Project Sdk=\"Microsoft.NET.Sdk\" />").unwrap();
    for (path, expected) in [
        ("Program.cs", true),
        ("Sub/Deep/Thing.cs", true),
        ("bin/Debug/x.dll", false),
        ("obj/project.assets.json", false),
        ("Other/bin/Nested.cs", true),
        (".git/config", false),
        ("a/.hidden/x.cs", false),
        ("PROGRAM.CS", true),
        ("x.csproj", false),
        ("App.csproj.user", false),
        ("../Outside.cs", false),
        ("", false),
    ] {
        assert_eq!(project.includes(path, &[]), expected, "{path}");
    }
}

#[test]
fn csproj_garbage_never_panics() {
    for text in [
        "",
        "<",
        "<Project",
        "<Project><ItemGroup><Compile",
        "<Project Sdk=",
        "not xml at all",
        "\0",
        "<Project><ItemGroup Condition=\"a\"><Compile Include=\"x\"/></Project>",
    ] {
        let _ = ProjectFile::parse(text);
    }
    assert!(ProjectFile::parse("").is_err());
}

// ---------------------------------------------------------------------------------------------
// TRX and launch settings
// ---------------------------------------------------------------------------------------------

#[test]
fn trx_unexpected_shapes() {
    // synthetic
    let text = "<?xml version=\"1.0\"?><TestRun xmlns=\"http://microsoft.com/schemas/VisualStudio/TeamTest/2010\"><Results>\n<UnitTestResult testName=\"N.C.M\" outcome=\"Failed\" duration=\"00:01:02.5\"><Output><ErrorInfo><Message>m &amp; n</Message></ErrorInfo><StdErr>e</StdErr></Output></UnitTestResult>\n</Results></TestRun>";
    let results =
        parse_trx(text).expect("a TRX with an error block, stderr and a long duration parses");
    let failed = results.iter().find(|r| r.test_name == "N.C.M").unwrap();
    assert_eq!(failed.outcome, Outcome::Failed);
    assert_eq!(failed.duration, std::time::Duration::from_millis(62_500));
    assert_eq!(failed.message.as_deref(), Some("m & n"));
    assert_eq!(failed.stderr.as_deref(), Some("e"));
    assert_eq!(failed.stack_trace, None);
}

#[test]
fn trx_results_without_a_name_or_an_outcome_are_errors_that_say_which() {
    // synthetic
    let head =
        "<TestRun xmlns=\"http://microsoft.com/schemas/VisualStudio/TeamTest/2010\"><Results>";
    let no_outcome = parse_trx(&format!(
        "{head}<UnitTestResult testName=\"N.C.Nothing\" /></Results></TestRun>"
    ));
    assert!(no_outcome.unwrap_err().to_string().contains("N.C.Nothing"));
    let no_name = parse_trx(&format!(
        "{head}<UnitTestResult outcome=\"Passed\" /></Results></TestRun>"
    ));
    assert!(no_name.unwrap_err().to_string().contains("testName"));
}

#[test]
fn trx_every_prefix_of_the_failed_fixture_never_panics() {
    let text = include_str!("../fixtures/synthetic-failed.trx");
    for end in (0..text.len())
        .filter(|i| text.is_char_boundary(*i))
        .step_by(11)
    {
        let _ = parse_trx(&text[..end]);
    }
}

#[test]
fn launch_settings_shapes() {
    // synthetic
    let profiles = parse_launch_settings(
        "\u{feff}{ // c\n \"profiles\": { \"p\": { \"commandName\": \"Project\", \"launchBrowser\": true, \"environmentVariables\": { \"A\": \"1\", \"B\": 2, \"C\": true, \"D\": null }, \"applicationUrl\": \"http://a;https://b\", /* x */ }, }, }",
    )
    .unwrap();
    assert_eq!(profiles.len(), 1);
    let profile = &profiles[0];
    assert!(profile.launch_browser);
    assert_eq!(profile.application_urls(), vec!["http://a", "https://b"]);
    assert_eq!(
        profile.environment_variables[0],
        ("A".to_string(), "1".to_string())
    );
    assert_eq!(
        profile.environment_variables[1],
        ("B".to_string(), "2".to_string())
    );
    assert_eq!(
        profile.environment_variables[2],
        ("C".to_string(), "true".to_string())
    );
}

#[test]
fn launch_settings_garbage_is_an_error() {
    for text in [
        "",
        "[]",
        "42",
        "{",
        "{\"profiles\": 3}",
        "{\"profiles\": {\"a\": 3}}",
        "\u{feff}",
    ] {
        assert!(parse_launch_settings(text).is_err(), "{text:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// List and filter
// ---------------------------------------------------------------------------------------------

#[test]
fn list_parser_real_list_counts_and_rows() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    assert_eq!(tests.len(), 1144);
    assert_eq!(tests.iter().filter(|t| t.arguments.is_some()).count(), 420);
    assert!(tests.iter().all(|t| t.qualified));
}

#[test]
fn tree_theory_rows_group_under_one_method_with_row_labels() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let mut nodes = Vec::new();
    flatten(&tree, &mut nodes);
    let methods: Vec<&&TestNode> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .collect();
    let rows: usize = nodes.iter().filter(|n| n.kind == NodeKind::Row).count();
    assert!(rows >= 420, "rows {rows}");
    assert!(
        methods
            .iter()
            .all(|m| m.children.iter().all(|c| c.kind == NodeKind::Row))
    );
    assert!(methods.iter().any(|m| m.children.len() > 1));
}

#[test]
fn filter_selecting_nothing_and_everything() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    assert_eq!(
        build_filter(&tests, &tree, &vec![false; tests.len()], 30_000),
        None
    );
    let all = build_filter(&tests, &tree, &vec![true; tests.len()], 30_000).unwrap();
    assert!(all.filters.is_empty() && all.over_selected.is_empty());
}

#[test]
fn filter_single_real_method_is_short() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let index = tests.iter().position(|t| t.arguments.is_none()).unwrap();
    let mut selected = vec![false; tests.len()];
    selected[index] = true;
    let built = build_filter(&tests, &tree, &selected, 30_000).unwrap();
    assert_eq!(built.filters.len(), 1);
    assert!(built.filters[0].len() < 200, "{}", built.filters[0]);
    assert!(built.over_selected.is_empty());
}

#[test]
fn filter_wrong_length_selection_does_not_panic() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let _ = build_filter(&tests, &tree, &[true, false], 30_000);
    let _ = build_filter(&tests, &tree, &vec![true; tests.len() + 5], 30_000);
    let _ = build_filter(&tests, &tree, &vec![false; tests.len()], 0);
    let mut selected = vec![false; tests.len()];
    selected[3] = true;
    let _ = build_filter(&tests, &tree, &selected, 0);
    let _ = build_filter(&[], &[], &[], 10);
}

// ---------------------------------------------------------------------------------------------
// Scale
// ---------------------------------------------------------------------------------------------

fn big_list(classes: usize, methods: usize) -> String {
    let mut text = String::from(
        "Test run for /x/y.dll (.NETCoreApp,Version=v11.0)\nThe following Tests are available:\n",
    );
    for class in 0..classes {
        for method in 0..methods {
            text.push_str(&format!("    N{}.Sub.C{class}.M{method}\n", class % 7));
        }
    }
    text
}

#[test]
fn scale_fifty_thousand_tests_filter_with_scattered_selection_stays_fast() {
    // synthetic
    let tests = parse_list_tests(&big_list(500, 100)).unwrap();
    assert_eq!(tests.len(), 50_000);
    let tree = build_test_tree(&tests);
    let mut random = Lcg(7);
    let selected: Vec<bool> = (0..tests.len()).map(|_| random.below(2) == 0).collect();
    let started = std::time::Instant::now();
    let built = build_filter(&tests, &tree, &selected, 30_000).unwrap();
    let elapsed = started.elapsed();
    assert!(built.over_selected.is_empty());
    assert!(built.filters.iter().all(|f| f.len() <= 30_000 + 200));
    assert!(elapsed.as_secs() < 20, "debug build took {elapsed:?}");
}

#[test]
fn scale_one_class_with_fifty_thousand_methods_and_half_selected() {
    // synthetic
    let tests = parse_list_tests(&big_list(1, 50_000)).unwrap();
    let tree = build_test_tree(&tests);
    let selected: Vec<bool> = (0..tests.len()).map(|i| i % 2 == 0).collect();
    let started = std::time::Instant::now();
    let built = build_filter(&tests, &tree, &selected, 30_000).unwrap();
    assert!(built.over_selected.is_empty());
    assert!(built.filters.len() > 1);
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

// ---------------------------------------------------------------------------------------------
// Route matcher against ASP.NET Core's TemplateMatcher (reports/W0-round2-test/oracle, 5,704
// template/path pairs; the pairs below are the ones that differ and a client could plausibly hit)
// ---------------------------------------------------------------------------------------------

#[test]
fn route_matcher_basics_agree_with_aspnet() {
    for (template, path, expected) in [
        (
            "api/vendors/{vendorId:long}/documents",
            "/api/vendors/123/documents",
            true,
        ),
        (
            "api/vendors/{vendorId:long}/documents",
            "/api/vendors/abc/documents",
            false,
        ),
        (
            "api/vendors/{vendorId:long}/documents",
            "/API/Vendors/1/Documents/",
            true,
        ),
        ("{id:int}", "/2147483648", false),
        ("{id:int}", "/-2147483648", true),
        ("{id:long}", "/9223372036854775808", false),
        ("a/{b?}", "/a", true),
        ("a/{b?}", "/a/x", true),
        ("a/{b?}", "/a/x/y", false),
        ("files/{*path}", "/files/x/y/z", true),
        ("files/{*path}", "/files", true),
        ("{id:guid}", "/6f9619ff-8b86-d011-b42d-00c04fc964ff", true),
        ("{id:guid}", "/nope", false),
    ] {
        let parsed = RouteTemplate::parse(template).unwrap();
        assert_eq!(parsed.matches(path), expected, "{template} vs {path}");
    }
}

#[test]
fn endpoints_private_and_static_methods_are_not_actions() {
    // synthetic; ASP.NET Core's `MapControllers` does not register them (checked on net11.0)
    let source = "[Route(\"api\")]\npublic class PController : ControllerBase\n{\n    [HttpGet(\"priv\")] private int Hidden() => 1;\n    [HttpGet(\"stat\")] public static int Shared() => 1;\n    [HttpGet(\"ok\")] public int Visible() => 1;\n}\n";
    let actions: Vec<String> = extract_endpoints(source)
        .into_iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(actions, vec!["Visible".to_string()]);
}

#[test]
fn endpoints_accept_verbs_makes_one_endpoint_per_verb() {
    // synthetic; `MapControllers` registers GET and POST for it (checked on net11.0)
    let source = "[Route(\"api\")]\npublic class PController : ControllerBase\n{\n    [AcceptVerbs(\"GET\", \"POST\", Route = \"av\")] public int Both() => 1;\n}\n";
    let found: Vec<(String, String)> = extract_endpoints(source)
        .into_iter()
        .map(|e| (e.verb, e.route_template))
        .collect();
    assert_eq!(
        found,
        [
            ("GET".to_string(), "api/av".to_string()),
            ("POST".to_string(), "api/av".to_string())
        ]
    );
}

#[test]
fn route_optional_parameter_after_a_period_makes_the_period_optional() {
    // `a/{b}.{c?}` matches `/a/b` in ASP.NET Core
    let parsed = RouteTemplate::parse("a/{b}.{c?}").unwrap();
    assert!(parsed.matches("/a/b"));
    assert!(parsed.matches("/a/b.json"));
}

#[test]
fn route_constraint_on_a_catch_all_parameter_is_applied() {
    let parsed = RouteTemplate::parse("files/{*path:int}").unwrap();
    assert!(!parsed.matches("/files/x"));
    assert!(parsed.matches("/files/5"));
}

#[test]
fn route_guid_constraint_accepts_the_digits_only_form() {
    // `Guid.TryParse` accepts 32 digits
    let parsed = RouteTemplate::parse("{id:guid}").unwrap();
    assert!(parsed.matches("/6f9619ff8b86d011b42d00c04fc964ff"));
}

#[test]
fn route_decimal_constraint_rejects_exponents_and_nan() {
    // `NumberStyles.Number` has no exponent and no `NaN`
    let parsed = RouteTemplate::parse("{id:decimal}").unwrap();
    assert!(parsed.matches("/1.5"));
    assert!(!parsed.matches("/1e5"));
    assert!(!parsed.matches("/NaN"));
}

#[test]
fn route_templates_aspnet_rejects_are_parse_errors() {
    for template in ["{a}{b}", "a//b", "a/{*rest?}"] {
        assert!(RouteTemplate::parse(template).is_err(), "{template}");
    }
}

#[test]
#[ignore = "needs a TRX written by a real dotnet test run: set DOTNET_TRX_FILE"]
fn parse_a_fresh_trx_of_the_sovos_tests() {
    let path = std::env::var("DOTNET_TRX_FILE").expect("DOTNET_TRX_FILE must name a TRX file");
    let results = parse_trx(&fs::read_to_string(path).unwrap()).unwrap();
    assert!(!results.is_empty());
    for result in &results {
        assert_eq!(result.outcome, Outcome::Passed, "{}", result.test_name);
        assert!(result.test_name.contains("SovosHttpClientTimeoutTest"));
        assert!(result.duration < std::time::Duration::from_secs(60));
    }
}

fn collect_cs_files(directory: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(name.as_str(), ".git" | "bin" | "obj" | "node_modules") {
                collect_cs_files(&path, files);
            }
        } else if name.ends_with(".cs") {
            files.push(path);
        }
    }
}

#[test]
#[ignore = "reads the vs-core-api-net11 working tree: set VS_CORE_API_ROOT"]
fn real_repo_endpoints_are_the_routes_aspnet_registers() {
    let root = std::env::var("VS_CORE_API_ROOT")
        .expect("VS_CORE_API_ROOT must name the vs-core-api-net11 working tree");
    let mut files = Vec::new();
    collect_cs_files(std::path::Path::new(&root), &mut files);
    assert!(!files.is_empty(), "no .cs files under {root}");
    let mut found = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        for endpoint in extract_endpoints(&text) {
            found.push(format!(
                "{}\t{}\t{}",
                endpoint.verb, endpoint.route_template, endpoint.controller
            ));
        }
    }
    found.sort();
    let mut registered: Vec<String> = REAL_REPO_ROUTES.lines().map(str::to_string).collect();
    registered.sort();
    assert_eq!(found, registered);
}

// source: what ASP.NET Core registers (`EndpointDataSource` of the built assemblies) for the
// frozen test target, copied from zed-dotnet-plan/design/fixtures/W5/ground-truth.target-endpoints.tsv.
// Columns: verb, route, controller class, action, file, first body line (not comparable).
const TARGET_GROUND_TRUTH: &str = include_str!("../fixtures/endpoints.target.ground-truth.tsv");

fn collect_relative_files(
    root: &std::path::Path,
    directory: &std::path::Path,
    files: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_relative_files(root, &path, files);
        } else if let Ok(relative) = path.strip_prefix(root) {
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Counts `Http(Get|Post|Put|Delete|Patch|Head|Options)` followed by a character that cannot
/// continue an identifier, without a regex.
fn count_http_verb_attributes(text: &str) -> usize {
    let mut count = 0;
    for verb in ["Get", "Post", "Put", "Delete", "Patch", "Head", "Options"] {
        let needle = format!("Http{verb}");
        let mut from = 0;
        while let Some(found) = text[from..].find(&needle) {
            let end = from + found + needle.len();
            let continues = text[end..]
                .chars()
                .next()
                .is_some_and(|character| character.is_alphanumeric() || character == '_');
            let preceded = text[..from + found]
                .chars()
                .next_back()
                .is_some_and(|character| character.is_alphanumeric() || character == '_');
            if !continues && !preceded {
                count += 1;
            }
            from = end;
        }
    }
    count
}

#[test]
#[ignore = "reads a .NET working tree: set VS_CORE_API_ROOT"]
fn real_repo_index_reproduces_the_aspnet_endpoints() {
    let root = std::env::var("VS_CORE_API_ROOT")
        .expect("VS_CORE_API_ROOT must name a .NET working tree such as zed-dotnet-target");
    let root = std::path::Path::new(&root);
    let mut relative = Vec::new();
    collect_relative_files(root, root, &mut relative);
    relative.retain(|path| is_endpoint_source(path));
    assert!(
        !relative.is_empty(),
        "no .cs files under {}",
        root.display()
    );

    let mut scanned = Vec::new();
    let mut occurrences = 0;
    for path in &relative {
        let Ok(text) = fs::read_to_string(root.join(path)) else {
            continue;
        };
        occurrences += count_http_verb_attributes(&text);
        for endpoint in scan_source(&text) {
            scanned.push((
                endpoint.verb,
                endpoint.route_template.to_ascii_lowercase(),
                path.clone(),
                endpoint.action,
            ));
        }
    }
    scanned.sort();

    let mut registered: Vec<(String, String, String, String)> = TARGET_GROUND_TRUTH
        .lines()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            (
                fields[0].to_string(),
                fields[1].to_ascii_lowercase(),
                fields[4].to_string(),
                fields[3].to_string(),
            )
        })
        .collect();
    registered.sort();
    println!(
        "scanned {} endpoints in {} files, {} Http* attributes",
        scanned.len(),
        relative.len(),
        occurrences
    );
    assert_eq!(scanned.len(), 417);
    assert_eq!(scanned, registered);

    // One attribute more than the grep count: ServiceCategoriesController.cs
    // (VendorSmart.Core.Administration/Endpoints) has two class-level [Route] attributes, so its
    // one [HttpGet] is two endpoints, as ASP.NET registers it.
    assert_eq!(occurrences, 416);
    assert_eq!(scanned.len(), occurrences + 1);
}
