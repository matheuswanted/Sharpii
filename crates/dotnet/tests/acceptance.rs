//! Black-box checks of the public API of `dotnet`, one group per acceptance criterion of
//! `specs/W0-foundation.md`. Real inputs are the fixtures in `fixtures/`. The tests that read the
//! live `vs-core-api-net11` working tree (read only) are ignored by default; run them with
//! `VS_CORE_API_ROOT=<path> cargo test -p dotnet -- --ignored`. They fail with a message when the
//! variable is unset or the directory is not the repository.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use dotnet::*;

// One copy of the helpers, shared with the unit tests in `src`.
#[allow(dead_code)]
#[path = "../src/test_support.rs"]
mod test_support;
use test_support::msbuild_decode;

const VENDORSMART_SLNX: &str = include_str!("../fixtures/VendorSmart.Core.Api.slnx");
const GENERATED_SLN: &str = include_str!("../fixtures/Sample.generated.sln");
const SYNTHETIC_SLN: &str = include_str!("../fixtures/Sample.solutionitems.synthetic.sln");
const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
const SYNTHETIC_LIST: &str =
    include_str!("../fixtures/list-tests.synthetic-filter-project.stdout.txt");
const SOVOS_TRX: &str = include_str!("../fixtures/sovos-passed.trx");
const PHONE_TRX: &str = include_str!("../fixtures/phone-theory-passed.trx");
const FAILED_TRX: &str = include_str!("../fixtures/synthetic-failed.trx");
const LAUNCH_VENDOR_CORE_API: &str = include_str!("../fixtures/launchSettings.VendorCoreApi.json");
const LAUNCH_APP_HOST: &str = include_str!("../fixtures/launchSettings.AppHost.json");

fn target_root() -> PathBuf {
    let root = std::env::var("VS_CORE_API_ROOT")
        .expect("VS_CORE_API_ROOT must name the vs-core-api-net11 working tree");
    let root = PathBuf::from(root);
    assert!(
        root.join("VendorSmart.Core.Api.slnx").is_file(),
        "{} is not the vs-core-api-net11 working tree",
        root.display()
    );
    root
}

fn walk(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != ".git" && name != "node_modules" {
                walk(&path, files);
            }
        } else {
            files.push(path);
        }
    }
}

fn all_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort();
    files
}

/// Deterministic generator for the property and fuzz tests.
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

// ---------------------------------------------------------------------------------------------
// Criterion 1: solution discovery
// ---------------------------------------------------------------------------------------------

#[test]
fn ac1_discovery_sorts_by_name_and_keeps_duplicates_and_odd_names() {
    // synthetic
    let names = [
        "z.slnx",
        "My Solution.sln",
        "a.SLNX",
        "B.sln",
        "b.sln",
        "b.sln",
        "ünï.sln",
        "readme.md",
        "x.sln.bak",
        ".slnx",
        "sln",
        "",
        "a/b.sln",
        "a\\b.sln",
        "x.slnf",
    ];
    let found = find_solution_files(&names);
    assert_eq!(
        found,
        [
            "a.SLNX",
            "B.sln",
            "b.sln",
            "b.sln",
            "My Solution.sln",
            "z.slnx",
            "ünï.sln"
        ]
    );
}

// ---------------------------------------------------------------------------------------------
// Criteria 2 and 3: solutions
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "reads the vs-core-api-net11 working tree: set VS_CORE_API_ROOT"]
fn ac2_live_slnx_parses_and_every_project_exists_on_disk() {
    let root = target_root();
    let text = fs::read_to_string(root.join("VendorSmart.Core.Api.slnx")).unwrap();
    let solution = Solution::parse("VendorSmart.Core.Api.slnx", &text).unwrap();

    assert_eq!(solution.name, "VendorSmart.Core.Api");
    assert_eq!(solution.projects().len(), 19);
    for project in solution.projects() {
        assert!(
            root.join(&project.path).is_file(),
            "listed project missing on disk: {}",
            project.path
        );
        assert!(!project.path.contains('\\'));
    }
    // The fixture equals the live file, so the fixture-based tests assert on the real thing.
    assert_eq!(
        Solution::parse("VendorSmart.Core.Api.slnx", VENDORSMART_SLNX).unwrap(),
        solution
    );
}

