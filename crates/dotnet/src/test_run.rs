use std::collections::HashMap;

use crate::{
    BuildDiagnostic, BuildSeverity, ListedTest, Outcome, TestResult, TestState, parse_build_output,
    parse_list_tests,
};

/// `dotnet test <project> --list-tests`: with `build` false it reads the existing binaries
/// (`--no-build`), with `build` true it builds first (restores too), which is what makes a project
/// that was never built discoverable. `--tl:off` keeps the terminal logger from rewriting output.
pub fn test_list_arguments(project_path: &str, build: bool) -> Vec<String> {
    let mut arguments = vec![
        "test".to_string(),
        project_path.to_string(),
        "--list-tests".to_string(),
        "--tl:off".to_string(),
    ];
    if !build {
        arguments.push("--no-build".to_string());
    }
    arguments
}

/// Which test runner `dotnet test` uses in a directory, which decides its options and what it prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRunner {
    VsTest,
    /// `"test": { "runner": "Microsoft.Testing.Platform" }` in `global.json`.
    TestingPlatform,
}

/// The runner the nearest `global.json` selects; VSTest without one, or when it names no runner.
pub fn test_runner(global_json: Option<&str>) -> TestRunner {
    #[derive(serde::Deserialize)]
    struct GlobalJson {
        test: Option<Test>,
    }
    #[derive(serde::Deserialize)]
    struct Test {
        runner: Option<String>,
    }
    let runner = global_json
        .and_then(|text| serde_json_lenient::from_str::<GlobalJson>(text).ok())
        .and_then(|global| global.test)
        .and_then(|test| test.runner);
    match runner.as_deref() {
        Some("Microsoft.Testing.Platform") => TestRunner::TestingPlatform,
        _ => TestRunner::VsTest,
    }
}

/// The environment variables a debug run adds. The Testing Platform takes `--debug` instead.
pub fn test_debug_environment(runner: TestRunner) -> &'static [(&'static str, &'static str)] {
    match runner {
        TestRunner::VsTest => &[("VSTEST_HOST_DEBUG", "1")],
        TestRunner::TestingPlatform => &[],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestBuildMode {
    /// Full restore + build (`dotnet test`).
    Build,
    /// Build using existing restore assets (`dotnet test --no-restore`).
    BuildNoRestore,
    /// Run existing binaries without building (`dotnet test --no-build`).
    NoBuild,
}

/// `dotnet test` with the two loggers the explorer reads: the console logger at `normal` verbosity
/// prints one `Passed|Failed|Skipped <name> [<time>]` line per finished test while the run is going,
/// and the TRX logger writes the details (message, stack trace, output) when it ends. The TRX file
/// name carries the target framework (`LogFilePrefix`), so a project with several frameworks writes
/// one file each instead of overwriting one. `filter` is one argv value, never passed through a
/// shell. Debugging sets the environment variable `VSTEST_HOST_DEBUG=1`; it adds no argument.
///
/// The Testing Platform has no loggers: xunit v3 writes the TRX with `--report-xunit-trx`, and
/// `--output Detailed` prints one `passed|failed|skipped <name>` line per finished test.
/// `--debug` makes the test program wait for a debugger.
pub fn test_run_arguments(
    project_path: &str,
    filter: Option<&str>,
    build: bool,
    results_directory: &str,
) -> Vec<String> {
    let mode = if build {
        TestBuildMode::Build
    } else {
        TestBuildMode::NoBuild
    };
    test_run_arguments_with_mode(
        project_path,
        filter,
        mode,
        results_directory,
        TestRunner::VsTest,
        false,
    )
}

pub fn test_run_arguments_with_mode(
    project_path: &str,
    filter: Option<&str>,
    mode: TestBuildMode,
    results_directory: &str,
    runner: TestRunner,
    debug: bool,
) -> Vec<String> {
    let mut arguments = vec![
        "test".to_string(),
        project_path.to_string(),
        "--tl:off".to_string(),
    ];
    match mode {
        TestBuildMode::Build => {}
        TestBuildMode::BuildNoRestore => arguments.push("--no-restore".to_string()),
        TestBuildMode::NoBuild => arguments.push("--no-build".to_string()),
    }
    if let Some(filter) = filter {
        arguments.push("--filter".to_string());
        arguments.push(filter.to_string());
    }
    match runner {
        TestRunner::VsTest => arguments.extend([
            "--logger".to_string(),
            "trx;LogFilePrefix=zed".to_string(),
            "--logger".to_string(),
            "console;verbosity=normal".to_string(),
        ]),
        TestRunner::TestingPlatform => {
            arguments.extend([
                "--report-xunit-trx".to_string(),
                "--output".to_string(),
                "Detailed".to_string(),
                "--no-progress".to_string(),
                "--no-ansi".to_string(),
            ]);
            if debug {
                arguments.push("--debug".to_string());
            }
        }
    }
    arguments.extend([
        "--results-directory".to_string(),
        results_directory.to_string(),
    ]);
    arguments
}

/// Whether MSBuild output indicates `--no-restore` failed because NuGet assets are missing or
/// stale and a full restore is needed.
pub fn needs_restore_fallback(output: &[String]) -> bool {
    output.iter().any(|line| {
        line.contains("NETSDK1004")
            || line.contains("project.assets.json")
            || line.contains("NuGet package restore")
    })
}

/// One finished test as the console logger prints it. `state` is `Passed`, `Failed` or `Skipped`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressLine {
    pub state: TestState,
    /// Equals `ListedTest::display_name` and the TRX `testName`.
    pub test_name: String,
}

