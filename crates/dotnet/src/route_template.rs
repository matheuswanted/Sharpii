use std::collections::HashSet;

use anyhow::{Result, bail, ensure};

/// A URL path segment extracted from an HTTP client string literal, where an interpolated hole
/// (`{ticket.Uuid}`) becomes `Wildcard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpolatedSegment {
    Literal(String),
    Wildcard,
}

/// An ASP.NET route template such as `api/vendors/{vendorId:long}/documents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTemplate {
    /// Each segment is literal text and parameters in turn (`{id}`, `file.{ext}`, `{a}-{b}`).
    segments: Vec<Vec<Part>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Literal(String),
    Parameter(Parameter),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Parameter {
    name: String,
    constraints: Vec<String>,
    /// `{id?}`: the URL may leave the parameter out and nothing stands for its value.
    optional: bool,
    /// `{id=5}`: the URL may leave the parameter out and the default stands for its value, which
    /// the constraints judge like any other.
    default: Option<String>,
    catch_all: bool,
}

impl RouteTemplate {
    /// Fails for the templates ASP.NET refuses to register: unbalanced braces, a parameter
    /// without a name, an empty segment (`a//b`), two parameters in a row (`{a}{b}`), a repeated
    /// parameter name, a `?` outside braces, a catch-all that is not alone in the last segment,
    /// and an optional parameter that is not last in its segment (in a segment of several parts
    /// it must also follow a lone `.`, as in `{name}.{ext?}`).
    pub fn parse(template: &str) -> Result<RouteTemplate> {
        let template = template.trim();
        let template = template.strip_prefix("~/").unwrap_or(template);
        let template = template.trim_matches('/');
        if template.is_empty() {
            return Ok(RouteTemplate {
                segments: Vec::new(),
            });
        }
        let segments = split_segments(template)?
            .iter()
            .map(|segment| parse_segment(segment))
            .collect::<Result<Vec<_>>>()?;
        validate(&segments, template)?;
        Ok(RouteTemplate { segments })
    }

    /// Whether `url_path` (decoded; query and fragment are ignored) matches the template, the way
    /// ASP.NET Core's endpoint routing decides it. Literals compare ignoring case. A segment of
    /// several parts is matched from the right, each literal at its last occurrence, without
    /// backtracking. The checks of `regex`, `datetime` and custom constraints cannot be made
    /// here: they accept every value.
    pub fn matches(&self, url_path: &str) -> bool {
        let path = url_path.split(['?', '#']).next().unwrap_or_default();
        let path = path.strip_prefix('/').unwrap_or(path);
        let path = path.strip_suffix('/').unwrap_or(path);
        let mut tokens: Vec<(usize, &str)> = Vec::new();
        if !path.is_empty() {
            let mut start = 0;
            for token in path.split('/') {
                tokens.push((start, token));
                start += token.len() + 1;
            }
        }

        let mut checks: Vec<(&Parameter, &str)> = Vec::new();
        for (position, (offset, token)) in tokens.iter().enumerate() {
            let segment = self.segments.get(position);
            if let Some([Part::Parameter(parameter)]) = segment.map(Vec::as_slice)
                && parameter.catch_all
            {
                let remainder = path.get(*offset..).unwrap_or_default();
                if remainder.is_empty() {
                    return accepts_missing(parameter) && constraints_hold(&checks);
                }
                checks.push((parameter, remainder));
                return constraints_hold(&checks);
            }
            if token.is_empty() && position + 1 < tokens.len() {
                return false;
            }
            let Some(segment) = segment else {
                if token.is_empty() {
                    continue;
                }
                return false;
            };
            match segment.as_slice() {
                [Part::Literal(literal)] => {
                    if !equals_ignoring_case(literal, token) {
                        return false;
                    }
                }
                [Part::Parameter(parameter)] => {
                    if !token.is_empty() {
                        checks.push((parameter, token));
                    } else if !accepts_missing(parameter) {
                        return false;
                    }
                }
                parts => {
                    if !match_complex_segment(parts, token, &mut checks) {
                        return false;
                    }
                }
            }
        }
        for segment in self.segments.iter().skip(tokens.len()) {
            match segment.as_slice() {
                [Part::Parameter(parameter)] if accepts_missing(parameter) => {}
                _ => return false,
            }
        }
        constraints_hold(&checks)
    }

    /// Matches a pre-split URL path whose segments may be literals or interpolated `Wildcard`s.
    ///
    /// - A `Wildcard` always matches a pure parameter segment (even with `:guid`/`:int`
    ///   constraints).
    /// - A `Wildcard` matches a literal or complex segment only when `allow_wildcard_for_literal`
    ///   is true.
    /// - Parameter constraints on `Literal` segments are enforced only when `check_constraints` is
    ///   true.
    pub fn matches_interpolated(
        &self,
        segments: &[InterpolatedSegment],
        check_constraints: bool,
        allow_wildcard_for_literal: bool,
    ) -> bool {
        let mut checks: Vec<(&Parameter, &str)> = Vec::new();
        for (position, url_segment) in segments.iter().enumerate() {
            let segment = self.segments.get(position);
            if let Some([Part::Parameter(parameter)]) = segment.map(Vec::as_slice)
                && parameter.catch_all
            {
                let remaining = segments.get(position..).unwrap_or_default();
                if check_constraints {
                    let all_literal = remaining
                        .iter()
                        .all(|item| matches!(item, InterpolatedSegment::Literal(_)));
                    if all_literal {
                        let remainder = remaining
                            .iter()
                            .filter_map(|item| match item {
                                InterpolatedSegment::Literal(text) => Some(text.as_str()),
                                InterpolatedSegment::Wildcard => None,
                            })
                            .collect::<Vec<_>>()
                            .join("/");
                        if !constraints_accept(&parameter.constraints, &remainder) {
                            return false;
                        }
                    }
                    return constraints_hold(&checks);
                }
                return true;
            }
            let Some(segment) = segment else {
                return false;
            };
            match (segment.as_slice(), url_segment) {
                ([Part::Literal(literal)], InterpolatedSegment::Literal(token)) => {
                    if !equals_ignoring_case(literal, token) {
                        return false;
                    }
                }
                ([Part::Literal(_)], InterpolatedSegment::Wildcard) => {
                    if !allow_wildcard_for_literal {
                        return false;
                    }
                }
                ([Part::Parameter(parameter)], InterpolatedSegment::Literal(token)) => {
                    if !token.is_empty() {
                        checks.push((parameter, token.as_str()));
                    } else if check_constraints && !accepts_missing(parameter) {
                        return false;
                    } else if !check_constraints
                        && !(parameter.optional
                            || parameter.default.is_some()
                            || parameter.catch_all)
                    {
                        return false;
                    }
                }
                ([Part::Parameter(_)], InterpolatedSegment::Wildcard) => {}
                (parts, InterpolatedSegment::Literal(token)) => {
                    if !match_complex_segment(parts, token, &mut checks) {
                        return false;
                    }
                }
                (_, InterpolatedSegment::Wildcard) => {
                    if !allow_wildcard_for_literal {
                        return false;
                    }
                }
            }
        }
        for segment in self.segments.iter().skip(segments.len()) {
            match segment.as_slice() {
                [Part::Parameter(parameter)] if check_constraints && accepts_missing(parameter) => {
                }
                [Part::Parameter(parameter)]
                    if !check_constraints
                        && (parameter.optional
                            || parameter.default.is_some()
                            || parameter.catch_all) => {}
                _ => return false,
            }
        }
        if check_constraints {
            constraints_hold(&checks)
        } else {
            true
        }
    }

