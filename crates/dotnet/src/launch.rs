use std::path::Path;

use crate::{LaunchProfile, ProjectFile, find_solution_files};

/// A project of the solution that `dotnet run` can start, with what the dropdown shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnableProject {
    /// `SolutionProject::name`.
    pub name: String,
    /// The csproj, relative to the solution directory (the worktree root), `/` separators, as the
    /// solution gives it.
    pub project_path: String,
    /// `Some(first target framework)` only when the project declares `TargetFrameworks` (no
    /// `TargetFramework`): `dotnet run` and `dotnet build` then need `--framework`.
    pub framework: Option<String>,
    /// Never empty.
    pub entries: Vec<LaunchEntry>,
    /// The built dll relative to the project directory, `/` separators; `Err` is a sentence for
    /// the user.
    pub program: Result<String, String>,
}

/// One row of the dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEntry {
    /// `Default` when `profile` is `None` and the project has no launch settings; else the
    /// profile name.
    pub name: String,
    /// `None` is the "Default" entry (no launchSettings, or none with profiles) and the entry
    /// that stands for an unreadable file.
    pub profile: Option<LaunchProfile>,
    /// `Some(reason)`: Run and Debug are both unavailable for this entry.
    pub unavailable: Option<String>,
}

/// What is stored per worktree, and what `select` resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSelection {
    pub project_path: String,
    /// `None` is the Default entry.
    pub profile: Option<String>,
}

/// The values of a netcoredbg `launch` request. Plain values, no Zed escaping (the UI layer does
/// that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugLaunch {
    pub program: String,
    pub cwd: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Properties of a csproj that move the built dll away from `bin/Debug/<tfm>/<name>.dll`.
const OUTPUT_MOVING_PROPERTIES: [&str; 9] = [
    "RuntimeIdentifier",
    "OutputPath",
    "OutDir",
    "BaseOutputPath",
    "AppendTargetFrameworkToOutputPath",
    "UseArtifactsOutput",
    "ArtifactsPath",
    "Platform",
    "Configuration",
];

const DEFAULT_ENTRY_NAME: &str = "Default";
const INVALID_SETTINGS_ENTRY_NAME: &str = "launchSettings.json";

/// `None` when the project is not runnable. `launch_settings`: `None` = no file;
/// `Some(Err(message))` = the file exists but could not be read or parsed; `Some(Ok(profiles))` =
/// parsed.
pub fn runnable_project(
    name: &str,
    project_path: &str,
    project: &ProjectFile,
    launch_settings: Option<Result<Vec<LaunchProfile>, String>>,
) -> Option<RunnableProject> {
    if !is_runnable(project) {
        return None;
    }
    Some(RunnableProject {
        name: name.to_string(),
        project_path: project_path.to_string(),
        framework: multi_target_framework(project),
        entries: launch_entries(launch_settings),
        program: built_program(project_path, project),
    })
}

fn is_runnable(project: &ProjectFile) -> bool {
    if project.is_test_project {
        return false;
    }
    match &project.output_type {
        Some(output_type) => output_type.eq_ignore_ascii_case("Exe"),
        None => {
            let sdk = project
                .sdk
                .as_deref()
                .and_then(|sdk| sdk.split('/').next())
                .map(str::trim)
                .unwrap_or_default();
            sdk.eq_ignore_ascii_case("Microsoft.NET.Sdk.Web")
                || sdk.eq_ignore_ascii_case("Microsoft.NET.Sdk.Worker")
        }
    }
}

fn multi_target_framework(project: &ProjectFile) -> Option<String> {
    let single = project
        .property("TargetFramework")
        .is_some_and(|framework| !framework.is_empty());
    if single {
        return None;
    }
    project.target_frameworks.first().cloned()
}

fn launch_entries(launch_settings: Option<Result<Vec<LaunchProfile>, String>>) -> Vec<LaunchEntry> {
    let default_entry = || LaunchEntry {
        name: DEFAULT_ENTRY_NAME.to_string(),
        profile: None,
        unavailable: None,
    };
    let profiles = match launch_settings {
        None => return vec![default_entry()],
        Some(Err(message)) => {
            return vec![LaunchEntry {
                name: INVALID_SETTINGS_ENTRY_NAME.to_string(),
                profile: None,
                unavailable: Some(format!(
                    "Properties/launchSettings.json is not valid: {message}"
                )),
            }];
        }
        Some(Ok(profiles)) if profiles.is_empty() => return vec![default_entry()],
        Some(Ok(profiles)) => profiles,
    };

    let lowercase_names: Vec<String> = profiles
        .iter()
        .map(|profile| profile.name.to_lowercase())
        .collect();
    let names_collide = lowercase_names
        .iter()
        .enumerate()
        .any(|(index, name)| lowercase_names[index + 1..].contains(name));
    profiles
        .into_iter()
        .map(|profile| {
            let unavailable = if names_collide {
                Some(
                    "Several profiles have the same name, ignoring case: dotnet run rejects the file."
                        .to_string(),
                )
            } else {
                profile_reason(&profile)
            };
            LaunchEntry {
                name: profile.name.clone(),
                profile: Some(profile),
                unavailable,
            }
        })
        .collect()
}

fn profile_reason(profile: &LaunchProfile) -> Option<String> {
    match profile.command_name.as_deref() {
        Some("Project") => profile
            .non_string_environment_variables
            .first()
            .map(|name| {
                format!(
                    "The environment variable {name} is not a string: dotnet run rejects the profile."
                )
            }),
        None => Some("The profile has no commandName.".to_string()),
        Some(other) => Some(format!("{other} profiles are not supported.")),
    }
}

fn built_program(project_path: &str, project: &ProjectFile) -> Result<String, String> {
    if let Some(property) = OUTPUT_MOVING_PROPERTIES
        .iter()
        .find(|property| project.property(property).is_some())
    {
        return Err(format!(
            "The project sets {property}, so the path of the built dll is not known."
        ));
    }
    let Some(framework) = project.target_frameworks.first() else {
        return Err("The project file has no target framework.".to_string());
    };
    if framework.contains("$(") {
        return Err("The target framework is an MSBuild expression.".to_string());
    }

    let file_name = project_path.rsplit('/').next().unwrap_or(project_path);
    let project_name = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);
    // MSBuild names the dll `TargetName`, which defaults to `AssemblyName`.
    let configured_name = ["TargetName", "AssemblyName"]
        .into_iter()
        .filter_map(|property| project.property(property))
        .find(|name| !name.is_empty());
    let assembly = match configured_name {
        Some(name) => {
            let name = name.replace("$(MSBuildProjectName)", project_name);
            if name.contains("$(") {
                return Err("The assembly name is an MSBuild expression.".to_string());
            }
            name
        }
        None => project_name.to_string(),
    };
    Ok(format!("bin/Debug/{framework}/{assembly}.dll"))
}

/// The stored selection when it names a project and an available entry that still exist; else
/// the first available entry of the first project that has one; `None` when nothing is
/// available.
pub fn select<'a>(
    projects: &'a [RunnableProject],
    stored: Option<&LaunchSelection>,
) -> Option<(&'a RunnableProject, &'a LaunchEntry)> {
    let stored_match = stored.and_then(|stored| {
        let project = projects
            .iter()
            .find(|project| project.project_path == stored.project_path)?;
        let entry = project.entries.iter().find(|entry| {
            entry.unavailable.is_none()
                && entry.profile.as_ref().map(|profile| &profile.name) == stored.profile.as_ref()
        })?;
        Some((project, entry))
    });
    stored_match.or_else(|| {
        projects.iter().find_map(|project| {
            let entry = project
                .entries
                .iter()
                .find(|entry| entry.unavailable.is_none())?;
            Some((project, entry))
        })
    })
}

/// The solution the launcher shows: `chosen` when it is one of `files`, else the first of
/// `files`.
pub fn effective_solution<'a>(files: &'a [String], chosen: Option<&str>) -> Option<&'a str> {
    chosen
        .and_then(|chosen| files.iter().find(|file| file.as_str() == chosen))
        .or_else(|| files.first())
        .map(String::as_str)
}

/// argv of `dotnet`, not quoted: `["run", "--project", <csproj>, ("--framework", tfm)?,
/// "--launch-profile", name | "--no-launch-profile"]`. `project_file` is the absolute csproj.
pub fn run_arguments(
    project: &RunnableProject,
    entry: &LaunchEntry,
    project_file: &str,
) -> Vec<String> {
    let mut arguments = vec![
        "run".to_string(),
        "--project".to_string(),
        project_file.to_string(),
    ];
    if let Some(framework) = &project.framework {
        arguments.push("--framework".to_string());
        arguments.push(framework.clone());
    }
    match &entry.profile {
        Some(profile) => {
            arguments.push("--launch-profile".to_string());
            arguments.push(profile.name.clone());
        }
        None => arguments.push("--no-launch-profile".to_string()),
    }
    arguments
}

