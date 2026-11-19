use std::collections::HashSet;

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
    let mut seen = HashSet::new();
    let mut report = BuildReport::default();
    let mut by_file: std::collections::BTreeMap<String, Vec<BuildDiagnostic>> =
        std::collections::BTreeMap::new();
    for mut diagnostic in diagnostics {
        let attachable = is_attachable(&diagnostic.file);
        if attachable {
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
        if !seen.insert(key) {
            continue;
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

/// `["build", target, "-nologo", "-v", "q", "-tl:off", "--no-incremental"]`. An incremental build
/// does not print the warnings of a project it skips, which would empty the problem list after a
/// build that changed nothing.
pub fn build_problems_arguments(target: &str) -> Vec<String> {
    [
        "build",
        target,
        "-nologo",
        "-v",
        "q",
        "-tl:off",
        "--no-incremental",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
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

    #[test]
    fn build_arguments_are_documented() {
        assert_eq!(
            build_problems_arguments("/p/S.slnx"),
            vec![
                "build",
                "/p/S.slnx",
                "-nologo",
                "-v",
                "q",
                "-tl:off",
                "--no-incremental"
            ]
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
}