/// `  Passed Ns.Class.Method(arg: 1) [5 ms]`: exactly two spaces, the outcome word, the display
/// name, and a time in brackets that ends the line. The error blocks that follow a failed test
/// (`  Error Message:`, `  Stack Trace:`) and the summary (`     Passed: 7`) do not match.
/// A test may print a line like this itself; the TRX read at the end settles every state.
///
/// The Testing Platform prints `passed Ns.Class.Method(arg: 1) (5ms)` from the first column, and
/// `skipped Ns.Class.Method` with no time.
pub fn parse_progress_line(line: &str) -> Option<ProgressLine> {
    let line = line.trim_end_matches(['\r', '\n']);
    let Some(rest) = line.strip_prefix("  ") else {
        return parse_testing_platform_progress_line(line);
    };
    let (state, rest) = [
        ("Passed ", TestState::Passed),
        ("Failed ", TestState::Failed),
        ("Skipped ", TestState::Skipped),
    ]
    .into_iter()
    .find_map(|(word, state)| rest.strip_prefix(word).map(|rest| (state, rest)))?;
    let (name, time) = rest.rsplit_once(" [")?;
    let time = time.strip_suffix(']')?;
    let is_time = time.chars().any(|character| character.is_ascii_digit())
        && time
            .chars()
            .all(|character| character.is_ascii_digit() || " <.,dhms".contains(character));
    (is_time && !name.is_empty()).then(|| ProgressLine {
        state,
        test_name: name.to_string(),
    })
}

fn parse_testing_platform_progress_line(line: &str) -> Option<ProgressLine> {
    if let Some(name) = line.strip_prefix("skipped ") {
        return (!name.is_empty()).then(|| ProgressLine {
            state: TestState::Skipped,
            test_name: name.to_string(),
        });
    }
    let (state, rest) = [
        ("passed ", TestState::Passed),
        ("failed ", TestState::Failed),
    ]
    .into_iter()
    .find_map(|(word, state)| line.strip_prefix(word).map(|rest| (state, rest)))?;
    let (name, time) = rest.rsplit_once(" (")?;
    let time = time.strip_suffix(')')?;
    let is_time = time.chars().any(|character| character.is_ascii_digit())
        && time
            .chars()
            .all(|character| character.is_ascii_digit() || " dhms".contains(character));
    (is_time && !name.is_empty()).then(|| ProgressLine {
        state,
        test_name: name.to_string(),
    })
}

/// The line `dotnet test` prints when the build is done and the tests start (`Test run for` from
/// VSTest, `Running tests from` from the Testing Platform): everything before it is restore and
/// build output.
pub fn is_test_run_start(line: &str) -> bool {
    line.starts_with("Test run for ") || line.starts_with("Running tests from ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryFailure {
    /// `--list-tests --no-build` printed no list: nothing is built (or restored) yet. The tree shows
    /// a "Build to discover" action instead of the output.
    NeedsBuild,
    /// The list was asked for with a build and there is still none: the text is the build errors, or
    /// the last lines of the output.
    Failed(String),
}

/// The tests of a `test_list_arguments` run, from every line it printed (stdout and stderr together).
pub fn parse_discovery(
    output: &[String],
    built_first: bool,
) -> Result<Vec<ListedTest>, DiscoveryFailure> {
    if let Ok(tests) = parse_list_tests(&output.join("\n")) {
        return Ok(tests);
    }
    if !built_first {
        return Err(DiscoveryFailure::NeedsBuild);
    }
    let errors = build_errors(output);
    let message = if errors.is_empty() {
        let mut tail: Vec<&str> = output
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .rev()
            .take(5)
            .collect();
        tail.reverse();
        tail.join("\n")
    } else {
        errors.join("\n")
    };
    Err(DiscoveryFailure::Failed(message))
}

/// The compiler and MSBuild errors of a failed build, each once (MSBuild prints them again in its
/// summary), in the order they appeared.
pub fn build_errors(output: &[String]) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    for line in output {
        let line = line.trim();
        if line.contains(": error ") && !errors.iter().any(|seen| seen == line) {
            errors.push(line.to_string());
        }
    }
    errors
}

/// Why a finished `dotnet test` is an error: what the banner of the panel is titled after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunFailureKind {
    /// The build before the tests failed.
    BuildFailed,
    /// The test host died after the tests started.
    HostCrashed,
    /// The tests started and no result was reported.
    NoResults,
    /// `dotnet test` stopped before the tests started and printed no compiler error.
    NotStarted,
    /// The run ended but the file with its results could not be read.
    ResultsUnreadable,
}

