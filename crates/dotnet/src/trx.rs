use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::xml::{attribute, attribute_map, local_name, push_text_event, strip_bom};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestResult {
    /// Equals `ListedTest::display_name`.
    pub test_name: String,
    pub outcome: Outcome,
    pub duration: Duration,
    /// `Output/ErrorInfo/Message`. For a skipped test this is the skip reason.
    pub message: Option<String>,
    /// `Output/ErrorInfo/StackTrace`.
    pub stack_trace: Option<String>,
    /// `Output/StdOut` of the result itself, not the run-level one.
    pub stdout: Option<String>,
    /// `Output/StdErr` of the result itself.
    pub stderr: Option<String>,
    /// The `startTime` attribute as written (`2026-11-20T10:41:31.3642790-03:00`, local time).
    pub started: Option<String>,
    /// Bytes of `stdout` and `stderr` that were cut because a field passed `MAX_CAPTURED_BYTES`; the
    /// start of the text is what goes.
    pub output_bytes_dropped: usize,
}

/// The most text kept of one result's `StdOut` or of its `StdErr`: the END of it, which is where a
/// log says what went wrong.
pub const MAX_CAPTURED_BYTES: usize = 1024 * 1024;

impl TestResult {
    /// `10:41:31`, the time of day in `started`.
    pub fn started_clock(&self) -> Option<&str> {
        self.started.as_deref()?.split_once('T')?.1.get(..8)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Skipped,
    /// An outcome the TRX schema has that this crate does not map, as written.
    Other(String),
}

impl Outcome {
    fn from_trx(outcome: &str) -> Outcome {
        match outcome {
            "Passed" | "PassedButRunAborted" => Outcome::Passed,
            "Failed" | "Error" | "Timeout" | "Aborted" | "Disconnected" => Outcome::Failed,
            "NotExecuted" | "NotRunnable" => Outcome::Skipped,
            other => Outcome::Other(other.to_string()),
        }
    }
}

#[derive(Clone, Copy)]
enum TextField {
    Message,
    StackTrace,
    StdOut,
    StdErr,
    /// xunit v3 on the Testing Platform writes what a test printed here, one element per write.
    TextMessage,
}

pub fn parse_trx(text: &str) -> Result<Vec<TestResult>> {
    let mut reader = Reader::from_str(strip_bom(text));
    let mut path: Vec<String> = Vec::new();
    let mut saw_root = false;
    let mut results = Vec::new();
    let mut current: Option<(TestResult, usize)> = None;
    let mut capture: Option<(TextField, usize)> = None;
    let mut buffer = String::new();

    loop {
        let event = reader.read_event().context("TRX file is not valid XML")?;
        let (start, is_empty) = match &event {
            Event::Start(start) => (Some(start), false),
            Event::Empty(start) => (Some(start), true),
            _ => (None, false),
        };
        if let Some(start) = start {
            let name = local_name(start);
            if path.is_empty() {
                ensure!(!saw_root, "more than one root element");
                ensure!(
                    name == "TestRun",
                    "root element is <{name}>, expected <TestRun>"
                );
                saw_root = true;
            } else if name == "UnitTestResult" && current.is_none() {
                let result = read_result_start(&attribute_map(start)?)?;
                if is_empty {
                    results.push(result);
                } else {
                    current = Some((result, path.len() + 1));
                }
            } else if let Some((_, result_length)) = &current
                && !is_empty
            {
                let relative: Vec<&str> = path
                    .iter()
                    .skip(*result_length)
                    .map(String::as_str)
                    .chain([name.as_str()])
                    .collect();
                let field = match relative.as_slice() {
                    ["Output", "ErrorInfo", "Message"] => Some(TextField::Message),
                    ["Output", "ErrorInfo", "StackTrace"] => Some(TextField::StackTrace),
                    ["Output", "StdOut"] => Some(TextField::StdOut),
                    ["Output", "StdErr"] => Some(TextField::StdErr),
                    ["Output", "TextMessages", "Message"] => Some(TextField::TextMessage),
                    _ => None,
                };
                if let Some(field) = field {
                    buffer.clear();
                    capture = Some((field, path.len() + 1));
                }
            }
            if !is_empty {
                path.push(name);
            }
        }

        if let Some((_, capture_length)) = &capture
            && path.len() == *capture_length
        {
            push_text_event(&mut buffer, &event)?;
        }

        match event {
            Event::End(_) => {
                if let Some((field, capture_length)) = capture
                    && path.len() == capture_length
                {
                    capture = None;
                    if let Some((result, _)) = current.as_mut() {
                        let slot = match field {
                            TextField::Message => &mut result.message,
                            TextField::StackTrace => &mut result.stack_trace,
                            TextField::StdOut | TextField::TextMessage => &mut result.stdout,
                            TextField::StdErr => &mut result.stderr,
                        };
                        let mut text = std::mem::take(&mut buffer);
                        if let (TextField::TextMessage, Some(earlier)) = (field, slot.as_deref()) {
                            text = format!("{earlier}\n{text}");
                        }
                        let (kept, dropped) = match field {
                            TextField::StdOut | TextField::StdErr | TextField::TextMessage => {
                                keep_tail(text)
                            }
                            TextField::Message | TextField::StackTrace => (text, 0),
                        };
                        result.output_bytes_dropped += dropped;
                        *slot = Some(kept);
                    }
                }
                if let Some((_, result_length)) = &current
                    && path.len() == *result_length
                    && let Some((result, _)) = current.take()
                {
                    results.push(result);
                }
                path.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }

    ensure!(saw_root, "no <TestRun> element");
    if let Some(open) = path.last() {
        bail!("unexpected end of file inside <{open}>");
    }
    Ok(results)
}

fn read_result_start(attributes: &[(String, String)]) -> Result<TestResult> {
    let test_name =
        attribute(attributes, "testName").context("<UnitTestResult> without a testName")?;
    let outcome = attribute(attributes, "outcome")
        .with_context(|| format!("<UnitTestResult> {test_name:?} without an outcome"))?;
    let duration = match attribute(attributes, "duration") {
        Some(duration) => parse_duration(duration)
            .with_context(|| format!("invalid duration {duration:?} of test {test_name:?}"))?,
        None => Duration::ZERO,
    };
    Ok(TestResult {
        test_name: test_name.to_string(),
        outcome: Outcome::from_trx(outcome),
        duration,
        message: None,
        stack_trace: None,
        stdout: None,
        stderr: None,
        started: attribute(attributes, "startTime").map(str::to_string),
        output_bytes_dropped: 0,
    })
}

/// The last `MAX_CAPTURED_BYTES` of `text` (cut at a character boundary) and how many bytes went.
fn keep_tail(text: String) -> (String, usize) {
    if text.len() <= MAX_CAPTURED_BYTES {
        return (text, 0);
    }
    let mut start = text.len() - MAX_CAPTURED_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), start)
}

/// `[d.]hh:mm:ss[.fffffff]`, the fraction being up to seven digits of 100 ns ticks.
fn parse_duration(text: &str) -> Result<Duration> {
    let mut parts = text.split(':');
    let (Some(hours_part), Some(minutes), Some(seconds_part), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("expected [d.]hh:mm:ss[.fffffff]");
    };
    let (days, hours) = match hours_part.split_once('.') {
        Some((days, hours)) => (parse_number(days)?, hours),
        None => (0, hours_part),
    };
    let hours = parse_number(hours)?;
    let minutes = parse_number(minutes)?;
    let (seconds, fraction) = match seconds_part.split_once('.') {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (seconds_part, None),
    };
    let seconds = parse_number(seconds)?;
    ensure!(
        hours < 24 && minutes < 60 && seconds < 60,
        "time of day out of range"
    );
    let ticks = match fraction {
        Some(fraction) => {
            ensure!(fraction.len() <= 7, "more than seven fractional digits");
            parse_number(&format!("{fraction:0<7}"))?
        }
        None => 0,
    };
    let total_seconds = days
        .checked_mul(86_400)
        .and_then(|day_seconds| day_seconds.checked_add(hours * 3_600 + minutes * 60 + seconds))
        .context("duration overflows")?;
    let nanoseconds = u32::try_from(ticks * 100).context("fraction out of range")?;
    Ok(Duration::new(total_seconds, nanoseconds))
}

fn parse_number(text: &str) -> Result<u64> {
    ensure!(
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()),
        "{text:?} is not a number"
    );
    text.parse()
        .with_context(|| format!("{text:?} is not a number"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::truncations;
    use crate::test_tree::parse_list_tests;
    use pretty_assertions::assert_eq;

    // source: `dotnet test VendorSmart.Core.Api.UnitTest --no-build --filter
    // "FullyQualifiedName~SovosHttpClientTimeoutTest" --logger "trx;LogFileName=sovos.trx"` in
    // vs-core-api-net11 (working tree on 2026-11-18, uncommitted net11 changes); copied from
    // zed-dotnet-plan/design/fixtures/W0/sovos-passed.trx. Has a run-level StdOut.
    const SOVOS_PASSED: &str = include_str!("../fixtures/sovos-passed.trx");
    // source: same command with `--filter "FullyQualifiedName~PhoneNumberUtilsTest"`; copied from
    // zed-dotnet-plan/design/fixtures/W0/phone-theory-passed.trx
    const PHONE_PASSED: &str = include_str!("../fixtures/phone-theory-passed.trx");
    // synthetic: produced by the VSTest logger from zed-dotnet-plan/design/fixtures/W0/synthetic-trx-project
    // (the real project has no failing test); copied from design/fixtures/W0/synthetic-failed.trx
    const SYNTHETIC_FAILED: &str = include_str!("../fixtures/synthetic-failed.trx");
    // source: see test_tree.rs, list-tests.UnitTest.stdout.txt
    const UNIT_TEST_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");

    fn find<'a>(results: &'a [TestResult], name: &str) -> &'a TestResult {
        results
            .iter()
            .find(|result| result.test_name == name)
            .unwrap_or_else(|| panic!("no result {name}"))
    }

