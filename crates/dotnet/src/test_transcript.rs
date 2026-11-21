use std::time::Duration;

use crate::test_explorer::{HistoryEntry, TestState, format_duration, short_test_name, state_of};
use crate::test_failure::{FrameGroup, fold_frames, parse_expected_actual};
use crate::test_run::{is_test_run_start, parse_progress_line, stack_frames};
use crate::trx::TestResult;

/// The most lines of one test's captured output the transcript shows (the end of it).
pub const OUTPUT_TAIL_LINES: usize = 5_000;
/// Failures a group transcript writes in full; the rest is one line each.
pub const MAX_DETAILED_FAILURES: usize = 25;
/// One-line rows a group transcript lists; beyond that it only counts them.
pub const MAX_LISTED_ROWS: usize = 200;
/// Longest value the expected/actual lines mark word by word: a diff of two huge strings is slow
/// and unreadable.
const MAX_DIFF_CHARS: usize = 4_000;
/// Longest message a one-line row quotes.
const MAX_ROW_MESSAGE_CHARS: usize = 160;
/// Earlier runs the history section lists.
const MAX_HISTORY_LINES: usize = 10;

const ESCAPE: char = '\u{1b}';
const RESET: &str = "\u{1b}[0m";
const BOLD: &str = "\u{1b}[1m";
const DIM: &str = "\u{1b}[2m";
const REVERSE: &str = "\u{1b}[7m";
const RED: &str = "\u{1b}[31m";
const GREEN: &str = "\u{1b}[32m";
const YELLOW: &str = "\u{1b}[33m";
const BLUE: &str = "\u{1b}[34m";

/// What the transcript of one test needs, borrowed from wherever the result lives: a row of the
/// model, a result held for a row that does not exist yet, or one data row of a theory.
pub struct TranscriptLeaf<'a> {
    pub name: &'a str,
    pub state: TestState,
    pub result: Option<&'a TestResult>,
    /// The rows of a theory the list shows as one test; empty for an ordinary test.
    pub data_rows: &'a [TestResult],
    /// Absolute path and 0-based line: the row's declaration, else the lens the run started from.
    pub location: Option<(&'a str, u32)>,
    /// Finished runs of this test, oldest first. The newest is the run `result` belongs to.
    pub history: Vec<&'a HistoryEntry>,
    /// The request that will run it is waiting.
    pub queued: bool,
    /// The console lines of a run that ran this test alone.
    pub run_output: Option<&'a [String]>,
    /// The project whose list has no row for this test yet.
    pub awaiting_list: Option<&'a str>,
}

impl<'a> TranscriptLeaf<'a> {
    pub fn new(name: &'a str, state: TestState) -> TranscriptLeaf<'a> {
        TranscriptLeaf {
            name,
            state,
            result: None,
            data_rows: &[],
            location: None,
            history: Vec::new(),
            queued: false,
            run_output: None,
            awaiting_list: None,
        }
    }

    fn data_row(result: &'a TestResult, name: &'a str) -> TranscriptLeaf<'a> {
        TranscriptLeaf {
            result: Some(result),
            ..TranscriptLeaf::new(name, state_of(&result.outcome))
        }
    }
}

/// Maps an absolute path to the text to show: `Some(path relative to its worktree)` when the
/// project can open the file, `None` when it cannot (the frame stays plain text). A closure,
/// because there is one implementation (the panel's, over the worktree).
pub type PathDisplay<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The text of one test: header, message, expected and actual, stack, output, earlier runs. A leaf
/// with data rows gets its header and then the group layout over the data rows.
pub fn leaf_transcript(leaf: &TranscriptLeaf, paths: PathDisplay) -> String {
    let mut blocks = vec![leaf_header(leaf)];
    if let Some(project) = leaf.awaiting_list {
        blocks.push(format!(
            "Waiting for the list of tests of {project}. The result appears when it is read."
        ));
        return finish(blocks);
    }
    if !leaf.data_rows.is_empty() {
        let data_leaves: Vec<(String, &TestResult)> = leaf
            .data_rows
            .iter()
            .map(|row| (short_test_name(&row.test_name), row))
            .collect();
        let leaves: Vec<TranscriptLeaf> = data_leaves
            .iter()
            .map(|(name, row)| TranscriptLeaf::data_row(row, name))
            .collect();
        blocks.push(group_body(&leaves, paths));
        return finish(blocks);
    }
    let Some(result) = leaf.result else {
        blocks.push(if leaf.queued {
            "Queued: this run waits for the running listing or run to end.".to_string()
        } else if leaf.state == TestState::Running {
            "Waiting for the result. The test runners report results when the run ends; the run output is one click away (Show Output)."
                .to_string()
        } else {
            "This test has not run in this session.".to_string()
        });
        blocks.extend(history_block(leaf, false));
        return finish(blocks);
    };

    if let Some(message) = result
        .message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
    {
        blocks.push(message_block(message));
        if let Some(pair) = parse_expected_actual(message) {
            blocks.push(diff_block(&pair.expected, &pair.actual));
        }
    }
    if let Some(stack) = result
        .stack_trace
        .as_deref()
        .filter(|stack| !stack.trim().is_empty())
    {
        blocks.extend(stack_block(stack, paths));
    }
    blocks.extend(output_blocks(leaf, result));
    blocks.extend(history_block(leaf, true));
    finish(blocks)
}