fn folder_names(items: &[SolutionItem]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| match item {
            SolutionItem::Folder(folder) => Some(folder.name.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn ac2_slnx_edge_cases() {
    // synthetic: child elements of Project, comments, CDATA-free entities, namespace, folders
    // given by their name only, duplicate project names, empty Folder, deep implicit folders.
    let text = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
        <!-- a comment -->\n\
        <Solution xmlns=\"urn:x\">\n\
          <Configurations><Platform Name=\"Any CPU\"/></Configurations>\n\
          <Folder Name=\"/Src/\">\n\
            <Project Path=\"src\\a\\A.csproj\"><Build Solution=\"Debug|*\" Project=\"false\"/></Project>\n\
            <Project Path=\"src/b/A.csproj\" />\n\
            <File Path=\"src/readme.md\"/>\n\
          </Folder>\n\
          <Folder Name=\"/Empty/\"></Folder>\n\
          <Folder Name=\"/Empty/Inner/\"/>\n\
          <Project Path=\"./root/R.csproj\"/>\n\
        </Solution>";
    let solution = Solution::parse("dir/x.slnx", text).unwrap();
    assert_eq!(solution.name, "x");
    assert_eq!(solution.path, "dir/x.slnx");
    assert_eq!(folder_names(&solution.items), ["Src", "Empty"]);
    let paths: Vec<&str> = solution
        .projects()
        .iter()
        .map(|p| p.path.as_str())
        .collect();
    assert_eq!(paths, ["src/a/A.csproj", "src/b/A.csproj", "root/R.csproj"]);
    let SolutionItem::Folder(empty) = &solution.items[1] else {
        panic!("expected folder");
    };
    assert_eq!(folder_names(&empty.items), ["Inner"]);
}

#[test]
fn ac2_slnx_wrong_shapes_are_errors_with_messages() {
    for text in [
        "",
        "   ",
        "not xml",
        "<Solution",
        "<Solution><Project Path=\"a.csproj\"></Solution>",
        "<Solution/><Solution/>",
        "<Project Sdk=\"x\"/>",
        "<Solution><Folder/></Solution>",
    ] {
        let error = Solution::parse("x.slnx", text).expect_err(text);
        assert!(!error.to_string().is_empty());
    }
}

#[test]
fn ac3_sln_edge_cases() {
    // synthetic: tabs, mixed-case GUIDs between records and NestedProjects, two folders with the
    // same name but different GUIDs, files in nested folders.
    let folder = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
    let csharp = "{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}";
    let text = format!(
        "\u{feff}\nMicrosoft Visual Studio Solution File, Format Version 12.00\r\n\
        # Visual Studio Version 17\r\n\
        Project(\"{folder}\") = \"Dup\", \"Dup\", \"{{aaaaaaaa-0000-0000-0000-000000000001}}\"\r\n\
        \tProjectSection(SolutionItems) = preProject\r\n\
        \t\tdocs\\one.md = docs\\one.md\r\n\
        \tEndProjectSection\r\n\
        EndProject\r\n\
        Project(\"{folder}\") = \"Dup\", \"Dup\", \"{{AAAAAAAA-0000-0000-0000-000000000002}}\"\r\n\
        EndProject\r\n\
        Project(\"{csharp}\") = \"P\", \"p\\P.csproj\", \"{{AAAAAAAA-0000-0000-0000-000000000003}}\"\r\n\
        EndProject\r\n\
        Project(\"{folder}\") = \"Child\", \"Child\", \"{{AAAAAAAA-0000-0000-0000-000000000004}}\"\r\n\
        \tProjectSection(SolutionItems) = preProject\r\n\
        \t\t.editorconfig = .editorconfig\r\n\
        \tEndProjectSection\r\n\
        EndProject\r\n\
        Global\r\n\
        \tGlobalSection(NestedProjects) = preSolution\r\n\
        \t\t{{AAAAAAAA-0000-0000-0000-000000000003}} = {{AAAAAAAA-0000-0000-0000-000000000002}}\r\n\
        \t\t{{aaaaaaaa-0000-0000-0000-000000000004}} = {{AAAAAAAA-0000-0000-0000-000000000001}}\r\n\
        \tEndGlobalSection\r\n\
        EndGlobal\r\n"
    );
    let solution = Solution::parse("C:\\work\\Sample.sln", &text).unwrap();
    assert_eq!(solution.name, "Sample");
    assert_eq!(solution.items.len(), 2);
    let SolutionItem::Folder(first) = &solution.items[0] else {
        panic!("folder expected");
    };
    assert_eq!(first.name, "Dup");
    assert_eq!(first.items.len(), 2);
    assert!(matches!(&first.items[0], SolutionItem::Folder(child)
        if child.name == "Child" && child.items == [SolutionItem::File(SolutionFile { path: ".editorconfig".into() })]));
    assert!(matches!(&first.items[1], SolutionItem::File(file) if file.path == "docs/one.md"));
    let SolutionItem::Folder(second) = &solution.items[1] else {
        panic!("folder expected");
    };
    assert_eq!(
        second.items,
        [SolutionItem::Project(SolutionProject {
            name: "P".into(),
            path: "p/P.csproj".into()
        })]
    );
}

#[test]
fn ac3_sln_header_only_variants() {
    assert!(Solution::parse("a.sln", "").is_err());
    assert!(Solution::parse("a.sln", "\n\n  \n").is_err());
    assert!(Solution::parse("a.sln", "<Solution/>").is_err());
    assert!(
        Solution::parse(
            "a.sln",
            "Microsoft Visual Studio Solution File, Format Version 12.00"
        )
        .unwrap()
        .items
        .is_empty()
    );
}

#[test]
fn ac3_generated_and_synthetic_sln_project_names_match_the_files() {
    let generated = Solution::parse("Sample.sln", GENERATED_SLN).unwrap();
    let names: Vec<&str> = generated
        .projects()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, ["Lib.Core", "Lib With Space", "App.Tests", "Tool"]);
    let synthetic = Solution::parse("Sample.sln", SYNTHETIC_SLN).unwrap();
    assert!(synthetic.projects().len() >= 3);
}

#[test]
fn ac2_and_ac3_slnx_and_sln_of_the_same_solution_agree() {
    // `Sample.generated.sln` and its `dotnet sln migrate` output describe the same solution.
    let sln = Solution::parse("Sample.sln", GENERATED_SLN).unwrap();
    let slnx = Solution::parse(
        "Sample.slnx",
        include_str!("../fixtures/Sample.generated.migrated.slnx"),
    )
    .unwrap();
    assert_eq!(sln.items, slnx.items);
}

// ---------------------------------------------------------------------------------------------
// Criterion 4: csproj reader
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "reads the vs-core-api-net11 working tree: set VS_CORE_API_ROOT"]
fn ac4_every_live_csproj_parses() {
    let root = target_root();
    let mut count = 0;
    let mut test_projects = Vec::new();
    for file in all_files(&root) {
        let name = file.to_string_lossy();
        if !name.ends_with(".csproj") || name.contains("/bin/") || name.contains("/obj/") {
            continue;
        }
        let text = fs::read_to_string(&file).unwrap();
        let project = ProjectFile::parse(&text)
            .unwrap_or_else(|error| panic!("{}: {error:#}", file.display()));
        assert!(project.sdk.is_some(), "{} has no SDK", file.display());
        assert!(
            !project.target_frameworks.is_empty(),
            "{} has no target framework (Directory.Build.props?)",
            file.display()
        );
        if project.is_test_project {
            test_projects.push(file.file_stem().unwrap().to_string_lossy().into_owned());
        }
        count += 1;
    }
    assert_eq!(count, 20, "20 csproj files on disk, per PLAN.md");
    test_projects.sort();
    assert_eq!(
        test_projects,
        [
            "VendorSmart.Core.Api.IntegrationTest",
            "VendorSmart.Core.Api.UnitTest"
        ]
    );
}

#[test]
fn ac4_csproj_edge_cases() {
    // synthetic: conditional property groups, comments, entities, version as child, Reference
    // with HintPath, Sdk child element, a TargetFramework set twice, XML namespace.
    let text = r#"<?xml version="1.0" encoding="utf-8"?>
<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Sdk Name="Microsoft.NET.Sdk" />
  <!-- comment -->
  <PropertyGroup>
    <TargetFramework>net8.0</TargetFramework>
    <TargetFramework>net9.0</TargetFramework>
    <OutputType>Exe</OutputType>
    <Description>a &amp; b</Description>
  </PropertyGroup>
  <PropertyGroup Condition="'$(Configuration)'=='Debug'">
    <OutputType>Library</OutputType>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Foo" Version="1.2.3" />
    <PackageReference Include="Bar"><Version>4.5</Version></PackageReference>
    <PackageReference Include="Baz" VersionOverride="9.9" />
    <PackageReference Update="Qux" Version="1" />
    <Reference Include="X"><HintPath>..\x.dll</HintPath></Reference>
    <ProjectReference Include="..\Other\Other.csproj" />
    <Compile Include="a&amp;b.cs" Link="Links\a.cs" />
    <None Remove="x.json" />
  </ItemGroup>
</Project>"#;
    let project = ProjectFile::parse(text).unwrap();
    assert_eq!(project.sdk.as_deref(), Some("Microsoft.NET.Sdk"));
    assert_eq!(project.target_frameworks, ["net9.0"]);
    assert_eq!(project.output_type.as_deref(), Some("Exe"));
    assert_eq!(project.property("Description"), Some("a & b"));
    assert_eq!(
        project
            .package_references
            .iter()
            .map(|p| (p.name.as_str(), p.version.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("Foo", Some("1.2.3")),
            ("Bar", Some("4.5")),
            ("Baz", Some("9.9"))
        ]
    );
    assert_eq!(project.project_references, ["../Other/Other.csproj"]);
    assert_eq!(project.items.len(), 2);
    assert_eq!(project.items[0].specification, "a&b.cs");
    assert_eq!(project.items[0].link.as_deref(), Some("Links\\a.cs"));
    assert!(!project.is_test_project);
}

#[test]
fn ac4_csproj_malformed_inputs_are_errors() {
    for text in [
        "",
        "\u{feff}",
        "<Project",
        "<Project><PropertyGroup><A>1</PropertyGroup></Project>",
        "<Project/><Project/>",
        "<Solution/>",
        "<Project><ItemGroup><Compile Include=\"a\"",
    ] {
        assert!(ProjectFile::parse(text).is_err(), "{text:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Criterion 5: membership
// ---------------------------------------------------------------------------------------------

fn parse_project(text: &str) -> ProjectFile {
    ProjectFile::parse(text).unwrap()
}

#[test]
fn ac5_default_rules_on_a_plain_sdk_project() {
    // synthetic
    let project = parse_project(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#);
    let yes = [
        "Program.cs",
        "a/b/c.cs",
        "README.md",
        "Properties/launchSettings.json",
        "src/bin/Nested.cs",
        "src/obj/Nested.cs",
        "binary.cs",
        "Res.resx",
        "UPPER.CS",
        "dir.with.dots/x.cs",
        "noextension",
    ];
    let no = [
        "bin/Debug/x.cs",
        "obj/x.cs",
        "BIN/x.cs",
        ".git/config",
        ".vs/x.cs",
        "a/.hidden/x.cs",
        ".DS_Store",
        "a/.DS_Store",
        "App.csproj",
        "App.fsproj",
        "App.vbproj",
        "x.user",
        "x.sln",
        "x.slnx",
        "x.vssscc",
        "../x.cs",
        "/x.cs",
        "",
    ];
    for path in yes {
        assert!(project.includes(path, &[]), "should include {path}");
    }
    for path in no {
        assert!(!project.includes(path, &[]), "should exclude {path}");
    }
}

#[test]
fn ac5_nested_directories_exclude_files_case_insensitively_and_only_below() {
    // synthetic
    let project = parse_project(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#);
    let nested = vec!["Sub".to_string(), "a/b".to_string()];
    assert!(!project.includes("Sub/x.cs", &nested));
    assert!(!project.includes("sub/deep/x.cs", &nested));
    assert!(!project.includes("A/B/x.cs", &nested));
    assert!(project.includes("Submarine/x.cs", &nested));
    assert!(project.includes("a/x.cs", &nested));
    assert!(project.includes("Sub.cs", &nested));
}

#[test]
fn ac5_nested_project_directories_edge_cases() {
    // synthetic: project at the solution root, sibling prefix lookalikes, backslashes,
    // duplicates, deeper nesting
    assert_eq!(
        nested_project_directories(
            "App.csproj",
            &["App.csproj", "src\\X\\X.csproj", "Y/Y.csproj"]
        ),
        ["src/X", "Y"]
    );
    assert_eq!(
        nested_project_directories(
            "src/App/App.csproj",
            &[
                "src/App/App.csproj",
                "src/App2/B.csproj",
                "src/App/Sub/Deep/D.csproj",
                "src/App/Sub/Deep/E.csproj",
                "src/App/F.csproj"
            ]
        ),
        ["Sub/Deep"]
    );
    assert_eq!(
        nested_project_directories("a/A.csproj", &[]),
        Vec::<String>::new()
    );
}

#[test]
fn ac5_classic_project_has_only_explicit_items() {
    // synthetic
    let project = parse_project(
        r#"<Project ToolsVersion="15.0" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
          <ItemGroup><Compile Include="Program.cs"/><Compile Include="Sub\*.cs"/><None Include="app.config"/></ItemGroup>
        </Project>"#,
    );
    assert!(project.sdk.is_none());
    assert!(project.includes("Program.cs", &[]));
    assert!(project.includes("Sub/Any.cs", &[]));
    assert!(project.includes("app.config", &[]));
    assert!(!project.includes("Other.cs", &[]));
    assert!(!project.includes("Sub/deeper/Any.cs", &[]));
}

#[test]
fn ac5_conditional_items_are_ignored() {
    // synthetic: D8, cannot evaluate conditions
    let project = parse_project(
        r#"<Project Sdk="Microsoft.NET.Sdk">
          <ItemGroup Condition="'$(X)'=='1'"><Compile Remove="a.cs"/></ItemGroup>
          <ItemGroup><Compile Remove="b.cs" Condition="'$(X)'=='1'"/></ItemGroup>
          <ItemGroup><Compile Remove="c.cs"/></ItemGroup>
        </Project>"#,
    );
    assert!(project.items.iter().filter(|item| item.conditional).count() == 2);
    assert!(project.includes("a.cs", &[]));
    assert!(project.includes("b.cs", &[]));
    assert!(!project.includes("c.cs", &[]));
}

#[test]
fn ac5_glob_forms_through_include_and_remove() {
    // synthetic
    let project = parse_project(
        r#"<Project Sdk="Microsoft.NET.Sdk">
          <ItemGroup>
            <Compile Remove="Gen\**" />
            <Compile Remove="**\*.g.cs" />
            <None Remove="docs\?.md" />
            <None Remove="Templates\*.html;Other\*.txt" />
            <Content Include="Pages\**\*.cshtml" Exclude="Pages\Skip\**" />
          </ItemGroup>
        </Project>"#,
    );
    assert!(!project.includes("Gen/x/y.cs", &[]));
    assert!(!project.includes("a/b/Thing.g.cs", &[]));
    assert!(project.includes("a/Thing.cs", &[]));
    assert!(!project.includes("docs/a.md", &[]));
    assert!(project.includes("docs/ab.md", &[]));
    assert!(!project.includes("Templates/x.html", &[]));
    assert!(!project.includes("Other/y.txt", &[]));
    assert!(project.includes("Templates/sub/x.html", &[]));
    // default `None` set holds the cshtml, and the Content item is a second way to hold it
    assert!(project.includes("Pages/a/b.cshtml", &[]));
    assert!(project.includes("Pages/Skip/b.cshtml", &[]));
}

#[test]
fn ac5_pathological_glob_and_long_path_stay_fast() {
    // synthetic
    let project = parse_project(
        r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><Compile Remove="*a*a*a*a*a*a*a*a*b" /><None Remove="**\**\**\**\**\*x*y*z" /></ItemGroup></Project>"#,
    );
    let long_name = format!("{}.cs", "a".repeat(20_000));
    assert!(project.includes(&long_name, &[]));
    let deep = format!("{}z.txt", "d/".repeat(5_000));
    assert!(project.includes(&deep, &[]));
}

// ---------------------------------------------------------------------------------------------
// Criterion 6: launchSettings.json
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "reads the vs-core-api-net11 working tree: set VS_CORE_API_ROOT"]
fn ac6_live_launch_settings_equal_the_fixtures_and_parse() {
    let root = target_root();
    for (relative, fixture) in [
        (
            "VendorCoreApi/Properties/launchSettings.json",
            LAUNCH_VENDOR_CORE_API,
        ),
        (
            "VendorSmart.Core.Api.AppHost/Properties/launchSettings.json",
            LAUNCH_APP_HOST,
        ),
    ] {
        let live = fs::read_to_string(root.join(relative)).unwrap();
        let profiles = parse_launch_settings(&live).unwrap();
        assert!(!profiles.is_empty());
        assert_eq!(profiles, parse_launch_settings(fixture).unwrap());
    }
    let profiles = parse_launch_settings(LAUNCH_APP_HOST).unwrap();
    assert_eq!(
        profiles[0].application_urls(),
        ["https://localhost:17162", "http://localhost:15299"]
    );
    let single = &parse_launch_settings(LAUNCH_VENDOR_CORE_API).unwrap()[0];
    assert_eq!(single.application_urls(), ["http://localhost:5000"]);
    assert!(single.launch_browser);
}

#[test]
fn ac6_launch_settings_edge_cases() {
    // synthetic: `//` inside a string is not a comment, escapes, launchBrowser as a string,
    // application URLs with spaces and empty entries, duplicate keys.
    let text = r#"{
      // header comment
      "profiles": {
        "web": {
          "commandName": "Project",
          "applicationUrl": " http://a//b ; ;https://c ",
          "launchBrowser": "true",
          "launchUrl": "swagger/index.html#x",
          "commandLineArgs": "--urls \"http://x\" \u00e9",
          "workingDirectory": "C:\\work",
          "environmentVariables": { "A": "1", /* c */ "B": 2.5, "C": [1], "D": { "x": 1 }, },
        } /* trailing */,
        "empty": {},
      },
    }"#;
    let profiles = parse_launch_settings(text).unwrap();
    assert_eq!(profiles.len(), 2);
    let web = &profiles[0];
    assert_eq!(web.application_urls(), ["http://a//b", "https://c"]);
    assert!(!web.launch_browser, "a string is not a boolean");
    assert_eq!(web.launch_url.as_deref(), Some("swagger/index.html#x"));
    assert_eq!(
        web.command_line_args.as_deref(),
        Some("--urls \"http://x\" é")
    );
    assert_eq!(web.working_directory.as_deref(), Some("C:\\work"));
    assert_eq!(
        web.environment_variables,
        [
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2.5".to_string())
        ]
    );
    assert_eq!(profiles[1].name, "empty");
    assert!(profiles[1].environment_variables.is_empty());
}

#[test]
fn ac6_launch_settings_wrong_shapes() {
    for text in [
        "",
        "   ",
        "null",
        "5",
        "[]",
        "\"x\"",
        "{",
        "{\"profiles\": 3}",
        "{\"profiles\": {\"a\": null}}",
    ] {
        assert!(parse_launch_settings(text).is_err(), "{text:?}");
    }
    assert!(parse_launch_settings("{}").unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Criterion 7: test list and tree
// ---------------------------------------------------------------------------------------------

fn flatten<'a>(nodes: &'a [TestNode], out: &mut Vec<&'a TestNode>) {
    for node in nodes {
        out.push(node);
        flatten(&node.children, out);
    }
}

#[test]
fn ac7_tree_over_the_real_list_is_a_partition_and_orders_children() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    assert_eq!(tests.len(), 1144);
    let tree = build_test_tree(&tests);

    let mut seen = vec![0usize; tests.len()];
    for node in &tree {
        for index in &node.test_indices {
            seen[*index] += 1;
        }
    }
    assert!(seen.iter().all(|count| *count == 1));

    let mut nodes = Vec::new();
    flatten(&tree, &mut nodes);
    for node in &nodes {
        match node.kind {
            NodeKind::Row => {
                assert_eq!(node.test_indices.len(), 1);
                assert!(node.children.is_empty());
                assert_eq!(
                    node.qualified_name,
                    tests[node.test_indices[0]].display_name
                );
            }
            NodeKind::Method => {
                // children are only rows
                assert!(
                    node.children
                        .iter()
                        .all(|child| child.kind == NodeKind::Row)
                );
                assert_eq!(node.test_indices.len(), node.children.len().max(1));
            }
            NodeKind::Class => {
                assert!(
                    node.children
                        .iter()
                        .all(|child| child.kind == NodeKind::Method)
                );
                assert!(!node.children.is_empty());
            }
            NodeKind::Namespace => {
                assert!(!node.children.is_empty());
                // namespace children: namespaces first, then classes
                let kinds: Vec<NodeKind> = node.children.iter().map(|c| c.kind).collect();
                let first_class = kinds.iter().position(|kind| *kind == NodeKind::Class);
                if let Some(first_class) = first_class {
                    assert!(
                        kinds[first_class..]
                            .iter()
                            .all(|kind| *kind == NodeKind::Class)
                    );
                }
                // collapse rule: a namespace with exactly one child never has a namespace child
                if node.children.len() == 1 {
                    assert_ne!(node.children[0].kind, NodeKind::Namespace, "{}", node.label);
                }
                // case-insensitive order within each group
                let namespaces: Vec<String> = node
                    .children
                    .iter()
                    .filter(|c| c.kind == NodeKind::Namespace)
                    .map(|c| c.label.to_ascii_lowercase())
                    .collect();
                assert!(namespaces.windows(2).all(|pair| pair[0] <= pair[1]));
            }
        }
    }
}

#[test]
fn ac7_list_parser_odd_outputs() {
    // synthetic
    assert!(parse_list_tests("").is_err());
    assert!(
        parse_list_tests("The following Tests are available:\n")
            .unwrap()
            .is_empty()
    );
    let tabbed =
        "The following Tests are available:\n\tA.B.C.M\n  A.B.C.N\n     A.B.C.O\n    A.B.C.P\n";
    let tests = parse_list_tests(tabbed).unwrap();
    // a line with more than four spaces is a test whose `DisplayName` starts with a space
    // (the real list prints `     leading space` for `DisplayName = " leading space"`)
    let names: Vec<&str> = tests
        .iter()
        .map(|test| test.display_name.as_str())
        .collect();
    assert_eq!(names, [" A.B.C.O", "A.B.C.P"], "{tests:?}");
    // a name whose arguments contain a `(` and a dot but no whitespace before the first `(`
    let tests = parse_list_tests(
        "The following Tests are available:\n    N.C.M(a: typeof(System.X), b: \"(\")\n    N.C.M(a: 1)\n",
    )
    .unwrap();
    assert_eq!(tests[0].method, "M");
    assert_eq!(
        tests[0].arguments.as_deref(),
        Some("a: typeof(System.X), b: \"(\"")
    );
    let tree = build_test_tree(&tests);
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0].label, "N");
}

#[test]
fn ac7_tree_namespace_and_class_with_the_same_name() {
    // synthetic: class `B` in namespace `X` and namespace `X.B` with class `C`: both are called
    // `X.B`, one is a class and one a namespace.
    let tests = parse_list_tests(
        "The following Tests are available:\n    X.B.M\n    X.B.C.N\n    X.B.C.O\n",
    )
    .unwrap();
    let tree = build_test_tree(&tests);
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0].kind, NodeKind::Namespace);
    assert_eq!(tree[0].label, "X");
    let kinds: Vec<(NodeKind, &str)> = tree[0]
        .children
        .iter()
        .map(|c| (c.kind, c.qualified_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [(NodeKind::Namespace, "X.B"), (NodeKind::Class, "X.B")]
    );
}

#[test]
fn ac7_tree_of_a_large_list_builds() {
    // synthetic: 60,000 tests in 600 classes of 30 namespaces
    let mut text = String::from("The following Tests are available:\n");
    for index in 0..60_000 {
        text.push_str(&format!(
            "    Root.Ns{}.Sub{}.Class{}.Method{}\n",
            index % 30,
            index % 7,
            index % 600,
            index
        ));
    }
    let tests = parse_list_tests(&text).unwrap();
    assert_eq!(tests.len(), 60_000);
    let tree = build_test_tree(&tests);
    assert_eq!(
        tree.iter().map(|n| n.test_indices.len()).sum::<usize>(),
        60_000
    );
}

// ---------------------------------------------------------------------------------------------
// Criterion 8: TRX
// ---------------------------------------------------------------------------------------------

#[test]
fn ac8_real_trx_files_match_the_run_they_came_from() {
    let sovos = parse_trx(SOVOS_TRX).unwrap();
    assert_eq!(sovos.len(), 6);
    assert!(sovos.iter().all(|result| result.outcome == Outcome::Passed));
    assert!(sovos.iter().all(|result| result.duration.as_nanos() > 0));
    let phone = parse_trx(PHONE_TRX).unwrap();
    assert_eq!(phone.len(), 13);
    let listed: BTreeSet<String> = parse_list_tests(UNIT_TEST_LIST)
        .unwrap()
        .into_iter()
        .map(|test| test.display_name)
        .collect();
    for result in sovos.iter().chain(&phone) {
        assert!(listed.contains(&result.test_name), "{}", result.test_name);
    }
}

#[test]
fn ac8_failed_trx_sections_do_not_bleed_into_each_other() {
    let results = parse_trx(FAILED_TRX).unwrap();
    let by_name = |suffix: &str| {
        results
            .iter()
            .find(|result| result.test_name.ends_with(suffix))
            .unwrap_or_else(|| panic!("no result ending {suffix}"))
    };
    let failed = by_name("FailsWithMessageAndStack");
    assert_eq!(failed.outcome, Outcome::Failed);
    assert!(
        failed
            .message
            .as_deref()
            .unwrap()
            .starts_with("Assert.Equal() Failure")
    );
    assert!(
        failed
            .stack_trace
            .as_deref()
            .unwrap()
            .contains("FailsWithMessageAndStack")
    );
    assert!(!failed.message.as_deref().unwrap().contains("   at "));
    let passes = by_name("Passes");
    assert_eq!(passes.outcome, Outcome::Passed);
    assert!(passes.message.is_none() && passes.stack_trace.is_none() && passes.stdout.is_none());
    let skipped = by_name("IsSkipped");
    assert_eq!(skipped.outcome, Outcome::Skipped);
    assert_eq!(skipped.message.as_deref(), Some("skipped on purpose"));
}

#[test]
fn ac8_trx_edge_cases() {
    // synthetic: prefixed namespace, stderr, empty elements, StdOut after ErrorInfo and before it,
    // a nested UnitTestResult-like element in InnerResults, entities and a character reference.
    let text = r#"<?xml version="1.0"?>
<t:TestRun xmlns:t="http://microsoft.com/schemas/VisualStudio/TeamTest/2010">
  <t:Results>
    <t:UnitTestResult testName="A.B.C.One" outcome="Failed" duration="00:00:01.5">
      <t:Output>
        <t:StdOut>before &#x3C;tag&#62;</t:StdOut>
        <t:StdErr>err &amp; more</t:StdErr>
        <t:ErrorInfo><t:Message/><t:StackTrace>  at X</t:StackTrace></t:ErrorInfo>
      </t:Output>
    </t:UnitTestResult>
    <t:UnitTestResult testName="A.B.C.Two" outcome="Timeout"/>
    <t:UnitTestResult testName="A.B.C.Three" outcome="Inconclusive" duration="00:00:00"></t:UnitTestResult>
  </t:Results>
  <t:ResultSummary><t:Output><t:StdOut>run level</t:StdOut></t:Output></t:ResultSummary>
</t:TestRun>"#;
    let results = parse_trx(text).unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].stdout.as_deref(), Some("before <tag>"));
    assert_eq!(results[0].stderr.as_deref(), Some("err & more"));
    assert_eq!(results[0].stack_trace.as_deref(), Some("  at X"));
    assert_eq!(results[0].duration, std::time::Duration::from_millis(1500));
    assert_eq!(results[1].outcome, Outcome::Failed);
    assert_eq!(results[2].outcome, Outcome::Other("Inconclusive".into()));
    assert!(
        results
            .iter()
            .all(|result| result.stdout.as_deref() != Some("run level"))
    );
}