    /// Number of segments (0 for the empty template).
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Parameters across all segments; a catch-all counts as one.
    pub fn parameter_count(&self) -> usize {
        self.segments
            .iter()
            .flatten()
            .filter(|part| matches!(part, Part::Parameter(_)))
            .count()
    }

    /// Whether any segment holds literal text (`api`, `file.` in `file.{ext}`).
    pub fn has_literal(&self) -> bool {
        self.segments
            .iter()
            .flatten()
            .any(|part| matches!(part, Part::Literal(_)))
    }

    /// The same template with every constraint removed (`{id:guid}` becomes `{id}`). Optional
    /// marks, defaults and catch-alls stay.
    pub fn without_constraints(&self) -> RouteTemplate {
        let mut template = self.clone();
        for part in template.segments.iter_mut().flatten() {
            if let Part::Parameter(parameter) = part {
                parameter.constraints = Vec::new();
            }
        }
        template
    }

    /// The template without its first `count` segments, `None` when no segment is left. A tail of
    /// a valid template is valid, so nothing is validated again.
    pub fn without_leading_segments(&self, count: usize) -> Option<RouteTemplate> {
        let segments = self.segments.get(count..)?;
        if segments.is_empty() {
            return None;
        }
        Some(RouteTemplate {
            segments: segments.to_vec(),
        })
    }

    /// A URL path that matches the template.
    pub fn sample_url(&self) -> String {
        let segments: Vec<String> = self
            .segments
            .iter()
            .map(|segment| {
                segment
                    .iter()
                    .map(|part| match part {
                        Part::Literal(literal) => literal.clone(),
                        Part::Parameter(parameter) => sample_value(&parameter.constraints),
                    })
                    .collect()
            })
            .collect();
        format!("/{}", segments.join("/"))
    }
}

/// Splits on `/` outside braces.
fn split_segments(template: &str) -> Result<Vec<String>> {
    let label = shown(template);
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut characters = template.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '{' if depth == 0 && characters.peek() == Some(&'{') => {
                current.push_str("{{");
                characters.next();
                continue;
            }
            '}' if depth == 0 && characters.peek() == Some(&'}') => {
                current.push_str("}}");
                characters.next();
                continue;
            }
            '{' => depth += 1,
            '}' => {
                ensure!(depth > 0, "unmatched '}}' in route template {label:?}");
                depth -= 1;
            }
            '/' if depth == 0 => {
                ensure!(
                    !current.is_empty(),
                    "empty segment in route template {label:?}"
                );
                segments.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(character);
    }
    ensure!(depth == 0, "unclosed '{{' in route template {label:?}");
    ensure!(
        !current.is_empty(),
        "empty segment in route template {label:?}"
    );
    segments.push(current);
    Ok(segments)
}

fn parse_segment(segment: &str) -> Result<Vec<Part>> {
    let label = shown(segment);
    let characters: Vec<char> = segment.chars().collect();
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut index = 0;
    while let Some(character) = characters.get(index) {
        match character {
            '{' if characters.get(index + 1) == Some(&'{') => {
                literal.push('{');
                index += 2;
            }
            '{' => {
                if !literal.is_empty() {
                    parts.push(Part::Literal(std::mem::take(&mut literal)));
                }
                let mut depth = 1;
                let mut end = index + 1;
                while depth > 0 {
                    match characters.get(end) {
                        Some('{') => depth += 1,
                        Some('}') => depth -= 1,
                        Some(_) => {}
                        None => bail!("unclosed '{{' in route template segment {label:?}"),
                    }
                    end += 1;
                }
                let inner: String = characters
                    .get(index + 1..end - 1)
                    .unwrap_or_default()
                    .iter()
                    .collect();
                parts.push(Part::Parameter(parse_parameter(&inner)?));
                index = end;
            }
            '}' => {
                ensure!(
                    characters.get(index + 1) == Some(&'}'),
                    "unmatched '}}' in route template segment {label:?}"
                );
                literal.push('}');
                index += 2;
            }
            '?' => bail!("a literal '?' in route template segment {label:?}"),
            other => {
                literal.push(*other);
                index += 1;
            }
        }
    }
    if !literal.is_empty() {
        parts.push(Part::Literal(literal));
    }
    Ok(parts)
}