/// A group row (theory method, class, namespace, project): failed leaves first in full (at most
/// `MAX_DETAILED_FAILURES`, then one line each), then one line per other leaf (at most
/// `MAX_LISTED_ROWS` lines in all), after a header with the counts.
pub fn group_transcript(title: &str, leaves: &[TranscriptLeaf], paths: PathDisplay) -> String {
    if leaves.is_empty() {
        return format!("{BOLD}{title}{RESET}\n\nThere are no tests here yet.\n");
    }
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut running = 0;
    let mut duration = Duration::ZERO;
    for leaf in leaves {
        match leaf.state {
            TestState::Passed => passed += 1,
            TestState::Failed => failed += 1,
            TestState::Skipped => skipped += 1,
            TestState::Running => running += 1,
            TestState::NotRun => {}
        }
        duration += leaf.result.map_or(Duration::ZERO, |result| result.duration);
    }
    let state = if running > 0 {
        TestState::Running
    } else if failed > 0 {
        TestState::Failed
    } else if passed > 0 && passed + skipped == leaves.len() {
        TestState::Passed
    } else {
        TestState::NotRun
    };
    let mut counts = format!(
        "{} {}, {passed} passed, {failed} failed, {skipped} skipped",
        leaves.len(),
        if leaves.len() == 1 { "test" } else { "tests" },
    );
    if running > 0 {
        counts.push_str(&format!(", {running} running"));
    }
    if duration > Duration::ZERO {
        counts.push_str(&format!(", {}", format_duration(duration)));
    }
    let header = format!(
        "{} {title}  {counts}",
        colored(
            state_color(state),
            &format!("{BOLD}{}{RESET}", state_word(state))
        ),
    );
    finish(vec![header, group_body(leaves, paths)])
}

/// The first lines of a run output: the command, the directory and the exit code once known
/// (`None` while the process runs, `Some(None)` when a signal ended it).
pub fn run_output_header(command: &str, directory: &str, exit_code: Option<Option<i32>>) -> String {
    let exit = match exit_code {
        None => "running".to_string(),
        Some(Some(code)) => format!("exit code {code}"),
        Some(None) => "stopped by a signal".to_string(),
    };
    format!("{BOLD}$ {command}{RESET}\n{DIM}in {directory}\n{exit}{RESET}\n\n")
}

/// The console lines of a run that ran one test: after the run start marker, before the first
/// progress line, without the adapter's own lines (`[xUnit.net ...]`), the count of test files and
/// blank lines. Every one of them was written by that test.
pub fn sole_test_console_lines(lines: &[String]) -> Vec<String> {
    let mut collected = Vec::new();
    let mut started = false;
    for line in lines {
        if !started {
            started = is_test_run_start(line);
            continue;
        }
        if parse_progress_line(line).is_some() {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty()
            || line.starts_with("[xUnit.net ")
            || (trimmed.starts_with("A total of ")
                && trimmed.ends_with("matched the specified pattern."))
            || trimmed.starts_with("Starting test execution")
        {
            continue;
        }
        collected.push(line.clone());
    }
    collected
}

/// `file:///a/My%20Dir/F.cs:21`: what a terminal turns back into a path with a line.
pub fn file_uri(absolute: &str, line: Option<u32>) -> String {
    let path = absolute.replace('\\', "/");
    let mut uri = String::from("file://");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for (position, byte) in path.bytes().enumerate() {
        let drive_colon = byte == b':'
            && position == 1
            && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic);
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
            || drive_colon
        {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    if let Some(line) = line {
        uri.push_str(&format!(":{line}"));
    }
    uri
}

/// `ESC ] 8 ;; uri ESC \ text ESC ] 8 ;; ESC \`.
pub fn osc8_link(uri: &str, text: &str) -> String {
    format!("{ESCAPE}]8;;{uri}{ESCAPE}\\{text}{ESCAPE}]8;;{ESCAPE}\\")
}

/// Test adapters write an escape byte as the TEXT `\x1b[` (xunit) or `\u001b[` (NUnit, MSTest);
/// this turns those back into the byte so the terminal draws the colour. Nothing else changes.
pub fn restore_escapes(text: &str) -> String {
    const SPELLINGS: [&str; 4] = ["\\x1b[", "\\x1B[", "\\u001b[", "\\u001B["];
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut restored = String::with_capacity(text.len());
    let mut rest = text;
    'scan: while let Some(position) = rest.find('\\') {
        restored.push_str(&rest[..position]);
        let tail = &rest[position..];
        for spelling in SPELLINGS {
            if let Some(after) = tail.strip_prefix(spelling) {
                restored.push(ESCAPE);
                restored.push('[');
                rest = after;
                continue 'scan;
            }
        }
        restored.push('\\');
        rest = &tail[1..];
    }
    restored.push_str(rest);
    restored
}

/// Every lone LF becomes CRLF; an existing CRLF stays. A terminal moves down on LF but only
/// returns to the first column on CR.
pub fn to_crlf(text: &str) -> String {
    let mut converted = String::with_capacity(text.len() + text.len() / 16);
    let mut previous = '\0';
    for character in text.chars() {
        if character == '\n' && previous != '\r' {
            converted.push('\r');
        }
        converted.push(character);
        previous = character;
    }
    converted
}

/// Where to scroll when a row comes back: the distance from the TOP it had, kept inside the new
/// text, as the terminal's `display_offset`, which counts from the BOTTOM.
pub fn restored_display_offset(
    distance_from_top: usize,
    screen_lines: usize,
    new_total: usize,
) -> usize {
    let scrollable = new_total.saturating_sub(screen_lines);
    scrollable - distance_from_top.min(scrollable)
}

fn finish(blocks: Vec<String>) -> String {
    let mut text = blocks.join("\n\n");
    text.push('\n');
    text
}

fn state_word(state: TestState) -> &'static str {
    match state {
        TestState::Passed => "PASSED",
        TestState::Failed => "FAILED",
        TestState::Skipped => "SKIPPED",
        TestState::Running => "RUNNING",
        TestState::NotRun => "NOT RUN",
    }
}

fn state_color(state: TestState) -> &'static str {
    match state {
        TestState::Passed => GREEN,
        TestState::Failed => RED,
        TestState::Skipped => YELLOW,
        TestState::Running => BLUE,
        TestState::NotRun => DIM,
    }
}

fn colored(color: &str, text: &str) -> String {
    format!("{color}{text}{RESET}")
}