#[test]
fn ac8_trx_large_run() {
    // synthetic: 20,000 results
    let mut text = String::from("<TestRun><Results>");
    for index in 0..20_000 {
        text.push_str(&format!(
            "<UnitTestResult testName=\"N.C.M{index}\" outcome=\"Passed\" duration=\"00:00:00.0010000\"/>"
        ));
    }
    text.push_str("</Results></TestRun>");
    assert_eq!(parse_trx(&text).unwrap().len(), 20_000);
}

// ---------------------------------------------------------------------------------------------
// Criterion 9: filter builder, validated against an independent model of VSTest
// ---------------------------------------------------------------------------------------------

/// One parsed term of a VSTest filter: (property, operator, value), `\` escapes the next char.
fn parse_vstest_filter(filter: &str) -> Vec<(String, char, String)> {
    let filter = msbuild_decode(filter);
    let mut terms = Vec::new();
    let mut property = String::new();
    let mut operator = None;
    let mut value = String::new();
    let mut characters = filter.chars();
    let mut finish = |property: &mut String, operator: &mut Option<char>, value: &mut String| {
        terms.push((
            std::mem::take(property),
            operator.take().expect("term without operator"),
            std::mem::take(value),
        ));
    };
    while let Some(character) = characters.next() {
        match character {
            '\\' => value.push(characters.next().expect("dangling backslash")),
            '|' => finish(&mut property, &mut operator, &mut value),
            '=' | '~' if operator.is_none() => {
                operator = Some(character);
                property = std::mem::take(&mut value);
            }
            other => value.push(other),
        }
    }
    finish(&mut property, &mut operator, &mut value);
    terms
}