    // Real: `dotnet test` of zed-dotnet-plan/fixtures/TestsDemo (zed-dotnet-plan/design/fixtures/R1/run.TestsDemo.all-with-build.trx).
    const DEMO_RUN: &str = include_str!("../fixtures/run.TestsDemo.all-with-build.trx");

    #[test]
    fn parse_trx_keeps_the_start_time_and_reads_its_clock() {
        let results = parse_trx(DEMO_RUN).unwrap();
        let slow = find(&results, "Demo.Tests.SampleTests.Slow_Test");
        assert_eq!(
            slow.started.as_deref(),
            Some("2026-11-20T10:41:31.3653420-03:00")
        );
        assert_eq!(slow.started_clock(), Some("10:41:31"));
        let without = TestResult {
            started: None,
            ..slow.clone()
        };
        assert_eq!(without.started_clock(), None);
        let odd = TestResult {
            started: Some("no time here".to_string()),
            ..slow.clone()
        };
        assert_eq!(odd.started_clock(), None);
    }

    #[test]
    fn parse_trx_real_passing_run() {
        let results = parse_trx(SOVOS_PASSED).unwrap();

        assert_eq!(results.len(), 6);
        assert!(
            results
                .iter()
                .all(|result| result.outcome == Outcome::Passed)
        );
        assert_eq!(
            results[0].test_name,
            "VendorSmart.Core.Api.UnitTest.ServiceClients.SovosHttpClientTimeoutTest.DoTinVerification_DoesNotRetry_OnForbidden"
        );
        assert_eq!(results[0].duration, Duration::from_nanos(2_579_900));
        for result in &results {
            assert_eq!(result.message, None);
            assert_eq!(result.stack_trace, None);
            assert_eq!(result.stdout, None);
        }
    }