fn parse_parameter(inner: &str) -> Result<Parameter> {
    let catch_all = inner.starts_with('*');
    let rest = inner.trim_start_matches('*');
    let name_end = rest.find([':', '=']).unwrap_or(rest.len());
    let (name, tail) = rest.split_at(name_end);
    let (name, mut optional) = match name.strip_suffix('?') {
        Some(name) => (name, true),
        None => (name, false),
    };
    ensure!(
        !name.is_empty(),
        "route parameter without a name in {{{inner}}}"
    );

    let mut default = None;
    let mut constraints = Vec::new();
    if let Some(constraint_text) = tail.strip_prefix(':') {
        let mut depth = 0i32;
        let mut current = String::new();
        let mut characters = constraint_text.char_indices();
        while let Some((position, character)) = characters.next() {
            match character {
                '(' => depth += 1,
                ')' => depth -= 1,
                ':' if depth == 0 => {
                    constraints.push(std::mem::take(&mut current));
                    continue;
                }
                '=' if depth == 0 => {
                    default = constraint_text.get(position + 1..).map(str::to_string);
                    break;
                }
                _ => {}
            }
            current.push(character);
        }
        constraints.push(current);
        if let Some(last) = constraints.last_mut()
            && let Some(stripped) = last.strip_suffix('?')
        {
            *last = stripped.to_string();
            optional = true;
        }
    } else if let Some(text) = tail.strip_prefix('=') {
        default = Some(text.to_string());
    }
    ensure!(
        !(default.is_some() && (optional || inner.ends_with('?'))),
        "route parameter {{{inner}}} has a default value and is optional"
    );
    ensure!(
        !(catch_all && optional),
        "a catch-all parameter cannot be optional in {{{inner}}}"
    );
    Ok(Parameter {
        name: name.to_string(),
        constraints,
        optional,
        default,
        catch_all,
    })
}

fn validate(segments: &[Vec<Part>], template: &str) -> Result<()> {
    let label = shown(template);
    let mut names: HashSet<String> = HashSet::new();
    for (position, segment) in segments.iter().enumerate() {
        for (index, part) in segment.iter().enumerate() {
            let Part::Parameter(parameter) = part else {
                continue;
            };
            let lowercase = parameter.name.to_lowercase();
            ensure!(
                names.insert(lowercase),
                "parameter {:?} appears twice in route template {label:?}",
                shown(&parameter.name)
            );
            ensure!(
                !matches!(
                    index
                        .checked_sub(1)
                        .and_then(|previous| segment.get(previous)),
                    Some(Part::Parameter(_))
                ),
                "two parameters in a row in route template {label:?}"
            );
            if parameter.catch_all {
                ensure!(
                    segment.len() == 1 && position + 1 == segments.len(),
                    "a catch-all parameter must be the whole last segment of route template {label:?}"
                );
            }
            if parameter.optional && segment.len() > 1 {
                let follows_period = index
                    .checked_sub(1)
                    .and_then(|previous| segment.get(previous))
                    .is_some_and(|part| matches!(part, Part::Literal(text) if text == "."));
                ensure!(
                    index + 1 == segment.len() && follows_period,
                    "an optional parameter in a segment of several parts must come last, after a '.', in route template {label:?}"
                );
            }
        }
    }
    Ok(())
}

/// The start of `text` for an error message, so a hostile template cannot make a huge one.
fn shown(text: &str) -> String {
    let mut shown: String = text.chars().take(80).collect();
    if shown.len() < text.len() {
        shown.push_str("...");
    }
    shown
}

fn constraints_hold(checks: &[(&Parameter, &str)]) -> bool {
    checks
        .iter()
        .all(|(parameter, value)| constraints_accept(&parameter.constraints, value))
}

/// Whether the URL may leave the parameter out. A default is judged by the constraints like a
/// value from the URL, and an empty catch-all counts as a missing value.
fn accepts_missing(parameter: &Parameter) -> bool {
    if let Some(default) = &parameter.default {
        constraints_accept(&parameter.constraints, default)
    } else if parameter.optional {
        true
    } else {
        parameter.catch_all && constraints_accept(&parameter.constraints, "")
    }
}

/// How ASP.NET writes a segment such as `{name}.{ext?}`: the `.` before a trailing optional
/// parameter may be left out together with the parameter.
fn has_optional_separator(parts: &[Part]) -> bool {
    matches!(
        parts,
        [
            ..,
            Part::Literal(period),
            Part::Parameter(Parameter { optional: true, .. }),
        ] if period == "."
    )
}

fn match_complex_segment<'a, 't>(
    parts: &'a [Part],
    text: &'t str,
    checks: &mut Vec<(&'a Parameter, &'t str)>,
) -> bool {
    if has_optional_separator(parts) {
        let mut attempt = Vec::new();
        if match_parts_from_the_right(parts, text, &mut attempt) {
            checks.extend(attempt);
            return true;
        }
        let without_tail = parts
            .get(..parts.len().saturating_sub(2))
            .unwrap_or_default();
        if !text.ends_with('.') && match_parts_from_the_right(without_tail, text, checks) {
            return true;
        }
        return false;
    }
    match_parts_from_the_right(parts, text, checks)
}

