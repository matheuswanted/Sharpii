use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuildSeverity {
    Error,
    Warning,
}

/// 1-based, as MSBuild prints it. `end` is set only when the tool printed four numbers (the C#
/// compiler never does).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BuildPosition {
    pub line: u32,
    pub column: u32,
    pub end: Option<(u32, u32)>,
}

impl BuildPosition {
    /// 0-based `((line, column), (line, column))` for LSP: start and end, `end == start` when
    /// unknown. A `0` stays `0`.
    pub fn zero_based(&self) -> ((u32, u32), (u32, u32)) {
        let start = (self.line.saturating_sub(1), self.column.saturating_sub(1));
        let end = self
            .end
            .map(|(line, column)| (line.saturating_sub(1), column.saturating_sub(1)))
            .unwrap_or(start);
        (start, end)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildDiagnostic {
    /// As printed: an absolute path, a relative path, or a tool name such as `MSBUILD`.
    pub file: String,
    pub position: Option<BuildPosition>,
    pub severity: BuildSeverity,
    pub code: String,
    pub message: String,
    /// The path inside the trailing ` [...]`, without `::TargetFramework=...`; `None` when the line
    /// has no suffix.
    pub project: Option<String>,
}

const PROJECT_EXTENSIONS: [&str; 9] = [
    ".csproj", ".vbproj", ".fsproj", ".proj", ".slnx", ".sln", ".slnf", ".props", ".targets",
];

/// One line of `dotnet build` output in MSBuild's canonical form
/// `origin(line,col): warning|error CODE: message [project]`, where the position and the project
/// suffix are optional and a project-level diagnostic reads `path : warning CODE: message`.
pub fn parse_build_line(line: &str) -> Option<BuildDiagnostic> {
    let line = line.trim();
    let (index, severity, severity_word) = [
        (BuildSeverity::Error, "error"),
        (BuildSeverity::Warning, "warning"),
    ]
    .into_iter()
    .filter_map(|(severity, word)| {
        line.find(&format!(": {word} "))
            .map(|index| (index, severity, word))
    })
    .min_by_key(|(index, _, _)| *index)?;
    let origin = line.get(..index)?.trim_end();
    if origin.is_empty() {
        return None;
    }
    let rest = line.get(index + ": ".len() + severity_word.len() + 1..)?;
    let (code, message) = rest.split_once(':')?;
    let code = code.trim();
    if !is_diagnostic_code(code) {
        return None;
    }
    let message = message.trim();

    let (file, position) = split_position(origin);
    let (message, project) = split_project(message);
    Some(BuildDiagnostic {
        file: file.to_string(),
        position,
        severity,
        code: code.to_string(),
        message: message.to_string(),
        project,
    })
}

/// `CS0103`, `NU1101`, `MSB1003`, `xUnit1012`: a letter first, a digit somewhere, no whitespace.
fn is_diagnostic_code(code: &str) -> bool {
    code.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && code.chars().any(|c| c.is_ascii_digit())
        && !code.chars().any(char::is_whitespace)
}

fn split_position(origin: &str) -> (&str, Option<BuildPosition>) {
    let parsed = origin
        .strip_suffix(')')
        .and_then(|without_close| without_close.rsplit_once('('))
        .and_then(|(file, numbers)| Some((file, parse_numbers(numbers)?)));
    match parsed {
        Some((file, position)) => (file, Some(position)),
        None => (origin, None),
    }
}

/// `7`, `7,3` or `7,3,8,10`; anything else is not a position.
fn parse_numbers(numbers: &str) -> Option<BuildPosition> {
    let values = numbers
        .split(',')
        .map(|number| {
            (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| number.parse::<u32>().ok())
                .flatten()
        })
        .collect::<Option<Vec<u32>>>()?;
    match values[..] {
        [line] => Some(BuildPosition {
            line,
            column: 1,
            end: None,
        }),
        [line, column] => Some(BuildPosition {
            line,
            column,
            end: None,
        }),
        [line, column, end_line, end_column] => Some(BuildPosition {
            line,
            column,
            end: Some((end_line, end_column)),
        }),
        _ => None,
    }
}

/// Takes the trailing ` [/abs/Project.csproj::TargetFramework=net11.0]` off a message. It counts
/// only when its text is an absolute path to a project or solution file: a message that merely
/// ends in `]` (`'int[]'`) keeps it.
fn split_project(message: &str) -> (&str, Option<String>) {
    let Some(without_close) = message.strip_suffix(']') else {
        return (message, None);
    };
    let Some((before, inside)) = without_close.rsplit_once(" [") else {
        return (message, None);
    };
    let path = inside.split_once("::").map_or(inside, |(path, _)| path);
    let lower = path.to_ascii_lowercase();
    if is_absolute(path) && PROJECT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        (before.trim_end(), Some(path.to_string()))
    } else {
        (message, None)
    }
}

fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

/// Every diagnostic line, in order, repeats included.
pub fn parse_build_output(lines: &[String]) -> Vec<BuildDiagnostic> {
    lines
        .iter()
        .filter_map(|line| parse_build_line(line))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildReport {
    /// Sorted by path; each file's diagnostics sorted by (line, column), then first appearance.
    pub files: Vec<FileProblems>,
    /// Diagnostics whose origin is not a file (`MSBUILD`, `CSC`), first appearance order.
    pub unattached: Vec<BuildDiagnostic>,
    /// Over `files` and `unattached`, after removing repeats.
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProblems {
    pub path: String,
    pub diagnostics: Vec<BuildDiagnostic>,
}

/// Removes repeats (key: resolved path, position, severity, code, message; NOT the project
/// suffix), resolves a relative file against `base_directory` (the directory the build ran in),
/// attaches a position-less diagnostic of a file at line 1 column 1, and groups by file.
pub fn build_report(diagnostics: Vec<BuildDiagnostic>, base_directory: &str) -> BuildReport {
    type Key = (String, Option<BuildPosition>, BuildSeverity, String, String);
    let mut diagnostics = diagnostics;
    let mut keys: Vec<Key> = Vec::with_capacity(diagnostics.len());
    // A repeat can carry the project suffix that the first printed copy lacks: the owner of a
    // diagnostic must not depend on which copy came first.
    let mut projects: HashMap<Key, Option<String>> = HashMap::new();
    for diagnostic in &mut diagnostics {
        if is_attachable(&diagnostic.file) {
            diagnostic.file = resolve_path(&diagnostic.file, base_directory);
            diagnostic.position.get_or_insert(BuildPosition {
                line: 1,
                column: 1,
                end: None,
            });
        }
        let key = (
            diagnostic.file.clone(),
            diagnostic.position,
            diagnostic.severity,
            diagnostic.code.clone(),
            diagnostic.message.clone(),
        );
        let project = projects.entry(key.clone()).or_insert(None);
        if project.is_none() {
            project.clone_from(&diagnostic.project);
        }
        keys.push(key);
    }
    let mut seen = HashSet::new();
    let mut report = BuildReport::default();
    let mut by_file: std::collections::BTreeMap<String, Vec<BuildDiagnostic>> =
        std::collections::BTreeMap::new();
    for (mut diagnostic, key) in diagnostics.into_iter().zip(keys) {
        let attachable = is_attachable(&diagnostic.file);
        if !seen.insert(key.clone()) {
            continue;
        }
        if diagnostic.project.is_none() {
            diagnostic.project = projects.get(&key).cloned().flatten();
        }
        match diagnostic.severity {
            BuildSeverity::Error => report.errors += 1,
            BuildSeverity::Warning => report.warnings += 1,
        }
        if attachable {
            by_file
                .entry(diagnostic.file.clone())
                .or_default()
                .push(diagnostic);
        } else {
            report.unattached.push(diagnostic);
        }
    }
    report.files = by_file
        .into_iter()
        .map(|(path, mut diagnostics)| {
            diagnostics.sort_by_key(|diagnostic| {
                diagnostic
                    .position
                    .map(|position| (position.line, position.column))
            });
            FileProblems { path, diagnostics }
        })
        .collect();
    report
}

/// A path, as opposed to a tool name such as `MSBUILD`.
fn is_attachable(file: &str) -> bool {
    is_absolute(file) || file.contains(['/', '\\', '.'])
}

fn resolve_path(file: &str, base_directory: &str) -> String {
    if is_absolute(file) {
        return file.to_string();
    }
    let file = file.strip_prefix("./").unwrap_or(file);
    format!("{}/{file}", base_directory.trim_end_matches('/'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildCommand {
    Build,
    Rebuild,
    Clean,
}

/// Build: `["build", target, "-nologo", "-v", "m", "-tl:off"]`; Rebuild adds `--no-incremental`;
/// Clean: `["clean", target, "-nologo", "-v", "m", "-tl:off"]`. Only `-v m` prints the
/// `Name -> /abs/Name.dll` line of every project, also of the ones that did not compile.
pub fn build_command_arguments(command: BuildCommand, target: &str) -> Vec<String> {
    let verb = match command {
        BuildCommand::Build | BuildCommand::Rebuild => "build",
        BuildCommand::Clean => "clean",
    };
    let mut arguments: Vec<String> = [verb, target, "-nologo", "-v", "m", "-tl:off"]
        .into_iter()
        .map(str::to_string)
        .collect();
    if command == BuildCommand::Rebuild {
        arguments.push("--no-incremental".to_string());
    }
    arguments
}

/// One `  Name -> /abs/path/Name.dll` line of `dotnet build -v m`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltOutput {
    pub project_name: String,
    pub path: String,
}

/// A line is an output when, trimmed, it splits at the first ` -> `, the left side is non-empty
/// and is not a diagnostic, and the right side is an absolute path that does not end in `/`.
pub fn parse_built_outputs(lines: &[String]) -> Vec<BuiltOutput> {
    lines
        .iter()
        .filter_map(|line| {
            let line = line.trim();
            let (name, path) = line.split_once(" -> ")?;
            let (name, path) = (name.trim(), path.trim());
            if name.is_empty()
                || parse_build_line(line).is_some()
                || !is_absolute(path)
                || path.ends_with('/')
            {
                return None;
            }
            Some(BuiltOutput {
                project_name: name.to_string(),
                path: path.to_string(),
            })
        })
        .collect()
}

/// The text of the result toast of a Clean: `Clean succeeded`, or why it failed.
pub fn clean_summary(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(0) => "Clean succeeded".to_string(),
        Some(code) => format!("Clean failed: dotnet clean exited with code {code}"),
        None => "Clean failed: dotnet clean did not report an exit code".to_string(),
    }
}

/// How one output assembly relates to a build. Generic over the time type so that the crate does
/// not depend on a file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputState {
    /// The build wrote it.
    Compiled,
    /// Nothing wrote it since the last build that named it.
    UpToDate,
    /// Not seen before, missing, or written by something other than this build since the last
    /// time it was seen.
    Unknown,
}

/// `stamp`: what was stored after the last build that named the output (`None`: never seen, so no
/// stat exists from the start of this build). `before` / `after`: the stat at the start / at the
/// end of this build (`None`: the file is absent).
pub fn classify_output<T: PartialEq>(
    stamp: Option<&T>,
    before: Option<&T>,
    after: Option<&T>,
) -> OutputState {
    if after.is_none() || stamp.is_none() {
        return OutputState::Unknown;
    }
    if after == stamp {
        // MSBuild's obj -> bin copy restores a missing output with the obj file's mtime, so a
        // file that was absent at the start still matches the stamp when CoreCompile was skipped.
        return OutputState::UpToDate;
    }
    if after != before {
        OutputState::Compiled
    } else {
        OutputState::Unknown
    }
}

const SOURCE_PROJECT_EXTENSIONS: [&str; 4] = [".csproj", ".vbproj", ".fsproj", ".proj"];

fn is_project_source_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    SOURCE_PROJECT_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// A diagnostic of a project file is owned by that file. A diagnostic of any other file (a source
/// file, an SDK `.targets` file, a tool name such as `CSC`) is owned by the project in its
/// `[project]` suffix.
fn owner(diagnostic: &BuildDiagnostic) -> Option<&str> {
    if is_project_source_file(&diagnostic.file) {
        return Some(&diagnostic.file);
    }
    diagnostic
        .project
        .as_deref()
        .filter(|project| is_project_source_file(project))
}

fn is_project_level(diagnostic: &BuildDiagnostic) -> bool {
    let lower = diagnostic.file.to_ascii_lowercase();
    PROJECT_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn project_for_output<'a>(output: &BuiltOutput, project_files: &'a [String]) -> Option<&'a str> {
    let stem_of = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.rsplit_once('.')
            .map_or(name, |(stem, _)| stem)
            .to_string()
    };
    let candidates: Vec<&String> = project_files
        .iter()
        .filter(|path| stem_of(path) == output.project_name)
        .collect();
    if candidates.len() <= 1 {
        return candidates.first().map(|path| path.as_str());
    }
    candidates
        .into_iter()
        .filter_map(|path| {
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            output
                .path
                .strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/'))
                .then_some((directory.len(), path.as_str()))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, path)| path)
}

/// What the problem list holds after a build, and the project files it cannot vouch for.
///
/// `previous`: the raw diagnostics of the last publish (resolved absolute files, positions
/// filled). `current`: the diagnostics this build printed. `outputs`: `parse_built_outputs`.
/// `states`: `classify_output` of every output path. `project_files`: absolute paths of the
/// project files of the visible worktrees. `forced`: every project of this build counts as
/// compiled (Rebuild).
///
/// An incremental build only prints the compile diagnostics of the projects it compiled, so a
/// previous diagnostic of any other project stays. Restore-class diagnostics (of a project file or
/// an SDK targets file) are printed again by every build that touches the project, so they are
/// replaced for every project in the build. A diagnostic with no owner is replaced.
pub fn merge_incremental(
    previous: Vec<BuildDiagnostic>,
    current: Vec<BuildDiagnostic>,
    outputs: &[BuiltOutput],
    states: &HashMap<String, OutputState>,
    project_files: &[String],
    forced: bool,
) -> (Vec<BuildDiagnostic>, Vec<String>) {
    let mut in_scope: HashSet<String> = HashSet::new();
    let mut output_states: HashMap<String, Vec<OutputState>> = HashMap::new();
    for output in outputs {
        let Some(project) = project_for_output(output, project_files) else {
            continue;
        };
        in_scope.insert(project.to_string());
        let state = if forced {
            OutputState::Compiled
        } else {
            states
                .get(&output.path)
                .copied()
                .unwrap_or(OutputState::Unknown)
        };
        output_states
            .entry(project.to_string())
            .or_default()
            .push(state);
    }
    for diagnostic in &current {
        if let Some(project) = owner(diagnostic) {
            in_scope.insert(project.to_string());
        }
    }
    let project_state = |states: &[OutputState]| {
        if states.iter().all(|state| *state == OutputState::Compiled) {
            OutputState::Compiled
        } else if states.contains(&OutputState::Unknown) {
            OutputState::Unknown
        } else {
            OutputState::UpToDate
        }
    };
    let mut compiled: HashSet<String> = output_states
        .iter()
        .filter(|(_, states)| project_state(states) == OutputState::Compiled)
        .map(|(project, _)| project.clone())
        .collect();
    // A failing compile writes no dll, but it prints source diagnostics. A tool name (`MSBUILD`,
    // `EXEC`) says nothing about the compiler: a custom target prints it on every build.
    compiled.extend(
        current
            .iter()
            .filter(|diagnostic| !is_project_level(diagnostic) && is_attachable(&diagnostic.file))
            .filter_map(|diagnostic| owner(diagnostic).map(str::to_string)),
    );
    if forced {
        compiled.extend(in_scope.iter().cloned());
    }
    let mut unknown: Vec<String> = output_states
        .iter()
        .filter(|(project, states)| {
            project_state(states) == OutputState::Unknown && !compiled.contains(*project)
        })
        .map(|(project, _)| project.clone())
        .collect();
    unknown.sort();

    let mut merged: Vec<BuildDiagnostic> = previous
        .into_iter()
        .filter(|diagnostic| match owner(diagnostic) {
            None => false,
            Some(project) if is_project_level(diagnostic) => !in_scope.contains(project),
            Some(project) => !compiled.contains(project),
        })
        .collect();
    merged.extend(current);
    (merged, unknown)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildOutcome {
    pub exit_code: Option<i32>,
    /// The distinct diagnostics of the files that could be shown, plus the unattached ones. Counted
    /// before the ones the language server already shows are retired: those are still in the panel.
    pub errors: usize,
    pub warnings: usize,
    /// Distinct diagnostics not shown: generated or ignored files, files outside every worktree,
    /// files with unsaved edits or changed since the build started.
    pub hidden: usize,
    /// The first error that has no place in the panel: one without a file (`MSBUILD`), or one in a
    /// file outside the project that no project file of the worktree claims.
    pub first_unattached_error: Option<String>,
    /// The build failed without printing a single located diagnostic (`dotnet` itself could not run),
    /// so the problems of the previous build were left as they were.
    pub kept_previous: bool,
    /// Projects that were not compiled by this build and whose output was not seen before or was
    /// written by something else since: their old problems stay, and may be out of date.
    pub unknown_projects: usize,
}

/// The text of the result toast.
pub fn build_summary(outcome: &BuildOutcome) -> String {
    let warnings = count(outcome.warnings, "warning");
    let mut summary = if outcome.exit_code == Some(0) {
        match outcome.warnings {
            0 => "Build succeeded".to_string(),
            _ => format!("Build succeeded: {warnings}"),
        }
    } else if outcome.errors > 0 {
        let mut summary = format!(
            "Build failed: {}, {warnings}",
            count(outcome.errors, "error")
        );
        if let Some(message) = &outcome.first_unattached_error {
            summary.push_str(&format!(". {message}"));
        }
        summary
    } else if let Some(message) = &outcome.first_unattached_error {
        format!("Build failed: {message}")
    } else {
        let code = outcome
            .exit_code
            .map_or_else(|| "none".to_string(), |code| code.to_string());
        format!("Build failed: dotnet build exited with code {code}")
    };
    if outcome.kept_previous {
        summary.push_str(". The problems of the previous build are kept.");
    }
    let unknown = match outcome.unknown_projects {
        0 => None,
        1 => Some("1 project was built outside this list or not seen before, so its warnings may be missing: Rebuild to refresh.".to_string()),
        number => Some(format!(
            "{number} projects were built outside this list or not seen before, so their warnings may be missing: Rebuild to refresh."
        )),
    };
    if let Some(unknown) = unknown {
        summary.push_str(if summary.ends_with('.') { " " } else { ". " });
        summary.push_str(&unknown);
    }
    if outcome.hidden > 0 {
        summary.push_str(&format!(
            " ({} not shown: generated or edited files, or outside this project)",
            outcome.hidden
        ));
    }
    summary
}

fn count(number: usize, noun: &str) -> String {
    if number == 1 {
        format!("1 {noun}")
    } else {
        format!("{number} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use pretty_assertions::assert_eq;

    use super::*;

    // Real: `dotnet build Sample.slnx -nologo -v q -tl:off --no-incremental` on a two-project
    // solution whose Lib targets net10.0 and net11.0 (2 errors, 2 warnings). Source:
    // /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W7/sample-build.log
    const SAMPLE: &str = include_str!("../fixtures/build.sample.log");
    // Real: `dotnet build Syntax/Syntax.csproj ...`; source: design/fixtures/W7/sample-syntax-build.log
    const SYNTAX: &str = include_str!("../fixtures/build.syntax.log");
    // Real: `dotnet build Broken/Broken.csproj ...`; source: design/fixtures/W7/sample-restore-error-build.log
    const RESTORE_ERROR: &str = include_str!("../fixtures/build.restore-error.log");
    // Real: `dotnet build` in a directory with no project; source: design/fixtures/W7/no-project-build.log
    const NO_PROJECT: &str = include_str!("../fixtures/build.no-project.log");
    // Real: the full build of /Users/matheussantos/Projects/zed-dotnet-target trimmed by
    // design/fixtures/W7/make_trimmed.py; source: design/fixtures/W7/build.target.sample.log
    const TARGET_SAMPLE: &str = include_str!("../fixtures/build.target.sample.log");
    // Real: the incremental build right after the full one (3.25 s); source:
    // design/fixtures/W7/target-build.incremental-noop.log
    const INCREMENTAL_NOOP: &str = include_str!("../fixtures/build.incremental-noop.log");

    const PLAN: &str = "/Users/matheussantos/Projects/zed-dotnet-plan";

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    fn parse(line: &str) -> BuildDiagnostic {
        parse_build_line(line).unwrap_or_else(|| panic!("not a diagnostic: {line}"))
    }

    fn position(line: u32, column: u32) -> Option<BuildPosition> {
        Some(BuildPosition {
            line,
            column,
            end: None,
        })
    }

    /// The identity of a diagnostic in the report: everything but the project suffix.
    fn identity(
        diagnostic: &BuildDiagnostic,
    ) -> (String, Option<BuildPosition>, BuildSeverity, String, String) {
        (
            diagnostic.file.clone(),
            diagnostic.position,
            diagnostic.severity,
            diagnostic.code.clone(),
            diagnostic.message.clone(),
        )
    }

    #[test]
    fn parses_a_located_error_and_warning_of_a_multi_target_build() {
        let diagnostics = parse_build_output(&lines(SAMPLE));

        let first = &diagnostics[0];
        assert_eq!(
            first.file,
            format!("{PLAN}/design/proof/W7/sample/Lib/Greeter.cs")
        );
        assert_eq!(first.position, position(10, 23));
        assert_eq!(first.severity, BuildSeverity::Error);
        assert_eq!(first.code, "CS0029");
        assert_eq!(
            first.message,
            "Cannot implicitly convert type 'int[]' to 'string'"
        );
        assert_eq!(
            first.project.as_deref(),
            Some(format!("{PLAN}/design/proof/W7/sample/Lib/Lib.csproj").as_str())
        );
        let warning = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "CS0219")
            .expect("the unused variable warning");
        assert_eq!(warning.severity, BuildSeverity::Warning);
        assert_eq!(warning.position, position(9, 13));
    }

    #[test]
    fn the_summary_repeats_every_diagnostic() {
        let diagnostics = parse_build_output(&lines(SAMPLE));
        assert_eq!(diagnostics.len(), 16);

        let report = build_report(diagnostics, "/unused");

        assert_eq!(report.errors, 2);
        assert_eq!(report.warnings, 2);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].diagnostics.len(), 4);
        assert!(report.unattached.is_empty());
        let codes: Vec<_> = report.files[0]
            .diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.position))
            .collect();
        assert_eq!(
            codes,
            vec![
                ("CS8618", position(5, 19)),
                ("CS0219", position(9, 13)),
                ("CS0029", position(10, 23)),
                ("CS0103", position(11, 27)),
            ]
        );
    }

    #[test]
    fn a_target_framework_does_not_make_a_diagnostic_different() {
        // Synthetic: the same warning for two target frameworks, and once without a suffix.
        let report = build_report(
            parse_build_output(&lines(
                "/p/a.cs(1,2): warning CS0001: m [/p/x.csproj::TargetFramework=net10.0]\n\
                 /p/a.cs(1,2): warning CS0001: m [/p/x.csproj::TargetFramework=net11.0]\n\
                 /p/a.cs(1,2): warning CS0001: m",
            )),
            "/p",
        );

        assert_eq!(report.warnings, 1);
        assert_eq!(report.files[0].diagnostics.len(), 1);
        assert_eq!(
            report.files[0].diagnostics[0].project.as_deref(),
            Some("/p/x.csproj"),
            "the first appearance is kept"
        );
    }

    #[test]
    fn parses_syntax_errors_with_columns() {
        let diagnostics = parse_build_output(&lines(SYNTAX));

        let found: Vec<_> = diagnostics
            .iter()
            .take(3)
            .map(|diagnostic| (diagnostic.code.as_str(), diagnostic.position))
            .collect();
        assert_eq!(
            found,
            vec![
                ("CS1002", position(1, 27)),
                ("CS1525", position(4, 24)),
                ("CS1513", position(4, 27)),
            ]
        );
        assert_eq!(diagnostics[0].message, "; expected");
        assert_eq!(
            diagnostics[0].position.expect("a position").zero_based(),
            ((0, 26), (0, 26))
        );
    }

    #[test]
    fn a_project_level_error_has_no_position_and_attaches_at_line_one() {
        let diagnostics = parse_build_output(&lines(RESTORE_ERROR));
        let broken = format!("{PLAN}/design/proof/W7/sample/Broken/Broken.csproj");

        assert_eq!(diagnostics[0].file, broken);
        assert_eq!(diagnostics[0].code, "NU1101");
        assert_eq!(diagnostics[0].position, None);
        assert_eq!(diagnostics[0].project, None);
        assert_eq!(
            diagnostics[0].message,
            "Unable to find package No.Such.Package. No packages exist with this id in source(s): empty"
        );

        let report = build_report(diagnostics, "/unused");

        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, broken);
        assert_eq!(report.files[0].diagnostics[0].position, position(1, 1));
        assert!(report.unattached.is_empty());
        assert_eq!((report.errors, report.warnings), (1, 0));
    }

    #[test]
    fn a_tool_error_without_a_file_is_unattached() {
        let diagnostics = parse_build_output(&lines(NO_PROJECT));

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].file, "MSBUILD");
        assert_eq!(diagnostics[0].code, "MSB1003");

        let report = build_report(diagnostics, "/unused");

        assert!(report.files.is_empty());
        assert_eq!(report.unattached.len(), 1);
        assert_eq!(report.errors, 1);
    }

    #[test]
    fn the_target_sample_has_the_counts_of_the_script() {
        let diagnostic_lines: Vec<String> = lines(TARGET_SAMPLE)
            .into_iter()
            .filter(|line| parse_build_line(line).is_some())
            .collect();
        let diagnostics = parse_build_output(&lines(TARGET_SAMPLE));
        let distinct_lines: HashSet<_> = diagnostic_lines.iter().collect();
        let distinct: HashSet<_> = diagnostics.iter().map(identity).collect();

        assert_eq!(diagnostics.len(), 236);
        assert_eq!(distinct_lines.len(), 118);
        assert_eq!(distinct.len(), 80);
        assert_eq!(
            distinct
                .iter()
                .filter(|(file, ..)| file.contains("/obj/"))
                .count(),
            2
        );
        assert_eq!(
            distinct
                .iter()
                .filter(|(_, position, ..)| position.is_none())
                .count(),
            38
        );
        let report = build_report(diagnostics, "/unused");
        assert_eq!(report.errors + report.warnings, 80);
    }

    /// The numbers MSBuild and the design recorded for the full build of the target.
    fn assert_full_build_numbers(log: &str) {
        let diagnostic_lines: Vec<String> = lines(log)
            .into_iter()
            .filter(|line| parse_build_line(line).is_some())
            .collect();
        let diagnostics = parse_build_output(&lines(log));
        let distinct_lines: HashSet<_> = diagnostic_lines.iter().collect();
        let distinct: HashSet<_> = diagnostics.iter().map(identity).collect();
        let outside_obj: Vec<_> = distinct
            .iter()
            .filter(|(file, position, ..)| position.is_some() && !file.contains("/obj/"))
            .collect();
        let project_level: Vec<_> = distinct
            .iter()
            .filter(|(_, position, ..)| position.is_none())
            .collect();

        assert_eq!(diagnostics.len(), 4406);
        assert_eq!(distinct_lines.len(), 2203);
        assert_eq!(distinct.len(), 2165);
        assert_eq!(
            distinct
                .iter()
                .filter(|(file, ..)| file.contains("/obj/"))
                .count(),
            791
        );
        assert_eq!(project_level.len(), 38);
        assert_eq!(
            project_level
                .iter()
                .map(|(file, ..)| file)
                .collect::<HashSet<_>>()
                .len(),
            7
        );
        assert_eq!(outside_obj.len(), 1336);
        assert_eq!(
            outside_obj
                .iter()
                .filter(|(_, _, _, code, _)| code.starts_with("CS"))
                .count(),
            1272
        );
        assert_eq!(
            outside_obj
                .iter()
                .map(|(file, ..)| file)
                .collect::<HashSet<_>>()
                .len(),
            434
        );
        let report = build_report(diagnostics, "/unused");
        assert_eq!((report.errors, report.warnings), (0, 2165));
    }

    /// Run with `dn test dotnet -- --ignored`. The log is 1.8 MB and is not copied into the fork;
    /// `W7_FULL_BUILD_LOG` overrides its path.
    #[test]
    #[ignore = "reads the 1.8 MB full build log of the target, which is not in the fork"]
    fn the_full_target_log_matches_msbuild() {
        // Real: `dotnet build VendorSmart.Core.Api.slnx -nologo -v q --no-incremental` in
        // /Users/matheussantos/Projects/zed-dotnet-target; source:
        // /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W7/target-build.raw.log
        let path = std::env::var("W7_FULL_BUILD_LOG")
            .unwrap_or_else(|_| format!("{PLAN}/design/fixtures/W7/target-build.raw.log"));
        let log = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_full_build_numbers(&log);
    }

    #[test]
    #[ignore = "reads the research log of the full build, which is not in the fork"]
    fn the_research_full_build_log_matches_msbuild() {
        // Real: the same build as above, captured by the research stage; source:
        // /Users/matheussantos/Projects/zed-dotnet-plan/research/problems-tests/out/fresh-build.log
        let path = format!("{PLAN}/research/problems-tests/out/fresh-build.log");
        let log = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_full_build_numbers(&log);
    }

    #[test]
    fn an_incremental_noop_build_reports_only_project_level_diagnostics() {
        let diagnostics = parse_build_output(&lines(INCREMENTAL_NOOP));
        let distinct: HashSet<_> = diagnostics.iter().map(identity).collect();
        let distinct_lines: HashSet<_> = lines(INCREMENTAL_NOOP)
            .into_iter()
            .filter(|line| parse_build_line(line).is_some())
            .collect();

        assert_eq!(diagnostics.len(), 152);
        assert_eq!(distinct_lines.len(), 76);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.position.is_none())
        );
        assert!(
            distinct
                .iter()
                .all(|(_, _, _, code, _)| code.starts_with("NU"))
        );
    }

    #[test]
    fn a_message_ending_in_brackets_keeps_them_without_a_project_suffix() {
        // Synthetic.
        let plain = parse("a.cs(1,2): warning CS0001: Cannot convert 'int[]'");
        assert_eq!(plain.project, None);
        assert_eq!(plain.message, "Cannot convert 'int[]'");

        let with_project = parse("a.cs(1,2): warning CS0001: Cannot convert 'int[]' [/p/x.csproj]");
        assert_eq!(with_project.project.as_deref(), Some("/p/x.csproj"));
        assert_eq!(with_project.message, "Cannot convert 'int[]'");

        let not_a_project = parse("a.cs(1,2): warning CS0001: see [the docs] [/p/readme.md]");
        assert_eq!(not_a_project.project, None);
        assert_eq!(not_a_project.message, "see [the docs] [/p/readme.md]");

        let relative = parse("a.cs(1,2): warning CS0001: m [x.csproj]");
        assert_eq!(relative.project, None, "a suffix must be an absolute path");
    }

    #[test]
    fn windows_paths_parse() {
        // Synthetic.
        let diagnostic = parse(
            r"C:\src\a.cs(3,4): error CS1002: ; expected [C:\src\a.csproj::TargetFramework=net11.0]",
        );

        assert_eq!(diagnostic.file, r"C:\src\a.cs");
        assert_eq!(diagnostic.position, position(3, 4));
        assert_eq!(diagnostic.project.as_deref(), Some(r"C:\src\a.csproj"));
        assert_eq!(diagnostic.message, "; expected");
    }

    #[test]
    fn a_four_number_position_has_an_end() {
        // Synthetic.
        let diagnostic = parse("a.cs(3,4,3,9): warning CS0001: m");

        let position = diagnostic.position.expect("a position");
        assert_eq!(position.end, Some((3, 9)));
        assert_eq!(position.zero_based(), ((2, 3), (2, 8)));
    }

    #[test]
    fn a_line_only_position_has_column_one() {
        // Synthetic.
        let diagnostic = parse("a.cs(7): warning CS0001: m");

        assert_eq!(diagnostic.position, position(7, 1));
        assert_eq!(diagnostic.file, "a.cs");
    }

    #[test]
    fn a_zero_position_stays_zero() {
        // Synthetic.
        assert_eq!(
            BuildPosition {
                line: 0,
                column: 0,
                end: None
            }
            .zero_based(),
            ((0, 0), (0, 0))
        );
    }

    #[test]
    fn a_file_name_with_parentheses_is_not_a_position() {
        // Synthetic.
        let diagnostic = parse("/p/Copy (1)/a.cs(3,4): warning CS0001: m");
        assert_eq!(diagnostic.file, "/p/Copy (1)/a.cs");
        assert_eq!(diagnostic.position, position(3, 4));

        let not_numbers = parse("/p/a (copy): warning CS0001: m");
        assert_eq!(not_numbers.file, "/p/a (copy)");
        assert_eq!(not_numbers.position, None);

        let five_numbers = parse("/p/a(1,2,3,4,5): warning CS0001: m");
        assert_eq!(five_numbers.file, "/p/a(1,2,3,4,5)");
        assert_eq!(five_numbers.position, None);
    }

    #[test]
    fn a_colon_in_the_message_does_not_end_the_code() {
        // Synthetic.
        let diagnostic = parse("a.cs(1,1): error CS1002: expected: a semicolon");
        assert_eq!(diagnostic.code, "CS1002");
        assert_eq!(diagnostic.message, "expected: a semicolon");
    }

    #[test]
    fn lines_that_are_not_diagnostics_are_ignored() {
        // Synthetic.
        for line in [
            "Build FAILED.",
            "    4 Warning(s)",
            "    0 Error(s)",
            "Time Elapsed 00:00:00.75",
            "",
            "error CS1002: ; expected",
            "a.cs(1,1): error : no code",
            ": error CS1002: no origin",
            "a.cs(1,1): error CS1002",
            "a.cs(1,1): error 1234: a code must start with a letter",
            "a.cs(1,1): error CSXXXX: a code has a digit",
        ] {
            assert_eq!(parse_build_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn a_relative_file_is_joined_to_the_base_directory() {
        // Synthetic.
        let report = build_report(
            parse_build_output(&lines(
                "src/a.cs(1,1): warning CS0001: m\n./b.cs(1,1): warning CS0001: m\nCSC : warning CS0001: tool",
            )),
            "/work/",
        );

        let paths: Vec<_> = report.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, vec!["/work/b.cs", "/work/src/a.cs"]);
        assert_eq!(report.files[1].diagnostics[0].file, "/work/src/a.cs");
        assert_eq!(report.unattached.len(), 1);
        assert_eq!(report.unattached[0].file, "CSC");
    }

    #[test]
    fn files_and_diagnostics_are_sorted() {
        // Synthetic.
        let report = build_report(
            parse_build_output(&lines(
                "/b.cs(1,1): warning CS0001: b1\n\
                 /a.cs(5,2): warning CS0002: a52\n\
                 /a.cs(5,1): warning CS0003: a51 first\n\
                 /a.cs(5,1): warning CS0004: a51 second\n\
                 /a.cs(2,9): error CS0005: a29",
            )),
            "/",
        );

        let found: Vec<_> = report
            .files
            .iter()
            .flat_map(|file| {
                file.diagnostics
                    .iter()
                    .map(|diagnostic| (file.path.as_str(), diagnostic.code.as_str()))
            })
            .collect();
        assert_eq!(
            found,
            vec![
                ("/a.cs", "CS0005"),
                ("/a.cs", "CS0003"),
                ("/a.cs", "CS0004"),
                ("/a.cs", "CS0002"),
                ("/b.cs", "CS0001"),
            ]
        );
    }

    fn outcome(exit_code: Option<i32>, errors: usize, warnings: usize) -> BuildOutcome {
        BuildOutcome {
            exit_code,
            errors,
            warnings,
            ..BuildOutcome::default()
        }
    }

    #[test]
    fn build_summary_of_a_clean_build() {
        assert_eq!(build_summary(&outcome(Some(0), 0, 0)), "Build succeeded");
    }

    #[test]
    fn build_summary_with_warnings() {
        assert_eq!(
            build_summary(&outcome(Some(0), 0, 1)),
            "Build succeeded: 1 warning"
        );
        assert_eq!(
            build_summary(&outcome(Some(0), 0, 12)),
            "Build succeeded: 12 warnings"
        );
    }

    #[test]
    fn build_summary_of_a_failed_build() {
        assert_eq!(
            build_summary(&outcome(Some(1), 2, 12)),
            "Build failed: 2 errors, 12 warnings"
        );
        assert_eq!(
            build_summary(&outcome(Some(1), 1, 0)),
            "Build failed: 1 error, 0 warnings"
        );
        assert_eq!(
            build_summary(&outcome(Some(1), 1, 1)),
            "Build failed: 1 error, 1 warning"
        );
        assert_eq!(
            build_summary(&outcome(None, 1, 0)),
            "Build failed: 1 error, 0 warnings"
        );
    }

    #[test]
    fn build_summary_of_a_failed_build_with_an_unattached_error() {
        let with_message = BuildOutcome {
            first_unattached_error: Some("MSB1003: Specify a project or solution file.".into()),
            ..outcome(Some(1), 1, 0)
        };
        assert_eq!(
            build_summary(&with_message),
            "Build failed: 1 error, 0 warnings. MSB1003: Specify a project or solution file."
        );
    }

    #[test]
    fn build_summary_without_any_diagnostic() {
        assert_eq!(
            build_summary(&outcome(Some(1), 0, 0)),
            "Build failed: dotnet build exited with code 1"
        );
        assert_eq!(
            build_summary(&outcome(None, 0, 0)),
            "Build failed: dotnet build exited with code none"
        );
        let with_message = BuildOutcome {
            first_unattached_error: Some("MSB1009: Project file does not exist.".into()),
            ..outcome(Some(1), 0, 0)
        };
        assert_eq!(
            build_summary(&with_message),
            "Build failed: MSB1009: Project file does not exist."
        );
    }

    #[test]
    fn build_summary_says_when_the_previous_problems_are_kept() {
        let kept = BuildOutcome {
            kept_previous: true,
            ..outcome(Some(145), 0, 0)
        };
        assert_eq!(
            build_summary(&kept),
            "Build failed: dotnet build exited with code 145. The problems of the previous build are kept."
        );
    }

    #[test]
    fn build_summary_with_hidden() {
        let hidden_clean = BuildOutcome {
            hidden: 791,
            ..outcome(Some(0), 0, 1374)
        };
        assert_eq!(
            build_summary(&hidden_clean),
            "Build succeeded: 1374 warnings (791 not shown: generated or edited files, or outside this project)"
        );
        let hidden_failed = BuildOutcome {
            hidden: 2,
            ..outcome(Some(1), 1, 0)
        };
        assert_eq!(
            build_summary(&hidden_failed),
            "Build failed: 1 error, 0 warnings (2 not shown: generated or edited files, or outside this project)"
        );
    }

    // TEST stage additions (W7 round 1). SYNTHETIC lines unless a comment says otherwise.

    #[test]
    fn crlf_line_endings_parse_like_lf() {
        let lf = parse("/p/a.cs(3,4): error CS1002: ; expected [/p/a.csproj]");
        let crlf = parse("/p/a.cs(3,4): error CS1002: ; expected [/p/a.csproj]\r");
        assert_eq!(crlf, lf);
        let parsed = parse_build_output(&["/p/a.cs(1,1): warning CS0168: m\r".to_string()]);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].message, "m");
    }

    #[test]
    fn a_path_with_spaces_unicode_and_a_colon_parses() {
        let diagnostic = parse(
            "/p/My Project/Ünï:x/ä.cs(3,4): error CS1002: ¿ expected [/p/My Project/Ü.csproj]",
        );
        assert_eq!(diagnostic.file, "/p/My Project/Ünï:x/ä.cs");
        assert_eq!(diagnostic.position, position(3, 4));
        assert_eq!(diagnostic.message, "¿ expected");
        assert_eq!(
            diagnostic.project.as_deref(),
            Some("/p/My Project/Ü.csproj")
        );
    }

    #[test]
    fn severity_words_inside_the_message_do_not_change_the_severity() {
        let diagnostic = parse(
            "/p/a.cs(1,2): warning CS0618: 'X' is obsolete: error handling moved: error CS1 [/p/a.csproj]",
        );
        assert_eq!(diagnostic.severity, BuildSeverity::Warning);
        assert_eq!(diagnostic.code, "CS0618");
        assert_eq!(
            diagnostic.message,
            "'X' is obsolete: error handling moved: error CS1"
        );
    }

    #[test]
    fn malformed_lines_never_panic_and_are_not_invented_into_diagnostics() {
        for line in [
            "",
            ":",
            ": error ",
            ": error : :",
            "(): error CS0001: m",
            "(1,2): error CS0001: m",
            "a.cs(: error CS0001: m",
            "a.cs(1,2: error CS0001: m",
            "a.cs(,): error CS0001: m",
            "a.cs(1,2,3): error CS0001: m",
            "a.cs(1,2,3,4,5): error CS0001: m",
            "a.cs(-1,2): error CS0001: m",
            "a.cs(1,2): error CS0001",
            "a.cs(1,2): error",
            "é: warning X1: é",
            "é: error é: é",
            "a.cs(1,2): warning CS0001: m [",
            "a.cs(1,2): warning CS0001: m ]",
            "a.cs(1,2): warning CS0001: m []",
            "a.cs(1,2): warning CS0001: m [ ]",
        ] {
            // Only that it returns: the shape of the result of the odd ones is not specified.
            let _ = parse_build_line(line);
            let _ = build_report(parse_build_output(&[line.to_string()]), "/base");
        }
        for line in [
            "",
            ":",
            ": error ",
            "a.cs(1,2): error",
            "a.cs(1,2): error CS0001",
            "Build FAILED.",
        ] {
            assert_eq!(parse_build_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn real_sample_lines_survive_the_whole_pipeline_with_the_documented_counts() {
        // Real: build.sample.log (2 errors, 2 warnings once repeats and `::TargetFramework` go).
        let report = build_report(parse_build_output(&lines(SAMPLE)), "/unused");
        assert_eq!((report.errors, report.warnings), (2, 2));
        assert_eq!(report.files.len(), 1);
        let positions: Vec<_> = report.files[0]
            .diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.code.as_str(),
                    diagnostic
                        .position
                        .map(|position| (position.line, position.column)),
                )
            })
            .collect();
        assert_eq!(
            positions,
            vec![
                ("CS8618", Some((5, 19))),
                ("CS0219", Some((9, 13))),
                ("CS0029", Some((10, 23))),
                ("CS0103", Some((11, 27))),
            ]
        );
    }

    // TEST stage additions (W7 round 2).

    #[test]
    fn the_real_compiler_counts_columns_in_utf16_units() {
        // Real: `dotnet build U.csproj -nologo -v q -tl:off --no-incremental` on a file whose
        // line 3 has `"ñ😀é"` (the emoji is two UTF-16 units, four UTF-8 bytes) before `missing`
        // and line 4 has `"日本語"` (three units, nine bytes) before `absent`. Source:
        // /Users/matheussantos/Projects/zed-dotnet-plan/reports/W7-test-round2/utf/build.log
        let report = build_report(
            parse_build_output(&lines(include_str!("../fixtures/build.utf16.log"))),
            "/unused",
        );

        assert_eq!((report.errors, report.warnings), (2, 2));
        let columns: Vec<_> = report.files[0]
            .diagnostics
            .iter()
            .map(|diagnostic| {
                diagnostic
                    .position
                    .map(|position| (diagnostic.code.as_str(), position.line, position.column))
            })
            .collect();
        // UTF-16 columns: 1-based 32 on line 3 (31 code points, 35 bytes before it) and 31 on line 4.
        assert_eq!(
            columns,
            vec![
                Some(("CS0414", 3, 12)),
                Some(("CS0103", 3, 32)),
                Some(("CS0414", 4, 12)),
                Some(("CS0103", 4, 31)),
            ]
        );
    }

    #[test]
    fn a_relative_path_with_dot_segments_is_joined_without_normalising_it() {
        // SYNTHETIC: MSBuild prints `../Shared/Util.cs` for a linked file of a project.
        let report = build_report(
            vec![parse("../Shared/Util.cs(1,1): warning CS0001: m")],
            "/work/App",
        );
        assert_eq!(report.files[0].path, "/work/App/../Shared/Util.cs");
    }

    #[test]
    fn a_diagnostic_code_with_a_lowercase_prefix_and_a_dash_free_suffix_parses() {
        // SYNTHETIC: analyzer packages print codes such as `xUnit1031`, `CA1822`, `AD0001`.
        for code in ["xUnit1031", "CA1822", "AD0001", "RCS1163", "ASP0019"] {
            let diagnostic = parse(&format!("/p/a.cs(1,1): warning {code}: m [/p/a.csproj]"));
            assert_eq!(diagnostic.code, code);
        }
    }

    // R3. Real fixtures are copies of `zed-dotnet-plan/design/fixtures/R3/<source>`; the scratch
    // solution `design/proof/R3/sample` (App -> Lib -> Core, Multi with net10.0;net11.0) is real
    // `dotnet build -v m` output, one edit per step (see `SOURCES.txt` there).

    // Real: source `target-incremental-noop.v-m.log` (nothing changed, 19 projects).
    const TARGET_NOOP: &str = include_str!("../fixtures/build.target.noop.v-m.log");
    // Real: source `target-incremental-touch-crm.v-m.log` (one source file of CRM touched).
    const TARGET_TOUCH_CRM: &str = include_str!("../fixtures/build.target.touch-crm.v-m.log");
    // Real: source `target-incremental-touch-crm.v-m.dll-mtimes.json`.
    const TARGET_TOUCH_CRM_DLLS: &str =
        include_str!("../fixtures/build.target.touch-crm.dll-mtimes.json");
    // Real printed form, SYNTHETIC text and code: source `sdkwarn-t0-full-with-warning.v-m.log` and
    // `sdkwarn-t1-flag-removed-incremental.v-m.log`.
    const SDK_WARNING_T0: &str = include_str!("../fixtures/build.sdkwarn.t0.log");
    const SDK_WARNING_T1: &str = include_str!("../fixtures/build.sdkwarn.t1.log");

    const SAMPLE_DIRECTORY: &str =
        "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/R3/sample";
    const SDK_WARNING_PROJECT: &str = "/Users/matheussantos/Projects/zed-dotnet-plan/design/proof/R3/sample-sdkwarn/App/App.csproj";

    /// Real: sources `scenarios/s0-full-rebuild` ... `s9-restore-original` (`.log` and `.json`).
    fn scenario(step: usize) -> (&'static str, &'static str) {
        match step {
            0 => (
                include_str!("../fixtures/build.sample.s0.log"),
                include_str!("../fixtures/build.sample.s0.json"),
            ),
            1 => (
                include_str!("../fixtures/build.sample.s1.log"),
                include_str!("../fixtures/build.sample.s1.json"),
            ),
            2 => (
                include_str!("../fixtures/build.sample.s2.log"),
                include_str!("../fixtures/build.sample.s2.json"),
            ),
            3 => (
                include_str!("../fixtures/build.sample.s3.log"),
                include_str!("../fixtures/build.sample.s3.json"),
            ),
            4 => (
                include_str!("../fixtures/build.sample.s4.log"),
                include_str!("../fixtures/build.sample.s4.json"),
            ),
            5 => (
                include_str!("../fixtures/build.sample.s5.log"),
                include_str!("../fixtures/build.sample.s5.json"),
            ),
            6 => (
                include_str!("../fixtures/build.sample.s6.log"),
                include_str!("../fixtures/build.sample.s6.json"),
            ),
            7 => (
                include_str!("../fixtures/build.sample.s7.log"),
                include_str!("../fixtures/build.sample.s7.json"),
            ),
            8 => (
                include_str!("../fixtures/build.sample.s8.log"),
                include_str!("../fixtures/build.sample.s8.json"),
            ),
            _ => (
                include_str!("../fixtures/build.sample.s9.log"),
                include_str!("../fixtures/build.sample.s9.json"),
            ),
        }
    }

    fn sample_projects() -> Vec<String> {
        ["App", "Core", "Lib", "Multi"]
            .iter()
            .map(|name| format!("{SAMPLE_DIRECTORY}/{name}/{name}.csproj"))
            .collect()
    }

    /// The dlls the real build rewrote, from the `dll_mtime_changed` of the json (absolute).
    fn changed_dlls(json: &str, directory: &str) -> Vec<String> {
        let value: serde_json_lenient::Value =
            serde_json_lenient::from_str(json).expect("a scenario json");
        value["dll_mtime_changed"]
            .as_array()
            .expect("dll_mtime_changed")
            .iter()
            .filter_map(|path| path.as_str())
            .map(|path| format!("{directory}/{path}"))
            .collect()
    }

    /// What `BuildProblems` remembers (the raw list and the stamps of the outputs) against a model
    /// of the disk: a counter per rewrite of an output.
    struct Replay {
        known: Vec<BuildDiagnostic>,
        stamps: HashMap<String, u64>,
        disk: HashMap<String, u64>,
        tick: u64,
        projects: Vec<String>,
    }

    impl Replay {
        fn new(projects: Vec<String>) -> Self {
            Self {
                known: Vec::new(),
                stamps: HashMap::new(),
                disk: HashMap::new(),
                tick: 0,
                projects,
            }
        }

        /// Something other than a Zed build rewrote these outputs.
        fn compile_outside(&mut self, paths: &[String]) {
            self.tick += 1;
            for path in paths {
                self.disk.insert(path.clone(), self.tick);
            }
        }

        /// One Zed build whose process rewrites `compiled` while it runs. Returns the states of the
        /// outputs and the unknown projects.
        fn build(
            &mut self,
            log: &str,
            compiled: &[String],
            forced: bool,
            replace_everything: bool,
        ) -> (HashMap<String, OutputState>, Vec<String>) {
            let before: HashMap<String, u64> = self
                .stamps
                .keys()
                .filter_map(|path| Some((path.clone(), *self.disk.get(path)?)))
                .collect();
            self.compile_outside(compiled);
            let outputs = parse_built_outputs(&lines(log));
            let after: HashMap<String, u64> = outputs
                .iter()
                .filter_map(|output| Some((output.path.clone(), *self.disk.get(&output.path)?)))
                .collect();
            let states: HashMap<String, OutputState> = outputs
                .iter()
                .map(|output| {
                    (
                        output.path.clone(),
                        classify_output(
                            self.stamps.get(&output.path),
                            before.get(&output.path),
                            after.get(&output.path),
                        ),
                    )
                })
                .collect();
            let previous = if replace_everything {
                Vec::new()
            } else {
                std::mem::take(&mut self.known)
            };
            let (merged, unknown) = merge_incremental(
                previous,
                parse_build_output(&lines(log)),
                &outputs,
                &states,
                &self.projects,
                forced,
            );
            let report = build_report(merged, "/unused");
            self.known = report
                .files
                .into_iter()
                .flat_map(|file| file.diagnostics)
                .chain(
                    report
                        .unattached
                        .into_iter()
                        .filter(|diagnostic| diagnostic.project.is_some()),
                )
                .collect();
            self.stamps.extend(after);
            (states, unknown)
        }

        fn rebuild_sample(&mut self, step: usize) {
            let (log, _) = scenario(step);
            let everything: Vec<String> = parse_built_outputs(&lines(log))
                .into_iter()
                .map(|output| output.path)
                .collect();
            self.build(log, &everything, true, true);
        }

        fn build_sample(&mut self, step: usize) -> (HashMap<String, OutputState>, Vec<String>) {
            let (log, json) = scenario(step);
            self.build(log, &changed_dlls(json, SAMPLE_DIRECTORY), false, false)
        }
    }

    /// `(path relative to the sample, line, code)`, sorted.
    fn listed(diagnostics: &[BuildDiagnostic]) -> Vec<(String, u32, String)> {
        let mut listed: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic
                        .file
                        .strip_prefix(&format!("{SAMPLE_DIRECTORY}/"))
                        .unwrap_or(&diagnostic.file)
                        .to_string(),
                    diagnostic.position.map_or(0, |position| position.line),
                    diagnostic.code.clone(),
                )
            })
            .collect();
        listed.sort();
        listed
    }

    fn entry(path: &str, line: u32, code: &str) -> (String, u32, String) {
        (path.to_string(), line, code.to_string())
    }

    fn sample_truth() -> Vec<(String, u32, String)> {
        vec![
            entry("Core/Shape.cs", 5, "CS8618"),
            entry("Core/Shape.cs", 9, "CS0168"),
            entry("Lib/Util.cs", 7, "CS0219"),
            entry("Multi/Thing.cs", 5, "CS8618"),
        ]
    }

    fn synthetic_diagnostic(
        file: &str,
        code: &str,
        project: Option<&str>,
        position: Option<BuildPosition>,
    ) -> BuildDiagnostic {
        BuildDiagnostic {
            file: file.to_string(),
            position,
            severity: BuildSeverity::Warning,
            code: code.to_string(),
            message: format!("m {code}"),
            project: project.map(str::to_string),
        }
    }

    fn output(name: &str, path: &str) -> BuiltOutput {
        BuiltOutput {
            project_name: name.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn built_outputs_of_a_noop_build_are_the_nineteen_projects() {
        let outputs = parse_built_outputs(&lines(TARGET_NOOP));

        assert_eq!(outputs.len(), 19);
        assert_eq!(outputs[0].project_name, "VendorSmart.Core.Common");
        assert!(
            outputs[0]
                .path
                .ends_with("/bin/Debug/net11.0/VendorSmart.Core.Common.dll")
        );
        assert!(outputs[0].path.starts_with('/'));
    }

    #[test]
    fn an_output_line_needs_an_absolute_path_a_name_and_no_diagnostic() {
        // Synthetic.
        let outputs = parse_built_outputs(&lines(
            "  Foo -> relative/x.dll\n\
             \x20-> /x.dll\n\
             a.cs(1,1): warning CS0001: a -> /b\n\
             Dir -> /some/dir/\n\
             Name With Space -> /p/Name With Space.dll\n\
             no arrow here",
        ));

        assert_eq!(
            outputs,
            vec![output("Name With Space", "/p/Name With Space.dll")]
        );
    }

    #[test]
    fn a_multi_targeted_project_has_one_output_per_framework() {
        let outputs = parse_built_outputs(&lines(scenario(0).0));

        let multi: Vec<_> = outputs
            .iter()
            .filter(|output| output.project_name == "Multi")
            .map(|output| output.path.rsplit('/').nth(1).unwrap_or_default())
            .collect();
        assert_eq!(multi, vec!["net11.0", "net10.0"]);
    }

    #[test]
    fn merge_keeps_what_did_not_compile() {
        let mut replay = Replay::new(sample_projects());
        replay.rebuild_sample(0);
        assert_eq!(listed(&replay.known), sample_truth());

        let (states, unknown) = replay.build_sample(2);

        assert_eq!(listed(&replay.known), sample_truth());
        assert!(unknown.is_empty());
        let lib = format!("{SAMPLE_DIRECTORY}/Lib/bin/Debug/net11.0/Lib.dll");
        let core = format!("{SAMPLE_DIRECTORY}/Core/bin/Debug/net11.0/Core.dll");
        assert_eq!(states[&lib], OutputState::Compiled);
        assert_eq!(states[&core], OutputState::UpToDate);
    }

    #[test]
    fn merge_drops_the_warning_of_a_project_that_compiled_without_it() {
        let mut replay = Replay::new(sample_projects());
        replay.rebuild_sample(0);

        replay.build_sample(3);

        assert_eq!(
            listed(&replay.known),
            vec![
                entry("Core/Shape.cs", 5, "CS8618"),
                entry("Core/Shape.cs", 9, "CS0168"),
                entry("Multi/Thing.cs", 5, "CS8618"),
            ]
        );
    }

    #[test]
    fn merge_follows_a_public_api_change_through_the_dependents() {
        let mut replay = Replay::new(sample_projects());
        replay.rebuild_sample(0);
        replay.build_sample(3);

        let (states, _) = replay.build_sample(5);

        assert!(
            listed(&replay.known).contains(&entry("Core/Shape.cs", 11, "CS0168")),
            "{:?}",
            listed(&replay.known)
        );
        assert!(!listed(&replay.known).contains(&entry("Core/Shape.cs", 9, "CS0168")));
        for name in ["App", "Core", "Lib"] {
            let dll = format!("{SAMPLE_DIRECTORY}/{name}/bin/Debug/net11.0/{name}.dll");
            assert_eq!(states[&dll], OutputState::Compiled, "{name}");
        }
    }

    #[test]
    fn merge_keeps_the_other_projects_when_one_fails_and_clears_after_the_fix() {
        let mut replay = Replay::new(sample_projects());
        replay.rebuild_sample(0);

        replay.build_sample(6);
        assert_eq!(
            listed(&replay.known),
            vec![
                entry("Core/Shape.cs", 5, "CS8618"),
                entry("Core/Shape.cs", 9, "CS0168"),
                entry("Lib/Util.cs", 7, "CS0219"),
                entry("Lib/Util.cs", 8, "CS0103"),
                entry("Multi/Thing.cs", 5, "CS8618"),
            ]
        );

        replay.build_sample(7);
        assert_eq!(
            listed(&replay.known),
            vec![
                entry("Core/Shape.cs", 5, "CS8618"),
                entry("Core/Shape.cs", 9, "CS0168"),
                entry("Multi/Thing.cs", 5, "CS8618"),
            ]
        );
    }

    #[test]
    fn the_whole_sample_replay_equals_a_full_rebuild_at_the_start_and_the_end() {
        let mut replay = Replay::new(sample_projects());
        replay.rebuild_sample(0);
        for step in 1..=9 {
            let (_, unknown) = replay.build_sample(step);
            assert!(unknown.is_empty(), "step {step}: {unknown:?}");
        }

        assert_eq!(listed(&replay.known), sample_truth());
    }

    #[test]
    fn merge_of_a_partly_changed_multi_targeted_project_keeps_the_old_entries() {
        // Synthetic: one of the two outputs of Multi was rewritten.
        let project = "/s/Multi/Multi.csproj".to_string();
        let net10 = "/s/Multi/bin/Debug/net10.0/Multi.dll";
        let net11 = "/s/Multi/bin/Debug/net11.0/Multi.dll";
        let outputs = vec![output("Multi", net10), output("Multi", net11)];
        let states = HashMap::from([
            (net10.to_string(), OutputState::UpToDate),
            (net11.to_string(), OutputState::Compiled),
        ]);
        let old = synthetic_diagnostic("/s/Multi/Old.cs", "CS0001", Some(&project), position(1, 1));
        let new = synthetic_diagnostic("/s/Multi/New.cs", "CS0002", Some(&project), position(2, 1));

        let (merged, unknown) = merge_incremental(
            vec![old.clone()],
            vec![new.clone()],
            &outputs,
            &states,
            std::slice::from_ref(&project),
            false,
        );

        // A source diagnostic printed for the project means it compiled, so the old entry goes.
        assert_eq!(merged, vec![new]);
        assert!(unknown.is_empty());

        // Nothing printed for the project: the old entry stays next to what the other framework
        // says, and the next Rebuild refreshes it.
        let (merged, unknown) = merge_incremental(
            vec![old.clone()],
            Vec::new(),
            &outputs,
            &states,
            std::slice::from_ref(&project),
            false,
        );
        assert_eq!(merged, vec![old]);
        assert!(unknown.is_empty());
    }

    #[test]
    fn merge_forced_marks_every_project_of_the_build_as_compiled() {
        // Synthetic: a Rebuild of project A of two.
        let a = "/s/A/A.csproj".to_string();
        let b = "/s/B/B.csproj".to_string();
        let outputs = vec![output("A", "/s/A/bin/A.dll")];
        let previous = vec![
            synthetic_diagnostic("/s/A/A.cs", "CS0001", Some(&a), position(1, 1)),
            synthetic_diagnostic("/s/B/B.cs", "CS0002", Some(&b), position(1, 1)),
        ];

        let (merged, unknown) = merge_incremental(
            previous,
            Vec::new(),
            &outputs,
            &HashMap::new(),
            &[a, b],
            true,
        );

        assert_eq!(
            merged.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["CS0002"]
        );
        assert!(unknown.is_empty());
    }

    #[test]
    fn restore_diagnostics_are_replaced_by_every_build_that_names_the_project() {
        // Real: the 38 project-level `NU` diagnostics of the target's no-op build; the previous list
        // is the same diagnostics plus one the build no longer prints.
        let outputs = parse_built_outputs(&lines(TARGET_NOOP));
        let projects: Vec<String> = outputs
            .iter()
            .map(|output| {
                let directory = output
                    .path
                    .split("/bin/")
                    .next()
                    .unwrap_or_default()
                    .to_string();
                format!("{directory}/{}.csproj", output.project_name)
            })
            .collect();
        let current = parse_build_output(&lines(TARGET_NOOP));
        let gone = synthetic_diagnostic(&projects[0], "NU1903", Some(&projects[0]), None);
        // Synthetic: a project outside this build.
        let outside =
            synthetic_diagnostic("/other/B.csproj", "NU1903", Some("/other/B.csproj"), None);
        let states: HashMap<String, OutputState> = outputs
            .iter()
            .map(|output| (output.path.clone(), OutputState::UpToDate))
            .collect();

        let (merged, unknown) = merge_incremental(
            vec![gone.clone(), outside.clone()],
            current.clone(),
            &outputs,
            &states,
            &projects,
            false,
        );

        assert!(!merged.contains(&gone));
        assert!(merged.contains(&outside));
        assert_eq!(merged.len(), current.len() + 1);
        assert!(unknown.is_empty());
    }

    #[test]
    fn a_diagnostic_without_an_owner_is_replaced() {
        // Synthetic: no `[project]` suffix and not a project file.
        let project = "/p/A/A.csproj".to_string();
        let previous = vec![synthetic_diagnostic(
            "/p/A/A.cs",
            "CS0001",
            None,
            position(1, 1),
        )];

        let (merged, _) = merge_incremental(
            previous,
            Vec::new(),
            &[],
            &HashMap::new(),
            &[project],
            false,
        );

        assert!(merged.is_empty());
    }

    #[test]
    fn a_sdk_targets_warning_is_owned_by_its_project() {
        let first = parse_build_output(&lines(SDK_WARNING_T0));
        assert_eq!(first.len(), 2);
        assert_eq!(owner(&first[0]), Some(SDK_WARNING_PROJECT));
        let mut replay = Replay::new(vec![SDK_WARNING_PROJECT.to_string()]);
        let dll = SDK_WARNING_PROJECT.replace("App.csproj", "bin/Debug/net11.0/App.dll");
        replay.build(SDK_WARNING_T0, std::slice::from_ref(&dll), true, true);
        assert_eq!(replay.known.len(), 1);

        replay.build(SDK_WARNING_T1, &[], false, false);

        assert!(replay.known.is_empty(), "{:?}", replay.known);
    }

    #[test]
    fn a_targets_diagnostic_of_a_project_outside_the_build_stays() {
        // Synthetic: the same warning with another project's suffix while only A is in scope.
        let a = "/p/A/A.csproj".to_string();
        let b = "/p/B/B.csproj".to_string();
        let previous = vec![synthetic_diagnostic(
            "/sdk/Microsoft.Common.CurrentVersion.targets",
            "MSB3277",
            Some(&b),
            None,
        )];
        let outputs = vec![output("A", "/p/A/bin/A.dll")];
        let states = HashMap::from([("/p/A/bin/A.dll".to_string(), OutputState::UpToDate)]);

        let (merged, _) = merge_incremental(
            previous.clone(),
            Vec::new(),
            &outputs,
            &states,
            &[a, b],
            false,
        );

        assert_eq!(merged, previous);
    }

    #[test]
    fn an_unattached_diagnostic_of_an_up_to_date_project_stays() {
        // Synthetic: `CSC : warning CS8032` of A while only B compiled.
        let a = "/p/A/A.csproj".to_string();
        let b = "/p/B/B.csproj".to_string();
        let owned = synthetic_diagnostic("CSC", "CS8032", Some(&a), None);
        let ownerless = synthetic_diagnostic("CSC", "CS8032", None, None);
        let outputs = vec![output("A", "/p/A/bin/A.dll"), output("B", "/p/B/bin/B.dll")];
        let states = HashMap::from([
            ("/p/A/bin/A.dll".to_string(), OutputState::UpToDate),
            ("/p/B/bin/B.dll".to_string(), OutputState::Compiled),
        ]);

        let (merged, _) = merge_incremental(
            vec![owned.clone(), ownerless],
            Vec::new(),
            &outputs,
            &states,
            &[a, b],
            false,
        );

        assert_eq!(merged, vec![owned]);
    }

    #[test]
    fn a_tool_diagnostic_is_no_evidence_that_the_project_compiled() {
        // Synthetic: a custom target prints `MSBUILD : warning MSB9999` on every build, also when
        // CoreCompile was skipped.
        let a = "/p/A/A.csproj".to_string();
        let kept = synthetic_diagnostic(
            "/p/A/A.cs",
            "CS0168",
            Some(&a),
            Some(BuildPosition {
                line: 1,
                column: 1,
                end: None,
            }),
        );
        let tool = synthetic_diagnostic("MSBUILD", "MSB9999", Some(&a), None);
        let outputs = vec![output("A", "/p/A/bin/A.dll")];
        let states = HashMap::from([("/p/A/bin/A.dll".to_string(), OutputState::UpToDate)]);

        let (merged, unknown) = merge_incremental(
            vec![kept.clone()],
            vec![tool.clone()],
            &outputs,
            &states,
            std::slice::from_ref(&a),
            false,
        );

        assert_eq!(merged, vec![kept, tool]);
        assert!(unknown.is_empty());
    }

    #[test]
    fn classify_output_covers_the_table() {
        assert_eq!(
            classify_output(None, Some(&1), Some(&2)),
            OutputState::Unknown
        );
        assert_eq!(
            classify_output::<u64>(None, None, Some(&2)),
            OutputState::Unknown
        );
        assert_eq!(
            classify_output(Some(&1), None, Some(&2)),
            OutputState::Compiled
        );
        assert_eq!(
            classify_output(Some(&1), Some(&1), Some(&2)),
            OutputState::Compiled
        );
        assert_eq!(
            classify_output(Some(&1), Some(&1), Some(&1)),
            OutputState::UpToDate
        );
        assert_eq!(
            classify_output(Some(&1), Some(&2), Some(&2)),
            OutputState::Unknown
        );
        assert_eq!(
            classify_output(Some(&1), Some(&1), None),
            OutputState::Unknown
        );
        assert_eq!(
            classify_output(Some(&1), None, Some(&1)),
            OutputState::UpToDate
        );
    }

    #[test]
    fn merge_returns_the_unknown_projects() {
        let projects = sample_projects();
        let outputs = parse_built_outputs(&lines(scenario(1).0));
        let states: HashMap<String, OutputState> = outputs
            .iter()
            .map(|output| (output.path.clone(), OutputState::Unknown))
            .collect();
        let previous = parse_build_output(&lines(scenario(0).0));
        let previous = build_report(previous, "/unused")
            .files
            .into_iter()
            .flat_map(|file| file.diagnostics)
            .collect::<Vec<_>>();

        let (merged, unknown) = merge_incremental(
            previous.clone(),
            parse_build_output(&lines(scenario(1).0)),
            &outputs,
            &states,
            &projects,
            false,
        );

        assert_eq!(listed(&merged), sample_truth());
        assert_eq!(unknown, projects);

        let (_, unknown) = merge_incremental(
            previous.clone(),
            parse_build_output(&lines(scenario(1).0)),
            &outputs,
            &states,
            &projects,
            true,
        );
        assert!(unknown.is_empty());

        // A project that printed a source diagnostic compiled, whatever its outputs say.
        let (_, unknown) = merge_incremental(
            previous,
            parse_build_output(&lines(scenario(2).0)),
            &outputs,
            &states,
            &projects,
            false,
        );
        assert!(!unknown.contains(&format!("{SAMPLE_DIRECTORY}/Lib/Lib.csproj")));
        assert_eq!(unknown.len(), 3);
    }

    #[test]
    fn a_partly_unknown_multi_targeted_project_is_unknown() {
        // Synthetic: one output compiled, the other unknown.
        let project = "/s/Multi/Multi.csproj".to_string();
        let outputs = vec![
            output("Multi", "/s/Multi/bin/net10.0/Multi.dll"),
            output("Multi", "/s/Multi/bin/net11.0/Multi.dll"),
        ];
        let states = HashMap::from([
            (
                "/s/Multi/bin/net10.0/Multi.dll".to_string(),
                OutputState::Compiled,
            ),
            (
                "/s/Multi/bin/net11.0/Multi.dll".to_string(),
                OutputState::Unknown,
            ),
        ]);

        let (_, unknown) = merge_incremental(
            Vec::new(),
            Vec::new(),
            &outputs,
            &states,
            std::slice::from_ref(&project),
            false,
        );

        assert_eq!(unknown, vec![project]);
    }

    #[test]
    fn build_summary_says_how_many_projects_are_unknown() {
        let mut outcome = outcome(Some(0), 0, 38);
        assert_eq!(build_summary(&outcome), "Build succeeded: 38 warnings");

        outcome.unknown_projects = 1;
        assert_eq!(
            build_summary(&outcome),
            "Build succeeded: 38 warnings. 1 project was built outside this list or not seen before, so its warnings may be missing: Rebuild to refresh."
        );

        outcome.unknown_projects = 19;
        outcome.hidden = 3;
        assert_eq!(
            build_summary(&outcome),
            "Build succeeded: 38 warnings. 19 projects were built outside this list or not seen before, so their warnings may be missing: Rebuild to refresh. (3 not shown: generated or edited files, or outside this project)"
        );

        outcome.kept_previous = true;
        outcome.hidden = 0;
        assert_eq!(
            build_summary(&outcome),
            "Build succeeded: 38 warnings. The problems of the previous build are kept. 19 projects were built outside this list or not seen before, so their warnings may be missing: Rebuild to refresh."
        );
    }

    #[test]
    fn an_output_of_two_same_named_projects_maps_by_directory() {
        // Synthetic: `A/Tests/Tests.csproj` and `B/Tests/Tests.csproj`; the output lies under B.
        let a = "/s/A/Tests/Tests.csproj".to_string();
        let b = "/s/B/Tests/Tests.csproj".to_string();
        let outputs = vec![output("Tests", "/s/B/Tests/bin/Debug/net11.0/Tests.dll")];
        let states = HashMap::from([(
            "/s/B/Tests/bin/Debug/net11.0/Tests.dll".to_string(),
            OutputState::Compiled,
        )]);
        let previous = vec![
            synthetic_diagnostic("/s/A/Tests/A.cs", "CS0001", Some(&a), position(1, 1)),
            synthetic_diagnostic("/s/B/Tests/B.cs", "CS0002", Some(&b), position(1, 1)),
        ];

        let (merged, _) =
            merge_incremental(previous, Vec::new(), &outputs, &states, &[a, b], false);

        assert_eq!(
            merged.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["CS0001"]
        );

        // An output under neither directory is ignored, so the project is not compiled.
        let outputs = vec![output("Tests", "/elsewhere/Tests.dll")];
        let (merged, _) = merge_incremental(
            merged,
            Vec::new(),
            &outputs,
            &HashMap::new(),
            &[
                "/s/A/Tests/Tests.csproj".to_string(),
                "/s/B/Tests/Tests.csproj".to_string(),
            ],
            false,
        );
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn build_report_keeps_the_project_of_a_repeat() {
        // Synthetic: the same diagnostic printed first without and then with the suffix.
        let report = build_report(
            parse_build_output(&lines(
                "/p/a.cs(1,2): warning CS0001: m\n\
                 /p/a.cs(1,2): warning CS0001: m [/p/x.csproj]",
            )),
            "/p",
        );

        assert_eq!(report.warnings, 1);
        assert_eq!(
            report.files[0].diagnostics[0].project.as_deref(),
            Some("/p/x.csproj")
        );
    }

    #[test]
    fn the_target_touch_build_prints_only_the_project_that_compiled() {
        let diagnostics = parse_build_output(&lines(TARGET_TOUCH_CRM));
        let distinct: HashSet<_> = diagnostics.iter().map(identity).collect();
        let crm: Vec<_> = distinct
            .iter()
            .filter(|(_, _, _, code, _)| code.starts_with("CS"))
            .collect();

        assert_eq!(distinct.len(), 160);
        assert_eq!(crm.len(), 121);
        assert!(
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code.starts_with("CS"))
                .all(|diagnostic| owner(diagnostic)
                    .is_some_and(|project| project.ends_with("/VendorSmart.Core.CRM.csproj")))
        );
        assert_eq!(parse_built_outputs(&lines(TARGET_TOUCH_CRM)).len(), 19);
        let changed = changed_dlls(TARGET_TOUCH_CRM_DLLS, "/t");
        assert_eq!(
            changed,
            vec!["/t/VendorSmart.Core.CRM/bin/Debug/net11.0/VendorSmart.Core.CRM.dll"]
        );
    }

    /// Run with `dn test dotnet -- --ignored`. The full rebuild log is 1.9 MB and is not copied into
    /// the fork; `R3_TARGET_REBUILD_LOG` overrides its path.
    #[test]
    #[ignore = "reads the 1.9 MB full rebuild log of the target, which is not in the fork"]
    fn the_real_target_touch_build_gives_the_full_list_back() {
        // Real: sources `target-rebuild.v-m.log` (Rebuild Solution of zed-dotnet-target, 2165
        // distinct diagnostics) and the touch and no-op builds copied above.
        let path = std::env::var("R3_TARGET_REBUILD_LOG")
            .unwrap_or_else(|_| format!("{PLAN}/design/fixtures/R3/target-rebuild.v-m.log"));
        let rebuild =
            std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
        let outputs = parse_built_outputs(&lines(&rebuild));
        assert_eq!(outputs.len(), 19);
        let projects: Vec<String> = outputs
            .iter()
            .map(|output| {
                let directory = output.path.split("/bin/").next().unwrap_or_default();
                format!("{directory}/{}.csproj", output.project_name)
            })
            .collect();
        let up_to_date = |except: Option<&str>| -> HashMap<String, OutputState> {
            outputs
                .iter()
                .map(|output| {
                    let state = if except.is_some_and(|name| output.project_name == name) {
                        OutputState::Compiled
                    } else {
                        OutputState::UpToDate
                    };
                    (output.path.clone(), state)
                })
                .collect()
        };
        let (full, unknown) = merge_incremental(
            Vec::new(),
            parse_build_output(&lines(&rebuild)),
            &outputs,
            &up_to_date(None),
            &projects,
            true,
        );
        let full = build_report(full, "/unused");
        assert_eq!(
            full.files
                .iter()
                .map(|file| file.diagnostics.len())
                .sum::<usize>(),
            2165
        );
        assert!(unknown.is_empty());
        let full: Vec<BuildDiagnostic> = full
            .files
            .into_iter()
            .flat_map(|file| file.diagnostics)
            .collect();
        let identities = |diagnostics: &[BuildDiagnostic]| -> HashSet<_> {
            diagnostics.iter().map(identity).collect()
        };

        let touch_outputs = parse_built_outputs(&lines(TARGET_TOUCH_CRM));
        let (merged, unknown) = merge_incremental(
            full.clone(),
            parse_build_output(&lines(TARGET_TOUCH_CRM)),
            &touch_outputs,
            &up_to_date(Some("VendorSmart.Core.CRM")),
            &projects,
            false,
        );
        let merged = build_report(merged, "/unused");
        let merged: Vec<BuildDiagnostic> = merged
            .files
            .into_iter()
            .flat_map(|file| file.diagnostics)
            .collect();
        assert_eq!(merged.len(), 2165);
        assert_eq!(identities(&merged), identities(&full));
        assert!(unknown.is_empty());

        let noop_outputs = parse_built_outputs(&lines(TARGET_NOOP));
        let (after_noop, unknown) = merge_incremental(
            merged.clone(),
            parse_build_output(&lines(TARGET_NOOP)),
            &noop_outputs,
            &up_to_date(None),
            &projects,
            false,
        );
        let after_noop = build_report(after_noop, "/unused");
        assert_eq!(
            after_noop
                .files
                .iter()
                .map(|file| file.diagnostics.len())
                .sum::<usize>(),
            2165
        );
        assert!(unknown.is_empty());

        // CRM compiled outside the list: unknown, the list stays.
        let mut crm_unknown = up_to_date(None);
        for output in &noop_outputs {
            if output.project_name == "VendorSmart.Core.CRM" {
                crm_unknown.insert(output.path.clone(), OutputState::Unknown);
            }
        }
        let (kept, unknown) = merge_incremental(
            merged,
            parse_build_output(&lines(TARGET_NOOP)),
            &noop_outputs,
            &crm_unknown,
            &projects,
            false,
        );
        assert_eq!(
            build_report(kept, "/unused")
                .files
                .iter()
                .map(|file| file.diagnostics.len())
                .sum::<usize>(),
            2165
        );
        assert_eq!(unknown.len(), 1);
        assert!(unknown[0].ends_with("/VendorSmart.Core.CRM/VendorSmart.Core.CRM.csproj"));

        // The first build of a session: an empty list, every output unknown.
        let every_unknown: HashMap<String, OutputState> = noop_outputs
            .iter()
            .map(|output| (output.path.clone(), OutputState::Unknown))
            .collect();
        let (first, unknown) = merge_incremental(
            Vec::new(),
            parse_build_output(&lines(TARGET_NOOP)),
            &noop_outputs,
            &every_unknown,
            &projects,
            false,
        );
        let first = build_report(first, "/unused");
        assert_eq!(
            first
                .files
                .iter()
                .map(|file| file.diagnostics.len())
                .sum::<usize>(),
            38
        );
        assert_eq!(unknown.len(), 19);
    }

    #[test]
    fn command_arguments_are_documented() {
        assert_eq!(
            build_command_arguments(BuildCommand::Build, "/p/S.slnx"),
            vec!["build", "/p/S.slnx", "-nologo", "-v", "m", "-tl:off"]
        );
        assert_eq!(
            build_command_arguments(BuildCommand::Rebuild, "/p/S.slnx"),
            vec![
                "build",
                "/p/S.slnx",
                "-nologo",
                "-v",
                "m",
                "-tl:off",
                "--no-incremental"
            ]
        );
        assert_eq!(
            build_command_arguments(BuildCommand::Clean, "/p/S.slnx"),
            vec!["clean", "/p/S.slnx", "-nologo", "-v", "m", "-tl:off"]
        );
    }

    #[test]
    fn clean_summary_names_the_exit_code() {
        assert_eq!(clean_summary(Some(0)), "Clean succeeded");
        assert_eq!(
            clean_summary(Some(1)),
            "Clean failed: dotnet clean exited with code 1"
        );
        assert_eq!(
            clean_summary(None),
            "Clean failed: dotnet clean did not report an exit code"
        );
    }
    // Added by the TEST stage (round 2): malformed and degenerate input of the merge and the
    // output parser. All synthetic.
    #[test]
    fn built_outputs_survive_crlf_and_trailing_blanks_and_reject_directories() {
        let parsed = parse_built_outputs(&lines(
            "  A -> /p/A/bin/A.dll\r\n  B ->   /p/B/bin/B.dll   \r\n  C -> /p/C/bin/\r\n  D -> \r\n  -> /p/E.dll\r\n",
        ));
        let names: Vec<&str> = parsed.iter().map(|o| o.project_name.as_str()).collect();
        assert_eq!(names, ["A", "B"]);
        assert_eq!(parsed[1].path, "/p/B/bin/B.dll");
    }

    #[test]
    fn merge_with_nothing_at_all_returns_nothing() {
        let (merged, unknown) =
            merge_incremental(Vec::new(), Vec::new(), &[], &HashMap::new(), &[], false);
        assert!(merged.is_empty());
        assert!(unknown.is_empty());
    }

    #[test]
    fn an_output_without_a_state_is_unknown_and_keeps_the_entries() {
        let project = "/p/A/A.csproj".to_string();
        let previous = vec![synthetic_diagnostic(
            "/p/A/A.cs",
            "CS0001",
            Some(&project),
            position(1, 1),
        )];

        let (merged, unknown) = merge_incremental(
            previous.clone(),
            Vec::new(),
            &[output("A", "/p/A/bin/A.dll")],
            &HashMap::new(),
            std::slice::from_ref(&project),
            false,
        );

        assert_eq!(merged, previous);
        assert_eq!(unknown, vec![project]);
    }

    #[test]
    fn an_output_that_no_project_file_claims_is_ignored() {
        let project = "/p/A/A.csproj".to_string();
        let previous = vec![synthetic_diagnostic(
            "/p/A/A.cs",
            "CS0001",
            Some(&project),
            position(1, 1),
        )];
        let mut states = HashMap::new();
        states.insert("/elsewhere/Z/bin/Z.dll".to_string(), OutputState::Compiled);

        let (merged, unknown) = merge_incremental(
            previous.clone(),
            Vec::new(),
            &[output("Z", "/elsewhere/Z/bin/Z.dll")],
            &states,
            &[project],
            false,
        );

        assert_eq!(merged, previous);
        assert!(unknown.is_empty());
    }
}