    #[test]
    fn parse_trx_real_theory_names_are_decoded() {
        let results = parse_trx(PHONE_PASSED).unwrap();

        assert_eq!(results.len(), 13);
        let name = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldStripFormattingAndPrependCountryCode(raw: \"(212) 555-0100\", expected: \"12125550100\")";
        assert_eq!(find(&results, name).outcome, Outcome::Passed);
    }

    #[test]
    fn parse_trx_names_equal_list_display_names() {
        let list = parse_list_tests(UNIT_TEST_LIST).unwrap();
        let display_names: std::collections::HashSet<&str> =
            list.iter().map(|test| test.display_name.as_str()).collect();
        for trx in [SOVOS_PASSED, PHONE_PASSED] {
            for result in parse_trx(trx).unwrap() {
                assert!(
                    display_names.contains(result.test_name.as_str()),
                    "{}",
                    result.test_name
                );
            }
        }
    }

    #[test]
    fn parse_trx_synthetic_failed_run_carries_message_stack_and_stdout() {
        let results = parse_trx(SYNTHETIC_FAILED).unwrap();

        assert_eq!(results.len(), 6);
        let failed = find(
            &results,
            "Synthetic.Tests.OutcomeTests.FailsWithMessageAndStack",
        );
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(
            failed.message.as_deref(),
            Some("Assert.Equal() Failure: Values differ\nExpected: 1\nActual:   2")
        );
        assert!(failed.stack_trace.as_deref().is_some_and(|trace| {
            trace.starts_with("   at Synthetic.Tests.OutcomeTests.FailsWithMessageAndStack()")
        }));
        assert_eq!(
            failed.stdout.as_deref(),
            Some("line one of captured output\nline two <with> & markup")
        );
        assert_eq!(failed.stderr, None);

        let thrown = find(&results, "Synthetic.Tests.OutcomeTests.ThrowsException");
        assert_eq!(thrown.outcome, Outcome::Failed);
        assert_eq!(
            thrown.message.as_deref(),
            Some("System.InvalidOperationException : multi\nline message")
        );

        let skipped = find(&results, "Synthetic.Tests.OutcomeTests.IsSkipped");
        assert_eq!(skipped.outcome, Outcome::Skipped);
        assert_eq!(skipped.message.as_deref(), Some("skipped on purpose"));

        assert_eq!(
            find(
                &results,
                "Synthetic.Tests.OutcomeTests.TheoryFailsOnSecondRow(value: 1)"
            )
            .outcome,
            Outcome::Passed
        );
        assert_eq!(
            find(
                &results,
                "Synthetic.Tests.OutcomeTests.TheoryFailsOnSecondRow(value: 2)"
            )
            .outcome,
            Outcome::Failed
        );
        let passes = find(&results, "Synthetic.Tests.OutcomeTests.Passes");
        assert_eq!(passes.outcome, Outcome::Passed);
        assert_eq!(
            (&passes.message, &passes.stack_trace, &passes.stdout),
            (&None, &None, &None)
        );
    }

    #[test]
    fn parse_trx_does_not_confuse_run_level_stdout_with_test_stdout() {
        assert!(SOVOS_PASSED.contains("<ResultSummary"));
        assert!(SOVOS_PASSED.contains("<StdOut>"));
        for result in parse_trx(SOVOS_PASSED).unwrap() {
            assert_eq!(result.stdout, None);
        }
        let failed = parse_trx(SYNTHETIC_FAILED).unwrap();
        assert_eq!(
            failed
                .iter()
                .filter(|result| result.stdout.is_some())
                .count(),
            1
        );
    }

    #[test]
    fn parse_trx_duration_formats() {
        // synthetic
        assert_eq!(
            parse_duration("00:00:00.0000451").unwrap(),
            Duration::from_nanos(45_100)
        );
        assert_eq!(parse_duration("00:00:01").unwrap(), Duration::from_secs(1));
        assert_eq!(
            parse_duration("00:01:02.5").unwrap(),
            Duration::from_millis(62_500)
        );
        assert_eq!(
            parse_duration("1.02:03:04.5").unwrap(),
            Duration::from_millis((86_400 + 2 * 3_600 + 3 * 60 + 4) * 1000 + 500)
        );
        assert_eq!(
            parse_duration("00:00:00.1234567").unwrap(),
            Duration::from_nanos(123_456_700)
        );
        for invalid in [
            "abc",
            "25:99:99",
            "",
            "00:00",
            "00:00:00:00",
            "00:00:00.12345678",
            "00:00:-1",
            "x.00:00:00",
        ] {
            assert!(parse_duration(invalid).is_err(), "{invalid:?}");
        }
    }

    fn trx_with_results(results: &str) -> String {
        format!(
            "<TestRun xmlns=\"http://microsoft.com/schemas/VisualStudio/TeamTest/2010\"><Results>{results}</Results></TestRun>"
        )
    }

    #[test]
    fn parse_trx_outcome_mapping_table() {
        // synthetic
        let outcomes = [
            ("Passed", Outcome::Passed),
            ("PassedButRunAborted", Outcome::Passed),
            ("Failed", Outcome::Failed),
            ("Error", Outcome::Failed),
            ("Timeout", Outcome::Failed),
            ("Aborted", Outcome::Failed),
            ("Disconnected", Outcome::Failed),
            ("NotExecuted", Outcome::Skipped),
            ("NotRunnable", Outcome::Skipped),
            ("Weird", Outcome::Other("Weird".to_string())),
        ];
        let body: String = outcomes
            .iter()
            .map(|(outcome, _)| format!("<UnitTestResult testName=\"T.{outcome}\" outcome=\"{outcome}\" duration=\"00:00:01\"/>"))
            .collect();
        let results = parse_trx(&trx_with_results(&body)).unwrap();

        assert_eq!(results.len(), outcomes.len());
        for (result, (name, outcome)) in results.iter().zip(outcomes) {
            assert_eq!(result.test_name, format!("T.{name}"));
            assert_eq!(result.outcome, outcome);
        }
    }

    #[test]
    fn parse_trx_handles_cdata_and_numeric_character_references() {
        // synthetic
        let trx = trx_with_results(
            "<UnitTestResult testName=\"T.a\" outcome=\"Failed\"><Output><StdOut><![CDATA[a<b]]>&#10;c</StdOut><StdErr>e &amp; f</StdErr></Output></UnitTestResult>",
        );
        let results = parse_trx(&trx).unwrap();
        assert_eq!(results[0].stdout.as_deref(), Some("a<b\nc"));
        assert_eq!(results[0].stderr.as_deref(), Some("e & f"));
        assert_eq!(results[0].duration, Duration::ZERO);
    }

    #[test]
    fn parse_trx_accepts_bom_and_rejects_malformed_input() {
        // synthetic
        assert_eq!(parse_trx("\u{feff}<TestRun/>").unwrap(), Vec::new());
        let result_without_name = trx_with_results("<UnitTestResult outcome=\"Passed\"/>");
        let result_without_outcome = trx_with_results("<UnitTestResult testName=\"T.a\"/>");
        let bad_duration = trx_with_results(
            "<UnitTestResult testName=\"T.a\" outcome=\"Passed\" duration=\"soon\"/>",
        );
        for case in [
            "",
            "hello",
            "<Other/>",
            "<TestRun><Results>",
            result_without_name.as_str(),
            result_without_outcome.as_str(),
            bad_duration.as_str(),
        ] {
            assert!(parse_trx(case).is_err(), "expected an error for {case:?}");
        }
        for fixture in [SOVOS_PASSED, PHONE_PASSED, SYNTHETIC_FAILED] {
            for truncated in truncations(fixture, 400) {
                let _ = parse_trx(truncated);
            }
        }
    }

    // SYNTHETIC projects, real runs: design/fixtures/R5/SOURCES.txt (output-probe: xunit 2.9.3,
    // NUnit 4.3.2, MSTest 3.8.3). The xunit file is the trimmed copy: `Big_Output` keeps 5 lines.
    const OUTPUT_XUNIT: &str = include_str!("../fixtures/run.output-Xunit.trimmed.trx");
    const OUTPUT_NUNIT: &str = include_str!("../fixtures/run.output-NUnit.full.trx");
    const OUTPUT_MSTEST: &str = include_str!("../fixtures/run.output-MSTest.full.trx");

    #[test]
    fn parse_trx_reads_stdout_and_stderr_of_every_adapter() {
        let xunit = parse_trx(OUTPUT_XUNIT).unwrap();
        let stdout = |name: &str| {
            find(&xunit, &format!("Probe.OutputTests.{name}"))
                .stdout
                .clone()
        };
        assert_eq!(
            stdout("Helper_Passes").as_deref(),
            Some("helper line 1\nhelper line 2")
        );
        assert_eq!(
            stdout("Helper_Fails").as_deref(),
            Some("helper before failing")
        );
        for silent in [
            "Console_Out_Fails",
            "Trace_And_Debug",
            "No_Output",
            "Console_Error_Passes",
            "Console_Out_Passes",
        ] {
            let result = find(&xunit, &format!("Probe.OutputTests.{silent}"));
            assert_eq!((&result.stdout, &result.stderr), (&None, &None), "{silent}");
        }
        assert_eq!(
            stdout("Theory_Helper(n: 2)").as_deref(),
            Some("theory row 2")
        );
        let ansi = stdout("Ansi_In_Helper").unwrap();
        assert!(ansi.starts_with("\\x1b[31mred text"), "{ansi:?}");
        assert!(!ansi.contains('\u{1b}'));

        let nunit = parse_trx(OUTPUT_NUNIT).unwrap();
        assert_eq!(
            find(&nunit, "Console_Out_Passes").stdout.as_deref(),
            Some("nunit console out")
        );
        assert_eq!(
            find(&nunit, "Console_Error").stderr.as_deref(),
            Some("nunit console error")
        );
        assert_eq!(find(&nunit, "Console_Error").stdout, None);
        assert_eq!(
            find(&nunit, "TestContext_Out").stdout.as_deref(),
            Some("nunit testcontext out")
        );
        assert_eq!(find(&nunit, "No_Output").stdout, None);

        let mstest = parse_trx(OUTPUT_MSTEST).unwrap();
        assert_eq!(
            find(&mstest, "Console_Error").stderr.as_deref(),
            Some("mstest console error")
        );
        assert!(
            find(&mstest, "TestContext_WriteLine")
                .stdout
                .as_deref()
                .is_some_and(|text| text.starts_with("TestContext Messages:\n"))
        );
        assert_eq!(find(&mstest, "No_Output").stdout, None);
        assert!(
            xunit
                .iter()
                .chain(&nunit)
                .chain(&mstest)
                .all(|result| result.output_bytes_dropped == 0)
        );
    }

    #[test]
    fn parse_trx_keeps_the_tail_of_a_huge_output_and_counts_the_dropped_bytes() {
        // SYNTHETIC: built here. 3 MiB of numbered lines, with a multi-byte character at the cut.
        let line = "line xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx é\n";
        let text = line.repeat(3 * 1024 * 1024 / line.len());
        let trx = trx_with_results(&format!(
            "<UnitTestResult testName=\"Huge\" outcome=\"Passed\" duration=\"00:00:00.1\">\
             <Output><StdOut>{text}</StdOut></Output></UnitTestResult>"
        ));
        let results = parse_trx(&trx).unwrap();
        let kept = results[0].stdout.as_deref().unwrap();
        assert!(kept.len() <= MAX_CAPTURED_BYTES);
        assert!(kept.len() > MAX_CAPTURED_BYTES - 8);
        assert!(text.ends_with(kept));
        assert_eq!(results[0].output_bytes_dropped, text.len() - kept.len());
    }
}