fn leaf_header(leaf: &TranscriptLeaf) -> String {
    let word = colored(
        state_color(leaf.state),
        &format!("{BOLD}{}{RESET}", state_word(leaf.state)),
    );
    let name = match leaf.location {
        Some((path, line)) => osc8_link(&file_uri(path, Some(line + 1)), leaf.name),
        None => leaf.name.to_string(),
    };
    let mut header = format!("{word}  {name}");
    let (duration, started) = if leaf.data_rows.is_empty() {
        (
            leaf.result.map(|result| result.duration),
            leaf.result.and_then(TestResult::started_clock),
        )
    } else {
        (
            Some(leaf.data_rows.iter().map(|row| row.duration).sum()),
            leaf.data_rows.iter().find_map(TestResult::started_clock),
        )
    };
    if let Some(duration) = duration {
        header.push_str(&format!("  {}", format_duration(duration)));
    }
    if let Some(started) = started {
        header.push_str(&format!("  {started}"));
    }
    header
}

fn message_block(message: &str) -> String {
    let message = message.trim_end();
    match message.split_once('\n') {
        Some((first, rest)) => format!("{BOLD}{first}{RESET}\n{rest}"),
        None => format!("{BOLD}{message}{RESET}"),
    }
}

fn diff_block(expected: &str, actual: &str) -> String {
    let (expected_range, actual_range) = changed_ranges(expected, actual);
    format!(
        "{}\n{}",
        marked_line(RED, "- Expected: ", expected, expected_range),
        marked_line(GREEN, "+ Actual:   ", actual, actual_range),
    )
}

fn marked_line(color: &str, label: &str, value: &str, changed: Option<(usize, usize)>) -> String {
    match changed {
        Some((start, end)) if start < end => format!(
            "{color}{label}{}{REVERSE}{}{RESET}{color}{}{RESET}",
            &value[..start],
            &value[start..end],
            &value[end..],
        ),
        _ => format!("{color}{label}{value}{RESET}"),
    }
}

/// The part of each value between the text they share at the start and the text they share at the
/// end, widened to whole words. `None` for a value that is too long to be worth marking.
fn changed_ranges(
    expected: &str,
    actual: &str,
) -> (Option<(usize, usize)>, Option<(usize, usize)>) {
    if expected.chars().count() > MAX_DIFF_CHARS || actual.chars().count() > MAX_DIFF_CHARS {
        return (None, None);
    }
    let mut prefix = expected
        .char_indices()
        .zip(actual.chars())
        .take_while(|((_, left), right)| left == right)
        .last()
        .map_or(0, |((index, character), _)| index + character.len_utf8());
    while prefix > 0 {
        let before = expected[..prefix].chars().next_back();
        let after_expected = expected[prefix..].chars().next();
        let after_actual = actual[prefix..].chars().next();
        let inside_word = |character: Option<char>| character.is_some_and(char::is_alphanumeric);
        if inside_word(before) && (inside_word(after_expected) || inside_word(after_actual)) {
            prefix -= before.map_or(1, char::len_utf8);
        } else {
            break;
        }
    }
    let expected_rest = &expected[prefix..];
    let actual_rest = &actual[prefix..];
    let mut suffix = expected_rest
        .chars()
        .rev()
        .zip(actual_rest.chars().rev())
        .take_while(|(left, right)| left == right)
        .map(|(character, _)| character.len_utf8())
        .sum::<usize>();
    while suffix > 0 {
        let before_expected = expected_rest[..expected_rest.len() - suffix]
            .chars()
            .next_back();
        let before_actual = actual_rest[..actual_rest.len() - suffix]
            .chars()
            .next_back();
        let at = expected_rest[expected_rest.len() - suffix..].chars().next();
        let inside_word = |character: Option<char>| character.is_some_and(char::is_alphanumeric);
        if inside_word(at) && (inside_word(before_expected) || inside_word(before_actual)) {
            suffix -= at.map_or(1, char::len_utf8);
        } else {
            break;
        }
    }
    let expected_end = expected.len() - suffix;
    let actual_end = actual.len() - suffix;
    (Some((prefix, expected_end)), Some((prefix, actual_end)))
}

fn stack_block(stack: &str, paths: PathDisplay) -> Option<String> {
    let groups = fold_frames(stack_frames(stack));
    if groups.is_empty() {
        return None;
    }
    let mut lines = vec![format!("{BOLD}Stack trace{RESET}")];
    for group in groups {
        match group {
            FrameGroup::User(frame) => {
                let line = match frame.location.as_ref().and_then(|location| {
                    let shown = paths(&location.path)?;
                    let (head, _) = frame.text.rsplit_once(" in ")?;
                    let link = osc8_link(
                        &file_uri(&location.path, Some(location.line)),
                        &format!("{shown}:{}", location.line),
                    );
                    Some(format!("{head} in {link}"))
                }) {
                    Some(linked) => linked,
                    None => frame.text,
                };
                lines.push(format!("  {line}"));
            }
            FrameGroup::Hidden(frames) => lines.push(format!(
                "  {DIM}... {} framework {}{RESET}",
                frames.len(),
                if frames.len() == 1 { "frame" } else { "frames" }
            )),
        }
    }
    Some(lines.join("\n"))
}