/// The set of test indices a VSTest run with these filters would execute. VSTest compares
/// case-insensitively (`~` is `IndexOf(..., OrdinalIgnoreCase)`, checked on this machine against
/// the real UnitTest project with a lower-cased filter).
fn simulate_vstest(
    filters: &[String],
    tests: &[ListedTest],
    real_name: &dyn Fn(&ListedTest) -> String,
) -> BTreeSet<usize> {
    let mut matched = BTreeSet::new();
    for filter in filters {
        for (property, operator, value) in parse_vstest_filter(filter) {
            let value = value.to_lowercase();
            for (index, test) in tests.iter().enumerate() {
                let subject = match property.as_str() {
                    "FullyQualifiedName" => real_name(test).to_lowercase(),
                    "DisplayName" => test.display_name.to_lowercase(),
                    other => panic!("unknown property {other}"),
                };
                let hit = if operator == '=' {
                    subject == value
                } else {
                    subject.contains(&value)
                };
                if hit {
                    matched.insert(index);
                }
            }
        }
    }
    matched
}

fn real_name_of_qualified(test: &ListedTest) -> String {
    test.fully_qualified_name()
        .unwrap_or_else(|| panic!("unqualified test {}", test.display_name))
}

fn random_selection(tree: &[TestNode], tests_len: usize, random: &mut Lcg) -> Vec<bool> {
    let mut nodes = Vec::new();
    flatten(tree, &mut nodes);
    let mut selected = vec![false; tests_len];
    for _ in 0..=random.below(6) {
        let node = nodes[random.below(nodes.len())];
        for index in &node.test_indices {
            selected[*index] = true;
        }
    }
    selected
}