/// `["watch"] ++ run_arguments(..)`: `dotnet watch run --project <file> --launch-profile <name>`
/// or `--no-launch-profile`.
pub fn watch_arguments(
    project: &RunnableProject,
    entry: &LaunchEntry,
    project_file: &str,
) -> Vec<String> {
    let mut arguments = vec!["watch".to_string()];
    arguments.extend(run_arguments(project, entry, project_file));
    arguments
}

/// The solution files of the root, else its project files (`.csproj`, `.vbproj`, `.fsproj`), sorted
/// like `find_solution_files`. What the launcher reads its projects from.
pub fn launch_sources<'a>(root_file_names: &[&'a str]) -> Vec<&'a str> {
    let solutions = find_solution_files(root_file_names);
    if !solutions.is_empty() {
        return solutions;
    }
    let mut projects: Vec<&'a str> = root_file_names
        .iter()
        .copied()
        .filter(|name| is_root_project_file_name(name))
        .collect();
    projects.sort_by_cached_key(|name| (name.to_ascii_lowercase(), name.to_string()));
    projects
}

/// Whether a bare file name is a project file the launcher can read on its own.
pub fn is_root_project_file_name(name: &str) -> bool {
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && ["csproj", "vbproj", "fsproj"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

const LISTENING_MARKER: &str = "Now listening on:";

/// The URL of a `Now listening on: <url>` line (the text after the marker, trimmed). The hosts
/// `0.0.0.0`, `[::]`, `*` and `+` become `localhost`.
pub fn listening_url(line: &str) -> Option<String> {
    let (_, url) = line.split_once(LISTENING_MARKER)?;
    local_url(url.trim())
}

/// `http(s)://host[:port][/path]` with a wildcard host replaced by `localhost`; `None` for anything
/// that is not such a URL.
fn local_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    let host_end = if rest.starts_with('[') {
        rest.find(']').map(|index| index + 1)?
    } else {
        rest.find([':', '/']).unwrap_or(rest.len())
    };
    let (host, remainder) = rest.split_at(host_end);
    if host.is_empty() {
        return None;
    }
    let host = match host {
        "0.0.0.0" | "[::]" | "*" | "+" => "localhost",
        host => host,
    };
    Some(format!("{scheme}://{host}{remainder}"))
}

/// Whether the entry's profile asks for the browser (`launchBrowser: true`), which says nothing
/// about whether its URL is known yet: that can come from the app's `Now listening on:` line.
pub fn wants_browser(entry: &LaunchEntry) -> bool {
    entry
        .profile
        .as_ref()
        .is_some_and(|profile| profile.launch_browser)
}

/// `None` unless the entry's profile has `launchBrowser`. The base is the first
/// `applicationUrl`, else `listening`; the result is base + `/` + `launchUrl` (a leading `/` of
/// `launchUrl` and a trailing `/` of the base are dropped). An absolute `http(s)://` `launchUrl` is
/// used as it is; no `launchUrl` gives the base.
pub fn browser_url(entry: &LaunchEntry, listening: Option<&str>) -> Option<String> {
    let profile = entry
        .profile
        .as_ref()
        .filter(|profile| profile.launch_browser)?;
    let launch_url = profile
        .launch_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    if let Some(url) = launch_url
        && local_url(url).is_some()
    {
        return Some(url.to_string());
    }
    let base = profile
        .application_urls()
        .into_iter()
        .find_map(local_url)
        .or_else(|| listening.map(str::to_string))?;
    let base = base.trim_end_matches('/');
    Some(match launch_url {
        Some(path) => format!("{base}/{}", path.trim_start_matches('/')),
        None => base.to_string(),
    })
}

/// `["build", <csproj>, ("--framework", tfm)?]`.
pub fn build_arguments(project: &RunnableProject, project_file: &str) -> Vec<String> {
    let mut arguments = vec!["build".to_string(), project_file.to_string()];
    if let Some(framework) = &project.framework {
        arguments.push("--framework".to_string());
        arguments.push(framework.clone());
    }
    arguments
}

/// The profile's `workingDirectory` joined to `project_directory` when set and not empty, else
/// `project_directory`. Windows separators in the profile are read as `/`.
pub fn working_directory(project_directory: &str, entry: &LaunchEntry) -> String {
    match entry
        .profile
        .as_ref()
        .and_then(|profile| profile.working_directory.as_deref())
        .filter(|directory| !directory.is_empty())
    {
        Some(directory) => Path::new(project_directory)
            .join(directory.replace('\\', "/"))
            .to_string_lossy()
            .into_owned(),
        None => project_directory.to_string(),
    }
}

/// Why Debug cannot start the entry: it is unavailable, or the path of the built dll is not known.
pub fn debug_blocker(project: &RunnableProject, entry: &LaunchEntry) -> Option<String> {
    entry
        .unavailable
        .clone()
        .or_else(|| project.program.as_ref().err().cloned())
}

/// `Err(reason)` when `debug_blocker` finds one. `environment` answers `%NAME%` references like
/// `dotnet run` does: they are replaced in `commandLineArgs`, in the values of
/// `environmentVariables` and in `applicationUrl` when `environment` knows the name, and kept
/// literally otherwise.
pub fn debug_launch(
    project: &RunnableProject,
    entry: &LaunchEntry,
    project_directory: &str,
    environment: &dyn Fn(&str) -> Option<String>,
) -> Result<DebugLaunch, String> {
    if let Some(reason) = debug_blocker(project, entry) {
        return Err(reason);
    }
    let program = project.program.as_ref().map_err(String::clone)?;

    let mut env = Vec::new();
    let mut args = Vec::new();
    if let Some(profile) = &entry.profile {
        env.extend(
            profile
                .environment_variables
                .iter()
                .map(|(name, value)| (name.clone(), expand_references(value, environment))),
        );
        let has_variable =
            |env: &[(String, String)], name: &str| env.iter().any(|(key, _)| key == name);
        if let Some(url) = profile
            .application_url
            .as_deref()
            .map(|url| expand_references(url, environment))
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            && !has_variable(&env, "ASPNETCORE_URLS")
        {
            env.push(("ASPNETCORE_URLS".to_string(), url));
        }
        if !has_variable(&env, "DOTNET_LAUNCH_PROFILE") {
            env.push(("DOTNET_LAUNCH_PROFILE".to_string(), entry.name.clone()));
        }
        args = profile
            .command_line_args
            .as_deref()
            .map(|text| split_command_line(&expand_references(text, environment)))
            .unwrap_or_default();
    }

    Ok(DebugLaunch {
        program: Path::new(project_directory)
            .join(program)
            .to_string_lossy()
            .into_owned(),
        cwd: working_directory(project_directory, entry),
        args,
        env,
    })
}

/// .NET's `Environment.ExpandEnvironmentVariables`: `%NAME%` becomes the value of `NAME`; when the
/// name is empty or unknown the text stays and the closing `%` may open the next reference
/// (`%A%B%` with only `B` known gives `%A` and the value of `B`).
fn expand_references(text: &str, environment: &dyn Fn(&str) -> Option<String>) -> String {
    let mut expanded = String::with_capacity(text.len());
    let mut position = 0;
    while let Some(first) = find_percent(text, position)
        && let Some(second) = find_percent(text, first + 1)
    {
        let value = (second > first + 1)
            .then(|| text.get(first + 1..second).and_then(environment))
            .flatten();
        match value {
            Some(value) => {
                expanded.push_str(&text[position..first]);
                expanded.push_str(&value);
                position = second + 1;
            }
            None => {
                expanded.push_str(&text[position..second]);
                position = second;
            }
        }
    }
    expanded.push_str(&text[position..]);
    expanded
}

fn find_percent(text: &str, from: usize) -> Option<usize> {
    text[from..].find('%').map(|offset| from + offset)
}

/// Windows `CommandLineToArgvW` rules, which `dotnet run` applies to `commandLineArgs` on every
/// platform.
pub fn split_command_line(text: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut in_quotes = false;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                let mut backslashes = 1;
                while characters.peek() == Some(&'\\') {
                    characters.next();
                    backslashes += 1;
                }
                started = true;
                if characters.peek() == Some(&'"') {
                    current.extend(std::iter::repeat_n('\\', backslashes / 2));
                    if backslashes % 2 == 1 {
                        characters.next();
                        current.push('"');
                    }
                } else {
                    current.extend(std::iter::repeat_n('\\', backslashes));
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            character if (character == ' ' || character == '\t') && !in_quotes => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            character => {
                current.push(character);
                started = true;
            }
        }
    }
    if started {
        arguments.push(current);
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    // Real fixtures: the same bytes as zed-dotnet-plan/design/fixtures/W3/<name> (copied from
    // /Users/matheussantos/Projects/zed-dotnet-target on 2026-11-19; the csproj and launchSettings
    // files were already in this directory from W0).

    // source: zed-dotnet-target/VendorCoreApi/VendorCoreApi.csproj (no OutputType, Web SDK)
    const VENDOR_CORE_API_CSPROJ: &str = include_str!("../fixtures/csproj.VendorCoreApi.csproj");
    // source: zed-dotnet-target/VendorCoreApi/Properties/launchSettings.json (UTF-8 BOM)
    const VENDOR_CORE_API_SETTINGS: &str =
        include_str!("../fixtures/launchSettings.VendorCoreApi.json");
    // source: zed-dotnet-target/VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj
    const APP_HOST_CSPROJ: &str =
        include_str!("../fixtures/csproj.VendorSmart.Core.Api.AppHost.csproj");
    // source: zed-dotnet-target/VendorSmart.Core.Api.AppHost/Properties/launchSettings.json
    const APP_HOST_SETTINGS: &str = include_str!("../fixtures/launchSettings.AppHost.json");
    // source: zed-dotnet-target/<project>/<project>.csproj for the five library projects and the two
    // test projects below
    const LIBRARY_AND_TEST_CSPROJ: [(&str, &str); 7] = [
        (
            "VendorSmart.Core.Common",
            include_str!("../fixtures/csproj.VendorSmart.Core.Common.csproj"),
        ),
        (
            "VendorSmart.Core.Common.Api",
            include_str!("../fixtures/csproj.VendorSmart.Core.Common.Api.csproj"),
        ),
        (
            "VendorSmart.Core.Vendors",
            include_str!("../fixtures/csproj.VendorSmart.Core.Vendors.csproj"),
        ),
        (
            "GridSystems.Delorean.VendorBR",
            include_str!("../fixtures/csproj.GridSystems.Delorean.VendorBR.csproj"),
        ),
        (
            "GridSystems.Ecosystem.ExportToExcel",
            include_str!("../fixtures/csproj.GridSystems.Ecosystem.ExportToExcel.csproj"),
        ),
        (
            "VendorSmart.Core.Api.UnitTest",
            include_str!("../fixtures/csproj.VendorSmart.Core.Api.UnitTest.csproj"),
        ),
        (
            "VendorSmart.Core.Api.IntegrationTest",
            include_str!("../fixtures/csproj.VendorSmart.Core.Api.IntegrationTest.csproj"),
        ),
    ];
    // source: `dotnet msbuild <project> -nologo -getProperty:OutputType,TargetFramework,
    // TargetFrameworks,AssemblyName,TargetPath,OutputPath,IsTestProject` for the 20 projects of
    // zed-dotnet-target/VendorSmart.Core.Api.slnx, run on 2026-11-19
    const MSBUILD_GROUND_TRUTH: &str = include_str!("../fixtures/msbuild-ground-truth.tsv");
    // source: `dotnet run --project synth/Console1/Console1.csproj --launch-profile P` for nine
    // commandLineArgs strings (SDK 11.0.100, 2026-11-19); copied from
    // zed-dotnet-plan/design/fixtures/W3/command-line-args.oracle.txt
    const COMMAND_LINE_ORACLE: &str = include_str!("../fixtures/command-line-args.oracle.txt");
    // synthetic: zed-dotnet-plan/design/fixtures/W3/csproj.Multi1.synthetic.csproj
    // (TargetFrameworks net11.0;net10.0, AssemblyName multi.renamed)
    const MULTI_TARGET_CSPROJ: &str = include_str!("../fixtures/csproj.Multi1.synthetic.csproj");

    const TARGET_ROOT: &str = "/Users/matheussantos/Projects/zed-dotnet-target";

    fn project_file(text: &str) -> ProjectFile {
        ProjectFile::parse(text).unwrap()
    }

    fn vendor_core_api() -> RunnableProject {
        runnable_project(
            "VendorCoreApi",
            "VendorCoreApi/VendorCoreApi.csproj",
            &project_file(VENDOR_CORE_API_CSPROJ),
            Some(parse_settings(VENDOR_CORE_API_SETTINGS)),
        )
        .unwrap()
    }

    fn app_host() -> RunnableProject {
        runnable_project(
            "VendorSmart.Core.Api.AppHost",
            "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj",
            &project_file(APP_HOST_CSPROJ),
            Some(parse_settings(APP_HOST_SETTINGS)),
        )
        .unwrap()
    }

    fn parse_settings(text: &str) -> Result<Vec<LaunchProfile>, String> {
        crate::parse_launch_settings(text).map_err(|error| format!("{error:#}"))
    }

    // synthetic: a console project whose body is `body` (inside the first PropertyGroup).
    fn synthetic_project(path: &str, body: &str) -> Option<RunnableProject> {
        let text = format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
             <TargetFramework>net11.0</TargetFramework>{body}</PropertyGroup></Project>"
        );
        runnable_project("App", path, &project_file(&text), None)
    }

    fn no_environment(_name: &str) -> Option<String> {
        None
    }

    // synthetic
    fn profile(name: &str, command_name: Option<&str>) -> LaunchProfile {
        LaunchProfile {
            name: name.to_string(),
            command_name: command_name.map(str::to_string),
            application_url: None,
            environment_variables: Vec::new(),
            non_string_environment_variables: Vec::new(),
            launch_browser: false,
            launch_url: None,
            command_line_args: None,
            working_directory: None,
        }
    }

    fn synthetic_with_profiles(profiles: Vec<LaunchProfile>) -> RunnableProject {
        let project = project_file(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
             <TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>",
        );
        runnable_project("App", "App/App.csproj", &project, Some(Ok(profiles))).unwrap()
    }

    fn entry_names(project: &RunnableProject) -> Vec<&str> {
        project
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn runnable_project_web_sdk_without_output_type_is_runnable() {
        let project = vendor_core_api();

        assert_eq!(entry_names(&project), ["VendorCoreApi"]);
        assert_eq!(project.entries[0].unavailable, None);
        assert_eq!(
            project.program,
            Ok("bin/Debug/net11.0/VendorCoreApi.dll".to_string())
        );
        assert_eq!(project.framework, None);
    }

    #[test]
    fn runnable_project_aspire_apphost_has_https_then_http() {
        let project = app_host();

        assert_eq!(entry_names(&project), ["https", "http"]);
        assert!(project.entries.iter().all(|e| e.unavailable.is_none()));
    }

    #[test]
    fn library_and_test_projects_are_not_runnable() {
        for (name, text) in LIBRARY_AND_TEST_CSPROJ {
            let project = project_file(text);

            assert_eq!(
                runnable_project(name, &format!("{name}/{name}.csproj"), &project, None),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn worker_sdk_without_output_type_is_runnable_and_other_sdks_are_not() {
        // synthetic
        let runnable = |sdk: &str| {
            let text = format!(
                "<Project Sdk=\"{sdk}\"><PropertyGroup><TargetFramework>net11.0</TargetFramework>\
                 </PropertyGroup></Project>"
            );
            runnable_project("App", "App/App.csproj", &project_file(&text), None).is_some()
        };

        assert!(runnable("Microsoft.NET.Sdk.Worker"));
        assert!(runnable("microsoft.net.sdk.web/10.0.0"));
        assert!(!runnable("Microsoft.NET.Sdk"));
        assert!(!runnable("Microsoft.NET.Sdk.BlazorWebAssembly"));
    }

    #[test]
    fn exe_output_type_wins_over_a_plain_sdk_and_winexe_is_left_out() {
        // synthetic
        let runnable = |output_type: &str| {
            let text = format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>{output_type}\
                 </OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"
            );
            runnable_project("App", "App/App.csproj", &project_file(&text), None).is_some()
        };

        assert!(runnable("Exe"));
        assert!(runnable("exe"));
        assert!(!runnable("Library"));
        assert!(!runnable("WinExe"));
    }

    #[test]
    fn a_test_project_with_an_exe_output_type_is_not_runnable() {
        // synthetic: MSTest-style project, explicit Exe plus a test package
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
                    <TargetFramework>net11.0</TargetFramework></PropertyGroup><ItemGroup>\
                    <PackageReference Include=\"Microsoft.NET.Test.Sdk\" Version=\"17.0.0\" />\
                    </ItemGroup></Project>";
        let project = project_file(text);
        assert!(project.is_test_project);

        assert_eq!(
            runnable_project("Tests", "Tests/Tests.csproj", &project, None),
            None
        );
    }

    #[test]
    fn derived_program_path_equals_the_msbuild_target_path_of_every_runnable_real_project() {
        let rows: Vec<Vec<&str>> = MSBUILD_GROUND_TRUTH
            .lines()
            .skip(1)
            .map(|line| line.split('\t').collect())
            .collect();
        let target_path = |project_path: &str| {
            let row = rows
                .iter()
                .find(|row| row.first() == Some(&project_path))
                .unwrap();
            row.get(5)
                .unwrap()
                .strip_prefix(&format!("{TARGET_ROOT}/"))
                .unwrap()
                .to_string()
        };

        for project in [vendor_core_api(), app_host()] {
            let directory = project.project_path.rsplit_once('/').unwrap().0;
            assert_eq!(
                format!("{directory}/{}", project.program.unwrap()),
                target_path(&project.project_path),
                "{}",
                project.name
            );
        }
    }

    #[test]
    fn a_property_that_moves_the_output_makes_the_program_unavailable() {
        // synthetic bodies from design/fixtures/W3/targetpath-overrides.synthetic.txt, plus
        // Platform and Configuration (probed with `dotnet msbuild -getProperty:TargetPath`)
        let cases = [
            "<RuntimeIdentifier>osx-arm64</RuntimeIdentifier>",
            "<OutputPath>out/</OutputPath>",
            "<OutDir>custom/</OutDir>",
            "<BaseOutputPath>b/</BaseOutputPath>",
            "<AppendTargetFrameworkToOutputPath>false</AppendTargetFrameworkToOutputPath>",
            "<UseArtifactsOutput>true</UseArtifactsOutput>",
            "<ArtifactsPath>art/</ArtifactsPath>",
            "<Platform>x64</Platform>",
            "<Configuration>Release</Configuration>",
        ];

        for body in cases {
            let project = synthetic_project("App/App.csproj", body).unwrap();

            let property = body
                .trim_start_matches('<')
                .split('>')
                .next()
                .unwrap()
                .to_string();
            assert_eq!(
                project.program,
                Err(format!(
                    "The project sets {property}, so the path of the built dll is not known."
                )),
                "{body}"
            );
            assert_eq!(project.entries[0].unavailable, None, "{body}");
        }
    }

    #[test]
    fn assembly_name_defaults_to_the_project_file_name() {
        // synthetic: the project file name differs from the solution's project name
        let project = synthetic_project("src/App.Web/Other.Name.csproj", "").unwrap();

        assert_eq!(
            project.program,
            Ok("bin/Debug/net11.0/Other.Name.dll".to_string())
        );
    }

    #[test]
    fn assembly_name_property_wins_and_expands_the_project_name() {
        // synthetic: MSBuild gave App7.Renamed.dll for this body (targetpath-overrides.synthetic.txt)
        let renamed = synthetic_project(
            "v7/App7.csproj",
            "<AssemblyName>$(MSBuildProjectName).Renamed</AssemblyName>",
        )
        .unwrap();
        let plain =
            synthetic_project("App/App.csproj", "<AssemblyName>tool</AssemblyName>").unwrap();

        assert_eq!(
            renamed.program,
            Ok("bin/Debug/net11.0/App7.Renamed.dll".to_string())
        );
        assert_eq!(plain.program, Ok("bin/Debug/net11.0/tool.dll".to_string()));
    }

    #[test]
    fn assembly_name_with_other_msbuild_expressions_is_unavailable() {
        // synthetic
        let project = synthetic_project(
            "App/App.csproj",
            "<AssemblyName>$(Prefix).App</AssemblyName>",
        )
        .unwrap();

        assert_eq!(
            project.program,
            Err("The assembly name is an MSBuild expression.".to_string())
        );
    }

    #[test]
    fn multi_target_project_uses_the_first_framework() {
        let project = runnable_project(
            "Multi1",
            "Multi1/Multi1.csproj",
            &project_file(MULTI_TARGET_CSPROJ),
            None,
        )
        .unwrap();
        let entry = &project.entries[0];

        assert_eq!(project.framework, Some("net11.0".to_string()));
        assert_eq!(
            project.program,
            Ok("bin/Debug/net11.0/multi.renamed.dll".to_string())
        );
        assert_eq!(
            run_arguments(&project, entry, "/r/Multi1/Multi1.csproj"),
            strings(&[
                "run",
                "--project",
                "/r/Multi1/Multi1.csproj",
                "--framework",
                "net11.0",
                "--no-launch-profile"
            ])
        );
        assert_eq!(
            build_arguments(&project, "/r/Multi1/Multi1.csproj"),
            strings(&["build", "/r/Multi1/Multi1.csproj", "--framework", "net11.0"])
        );
    }

    #[test]
    fn target_framework_expression_makes_the_program_unavailable() {
        // synthetic
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
                    <TargetFramework>$(Tfm)</TargetFramework></PropertyGroup></Project>";

        let project = runnable_project("App", "App/App.csproj", &project_file(text), None).unwrap();

        assert_eq!(
            project.program,
            Err("The target framework is an MSBuild expression.".to_string())
        );
    }

    #[test]
    fn a_project_without_a_target_framework_has_no_program() {
        // synthetic
        let text = "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
                    </PropertyGroup></Project>";

        let project = runnable_project("App", "App/App.csproj", &project_file(text), None).unwrap();

        assert_eq!(
            project.program,
            Err("The project file has no target framework.".to_string())
        );
        assert_eq!(project.framework, None);
    }

    #[test]
    fn project_without_launch_settings_gets_one_default_entry() {
        // synthetic
        let project = synthetic_project("App/App.csproj", "").unwrap();

        assert_eq!(
            project.entries,
            [LaunchEntry {
                name: "Default".to_string(),
                profile: None,
                unavailable: None
            }]
        );
        let arguments = run_arguments(&project, &project.entries[0], "/r/App/App.csproj");
        assert_eq!(
            arguments.last().map(String::as_str),
            Some("--no-launch-profile")
        );
    }

    #[test]
    fn launch_settings_with_no_profiles_gets_the_default_entry() {
        // synthetic
        let project = synthetic_with_profiles(Vec::new());

        assert_eq!(entry_names(&project), ["Default"]);
        assert_eq!(project.entries[0].profile, None);
        assert_eq!(project.entries[0].unavailable, None);
    }

    #[test]
    fn unsupported_profiles_are_unavailable_with_a_reason_and_keep_file_order() {
        // synthetic: the profiles of the dotnet run experiments in dotnet-run-behaviour.synthetic.txt
        let project = synthetic_with_profiles(vec![
            profile("Web", Some("Project")),
            profile("Exec", Some("Executable")),
            profile("Bare", None),
            profile("IIS Express", Some("IISExpress")),
            profile("Lower", Some("project")),
            profile("Second", Some("Project")),
        ]);

        let reasons: Vec<Option<&str>> = project
            .entries
            .iter()
            .map(|entry| entry.unavailable.as_deref())
            .collect();

        assert_eq!(
            entry_names(&project),
            ["Web", "Exec", "Bare", "IIS Express", "Lower", "Second"]
        );
        assert_eq!(
            reasons,
            [
                None,
                Some("Executable profiles are not supported."),
                Some("The profile has no commandName."),
                Some("IISExpress profiles are not supported."),
                Some("project profiles are not supported."),
                None
            ]
        );
    }

    #[test]
    fn profile_names_differing_only_in_case_make_every_entry_unavailable() {
        // synthetic: dotnet's own message is in dotnet-run-behaviour.synthetic.txt
        let project = synthetic_with_profiles(vec![
            profile("Dup", Some("Project")),
            profile("dup", Some("Project")),
            profile("Other", Some("Project")),
        ]);

        assert!(project.entries.iter().all(|entry| {
            entry.unavailable.as_deref()
                == Some("Several profiles have the same name, ignoring case: dotnet run rejects the file.")
        }));
    }

    #[test]
    fn invalid_launch_settings_gives_one_unavailable_entry_with_the_message() {
        // synthetic
        let project = runnable_project(
            "App",
            "App/App.csproj",
            &project_file("<Project Sdk=\"Microsoft.NET.Sdk.Web\"/>"),
            Some(Err("expected value at line 1".to_string())),
        )
        .unwrap();

        assert_eq!(
            project.entries,
            [LaunchEntry {
                name: "launchSettings.json".to_string(),
                profile: None,
                unavailable: Some(
                    "Properties/launchSettings.json is not valid: expected value at line 1"
                        .to_string()
                ),
            }]
        );
    }

    #[test]
    fn run_arguments_for_the_vendorcoreapi_profile() {
        let project = vendor_core_api();

        assert_eq!(
            run_arguments(
                &project,
                &project.entries[0],
                "/abs/VendorCoreApi/VendorCoreApi.csproj"
            ),
            strings(&[
                "run",
                "--project",
                "/abs/VendorCoreApi/VendorCoreApi.csproj",
                "--launch-profile",
                "VendorCoreApi"
            ])
        );
    }

    #[test]
    fn build_arguments_for_a_single_target_project() {
        assert_eq!(
            build_arguments(
                &vendor_core_api(),
                "/abs/VendorCoreApi/VendorCoreApi.csproj"
            ),
            strings(&["build", "/abs/VendorCoreApi/VendorCoreApi.csproj"])
        );
    }

    #[test]
    fn working_directory_is_the_project_directory_or_the_profile_directory() {
        // synthetic
        let entry = |directory: Option<&str>| {
            let mut profile = profile("P", Some("Project"));
            profile.working_directory = directory.map(str::to_string);
            LaunchEntry {
                name: "P".to_string(),
                profile: Some(profile),
                unavailable: None,
            }
        };

        assert_eq!(
            working_directory("/r/App", &entry(Some("sub"))),
            "/r/App/sub"
        );
        assert_eq!(working_directory("/r/App", &entry(Some("/abs"))), "/abs");
        assert_eq!(working_directory("/r/App", &entry(Some(""))), "/r/App");
        assert_eq!(working_directory("/r/App", &entry(None)), "/r/App");
        let default_entry = LaunchEntry {
            name: "Default".to_string(),
            profile: None,
            unavailable: None,
        };
        assert_eq!(working_directory("/r/App", &default_entry), "/r/App");
    }

    #[test]
    fn debug_launch_for_vendorcoreapi_matches_the_proven_dap_request() {
        // The request of design/fixtures/W3/dap-launch.VendorCoreApi.summary.txt
        let project = vendor_core_api();
        let directory = format!("{TARGET_ROOT}/VendorCoreApi");

        let launch =
            debug_launch(&project, &project.entries[0], &directory, &no_environment).unwrap();

        assert_eq!(
            launch,
            DebugLaunch {
                program: format!("{directory}/bin/Debug/net11.0/VendorCoreApi.dll"),
                cwd: directory,
                args: Vec::new(),
                env: pairs(&[
                    ("ASPNETCORE_ENVIRONMENT", "Development"),
                    ("ASPNETCORE_URLS", "http://localhost:5000"),
                    ("DOTNET_LAUNCH_PROFILE", "VendorCoreApi"),
                ]),
            }
        );
    }

    #[test]
    fn debug_launch_apphost_https_keeps_both_urls_and_all_variables() {
        let project = app_host();
        let profiles = parse_settings(APP_HOST_SETTINGS).unwrap();
        let profile_variables = &profiles[0].environment_variables;
        assert_eq!(profile_variables.len(), 5);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/AppHost", &no_environment).unwrap();

        assert_eq!(launch.env.len(), 7);
        assert_eq!(&launch.env[..5], profile_variables.as_slice());
        assert_eq!(
            launch.env[5],
            (
                "ASPNETCORE_URLS".to_string(),
                "https://localhost:17162;http://localhost:15299".to_string()
            )
        );
        assert_eq!(
            launch.env[6],
            ("DOTNET_LAUNCH_PROFILE".to_string(), "https".to_string())
        );
    }

    #[test]
    fn an_aspnetcore_urls_variable_in_the_profile_wins_over_application_url() {
        // synthetic: the experiment of dotnet-run-behaviour.synthetic.txt (env 9999, url 5003)
        let mut with_both = profile("P", Some("Project"));
        with_both.application_url = Some("http://localhost:5003".to_string());
        with_both.environment_variables = pairs(&[("ASPNETCORE_URLS", "http://localhost:9999")]);
        let project = synthetic_with_profiles(vec![with_both]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(
            launch.env,
            pairs(&[
                ("ASPNETCORE_URLS", "http://localhost:9999"),
                ("DOTNET_LAUNCH_PROFILE", "P"),
            ])
        );
    }

    #[test]
    fn a_dotnet_launch_profile_variable_in_the_profile_is_kept_and_not_repeated() {
        // synthetic
        let mut with_variable = profile("P", Some("Project"));
        with_variable.environment_variables = pairs(&[("DOTNET_LAUNCH_PROFILE", "mine")]);
        let project = synthetic_with_profiles(vec![with_variable]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(launch.env, pairs(&[("DOTNET_LAUNCH_PROFILE", "mine")]));
    }

    #[test]
    fn a_blank_application_url_adds_no_variable() {
        // synthetic
        let mut blank = profile("P", Some("Project"));
        blank.application_url = Some("   ".to_string());
        let project = synthetic_with_profiles(vec![blank]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(launch.env, pairs(&[("DOTNET_LAUNCH_PROFILE", "P")]));
    }

    #[test]
    fn debug_launch_splits_command_line_args() {
        // synthetic
        let mut with_args = profile("P", Some("Project"));
        with_args.command_line_args = Some("--a \"b c\" d".to_string());
        with_args.working_directory = Some("sub".to_string());
        let project = synthetic_with_profiles(vec![with_args]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(launch.args, strings(&["--a", "b c", "d"]));
        assert_eq!(launch.cwd, "/r/App/sub");
    }

    #[test]
    fn debug_launch_for_the_default_entry_has_no_environment() {
        // synthetic
        let project = synthetic_project("App/App.csproj", "").unwrap();

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(launch.env, Vec::new());
        assert_eq!(launch.args, Vec::<String>::new());
        assert_eq!(launch.program, "/r/App/bin/Debug/net11.0/App.dll");
        assert_eq!(launch.cwd, "/r/App");
    }

    #[test]
    fn debug_launch_is_an_error_for_an_unavailable_entry_or_an_unknown_program() {
        // synthetic
        let unavailable = synthetic_with_profiles(vec![profile("Exec", Some("Executable"))]);
        let moved = synthetic_project("App/App.csproj", "<OutputPath>out/</OutputPath>").unwrap();

        assert_eq!(
            debug_launch(
                &unavailable,
                &unavailable.entries[0],
                "/r/App",
                &no_environment
            ),
            Err("Executable profiles are not supported.".to_string())
        );
        assert_eq!(
            debug_launch(&moved, &moved.entries[0], "/r/App", &no_environment),
            Err(
                "The project sets OutputPath, so the path of the built dll is not known."
                    .to_string()
            )
        );
    }

    #[test]
    fn split_command_line_matches_dotnet_run_on_every_oracle_line() {
        let mut checked = 0;
        for line in COMMAND_LINE_ORACLE
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let (input, output) = line.split_once(" => ").unwrap();
            let input: String = serde_json_lenient::from_str(input).unwrap();
            let expected = output
                .strip_prefix("args=[")
                .and_then(|output| output.strip_suffix(']'))
                .unwrap();

            assert_eq!(split_command_line(&input).join("|"), expected, "{input:?}");
            checked += 1;
        }
        assert_eq!(checked, 9);
    }

    #[test]
    fn split_command_line_edge_cases() {
        // synthetic
        assert_eq!(split_command_line(""), Vec::<String>::new());
        assert_eq!(split_command_line("   \t "), Vec::<String>::new());
        assert_eq!(split_command_line("a \"b c"), strings(&["a", "b c"]));
        assert_eq!(split_command_line("a\\"), strings(&["a\\"]));
        assert_eq!(split_command_line("\\\\\"a b\\\\\""), strings(&["\\a b\\"]));
    }

    #[test]
    fn select_prefers_the_stored_selection_when_available() {
        // synthetic project lists
        let projects = [vendor_core_api(), app_host()];
        let stored = LaunchSelection {
            project_path: "VendorSmart.Core.Api.AppHost/VendorSmart.Core.Api.AppHost.csproj"
                .to_string(),
            profile: Some("http".to_string()),
        };

        let (project, entry) = select(&projects, Some(&stored)).unwrap();

        assert_eq!(project.name, "VendorSmart.Core.Api.AppHost");
        assert_eq!(entry.name, "http");
    }

    #[test]
    fn select_matches_the_default_entry_by_a_none_profile() {
        // synthetic
        let default_project = synthetic_project("Tool/Tool.csproj", "").unwrap();
        let projects = [vendor_core_api(), default_project];
        let stored = LaunchSelection {
            project_path: "Tool/Tool.csproj".to_string(),
            profile: None,
        };

        let (project, entry) = select(&projects, Some(&stored)).unwrap();

        assert_eq!(project.project_path, "Tool/Tool.csproj");
        assert_eq!(entry.name, "Default");
    }

    #[test]
    fn select_falls_back_to_the_first_available_entry() {
        // synthetic: stored project gone, stored profile gone, stored entry now unavailable
        let mut broken = profile("First", Some("IISExpress"));
        broken.name = "First".to_string();
        let first = synthetic_with_profiles(vec![broken, profile("Second", Some("Project"))]);
        let projects = [first, app_host()];
        let stored = |project_path: &str, profile: &str| LaunchSelection {
            project_path: project_path.to_string(),
            profile: Some(profile.to_string()),
        };

        for selection in [
            stored("Gone/Gone.csproj", "x"),
            stored("App/App.csproj", "Gone"),
            stored("App/App.csproj", "First"),
        ] {
            let (project, entry) = select(&projects, Some(&selection)).unwrap();

            assert_eq!(project.project_path, "App/App.csproj");
            assert_eq!(entry.name, "Second");
        }
        let (project, entry) = select(&projects, None).unwrap();
        assert_eq!(
            (project.project_path.as_str(), entry.name.as_str()),
            ("App/App.csproj", "Second")
        );
    }

    #[test]
    fn select_skips_a_project_without_an_available_entry() {
        // synthetic
        let blocked = synthetic_with_profiles(vec![profile("Exec", Some("Executable"))]);
        let projects = [blocked, app_host()];

        let (project, entry) = select(&projects, None).unwrap();

        assert_eq!(project.name, "VendorSmart.Core.Api.AppHost");
        assert_eq!(entry.name, "https");
    }

    #[test]
    fn select_is_none_when_nothing_is_available() {
        // synthetic
        let blocked = synthetic_with_profiles(vec![profile("Exec", Some("Executable"))]);

        assert_eq!(select(&[blocked], None), None);
        assert_eq!(select(&[], None), None);
    }

    #[test]
    fn select_for_the_target_solution_defaults_to_vendorcoreapi() {
        // The real slnx order is VendorCoreApi, then AppHost (VendorSmart.Core.Api.slnx).
        let projects = [vendor_core_api(), app_host()];

        let (project, entry) = select(&projects, None).unwrap();

        assert_eq!(project.name, "VendorCoreApi");
        assert_eq!(entry.name, "VendorCoreApi");
    }

    #[test]
    fn effective_solution_follows_the_choice_else_the_first_file() {
        // synthetic
        let files = strings(&["alpha.sln", "Beta.slnx"]);

        assert_eq!(
            effective_solution(&files, Some("Beta.slnx")),
            Some("Beta.slnx")
        );
        assert_eq!(
            effective_solution(&files, Some("gone.sln")),
            Some("alpha.sln")
        );
        assert_eq!(effective_solution(&files, None), Some("alpha.sln"));
        assert_eq!(effective_solution(&[], Some("Beta.slnx")), None);
    }

    // Expectations observed from `dotnet run --launch-profile P` (SDK 11.0.100, 2026-11-19): a tab
    // separates arguments, a no-break space and a newline do not, and a trailing `""` is an empty
    // argument.
    #[test]
    fn split_command_line_matches_dotnet_run_on_tabs_and_empty_quotes() {
        // synthetic
        assert_eq!(split_command_line("a\tb"), strings(&["a", "b"]));
        assert_eq!(split_command_line("a \"\""), strings(&["a", ""]));
        assert_eq!(split_command_line("--x=$HOME"), strings(&["--x=$HOME"]));
    }

    #[test]
    fn split_command_line_separates_on_space_and_tab_only() {
        // synthetic
        assert_eq!(
            split_command_line("a\u{00a0}b c"),
            strings(&["a\u{00a0}b", "c"])
        );
        assert_eq!(split_command_line("a\nb"), strings(&["a\nb"]));
    }

    #[test]
    fn a_project_at_the_solution_root_has_a_program_path_and_a_default_entry() {
        // synthetic: `Tool.slnx` next to `Tool.csproj`
        let project = synthetic_project("Tool.csproj", "").unwrap();

        assert_eq!(
            project.program,
            Ok("bin/Debug/net11.0/Tool.dll".to_string())
        );
        let launch = debug_launch(&project, &project.entries[0], "/r", &no_environment).unwrap();
        assert_eq!(launch.program, "/r/bin/Debug/net11.0/Tool.dll");
        assert_eq!(launch.cwd, "/r");
    }

    #[test]
    fn a_project_file_name_with_spaces_and_dots_keeps_them_in_the_program_and_the_arguments() {
        // synthetic: the same shape as the real `Lib With Space` project of Sample.generated.sln
        let project = synthetic_project("src/My App/My.App.Web.csproj", "").unwrap();

        assert_eq!(
            project.program,
            Ok("bin/Debug/net11.0/My.App.Web.dll".to_string())
        );
        assert_eq!(
            run_arguments(
                &project,
                &project.entries[0],
                "/r/src/My App/My.App.Web.csproj"
            ),
            strings(&[
                "run",
                "--project",
                "/r/src/My App/My.App.Web.csproj",
                "--no-launch-profile"
            ])
        );
    }

    #[test]
    fn a_profile_without_an_application_url_or_variables_still_gets_the_launch_profile_name() {
        // synthetic: `dotnet run` sets DOTNET_LAUNCH_PROFILE for every applied profile
        let project = synthetic_with_profiles(vec![profile("Bare", Some("Project"))]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &no_environment).unwrap();

        assert_eq!(launch.env, pairs(&[("DOTNET_LAUNCH_PROFILE", "Bare")]));
        assert_eq!(launch.args, Vec::<String>::new());
    }

    #[test]
    fn a_multi_target_project_passes_the_framework_to_run_and_build_for_a_profile_entry() {
        // synthetic = csproj.Multi1.synthetic.csproj with a real-shaped profile
        let project = runnable_project(
            "Multi1",
            "Multi1/Multi1.csproj",
            &project_file(MULTI_TARGET_CSPROJ),
            Some(Ok(vec![profile("P", Some("Project"))])),
        )
        .unwrap();

        assert_eq!(
            run_arguments(&project, &project.entries[0], "/r/Multi1/Multi1.csproj"),
            strings(&[
                "run",
                "--project",
                "/r/Multi1/Multi1.csproj",
                "--framework",
                "net11.0",
                "--launch-profile",
                "P"
            ])
        );
        assert_eq!(
            build_arguments(&project, "/r/Multi1/Multi1.csproj"),
            strings(&["build", "/r/Multi1/Multi1.csproj", "--framework", "net11.0"])
        );
    }

    #[test]
    fn target_name_names_the_dll_and_wins_over_assembly_name() {
        // synthetic: MSBuild gave `bin/Debug/net11.0/Renamed.dll` as TargetPath for
        // `<TargetName>Renamed</TargetName>` (dotnet msbuild -getProperty:TargetPath, SDK 11.0.100)
        let target_name =
            synthetic_project("App/App.csproj", "<TargetName>Renamed</TargetName>").unwrap();
        let both = synthetic_project(
            "App/App.csproj",
            "<AssemblyName>Assembly</AssemblyName><TargetName>Renamed</TargetName>",
        )
        .unwrap();

        assert_eq!(
            target_name.program,
            Ok("bin/Debug/net11.0/Renamed.dll".to_string())
        );
        assert_eq!(
            both.program,
            Ok("bin/Debug/net11.0/Renamed.dll".to_string())
        );
    }

    #[test]
    fn profile_names_that_differ_only_in_unicode_case_or_repeat_make_every_entry_unavailable() {
        // synthetic: dotnet run rejected both files ("several launch profiles with case-sensitive
        // names") and ran the app without a profile
        for names in [["\u{c4}", "\u{e4}"], ["Same", "Same"]] {
            let project = synthetic_with_profiles(vec![
                profile(names[0], Some("Project")),
                profile(names[1], Some("Project")),
            ]);

            assert!(
                project
                    .entries
                    .iter()
                    .all(|entry| entry.unavailable.is_some()),
                "{names:?}"
            );
        }
    }

    #[test]
    fn a_profile_with_a_non_string_environment_variable_is_unavailable_and_names_it() {
        // synthetic: dotnet run refuses such a profile ("could not be converted to System.String")
        // and runs the app without it
        let mut port = profile("Port", Some("Project"));
        port.non_string_environment_variables = strings(&["PORT", "NUL"]);
        let project = synthetic_with_profiles(vec![port, profile("Fine", Some("Project"))]);

        assert_eq!(
            project.entries[0].unavailable.as_deref(),
            Some("The environment variable PORT is not a string: dotnet run rejects the profile.")
        );
        assert_eq!(project.entries[1].unavailable, None);
    }

    #[test]
    fn debug_blocker_is_the_entry_reason_else_the_program_error_else_none() {
        // synthetic
        let unavailable = synthetic_with_profiles(vec![profile("P", None)]);
        let moved = synthetic_project("App/App.csproj", "<OutputPath>o/</OutputPath>").unwrap();
        let fine = synthetic_with_profiles(vec![profile("P", Some("Project"))]);

        assert_eq!(
            debug_blocker(&unavailable, &unavailable.entries[0]).as_deref(),
            Some("The profile has no commandName.")
        );
        assert_eq!(
            debug_blocker(&moved, &moved.entries[0]).as_deref(),
            Some("The project sets OutputPath, so the path of the built dll is not known.")
        );
        assert_eq!(debug_blocker(&fine, &fine.entries[0]), None);
    }

    fn known_environment(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/h".to_string()),
            "USER" => Some("u".to_string()),
            _ => None,
        }
    }

    #[test]
    fn percent_references_are_expanded_in_args_variables_and_application_url_like_dotnet_run() {
        // source: `dotnet run --launch-profile p` (SDK 11.0.100, 2026-11-19) with HOME=/Users/x and
        // USER=x on this machine printed, for this profile:
        //   ARGS=/Users/x|%NOPE%|axb|%/Users/x%|%HOME|%NOPE/Users/x|%home%|100%
        //   A=/Users/x/x  B=%NOPE%/Users/x%  C=%%  D=%A%  E=x/Users/x
        //   ASPNETCORE_URLS=http://x:5000
        // Here HOME is /h and USER is u.
        let mut expanding = profile("p", Some("Project"));
        expanding.application_url = Some("http://%USER%:5000".to_string());
        expanding.command_line_args =
            Some("%HOME% %NOPE% a%USER%b %%HOME%% %HOME %NOPE%HOME% %home% 100%".to_string());
        expanding.environment_variables = pairs(&[
            ("A", "%HOME%/x"),
            ("B", "%NOPE%%HOME%%"),
            ("C", "%%"),
            ("D", "%A%"),
            ("E", "%USER%%HOME%"),
        ]);
        let project = synthetic_with_profiles(vec![expanding]);

        let launch =
            debug_launch(&project, &project.entries[0], "/r/App", &known_environment).unwrap();

        assert_eq!(
            launch.args,
            strings(&[
                "/h", "%NOPE%", "aub", "%/h%", "%HOME", "%NOPE/h", "%home%", "100%"
            ])
        );
        assert_eq!(
            launch.env,
            pairs(&[
                ("A", "/h/x"),
                ("B", "%NOPE%/h%"),
                ("C", "%%"),
                ("D", "%A%"),
                ("E", "u/h"),
                ("ASPNETCORE_URLS", "http://u:5000"),
                ("DOTNET_LAUNCH_PROFILE", "p"),
            ])
        );
    }

    #[test]
    fn percent_references_without_a_known_name_or_a_closing_percent_stay_as_they_are() {
        // synthetic
        for text in ["", "50%", "%", "%%", "%NOPE%", "a % b % c", "100%/x"] {
            assert_eq!(expand_references(text, &known_environment), text, "{text}");
        }
        assert_eq!(expand_references("%HOME%%USER%", &known_environment), "/hu");
    }

    #[test]
    fn a_working_directory_with_windows_separators_is_read_with_slashes() {
        // synthetic
        let mut windows = profile("p", Some("Project"));
        windows.working_directory = Some("..\\Data\\x".to_string());
        let project = synthetic_with_profiles(vec![windows]);

        assert_eq!(
            working_directory("/r/App", &project.entries[0]),
            "/r/App/../Data/x"
        );
    }
}

// TEST stage, round 2: checks added by the tester.
#[cfg(test)]
mod tester_round_two {
    use super::*;
    use crate::{Solution, parse_launch_settings};
    use pretty_assertions::assert_eq;

    const TARGET_ROOT: &str = "/Users/matheussantos/Projects/zed-dotnet-target";

    fn synthetic(profiles: Vec<LaunchProfile>) -> RunnableProject {
        let project = ProjectFile::parse(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType>\
             <TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>",
        )
        .unwrap();
        runnable_project("App", "App/App.csproj", &project, Some(Ok(profiles))).unwrap()
    }

    fn bare_profile(name: &str) -> LaunchProfile {
        LaunchProfile {
            name: name.to_string(),
            command_name: Some("Project".to_string()),
            application_url: None,
            environment_variables: Vec::new(),
            non_string_environment_variables: Vec::new(),
            launch_browser: false,
            launch_url: None,
            command_line_args: None,
            working_directory: None,
        }
    }

    // The whole pipeline on the real files of zed-dotnet-target (read from disk, not fixtures):
    // the 19 projects of the .slnx give exactly the two runnable ones, each derived dll exists on
    // disk (the target is built), and debug_launch for every entry is complete.
    #[test]
    fn the_real_target_gives_vendorcoreapi_and_apphost_and_their_dlls_exist() {
        let root = std::path::Path::new(TARGET_ROOT);
        let solution_text =
            std::fs::read_to_string(root.join("VendorSmart.Core.Api.slnx")).unwrap();
        let solution = Solution::parse("VendorSmart.Core.Api.slnx", &solution_text).unwrap();
        assert_eq!(solution.projects().len(), 19);

        let mut runnable = Vec::new();
        for solution_project in solution.projects() {
            let project_text = std::fs::read_to_string(root.join(&solution_project.path)).unwrap();
            let project = ProjectFile::parse(&project_text).unwrap();
            let directory = solution_project.path.rsplit_once('/').unwrap().0;
            let settings = std::fs::read_to_string(
                root.join(directory).join("Properties/launchSettings.json"),
            )
            .ok()
            .map(|text| parse_launch_settings(&text).map_err(|error| error.to_string()));
            runnable.extend(runnable_project(
                &solution_project.name,
                &solution_project.path,
                &project,
                settings,
            ));
        }

        let names: Vec<&str> = runnable
            .iter()
            .map(|project| project.name.as_str())
            .collect();
        assert_eq!(names, vec!["VendorCoreApi", "VendorSmart.Core.Api.AppHost"]);
        for project in &runnable {
            let directory = root.join(project.project_path.rsplit_once('/').unwrap().0);
            for entry in &project.entries {
                assert!(
                    entry.unavailable.is_none(),
                    "{} {}",
                    project.name,
                    entry.name
                );
                let launch = debug_launch(project, entry, &directory.to_string_lossy(), &|name| {
                    std::env::var(name).ok()
                })
                .unwrap();
                assert!(
                    std::path::Path::new(&launch.program).is_file(),
                    "{} {}: {} does not exist",
                    project.name,
                    entry.name,
                    launch.program
                );
                assert!(std::path::Path::new(&launch.cwd).is_dir());
                assert!(
                    launch
                        .env
                        .iter()
                        .any(|(name, value)| name == "ASPNETCORE_URLS" && !value.is_empty()),
                    "{} {} has no ASPNETCORE_URLS",
                    project.name,
                    entry.name
                );
            }
        }
        let default = select(&runnable, None).unwrap();
        assert_eq!(
            (default.0.name.as_str(), default.1.name.as_str()),
            ("VendorCoreApi", "VendorCoreApi")
        );
    }

    #[test]
    fn percent_expansion_keeps_multibyte_text_intact() {
        // synthetic
        let environment = |name: &str| (name == "Ünï").then(|| "ü€".to_string());
        assert_eq!(expand_references("é%Ünï%ß%", &environment), "éü€ß%");
        assert_eq!(expand_references("日本%語%語", &environment), "日本%語%語");
        assert_eq!(expand_references("%é", &environment), "%é");
    }

    #[test]
    fn an_application_url_with_padding_and_a_trailing_semicolon_is_passed_trimmed_once() {
        // synthetic
        let mut padded = bare_profile("p");
        padded.application_url =
            Some("  http://localhost:5000;https://localhost:5001;  ".to_string());
        let project = synthetic(vec![padded]);

        let launch = debug_launch(&project, &project.entries[0], "/r/App", &|_| None).unwrap();

        assert_eq!(
            launch.env[0],
            (
                "ASPNETCORE_URLS".to_string(),
                "http://localhost:5000;https://localhost:5001;".to_string()
            )
        );
    }

    #[test]
    fn an_absolute_working_directory_replaces_the_project_directory() {
        // synthetic
        let mut absolute = bare_profile("p");
        absolute.working_directory = Some("/var/data".to_string());
        let project = synthetic(vec![absolute]);

        assert_eq!(
            working_directory("/r/App", &project.entries[0]),
            "/var/data"
        );
    }

    #[test]
    fn a_stored_default_entry_falls_back_when_the_project_now_has_profiles() {
        // synthetic
        let project = synthetic(vec![bare_profile("http")]);
        let stored = LaunchSelection {
            project_path: "App/App.csproj".to_string(),
            profile: None,
        };

        let (_, entry) = select(std::slice::from_ref(&project), Some(&stored)).unwrap();

        assert_eq!(entry.name, "http");
    }

    #[test]
    fn an_unbalanced_quote_in_the_arguments_runs_to_the_end_like_dotnet() {
        // synthetic
        assert_eq!(split_command_line("--a \"b c"), vec!["--a", "b c"]);
        assert_eq!(split_command_line("\"\""), vec![""]);
        assert_eq!(split_command_line("   "), Vec::<String>::new());
        assert_eq!(split_command_line("--名前=日 本"), vec!["--名前=日", "本"]);
    }
}

// TEST stage, R3 round 1: checks added by the tester for the R3 launcher helpers, which had no unit
// tests (the design's section 6.1 lists them).
#[cfg(test)]
mod tester_r3 {
    use super::*;
    use pretty_assertions::assert_eq;

    // Real: the lines `dotnet run` prints for fixtures/WebDemo
    // (zed-dotnet-plan/design/fixtures/R3/webdemo-run.browser.stdout.txt)
    const WEBDEMO_RUN_OUTPUT: &str = include_str!("../fixtures/launch.webdemo.run.stdout.txt");

    // synthetic
    fn entry(
        application_url: Option<&str>,
        launch_url: Option<&str>,
        launch_browser: bool,
    ) -> LaunchEntry {
        LaunchEntry {
            name: "browser".to_string(),
            profile: Some(LaunchProfile {
                name: "browser".to_string(),
                command_name: Some("Project".to_string()),
                application_url: application_url.map(str::to_string),
                environment_variables: Vec::new(),
                non_string_environment_variables: Vec::new(),
                launch_browser,
                launch_url: launch_url.map(str::to_string),
                command_line_args: None,
                working_directory: None,
            }),
            unavailable: None,
        }
    }

    fn console_project(entries: Vec<LaunchEntry>) -> RunnableProject {
        RunnableProject {
            name: "App".to_string(),
            project_path: "App/App.csproj".to_string(),
            framework: None,
            entries,
            program: Err("synthetic".to_string()),
        }
    }

    #[test]
    fn launch_sources_prefer_solution_files_then_root_projects() {
        // synthetic
        assert_eq!(
            launch_sources(&["b.csproj", "README.md", "Z.slnx", "a.sln"]),
            ["a.sln", "Z.slnx"],
            "a solution file hides the projects next to it"
        );
        assert_eq!(
            launch_sources(&["Zed.csproj", "app.fsproj", "Mid.VBPROJ", "x.txt"]),
            ["app.fsproj", "Mid.VBPROJ", "Zed.csproj"],
            "case-insensitive extensions, sorted like the solution files"
        );
        assert_eq!(launch_sources(&["Cargo.toml", "src"]), Vec::<&str>::new());
        assert_eq!(launch_sources(&[]), Vec::<&str>::new());
    }

    #[test]
    fn a_root_project_file_name_is_a_bare_name_with_a_stem() {
        // synthetic
        assert!(is_root_project_file_name("App.csproj"));
        assert!(is_root_project_file_name("My App.CsProj"));
        assert!(!is_root_project_file_name(".csproj"), "no stem");
        assert!(!is_root_project_file_name("App.csproj.user"));
        assert!(!is_root_project_file_name("App.proj"));
        assert!(!is_root_project_file_name("sub/App.csproj"));
        assert!(!is_root_project_file_name("sub\\App.csproj"));
        assert!(!is_root_project_file_name("csproj"));
        assert!(!is_root_project_file_name(""));
    }

    #[test]
    fn watch_arguments_prepend_watch_to_run_arguments() {
        // synthetic
        let project = console_project(vec![
            entry(None, None, false),
            LaunchEntry {
                name: "Default".to_string(),
                profile: None,
                unavailable: None,
            },
        ]);
        let with_profile = watch_arguments(&project, &project.entries[0], "/r/App/App.csproj");
        assert_eq!(
            with_profile,
            [
                "watch",
                "run",
                "--project",
                "/r/App/App.csproj",
                "--launch-profile",
                "browser"
            ]
        );
        let default = watch_arguments(&project, &project.entries[1], "/r/App/App.csproj");
        assert_eq!(
            default,
            [
                "watch",
                "run",
                "--project",
                "/r/App/App.csproj",
                "--no-launch-profile"
            ]
        );
    }

    #[test]
    fn listening_url_reads_the_real_dotnet_run_output() {
        let urls: Vec<String> = WEBDEMO_RUN_OUTPUT
            .lines()
            .filter_map(listening_url)
            .collect();
        assert_eq!(urls, ["http://localhost:5188"]);
    }

    #[test]
    fn listening_url_maps_wildcard_hosts() {
        // synthetic
        for (line, expected) in [
            (
                "Now listening on: http://0.0.0.0:5000",
                "http://localhost:5000",
            ),
            (
                "Now listening on: http://[::]:5000",
                "http://localhost:5000",
            ),
            ("Now listening on: https://*:7000", "https://localhost:7000"),
            ("Now listening on: http://+:80", "http://localhost:80"),
            ("Now listening on: http://+", "http://localhost"),
            (
                "      Now listening on: http://[::1]:5000",
                "http://[::1]:5000",
            ),
            (
                "Now listening on: https://example.test:443/base",
                "https://example.test:443/base",
            ),
            (
                "Now listening on:    http://localhost:5100   ",
                "http://localhost:5100",
            ),
        ] {
            assert_eq!(listening_url(line).as_deref(), Some(expected), "{line}");
        }
    }

    #[test]
    fn listening_url_ignores_other_lines() {
        // synthetic
        for line in [
            "",
            "Application started. Press Ctrl+C to shut down.",
            "Now listening on:",
            "Now listening on: not a url",
            "Now listening on: ftp://localhost:21",
            "Now listening on: http://",
            "Now listening on: http://[::",
            "now listening on: http://localhost:5000",
            "Listening on http://localhost:5000",
        ] {
            assert_eq!(listening_url(line), None, "{line:?}");
        }
    }

    #[test]
    fn browser_url_joins_application_url_and_launch_url() {
        // synthetic
        let joined = |application_url, launch_url| {
            browser_url(&entry(application_url, launch_url, true), None)
        };
        assert_eq!(
            joined(Some("http://localhost:5188"), Some("hello")).as_deref(),
            Some("http://localhost:5188/hello")
        );
        assert_eq!(
            joined(Some("http://localhost:5188/"), Some("/swagger/")).as_deref(),
            Some("http://localhost:5188/swagger/")
        );
        assert_eq!(
            joined(Some("http://localhost:5188"), Some("https://x/y")).as_deref(),
            Some("https://x/y"),
            "an absolute launchUrl is used as it is"
        );
        assert_eq!(
            joined(Some("http://localhost:5188"), None).as_deref(),
            Some("http://localhost:5188")
        );
        assert_eq!(
            joined(Some("http://localhost:5188"), Some("  ")).as_deref(),
            Some("http://localhost:5188"),
            "a blank launchUrl is none"
        );
        assert_eq!(
            joined(
                Some("https://localhost:7100;http://localhost:5100"),
                Some("a?b=1")
            )
            .as_deref(),
            Some("https://localhost:7100/a?b=1"),
            "the first applicationUrl wins and a query survives"
        );
        assert_eq!(
            joined(Some("http://*:5100"), Some("x")).as_deref(),
            Some("http://localhost:5100/x"),
            "a wildcard applicationUrl host is opened as localhost"
        );
    }

    #[test]
    fn browser_url_needs_launch_browser() {
        // synthetic
        assert_eq!(
            browser_url(
                &entry(Some("http://localhost:5188"), Some("hello"), false),
                None
            ),
            None
        );
        let default = LaunchEntry {
            name: "Default".to_string(),
            profile: None,
            unavailable: None,
        };
        assert_eq!(browser_url(&default, Some("http://localhost:5000")), None);
    }

    #[test]
    fn wants_browser_follows_the_profile_switch_only() {
        // synthetic
        assert!(wants_browser(&entry(None, None, true)));
        assert!(wants_browser(&entry(
            Some("http://localhost:5188"),
            None,
            true
        )));
        assert!(!wants_browser(&entry(
            Some("http://localhost:5188"),
            Some("hello"),
            false
        )));
        let default = LaunchEntry {
            name: "Default".to_string(),
            profile: None,
            unavailable: None,
        };
        assert!(!wants_browser(&default));
    }

    #[test]
    fn browser_url_falls_back_to_the_listening_url() {
        // synthetic
        let no_application_url = entry(None, Some("hello"), true);
        assert_eq!(
            browser_url(&no_application_url, Some("http://localhost:5000")).as_deref(),
            Some("http://localhost:5000/hello")
        );
        assert_eq!(
            browser_url(&entry(None, None, true), Some("http://localhost:5000")).as_deref(),
            Some("http://localhost:5000")
        );
        assert_eq!(
            browser_url(
                &entry(Some(" ; "), None, true),
                Some("http://localhost:5000")
            )
            .as_deref(),
            Some("http://localhost:5000"),
            "an applicationUrl with no URL in it is none"
        );
        // Without a base the URL cannot be built yet, so watching starts from the profile switch.
        assert_eq!(browser_url(&no_application_url, None), None);
        assert!(wants_browser(&no_application_url));
    }
}