/// ASP.NET's `MatchComplexSegment`: walk the parts from the right, find each literal at its last
/// occurrence before the part to its right (leaving one character for a parameter between them),
/// and give each parameter the text in between. The last part must end the text if it is a literal
/// and the first part must start it. A parameter cannot be empty.
fn match_parts_from_the_right<'a, 't>(
    parts: &'a [Part],
    text: &'t str,
    checks: &mut Vec<(&'a Parameter, &'t str)>,
) -> bool {
    if parts.is_empty() {
        return text.is_empty();
    }
    let folded: Vec<char> = text.chars().map(fold_character).collect();
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(offset, _)| offset)
        .chain([text.len()])
        .collect();
    let slice = |from: usize, to: usize| -> &'t str {
        match (boundaries.get(from), boundaries.get(to)) {
            (Some(from), Some(to)) => text.get(*from..*to).unwrap_or_default(),
            _ => "",
        }
    };
    let mut end = folded.len();
    let mut pending: Option<(&Parameter, usize)> = None;
    let mut found: Vec<(&Parameter, &str)> = Vec::new();
    for (index, part) in parts.iter().enumerate().rev() {
        match part {
            Part::Parameter(parameter) => pending = Some((parameter, end)),
            Part::Literal(literal) => {
                let literal: Vec<char> = literal.chars().map(fold_character).collect();
                let start = if index + 1 == parts.len() {
                    folded
                        .len()
                        .checked_sub(literal.len())
                        .filter(|start| window_equals(&folded, *start, &literal))
                } else {
                    let limit = if pending.is_some() {
                        end.saturating_sub(1)
                    } else {
                        end
                    };
                    last_occurrence(&folded, &literal, limit)
                };
                let Some(start) = start else {
                    return false;
                };
                if index == 0 && start != 0 {
                    return false;
                }
                if let Some((parameter, parameter_end)) = pending.take() {
                    let value_start = start + literal.len();
                    if value_start >= parameter_end {
                        return false;
                    }
                    found.push((parameter, slice(value_start, parameter_end)));
                }
                end = start;
            }
        }
    }
    if let Some((parameter, parameter_end)) = pending {
        if parameter_end == 0 {
            return false;
        }
        found.push((parameter, slice(0, parameter_end)));
    }
    checks.extend(found);
    true
}

fn window_equals(text: &[char], start: usize, literal: &[char]) -> bool {
    text.get(start..start + literal.len()) == Some(literal)
}

/// The start of the last occurrence of `literal` that ends at or before `limit`.
fn last_occurrence(text: &[char], literal: &[char], limit: usize) -> Option<usize> {
    let last_start = limit.checked_sub(literal.len())?;
    (0..=last_start)
        .rev()
        .find(|start| window_equals(text, *start, literal))
}

/// .NET's `OrdinalIgnoreCase` upper-cases each character on its own; a character whose upper case
/// is more than one character stays as it is.
fn fold_character(character: char) -> char {
    let mut upper = character.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) => single,
        _ => character,
    }
}

fn equals_ignoring_case(left: &str, right: &str) -> bool {
    left.chars()
        .map(fold_character)
        .eq(right.chars().map(fold_character))
}

fn is_dotnet_whitespace(character: char) -> bool {
    matches!(character, '\t'..='\r' | ' ')
}

fn trim_whitespace(value: &str) -> &str {
    value.trim_matches(is_dotnet_whitespace)
}

fn constraint_accepts(constraint: &str, value: &str) -> bool {
    let (name, argument) = match constraint.split_once('(') {
        Some((name, argument)) => (name, argument.trim_end_matches(')')),
        None => (constraint, ""),
    };
    let name = name.to_ascii_lowercase();
    if value.is_empty() && matches!(name.as_str(), "length" | "minlength" | "maxlength") {
        return false;
    }
    match name.as_str() {
        "int" => trim_whitespace(value).parse::<i32>().is_ok(),
        "long" => trim_whitespace(value).parse::<i64>().is_ok(),
        "guid" => is_guid(trim_whitespace(value)),
        "bool" => {
            let value = trim_whitespace(value);
            value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false")
        }
        "alpha" => {
            !value.is_empty()
                && value
                    .chars()
                    .all(|character| character.is_ascii_alphabetic())
        }
        "required" => !value.is_empty(),
        "double" | "float" => is_number(value, NumberKind::Floating),
        "decimal" => is_number(value, NumberKind::Decimal),
        "nonfile" => !has_extension(value),
        "min" => compare_integers(argument, value, |limit, number| number >= limit),
        "max" => compare_integers(argument, value, |limit, number| number <= limit),
        "range" => range_bounds(argument).is_none_or(|(minimum, maximum)| {
            trim_whitespace(value)
                .parse::<i64>()
                .is_ok_and(|number| (minimum..=maximum).contains(&number))
        }),
        "length" => length_bounds(argument).is_none_or(|(minimum, maximum)| {
            (minimum..=maximum).contains(&value.encode_utf16().count())
        }),
        "minlength" => argument
            .trim()
            .parse::<usize>()
            .ok()
            .is_none_or(|length| value.encode_utf16().count() >= length),
        "maxlength" => argument
            .trim()
            .parse::<usize>()
            .ok()
            .is_none_or(|length| value.encode_utf16().count() <= length),
        _ => true,
    }
}

