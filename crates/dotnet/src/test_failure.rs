use crate::StackFrame;

/// What a failed assertion said it expected and what it found, as the framework printed them (a
/// string's surrounding quotes are removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedActual {
    pub expected: String,
    pub actual: String,
}

/// Finds the expected and the actual value in the message of a failed test. Only the shapes that
/// xunit (`Assert.Equal`), NUnit, MSTest and FluentAssertions 7 print for one comparison are
/// understood; anything else, and a message that reports several comparisons, is `None` and the
/// caller shows the plain text.
pub fn parse_expected_actual(message: &str) -> Option<ExpectedActual> {
    from_arrows(message)
        .or_else(|| from_expected_lines(message))
        .or_else(|| from_mstest(message))
        .or_else(|| from_fluent_assertions(message))
}

/// FluentAssertions on two strings that differ:
///
/// ```text
/// Expected actual to be the same string, but they differ at index 6:
///          ↓ (actual)
///   "hello world"
///   "hello there"
///          ↑ (expected).
/// ```
fn from_arrows(message: &str) -> Option<ExpectedActual> {
    let lines: Vec<&str> = message.lines().collect();
    let arrow = lines.iter().position(|line| {
        line.contains('↓') && (line.contains("(actual)") || line.contains("(expected)"))
    })?;
    let first = unquote(lines.get(arrow + 1)?.trim());
    let second = unquote(lines.get(arrow + 2)?.trim());
    let first_is_actual = lines.get(arrow)?.contains("(actual)");
    let (expected, actual) = if first_is_actual {
        (second, first)
    } else {
        (first, second)
    };
    Some(ExpectedActual { expected, actual })
}

/// xunit (`Expected: 3` / `Actual:   2`) and NUnit (`Expected: 3` / `But was:  2`): the first
/// `Expected:` line and the first `Actual:` or `But was:` line after it.
fn from_expected_lines(message: &str) -> Option<ExpectedActual> {
    let mut lines = message.lines().map(str::trim_start);
    let expected = lines.find_map(|line| line.strip_prefix("Expected:"))?;
    // `Assert.NotEqual` prints `Expected: Not 1` (NUnit: `not 1`): that is not a value to compare.
    if expected.trim_start().to_lowercase().starts_with("not ") {
        return None;
    }
    let actual = lines.find_map(|line| {
        line.strip_prefix("Actual:")
            .or_else(|| line.strip_prefix("But was:"))
    })?;
    Some(ExpectedActual {
        expected: unquote(expected.trim()),
        actual: unquote(actual.trim()),
    })
}

/// MSTest: `Assert.AreEqual failed. Expected:<hello there>. Actual:<hello world>. message`.
fn from_mstest(message: &str) -> Option<ExpectedActual> {
    let after = message.split_once("Expected:<")?.1;
    let (expected, after) = after.split_once(">. Actual:<")?;
    let actual = after
        .split_once(">. ")
        .map(|(actual, _)| actual)
        .or_else(|| after.strip_suffix(">."))
        .or_else(|| after.strip_suffix('>'))?;
    Some(ExpectedActual {
        expected: expected.to_string(),
        actual: actual.to_string(),
    })
}