#[test]
fn ac9_real_list_filters_select_exactly_the_selection_under_case_insensitive_vstest() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let mut random = Lcg(20261118);
    let mut checked = 0;
    let mut with_over_selection = 0;
    // The real list has theory rows whose display names differ only by case
    // (`to: "vendor@acme.com"` and `to: "Vendor@Acme.com"`): selecting one of them runs both, and
    // the builder must report the other one in `over_selected`.
    let lowercase_names: Vec<String> = tests
        .iter()
        .map(|t| t.display_name.to_lowercase())
        .collect();
    let has_case_twin = |index: usize| {
        lowercase_names
            .iter()
            .enumerate()
            .any(|(other, name)| other != index && *name == lowercase_names[index])
    };
    for round in 0..400 {
        let selected = random_selection(&tree, tests.len(), &mut random);
        let max_length = if round % 2 == 0 { 30_000 } else { 400 };
        let Some(built) = build_filter(&tests, &tree, &selected, max_length) else {
            assert!(selected.iter().all(|s| !s));
            continue;
        };
        let expected: BTreeSet<usize> = (0..tests.len()).filter(|i| selected[*i]).collect();
        if built.filters.is_empty() {
            assert_eq!(expected.len(), tests.len());
            continue;
        }
        let reported: BTreeSet<usize> = built.over_selected.iter().copied().collect();
        let run = simulate_vstest(&built.filters, &tests, &real_name_of_qualified);
        assert_eq!(
            run,
            expected
                .union(&reported)
                .copied()
                .collect::<BTreeSet<usize>>(),
            "round {round}: {:?}",
            built.filters
        );
        if !reported.is_empty() {
            with_over_selection += 1;
            assert!(
                (0..tests.len()).any(|index| selected[index] && has_case_twin(index)),
                "round {round}: over-selection without a selected case twin"
            );
        }
        for filter in &built.filters {
            assert!(
                filter.len() <= max_length || !filter.contains('|'),
                "round {round}"
            );
        }
        checked += 1;
    }
    assert!(checked > 300, "checked {checked}");
    println!("{with_over_selection} of {checked} selections reported a case twin");
}