impl RunFailureKind {
    pub fn title(self) -> &'static str {
        match self {
            RunFailureKind::BuildFailed => "Build failed",
            RunFailureKind::HostCrashed => "Test host crashed",
            RunFailureKind::NoResults => "The run reported no results",
            RunFailureKind::NotStarted => "The tests did not start",
            RunFailureKind::ResultsUnreadable => "The results could not be read",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    pub kind: RunFailureKind,
    /// One line, the reason.
    pub message: String,
    /// The compiler errors of a failed build, each once, in order, with their file and position.
    pub errors: Vec<BuildDiagnostic>,
}

/// Why a finished `dotnet test` run is an error, or `None` when it is not. Failing tests exit with
/// 1 too, so a non-zero exit alone is not an error: before the first `Test run for` line it is a
/// failed build; after it, a run that reported no result at all is (a crashed test host that had
/// reported nothing writes a TRX with no result). A run with results is an error only when the CLI
/// says the host was aborted: a host that crashes after some tests reported still leaves those
/// results in the TRX, and the tests after the crash never ran. `tests_started` is false when the
/// CLI prints its start line in another language. A `None` exit code (killed by a signal) counts as
/// non-zero; the caller does not ask about a run it cancelled.
pub fn run_failure(
    output: &[String],
    tests_started: bool,
    exit_code: Option<i32>,
    result_count: usize,
) -> Option<RunFailure> {
    if exit_code == Some(0) || ran_zero_tests(output, exit_code) {
        return None;
    }
    // A TRX with results proves the tests ran, whatever language the "Test run for" line is in.
    if result_count > 0 {
        return host_aborted(output).map(host_crash);
    }
    let code = exit_code.map_or_else(|| "none".to_string(), |code| code.to_string());
    if !tests_started {
        let errors = compiler_errors(output);
        return Some(match build_errors(output).first() {
            Some(error) => RunFailure {
                kind: RunFailureKind::BuildFailed,
                message: format!("Build failed: {}", strip_project_suffix(error)),
                errors,
            },
            None => RunFailure {
                kind: RunFailureKind::NotStarted,
                message: format!("dotnet test stopped before the tests started (exit code {code})"),
                errors,
            },
        });
    }
    Some(match host_aborted(output) {
        Some(line) => host_crash(line),
        None => RunFailure {
            kind: RunFailureKind::NoResults,
            message: format!("The test run ended without results (exit code {code})"),
            errors: Vec::new(),
        },
    })
}

/// The line `dotnet test` prints at the end of a run whose test host died. The Testing Platform
/// has its own exit codes, and reports any other as not recognized.
pub fn is_host_abort(line: &str) -> bool {
    line.contains("The active test run was aborted")
        || line.contains("The exit code is not recognized")
}

const ZERO_TESTS_RAN: &str = "Test run summary: Zero tests ran";

/// The Testing Platform exits with 8 when the filter matched nothing; VSTest exits with 0.
fn ran_zero_tests(output: &[String], exit_code: Option<i32>) -> bool {
    exit_code == Some(8) && output.iter().any(|line| line.trim() == ZERO_TESTS_RAN)
}

fn host_aborted(output: &[String]) -> Option<&str> {
    output
        .iter()
        .map(String::as_str)
        .find(|line| is_host_abort(line))
}

/// What a run that finished without error and reported no test result says: the CLI's own line when
/// it printed one (`No test matches the given testcase filter ...`), else the exit code. The caller
/// asks only about a run it did not cancel and whose results it read.
pub fn no_tests_ran_message(output: &[String], exit_code: Option<i32>) -> String {
    output
        .iter()
        .map(|line| line.trim())
        .find(|line| {
            line.starts_with("No test matches the given testcase filter") || *line == ZERO_TESTS_RAN
        })
        .map(|line| {
            line.strip_prefix("Test run summary: ")
                .unwrap_or(line)
                .to_string()
        })
        .unwrap_or_else(|| {
            let code = exit_code.map_or_else(|| "none".to_string(), |code| code.to_string());
            format!("dotnet test ended (exit code {code}) and reported no test result")
        })
}

fn host_crash(line: &str) -> RunFailure {
    RunFailure {
        kind: RunFailureKind::HostCrashed,
        message: line.trim().to_string(),
        errors: Vec::new(),
    }
}

/// The errors of `output` that have a file, each once (MSBuild prints them again in its summary).
pub fn compiler_errors(output: &[String]) -> Vec<BuildDiagnostic> {
    let mut errors: Vec<BuildDiagnostic> = Vec::new();
    for diagnostic in parse_build_output(output) {
        if diagnostic.severity == BuildSeverity::Error && !errors.contains(&diagnostic) {
            errors.push(diagnostic);
        }
    }
    errors
}

/// The command line of one `dotnet` process as a shell would take it, so that it can be pasted into
/// a terminal: the environment variables the run adds first, then the program and its arguments;
/// an argument with anything but letters, digits and `_@%+=:,./-` is single-quoted.
pub fn command_line(program: &str, environment: &[(&str, &str)], arguments: &[String]) -> String {
    fn quoted(argument: &str) -> String {
        let is_plain = !argument.is_empty()
            && argument.chars().all(|character| {
                character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character)
            });
        if is_plain {
            argument.to_string()
        } else {
            format!("'{}'", argument.replace('\'', "'\\''"))
        }
    }
    environment
        .iter()
        .map(|(name, value)| format!("{name}={}", quoted(value)))
        .chain(std::iter::once(program.to_string()))
        .chain(arguments.iter().map(|argument| quoted(argument)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// MSBuild ends an error line with ` [<project path>]`.
fn strip_project_suffix(error: &str) -> &str {
    match error.rsplit_once(" [") {
        Some((message, suffix)) if suffix.ends_with(']') => message,
        _ => error,
    }
}

/// One result per test name. A project with several target frameworks reports every test once per
/// framework: a failure in any framework is a failure, else a pass in any is a pass, else skipped.
pub fn merge_results(results: Vec<TestResult>) -> HashMap<String, TestResult> {
    fn rank(outcome: &Outcome) -> u8 {
        match outcome {
            Outcome::Failed => 3,
            Outcome::Passed => 2,
            Outcome::Skipped => 1,
            Outcome::Other(_) => 0,
        }
    }
    let mut merged: HashMap<String, TestResult> = HashMap::new();
    for result in results {
        match merged.get(&result.test_name) {
            Some(existing) if rank(&existing.outcome) >= rank(&result.outcome) => {}
            _ => {
                merged.insert(result.test_name.clone(), result);
            }
        }
    }
    merged
}

/// A source file and 1-based line a stack frame points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub path: String,
    pub line: u32,
}

/// One line of a stack trace; `location` is set when the line ends in ` in <path>:line <n>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackFrame {
    pub text: String,
    pub location: Option<SourceLocation>,
}

/// Splits a .NET stack trace into lines and finds the `in <path>:line <n>` part of each. The path
/// may contain spaces and a drive letter, so the text is split at the LAST ` in ` and the LAST
/// `:line `. Lines of other shapes (`--- End of stack trace ---`, frames without source) keep their
/// text and have no location.
pub fn stack_frames(stack_trace: &str) -> Vec<StackFrame> {
    stack_trace
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty())
        .map(|line| StackFrame {
            text: line.trim_start().to_string(),
            location: source_location(line),
        })
        .collect()
}