/// `Guid.TryParse`: 32 digits, the 8-4-4-4-12 form, and that form in `{}` or `()`.
fn is_guid(value: &str) -> bool {
    let hyphenated = |text: &str| {
        text.len() == 36
            && text.char_indices().all(|(position, character)| {
                if matches!(position, 8 | 13 | 18 | 23) {
                    character == '-'
                } else {
                    character.is_ascii_hexdigit()
                }
            })
    };
    match value.len() {
        32 => value.chars().all(|character| character.is_ascii_hexdigit()),
        36 => hyphenated(value),
        38 => {
            let inner = value
                .strip_prefix('{')
                .and_then(|text| text.strip_suffix('}'))
                .or_else(|| {
                    value
                        .strip_prefix('(')
                        .and_then(|text| text.strip_suffix(')'))
                });
            inner.is_some_and(hyphenated)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NumberKind {
    /// `NumberStyles.Float | AllowThousands`: exponent, `NaN` and `Infinity`, no trailing sign.
    Floating,
    /// `NumberStyles.Number`: no exponent, a trailing sign, and a magnitude below 2^96.
    Decimal,
}

/// The longest decimal integer part: 2^96 - 1.
const DECIMAL_LIMIT: &str = "79228162514264337593543950335";

fn is_number(value: &str, kind: NumberKind) -> bool {
    let text = trim_whitespace(value);
    let (signed, unsigned) = match text.strip_prefix(['+', '-']) {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    if kind == NumberKind::Floating
        && (unsigned.eq_ignore_ascii_case("nan") || unsigned.eq_ignore_ascii_case("infinity"))
    {
        return true;
    }
    let mut digits = 0usize;
    let mut integer_digits = String::new();
    let mut seen_point = false;
    let mut rest = unsigned;
    while let Some(character) = rest.chars().next() {
        match character {
            '0'..='9' => {
                digits += 1;
                if !seen_point {
                    integer_digits.push(character);
                }
            }
            ',' if digits > 0 && !seen_point => {}
            '.' if !seen_point => seen_point = true,
            _ => break,
        }
        rest = rest.get(1..).unwrap_or_default();
    }
    if digits == 0 {
        return false;
    }
    match kind {
        NumberKind::Floating => {
            if let Some(after) = rest.strip_prefix(['e', 'E']) {
                let after = after.strip_prefix(['+', '-']).unwrap_or(after);
                let exponent =
                    after.trim_start_matches(|character: char| character.is_ascii_digit());
                if exponent.len() == after.len() {
                    return false;
                }
                rest = exponent;
            }
        }
        NumberKind::Decimal => {
            if !signed {
                rest = rest.strip_prefix(['+', '-']).unwrap_or(rest);
            }
            let integer_digits = integer_digits.replace(',', "");
            let magnitude = integer_digits.trim_start_matches('0');
            if magnitude.len() > DECIMAL_LIMIT.len()
                || (magnitude.len() == DECIMAL_LIMIT.len() && magnitude > DECIMAL_LIMIT)
            {
                return false;
            }
        }
    }
    rest.is_empty()
}

/// .NET's `Path.HasExtension`: a `.` after the last separator that is not the last character.
fn has_extension(value: &str) -> bool {
    let name = value.rsplit(['/', '\\']).next().unwrap_or_default();
    name.rfind('.')
        .is_some_and(|position| position + 1 < name.len())
}

/// `length(3)` is exactly 3 characters, `length(2,4)` is two to four.
fn length_bounds(argument: &str) -> Option<(usize, usize)> {
    match argument.split_once(',') {
        Some((minimum, maximum)) => {
            Some((minimum.trim().parse().ok()?, maximum.trim().parse().ok()?))
        }
        None => {
            let length = argument.trim().parse().ok()?;
            Some((length, length))
        }
    }
}

fn range_bounds(argument: &str) -> Option<(i64, i64)> {
    let (minimum, maximum) = argument.split_once(',')?;
    Some((minimum.trim().parse().ok()?, maximum.trim().parse().ok()?))
}

fn compare_integers(argument: &str, value: &str, accepts: impl Fn(i64, i64) -> bool) -> bool {
    match (
        argument.trim().parse::<i64>(),
        trim_whitespace(value).parse::<i64>(),
    ) {
        (Ok(limit), Ok(number)) => accepts(limit, number),
        _ => false,
    }
}

/// Longest sample text built for a `length`-family constraint, so a huge argument costs nothing.
const MAX_SAMPLE_LENGTH: usize = 64;

/// The first candidate every constraint accepts; the first candidate when none does.
fn sample_value(constraints: &[String]) -> String {
    let argument_of = |wanted: &str| {
        constraints.iter().find_map(|constraint| {
            let (name, argument) = constraint.split_once('(')?;
            name.eq_ignore_ascii_case(wanted)
                .then(|| argument.trim_end_matches(')').trim().to_string())
        })
    };
    let has = |wanted: &str| {
        constraints
            .iter()
            .any(|constraint| constraint.eq_ignore_ascii_case(wanted))
    };
    let mut candidates: Vec<String> = Vec::new();
    if has("guid") {
        candidates.push("3f2504e0-4f89-11d3-9a0c-0305e82c3301".to_string());
    }
    if has("int") || has("long") || has("double") || has("decimal") || has("float") {
        candidates.extend(argument_of("min").or_else(|| argument_of("max")));
        candidates.push("123".to_string());
    }
    if has("bool") {
        candidates.push("true".to_string());
    }
    candidates.extend(argument_of("min").or_else(|| argument_of("max")));
    candidates.extend(
        argument_of("range")
            .and_then(|argument| range_bounds(&argument))
            .map(|(minimum, _)| minimum.to_string()),
    );
    candidates.extend(["aaa", "a", "aa", "1", "12", "123"].map(str::to_string));
    let lengths = ["length", "minlength", "maxlength"]
        .into_iter()
        .filter_map(|name| argument_of(name))
        .filter_map(|argument| Some(length_bounds(&argument)?.0.clamp(1, MAX_SAMPLE_LENGTH)));
    for length in lengths {
        candidates.push("a".repeat(length));
        candidates.push("1".repeat(length));
    }
    candidates
        .iter()
        .find(|candidate| constraints_accept(constraints, candidate))
        .or(candidates.first())
        .cloned()
        .unwrap_or_default()
}

fn constraints_accept(constraints: &[String], value: &str) -> bool {
    constraints
        .iter()
        .all(|constraint| constraint_accepts(constraint, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::extract_endpoints;
    use pretty_assertions::assert_eq;

    fn template(text: &str) -> RouteTemplate {
        RouteTemplate::parse(text).unwrap()
    }

    #[test]
    fn route_template_matches_the_spec_example() {
        // synthetic
        let route = template("api/vendors/{vendorId:long}/documents");

        assert!(route.matches("/api/vendors/123/documents"));
        assert!(route.matches("/API/Vendors/123/documents/?x=1"));
        assert!(route.matches("api/vendors/123/documents#top"));
        assert!(!route.matches("/api/vendors/abc/documents"));
        assert!(!route.matches("/api/vendors/123"));
        assert!(!route.matches("/api/vendors/123/documents/extra"));
        assert!(!route.matches("/api/vendors//documents"));
    }

    #[test]
    fn route_template_constraints() {
        // synthetic
        let accepts = |constraint: &str, value: &str| {
            template(&format!("x/{{v:{constraint}}}")).matches(&format!("/x/{value}"))
        };
        let uuid = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";

        assert!(accepts("guid", uuid));
        assert!(accepts("Guid", uuid));
        assert!(accepts("guid", &format!("{{{uuid}}}")));
        assert!(!accepts("guid", "3f2504e0"));
        assert!(!accepts("guid", "3f2504e0-4f89-11d3-9a0c-0305e82c330z"));
        assert!(accepts("int", "42"));
        assert!(!accepts("int", "4.2"));
        assert!(accepts("long", "-9"));
        assert!(!accepts("long", "-"));
        assert!(accepts("bool", "True"));
        assert!(!accepts("bool", "yes"));
        assert!(accepts("alpha", "abcXYZ"));
        assert!(!accepts("alpha", "abc1"));
        assert!(accepts("double", "1.5"));
        assert!(!accepts("double", "x"));
        assert!(accepts("min(5)", "5"));
        assert!(!accepts("min(5)", "4"));
        assert!(accepts("max(5)", "5"));
        assert!(!accepts("max(5)", "6"));
        assert!(accepts("length(3)", "abc"));
        assert!(!accepts("length(3)", "abcd"));
        assert!(accepts("minlength(2)", "ab"));
        assert!(!accepts("minlength(2)", "a"));
        assert!(accepts("maxlength(2)", "ab"));
        assert!(!accepts("maxlength(2)", "abc"));
        assert!(accepts("regex(^[a-z]+$)", "UPPER"));
        assert!(accepts("range(1,5)", "3"));
        assert!(!accepts("range(1,5)", "99"));
        assert!(accepts("customconstraint", "anything"));
        assert!(accepts("int:min(5)", "7"));
        assert!(!accepts("int:min(5)", "3"));
    }

    #[test]
    fn route_template_optional_catch_all_complex_and_escaped_segments() {
        // synthetic
        let optional = template("api/items/{id?}");
        assert!(optional.matches("/api/items"));
        assert!(optional.matches("/api/items/5"));
        assert!(!optional.matches("/api/items/5/6"));
        assert!(template("api/items/{id:int?}").matches("/api/items"));
        assert!(!template("api/items/{id:int?}").matches("/api/items/x"));

        let catch_all = template("files/{*path}");
        assert!(catch_all.matches("/files"));
        assert!(catch_all.matches("/files/a/b/c"));
        assert!(!catch_all.matches("/other"));
        assert!(template("files/{**path}").matches("/files/a/b"));

        let complex = template("export/{name}.{ext}");
        assert!(complex.matches("/export/report.pdf"));
        assert!(complex.matches("/EXPORT/a.b.c"));
        assert!(!complex.matches("/export/report"));
        assert!(!complex.matches("/export/.pdf"));
        assert!(template("p/{a}-{b}").matches("/p/x-y"));
        assert!(!template("p/{a}-{b}").matches("/p/xy"));
        assert!(template("p/{a:int}-{b:int}").matches("/p/1-2"));
        assert!(!template("p/{a:int}-{b:int}").matches("/p/1-x"));

        let escaped = template("a/{{literal}}");
        assert!(escaped.matches("/a/{literal}"));
        assert!(!escaped.matches("/a/literal"));

        let default = template("{id=5}");
        assert!(default.matches("/"));
        assert!(default.matches("/7"));

        let regex = template("x/{code:regex(^\\d{{3}}$)}/y");
        assert!(regex.matches("/x/123/y"));
        assert!(regex.matches("/x/abc/y"));
        assert!(template("~/abs/{id}").matches("/abs/1"));
        assert!(template("/lead").matches("/lead"));
    }

    #[test]
    fn route_template_trailing_slash_does_not_add_a_segment() {
        // synthetic; ASP.NET's TemplateMatcher matches `/api/vendors` for `api/vendors/`
        let route = template("api/vendors/");
        assert!(route.matches("/api/vendors"));
        assert!(route.matches("/api/vendors/"));
        assert!(!route.matches("/api/vendors/1"));
        assert!(template("/api/vendors/").matches("/api/vendors"));
        assert!(template("~/api/vendors/").matches("/api/vendors"));
        assert!(template("/").matches("/"));
        assert!(template("{id}/").matches("/5"));
    }

    #[test]
    fn route_template_default_after_constraints_makes_the_parameter_optional() {
        // synthetic; ASP.NET matches `/items` for `items/{id:int=5}` (zed-dotnet-plan/reports/
        // W0-round2/aspnet-probe)
        let route = template("items/{id:int=5}");
        assert!(route.matches("/items"));
        assert!(route.matches("/items/7"));
        assert!(!route.matches("/items/x"));
        assert!(template("items/{id:int:min(1)=5}").matches("/items"));
        assert!(!template("items/{code:regex(a=b)}").matches("/items"));
    }

    #[test]
    fn route_template_int_and_long_have_the_range_of_their_type() {
        // synthetic; the same answers as ASP.NET's IntRouteConstraint and LongRouteConstraint
        let int = template("a/{id:int}");
        assert!(int.matches("/a/2147483647"));
        assert!(int.matches("/a/-2147483648"));
        assert!(!int.matches("/a/2147483648"));
        assert!(!int.matches("/a/99999999999"));
        let long = template("l/{id:long}");
        assert!(long.matches("/l/99999999999"));
        assert!(long.matches("/l/9223372036854775807"));
        assert!(!long.matches("/l/9223372036854775808"));
    }

    #[test]
    fn route_template_sample_url_satisfies_length_constraints() {
        // synthetic; `sample_url` must produce a URL that `matches` accepts
        for text in [
            "x/{code:maxlength(2)}",
            "x/{v:alpha:maxlength(2)}",
            "x/{v:length(5)}",
            "x/{v:length(2,4)}",
            "x/{v:minlength(6)}",
            "x/{v:int:maxlength(2)}",
            "x/{v:min(7)}",
            "x/{v:int:max(9)}",
        ] {
            let route = template(text);
            assert!(
                route.matches(&route.sample_url()),
                "{text}: {}",
                route.sample_url()
            );
        }
        assert!(template("x/{v:length(2,4)}").matches("/x/abc"));
        assert!(!template("x/{v:length(2,4)}").matches("/x/abcde"));
    }

    #[test]
    fn route_template_with_very_many_segments_does_not_overflow_the_stack() {
        // synthetic
        let route = template(&("a/".repeat(100_000) + "a"));
        assert!(route.matches(&route.sample_url()));
        let optional = template(
            &(0..2_000)
                .map(|index| format!("{{x{index}?}}"))
                .collect::<Vec<_>>()
                .join("/"),
        );
        assert!(optional.matches("/"));
        assert!(optional.matches("/1/2/3"));
        assert!(!optional.matches(&"/1".repeat(2_001)));
    }

    #[test]
    fn route_template_parse_errors() {
        // synthetic
        for invalid in ["a/{b", "a/{}", "a/b}", "a/{:long}", "a/{*}", "a/{b/c}d{"] {
            assert!(RouteTemplate::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn route_template_empty_template_matches_only_root() {
        // synthetic
        for text in ["", "/", "~/"] {
            let route = template(text);
            assert!(route.matches("/"));
            assert!(route.matches(""));
            assert!(route.matches("/?x=1"));
            assert!(!route.matches("/x"));
            assert_eq!(route.sample_url(), "/");
        }
    }

    #[test]
    fn route_template_sample_url_matches_its_own_template() {
        // synthetic
        for text in [
            "api/vendors/{vendorId:long}/documents",
            "a/{id:guid}",
            "a/{b:bool}",
            "a/{s:alpha}",
            "a/{n:min(7)}",
            "a/{n:int:max(9)}",
            "a/{s:length(5)}",
            "a/{s:minlength(4)}",
            "a/{*rest}",
            "a/{opt?}",
            "export/{name}.{ext}",
            "a/{{literal}}",
            "x/{code:regex(^\\d{{3}}$)}/y",
        ] {
            let route = template(text);
            assert!(
                route.matches(&route.sample_url()),
                "{text} vs {}",
                route.sample_url()
            );
        }
    }

    // source: zed-dotnet-plan/tools/route-oracle on ASP.NET Core 11 (2026-11-18): every template is
    // mapped with `MapGet` in a Kestrel app and every path is requested over a socket. Lines are
    // `template TAB path TAB TRUE|FALSE|ERROR`; ERROR is a template the framework refuses to map.
    const ASPNET_ANSWERS: &str = include_str!("../fixtures/route-oracle.tsv");

    #[test]
    fn route_template_agrees_with_aspnet_on_every_recorded_answer() {
        let mut checked = 0;
        let mut differences = Vec::new();
        for line in ASPNET_ANSWERS.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [template_text, path, answer] = fields.as_slice() else {
                panic!("bad oracle line {line:?}");
            };
            if template_text.contains("regex(") || template_text.contains(":datetime") {
                continue;
            }
            let ours = match RouteTemplate::parse(template_text) {
                Err(_) => "ERROR",
                Ok(parsed) if parsed.matches(path) => "TRUE",
                Ok(_) => "FALSE",
            };
            if ours != *answer {
                differences.push(format!(
                    "{template_text} {path:?}: aspnet {answer}, ours {ours}"
                ));
            }
            checked += 1;
        }
        assert!(checked > 9_000, "{checked}");
        assert_eq!(
            differences.len(),
            0,
            "{} differences:\n{}",
            differences.len(),
            differences
                .iter()
                .take(60)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn route_template_regex_and_datetime_constraints_accept_every_value() {
        // synthetic; ASP.NET checks these, the text matcher cannot (no regex engine with .NET
        // semantics, no DateTime.TryParse)
        assert!(template("a/{b:regex(^[a-z]+$)}").matches("/a/UPPER9"));
        assert!(template("a/{b:datetime}").matches("/a/yesterday"));
    }

    macro_rules! controller {
        ($name:literal) => {
            include_str!(concat!("../fixtures/controllers/", $name))
        };
    }

    #[test]
    fn route_template_every_extracted_fixture_route_matches_its_own_sample_url() {
        // source: ten controllers of vs-core-api-net11, see endpoints.rs
        let sources = [
            controller!("VendorsV2Controller.cs"),
            controller!("VendorsController.cs"),
            controller!("CommunityRelationshipsController.cs"),
            controller!("JobController.cs"),
            controller!("ProposalsController.cs"),
            controller!("FilesController.cs"),
            controller!("EmailSupressionStatusController.cs"),
            controller!("AdministrationServiceCategoriesController.cs"),
            controller!("ComplianceDocumentsControllerV2.cs"),
            controller!("VendorReportController.cs"),
        ];
        let mut checked = 0;
        for source in sources {
            for endpoint in extract_endpoints(source) {
                if endpoint.unresolved {
                    continue;
                }
                let route = RouteTemplate::parse(&endpoint.route_template)
                    .unwrap_or_else(|error| panic!("{}: {error}", endpoint.route_template));
                assert!(
                    route.matches(&route.sample_url()),
                    "{} vs {}",
                    endpoint.route_template,
                    route.sample_url()
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 64);
    }

    #[test]
    fn route_template_match_never_panics_on_odd_urls() {
        // synthetic
        let route = template("api/{a}-{b}/{*rest}");
        let long_segment = "a-".repeat(50_000);
        let long_path = format!("/api/{long_segment}/x");
        for url in [
            "",
            "////",
            "%%",
            "/ünï/cödé/é-é",
            long_path.as_str(),
            "/api/-/-/-",
        ] {
            let _ = route.matches(url);
            let _ = template("a/{x:int}").matches(url);
        }
        assert!(route.matches(&long_path));
        let wide = "x/".repeat(50_000);
        assert!(!template("a/b").matches(&wide));
    }

    #[test]
    fn route_template_without_constraints_accepts_the_wrong_value() {
        // synthetic
        let checked = template("api/{id:guid}");
        assert!(!checked.matches("/api/12345"));
        assert!(checked.without_constraints().matches("/api/12345"));

        let optional = template("a/{id?}").without_constraints();
        assert!(optional.matches("/a"));
        assert!(optional.matches("/a/5"));
        let default = template("a/{id:int=5}").without_constraints();
        assert!(default.matches("/a"));
        assert!(default.matches("/a/text"));
        let catch_all = template("a/{*path}").without_constraints();
        assert!(catch_all.matches("/a/b/c"));
        assert!(!catch_all.matches("/b/c"));
    }

    #[test]
    fn route_template_without_leading_segments_drops_from_the_front() {
        // synthetic
        let route = template("api/v1/{id}/x");

        assert!(
            route
                .without_leading_segments(1)
                .unwrap()
                .matches("/v1/5/x")
        );
        assert!(route.without_leading_segments(3).unwrap().matches("/x"));
        assert!(route.without_leading_segments(4).is_none());
        assert!(route.without_leading_segments(9).is_none());
        assert!(template("").without_leading_segments(1).is_none());
    }

    #[test]
    fn route_template_counts() {
        // synthetic
        assert_eq!(template("").segment_count(), 0);
        assert_eq!(template("api/v1/{id}").segment_count(), 3);
        assert_eq!(template("{a}/x/{*b}").parameter_count(), 2);
        assert_eq!(template("f.{ext}/{a}-{b}").parameter_count(), 3);
        assert_eq!(template("api/x").parameter_count(), 0);
        assert!(!template("{a}").has_literal());
        assert!(!template("").has_literal());
        assert!(template("f.{ext}").has_literal());
        assert!(template("{a}/list").has_literal());
    }

    #[test]
    fn matches_interpolated_handles_wildcards_constraints_catch_all_and_complex_segments() {
        let lit = |value: &str| InterpolatedSegment::Literal(value.to_string());
        let wild = InterpolatedSegment::Wildcard;

        // Wildcard matches constrained parameter even with check_constraints = true.
        let ticket_route = template("api/v1/tickets/{ticketUuid:guid}/assignment");
        assert!(ticket_route.matches_interpolated(
            &[
                lit("api"),
                lit("v1"),
                lit("tickets"),
                wild.clone(),
                lit("assignment")
            ],
            true,
            false,
        ));
        // Wrong literal constraint rejected when check_constraints = true, accepted when false.
        assert!(!ticket_route.matches_interpolated(
            &[
                lit("api"),
                lit("v1"),
                lit("tickets"),
                lit("not-a-guid"),
                lit("assignment")
            ],
            true,
            false,
        ));
        assert!(ticket_route.matches_interpolated(
            &[
                lit("api"),
                lit("v1"),
                lit("tickets"),
                lit("not-a-guid"),
                lit("assignment")
            ],
            false,
            false,
        ));
        // Valid guid literal accepted with check_constraints = true.
        assert!(ticket_route.matches_interpolated(
            &[
                lit("API"),
                lit("v1"),
                lit("Tickets"),
                lit("6f9619ff-8b86-d011-b42d-00c04fc964ff"),
                lit("assignment"),
            ],
            true,
            false,
        ));

        // Wildcard matches literal segment only when allow_wildcard_for_literal = true.
        let literal_route = template("api/v1/users/profile");
        assert!(!literal_route.matches_interpolated(
            &[lit("api"), wild.clone(), lit("users"), lit("profile")],
            true,
            false,
        ));
        assert!(literal_route.matches_interpolated(
            &[lit("api"), wild.clone(), lit("users"), lit("profile")],
            true,
            true,
        ));

        // Catch-all segments (*path / **path) consume remaining segments.
        let catch_all = template("api/v1/c3-proxy/{clientUuid:guid}/{*c3Path}");
        assert!(catch_all.matches_interpolated(
            &[
                lit("api"),
                lit("v1"),
                lit("c3-proxy"),
                wild.clone(),
                lit("foo"),
                lit("bar")
            ],
            true,
            false,
        ));
        assert!(catch_all.matches_interpolated(
            &[
                lit("api"),
                lit("v1"),
                lit("c3-proxy"),
                wild.clone(),
                wild.clone()
            ],
            true,
            false,
        ));
        let double_star = template("files/{**slug}");
        assert!(double_star.matches_interpolated(
            &[lit("files"), lit("a"), lit("b"), lit("c")],
            true,
            false,
        ));
        // Constrained catch-all rejects non-matching literal remainder when checked.
        let alpha_catch_all = template("tags/{*name:alpha}");
        assert!(!alpha_catch_all.matches_interpolated(
            &[lit("tags"), lit("a"), lit("b")],
            true,
            false,
        ));
        assert!(alpha_catch_all.matches_interpolated(
            &[lit("tags"), lit("a"), lit("b")],
            false,
            false,
        ));
        assert!(alpha_catch_all.matches_interpolated(&[lit("tags"), wild.clone()], true, false,));

        // Optional trailing parameters and defaults.
        let optional_route = template("api/items/{id:int?}");
        assert!(optional_route.matches_interpolated(&[lit("api"), lit("items")], true, false));
        assert!(optional_route.matches_interpolated(
            &[lit("api"), lit("items"), lit("42")],
            true,
            false,
        ));
        assert!(optional_route.matches_interpolated(
            &[lit("api"), lit("items"), wild.clone()],
            true,
            false,
        ));
        assert!(!optional_route.matches_interpolated(
            &[lit("api"), lit("items"), lit("abc")],
            true,
            false,
        ));
        assert!(optional_route.matches_interpolated(
            &[lit("api"), lit("items"), lit("abc")],
            false,
            false,
        ));

        // Complex segments (`v{ver}-{id}` and `{name}.{ext?}`).
        let complex = template("api/v{ver:int}-{id:int}");
        assert!(complex.matches_interpolated(&[lit("api"), lit("v2-99")], true, false));
        assert!(!complex.matches_interpolated(&[lit("api"), lit("v2-abc")], true, false));
        assert!(complex.matches_interpolated(&[lit("api"), lit("v2-abc")], false, false));
        assert!(!complex.matches_interpolated(&[lit("api"), wild.clone()], true, false));
        assert!(complex.matches_interpolated(&[lit("api"), wild], true, true));
    }
}