// `DisplayName=` equality is case-insensitive in VSTest (checked with the real dotnet), so
// selecting one of two theory rows that differ only by case also runs the other one, and
// `over_selected` says so. The pair is in the real UnitTest project.
#[test]
fn row_filter_reports_the_case_twin_because_vstest_compares_case_insensitively() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let index = tests
        .iter()
        .position(|t| {
            t.display_name
                .ends_with("ForWhatTheSendPathDelivers(to: \"vendor@acme.com\")")
        })
        .unwrap();
    let mut selected = vec![false; tests.len()];
    selected[index] = true;
    let built = build_filter(&tests, &tree, &selected, 30_000).unwrap();
    let run = simulate_vstest(&built.filters, &tests, &real_name_of_qualified);
    let extra: BTreeSet<usize> = run.difference(&BTreeSet::from([index])).copied().collect();
    let reported: BTreeSet<usize> = built.over_selected.iter().copied().collect();
    assert!(
        extra.is_subset(&reported),
        "unreported extra tests {extra:?} for {:?}",
        built.filters
    );
    assert!(
        !extra.is_empty(),
        "the real list holds the case twin of this row"
    );
}

#[test]
fn ac9_synthetic_list_filters_never_leak_unselected_tests() {
    // The three unqualified tests of the synthetic project have these real names (EdgeTests.cs).
    let tests = parse_list_tests(SYNTHETIC_LIST).unwrap();
    let tree = build_test_tree(&tests);
    let real = |test: &ListedTest| -> String {
        match test.display_name.as_str() {
            "A readable name (with parens)" => "Synthetic.Edge.Named.HasDisplayName".to_string(),
            name if name.starts_with("Readable theory(") => {
                "Synthetic.Edge.Named.ThemedTheory".to_string()
            }
            _ => real_name_of_qualified(test),
        }
    };
    let mut random = Lcg(7);
    for round in 0..600 {
        let selected = random_selection(&tree, tests.len(), &mut random);
        let Some(built) = build_filter(&tests, &tree, &selected, 30_000) else {
            continue;
        };
        if built.filters.is_empty() {
            continue;
        }
        let run = simulate_vstest(&built.filters, &tests, &real);
        let selected_set: BTreeSet<usize> = (0..tests.len()).filter(|i| selected[*i]).collect();
        let extra: BTreeSet<usize> = run.difference(&selected_set).copied().collect();
        let reported: BTreeSet<usize> = built.over_selected.iter().copied().collect();
        assert!(
            selected_set.is_subset(&run),
            "round {round}: lost a test: {:?}",
            built.filters
        );
        assert!(
            extra.is_subset(&reported),
            "round {round}: unreported extra {:?}: {:?}",
            extra,
            built.filters
        );
    }
}

#[test]
fn ac9_filter_argument_edge_cases() {
    let tests = parse_list_tests(UNIT_TEST_LIST).unwrap();
    let tree = build_test_tree(&tests);
    assert!(build_filter(&tests, &tree, &vec![false; tests.len()], 100).is_none());
    assert_eq!(
        build_filter(&tests, &tree, &vec![true; tests.len()], 100)
            .unwrap()
            .filters,
        Vec::<String>::new()
    );
    // `selected` shorter than the list: missing entries count as not selected
    let built = build_filter(&tests, &tree, &[true], 30_000).unwrap();
    assert_eq!(built.filters.len(), 1);
    // empty inputs
    assert!(build_filter(&[], &[], &[], 10).is_none());
    // max length zero: every term gets its own filter
    let mut selected = vec![false; tests.len()];
    selected[0] = true;
    selected[500] = true;
    let built = build_filter(&tests, &tree, &selected, 0).unwrap();
    assert!(built.filters.len() >= 2 && built.filters.iter().all(|f| !f.contains('|')));
}

#[test]
fn ac9_escaping_round_trips_through_the_model() {
    for value in [
        "plain",
        "a(b)c",
        "x & y | z",
        "k=v!w~x",
        "back\\slash",
        "q\"uote",
        "()&|=!~\\\"",
        "é ü 日本",
    ] {
        let escaped = escape_filter_value(value);
        let parsed = parse_vstest_filter(&format!("DisplayName={escaped}"));
        assert_eq!(
            parsed,
            [("DisplayName".to_string(), '=', value.to_string())]
        );
    }
}

#[test]
fn ac9_selecting_a_class_that_shares_its_name_with_a_namespace_does_not_leak() {
    // synthetic: class `X.B` (test `X.B.M`) and namespace `X.B` (class `C`); the term
    // `FullyQualifiedName~X.B.` for the class would also run `X.B.C.N`.
    let tests = parse_list_tests(
        "The following Tests are available:\n    X.B.M\n    X.B.C.N\n    X.B.C.O\n",
    )
    .unwrap();
    let tree = build_test_tree(&tests);
    let selected = [true, false, false];
    let built = build_filter(&tests, &tree, &selected, 30_000).unwrap();
    let run = simulate_vstest(&built.filters, &tests, &real_name_of_qualified);
    assert_eq!(run, BTreeSet::from([0]), "{:?}", built.filters);
}

// The leak guard compares case-insensitively, like VSTest.
#[test]
fn filter_guard_is_case_insensitive() {
    // synthetic: classes that differ only by case
    let tests =
        parse_list_tests("The following Tests are available:\n    A.Foo.M\n    A.foo.M\n").unwrap();
    let tree = build_test_tree(&tests);
    let built = build_filter(&tests, &tree, &[true, false], 30_000).unwrap();
    // VSTest cannot tell `A.Foo.M` from `A.foo.M`, so the second test runs too; what the builder
    // owes the caller is to say so.
    let run = simulate_vstest(&built.filters, &tests, &real_name_of_qualified);
    assert_eq!(run, BTreeSet::from([0, 1]), "filter {:?}", built.filters);
    assert_eq!(built.over_selected, [1]);
}

// ---------------------------------------------------------------------------------------------
// Criterion 10: endpoints and route matcher
// ---------------------------------------------------------------------------------------------

fn endpoints_of(source: &str) -> Vec<(String, String, String, u32)> {
    extract_endpoints(source)
        .into_iter()
        .map(|e| (e.verb, e.route_template, e.action, e.line))
        .collect()
}