fn source_location(line: &str) -> Option<SourceLocation> {
    let (_, after_in) = line.rsplit_once(" in ")?;
    let (path, number) = after_in.rsplit_once(":line ")?;
    let line_number: u32 = number.trim().parse().ok()?;
    (!path.is_empty() && line_number > 0).then(|| SourceLocation {
        path: path.to_string(),
        line: line_number,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::parse_trx;

    // Real: `dotnet test VendorSmart.Core.Api.UnitTest --no-build --tl:off --filter
    // "FullyQualifiedName~VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest." --logger
    // "trx;LogFileName=run.trx" --logger "console;verbosity=normal"` in zed-dotnet-target.
    // Source: zed-dotnet-plan/design/fixtures/W4/run.UnitTest.phone.console-normal.stdout.txt and
    // run.UnitTest.phone.trx (SOURCES.txt has the commands).
    const PHONE_CONSOLE: &str =
        include_str!("../fixtures/run.UnitTest.phone.console-normal.stdout.txt");
    const PHONE_TRX: &str = include_str!("../fixtures/run.UnitTest.phone.trx");
    // Real: the whole unit-test project, same loggers (1144 tests, 20 s).
    // Source: design/fixtures/W4/run.UnitTest.all.nobuild.lines.txt
    const UNIT_ALL_CONSOLE: &str = include_str!("../fixtures/run.UnitTest.all.nobuild.lines.txt");
    const UNIT_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
    // Real: one test with a build first (restore + build output before `Test run for`).
    const WITH_BUILD: &str = include_str!("../fixtures/run.UnitTest.one-test-with-build.lines.txt");
    // SYNTHETIC project design/fixtures/W4/synthetic-explorer-project: passes, failures with stack
    // traces and captured output, a skip, a theory with one failing row, a custom DisplayName.
    const OUTCOMES_CONSOLE: &str = include_str!("../fixtures/run.synthetic.outcomes.lines.txt");
    const OUTCOMES_TRX: &str = include_str!("../fixtures/run.synthetic.outcomes.trx");
    // SYNTHETIC: a project that does not compile.
    const BROKEN_BUILD: &str = include_str!("../fixtures/run.synthetic-broken-build.lines.txt");
    // Real run of zed-dotnet-plan/fixtures/TestsDemo with two source files broken in a copy: two
    // errors with files and positions, one warning, no `Test run for` line and no TRX.
    const DEMO_BROKEN_BUILD: &str =
        include_str!("../fixtures/run.TestsDemo-broken-build.lines.txt");
    // SYNTHETIC: a test calls Environment.FailFast; the host dies and the TRX has no result.
    const HOST_CRASH: &str = include_str!("../fixtures/run.synthetic-host-crash.lines.txt");
    const HOST_CRASH_TRX: &str = include_str!("../fixtures/run.synthetic-host-crash.trx");
    // Real `dotnet test` output of a SYNTHETIC project (one test passes, then the next crashes the
    // host); its source is zed-dotnet-plan/reports/R1-scrutiny/crash-after-pass.
    const CRASH_AFTER_PASS: &str =
        include_str!("../fixtures/run.synthetic-crash-after-pass.lines.txt");
    const CRASH_AFTER_PASS_TRX: &str =
        include_str!("../fixtures/run.synthetic-crash-after-pass.trx");
    // SYNTHETIC: a project that targets net10.0 and net11.0, one TRX per framework.
    const MULTI_NET10: &str = include_str!("../fixtures/run.synthetic-multitarget.net10.trx");
    const MULTI_NET11: &str = include_str!("../fixtures/run.synthetic-multitarget.net11.trx");

    fn progress(text: &str) -> Vec<ProgressLine> {
        text.lines().filter_map(parse_progress_line).collect()
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    // Real: zed-dotnet-plan/design/proof/R6/work/mtp-probe (xunit.v3 4.0.4, net11.0, global.json with the
    // Microsoft.Testing.Platform runner), captured 2026-12-09; zed-dotnet-plan/design/fixtures/R6/SOURCES.txt
    // has the commands.
    const MTP_GLOBAL_JSON: &str = include_str!("../fixtures/global.Mtp.json");
    const MTP_LIST: &str = include_str!("../fixtures/list-tests.Mtp.stdout.txt");
    const MTP_RUN: &str = include_str!("../fixtures/run.Mtp.all.lines.txt");
    const MTP_TRX: &str = include_str!("../fixtures/run.Mtp.all.trx");
    const MTP_NO_MATCH: &str = include_str!("../fixtures/run.Mtp.no-match.lines.txt");
    const MTP_NO_MATCH_TRX: &str = include_str!("../fixtures/run.Mtp.no-match.trx");
    const MTP_CRASH: &str = include_str!("../fixtures/run.Mtp.crash.lines.txt");

    #[test]
    fn the_runner_comes_from_global_json() {
        assert_eq!(
            test_runner(Some(MTP_GLOBAL_JSON)),
            TestRunner::TestingPlatform
        );
        assert_eq!(test_runner(None), TestRunner::VsTest);
        assert_eq!(
            test_runner(Some(r#"{ "sdk": { "version": "11.0.100" } }"#)),
            TestRunner::VsTest
        );
        assert_eq!(test_runner(Some("not json")), TestRunner::VsTest);
    }

    #[test]
    fn testing_platform_run_arguments_ask_for_the_trx_and_one_line_per_test() {
        assert_eq!(
            test_run_arguments_with_mode(
                "/w/T/T.csproj",
                Some("FullyQualifiedName~A.B."),
                TestBuildMode::NoBuild,
                "/tmp/r",
                TestRunner::TestingPlatform,
                true,
            ),
            [
                "test",
                "/w/T/T.csproj",
                "--tl:off",
                "--no-build",
                "--filter",
                "FullyQualifiedName~A.B.",
                "--report-xunit-trx",
                "--output",
                "Detailed",
                "--no-progress",
                "--no-ansi",
                "--debug",
                "--results-directory",
                "/tmp/r",
            ]
        );
        assert_eq!(test_debug_environment(TestRunner::TestingPlatform), []);
        assert_eq!(
            test_debug_environment(TestRunner::VsTest),
            [("VSTEST_HOST_DEBUG", "1")]
        );
    }

    #[test]
    fn testing_platform_progress_lines_name_the_tests_of_the_trx() {
        let progress = progress(MTP_RUN);
        let states: Vec<(TestState, &str)> = progress
            .iter()
            .map(|line| (line.state, line.test_name.as_str()))
            .collect();
        assert_eq!(
            states,
            [
                (TestState::Passed, "Mtp.Probe.OtherTests.Passes"),
                (
                    TestState::Failed,
                    "Mtp.Probe.SampleTests.Fails_WithExpectedActual"
                ),
                (
                    TestState::Failed,
                    "Mtp.Probe.SampleTests.Theory_OneFails(a: 2, b: 3)"
                ),
                (
                    TestState::Passed,
                    "Mtp.Probe.SampleTests.Theory_OneFails(a: 1, b: 1)"
                ),
                (
                    TestState::Failed,
                    "Mtp.Probe.SampleTests.Throws_FromNestedCall"
                ),
                (TestState::Passed, "Mtp.Probe.SampleTests.Slow_Test"),
                (
                    TestState::Passed,
                    "Mtp.Probe.SampleTests.Passes_AndWritesOutput"
                ),
                (TestState::Skipped, "Mtp.Probe.SampleTests.Skipped_Test"),
            ]
        );
        let from_trx: HashSet<String> = parse_trx(MTP_TRX)
            .unwrap()
            .into_iter()
            .map(|result| result.test_name)
            .collect();
        let from_console: HashSet<String> =
            progress.into_iter().map(|line| line.test_name).collect();
        assert_eq!(from_console, from_trx);
        assert!(MTP_RUN.lines().any(is_test_run_start));
    }

    #[test]
    fn testing_platform_list_is_read() {
        let tests = parse_discovery(&lines(MTP_LIST), false).unwrap();
        let names: Vec<&str> = tests
            .iter()
            .map(|test| test.display_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Mtp.Probe.SampleTests.Passes_AndWritesOutput",
                "Mtp.Probe.SampleTests.Fails_WithExpectedActual",
                "Mtp.Probe.SampleTests.Throws_FromNestedCall",
                "Mtp.Probe.SampleTests.Skipped_Test",
                "Mtp.Probe.SampleTests.Slow_Test",
                "Mtp.Probe.SampleTests.Theory_OneFails(a: 1, b: 1)",
                "Mtp.Probe.SampleTests.Theory_OneFails(a: 2, b: 3)",
                "Mtp.Probe.OtherTests.Passes",
            ]
        );
    }

    #[test]
    fn testing_platform_trx_carries_what_the_tests_printed() {
        let results = parse_trx(MTP_TRX).unwrap();
        let failed = results
            .iter()
            .find(|result| result.test_name == "Mtp.Probe.SampleTests.Fails_WithExpectedActual")
            .unwrap();
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(failed.stdout.as_deref(), Some("about to fail"));
        assert!(
            failed
                .message
                .as_deref()
                .unwrap()
                .starts_with("Assert.Equal() Failure: Strings differ")
        );
    }

    #[test]
    fn testing_platform_failing_tests_are_not_a_run_failure() {
        let results = parse_trx(MTP_TRX).unwrap();
        assert_eq!(
            run_failure(&lines(MTP_RUN), true, Some(2), results.len()),
            None
        );
    }

    #[test]
    fn testing_platform_filter_that_matches_nothing_is_not_a_run_failure() {
        assert_eq!(parse_trx(MTP_NO_MATCH_TRX).unwrap().len(), 0);
        let output = lines(MTP_NO_MATCH);
        assert_eq!(run_failure(&output, true, Some(8), 0), None);
        assert_eq!(no_tests_ran_message(&output, Some(8)), "Zero tests ran");
    }

    #[test]
    fn testing_platform_host_crash_is_reported() {
        let output = lines(MTP_CRASH);
        let failure = run_failure(&output, true, Some(134), 0).unwrap();
        assert_eq!(failure.kind, RunFailureKind::HostCrashed);
        assert_eq!(
            failure.message,
            "Test run completed with non-success exit code: 134. The exit code is not recognized. See: https://aka.ms/testingplatform/exitcodes"
        );
    }

    #[test]
    fn list_arguments_read_the_binaries_or_build_first() {
        assert_eq!(
            test_list_arguments("/w/T/T.csproj", false),
            [
                "test",
                "/w/T/T.csproj",
                "--list-tests",
                "--tl:off",
                "--no-build"
            ]
        );
        assert_eq!(
            test_list_arguments("/w/T/T.csproj", true),
            ["test", "/w/T/T.csproj", "--list-tests", "--tl:off"]
        );
    }

    #[test]
    fn run_arguments_carry_both_loggers_and_the_filter_as_one_value() {
        assert_eq!(
            test_run_arguments(
                "/w/T/T.csproj",
                Some("FullyQualifiedName~A.B.|FullyQualifiedName=C"),
                true,
                "/tmp/r"
            ),
            [
                "test",
                "/w/T/T.csproj",
                "--tl:off",
                "--filter",
                "FullyQualifiedName~A.B.|FullyQualifiedName=C",
                "--logger",
                "trx;LogFilePrefix=zed",
                "--logger",
                "console;verbosity=normal",
                "--results-directory",
                "/tmp/r",
            ]
        );
        let without_filter = test_run_arguments("/w/T/T.csproj", None, false, "/tmp/r");
        assert!(without_filter.contains(&"--no-build".to_string()));
        assert!(!without_filter.contains(&"--filter".to_string()));
    }

    #[test]
    fn real_class_run_gives_thirteen_passed_lines_named_like_the_trx() {
        let lines = progress(PHONE_CONSOLE);
        assert_eq!(lines.len(), 13);
        assert!(lines.iter().all(|line| line.state == TestState::Passed));
        let from_trx: HashSet<String> = parse_trx(PHONE_TRX)
            .unwrap()
            .into_iter()
            .map(|result| result.test_name)
            .collect();
        let from_console: HashSet<String> = lines.into_iter().map(|line| line.test_name).collect();
        assert_eq!(from_console, from_trx);
    }

    #[test]
    fn real_full_run_gives_one_progress_line_per_listed_test() {
        let listed: HashSet<String> = parse_list_tests(UNIT_LIST)
            .unwrap()
            .into_iter()
            .map(|test| test.display_name)
            .collect();
        let lines = progress(UNIT_ALL_CONSOLE);
        assert_eq!(lines.len(), 1144);
        let reported: HashSet<String> = lines.into_iter().map(|line| line.test_name).collect();
        assert_eq!(reported, listed);
    }

    #[test]
    fn synthetic_run_counts_outcomes_and_ignores_error_blocks_and_the_summary() {
        let lines = progress(OUTCOMES_CONSOLE);
        let count = |outcome| lines.iter().filter(|line| line.state == outcome).count();
        assert_eq!(count(TestState::Passed), 7);
        assert_eq!(count(TestState::Failed), 3);
        assert_eq!(count(TestState::Skipped), 1);
        assert!(lines.iter().any(|line| line.test_name == "A readable name"));
        assert!(lines.iter().any(|line| line.test_name
            == "Synthetic.Explorer.OutcomeTests.TheoryFailsOnSecondRow(value: 2)"
            && line.state == TestState::Failed));
    }

    #[test]
    fn progress_line_edge_cases() {
        let parse = |line| parse_progress_line(line).map(|line| (line.state, line.test_name));
        assert_eq!(
            parse("  Passed Ns.C.M(x: \"[1 ms]\") [2 ms]"),
            Some((TestState::Passed, "Ns.C.M(x: \"[1 ms]\")".to_string()))
        );
        assert_eq!(
            parse("  Failed A [1 m 3 s]\r"),
            Some((TestState::Failed, "A".to_string()))
        );
        assert_eq!(
            parse("  Skipped A [< 1 ms]"),
            Some((TestState::Skipped, "A".to_string()))
        );
        assert_eq!(
            parse("  Passed A [1,5 s]"),
            Some((TestState::Passed, "A".to_string()))
        );
        for rejected in [
            "  Passed A",
            "  Passed A [abc]",
            "  Passed A []",
            "  Passed  [1 ms]",
            " Passed A [1 ms]",
            "    Passed A [1 ms]",
            "Passed A [1 ms]",
            "  Error Message:",
            "     Passed: 7",
            "  Passed",
            "",
        ] {
            assert_eq!(parse(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn the_test_phase_starts_at_the_test_run_line() {
        let start = WITH_BUILD.lines().position(is_test_run_start).unwrap();
        assert!(start > 20, "restore and build output comes first: {start}");
        assert!(
            WITH_BUILD
                .lines()
                .take(start)
                .all(|line| parse_progress_line(line).is_none())
        );
        assert!(
            WITH_BUILD
                .lines()
                .skip(start)
                .any(|line| parse_progress_line(line).is_some())
        );
    }

    #[test]
    fn build_errors_of_a_real_failed_build() {
        let errors = build_errors(&lines(BROKEN_BUILD));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("error CS0029"), "{errors:?}");
        assert_eq!(build_errors(&lines(WITH_BUILD)), Vec::<String>::new());
    }

    // Real: `dotnet test --list-tests` of a project that is restored but was never built, with
    // `--no-build` (stdout and stderr), and with a build; SYNTHETIC projects in
    // design/fixtures/W4/synthetic-{restored-unbuilt,never-restored,broken-build}-project.
    const UNBUILT_STDOUT: &str =
        include_str!("../fixtures/list-tests.synthetic-restored-unbuilt.stdout.txt");
    const UNBUILT_STDERR: &str =
        include_str!("../fixtures/list-tests.synthetic-restored-unbuilt.stderr.txt");
    const NEVER_RESTORED: &str =
        include_str!("../fixtures/list-tests.synthetic-never-restored.stdout.txt");
    const UNBUILT_WITH_BUILD: &str =
        include_str!("../fixtures/list-tests.synthetic-restored-unbuilt.with-build.stdout.txt");
    const BROKEN_LIST_WITH_BUILD: &str =
        include_str!("../fixtures/list-tests.synthetic-broken-build.with-build.stdout.txt");
    const MULTITARGET_LIST: &str =
        include_str!("../fixtures/list-tests.synthetic-multitarget.stdout.txt");

    #[test]
    fn discovery_of_a_real_list() {
        let tests = parse_discovery(&lines(UNIT_LIST), false).unwrap();
        assert_eq!(tests.len(), 1144);
    }

    #[test]
    fn discovery_without_binaries_needs_a_build() {
        let output = lines(&format!("{UNBUILT_STDOUT}\n{UNBUILT_STDERR}"));
        assert_eq!(
            parse_discovery(&output, false),
            Err(DiscoveryFailure::NeedsBuild)
        );
        assert_eq!(
            parse_discovery(&lines(NEVER_RESTORED), false),
            Err(DiscoveryFailure::NeedsBuild)
        );
        assert_eq!(
            parse_discovery(&[], false),
            Err(DiscoveryFailure::NeedsBuild)
        );
    }

    #[test]
    fn discovery_with_a_build_reads_the_list_after_the_build_output() {
        let tests = parse_discovery(&lines(UNBUILT_WITH_BUILD), true).unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].display_name, "Synthetic.Unbuilt.T.A");
    }

    #[test]
    fn discovery_after_a_failed_build_reports_the_errors() {
        let Err(DiscoveryFailure::Failed(message)) =
            parse_discovery(&lines(BROKEN_LIST_WITH_BUILD), true)
        else {
            panic!("expected a failure");
        };
        assert!(message.contains("error CS0029"), "{message}");
        let Err(DiscoveryFailure::Failed(message)) = parse_discovery(&lines("one\n\ntwo"), true)
        else {
            panic!("expected a failure");
        };
        assert_eq!(message, "one\ntwo");
    }

    #[test]
    fn discovery_of_two_frameworks_lists_each_test_once() {
        let tests = parse_discovery(&lines(MULTITARGET_LIST), false).unwrap();
        assert_eq!(tests.len(), 3);
    }

    #[test]
    fn build_errors_are_listed_once_in_order() {
        let output = lines(
            "a.cs(1,1): error CS1 [x]\n  warning\nb.cs(2,2): error CS2 [x]\na.cs(1,1): error CS1 [x]\n",
        );
        assert_eq!(build_errors(&output).len(), 2);
    }

    #[test]
    fn merge_results_of_two_frameworks_is_one_result_per_name() {
        let mut results = parse_trx(MULTI_NET10).unwrap();
        results.extend(parse_trx(MULTI_NET11).unwrap());
        assert_eq!(results.len(), 6);
        let merged = merge_results(results);
        assert_eq!(merged.len(), 3);
        assert!(
            merged
                .values()
                .all(|result| result.outcome == Outcome::Passed)
        );
    }

    #[test]
    fn merge_results_failure_beats_pass_beats_skip() {
        let result = |outcome: Outcome, message: &str| TestResult {
            test_name: "N".to_string(),
            outcome,
            duration: std::time::Duration::ZERO,
            message: Some(message.to_string()),
            stack_trace: None,
            stdout: None,
            stderr: None,
            started: None,
            output_bytes_dropped: 0,
        };
        for (first, second, expected) in [
            (Outcome::Passed, Outcome::Failed, Outcome::Failed),
            (Outcome::Failed, Outcome::Passed, Outcome::Failed),
            (Outcome::Skipped, Outcome::Passed, Outcome::Passed),
            (Outcome::Passed, Outcome::Skipped, Outcome::Passed),
            (
                Outcome::Other("Weird".into()),
                Outcome::Skipped,
                Outcome::Skipped,
            ),
        ] {
            let merged = merge_results(vec![result(first, "first"), result(second, "second")]);
            assert_eq!(merged["N"].outcome, expected);
        }
        let merged = merge_results(vec![
            result(Outcome::Failed, "net10"),
            result(Outcome::Failed, "net11"),
        ]);
        assert_eq!(merged["N"].message.as_deref(), Some("net10"));
    }

    #[test]
    fn run_failure_of_a_failed_build_names_the_first_error() {
        let failure = run_failure(&lines(BROKEN_BUILD), false, Some(1), 0).unwrap();
        assert_eq!(failure.kind, RunFailureKind::BuildFailed);
        let message = failure.message;
        assert!(message.starts_with("Build failed: "), "{message}");
        assert!(message.contains("error CS0029"), "{message}");
        assert!(!message.ends_with(']'), "{message}");
    }

    #[test]
    fn run_failure_of_a_failed_build_lists_each_compiler_error_with_its_position() {
        let failure = run_failure(&lines(DEMO_BROKEN_BUILD), false, Some(1), 0).unwrap();
        assert_eq!(failure.kind, RunFailureKind::BuildFailed);
        let found: Vec<(String, u32, u32, &str)> = failure
            .errors
            .iter()
            .map(|error| {
                let position = error.position.unwrap();
                (
                    error.file.rsplit('/').next().unwrap().to_string(),
                    position.line,
                    position.column,
                    error.code.as_str(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("Broken.cs".to_string(), 5, 35, "CS0029"),
                ("Broken.cs".to_string(), 6, 37, "CS0103"),
                ("SampleTests.cs".to_string(), 20, 22, "CS0029"),
                ("SampleTests.cs".to_string(), 21, 28, "CS1503"),
            ],
            "the warning CS0168 is not an error"
        );
        assert!(
            failure.message.starts_with("Build failed: ")
                && failure.message.contains("Broken.cs(5,35)"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn run_failure_errors_are_listed_once_when_the_output_repeats_them() {
        let mut output = lines(DEMO_BROKEN_BUILD);
        output.extend(lines(DEMO_BROKEN_BUILD));
        let failure = run_failure(&output, false, Some(1), 0).unwrap();
        assert_eq!(failure.errors.len(), 4);
    }

    #[test]
    fn the_titles_name_the_failure() {
        assert_eq!(RunFailureKind::BuildFailed.title(), "Build failed");
        assert_eq!(RunFailureKind::HostCrashed.title(), "Test host crashed");
        assert_eq!(
            RunFailureKind::ResultsUnreadable.title(),
            "The results could not be read"
        );
    }

    #[test]
    fn command_line_quotes_what_a_shell_would_split() {
        let arguments: Vec<String> = test_run_arguments(
            "/w/My Project/T.csproj",
            Some("FullyQualifiedName~A.B.|FullyQualifiedName=C(1)"),
            false,
            "/tmp/r",
        );
        let expected = [
            "dotnet",
            "test",
            "'/w/My Project/T.csproj'",
            "--tl:off",
            "--no-build",
            "--filter",
            "'FullyQualifiedName~A.B.|FullyQualifiedName=C(1)'",
            "--logger",
            "'trx;LogFilePrefix=zed'",
            "--logger",
            "'console;verbosity=normal'",
            "--results-directory",
            "/tmp/r",
        ]
        .join(" ");
        assert_eq!(command_line("dotnet", &[], &arguments), expected);
        assert_eq!(
            command_line(
                "dotnet",
                &[("VSTEST_HOST_DEBUG", "1")],
                &["it's".to_string(), String::new()]
            ),
            "VSTEST_HOST_DEBUG=1 dotnet 'it'\\''s' ''"
        );
    }

    #[test]
    fn run_failure_of_a_crashed_host_names_the_abort_reason() {
        assert_eq!(parse_trx(HOST_CRASH_TRX).unwrap().len(), 0);
        let output = lines(HOST_CRASH);
        assert!(output.iter().any(|line| is_test_run_start(line)));
        let failure = run_failure(&output, true, Some(1), 0).unwrap();
        assert_eq!(failure.kind, RunFailureKind::HostCrashed);
        let message = failure.message;
        assert!(
            message
                .starts_with("The active test run was aborted. Reason: Test host process crashed"),
            "{message}"
        );
    }

    #[test]
    fn run_failure_of_a_host_that_crashed_after_some_tests_reported_is_still_a_crash() {
        let results = parse_trx(CRASH_AFTER_PASS_TRX).unwrap();
        assert_eq!(results.len(), 1, "the TRX keeps the test that passed");
        let failure = run_failure(&lines(CRASH_AFTER_PASS), true, Some(1), results.len()).unwrap();
        assert_eq!(failure.kind, RunFailureKind::HostCrashed);
        assert!(
            failure
                .message
                .starts_with("The active test run was aborted. Reason: Test host process crashed"),
            "{}",
            failure.message
        );
        assert_eq!(
            run_failure(&lines(CRASH_AFTER_PASS), true, Some(0), 1),
            None,
            "a clean exit is never an error"
        );
    }

    // REAL: `dotnet test` of fixtures/TestsDemo with a filter that matches nothing (exit 0, TRX total="0").
    const NO_MATCH: &str = include_str!("../fixtures/run.TestsDemo.no-match.lines.txt");
    const NO_MATCH_TRX: &str = include_str!("../fixtures/run.TestsDemo.no-match.trx");

    #[test]
    fn a_run_whose_filter_matched_nothing_names_the_filter() {
        assert_eq!(parse_trx(NO_MATCH_TRX).unwrap().len(), 0);
        let message = no_tests_ran_message(&lines(NO_MATCH), Some(0));
        assert!(
            message.starts_with(
                "No test matches the given testcase filter `FullyQualifiedName~Nope.Nothing` in "
            ),
            "{message}"
        );
    }

    #[test]
    fn a_run_that_reported_nothing_and_printed_no_reason_gives_the_exit_code() {
        assert_eq!(
            no_tests_ran_message(&lines("Test run for x"), Some(0)),
            "dotnet test ended (exit code 0) and reported no test result"
        );
    }

    #[test]
    fn only_the_abort_line_is_a_host_abort() {
        assert!(is_host_abort(
            "The active test run was aborted. Reason: Test host process crashed"
        ));
        assert!(!is_host_abort("Test run for x.dll"));
    }

    #[test]
    fn run_failure_is_none_for_failing_tests_a_clean_exit_and_a_run_that_has_results() {
        let output = lines(OUTCOMES_CONSOLE);
        assert_eq!(run_failure(&output, true, Some(1), 11), None);
        assert_eq!(run_failure(&output, true, Some(0), 0), None);
        assert_eq!(run_failure(&lines(BROKEN_BUILD), false, Some(0), 0), None);
    }

    #[test]
    fn run_failure_is_none_for_a_run_with_results_even_if_its_start_line_was_not_recognised() {
        // The real start line under DOTNET_CLI_UI_LANGUAGE=pt-BR is "Execucao de teste para ...dll".
        let output = lines(OUTCOMES_CONSOLE);
        assert_eq!(run_failure(&output, false, Some(1), 11), None);
        assert!(run_failure(&output, false, Some(1), 0).is_some());
    }

    #[test]
    fn run_failure_without_a_known_error_or_reason_gives_the_exit_code() {
        assert_eq!(
            run_failure(&lines("restoring"), false, Some(2), 0)
                .map(|failure| failure.message)
                .as_deref(),
            Some("dotnet test stopped before the tests started (exit code 2)")
        );
        assert_eq!(
            run_failure(&lines("Test run for x"), true, Some(1), 0)
                .map(|failure| failure.message)
                .as_deref(),
            Some("The test run ended without results (exit code 1)")
        );
        assert_eq!(
            run_failure(&[], true, None, 0)
                .map(|failure| failure.message)
                .as_deref(),
            Some("The test run ended without results (exit code none)")
        );
    }

    #[test]
    fn stack_frames_of_a_real_failure_locate_the_source_line() {
        let results = parse_trx(OUTCOMES_TRX).unwrap();
        let failed = results
            .iter()
            .find(|result| result.test_name.ends_with("FailsWithMessageAndStack"))
            .unwrap();
        let frames = stack_frames(failed.stack_trace.as_deref().unwrap());
        assert!(frames.len() >= 2);
        let location = frames[0].location.as_ref().unwrap();
        assert!(
            location
                .path
                .ends_with("/synthetic-explorer-project/ExplorerTests.cs"),
            "{location:?}"
        );
        assert_eq!(location.line, 16);
        assert!(
            frames[0]
                .text
                .starts_with("at Synthetic.Explorer.OutcomeTests.FailsWithMessageAndStack()")
        );
        assert!(frames[1..].iter().all(|frame| frame.location.is_none()));
    }

    #[test]
    fn stack_frames_edge_cases() {
        let trace = "   at A.B() in C:\\src\\My Project\\File.cs:line 41\r\n\
                     --- End of stack trace from previous location ---\r\n\
                     \r\n\
                     at X.Y() in /home/a b/in c/File.cs:line 7\n\
                     at P.Q() in /x/File.cs:line 0\n\
                     at R.S() in /x/File.cs\n\
                     at T.U(String in) in /x/File.cs:line nine";
        let frames = stack_frames(trace);
        assert_eq!(frames.len(), 6);
        assert_eq!(
            frames[0].location,
            Some(SourceLocation {
                path: "C:\\src\\My Project\\File.cs".into(),
                line: 41
            })
        );
        assert_eq!(frames[1].location, None);
        assert_eq!(
            frames[2].location,
            Some(SourceLocation {
                path: "/home/a b/in c/File.cs".into(),
                line: 7
            })
        );
        assert!(frames[3..].iter().all(|frame| frame.location.is_none()));
        assert_eq!(
            frames[0].text,
            "at A.B() in C:\\src\\My Project\\File.cs:line 41"
        );
        assert_eq!(stack_frames(""), Vec::new());
    }

    // SYNTHETIC: shell-special characters in a path or a filter.
    #[test]
    fn command_line_quotes_dollar_backtick_glob_tilde_newline_and_semicolon() {
        for argument in [
            "/w/$HOME/T.csproj",
            "/w/`id`/T.csproj",
            "/w/*/T.csproj",
            "~/T.csproj",
            "/w/a\nb/T.csproj",
            "a;b",
            "a&b",
            "a>b",
            "a#b",
            "a!b",
            "a\"b",
            "a\\b",
        ] {
            let line = command_line("dotnet", &[], &[argument.to_string()]);
            assert!(
                line.starts_with("dotnet '") && line.ends_with('\''),
                "{argument:?} -> {line}"
            );
        }
        assert_eq!(
            command_line("dotnet", &[("A", "b c")], &["x".to_string()]),
            "A='b c' dotnet x"
        );
        assert_eq!(command_line("dotnet", &[], &[]), "dotnet");
    }

    #[test]
    fn run_arguments_with_mode_and_restore_fallback() {
        assert_eq!(
            test_run_arguments_with_mode(
                "/w/T/T.csproj",
                None,
                TestBuildMode::BuildNoRestore,
                "/tmp/r",
                TestRunner::VsTest,
                false,
            ),
            [
                "test",
                "/w/T/T.csproj",
                "--tl:off",
                "--no-restore",
                "--logger",
                "trx;LogFilePrefix=zed",
                "--logger",
                "console;verbosity=normal",
                "--results-directory",
                "/tmp/r",
            ]
        );
        assert!(needs_restore_fallback(&[
            "error NETSDK1004: Assets file '/w/T/obj/project.assets.json' not found. Run a NuGet package restore to generate this file.".to_string()
        ]));
        assert!(needs_restore_fallback(&[
            "Please run a NuGet package restore first".to_string()
        ]));
        assert!(!needs_restore_fallback(&[
            "error CS1002: ; expected".to_string()
        ]));
    }
}