fn captured(text: Option<&String>) -> Option<&str> {
    text.map(String::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn output_blocks(leaf: &TranscriptLeaf, result: &TestResult) -> Vec<String> {
    let mut blocks = Vec::new();
    let stdout = captured(result.stdout.as_ref());
    let stderr = captured(result.stderr.as_ref());
    for (title, text) in [("Output", stdout), ("Error output", stderr)] {
        let Some(text) = text else { continue };
        let mut block = format!("{BOLD}{title}{RESET}\n");
        if blocks.is_empty() && result.output_bytes_dropped > 0 {
            block.push_str(&format!(
                "{DIM}... {} bytes of output were cut by the 1 MiB limit{RESET}\n",
                result.output_bytes_dropped
            ));
        }
        block.push_str(&tail_of(&restore_escapes(
            text.trim_end_matches(['\r', '\n']),
        )));
        blocks.push(block);
    }
    if blocks.is_empty() {
        match leaf.run_output.filter(|lines| !lines.is_empty()) {
            Some(lines) => blocks.push(format!(
                "{BOLD}Run output (only this test ran){RESET}\n{}\n{DIM}The test runner does not capture this text for xunit v2; it is shown because no other test ran.{RESET}",
                tail_of(&restore_escapes(&lines.join("\n")))
            )),
            None => blocks.push(format!(
                "{BOLD}Output{RESET}\n{DIM}Nothing was captured for this test. xunit v2 captures only ITestOutputHelper; text written with Console.WriteLine is in the run output (Show Output). NUnit and MSTest capture the console.{RESET}"
            )),
        }
    }
    blocks
}

/// The last `OUTPUT_TAIL_LINES` lines, with a note when earlier ones were left out.
fn tail_of(text: &str) -> String {
    let total = text.lines().count();
    if total <= OUTPUT_TAIL_LINES {
        return text.to_string();
    }
    let skipped = total - OUTPUT_TAIL_LINES;
    let kept: Vec<&str> = text.lines().skip(skipped).collect();
    format!(
        "{DIM}... {skipped} earlier lines not shown (Copy Output copies all){RESET}\n{}",
        kept.join("\n")
    )
}

fn history_block(leaf: &TranscriptLeaf, has_result: bool) -> Option<String> {
    let earlier = if has_result {
        leaf.history.len().saturating_sub(1)
    } else {
        leaf.history.len()
    };
    if earlier == 0 {
        return None;
    }
    let mut lines = vec![format!("{BOLD}History{RESET}")];
    for entry in leaf.history[..earlier].iter().rev().take(MAX_HISTORY_LINES) {
        let mut line = format!(
            "  {}  {}",
            colored(state_color(entry.state), state_word(entry.state)),
            format_duration(entry.duration)
        );
        if let Some(started) = &entry.started {
            line.push_str(&format!("  {started}"));
        }
        lines.push(line);
    }
    Some(lines.join("\n"))
}

fn group_body(leaves: &[TranscriptLeaf], paths: PathDisplay) -> String {
    let failed: Vec<&TranscriptLeaf> = leaves
        .iter()
        .filter(|leaf| leaf.state == TestState::Failed)
        .collect();
    let mut blocks: Vec<String> = Vec::new();
    let separator = format!("{DIM}{}{RESET}", "-".repeat(40));
    let details: Vec<String> = failed
        .iter()
        .take(MAX_DETAILED_FAILURES)
        .map(|leaf| leaf_transcript(leaf, paths).trim_end().to_string())
        .collect();
    if !details.is_empty() {
        blocks.push(details.join(&format!("\n\n{separator}\n\n")));
    }
    let more_failed = failed.len().saturating_sub(MAX_DETAILED_FAILURES);
    let mut rows: Vec<String> = Vec::new();
    for leaf in failed.iter().skip(MAX_DETAILED_FAILURES) {
        rows.push(row_line(leaf));
    }
    for leaf in leaves.iter().filter(|leaf| leaf.state != TestState::Failed) {
        rows.push(row_line(leaf));
    }
    let hidden_rows = rows.len().saturating_sub(MAX_LISTED_ROWS);
    rows.truncate(MAX_LISTED_ROWS);
    let mut listing = Vec::new();
    if more_failed > 0 {
        listing.push(format!(
            "{DIM}and {more_failed} more failed {}: select them to read{RESET}",
            if more_failed == 1 { "test" } else { "tests" }
        ));
    }
    listing.extend(rows);
    if hidden_rows > 0 {
        listing.push(format!("{DIM}and {hidden_rows} more{RESET}"));
    }
    if !listing.is_empty() {
        blocks.push(listing.join("\n"));
    }
    blocks.join("\n\n")
}

fn row_line(leaf: &TranscriptLeaf) -> String {
    let mut line = format!(
        "{}  {}",
        colored(state_color(leaf.state), state_word(leaf.state)),
        leaf.name
    );
    match (leaf.state, leaf.result) {
        (TestState::Failed | TestState::Skipped, Some(result)) => {
            if let Some(first) = result
                .message
                .as_deref()
                .and_then(|message| message.lines().find(|line| !line.trim().is_empty()))
            {
                let first: String = first.trim().chars().take(MAX_ROW_MESSAGE_CHARS).collect();
                line.push_str(&format!("  {first}"));
            }
        }
        (_, Some(result)) => line.push_str(&format!("  {}", format_duration(result.duration))),
        _ => {}
    }
    line
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::{merge_results, parse_trx};

    // Real: `dotnet test` of zed-dotnet-plan/fixtures/TestsDemo, one run with a build.
    // Source: zed-dotnet-plan/design/fixtures/R1 (SOURCES.txt has the commands).
    const DEMO_TRX: &str = include_str!("../fixtures/run.TestsDemo.all-with-build.trx");
    // Real: the same project's `xunit` assertion shapes (SYNTHETIC project, real run), R1 fixtures.
    const ASSERTIONS_XUNIT: &str = include_str!("../fixtures/run.assertions-Xunit.trx");
    // SYNTHETIC projects, real runs: zed-dotnet-plan/design/fixtures/R5/SOURCES.txt.
    const OUTPUT_XUNIT: &str = include_str!("../fixtures/run.output-Xunit.trimmed.trx");
    const OUTPUT_NUNIT: &str = include_str!("../fixtures/run.output-NUnit.full.trx");
    const ANSI_NUNIT: &str = include_str!("../fixtures/run.output-NUnit-ansi.trx");
    const ANSI_MSTEST: &str = include_str!("../fixtures/run.output-MSTest-ansi.trx");
    const DATA_ROWS_TRX: &str = include_str!("../fixtures/run.datarows-Xunit.trx");
    const SINGLE_STREAM: &str = include_str!("../fixtures/run.single-Xunit.stdout.txt");
    const TARGET_STREAM: &str = include_str!("../fixtures/run.TestsDemo.all-with-build.lines.txt");

    fn results(trx: &str) -> HashMap<String, TestResult> {
        merge_results(parse_trx(trx).unwrap())
    }

    fn state_of_result(result: &TestResult) -> TestState {
        state_of(&result.outcome)
    }

    fn leaf_of<'a>(results: &'a HashMap<String, TestResult>, name: &'a str) -> TranscriptLeaf<'a> {
        let result = &results[name];
        TranscriptLeaf {
            result: Some(result),
            ..TranscriptLeaf::new(name, state_of_result(result))
        }
    }

    fn relative(path: &str) -> Option<String> {
        path.split_once("/TestsDemo/")
            .map(|(_, rest)| rest.to_string())
    }

    fn everything(_: &str) -> Option<String> {
        None
    }

    fn visible(text: &str) -> String {
        // Drops the escape sequences (SGR and OSC 8) so that assertions read the words.
        let mut plain = String::new();
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            if character != ESCAPE {
                plain.push(character);
                continue;
            }
            match characters.next() {
                Some('[') => {
                    for next in characters.by_ref() {
                        if next.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(next) = characters.next() {
                        if next == ESCAPE {
                            characters.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        plain
    }

    #[test]
    fn leaf_transcript_of_a_failed_assertion_has_header_message_diff_frames_output() {
        let results = results(DEMO_TRX);
        let name = "Demo.Tests.SampleTests.Fails_WithExpectedActual";
        let text = leaf_transcript(&leaf_of(&results, name), &relative);
        let plain = visible(&text);
        let mut lines = plain.lines();
        let header = lines.next().unwrap();
        assert!(header.starts_with(&format!("FAILED  {name}  ")), "{header}");
        assert!(header.ends_with("10:41:31"), "{header}");
        assert!(plain.contains("- Expected: "), "{plain}");
        assert!(plain.contains("+ Actual:   "), "{plain}");
        assert!(plain.contains("\nStack trace\n  ... 9 framework frames\n  at Demo.Tests.SampleTests.Fails_WithExpectedActual() in Demo.Tests/SampleTests.cs:"), "{plain}");
        assert!(plain.contains("framework frames"), "{plain}");
        assert!(plain.contains("\nOutput\nabout to fail"), "{plain}");
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn the_header_names_the_test_with_a_link_to_its_declaration_and_plain_text_without_one() {
        let results = results(DEMO_TRX);
        let name = "Demo.Tests.SampleTests.Passes_AndWritesOutput";
        let mut leaf = leaf_of(&results, name);
        let plain = leaf_transcript(&leaf, &relative);
        assert!(!plain.contains("]8;;"), "no location, no link");
        leaf.location = Some(("/work/My Dir/SampleTests.cs", 16));
        let linked = leaf_transcript(&leaf, &relative);
        assert!(
            linked.contains(&osc8_link("file:///work/My%20Dir/SampleTests.cs:17", name)),
            "{linked:?}"
        );
    }

    #[test]
    fn expected_and_actual_are_coloured_and_only_the_changed_words_are_reversed() {
        let results = results(ASSERTIONS_XUNIT);
        let name = "XunitAssertions.Equal_Strings";
        let key = results
            .keys()
            .find(|key| key.ends_with(name))
            .unwrap()
            .clone();
        let text = leaf_transcript(&leaf_of(&results, &key), &everything);
        assert!(
            text.contains(&format!(
                "{RED}- Expected: hello {REVERSE}there{RESET}{RED}{RESET}"
            )),
            "{text:?}"
        );
        assert!(
            text.contains(&format!(
                "{GREEN}+ Actual:   hello {REVERSE}world{RESET}{GREEN}{RESET}"
            )),
            "{text:?}"
        );
        let (expected, actual) = changed_ranges("Person { Age = 36 }", "Person { Age = 37 }");
        assert_eq!(expected, Some((15, 17)));
        assert_eq!(actual, Some((15, 17)));
        let (expected, _) = changed_ranges("[1, 2, 3]", "[1, 2, 4]");
        assert_eq!(expected, Some((7, 8)));
        assert_eq!(changed_ranges("same", "same").0, Some((4, 4)));
        let long = "x".repeat(MAX_DIFF_CHARS + 1);
        assert_eq!(changed_ranges(&long, "y"), (None, None));
    }

    #[test]
    fn user_frames_are_osc8_links_to_file_uris_with_the_line_and_framework_frames_fold_into_one_dim_line()
     {
        let results = results(DEMO_TRX);
        let name = "Demo.Tests.SampleTests.Throws_FromNestedCall";
        let text = leaf_transcript(&leaf_of(&results, name), &relative);
        let stack = results[name].stack_trace.clone().unwrap();
        let first_user = stack_frames(&stack)
            .into_iter()
            .find_map(|frame| frame.location)
            .unwrap();
        let link = osc8_link(
            &file_uri(&first_user.path, Some(first_user.line)),
            &format!(
                "{}:{}",
                relative(&first_user.path).unwrap(),
                first_user.line
            ),
        );
        assert!(text.contains(&link), "{text:?}");
        assert!(
            text.contains(&format!("{DIM}... ")) && text.contains("framework frames"),
            "{text:?}"
        );
    }

    #[test]
    fn a_frame_whose_file_is_not_known_to_the_project_stays_plain_text() {
        let results = results(DEMO_TRX);
        let name = "Demo.Tests.SampleTests.Throws_FromNestedCall";
        let text = leaf_transcript(&leaf_of(&results, name), &everything);
        assert!(!text.contains("]8;;"), "{text:?}");
        assert!(visible(&text).contains("SampleTests.cs:line "), "{text:?}");
    }

    #[test]
    fn a_passing_test_shows_its_output() {
        let results = results(OUTPUT_XUNIT);
        let name = "Probe.OutputTests.Helper_Passes";
        let plain = visible(&leaf_transcript(&leaf_of(&results, name), &everything));
        assert!(plain.starts_with("PASSED  Probe.OutputTests.Helper_Passes"));
        assert!(
            plain.contains("\nOutput\nhelper line 1\nhelper line 2\n"),
            "{plain}"
        );
        assert!(!plain.contains("Nothing was captured"));
    }

    #[test]
    fn a_test_with_no_captured_output_says_what_xunit_captures() {
        let xunit = results(OUTPUT_XUNIT);
        let plain = visible(&leaf_transcript(
            &leaf_of(&xunit, "Probe.OutputTests.Console_Out_Passes"),
            &everything,
        ));
        assert!(
            plain.contains("Nothing was captured for this test."),
            "{plain}"
        );
        assert!(plain.contains("xunit v2 captures only ITestOutputHelper"));
        let nunit = results(OUTPUT_NUNIT);
        let plain = visible(&leaf_transcript(&leaf_of(&nunit, "No_Output"), &everything));
        assert!(
            plain.contains("Nothing was captured for this test."),
            "{plain}"
        );
    }

    #[test]
    fn a_test_that_has_not_run_says_so_and_never_claims_it_wrote_no_output() {
        let leaf = TranscriptLeaf::new("A.B.C", TestState::NotRun);
        let plain = visible(&leaf_transcript(&leaf, &everything));
        assert!(plain.starts_with("NOT RUN  A.B.C"), "{plain}");
        assert!(plain.contains("This test has not run in this session."));
        assert!(!plain.contains("no output") && !plain.contains("Nothing was captured"));
    }

    #[test]
    fn a_running_test_says_the_result_arrives_when_the_run_ends() {
        let leaf = TranscriptLeaf::new("A.B.C", TestState::Running);
        let plain = visible(&leaf_transcript(&leaf, &everything));
        assert!(plain.starts_with("RUNNING  A.B.C"), "{plain}");
        assert!(plain.contains("Waiting for the result."));
        assert!(plain.contains("Show Output"));
    }

    #[test]
    fn escapes_stored_as_text_become_colour_codes() {
        let xunit = results(OUTPUT_XUNIT);
        let text = leaf_transcript(
            &leaf_of(&xunit, "Probe.OutputTests.Ansi_In_Helper"),
            &everything,
        );
        assert!(text.contains(&format!("{ESCAPE}[31mred text")), "{text:?}");
        assert!(!text.contains("\\x1b"));
        for trx in [ANSI_NUNIT, ANSI_MSTEST] {
            let results = results(trx);
            let name = results.keys().next().unwrap().clone();
            let text = leaf_transcript(&leaf_of(&results, &name), &everything);
            assert!(text.contains(&format!("{ESCAPE}[")), "{text:?}");
            assert!(!text.contains("\\u001b"), "{text:?}");
        }
    }

    #[test]
    fn a_backslash_x_that_is_not_an_escape_sequence_is_kept() {
        for kept in [
            "C:\\xml\\x1b",
            "\\x1b",
            "\\u001",
            "a\\",
            "\\\\x1b[",
            "\\x1c[",
        ] {
            let restored = restore_escapes(kept);
            if kept == "\\\\x1b[" {
                assert_eq!(restored, format!("\\{ESCAPE}["));
            } else {
                assert_eq!(restored, kept);
            }
        }
        assert_eq!(
            restore_escapes("\\x1b[31mA\\u001b[0m"),
            "\u{1b}[31mA\u{1b}[0m"
        );
    }

    #[test]
    fn output_beyond_the_tail_limit_keeps_the_end_and_counts_the_cut_lines() {
        // SYNTHETIC: 12,000 numbered lines built here.
        let stdout: String = (0..12_000)
            .map(|number| format!("line {number}\n"))
            .collect();
        let result = TestResult {
            test_name: "A.B".to_string(),
            outcome: crate::Outcome::Passed,
            duration: Duration::from_millis(3),
            message: None,
            stack_trace: None,
            stdout: Some(stdout),
            stderr: None,
            started: None,
            output_bytes_dropped: 2_048,
        };
        let leaf = TranscriptLeaf {
            result: Some(&result),
            ..TranscriptLeaf::new("A.B", TestState::Passed)
        };
        let plain = visible(&leaf_transcript(&leaf, &everything));
        assert!(plain.contains("... 7000 earlier lines not shown (Copy Output copies all)"));
        assert!(plain.contains("... 2048 bytes of output were cut by the 1 MiB limit"));
        assert!(plain.contains("line 11999\n"));
        assert!(plain.contains("\nline 7000\n"));
        assert!(!plain.contains("\nline 6999\n"));
    }

    #[test]
    fn stderr_is_its_own_section_and_both_sections_can_appear() {
        let nunit = results(OUTPUT_NUNIT);
        let plain = visible(&leaf_transcript(
            &leaf_of(&nunit, "Console_Error"),
            &everything,
        ));
        assert!(
            plain.contains("\nError output\nnunit console error"),
            "{plain}"
        );
        assert!(!plain.contains("\nOutput\n"), "{plain}");
        let mut both = nunit["Console_Error"].clone();
        both.stdout = Some("to stdout".to_string());
        let leaf = TranscriptLeaf {
            result: Some(&both),
            ..TranscriptLeaf::new("Console_Error", TestState::Passed)
        };
        let plain = visible(&leaf_transcript(&leaf, &everything));
        let stdout_at = plain.find("\nOutput\nto stdout").unwrap();
        let stderr_at = plain.find("\nError output\nnunit console error").unwrap();
        assert!(stdout_at < stderr_at);
    }

    fn demo_leaves(results: &HashMap<String, TestResult>) -> Vec<TranscriptLeaf<'_>> {
        let mut names: Vec<&String> = results.keys().collect();
        names.sort();
        names
            .into_iter()
            .map(|name| leaf_of(results, name))
            .collect()
    }

    #[test]
    fn a_theory_method_lists_failed_rows_in_full_then_the_others() {
        let results = results(DEMO_TRX);
        let leaves: Vec<TranscriptLeaf> = demo_leaves(&results)
            .into_iter()
            .filter(|leaf| leaf.name.contains("Theory_OneFails"))
            .collect();
        assert_eq!(leaves.len(), 2);
        let plain = visible(&group_transcript("Theory_OneFails", &leaves, &relative));
        assert!(
            plain.starts_with("FAILED Theory_OneFails  2 tests, 1 passed, 1 failed, 0 skipped"),
            "{plain}"
        );
        let failed_at = plain
            .find("FAILED  Demo.Tests.SampleTests.Theory_OneFails(a: 2, b: 3)")
            .unwrap();
        let passed_at = plain
            .find("PASSED  Demo.Tests.SampleTests.Theory_OneFails(a: 1, b: 1)")
            .unwrap();
        assert!(failed_at < passed_at, "{plain}");
        assert!(plain.contains("Stack trace"), "the failed row is in full");
    }

    #[test]
    fn a_class_transcript_puts_failed_tests_first_in_full_then_one_line_per_other_test_then_counts()
    {
        let results = results(DEMO_TRX);
        let leaves = demo_leaves(&results);
        let plain = visible(&group_transcript(
            "Demo.Tests.SampleTests",
            &leaves,
            &relative,
        ));
        assert!(
            plain.starts_with(
                "FAILED Demo.Tests.SampleTests  7 tests, 3 passed, 3 failed, 1 skipped"
            ),
            "{plain}"
        );
        let last_failed = plain.rfind("FAILED  Demo.Tests").unwrap();
        let first_passed = plain.find("\nPASSED  Demo.Tests").unwrap();
        assert!(last_failed < first_passed, "{plain}");
        assert!(plain.contains("SKIPPED  Demo.Tests.SampleTests.Skipped_Test"));
        assert!(plain.contains(&"-".repeat(40)));
    }

    fn many_failures(count: usize) -> (Vec<TestResult>, Vec<String>) {
        // SYNTHETIC: `count` failures with a message and a three-frame stack.
        let results = (0..count)
            .map(|number| TestResult {
                test_name: format!("Ns.Class{}.Test{number}", number % 7),
                outcome: crate::Outcome::Failed,
                duration: Duration::from_millis(1),
                message: Some(format!("Expected {number} but found {}\nsecond line", number + 1)),
                stack_trace: Some(
                    "   at Ns.Class.Test() in /work/Ns/File.cs:line 12\n   at Xunit.Do()\n   at Xunit.Run()"
                        .to_string(),
                ),
                stdout: Some("some output".to_string()),
                stderr: None,
                started: None,
                output_bytes_dropped: 0,
            })
            .collect::<Vec<_>>();
        let names = results
            .iter()
            .map(|result| result.test_name.clone())
            .collect();
        (results, names)
    }

    #[test]
    fn failures_beyond_the_detail_limit_are_one_line_each() {
        let (results, names) = many_failures(40);
        let leaves: Vec<TranscriptLeaf> = results
            .iter()
            .zip(&names)
            .map(|(result, name)| TranscriptLeaf {
                result: Some(result),
                ..TranscriptLeaf::new(name, TestState::Failed)
            })
            .collect();
        let plain = visible(&group_transcript("Ns", &leaves, &everything));
        assert_eq!(plain.matches("Stack trace").count(), MAX_DETAILED_FAILURES);
        assert!(plain.contains("and 15 more failed tests: select them to read"));
        assert!(plain.contains("FAILED  Ns.Class4.Test39  Expected 39 but found 40"));
    }

    #[test]
    fn a_group_of_five_thousand_failures_stays_small_and_fast() {
        let (results, names) = many_failures(5_000);
        let leaves: Vec<TranscriptLeaf> = results
            .iter()
            .zip(&names)
            .map(|(result, name)| TranscriptLeaf {
                result: Some(result),
                ..TranscriptLeaf::new(name, TestState::Failed)
            })
            .collect();
        let started = std::time::Instant::now();
        let text = group_transcript("Ns", &leaves, &everything);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        assert!(text.len() < 400 * 1024, "{} bytes", text.len());
        let plain = visible(&text);
        assert!(plain.starts_with("FAILED Ns  5000 tests, 0 passed, 5000 failed"));
        assert!(plain.contains(&format!("and {} more", 4_975 - MAX_LISTED_ROWS)));
    }

    #[test]
    fn a_group_without_tests_says_so() {
        assert_eq!(
            visible(&group_transcript("Empty", &[], &everything)),
            "Empty\n\nThere are no tests here yet.\n"
        );
    }

    #[test]
    fn history_lists_the_earlier_runs_newest_first_at_most_ten() {
        let results = results(DEMO_TRX);
        let name = "Demo.Tests.SampleTests.Passes_AndWritesOutput";
        let entries: Vec<HistoryEntry> = (0..13)
            .map(|number| HistoryEntry {
                state: if number == 12 {
                    TestState::Passed
                } else {
                    TestState::Failed
                },
                duration: Duration::from_millis(number + 1),
                started: Some(format!("10:00:{number:02}")),
            })
            .collect();
        let mut leaf = leaf_of(&results, name);
        leaf.history = entries.iter().collect();
        let plain = visible(&leaf_transcript(&leaf, &everything));
        let history = plain.split("\nHistory\n").nth(1).unwrap();
        let lines: Vec<&str> = history.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), MAX_HISTORY_LINES);
        assert_eq!(
            lines[0], "  FAILED  12 ms  10:00:11",
            "the newest earlier run first"
        );
        assert_eq!(lines[9], "  FAILED  3 ms  10:00:02");
        let mut alone = leaf_of(&results, name);
        alone.history = entries[12..].iter().collect();
        assert!(!visible(&leaf_transcript(&alone, &everything)).contains("History"));
    }

    #[test]
    fn file_uri_percent_encodes_spaces_and_keeps_slashes_and_the_line() {
        assert_eq!(
            file_uri("/a/My Dir/F.cs", Some(21)),
            "file:///a/My%20Dir/F.cs:21"
        );
        assert_eq!(file_uri("/a/b.cs", None), "file:///a/b.cs");
        assert_eq!(
            file_uri("C:\\a b\\F.cs", Some(3)),
            "file:///C:/a%20b/F.cs:3"
        );
        assert_eq!(file_uri("/a/é#.cs", None), "file:///a/%C3%A9%23.cs");
    }

    #[test]
    fn osc8_link_wraps_the_text_with_st_terminated_sequences() {
        assert_eq!(
            osc8_link("file:///a.cs:1", "a.cs:1"),
            "\u{1b}]8;;file:///a.cs:1\u{1b}\\a.cs:1\u{1b}]8;;\u{1b}\\"
        );
    }

    #[test]
    fn restored_display_offset_turns_a_distance_from_the_top_into_the_terminal_offset_and_clamps() {
        // 100 lines in all, a 25-line screen: 75 lines of scroll. The top is offset 75.
        assert_eq!(restored_display_offset(0, 25, 100), 75);
        assert_eq!(restored_display_offset(10, 25, 100), 65);
        assert_eq!(restored_display_offset(75, 25, 100), 0);
        assert_eq!(
            restored_display_offset(500, 25, 100),
            0,
            "clamped to the end"
        );
        assert_eq!(
            restored_display_offset(5, 25, 20),
            0,
            "text shorter than the screen"
        );
    }

    #[test]
    fn to_crlf_converts_every_lone_lf_and_keeps_existing_crlf() {
        assert_eq!(to_crlf("a\nb\r\nc\n\nd"), "a\r\nb\r\nc\r\n\r\nd");
        assert_eq!(to_crlf(""), "");
        assert_eq!(to_crlf("é\n"), "é\r\n");
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn sole_test_console_lines_keeps_the_lines_before_the_first_progress_line_without_adapter_lines()
     {
        assert_eq!(
            sole_test_console_lines(&lines(SINGLE_STREAM)),
            vec!["console line of the only test", "second console line"]
        );
        assert!(sole_test_console_lines(&lines(TARGET_STREAM)).is_empty());
        assert!(sole_test_console_lines(&[]).is_empty());
    }

    #[test]
    fn a_leaf_with_data_rows_is_a_header_and_the_group_layout_over_its_rows() {
        let results = results(DATA_ROWS_TRX);
        let mut rows: Vec<TestResult> = results
            .values()
            .filter(|result| result.test_name.contains("Opaque"))
            .cloned()
            .collect();
        rows.sort_by(|left, right| left.test_name.cmp(&right.test_name));
        let name = "Probe.DataRowTests.Theory_NonSerializable";
        let leaf = TranscriptLeaf {
            data_rows: &rows,
            result: rows.last(),
            ..TranscriptLeaf::new(name, TestState::Failed)
        };
        let plain = visible(&leaf_transcript(&leaf, &everything));
        assert!(plain.starts_with(&format!("FAILED  {name}")), "{plain}");
        assert!(
            plain.contains("FAILED  Theory_NonSerializable(value: Opaque(2))"),
            "{plain}"
        );
        assert!(
            plain.contains("PASSED  Theory_NonSerializable(value: Opaque(1))"),
            "{plain}"
        );
        assert!(
            plain.contains("Stack trace"),
            "the failed row is in full: {plain}"
        );
        assert!(!plain.contains("has not run"));
    }

    #[test]
    fn a_leaf_that_was_the_only_test_of_its_run_shows_the_run_output_section_only_when_nothing_was_captured()
     {
        let results = results(DATA_ROWS_TRX);
        let name = "Probe.DataRowTests.Console_Only_Passes";
        let console = sole_test_console_lines(&lines(SINGLE_STREAM));
        let mut leaf = leaf_of(&results, name);
        leaf.run_output = Some(&console);
        let plain = visible(&leaf_transcript(&leaf, &everything));
        assert!(
            plain.contains("\nRun output (only this test ran)\nconsole line of the only test\nsecond console line\n"),
            "{plain}"
        );
        assert!(!plain.contains("Nothing was captured"));

        let xunit = self::results(OUTPUT_XUNIT);
        let mut captured = leaf_of(&xunit, "Probe.OutputTests.Helper_Passes");
        captured.run_output = Some(&console);
        let plain = visible(&leaf_transcript(&captured, &everything));
        assert!(!plain.contains("Run output"), "captured output wins");
    }

    #[test]
    fn a_queued_leaf_says_queued_and_a_missing_row_says_it_waits_for_the_list() {
        let mut queued = TranscriptLeaf::new("A.B", TestState::NotRun);
        queued.queued = true;
        let plain = visible(&leaf_transcript(&queued, &everything));
        assert!(plain.contains("Queued: this run waits for the running listing or run to end."));
        let mut missing = TranscriptLeaf::new("A.B", TestState::NotRun);
        missing.awaiting_list = Some("Demo.Tests/Demo.Tests.csproj");
        let plain = visible(&leaf_transcript(&missing, &everything));
        assert!(plain.contains(
            "Waiting for the list of tests of Demo.Tests/Demo.Tests.csproj. The result appears when it is read."
        ));
    }

    #[test]
    fn run_output_header_shows_command_directory_and_exit_code_once_known() {
        let running = visible(&run_output_header("dotnet test x.csproj", "/work/x", None));
        assert_eq!(running, "$ dotnet test x.csproj\nin /work/x\nrunning\n\n");
        assert!(visible(&run_output_header("c", "d", Some(Some(1)))).contains("exit code 1"));
        assert!(visible(&run_output_header("c", "d", Some(None))).contains("stopped by a signal"));
    }

    // TEST stage (round 1), SYNTHETIC edge cases of the text helpers.
    #[test]
    fn restore_escapes_survives_a_trailing_backslash_a_cut_spelling_and_multibyte_text() {
        assert_eq!(restore_escapes("end\\"), "end\\");
        assert_eq!(restore_escapes("cut \\x1b"), "cut \\x1b");
        assert_eq!(restore_escapes("\\u001b"), "\\u001b");
        assert_eq!(restore_escapes("é\\é\\x1b[0m"), "é\\é\u{1b}[0m");
        assert_eq!(restore_escapes("\\\\x1b[1m"), "\\\u{1b}[1m");
        assert_eq!(restore_escapes(""), "");
    }

    #[test]
    fn to_crlf_keeps_a_lone_cr_and_handles_empty_and_trailing_newlines() {
        assert_eq!(to_crlf(""), "");
        assert_eq!(to_crlf("a\rb"), "a\rb");
        assert_eq!(to_crlf("a\n"), "a\r\n");
        assert_eq!(to_crlf("\n\n"), "\r\n\r\n");
        assert_eq!(to_crlf("a\r\nb\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn file_uri_of_an_empty_path_and_a_relative_path_never_panics() {
        assert_eq!(file_uri("", None), "file:///");
        assert_eq!(file_uri("rel/F.cs", Some(1)), "file:///rel/F.cs:1");
        assert_eq!(file_uri("/a%20b/F.cs", None), "file:///a%2520b/F.cs");
    }
}