#[test]
#[ignore = "reads the vs-core-api-net11 working tree: set VS_CORE_API_ROOT"]
fn ac10_live_repo_every_file_matches_an_independent_naive_count() {
    let root = target_root();
    let mut files_with_endpoints = 0;
    let mut total = 0;
    let mut naive_total = 0;
    for file in all_files(&root) {
        let name = file.to_string_lossy();
        if !name.ends_with(".cs") || name.contains("/bin/") || name.contains("/obj/") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let found = extract_endpoints(&text);
        // naive: occurrences of the five verbs as attributes on a line that is not a comment
        let naive = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .map(|line| {
                [
                    "[HttpGet",
                    "[HttpPost",
                    "[HttpPut",
                    "[HttpDelete",
                    "[HttpPatch",
                ]
                .iter()
                .map(|needle| line.matches(needle).count())
                .sum::<usize>()
            })
            .sum::<usize>();
        if !found.is_empty() {
            files_with_endpoints += 1;
        }
        total += found.len();
        naive_total += naive;
        let two_class_routes =
            text.matches("[Route(\"").count() >= 2 && text.contains("ServiceCategoriesController");
        if !two_class_routes {
            assert_eq!(
                found.len(),
                naive,
                "{}: endpoints vs naive attribute count",
                file.display()
            );
        }
        for endpoint in &found {
            assert!(!endpoint.unresolved, "{}", file.display());
            assert!(endpoint.line >= 1 && (endpoint.line as usize) <= text.lines().count() + 1);
            let route = RouteTemplate::parse(&endpoint.route_template)
                .unwrap_or_else(|error| panic!("{}: {error:#}", endpoint.route_template));
            assert!(
                route.matches(&route.sample_url()),
                "{} does not match its sample {}",
                endpoint.route_template,
                route.sample_url()
            );
            // the reported line really holds the action name
            let line_text = text
                .lines()
                .nth(endpoint.line as usize - 1)
                .unwrap_or_default();
            assert!(
                line_text.contains(&endpoint.action),
                "{}:{}",
                file.display(),
                endpoint.line
            );
        }
    }
    assert_eq!(files_with_endpoints, 118);
    assert_eq!(total, 417);
    assert_eq!(naive_total, 416);
}

#[test]
fn ac10_spec_example_and_route_template_edges() {
    let template = RouteTemplate::parse("api/vendors/{vendorId:long}/documents").unwrap();
    assert!(template.matches("/api/vendors/123/documents"));
    assert!(template.matches("api/vendors/123/documents/"));
    assert!(template.matches("/api/vendors/-5/documents?x=1#f"));
    assert!(!template.matches("/api/vendors/abc/documents"));
    assert!(!template.matches("/api/vendors/123"));
    assert!(!template.matches("/api/vendors//documents"));
    assert!(!template.matches(""));
}

// A template written with a trailing slash matches the path without it.
#[test]
fn route_template_with_trailing_slash_matches() {
    let with_slash = RouteTemplate::parse("api/vendors/").unwrap();
    assert!(with_slash.matches("/api/vendors"));
}

#[test]
fn ac10_route_template_parse_never_panics_on_garbage() {
    let mut random = Lcg(99);
    let alphabet: Vec<char> = "ab/{}()*?:=~\\^$.-_é 0".chars().collect();
    for _ in 0..20_000 {
        let length = random.below(24);
        let text: String = (0..length)
            .map(|_| alphabet[random.below(alphabet.len())])
            .collect();
        if let Ok(template) = RouteTemplate::parse(&text) {
            let _ = template.sample_url();
            for url in ["", "/", "/a", "/a/b/c", "/é/ü", &text] {
                let _ = template.matches(url);
            }
        }
    }
}

#[test]
fn ac10_attribute_forms() {
    // synthetic
    let source = r#"
using Microsoft.AspNetCore.Mvc;

namespace Demo
{
    [ApiController]
    [Microsoft.AspNetCore.Mvc.RouteAttribute("api/[controller]")]
    public sealed class WidgetsController(IDep dep) : ControllerBase
    {
        public int Count { get; set; }

        [HttpGetAttribute("{id:int}")]
        public async Task<ActionResult<List<Foo>>> Get(int id) => Ok();

        // a generic method is no action in ASP.NET
        [HttpPost, Route("[action]/now")]
        [ProducesResponseType(200)]
        public IActionResult Create<T>(T value) where T : class { return Ok(); }

        [HttpGet("")]
        public IActionResult Root() { return Ok(); }

        [HttpPut(template: "t/{x}")]
        [return: Description("x")]
        public (int a, int b) Tuple() { return (1, 2); }

        [HttpDelete("a"), HttpDelete("b")]
        public void Multi() { }

        [HttpGet("{id}", Name = "ByName", Order = 2)]
        public IActionResult Named(int id) => Ok();

        [HttpHead]
        public IActionResult Silent() => Ok();

        [NonAction]
        [HttpGet("hidden")]
        public IActionResult Hidden() => Ok();

        private int helper([HttpGet("x")] int p) { return p; }
    }

    public class NotAController { [HttpGet("nope")] public void X() { } }
}
"#;
    let found = endpoints_of(source);
    let expected: Vec<(&str, &str, &str)> = vec![
        ("GET", "api/Widgets/{id:int}", "Get"),
        ("GET", "api/Widgets", "Root"),
        ("PUT", "api/Widgets/t/{x}", "Tuple"),
        ("DELETE", "api/Widgets/a", "Multi"),
        ("DELETE", "api/Widgets/b", "Multi"),
        ("GET", "api/Widgets/{id}", "Named"),
        ("HEAD", "api/Widgets", "Silent"),
        ("GET", "nope", "X"),
    ];
    let got: Vec<(&str, &str, &str)> = found
        .iter()
        .map(|(v, r, a, _)| (v.as_str(), r.as_str(), a.as_str()))
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn ac10_line_numbers_survive_multiline_strings_crlf_and_raw_strings() {
    // synthetic: the action's line is where its name is, whatever came before
    let source = "class AController {\r\n\
        const string A = @\"line1\r\nline2\r\nline3\";\r\n\
        const string B = \"\"\"\r\n raw\r\n raw \"quoted\" \r\n\"\"\";\r\n\
        /* block\r\n comment */\r\n\
        [HttpGet(\"x\")]\r\n\
        public void Target() { }\r\n}\r\n";
    let found = endpoints_of(source);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].3, 12);
    assert_eq!(
        source.lines().nth(11).unwrap().trim(),
        "public void Target() { }"
    );
}

// an interpolated string with holes is not a plain string literal (design D6).
#[test]
fn interpolated_route_argument_is_unresolved() {
    let source =
        "class AController { [HttpGet($\"api/{Constants.Version}/x\")] public void A() { } }";
    let found = extract_endpoints(source);
    assert_eq!(found.len(), 1);
    assert!(
        found[0].unresolved,
        "route_template = {:?}",
        found[0].route_template
    );
    // the same for minimal APIs
    let minimal = extract_endpoints("app.MapGet($\"/dyn/{x}\", () => 1);");
    assert_eq!(minimal.len(), 1);
    assert!(
        minimal[0].unresolved,
        "route_template = {:?}",
        minimal[0].route_template
    );
}

#[test]
fn ac10_minimal_api_forms() {
    // synthetic
    let source = r#"
var app = builder.Build();
app.MapGet("/ping", () => "pong").WithName("Ping");
var api = app.MapGroup("/api").RequireAuthorization();
var v1 = api.MapGroup("/v1");
v1.MapPost("/things/{id:int}", Create);
v1.MapDelete("/things/{id:int}", Handlers.Delete);
app.MapGroup("/solo").MapPut("/x", (int a) => a);
"#;
    let found = endpoints_of(source);
    let got: Vec<(&str, &str, &str)> = found
        .iter()
        .map(|(v, r, a, _)| (v.as_str(), r.as_str(), a.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("GET", "ping", ""),
            ("POST", "api/v1/things/{id:int}", "Create"),
            ("DELETE", "api/v1/things/{id:int}", ""),
            ("PUT", "solo/x", ""),
        ]
    );
}

// ---------------------------------------------------------------------------------------------
// Criterion 11: nothing panics
// ---------------------------------------------------------------------------------------------