/// FluentAssertions 7 on one comparison, read from the first line only:
/// `Expected count to be 3, but found 2.`,
/// `Expected string to be "b" because ..., but "a" differs near "a" (index 0).`,
/// `Expected collection to be equal to {1, 2, 4}, but {1, 2, 3} differs at index 2.`.
/// A message with more than one `Expected` line (an assertion scope) is not read.
fn from_fluent_assertions(message: &str) -> Option<ExpectedActual> {
    if message
        .lines()
        .filter(|line| line.starts_with("Expected "))
        .count()
        != 1
    {
        return None;
    }
    let first = message.lines().next()?.trim_end();
    if !first.starts_with("Expected ") {
        return None;
    }
    if let Some((_, after)) = first.split_once(" to be equal to ") {
        let (expected, rest) = after.split_once(", but ")?;
        let actual = rest.split_once(" differs at index")?.0;
        return Some(ExpectedActual {
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    let (_, after) = first.split_once(" to be ")?;
    if let Some((expected, actual)) = after.rsplit_once(", but found ") {
        let actual = actual.strip_suffix('.').unwrap_or(actual);
        return Some(ExpectedActual {
            expected: unquote(expected_value(expected)),
            actual: unquote(actual),
        });
    }
    let (expected, rest) = after.rsplit_once(", but \"")?;
    let expected = expected_value(expected);
    let actual = [
        "\" differs near ",
        "\" has a length of ",
        "\" differs at index",
    ]
    .iter()
    .filter_map(|marker| rest.find(marker))
    .min()
    .map(|end| &rest[..end])?;
    Some(ExpectedActual {
        expected: unquote(expected),
        actual: actual.to_string(),
    })
}

/// The expected value without the `because ...` or `with a length of N` that FluentAssertions adds
/// after it. A quoted string is cut after its closing quote, found by the marker that follows it, so
/// that a `because` inside the string stays part of it.
fn expected_value(expected: &str) -> &str {
    if !expected.starts_with('"') {
        return expected
            .split_once(" because ")
            .map_or(expected, |(value, _)| value);
    }
    ["\" because ", "\" with a length of "]
        .iter()
        .filter_map(|marker| expected.find(marker))
        .min()
        .map_or(expected, |quote| &expected[..quote + 1])
}

fn unquote(text: &str) -> String {
    text.strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or(text)
        .to_string()
}

/// One entry of a folded stack trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameGroup {
    /// A frame with a source location: the test's own code, or code the project built.
    User(StackFrame),
    /// Consecutive frames without a source location (framework and library code), folded.
    Hidden(Vec<StackFrame>),
}

/// Keeps the frames that point at a source file and folds each run of the others into one group. A
/// path that a source-linked build records (`/_/src/...`) points at no file here, so its frame is
/// folded too.
pub fn fold_frames(frames: Vec<StackFrame>) -> Vec<FrameGroup> {
    let mut groups: Vec<FrameGroup> = Vec::new();
    for frame in frames {
        let is_user = frame
            .location
            .as_ref()
            .is_some_and(|location| !location.path.starts_with("/_/"));
        match (is_user, groups.last_mut()) {
            (true, _) => groups.push(FrameGroup::User(frame)),
            (false, Some(FrameGroup::Hidden(hidden))) => hidden.push(frame),
            (false, _) => groups.push(FrameGroup::Hidden(vec![frame])),
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::{TestResult, parse_trx, stack_frames};

    // Real: `dotnet test` of zed-dotnet-plan/design/proof/R1/work/assertions-probe/{Xunit,NUnit,MSTest}
    // with `--logger "trx;LogFilePrefix=zed"`. Source: zed-dotnet-plan/design/fixtures/R1
    // (SOURCES.txt has the commands). SYNTHETIC projects: the target has no failing test.
    const XUNIT: &str = include_str!("../fixtures/run.assertions-Xunit.trx");
    const NUNIT: &str = include_str!("../fixtures/run.assertions-NUnit.trx");
    const MSTEST: &str = include_str!("../fixtures/run.assertions-MSTest.trx");
    // Real: fixtures/TestsDemo (xunit, FluentAssertions), one run with a build.
    const DEMO: &str = include_str!("../fixtures/run.TestsDemo.all-with-build.trx");

    fn message_of(trx: &str, test: &str) -> String {
        let results: Vec<TestResult> = parse_trx(trx).unwrap();
        results
            .into_iter()
            .find(|result| {
                result.test_name == test || result.test_name.ends_with(&format!(".{test}"))
            })
            .and_then(|result| result.message)
            .unwrap_or_else(|| panic!("no message for {test}"))
    }

    fn parsed(trx: &str, test: &str) -> Option<(String, String)> {
        parse_expected_actual(&message_of(trx, test)).map(|pair| (pair.expected, pair.actual))
    }

    fn pair(expected: &str, actual: &str) -> Option<(String, String)> {
        Some((expected.to_string(), actual.to_string()))
    }

    #[test]
    fn xunit_assert_equal_gives_expected_and_actual() {
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_Strings"),
            pair("hello there", "hello world")
        );
        assert_eq!(parsed(XUNIT, "XunitAssertions.Equal_Ints"), pair("3", "2"));
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_Doubles"),
            pair("2,5", "1,5")
        );
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_Lists"),
            pair("[1, 2, 3]", "[1, 2, 4]")
        );
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_Records"),
            pair(
                "Person { Name = Ada, Age = 36 }",
                "Person { Name = Ada, Age = 37 }"
            )
        );
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_EmptyVsText"),
            pair("", "abc")
        );
        assert_eq!(
            parsed(XUNIT, "XunitAssertions.Equal_MultiLineStrings"),
            pair(
                "line one\\nline two\\nline three",
                "line one\\nline 2\\nline three"
            )
        );
    }

    #[test]
    fn xunit_keeps_the_ellipsis_of_long_strings() {
        let (expected, actual) = parsed(XUNIT, "XunitAssertions.Equal_LongStrings").unwrap();
        assert!(expected.starts_with("···\"a") && expected.ends_with("b\"···"));
        assert!(expected.contains('X') && actual.contains('Y'));
    }

    #[test]
    fn xunit_messages_without_two_values_are_plain_text() {
        assert_eq!(parsed(XUNIT, "XunitAssertions.True_Fails"), None);
        assert_eq!(parsed(XUNIT, "XunitAssertions.Null_Fails"), None);
    }

    #[test]
    fn fluent_assertions_strings_read_the_arrows() {
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_Strings"),
            pair("hello there", "hello world")
        );
        assert_eq!(
            parsed(DEMO, "SampleTests.Fails_WithExpectedActual"),
            pair("hello there", "hello world")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_MultiLineStrings"),
            pair("…one\\nline 2", "…one\\nline two"),
            "the first quoted line is the actual one"
        );
    }

    #[test]
    fn fluent_assertions_one_line_messages() {
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_Ints"),
            pair("3", "2")
        );
        assert_eq!(parsed(DEMO, "Theory_OneFails(a: 2, b: 3)"), pair("3", "2"));
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.BeTrue_Fails"),
            pair("True", "False")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.BeEquivalentTo_Objects"),
            pair("37", "36")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.BeEquivalentTo_Collections"),
            pair("4", "3")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Equal_Collections"),
            pair("{1, 2, 4}", "{1, 2, 3}")
        );
    }

    #[test]
    fn fluent_assertions_quoted_strings_with_because_length_and_inner_quotes() {
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_Strings_WithBecause"),
            pair("b", "a")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_StringsDifferInLength"),
            pair("abcd", "abc")
        );
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Be_Quoted_Strings"),
            pair("say \"ho\"", "say \"hi\"")
        );
    }

    #[test]
    fn an_assertion_scope_with_several_failures_is_plain_text() {
        assert_eq!(
            parsed(XUNIT, "FluentAssertionsFailures.Scope_SeveralFailures"),
            None
        );
    }

    #[test]
    fn nunit_reads_expected_and_but_was() {
        assert_eq!(
            parsed(NUNIT, "Equal_Strings"),
            pair("hello there", "hello world")
        );
        assert_eq!(parsed(NUNIT, "Equal_Ints"), pair("3", "2"));
        assert_eq!(
            parsed(NUNIT, "Equal_Lists"),
            pair("3", "4"),
            "NUnit names the first differing element"
        );
        assert_eq!(parsed(NUNIT, "Equal_WithMessage"), pair("3", "2"));
        assert_eq!(parsed(NUNIT, "True_Fails"), pair("True", "False"));
    }

    #[test]
    fn mstest_reads_the_angle_brackets() {
        assert_eq!(
            parsed(MSTEST, "AreEqual_Strings"),
            pair("hello there", "hello world")
        );
        assert_eq!(parsed(MSTEST, "AreEqual_Ints"), pair("3", "2"));
        assert_eq!(parsed(MSTEST, "AreEqual_WithMessage"), pair("3", "2"));
        assert_eq!(parsed(MSTEST, "IsTrue_Fails"), None);
    }

    #[test]
    fn exceptions_and_unrelated_text_are_plain_text() {
        assert_eq!(
            parse_expected_actual("System.InvalidOperationException : boom from level 2"),
            None
        );
        assert_eq!(parse_expected_actual(""), None);
        assert_eq!(parse_expected_actual("Expected: 3"), None);
        assert_eq!(parse_expected_actual("Expected x to be 3"), None);
    }

    fn frames_of(trx: &str, test: &str) -> Vec<StackFrame> {
        let results = parse_trx(trx).unwrap();
        let result = results
            .into_iter()
            .find(|result| result.test_name.ends_with(test))
            .unwrap();
        stack_frames(result.stack_trace.as_deref().unwrap_or(""))
    }

    #[test]
    fn a_real_stack_keeps_the_user_frame_and_folds_the_rest() {
        let groups = fold_frames(frames_of(DEMO, "SampleTests.Fails_WithExpectedActual"));
        let shape: Vec<String> = groups
            .iter()
            .map(|group| match group {
                FrameGroup::User(frame) => {
                    format!("user {}", frame.text.split(" in ").next().unwrap())
                }
                FrameGroup::Hidden(hidden) => format!("hidden {}", hidden.len()),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "hidden 9",
                "user at Demo.Tests.SampleTests.Fails_WithExpectedActual()",
                "hidden 2"
            ]
        );
    }

    #[test]
    fn a_nested_throw_keeps_every_user_frame_in_order() {
        let groups = fold_frames(frames_of(DEMO, "SampleTests.Throws_FromNestedCall"));
        let users = groups
            .iter()
            .filter(|group| matches!(group, FrameGroup::User(_)))
            .count();
        assert_eq!(users, 3);
        assert!(matches!(groups.first(), Some(FrameGroup::User(_))));
        assert!(matches!(groups.last(), Some(FrameGroup::Hidden(hidden)) if hidden.len() == 2));
    }

    #[test]
    fn source_linked_and_empty_stacks() {
        let frame = |text: &str, path: Option<&str>| StackFrame {
            text: text.to_string(),
            location: path.map(|path| crate::SourceLocation {
                path: path.to_string(),
                line: 3,
            }),
        };
        let groups = fold_frames(vec![
            frame("a", Some("/_/src/Lib/File.cs")),
            frame("b", None),
            frame("c", Some("/work/Test.cs")),
        ]);
        assert_eq!(
            groups,
            vec![
                FrameGroup::Hidden(vec![
                    frame("a", Some("/_/src/Lib/File.cs")),
                    frame("b", None)
                ]),
                FrameGroup::User(frame("c", Some("/work/Test.cs"))),
            ]
        );
        assert_eq!(fold_frames(Vec::new()), Vec::new());
    }

    #[test]
    fn parse_expected_actual_never_panics_on_any_prefix_of_every_fixture_message() {
        let mut checked = 0;
        for trx in [XUNIT, NUNIT, MSTEST, DEMO] {
            for message in parse_trx(trx)
                .unwrap()
                .into_iter()
                .filter_map(|result| result.message)
            {
                for end in (0..=message.len()).filter(|end| message.is_char_boundary(*end)) {
                    parse_expected_actual(&message[..end]);
                    checked += 1;
                }
                for start in (0..=message.len()).filter(|start| message.is_char_boundary(*start)) {
                    parse_expected_actual(&message[start..]);
                }
            }
        }
        assert!(checked > 1000, "only {checked} prefixes were tried");
    }

    // SYNTHETIC messages below: shapes the real fixtures do not contain.
    #[test]
    fn windows_line_endings_are_read_like_unix_ones() {
        assert_eq!(
            parse_expected_actual(
                "Assert.Equal() Failure: Values differ\r\nExpected: 3\r\nActual:   2"
            ),
            Some(ExpectedActual {
                expected: "3".into(),
                actual: "2".into()
            })
        );
        assert_eq!(
            parse_expected_actual("  Expected: \"a\"\r\n  But was:  \"b\"\r\n"),
            Some(ExpectedActual {
                expected: "a".into(),
                actual: "b".into()
            })
        );
    }

    #[test]
    fn an_nunit_multiple_failures_message_is_plain_text() {
        let message = "Multiple failures or warnings in test:\n  1) Expected: 1\n  But was:  2\n\n  2) Expected: 3\n  But was:  4\n";
        assert_eq!(parse_expected_actual(message), None);
    }

    #[test]
    fn values_that_look_like_markers_do_not_confuse_the_parser() {
        // The value itself contains "Actual:" and "Expected:" text.
        let message = "Assert.Equal() Failure: Strings differ\nExpected: \"Actual: 1\"\nActual:   \"Expected: 2\"";
        assert_eq!(
            parse_expected_actual(message),
            Some(ExpectedActual {
                expected: "Actual: 1".into(),
                actual: "Expected: 2".into()
            })
        );
    }

    #[test]
    fn huge_and_non_ascii_messages_are_handled() {
        let big = format!(
            "Expected: {}\nActual: {}",
            "é".repeat(500_000),
            "ü".repeat(500_000)
        );
        let pair = parse_expected_actual(&big).unwrap();
        assert_eq!(pair.expected.chars().count(), 500_000);
        let many_lines = "Expected x to be 3\n".repeat(100_000);
        assert_eq!(parse_expected_actual(&many_lines), None);
        for message in [
            "\u{FEFF}Expected: 1\nActual: 2",
            "Expected:\nActual:",
            "↓ (actual)",
            "↓ (actual)\n\"a\"",
            "Expected a to be \"é\", but \"ü\" differs near \"ü\" (index 0).",
        ] {
            parse_expected_actual(message);
        }
    }

    #[test]
    fn a_not_equal_message_is_plain_text() {
        assert_eq!(
            parse_expected_actual(
                "Assert.NotEqual() Failure: Values are equal\nExpected: Not 1\nActual:   1"
            ),
            None
        );
        assert_eq!(
            parse_expected_actual("  Expected: not 1\n  But was:  1\n"),
            None
        );
        assert_eq!(
            parse_expected_actual(
                "Assert.Equal() Failure: Strings differ\nExpected: \"Not found\"\nActual:   \"Found\""
            ),
            Some(ExpectedActual {
                expected: "Not found".into(),
                actual: "Found".into()
            })
        );
    }

    #[test]
    fn a_because_inside_the_expected_string_stays_part_of_it() {
        assert_eq!(
            parse_expected_actual(
                "Expected string to be \"go because now\" with a length of 14, but \"go\" has a length of 2, differs near \"go\" (index 0)."
            ),
            Some(ExpectedActual {
                expected: "go because now".into(),
                actual: "go".into()
            })
        );
        assert_eq!(
            parse_expected_actual(
                "Expected string to be \"go because now\" because the reason, but \"go\" differs near \"go\" (index 0)."
            ),
            Some(ExpectedActual {
                expected: "go because now".into(),
                actual: "go".into()
            })
        );
    }

    #[test]
    fn an_empty_stack_and_a_frame_without_a_location_fold_without_panic() {
        assert_eq!(fold_frames(Vec::new()), Vec::new());
        let frame = StackFrame {
            text: "at X.Y()".to_string(),
            location: None,
        };
        assert_eq!(
            fold_frames(vec![frame.clone(), frame.clone()]),
            vec![FrameGroup::Hidden(vec![frame.clone(), frame])]
        );
    }
}