fn mutate(text: &str, random: &mut Lcg) -> String {
    let mut bytes: Vec<u8> = text.as_bytes().to_vec();
    if bytes.is_empty() {
        return String::new();
    }
    match random.below(4) {
        0 => bytes.truncate(random.below(bytes.len())),
        1 => {
            let start = random.below(bytes.len());
            let end = (start + random.below(40)).min(bytes.len());
            bytes.drain(start..end);
        }
        2 => {
            for _ in 0..=random.below(8) {
                let at = random.below(bytes.len());
                bytes[at] = random.next() as u8;
            }
        }
        _ => {
            let at = random.below(bytes.len());
            let junk: Vec<u8> = b"<>&\"'{}[]()\\/\n#@$%".to_vec();
            bytes.insert(at, junk[random.below(junk.len())]);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[test]
fn ac11_fuzzing_real_fixtures_never_panics() {
    let controllers: Vec<String> = [
        include_str!("../fixtures/controllers/VendorsController.cs"),
        include_str!("../fixtures/controllers/JobController.cs"),
        include_str!("../fixtures/controllers/ComplianceDocumentsControllerV2.cs"),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let projects = [
        include_str!("../fixtures/csproj.GridSystems.Delorean.VendorBR.csproj"),
        include_str!("../fixtures/csproj.VendorSmart.Core.Common.csproj"),
        include_str!("../fixtures/csproj.VendorCoreApi.csproj"),
    ];
    let list_head: String = UNIT_TEST_LIST
        .lines()
        .take(200)
        .collect::<Vec<_>>()
        .join("\n");
    let mut random = Lcg(42);
    for _ in 0..1_500 {
        for text in &controllers {
            let m = mutate(text, &mut random);
            let _ = extract_endpoints(&m);
        }
        for text in projects {
            let m = mutate(text, &mut random);
            if let Ok(project) = ProjectFile::parse(&m) {
                let _ = project.includes("a/b.cs", &[]);
            }
        }
        for text in [VENDORSMART_SLNX, GENERATED_SLN, SYNTHETIC_SLN] {
            let m = mutate(text, &mut random);
            let _ = Solution::parse("a.slnx", &m);
            let _ = Solution::parse("a.sln", &m);
            let _ = Solution::parse("a.sln", &m);
        }
        for text in [LAUNCH_APP_HOST, LAUNCH_VENDOR_CORE_API] {
            let _ = parse_launch_settings(&mutate(text, &mut random));
        }
        for text in [SOVOS_TRX, FAILED_TRX] {
            let _ = parse_trx(&mutate(text, &mut random));
        }
        if let Ok(tests) = parse_list_tests(&mutate(&list_head, &mut random)) {
            let tree = build_test_tree(&tests);
            let selected: Vec<bool> = (0..tests.len()).map(|_| random.below(2) == 0).collect();
            let _ = build_filter(&tests, &tree, &selected, 300);
        }
    }
}

#[test]
fn ac11_every_prefix_of_the_small_inputs_never_panics() {
    for text in [GENERATED_SLN, SYNTHETIC_SLN, LAUNCH_APP_HOST] {
        for end in 0..=text.len() {
            if !text.is_char_boundary(end) {
                continue;
            }
            let prefix = &text[..end];
            let _ = Solution::parse("a.sln", prefix);
            let _ = Solution::parse("a.slnx", prefix);
            let _ = parse_launch_settings(prefix);
        }
    }
    for text in [
        include_str!("../fixtures/controllers/EmailSupressionStatusController.cs"),
        include_str!("../fixtures/controllers/FilesController.cs"),
    ] {
        for end in 0..=text.len() {
            if text.is_char_boundary(end) {
                let _ = extract_endpoints(&text[..end]);
            }
        }
    }
    for text in [include_str!(
        "../fixtures/csproj.VendorSmart.Core.Api.AppHost.csproj"
    )] {
        for end in 0..=text.len() {
            if text.is_char_boundary(end) {
                let _ = ProjectFile::parse(&text[..end]);
            }
        }
    }
}

#[test]
fn ac11_failures_carry_a_message_naming_the_problem() {
    let message = |result: anyhow::Result<()>| format!("{:#}", result.unwrap_err());
    assert!(message(Solution::parse("a.slnx", "<Other/>").map(drop)).contains("Solution"));
    assert!(message(Solution::parse("a.sln", "hello").map(drop)).contains("solution"));
    assert!(message(ProjectFile::parse("<Solution/>").map(drop)).contains("Project"));
    assert!(message(parse_launch_settings("{").map(drop)).contains("launchSettings"));
    assert!(message(parse_trx("<Project/>").map(drop)).contains("TestRun"));
    assert!(message(parse_list_tests("build failed").map(drop)).contains("built"));
    assert!(message(RouteTemplate::parse("a/{b").map(drop)).contains("unclosed"));
    assert!(message(Solution::parse("a.txt", "").map(drop)).contains("a.txt"));
}

// ---------------------------------------------------------------------------------------------
// Depth: a stack overflow aborts the whole test process, so these run at sizes that would overflow
// ---------------------------------------------------------------------------------------------

// A folder nested more than 64 levels is an error instead of a stack overflow when the parsed
// tree is walked or dropped.
#[test]
fn depth_slnx_folder_name_with_many_segments() {
    let name = "/a".repeat(100_000) + "/";
    let text = format!("<Solution><Folder Name=\"{name}\"/></Solution>");
    let error = Solution::parse("x.slnx", &text).unwrap_err();
    assert!(error.to_string().contains("nested more than"), "{error}");
}

// A chain deeper than 64 levels is an error, found after at most 65 steps per record.
#[test]
fn depth_sln_folders_nested_in_a_chain() {
    let folder = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
    let mut text = String::from("Microsoft Visual Studio Solution File, Format Version 12.00\n");
    let count = 100_000;
    for index in 0..count {
        text.push_str(&format!(
            "Project(\"{folder}\") = \"F{index}\", \"F{index}\", \"{{G{index}}}\"\nEndProject\n"
        ));
    }
    text.push_str("Global\nGlobalSection(NestedProjects) = preSolution\n");
    for index in 1..count {
        text.push_str(&format!("{{G{index}}} = {{G{}}}\n", index - 1));
    }
    text.push_str("EndGlobalSection\nEndGlobal\n");
    let error = Solution::parse("x.sln", &text).unwrap_err();
    assert!(error.to_string().contains("deeper than"), "{error}");
}

// The segment walk is a loop, so a 100,000-segment template matches without recursion.
#[test]
fn depth_route_template_with_many_segments() {
    let template = "a/".repeat(100_000) + "a";
    let route = RouteTemplate::parse(&template).unwrap();
    assert!(route.matches(&route.sample_url()));
}

#[test]
fn depth_endpoint_source_with_deep_braces() {
    let source = format!(
        "class AController {{ {} [HttpGet] void A() {{ }} {} }}",
        "{".repeat(200_000),
        "}".repeat(200_000)
    );
    let _ = extract_endpoints(&source);
    let source = "[".repeat(200_000);
    let _ = extract_endpoints(&source);
    let source = "class A { [X] void M(".to_string() + &"(".repeat(200_000);
    let _ = extract_endpoints(&source);
}

#[test]
fn depth_csproj_and_trx_with_deep_nesting() {
    let deep = "<a>".repeat(100_000) + &"</a>".repeat(100_000);
    let _ = ProjectFile::parse(&format!("<Project>{deep}</Project>"));
    let _ = parse_trx(&format!("<TestRun>{deep}</TestRun>"));
    let _ = Solution::parse("x.slnx", &format!("<Solution>{deep}</Solution>"));
    let _ = parse_launch_settings(&"[".repeat(100_000));
}
