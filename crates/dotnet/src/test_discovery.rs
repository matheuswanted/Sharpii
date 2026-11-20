use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

use crate::test_tree::listed_from_source;
use crate::{
    ListedTest, SourcePosition, SourceSymbol, SourceSymbolKind, TestTarget, nearest_project,
    test_target_at,
};

/// Attribute simple names the sweep looks for (without the `Attribute` suffix), for every framework.
pub const TEST_ATTRIBUTES: &[&str] = &[
    "Fact",
    "Theory",
    "Test",
    "TestCase",
    "TestCaseSource",
    "TestMethod",
    "DataTestMethod",
];

const ATTRIBUTE_SUFFIX: &str = "Attribute";
const MAX_ATTRIBUTE_ARGUMENT_CHARACTERS: usize = 2000;

/// Where a test is declared: the method name, which is what Go to Source jumps to. Line and
/// UTF-16 column, both zero-based; `path` is absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLocation {
    pub path: String,
    pub line: u32,
    pub character: u32,
}

/// One attribute use: the file and where the attribute's simple name starts and ends. A
/// `references` hit and a scan hit are both this; the spelling (`Fact`, `FactAttribute`, `F`) is
/// read from the file text when it is needed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttributeUse {
    pub path: String,
    pub start: SourcePosition,
    pub end: SourcePosition,
}

/// What the sweep knows about one file with attribute uses.
#[derive(Debug, Clone, Default)]
pub struct SourceFile {
    pub symbols: Vec<SourceSymbol>,
    pub text: Option<String>,
}

/// A test method found in source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTest {
    /// `Ns.Class.Method`; nested classes joined with `+`, a generic class with its arity
    /// (``GenericTests`1``): what VSTest reports.
    pub fully_qualified_name: String,
    /// `[Fact(DisplayName = "x")]`: the custom name the listing prints instead of the qualified one.
    pub display_name: Option<String>,
    /// The method's class is declared `abstract`: the listing prints it once per derived class
    /// and never under its own name.
    pub in_abstract_class: bool,
    pub location: TestLocation,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceTests {
    pub tests: Vec<SourceTest>,
    /// Uses that are not on a method (a base-class reference, a constructor, a mention inside a
    /// body, or a file the symbols did not cover).
    pub unmatched_uses: usize,
    /// Attribute spellings seen, without the `Attribute` suffix (`Fact`, `F`, `LoadTestFact`).
    pub spellings: BTreeSet<String>,
}

fn is_identifier_start(character: char) -> bool {
    character.is_alphabetic() || character == '_'
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// `Fact` for `FactAttribute`; a name that is only `Attribute` is kept.
pub fn without_attribute_suffix(name: &str) -> &str {
    match name.strip_suffix(ATTRIBUTE_SUFFIX) {
        Some(base) if !base.is_empty() => base,
        _ => name,
    }
}

/// Every `[Name`, `[Ns.Name` and `, Name` that is followed by `]`, `(`, `,` or the end of the
/// line, where `Name` may carry the suffix `Attribute`. A line whose first non-blank characters are
/// `//` is skipped. The position is the start of the simple name, as Roslyn reports it.
///
/// Known misses: an alias, text in `/* */` comments. A string literal that holds `[Fact]` is found
/// and then dropped by `source_tests`, which wants the use to sit before a method name.
pub fn scan_attribute_uses<S: AsRef<str>>(
    path: &str,
    text: &str,
    names: &[S],
) -> Vec<AttributeUse> {
    let mut uses = Vec::new();
    let mut previous: Option<char> = None;
    for (line_number, line) in text.split('\n').enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let characters: Vec<char> = line.chars().collect();
        let mut columns = Vec::with_capacity(characters.len() + 1);
        let mut column = 0u32;
        for character in &characters {
            columns.push(column);
            column += character.len_utf16() as u32;
        }
        columns.push(column);

        let mut index = 0;
        while let Some(&character) = characters.get(index) {
            if character.is_whitespace() {
                index += 1;
                continue;
            }
            if is_identifier_start(character) {
                let token_end = characters
                    .iter()
                    .skip(index)
                    .position(|candidate| !is_identifier_character(*candidate) && *candidate != '.')
                    .map_or(characters.len(), |length| index + length);
                let token: String = characters
                    .get(index..token_end)
                    .unwrap_or_default()
                    .iter()
                    .collect();
                let simple = token.rsplit('.').next().unwrap_or(&token);
                let base = without_attribute_suffix(simple);
                if matches!(previous, Some('[' | ','))
                    && names.iter().any(|name| name.as_ref() == base)
                {
                    let next_character = characters
                        .get(token_end..)
                        .unwrap_or_default()
                        .iter()
                        .find(|candidate| !candidate.is_whitespace());
                    if matches!(next_character, None | Some(']' | '(' | ',')) {
                        let simple_start = token_end - simple.chars().count();
                        if let (Some(start), Some(end)) =
                            (columns.get(simple_start), columns.get(token_end))
                        {
                            uses.push(AttributeUse {
                                path: path.to_string(),
                                start: SourcePosition {
                                    line: line_number as u32,
                                    character: *start,
                                },
                                end: SourcePosition {
                                    line: line_number as u32,
                                    character: *end,
                                },
                            });
                        }
                    }
                }
                previous = token.chars().last();
                index = token_end;
                continue;
            }
            previous = Some(character);
            index += 1;
        }
    }
    uses
}

/// The byte offset in `line` of a UTF-16 column; `None` when the column is past the end or inside
/// a surrogate pair.
fn byte_offset_of_column(line: &str, column: u32) -> Option<usize> {
    let mut utf16 = 0u32;
    for (offset, character) in line.char_indices() {
        if utf16 == column {
            return Some(offset);
        }
        if utf16 > column {
            return None;
        }
        utf16 += character.len_utf16() as u32;
    }
    (utf16 == column).then_some(line.len())
}

/// The byte offset in `text` of a line and UTF-16 column.
fn byte_offset(text: &str, position: SourcePosition) -> Option<usize> {
    let mut line_start = 0usize;
    for (number, line) in text.split('\n').enumerate() {
        if number == position.line as usize {
            return Some(line_start + byte_offset_of_column(line, position.character)?);
        }
        line_start += line.len() + 1;
    }
    None
}

/// The identifier written at `position`: `Fact`, `FactAttribute` or an alias such as `F`.
pub fn attribute_spelling(text: &str, attribute: &AttributeUse) -> Option<String> {
    let start = byte_offset(text, attribute.start)?;
    let spelling: String = text
        .get(start..)?
        .chars()
        .take_while(|character| is_identifier_character(*character))
        .collect();
    (!spelling.is_empty()).then_some(spelling)
}

/// The `DisplayName = "..."` argument of the attribute whose simple name starts at `start`. Only a
/// lone plain or verbatim string literal counts: a concatenation, a constant, `nameof(..)`, raw and
/// interpolated strings, a missing closing parenthesis and an attribute without arguments give
/// `None`.
pub(crate) fn display_name_in_attribute(text: &str, start: SourcePosition) -> Option<String> {
    let name_and_rest = text.get(byte_offset(text, start)?..)?;
    let after_name = name_and_rest.trim_start_matches(is_identifier_character);
    let arguments = after_name
        .trim_start_matches([' ', '\t'])
        .strip_prefix('(')?;

    let mut depth = 1usize;
    let mut end = None;
    let mut characters = arguments
        .char_indices()
        .take(MAX_ATTRIBUTE_ARGUMENT_CHARACTERS)
        .peekable();
    let mut previous = None;
    while let Some((offset, character)) = characters.next() {
        match character {
            '"' => {
                let verbatim = previous == Some('@');
                while let Some((_, inner)) = characters.next() {
                    if verbatim {
                        if inner == '"' {
                            if characters.peek().is_some_and(|(_, next)| *next == '"') {
                                characters.next();
                            } else {
                                break;
                            }
                        }
                    } else if inner == '\\' {
                        characters.next();
                    } else if inner == '"' {
                        break;
                    }
                }
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(offset);
                    break;
                }
            }
            _ => {}
        }
        previous = Some(character);
    }
    plain_display_name(arguments.get(..end?)?)
}

fn plain_display_name(arguments: &str) -> Option<String> {
    const NAME: &str = "DisplayName";
    for (offset, _) in arguments.match_indices(NAME) {
        let before = arguments.get(..offset)?.chars().last();
        if before.is_some_and(is_identifier_character) {
            continue;
        }
        let rest = arguments.get(offset + NAME.len()..)?;
        if rest.chars().next().is_some_and(is_identifier_character) {
            continue;
        }
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let (verbatim, content) = match rest.strip_prefix("@\"") {
            Some(content) => (true, content),
            None => (false, rest.strip_prefix('"')?),
        };
        let (value, after) = if verbatim {
            read_verbatim_literal(content)?
        } else {
            read_plain_literal(content)?
        };
        if value.is_empty() && after.starts_with('"') && !verbatim {
            // `"""` opens a raw string literal, not an empty name.
            return None;
        }
        let after = after.trim_start();
        return (after.is_empty() || after.starts_with(',')).then_some(value);
    }
    None
}

/// The text of a verbatim literal (`""` is a quote, nothing else is escaped) and what follows it.
fn read_verbatim_literal(content: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut characters = content.char_indices().peekable();
    while let Some((offset, character)) = characters.next() {
        if character != '"' {
            value.push(character);
        } else if characters.peek().is_some_and(|(_, next)| *next == '"') {
            characters.next();
            value.push('"');
        } else {
            return Some((value, content.get(offset + 1..)?));
        }
    }
    None
}

/// The text of a plain literal with its C# escapes resolved and what follows it. `None` for an
/// unterminated literal or an escape C# does not have.
fn read_plain_literal(content: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut characters = content.char_indices();
    while let Some((offset, character)) = characters.next() {
        match character {
            '"' => return Some((value, content.get(offset + 1..)?)),
            '\\' => {
                let (_, escape) = characters.next()?;
                match escape {
                    'n' => value.push('\n'),
                    'r' => value.push('\r'),
                    't' => value.push('\t'),
                    '0' => value.push('\0'),
                    'a' => value.push('\u{7}'),
                    'b' => value.push('\u{8}'),
                    'f' => value.push('\u{c}'),
                    'v' => value.push('\u{b}'),
                    '\\' | '\'' | '"' => value.push(escape),
                    'u' | 'U' | 'x' => {
                        let maximum = match escape {
                            'u' => 4,
                            'U' => 8,
                            _ => 4,
                        };
                        let mut code = 0u32;
                        let mut digits = 0;
                        let mut lookahead = characters.clone();
                        while digits < maximum {
                            let Some(digit) = lookahead
                                .clone()
                                .next()
                                .and_then(|(_, candidate)| candidate.to_digit(16))
                            else {
                                break;
                            };
                            lookahead.next();
                            code = code.checked_mul(16)?.checked_add(digit)?;
                            digits += 1;
                        }
                        if digits == 0 || (escape != 'x' && digits != maximum) {
                            return None;
                        }
                        characters = lookahead;
                        value.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            other => value.push(other),
        }
    }
    None
}

/// The innermost type symbol that contains `position`.
fn enclosing_type(symbols: &[SourceSymbol], position: SourcePosition) -> Option<&SourceSymbol> {
    let mut enclosing = None;
    let mut level = symbols;
    while let Some(symbol) = level
        .iter()
        .find(|symbol| symbol.start <= position && position <= symbol.end)
    {
        if symbol.kind == SourceSymbolKind::Type {
            enclosing = Some(symbol);
        }
        level = &symbol.children;
    }
    enclosing
}

/// Whether the declaration of `type_symbol` has the `abstract` modifier: the word outside
/// attribute brackets between the start of the declaration and the type's name.
fn is_declared_abstract(text: &str, type_symbol: &SourceSymbol) -> bool {
    let (Some(start), Some(name)) = (
        byte_offset(text, type_symbol.start),
        byte_offset(text, type_symbol.selection_start),
    ) else {
        return false;
    };
    let Some(declaration) = text.get(start..name) else {
        return false;
    };
    let mut depth = 0usize;
    let mut word = String::new();
    for character in declaration.chars().chain(std::iter::once(' ')) {
        if is_identifier_character(character) {
            word.push(character);
            continue;
        }
        if depth == 0 && word == "abstract" {
            return true;
        }
        word.clear();
        match character {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// The innermost symbol that contains `position`, walking the nesting from the outside in.
fn innermost_symbol(symbols: &[SourceSymbol], position: SourcePosition) -> Option<&SourceSymbol> {
    let mut innermost = None;
    let mut level = symbols;
    while let Some(symbol) = level
        .iter()
        .find(|symbol| symbol.start <= position && position <= symbol.end)
    {
        innermost = Some(symbol);
        level = &symbol.children;
    }
    innermost
}

fn sort_by_location(tests: &mut [SourceTest]) {
    tests.sort_by(|left, right| {
        (
            &left.location.path,
            left.location.line,
            left.location.character,
        )
            .cmp(&(
                &right.location.path,
                right.location.line,
                right.location.character,
            ))
    });
}

/// The tests that `uses` stand for. A use counts when it lies inside a METHOD symbol and strictly
/// before the start of that symbol's name: the attribute region of the method. That one rule drops
/// the constructor hit of an attribute class, the `: FactAttribute` base-list hit (inside a class),
/// a `typeof(..)` or `nameof(..)` in a body (after the name), and a field or property.
pub fn source_tests(uses: &[AttributeUse], files: &HashMap<String, SourceFile>) -> SourceTests {
    let mut sorted: Vec<&AttributeUse> = uses.iter().collect();
    sorted.sort();
    sorted.dedup();

    let mut result = SourceTests::default();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    for attribute in sorted {
        let file = files.get(&attribute.path);
        if let Some(spelling) = file
            .and_then(|file| file.text.as_deref())
            .and_then(|text| attribute_spelling(text, attribute))
        {
            result
                .spellings
                .insert(without_attribute_suffix(&spelling).to_string());
        }

        let Some(file) = file else {
            result.unmatched_uses += 1;
            continue;
        };
        let Some(method) = innermost_symbol(&file.symbols, attribute.start)
            .filter(|symbol| symbol.kind == SourceSymbolKind::Method)
            .filter(|symbol| attribute.start < symbol.selection_start)
        else {
            result.unmatched_uses += 1;
            continue;
        };
        let Some(TestTarget::Method {
            fully_qualified_name,
        }) = test_target_at(&file.symbols, method.selection_start)
        else {
            result.unmatched_uses += 1;
            continue;
        };
        let display_name = file
            .text
            .as_deref()
            .and_then(|text| display_name_in_attribute(text, attribute.start));
        let in_abstract_class = file
            .text
            .as_deref()
            .zip(enclosing_type(&file.symbols, method.selection_start))
            .is_some_and(|(text, class)| is_declared_abstract(text, class));
        match index_by_name.get(&fully_qualified_name) {
            Some(index) => {
                if let Some(test) = result.tests.get_mut(*index)
                    && test.display_name.is_none()
                {
                    test.display_name = display_name;
                }
            }
            None => {
                index_by_name.insert(fully_qualified_name.clone(), result.tests.len());
                result.tests.push(SourceTest {
                    fully_qualified_name,
                    display_name,
                    in_abstract_class,
                    location: TestLocation {
                        path: attribute.path.clone(),
                        line: method.selection_start.line,
                        character: method.selection_start.character,
                    },
                });
            }
        }
    }
    sort_by_location(&mut result.tests);
    result
}

/// The path of `test` below `root` with `/` separators, the form `nearest_project` takes.
fn relative_to_root(path: &str, root: &str) -> Option<String> {
    let relative = Path::new(path).strip_prefix(root).ok()?;
    Some(relative.to_string_lossy().replace('\\', "/"))
}

/// The tests of each project: the nearest of `project_paths` to the test's file, with `root`
/// stripped. A test outside `root` or in no listed project is dropped.
pub fn assign_to_projects(
    tests: &[SourceTest],
    root: &str,
    project_paths: &[&str],
) -> HashMap<String, Vec<SourceTest>> {
    let mut projects: HashMap<String, Vec<SourceTest>> = HashMap::new();
    for test in tests {
        let Some(relative) = relative_to_root(&test.location.path, root) else {
            continue;
        };
        if let Some(project) = nearest_project(&relative, project_paths) {
            projects
                .entry(project.to_string())
                .or_default()
                .push(test.clone());
        }
    }
    projects
}

/// `source_tests` once per project: two test projects that declare the same fully qualified name
/// each keep their own test. A use outside every project is read on its own.
pub fn source_tests_per_project(
    uses: &[AttributeUse],
    files: &HashMap<String, SourceFile>,
    root: &str,
    project_paths: &[&str],
) -> SourceTests {
    let mut groups: BTreeMap<Option<&str>, Vec<AttributeUse>> = BTreeMap::new();
    for attribute in uses {
        let project = relative_to_root(&attribute.path, root)
            .and_then(|relative| nearest_project(&relative, project_paths));
        groups.entry(project).or_default().push(attribute.clone());
    }
    let mut combined = SourceTests::default();
    for group in groups.values() {
        let found = source_tests(group, files);
        combined.tests.extend(found.tests);
        combined.unmatched_uses += found.unmatched_uses;
        combined.spellings.extend(found.spellings);
    }
    sort_by_location(&mut combined.tests);
    combined
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOrigin {
    /// In source, and the project has no listing yet.
    Source,
    /// In source, the project has a listing, and the listing has no row for it: marked "not built".
    SourceNotBuilt,
    /// In source and in the listing. The row is built from the source's identity.
    Both,
    /// In the listing only (a name the source does not have, or one that several source methods
    /// share).
    Listed,
}

/// `test` is the row the tree shows. A source method that no row is made for (it shares its name
/// with others and the listing covers that name) has no `MergedTest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedTest {
    pub test: ListedTest,
    pub origin: TestOrigin,
    pub location: Option<TestLocation>,
}

fn source_row(source: &SourceTest) -> ListedTest {
    listed_from_source(
        &source.fully_qualified_name,
        source
            .display_name
            .as_deref()
            .unwrap_or(&source.fully_qualified_name),
    )
}

/// A listed row that matches `source`: the namespace, class and method of the source, with the
/// listed display name (what TRX results and progress lines are named) and the arguments the
/// match found. NUnit and MSTest list no namespace and class, and a custom xunit `DisplayName`
/// hides them.
fn matched_row(
    source: &SourceTest,
    listed: &ListedTest,
    arguments: Option<String>,
    type_arguments: Option<String>,
) -> ListedTest {
    ListedTest {
        display_name: listed.display_name.clone(),
        arguments,
        type_arguments,
        ..source_row(source)
    }
}

fn method_name(fully_qualified_name: &str) -> &str {
    fully_qualified_name
        .rsplit_once('.')
        .map_or(fully_qualified_name, |(_, method)| method)
}

/// `Adds (positive)` and `positive` for `Adds (positive)(positive)`: the display name without its
/// last argument list, and the list.
fn split_trailing_arguments(display_name: &str) -> Option<(&str, &str)> {
    let without_close = display_name.strip_suffix(')')?;
    let mut depth = 1usize;
    for (offset, character) in without_close.char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    let name = without_close.get(..offset)?.trim_end();
                    let arguments = without_close.get(offset + 1..)?;
                    return (!name.is_empty()).then_some((name, arguments));
                }
            }
            _ => {}
        }
    }
    None
}

/// Source tests (and the ones the user has since removed) by the three names a listed row can
/// carry.
struct SourceIndex<'a> {
    by_name: HashMap<&'a str, usize>,
    by_display_name: HashMap<&'a str, usize>,
    by_method: HashMap<&'a str, Vec<usize>>,
}

impl<'a> SourceIndex<'a> {
    fn new(tests: &[&'a SourceTest]) -> Self {
        let mut index = SourceIndex {
            by_name: HashMap::new(),
            by_display_name: HashMap::new(),
            by_method: HashMap::new(),
        };
        for (position, test) in tests.iter().enumerate() {
            index
                .by_name
                .insert(test.fully_qualified_name.as_str(), position);
            if let Some(display_name) = &test.display_name {
                index
                    .by_display_name
                    .insert(display_name.as_str(), position);
            }
            index
                .by_method
                .entry(method_name(&test.fully_qualified_name))
                .or_default()
                .push(position);
        }
        index
    }
}

struct Match {
    index: usize,
    arguments: Option<String>,
    type_arguments: Option<String>,
}

enum Lookup {
    Found(Match),
    /// Several source methods have the row's name: it cannot be attributed to one.
    Shared(Vec<usize>),
    Missing,
}

fn find_source(index: &SourceIndex, listed: &ListedTest) -> Lookup {
    let found = |position: usize, listed: &ListedTest| {
        Lookup::Found(Match {
            index: position,
            arguments: listed.arguments.clone(),
            type_arguments: listed.type_arguments.clone(),
        })
    };
    if let Some(position) = listed
        .fully_qualified_name()
        .and_then(|name| index.by_name.get(name.as_str()).copied())
    {
        return found(position, listed);
    }
    // A custom `DisplayName` is the listed name as it is, or followed by a theory row's arguments.
    if let Some(position) = index.by_display_name.get(listed.display_name.as_str()) {
        return Lookup::Found(Match {
            index: *position,
            arguments: None,
            type_arguments: None,
        });
    }
    if let Some((name, arguments)) = split_trailing_arguments(&listed.display_name)
        && let Some(position) = index.by_display_name.get(name)
    {
        return Lookup::Found(Match {
            index: *position,
            arguments: Some(arguments.to_string()),
            type_arguments: None,
        });
    }
    if listed.qualified {
        return Lookup::Missing;
    }
    let base = listed.method.as_str();
    if let Some(position) = index
        .by_name
        .get(base)
        .or_else(|| index.by_display_name.get(base))
    {
        return found(*position, listed);
    }
    match index.by_method.get(base).map(Vec::as_slice) {
        Some([only]) => found(*only, listed),
        Some(several) if several.len() > 1 => Lookup::Shared(several.to_vec()),
        _ => Lookup::Missing,
    }
}

/// Joins what source discovery found with what `dotnet test --list-tests` printed.
///
/// Without a listing every source test is a source row. With one, in listing order: a listed row
/// matches the source by its fully qualified name, by a custom `DisplayName` (with or without a
/// theory row's arguments), and, when it has no namespace and class (NUnit, MSTest), by the name
/// equal to its method or by the method name when exactly one source method has it. A name
/// several source methods share cannot be attributed: the listed row stays as it is and those
/// source methods get no row, so nothing is shown twice. Then every source test no listed row
/// matched is `SourceNotBuilt`, except a method whose name a listed-only row of another class
/// has and whose class is `abstract`: that is a test inherited from a base class, which the
/// listing prints once per derived class. A source test of any other class is shown as not
/// built, since a listing older than the source (a renamed class, a branch switch) cannot be told
/// from an inheritance by names alone.
pub fn merge_tests(source: &[SourceTest], listing: Option<&[ListedTest]>) -> Vec<MergedTest> {
    merge_tests_after_edits(source, listing, &[])
}

/// `merge_tests` for a project whose listing is older than its source: a listed row that matches
/// one of the `removed` tests (deleted or renamed since the listing was made) gets no row.
pub fn merge_tests_after_edits(
    source: &[SourceTest],
    listing: Option<&[ListedTest]>,
    removed: &[SourceTest],
) -> Vec<MergedTest> {
    let Some(listing) = listing else {
        return source
            .iter()
            .map(|test| MergedTest {
                test: source_row(test),
                origin: TestOrigin::Source,
                location: Some(test.location.clone()),
            })
            .collect();
    };

    let known: HashSet<&str> = source
        .iter()
        .map(|test| test.fully_qualified_name.as_str())
        .collect();
    let candidates: Vec<&SourceTest> = source
        .iter()
        .chain(
            removed
                .iter()
                .filter(|test| !known.contains(test.fully_qualified_name.as_str())),
        )
        .collect();
    let index = SourceIndex::new(&candidates);

    let mut matched = vec![false; source.len()];
    let mut hidden: HashSet<usize> = HashSet::new();
    let mut listed_only_methods: HashSet<&str> = HashSet::new();
    let mut merged = Vec::with_capacity(listing.len());
    for listed in listing {
        let found = match find_source(&index, listed) {
            Lookup::Found(found) => Some(found),
            Lookup::Shared(positions) => {
                hidden.extend(positions);
                None
            }
            Lookup::Missing => None,
        };
        match found {
            Some(found) if found.index >= source.len() => {}
            Some(found) => {
                let Some(test) = source.get(found.index) else {
                    continue;
                };
                if let Some(flag) = matched.get_mut(found.index) {
                    *flag = true;
                }
                merged.push(MergedTest {
                    test: matched_row(test, listed, found.arguments, found.type_arguments),
                    origin: TestOrigin::Both,
                    location: Some(test.location.clone()),
                });
            }
            None => {
                if listed.qualified {
                    listed_only_methods.insert(listed.method.as_str());
                }
                merged.push(MergedTest {
                    test: listed.clone(),
                    origin: TestOrigin::Listed,
                    location: None,
                });
            }
        }
    }
    for (position, test) in source.iter().enumerate() {
        let inherited = test.in_abstract_class
            && listed_only_methods.contains(method_name(&test.fully_qualified_name));
        if matched.get(position) == Some(&false) && !hidden.contains(&position) && !inherited {
            merged.push(MergedTest {
                test: source_row(test),
                origin: TestOrigin::SourceNotBuilt,
                location: Some(test.location.clone()),
            });
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use serde_json_lenient::Value;

    use super::*;
    use crate::test_support::{expected_source_tests, symbols_from_lsp_value};
    use crate::{NodeKind, ProjectTests, TreeSource, build_test_tree, parse_list_tests};

    // REAL recordings and expected values of the R4 discovery recipe, copied from
    // zed-dotnet-plan/design/fixtures/R4 (fixtures/r4/SOURCES.design.txt has the command of each).
    // `frameworks.*`: SYNTHETIC projects zed-dotnet-plan/fixtures/Frameworks (three tiny real test
    // projects) answered by the real Roslyn 5.14 server; `target.*`: zed-dotnet-target; the
    // `expected-*` files come from the independent python implementation `reference.py`.
    const FRAMEWORKS_EXCHANGE: &str = include_str!("../fixtures/r4/frameworks.exchange.json");
    const FRAMEWORKS_EXPECTED_SCAN: &str =
        include_str!("../fixtures/r4/frameworks.expected-scan.json");
    const FRAMEWORKS_EXPECTED_SOURCE: &str =
        include_str!("../fixtures/r4/frameworks.expected-source-tests.json");
    const TARGET_EXCHANGE_FULL: &str = include_str!("../fixtures/r4/target.exchange.full.json");
    const TARGET_EXCHANGE_TRIMMED: &str =
        include_str!("../fixtures/r4/target.exchange.trimmed.json");
    const TARGET_MERGE_SUMMARY: &str =
        include_str!("../fixtures/r4/target.expected-merge-summary.json");
    // Real listings of zed-dotnet-target, source zed-dotnet-plan/design/fixtures/W4.
    const UNIT_LIST: &str = include_str!("../fixtures/list-tests.UnitTest.stdout.txt");
    const INTEGRATION_LIST: &str =
        include_str!("../fixtures/list-tests.IntegrationTest.stdout.txt");
    const SHARED_LIST: &str =
        include_str!("../fixtures/r4/shared-names.list-tests.NUnit.stdout.txt");
    // SYNTHETIC: the source tests discovery would give for the `Shared` NUnit project.
    const SHARED_SOURCE: &str =
        include_str!("../fixtures/r4/shared-names.synthetic-source-tests.json");
    const SHARED_EXPECTED_MERGE: &str =
        include_str!("../fixtures/r4/shared-names.expected-merge.json");

    const PLAIN: &str = include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/Plain.cs");

    /// `frameworks.sources` by the path the exchange uses.
    fn frameworks_sources() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "MSTest.Shapes/MSTestTests.cs",
                include_str!("../fixtures/r4/frameworks.sources/MSTest.Shapes/MSTestTests.cs"),
            ),
            (
                "NUnit.Shapes/NUnitTests.cs",
                include_str!("../fixtures/r4/frameworks.sources/NUnit.Shapes/NUnitTests.cs"),
            ),
            (
                "Xunit.Shapes/Attributes.cs",
                include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/Attributes.cs"),
            ),
            (
                "Xunit.Shapes/Derived.cs",
                include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/Derived.cs"),
            ),
            (
                "Xunit.Shapes/FileScoped.cs",
                include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/FileScoped.cs"),
            ),
            (
                "Xunit.Shapes/GlobalNamespace.cs",
                include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/GlobalNamespace.cs"),
            ),
            ("Xunit.Shapes/Plain.cs", PLAIN),
            (
                "Xunit.Shapes/Split.cs",
                include_str!("../fixtures/r4/frameworks.sources/Xunit.Shapes/Split.cs"),
            ),
        ]
    }

    fn json(text: &str) -> Value {
        serde_json_lenient::from_str(text).expect("fixture is JSON")
    }

    fn at(line: u32, character: u32) -> SourcePosition {
        SourcePosition { line, character }
    }

    fn relative(uri: &str) -> Option<String> {
        uri.strip_prefix("file://ROOT/").map(str::to_string)
    }

    /// The uses of every `references` answer and the symbols of every `documentSymbol` answer of a
    /// recording, with the paths relative to the solution root. `text` gives a file's source.
    fn replay(
        exchange: &str,
        text: impl Fn(&str) -> Option<String>,
    ) -> (Vec<AttributeUse>, HashMap<String, SourceFile>) {
        let mut uses = Vec::new();
        let mut files = HashMap::new();
        for entry in json(exchange).as_array().expect("array") {
            let method = entry["method"].as_str().unwrap_or_default();
            if method == "textDocument/references" {
                for location in entry["result"].as_array().into_iter().flatten() {
                    let Some(path) = location["uri"].as_str().and_then(relative) else {
                        continue;
                    };
                    let position = |value: &Value| SourcePosition {
                        line: value["line"].as_u64().unwrap_or_default() as u32,
                        character: value["character"].as_u64().unwrap_or_default() as u32,
                    };
                    uses.push(AttributeUse {
                        path,
                        start: position(&location["range"]["start"]),
                        end: position(&location["range"]["end"]),
                    });
                }
            }
            if method == "textDocument/documentSymbol"
                && let Some(path) = entry["params"]["textDocument"]["uri"]
                    .as_str()
                    .and_then(relative)
            {
                files.insert(
                    path.clone(),
                    SourceFile {
                        symbols: symbols_from_lsp_value(&entry["result"]),
                        text: text(&path),
                    },
                );
            }
        }
        (uses, files)
    }

    fn frameworks_source_tests() -> SourceTests {
        let sources = frameworks_sources();
        let (uses, files) = replay(FRAMEWORKS_EXCHANGE, |path| {
            sources
                .iter()
                .find(|(name, _)| *name == path)
                .map(|(_, text)| text.to_string())
        });
        source_tests(&uses, &files)
    }

    fn target_source_tests() -> SourceTests {
        let (uses, files) = replay(TARGET_EXCHANGE_FULL, |_| None);
        source_tests(&uses, &files)
    }

    fn tests_of_project(tests: &[SourceTest], directory: &str) -> Vec<SourceTest> {
        tests
            .iter()
            .filter(|test| test.location.path.starts_with(&format!("{directory}/")))
            .cloned()
            .collect()
    }

    /// One row of an expected merge file: the whole `ListedTest`, the origin and the location.
    fn assert_merge_matches(merged: &[MergedTest], expected: &str, label: &str) {
        let expected = json(expected);
        let expected = expected.as_array().expect("array");
        assert_eq!(merged.len(), expected.len(), "{label}: row count");
        for (index, (row, want)) in merged.iter().zip(expected).enumerate() {
            let context = format!("{label} row {index} ({})", row.test.display_name);
            assert_eq!(
                row.test.display_name,
                want["display_name"].as_str().unwrap_or_default(),
                "{context}: display name"
            );
            let namespace: Vec<String> = want["namespace"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|segment| segment.as_str().map(str::to_string))
                .collect();
            assert_eq!(row.test.namespace, namespace, "{context}: namespace");
            assert_eq!(
                row.test.class,
                want["class"].as_str().unwrap_or_default(),
                "{context}: class"
            );
            assert_eq!(
                row.test.method,
                want["method"].as_str().unwrap_or_default(),
                "{context}: method"
            );
            assert_eq!(
                row.test.arguments.as_deref(),
                want["arguments"].as_str(),
                "{context}: arguments"
            );
            assert_eq!(
                row.test.qualified,
                want["qualified"].as_bool().unwrap_or_default(),
                "{context}: qualified"
            );
            assert_eq!(
                format!("{:?}", row.origin),
                want["origin"].as_str().unwrap_or_default(),
                "{context}: origin"
            );
            let location = want["path"].as_str().map(|path| TestLocation {
                path: path.to_string(),
                line: want["line"].as_u64().unwrap_or_default() as u32,
                character: want["character"].as_u64().unwrap_or_default() as u32,
            });
            assert_eq!(row.location, location, "{context}: location");
        }
    }

    fn listing(file: &str) -> Vec<ListedTest> {
        parse_list_tests(file).expect("fixture lists tests")
    }

    fn uses_of(text: &str, names: &[&str]) -> Vec<(u32, u32)> {
        scan_attribute_uses("a.cs", text, names)
            .iter()
            .map(|attribute| (attribute.start.line, attribute.start.character))
            .collect()
    }

    #[test]
    fn scan_finds_the_uses_the_reference_found_in_every_frameworks_file() {
        let expected = json(FRAMEWORKS_EXPECTED_SCAN);
        let expected = expected.as_object().expect("object");
        let sources = frameworks_sources();
        assert_eq!(
            sources.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            expected.keys().map(String::as_str).collect::<Vec<_>>()
        );
        for (path, text) in sources {
            let uses = scan_attribute_uses(path, text, TEST_ATTRIBUTES);
            let found: Vec<(u64, u64, String)> = uses
                .iter()
                .map(|attribute| {
                    (
                        u64::from(attribute.start.line),
                        u64::from(attribute.start.character),
                        attribute_spelling(text, attribute).unwrap_or_default(),
                    )
                })
                .collect();
            let want: Vec<(u64, u64, String)> = expected[path]
                .as_array()
                .expect("array")
                .iter()
                .map(|use_| {
                    (
                        use_[0].as_u64().unwrap_or_default(),
                        use_[1].as_u64().unwrap_or_default(),
                        use_[2].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            assert_eq!(found, want, "{path}");
            for attribute in &uses {
                assert_eq!(attribute.path, path);
                assert_eq!(attribute.start.line, attribute.end.line);
            }
        }
    }

    #[test]
    fn scan_skips_comment_lines_and_mentions_in_bodies() {
        // SYNTHETIC. `Foo(1, Fact, 2)` is found (the scanner cannot tell it from `[A, Fact]`); the body
        // rule of `source_tests` drops it.
        let text = "// [Fact]\n   // [Fact]\nvar a = typeof(FactAttribute);\nvar b = nameof(Fact);\nFoo(1, Fact, 2);\n";
        assert_eq!(uses_of(text, &["Fact"]), vec![(4, 7)]);
    }

    #[test]
    fn scan_takes_the_simple_name_of_a_qualified_attribute_and_the_suffix() {
        // SYNTHETIC.
        let text = "[Xunit.Fact]\n[FactAttribute]\n[Trait(\"a\", \"b\"), Fact]\n[Fact\n]\n[Other.Fact.Thing]\n[Facts]\n[Attribute]\n";
        let uses = scan_attribute_uses("a.cs", text, &["Fact", "Attribute"]);
        let found: Vec<(u32, u32, u32)> = uses
            .iter()
            .map(|attribute| {
                (
                    attribute.start.line,
                    attribute.start.character,
                    attribute.end.character,
                )
            })
            .collect();
        assert_eq!(
            found,
            vec![(0, 7, 11), (1, 1, 14), (2, 18, 22), (3, 1, 5), (7, 1, 10)]
        );
        assert_eq!(attribute_spelling(text, &uses[0]).as_deref(), Some("Fact"));
        assert_eq!(
            attribute_spelling(text, &uses[1]).as_deref(),
            Some("FactAttribute")
        );
    }

    #[test]
    fn scan_reports_utf16_columns() {
        // SYNTHETIC: the emoji is one char and two UTF-16 units.
        let text = "\u{1F600} [Fact]\n";
        let uses = scan_attribute_uses("a.cs", text, &["Fact"]);
        assert_eq!(
            uses.iter()
                .map(|attribute| (attribute.start, attribute.end))
                .collect::<Vec<_>>(),
            vec![(at(0, 4), at(0, 8))]
        );
        assert_eq!(attribute_spelling(text, &uses[0]).as_deref(), Some("Fact"));
    }

    #[test]
    fn spelling_of_a_position_inside_a_surrogate_pair_is_none() {
        // SYNTHETIC.
        let attribute = AttributeUse {
            path: "a.cs".to_string(),
            start: at(0, 1),
            end: at(0, 2),
        };
        assert_eq!(attribute_spelling("\u{1F600}Fact", &attribute), None);
    }

    #[test]
    fn display_name_reads_the_argument() {
        // REAL Plain.cs: `[Fact(DisplayName = "A custom display name")]` and a plain `[Fact]`.
        let line = PLAIN
            .lines()
            .position(|line| line.contains("DisplayName"))
            .expect("fixture has a display name") as u32;
        assert_eq!(
            display_name_in_attribute(PLAIN, at(line, 5)).as_deref(),
            Some("A custom display name")
        );
        assert_eq!(display_name_in_attribute(PLAIN, at(line - 3, 5)), None);

        // SYNTHETIC.
        let cases: [(&str, Option<&str>); 9] = [
            (r#"[Fact(DisplayName = "say \"hi\"")]"#, Some(r#"say "hi""#)),
            (r#"[Fact(Skip = "a)b", DisplayName = "c")]"#, Some("c")),
            (r#"[Fact(DisplayName="x")]"#, Some("x")),
            (
                r#"[Fact(DisplayName = "back\\slash")]"#,
                Some(r"back\slash"),
            ),
            ("[Fact]", None),
            (r#"[Fact(DisplayName = "unterminated]"#, None),
            ("[Fact(Skip = \"x\"", None),
            ("[Fact(DisplayName = \"\"\"raw\"\"\")]", None),
            (r#"[Fact(MyDisplayName = "x")]"#, None),
        ];
        for (text, expected) in cases {
            assert_eq!(
                display_name_in_attribute(text, at(0, 1)).as_deref(),
                expected,
                "{text}"
            );
        }
        assert_eq!(
            display_name_in_attribute("[Fact(DisplayName = $\"x{y}\")]", at(0, 1)),
            None
        );
        assert_eq!(display_name_in_attribute("", at(0, 1)), None);
        assert_eq!(display_name_in_attribute("[Fact]", at(3, 1)), None);
    }

    #[test]
    fn source_tests_of_the_frameworks_match_the_reference() {
        let found = frameworks_source_tests();
        assert_eq!(
            found.tests,
            expected_source_tests(FRAMEWORKS_EXPECTED_SOURCE)
        );
        assert_eq!(found.tests.len(), 45);
        assert_eq!(tests_of_project(&found.tests, "Xunit.Shapes").len(), 26);
        assert_eq!(tests_of_project(&found.tests, "NUnit.Shapes").len(), 11);
        assert_eq!(tests_of_project(&found.tests, "MSTest.Shapes").len(), 8);
        let custom = found
            .tests
            .iter()
            .find(|test| test.fully_qualified_name.ends_with("Custom_Display_Name"))
            .expect("custom display name test");
        assert_eq!(
            custom.display_name.as_deref(),
            Some("A custom display name")
        );
        assert!(found.spellings.contains("Fact"));
        assert!(
            found.spellings.contains("F"),
            "alias seen through references"
        );
        assert!(found.spellings.contains("QuickFact"));
    }

    #[test]
    fn source_tests_drop_the_constructor_the_base_list_and_body_mentions() {
        // REAL: two hits in LoadTestFactAttribute.cs (4:44 the base list, 8:11 the constructor).
        let (uses, files) = replay(TARGET_EXCHANGE_TRIMMED, |_| None);
        let constructor_file =
            "VendorSmart.Core.Api.IntegrationTest/Setup/LoadTestFactAttribute.cs";
        assert!(
            uses.iter()
                .filter(|attribute| attribute.path == constructor_file)
                .count()
                >= 2
        );
        let found = source_tests(&uses, &files);
        assert!(
            found
                .tests
                .iter()
                .all(|test| test.location.path != constructor_file)
        );
        assert!(found.unmatched_uses >= 2);
        let expected_names: Vec<String> = json(include_str!(
            "../fixtures/r4/target.expected-source-tests.trimmed.json"
        ))
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect();
        let mut found_names: Vec<String> = found
            .tests
            .iter()
            .map(|test| test.fully_qualified_name.clone())
            .collect();
        found_names.sort();
        assert_eq!(found_names, expected_names);

        // SYNTHETIC symbols: a method with `typeof` after its name, and a field.
        let symbols = vec![SourceSymbol {
            name: "N".to_string(),
            kind: SourceSymbolKind::Namespace,
            start: at(0, 0),
            end: at(20, 0),
            selection_start: at(0, 10),
            children: vec![SourceSymbol {
                name: "C".to_string(),
                kind: SourceSymbolKind::Type,
                start: at(1, 0),
                end: at(19, 0),
                selection_start: at(1, 6),
                children: vec![
                    method("M() : void", at(3, 4), at(8, 4), at(4, 16)),
                    SourceSymbol {
                        name: "Field : int".to_string(),
                        kind: SourceSymbolKind::Other,
                        start: at(10, 4),
                        end: at(11, 4),
                        selection_start: at(11, 8),
                        children: Vec::new(),
                    },
                ],
            }],
        }];
        let files = HashMap::from([(
            "a.cs".to_string(),
            SourceFile {
                symbols,
                text: None,
            },
        )]);
        let uses: Vec<AttributeUse> = [at(5, 20), at(10, 5), at(3, 5)]
            .into_iter()
            .map(|start| AttributeUse {
                path: "a.cs".to_string(),
                start,
                end: start,
            })
            .collect();
        let found = source_tests(&uses, &files);
        assert_eq!(found.tests.len(), 1);
        assert_eq!(found.tests[0].fully_qualified_name, "N.C.M");
        assert_eq!(found.tests[0].location.line, 4);
        assert_eq!(found.unmatched_uses, 2);
    }

    fn method(
        name: &str,
        start: SourcePosition,
        end: SourcePosition,
        selection_start: SourcePosition,
    ) -> SourceSymbol {
        SourceSymbol {
            name: name.to_string(),
            kind: SourceSymbolKind::Method,
            start,
            end,
            selection_start,
            children: Vec::new(),
        }
    }

    #[test]
    fn source_tests_of_the_target_are_the_listed_methods() {
        let found = target_source_tests();
        let names: HashSet<&str> = found
            .tests
            .iter()
            .map(|test| test.fully_qualified_name.as_str())
            .collect();
        assert_eq!(names.len(), found.tests.len(), "no name twice");
        let mut listed = HashSet::new();
        for list in [UNIT_LIST, INTEGRATION_LIST] {
            for test in listing(list) {
                listed.insert(test.fully_qualified_name().expect("every row is qualified"));
            }
        }
        assert_eq!(listed.len(), 3490);
        let listed: HashSet<&str> = listed.iter().map(String::as_str).collect();
        assert_eq!(names, listed);
        assert_eq!(
            tests_of_project(&found.tests, "VendorSmart.Core.Api.UnitTest").len(),
            837
        );
        assert_eq!(
            tests_of_project(&found.tests, "VendorSmart.Core.Api.IntegrationTest").len(),
            2653
        );
        assert_eq!(
            found
                .tests
                .iter()
                .filter(|test| test.location.path.ends_with("ManagersTest.cs"))
                .filter(|test| test.fully_qualified_name.contains("LoadTest"))
                .count(),
            2
        );
    }

    #[test]
    fn overloads_and_second_attributes_make_one_test() {
        // SYNTHETIC symbols: two overloads of `M` and one method with two attribute lines.
        let class = SourceSymbol {
            name: "C".to_string(),
            kind: SourceSymbolKind::Type,
            start: at(0, 0),
            end: at(30, 0),
            selection_start: at(0, 6),
            children: vec![
                method("M() : void", at(2, 4), at(4, 4), at(3, 16)),
                method("M(int) : void", at(6, 4), at(8, 4), at(7, 16)),
                method("N() : void", at(10, 4), at(13, 4), at(12, 16)),
            ],
        };
        let files = HashMap::from([(
            "a.cs".to_string(),
            SourceFile {
                symbols: vec![class],
                text: None,
            },
        )]);
        let uses: Vec<AttributeUse> = [at(2, 5), at(6, 5), at(10, 5), at(11, 5)]
            .into_iter()
            .map(|start| AttributeUse {
                path: "a.cs".to_string(),
                start,
                end: start,
            })
            .collect();
        let found = source_tests(&uses, &files);
        assert_eq!(
            found
                .tests
                .iter()
                .map(|test| (test.fully_qualified_name.as_str(), test.location.line))
                .collect::<Vec<_>>(),
            vec![("C.M", 3), ("C.N", 12)]
        );
        assert_eq!(found.unmatched_uses, 0);
    }

    #[test]
    fn assign_to_projects_uses_the_nearest_project_and_drops_the_rest() {
        // SYNTHETIC paths.
        let test = |path: &str| SourceTest {
            fully_qualified_name: "N.C.M".to_string(),
            display_name: None,
            in_abstract_class: false,
            location: TestLocation {
                path: path.to_string(),
                line: 0,
                character: 0,
            },
        };
        let tests = vec![
            test("/root/A.Tests/X.cs"),
            test("/root/A.Tests/Sub/Y.cs"),
            test("/root/A.Tests/Sub/Deep/Z.cs"),
            test("/root/Other/W.cs"),
            test("/elsewhere/A.Tests/V.cs"),
            test("/rootless/A.Tests/U.cs"),
        ];
        let assigned = assign_to_projects(
            &tests,
            "/root/",
            &["A.Tests/A.Tests.csproj", "A.Tests/Sub/Sub.csproj"],
        );
        let paths = |project: &str| -> Vec<&str> {
            assigned[project]
                .iter()
                .map(|test| test.location.path.as_str())
                .collect()
        };
        assert_eq!(paths("A.Tests/A.Tests.csproj"), vec!["/root/A.Tests/X.cs"]);
        assert_eq!(
            paths("A.Tests/Sub/Sub.csproj"),
            vec!["/root/A.Tests/Sub/Y.cs", "/root/A.Tests/Sub/Deep/Z.cs"]
        );
        assert_eq!(assigned.len(), 2);
    }

    fn frameworks_listing(framework: &str) -> Vec<ListedTest> {
        listing(match framework {
            "Xunit" => include_str!("../fixtures/r4/frameworks.list-tests.Xunit.stdout.txt"),
            "NUnit" => include_str!("../fixtures/r4/frameworks.list-tests.NUnit.stdout.txt"),
            _ => include_str!("../fixtures/r4/frameworks.list-tests.MSTest.stdout.txt"),
        })
    }

    fn framework_expectations(framework: &str) -> (&'static str, &'static str, &'static str) {
        match framework {
            "Xunit" => (
                "Xunit.Shapes",
                include_str!("../fixtures/r4/frameworks.expected-merge.Xunit.json"),
                include_str!("../fixtures/r4/frameworks.expected-merge-nolisting.Xunit.json"),
            ),
            "NUnit" => (
                "NUnit.Shapes",
                include_str!("../fixtures/r4/frameworks.expected-merge.NUnit.json"),
                include_str!("../fixtures/r4/frameworks.expected-merge-nolisting.NUnit.json"),
            ),
            _ => (
                "MSTest.Shapes",
                include_str!("../fixtures/r4/frameworks.expected-merge.MSTest.json"),
                include_str!("../fixtures/r4/frameworks.expected-merge-nolisting.MSTest.json"),
            ),
        }
    }

    fn assert_framework_merge(framework: &str, rows: usize) {
        let (directory, expected, _) = framework_expectations(framework);
        let source = tests_of_project(&frameworks_source_tests().tests, directory);
        let listed = frameworks_listing(framework);
        assert_eq!(listed.len(), rows);
        let merged = merge_tests(&source, Some(&listed));
        assert_merge_matches(&merged, expected, framework);
        assert!(merged.iter().all(|row| row.origin == TestOrigin::Both));
        assert!(merged.iter().all(|row| row.test.qualified));
    }

    #[test]
    fn merge_of_xunit_matches_the_reference() {
        assert_framework_merge("Xunit", 28);
    }

    #[test]
    fn merge_of_nunit_matches_the_reference() {
        assert_framework_merge("NUnit", 14);
    }

    #[test]
    fn merge_of_mstest_matches_the_reference() {
        assert_framework_merge("MSTest", 9);
    }

    #[test]
    fn merge_gives_a_matched_row_the_source_namespace_and_class() {
        let merged_of = |framework: &str| {
            let (directory, _, _) = framework_expectations(framework);
            let source = tests_of_project(&frameworks_source_tests().tests, directory);
            merge_tests(&source, Some(&frameworks_listing(framework)))
        };
        let row = |merged: &[MergedTest], display_name: &str| {
            merged
                .iter()
                .find(|row| row.test.display_name == display_name)
                .map(|row| row.test.clone())
                .unwrap_or_else(|| panic!("no row {display_name}"))
        };

        let nunit = merged_of("NUnit");
        let plain = row(&nunit, "Plain_Test");
        assert_eq!(plain.namespace, vec!["NUnit", "Shapes"]);
        assert_eq!(plain.class, "NUnitTests");
        assert_eq!(plain.method, "Plain_Test");
        let case_row = row(&nunit, "Test_Case_Rows(1)");
        assert_eq!(case_row.method, "Test_Case_Rows");
        assert_eq!(case_row.arguments.as_deref(), Some("1"));

        let mstest = merged_of("MSTest");
        let data_row = row(&mstest, "Data_Rows (1)");
        assert_eq!(data_row.class, "MSTestTests");
        assert_eq!(data_row.method, "Data_Rows");
        assert_eq!(data_row.arguments.as_deref(), Some("1"));

        let xunit = merged_of("Xunit");
        let custom = row(&xunit, "A custom display name");
        assert_eq!(custom.namespace, vec!["Xunit", "Shapes", "Plain"]);
        assert_eq!(custom.class, "PlainTests");
        assert_eq!(custom.method, "Custom_Display_Name");
    }

    fn structure(nodes: &[crate::TestNode], into: &mut Vec<(NodeKind, String)>) {
        for node in nodes {
            if node.kind != NodeKind::Row {
                into.push((node.kind, node.qualified_name.clone()));
            }
            structure(&node.children, into);
        }
    }

    #[test]
    fn merge_keeps_the_tree_shape_of_the_source_rows() {
        for framework in ["Xunit", "NUnit", "MSTest"] {
            let (directory, _, _) = framework_expectations(framework);
            let source = tests_of_project(&frameworks_source_tests().tests, directory);
            let before: Vec<ListedTest> = merge_tests(&source, None)
                .into_iter()
                .map(|row| row.test)
                .collect();
            let after: Vec<ListedTest> = merge_tests(&source, Some(&frameworks_listing(framework)))
                .into_iter()
                .map(|row| row.test)
                .collect();
            let (mut before_nodes, mut after_nodes) = (Vec::new(), Vec::new());
            structure(&build_test_tree(&before), &mut before_nodes);
            structure(&build_test_tree(&after), &mut after_nodes);
            // Xunit rows of a custom display name keep their method node as well.
            assert_eq!(before_nodes, after_nodes, "{framework}");
        }
    }

    #[test]
    fn merge_without_a_listing_names_rows_by_fully_qualified_name() {
        for framework in ["Xunit", "NUnit", "MSTest"] {
            let (directory, _, expected) = framework_expectations(framework);
            let source = tests_of_project(&frameworks_source_tests().tests, directory);
            let merged = merge_tests(&source, None);
            assert_merge_matches(&merged, expected, framework);
            assert!(
                merged.iter().all(|row| row.origin == TestOrigin::Source),
                "{framework}"
            );
        }
    }

    fn origin_counts(merged: &[MergedTest]) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for row in merged {
            *counts.entry(format!("{:?}", row.origin)).or_default() += 1;
        }
        counts
    }

    #[test]
    fn merge_of_the_target_is_all_both() {
        let found = target_source_tests();
        let summary = json(TARGET_MERGE_SUMMARY);
        for (project, list) in [
            ("VendorSmart.Core.Api.UnitTest", UNIT_LIST),
            ("VendorSmart.Core.Api.IntegrationTest", INTEGRATION_LIST),
        ] {
            let source = tests_of_project(&found.tests, project);
            let listed = listing(list);
            let merged = merge_tests(&source, Some(&listed));
            let want = &summary[project];
            assert_eq!(
                source.len() as u64,
                want["source_tests"].as_u64().unwrap_or(0)
            );
            assert_eq!(
                listed.len() as u64,
                want["listed_rows"].as_u64().unwrap_or(0)
            );
            assert_eq!(
                merged.len() as u64,
                want["merged_rows"].as_u64().unwrap_or(0)
            );
            assert_eq!(
                origin_counts(&merged),
                HashMap::from([("Both".to_string(), merged.len())])
            );
        }
    }

    fn xunit_merge_inputs() -> (Vec<SourceTest>, String) {
        let source = tests_of_project(&frameworks_source_tests().tests, "Xunit.Shapes");
        let listing_text =
            include_str!("../fixtures/r4/frameworks.list-tests.Xunit.stdout.txt").to_string();
        (source, listing_text)
    }

    #[test]
    fn merge_marks_a_source_test_missing_from_the_listing_not_built() {
        let (source, text) = xunit_merge_inputs();
        let without: String = text
            .lines()
            .filter(|line| !line.ends_with("PlainTests.Plain_Fact"))
            .map(|line| format!("{line}\n"))
            .collect();
        let merged = merge_tests(&source, Some(&listing(&without)));
        let not_built: Vec<&str> = merged
            .iter()
            .filter(|row| row.origin == TestOrigin::SourceNotBuilt)
            .map(|row| row.test.display_name.as_str())
            .collect();
        assert_eq!(not_built, vec!["Xunit.Shapes.Plain.PlainTests.Plain_Fact"]);
        assert_eq!(
            merged.last().map(|row| row.origin),
            Some(TestOrigin::SourceNotBuilt)
        );
        assert!(
            merged
                .iter()
                .find(|row| row.origin == TestOrigin::SourceNotBuilt)
                .and_then(|row| row.location.as_ref())
                .is_some()
        );
        let both = merged
            .iter()
            .filter(|row| row.origin == TestOrigin::Both)
            .count();
        assert_eq!(both, 27);
    }

    #[test]
    fn merge_keeps_a_listed_test_missing_from_source() {
        let (source, text) = xunit_merge_inputs();
        let with_extra = format!("{text}    Ns.Gone.Method\n");
        let merged = merge_tests(&source, Some(&listing(&with_extra)));
        let listed: Vec<&MergedTest> = merged
            .iter()
            .filter(|row| row.origin == TestOrigin::Listed)
            .collect();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].test.display_name, "Ns.Gone.Method");
        assert_eq!(listed[0].location, None);
        assert_eq!(merged.len(), 29);
    }

    #[test]
    fn merge_hides_source_methods_whose_shared_name_the_listing_has() {
        let source = expected_source_tests(SHARED_SOURCE);
        let listed = listing(SHARED_LIST);
        let merged = merge_tests(&source, Some(&listed));
        assert_merge_matches(&merged, SHARED_EXPECTED_MERGE, "shared names");
        assert_eq!(
            origin_counts(&merged),
            HashMap::from([("Listed".to_string(), 5), ("SourceNotBuilt".to_string(), 1)])
        );
        let shown: Vec<&str> = merged
            .iter()
            .filter(|row| row.test.qualified)
            .map(|row| row.test.method.as_str())
            .collect();
        assert_eq!(shown, vec!["Only_In_Source"]);
    }

    #[test]
    fn merge_matches_an_unqualified_row_named_like_the_fully_qualified_name() {
        // SYNTHETIC: `Real` is the root of two rows, so `Fake.Deep.Name` (a custom `DisplayName` that
        // looks qualified) is demoted to an unqualified row by `parse_list_tests`.
        let listed = listing(
            "The following Tests are available:\n    Real.A.Tests.One\n    Real.A.Tests.Two\n    Fake.Deep.Name\n",
        );
        assert!(listed[0].qualified && listed[1].qualified);
        assert!(!listed[2].qualified);
        let source = vec![SourceTest {
            display_name: Some("Fake.Deep.Name".to_string()),
            ..source_test("Real.A.Tests.Three", "A.cs", 1)
        }];
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(merged[2].origin, TestOrigin::Both);
        assert_eq!(merged[2].test.display_name, "Fake.Deep.Name");
        assert_eq!(merged[2].test.class, "Tests");
        assert_eq!(merged[2].test.method, "Three");
        assert!(merged[2].test.qualified);
        assert_eq!(merged[0].origin, TestOrigin::Listed);

        // The unqualified name equal to the source's fully qualified name.
        let source = vec![source_test("Fake.Deep.Name", "A.cs", 1)];
        let merged = merge_tests(&source, Some(&listed[2..]));
        assert_eq!(merged[0].origin, TestOrigin::Both);
        assert_eq!(merged[0].test.display_name, "Fake.Deep.Name");
    }

    fn source_test(name: &str, path: &str, line: u32) -> SourceTest {
        SourceTest {
            fully_qualified_name: name.to_string(),
            display_name: None,
            in_abstract_class: false,
            location: TestLocation {
                path: path.to_string(),
                line,
                character: 8,
            },
        }
    }

    #[test]
    fn a_generic_theory_row_keeps_its_type_arguments_when_matched() {
        // SYNTHETIC listing line shape of xunit: `Ns.C.M<Int32>(value: 1)`.
        let source = vec![source_test("Ns.C.M", "A.cs", 2)];
        let listed = listing(
            "The following Tests are available:\n    Ns.C.M<Int32>(value: 1)\n    Ns.C.M<String>(value: \"a\")\n    Ns.C.Other\n",
        );
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].test.type_arguments.as_deref(), Some("Int32"));
        assert_eq!(merged[0].test.arguments.as_deref(), Some("value: 1"));
        assert_eq!(merged[0].origin, TestOrigin::Both);
        assert_eq!(merged[1].origin, TestOrigin::Both);
        assert_eq!(merged[2].origin, TestOrigin::Listed);
    }

    #[test]
    fn a_listed_test_with_a_package_attribute_shows_next_to_the_source_row() {
        // REAL (P14): the sweep finds `Plain_Fact` only, the listing has `Package_Fact` too.
        let (uses, files) = replay(
            include_str!("../fixtures/r4/packageattr.exchange.json"),
            |_| None,
        );
        let found = source_tests(&uses, &files);
        assert_eq!(
            found.tests,
            expected_source_tests(include_str!(
                "../fixtures/r4/packageattr.expected-source-tests.json"
            ))
        );
        let listed = listing(include_str!(
            "../fixtures/r4/packageattr.list-tests.Xunit.stdout.txt"
        ));
        let merged = merge_tests(&found.tests, Some(&listed));
        assert_merge_matches(
            &merged,
            include_str!("../fixtures/r4/packageattr.expected-merge.json"),
            "package attribute",
        );
        assert_eq!(
            origin_counts(&merged),
            HashMap::from([("Both".to_string(), 1), ("Listed".to_string(), 1)])
        );
    }

    #[test]
    fn testsdemo_merge_matches_the_reference() {
        // REAL: fixtures/TestsDemo (xunit, six methods, one theory with two rows).
        let (uses, files) = replay(
            include_str!("../fixtures/r4/testsdemo.exchange.json"),
            |_| None,
        );
        let found = source_tests(&uses, &files);
        assert_eq!(
            found.tests,
            expected_source_tests(include_str!(
                "../fixtures/r4/testsdemo.expected-source-tests.json"
            ))
        );
        assert_eq!(found.tests.len(), 6);
        let listed = listing(include_str!("../fixtures/list-tests.TestsDemo.stdout.txt"));
        let merged = merge_tests(&found.tests, Some(&listed));
        assert_merge_matches(
            &merged,
            include_str!("../fixtures/r4/testsdemo.expected-merge.json"),
            "TestsDemo",
        );
        let tests = ProjectTests::from_merged(merged, true);
        assert_eq!(tests.tree_source(), TreeSource::Both);
    }

    // TEST stage, round 1. SYNTHETIC inputs; every test below is labelled.

    #[test]
    fn scan_and_display_name_read_crlf_tabs_and_a_byte_order_mark() {
        // SYNTHETIC: a file as Visual Studio writes it on Windows (BOM, CRLF, tabs).
        let text = "\u{feff}using Xunit;\r\nnamespace N\r\n{\r\n\tpublic class C\r\n\t{\r\n\t\t[Fact(DisplayName = \"a b\")]\r\n\t\tpublic void M() { }\r\n\r\n\t\t[Theory,\r\n\t\t InlineData(1)]\r\n\t\tpublic void T(int x) { }\r\n\t}\r\n}\r\n";
        let uses = scan_attribute_uses("a.cs", text, TEST_ATTRIBUTES);
        let positions: Vec<(u32, u32)> = uses
            .iter()
            .map(|attribute| (attribute.start.line, attribute.start.character))
            .collect();
        assert_eq!(positions, vec![(5, 3), (8, 3)]);
        assert_eq!(
            display_name_in_attribute(text, uses[0].start).as_deref(),
            Some("a b")
        );
        assert_eq!(display_name_in_attribute(text, uses[1].start), None);
        assert_eq!(attribute_spelling(text, &uses[0]).as_deref(), Some("Fact"));
    }

    #[test]
    fn scan_finds_every_attribute_of_a_one_line_member_and_stacked_lists() {
        // SYNTHETIC: `[Fact] public void A()` on one line, two lists, a qualified list element.
        let text = "[Fact] public void A() { }\n[Obsolete][Xunit.Theory]\n[InlineData(1)] public void B(int x) { }\n[Trait(\"k\", \"v\"), Xunit.FactAttribute()]\npublic void C() { }\n";
        assert_eq!(
            uses_of(text, TEST_ATTRIBUTES),
            vec![(0, 1), (1, 17), (3, 24)]
        );
    }

    #[test]
    fn scan_does_not_report_a_member_named_like_an_attribute() {
        // SYNTHETIC: a property, a call and a field named like test attributes are not uses.
        let text = "public class C\n{\n    public int Test { get; set; }\n    private string Fact = \"[Fact]\";\n    void M() { Run(Test); var x = new[] { Fact }; }\n}\n";
        let found = uses_of(text, TEST_ATTRIBUTES);
        // Only the string literal `"[Fact]"` is found by the scan; `source_tests` drops it (it is not
        // before a method name). The property, the call and the array initializer are not found.
        assert_eq!(found.len(), 1, "{found:?}");
        let files = HashMap::from([(
            "a.cs".to_string(),
            SourceFile {
                symbols: Vec::new(),
                text: Some(text.to_string()),
            },
        )]);
        let uses = scan_attribute_uses("a.cs", text, TEST_ATTRIBUTES);
        let tests = source_tests(&uses, &files);
        assert!(tests.tests.is_empty());
        assert_eq!(tests.unmatched_uses, 1);
    }

    #[test]
    fn merge_of_an_empty_listing_marks_every_source_test_not_built() {
        // SYNTHETIC: the project was built and the assembly lists no test.
        let source = vec![
            source_test("Ns.C.A", "a.cs", 1),
            source_test("Ns.C.B", "a.cs", 5),
        ];
        let merged = merge_tests(&source, Some(&[]));
        assert_eq!(merged.len(), 2);
        assert!(
            merged
                .iter()
                .all(|row| row.origin == TestOrigin::SourceNotBuilt)
        );
    }

    #[test]
    fn merge_does_not_double_a_name_that_is_in_the_listing_twice() {
        // SYNTHETIC: two identical listed lines (two data rows with the same arguments).
        let source = vec![source_test("Ns.C.M", "a.cs", 1)];
        let listed =
            listing("The following Tests are available:\n    Ns.C.M(x: 1)\n    Ns.C.M(x: 1)\n");
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().all(|row| row.origin == TestOrigin::Both));
    }

    #[test]
    fn the_integration_project_builds_its_rows_and_replaces_them_quickly() {
        // REAL: the 2653 source tests and 2942 listed rows of the target's integration project; the
        // tree is built on the UI thread, so it must not be quadratic (debug build, generous bound).
        let found = target_source_tests();
        let source = tests_of_project(&found.tests, "VendorSmart.Core.Api.IntegrationTest");
        let listed = listing(INTEGRATION_LIST);
        let started = std::time::Instant::now();
        let from_source = ProjectTests::from_merged(merge_tests(&source, None), false);
        let with_listing =
            from_source.replaced_by_merged(merge_tests(&source, Some(&listed)), true);
        let again = with_listing.replaced_by_merged(merge_tests(&source, Some(&listed)), true);
        let elapsed = started.elapsed();
        assert_eq!(again.tests().len(), 2942);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "three builds of the integration project took {elapsed:?}"
        );
    }

    fn test_with_display_name(name: &str, display_name: &str, line: u32) -> SourceTest {
        SourceTest {
            display_name: Some(display_name.to_string()),
            ..source_test(name, "a.cs", line)
        }
    }

    fn rows(merged: &[MergedTest]) -> Vec<(String, TestOrigin)> {
        merged
            .iter()
            .map(|row| (row.test.display_name.clone(), row.origin))
            .collect()
    }

    #[test]
    fn a_concatenated_display_name_is_not_a_plain_name() {
        let text = "[Fact(DisplayName = \"a\" + \"b\")]\npublic void M() { }\n";
        let uses = scan_attribute_uses("a.cs", text, TEST_ATTRIBUTES);
        assert_eq!(display_name_in_attribute(text, uses[0].start), None);
    }

    #[test]
    fn display_name_accepts_only_a_lone_literal_and_resolves_escapes() {
        // SYNTHETIC attribute texts.
        let cases: [(&str, Option<&str>); 14] = [
            (r#"[Fact(DisplayName = "a" + "b")]"#, None),
            (r#"[Fact(DisplayName = Names.Add)]"#, None),
            (r#"[Fact(DisplayName = nameof(Add))]"#, None),
            (r#"[Fact(DisplayName = "a" + Suffix)]"#, None),
            (r#"[Fact(DisplayName = "a", Skip = "b")]"#, Some("a")),
            (r#"[Fact(Skip = "b", DisplayName = "a" )]"#, Some("a")),
            (
                r#"[Fact(DisplayName = "two
lines")]"#,
                Some("two\nlines"),
            ),
            (r#"[Fact(DisplayName = "caf\u00e9")]"#, Some("caf\u{e9}")),
            (
                r#"[Fact(DisplayName = "tab\there \x41")]"#,
                Some("tab\there A"),
            ),
            (r#"[Fact(DisplayName = "bad \q escape")]"#, None),
            (r#"[Fact(DisplayName = "short \u12")]"#, None),
            (
                r#"[Fact(DisplayName = @"C:\temp ""x""")]"#,
                Some(r#"C:\temp "x""#),
            ),
            (
                r#"[Fact(DisplayName = @"ends with a backslash\")]"#,
                Some(r"ends with a backslash\"),
            ),
            (r#"[Fact(DisplayName = @"a" + "b")]"#, None),
        ];
        for (text, expected) in cases {
            assert_eq!(
                display_name_in_attribute(text, at(0, 1)).as_deref(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn scan_reads_unicode_attribute_names() {
        // SYNTHETIC: `class TesteRápidoAttribute : FactAttribute`, an accent in the name.
        let text = "[TesteRápido]\npublic void M() { }\n";
        let names = ["TesteRápido"];
        let uses = scan_attribute_uses("a.cs", text, &names);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].start, at(0, 1));
        assert_eq!(uses[0].end, at(0, 12));
        assert_eq!(
            attribute_spelling(text, &uses[0]).as_deref(),
            Some("TesteRápido")
        );
    }

    #[test]
    fn the_same_test_name_in_two_projects_is_one_test_in_each() {
        // SYNTHETIC: two test projects that both declare `Shared.SmokeTests.Starts`.
        let symbols = |start_line: u32| {
            vec![SourceSymbol {
                name: "Shared".to_string(),
                kind: SourceSymbolKind::Namespace,
                start: at(0, 0),
                end: at(start_line + 10, 0),
                selection_start: at(0, 10),
                children: vec![SourceSymbol {
                    name: "SmokeTests".to_string(),
                    kind: SourceSymbolKind::Type,
                    start: at(1, 0),
                    end: at(start_line + 9, 0),
                    selection_start: at(1, 13),
                    children: vec![SourceSymbol {
                        name: "Starts() : void".to_string(),
                        kind: SourceSymbolKind::Method,
                        start: at(start_line, 4),
                        end: at(start_line + 2, 5),
                        selection_start: at(start_line + 1, 16),
                        children: Vec::new(),
                    }],
                }],
            }]
        };
        let file = |start_line: u32| SourceFile {
            symbols: symbols(start_line),
            text: None,
        };
        let files = HashMap::from([
            ("/root/A.Tests/Smoke.cs".to_string(), file(3)),
            ("/root/B.Tests/Smoke.cs".to_string(), file(3)),
        ]);
        let uses: Vec<AttributeUse> = files
            .keys()
            .map(|path| AttributeUse {
                path: path.clone(),
                start: at(3, 5),
                end: at(3, 9),
            })
            .collect();
        let together = source_tests(&uses, &files);
        assert_eq!(together.tests.len(), 1, "one name over the whole solution");

        let per_project = source_tests_per_project(
            &uses,
            &files,
            "/root",
            &["A.Tests/A.Tests.csproj", "B.Tests/B.Tests.csproj"],
        );
        assert_eq!(per_project.tests.len(), 2);
        let assigned = assign_to_projects(
            &per_project.tests,
            "/root",
            &["A.Tests/A.Tests.csproj", "B.Tests/B.Tests.csproj"],
        );
        assert_eq!(assigned["A.Tests/A.Tests.csproj"].len(), 1);
        assert_eq!(assigned["B.Tests/B.Tests.csproj"].len(), 1);
    }

    #[test]
    fn assign_to_projects_compares_whole_path_segments() {
        // SYNTHETIC: `/root2` is not below `/root`.
        let tests = vec![
            source_test("Ns.C.A", "/root/P/A.cs", 1),
            source_test("Ns.C.B", "/root2/P/B.cs", 1),
        ];
        let assigned = assign_to_projects(&tests, "/root/", &["P/P.csproj"]);
        assert_eq!(assigned["P/P.csproj"].len(), 1);
    }

    #[test]
    fn display_names_with_parentheses_or_dots_merge_into_one_row() {
        // The listing is REAL (`dotnet test --list-tests` of a synthetic project that declares
        // these DisplayName shapes, fixtures/r4/displaynames.list-tests.stdout.txt); the source tests
        // are what discovery gives for it (SYNTHETIC, written from that project's source).
        let source = vec![
            test_with_display_name(
                "Probe.Tests.DisplayNameTests.Adds_Positive",
                "Adds (positive)",
                8,
            ),
            test_with_display_name(
                "Probe.Tests.DisplayNameTests.Divides",
                "Divides (by two)",
                14,
            ),
            test_with_display_name(
                "Probe.Tests.DisplayNameTests.Dotted_One",
                "Pricing.Discount.Applies",
                17,
            ),
            test_with_display_name(
                "Probe.Tests.DisplayNameTests.Dotted_Two",
                "Pricing.Discount.Rejects",
                20,
            ),
            source_test("Probe.Tests.DisplayNameTests.Plain", "a.cs", 23),
            source_test("Probe.Tests.DisplayNameTests.Plain_Two", "a.cs", 26),
        ];
        let listed = listing(include_str!(
            "../fixtures/r4/displaynames.list-tests.stdout.txt"
        ));
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(
            rows(&merged),
            vec![
                ("Adds (positive)".to_string(), TestOrigin::Both),
                ("Divides (by two)(value: 4)".to_string(), TestOrigin::Both),
                ("Divides (by two)(value: 6)".to_string(), TestOrigin::Both),
                ("Pricing.Discount.Applies".to_string(), TestOrigin::Both),
                ("Pricing.Discount.Rejects".to_string(), TestOrigin::Both),
                (
                    "Probe.Tests.DisplayNameTests.Plain".to_string(),
                    TestOrigin::Both
                ),
                (
                    "Probe.Tests.DisplayNameTests.Plain_Two".to_string(),
                    TestOrigin::Both
                ),
            ]
        );
        let adds = &merged[0].test;
        assert_eq!(adds.method, "Adds_Positive");
        assert_eq!(adds.arguments, None, "the parenthesis is part of the name");
        let divides = &merged[1].test;
        assert_eq!(divides.method, "Divides");
        assert_eq!(divides.arguments.as_deref(), Some("value: 4"));
        assert_eq!(merged[3].test.method, "Dotted_One");
    }

    #[test]
    fn a_test_inherited_from_a_base_class_leaves_no_phantom_row() {
        // SYNTHETIC: `Common` is declared in `Base` and VSTest lists it once per derived class.
        let source = vec![
            SourceTest {
                in_abstract_class: true,
                ..source_test("Ns.Base.Common", "a.cs", 3)
            },
            source_test("Ns.DerivedA.Own", "a.cs", 9),
        ];
        let listed = listing(
            "The following Tests are available:\n    Ns.DerivedA.Common\n    Ns.DerivedB.Common\n    Ns.DerivedA.Own\n",
        );
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(
            rows(&merged),
            vec![
                ("Ns.DerivedA.Common".to_string(), TestOrigin::Listed),
                ("Ns.DerivedB.Common".to_string(), TestOrigin::Listed),
                ("Ns.DerivedA.Own".to_string(), TestOrigin::Both),
            ]
        );
    }

    #[test]
    fn a_source_test_that_is_not_inherited_is_still_marked_not_built() {
        // SYNTHETIC: no listed row of another class carries the name `Fresh`.
        let source = vec![
            SourceTest {
                in_abstract_class: true,
                ..source_test("Ns.Base.Common", "a.cs", 3)
            },
            SourceTest {
                in_abstract_class: true,
                ..source_test("Ns.Base.Fresh", "a.cs", 6)
            },
        ];
        let listed = listing("The following Tests are available:\n    Ns.DerivedA.Common\n");
        let merged = merge_tests(&source, Some(&listed));
        assert_eq!(
            rows(&merged),
            vec![
                ("Ns.DerivedA.Common".to_string(), TestOrigin::Listed),
                ("Ns.Base.Fresh".to_string(), TestOrigin::SourceNotBuilt),
            ]
        );
    }

    #[test]
    fn a_renamed_class_with_a_stale_listing_shows_its_tests_as_not_built() {
        // REAL listing of a project built before `OrderTests` became `PurchaseOrderTests`
        // (fixtures/r4/stale.list-tests.stdout.txt); SYNTHETIC source tests of the renamed class.
        let listed = listing(include_str!("../fixtures/r4/stale.list-tests.stdout.txt"));
        let source = vec![
            source_test(
                "Stale.Tests.Purchasing.PurchaseOrderTests.Creates_An_Order",
                "a.cs",
                8,
            ),
            source_test(
                "Stale.Tests.Purchasing.PurchaseOrderTests.Cancels_An_Order",
                "a.cs",
                11,
            ),
        ];

        let merged = merge_tests_after_edits(&source, Some(&listed), &[]);

        assert_eq!(
            rows(&merged),
            vec![
                (
                    "Stale.Tests.Orders.OrderTests.Creates_An_Order".to_string(),
                    TestOrigin::Listed
                ),
                (
                    "Stale.Tests.Orders.OrderTests.Cancels_An_Order".to_string(),
                    TestOrigin::Listed
                ),
                (
                    "Stale.Tests.Purchasing.PurchaseOrderTests.Creates_An_Order".to_string(),
                    TestOrigin::SourceNotBuilt
                ),
                (
                    "Stale.Tests.Purchasing.PurchaseOrderTests.Cancels_An_Order".to_string(),
                    TestOrigin::SourceNotBuilt
                ),
            ]
        );
    }

    #[test]
    fn abstract_is_read_from_the_class_declaration_outside_attributes() {
        // SYNTHETIC text and symbols: an abstract class, a class whose attribute mentions the
        // word, and a plain class.
        let text = "\
[Collection(\"abstract\")]
public class Plain
{
    [Fact]
    public void A() { }
}

public abstract class Base
{
    [Fact]
    public void B() { }
}
";
        let class =
            |name: &str, start: u32, end: u32, name_line: u32, name_character: u32| SourceSymbol {
                name: name.to_string(),
                kind: SourceSymbolKind::Type,
                start: at(start, 0),
                end: at(end, 1),
                selection_start: at(name_line, name_character),
                children: vec![method(
                    "M() : void",
                    at(end - 2, 4),
                    at(end - 1, 24),
                    at(end - 1, 16),
                )],
            };
        let files = HashMap::from([(
            "a.cs".to_string(),
            SourceFile {
                symbols: vec![class("Plain", 0, 5, 1, 13), class("Base", 7, 11, 7, 22)],
                text: Some(text.to_string()),
            },
        )]);
        let uses: Vec<AttributeUse> = [at(3, 5), at(9, 5)]
            .into_iter()
            .map(|start| AttributeUse {
                path: "a.cs".to_string(),
                start,
                end: start,
            })
            .collect();

        let found = source_tests(&uses, &files);

        assert_eq!(
            found
                .tests
                .iter()
                .map(|test| (test.fully_qualified_name.as_str(), test.in_abstract_class))
                .collect::<Vec<_>>(),
            vec![("Plain.M", false), ("Base.M", true)]
        );
    }

    #[test]
    fn a_renamed_or_deleted_test_leaves_no_row_of_the_old_listing() {
        // The listing is the REAL one of Probe.Tests (built before the edits). `Plain` was renamed
        // to `Renamed` and `Plain_Two` was deleted: SYNTHETIC source tests and removed tests.
        let listed = listing(include_str!(
            "../fixtures/r4/displaynames.list-tests.stdout.txt"
        ));
        let source = vec![source_test(
            "Probe.Tests.DisplayNameTests.Renamed",
            "a.cs",
            23,
        )];
        let removed = vec![
            source_test("Probe.Tests.DisplayNameTests.Plain", "a.cs", 23),
            source_test("Probe.Tests.DisplayNameTests.Plain_Two", "a.cs", 26),
        ];

        let without_the_edits = merge_tests(&source, Some(&listed));
        assert!(
            rows(&without_the_edits)
                .iter()
                .any(|(name, origin)| name.ends_with(".Plain") && *origin == TestOrigin::Listed),
            "without the removed tests the old rows stay: {:?}",
            rows(&without_the_edits)
        );

        let merged = merge_tests_after_edits(&source, Some(&listed), &removed);
        let names: Vec<String> = rows(&merged).into_iter().map(|(name, _)| name).collect();
        assert!(
            !names.iter().any(|name| name.ends_with(".Plain")),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|name| name.ends_with(".Plain_Two")),
            "{names:?}"
        );
        assert!(names.contains(&"Probe.Tests.DisplayNameTests.Renamed".to_string()));
        assert!(names.contains(&"Pricing.Discount.Applies".to_string()));
        assert_eq!(
            merged
                .iter()
                .find(|row| row.test.display_name.ends_with(".Renamed"))
                .map(|row| row.origin),
            Some(TestOrigin::SourceNotBuilt)
        );
    }

    #[test]
    fn a_removed_test_that_is_back_in_source_shows_again() {
        // SYNTHETIC: the user undid the rename; the assembly still has the old name.
        let listed = listing("The following Tests are available:\n    Ns.C.Old\n");
        let source = vec![source_test("Ns.C.Old", "a.cs", 1)];
        let removed = vec![source_test("Ns.C.Old", "a.cs", 1)];
        let merged = merge_tests_after_edits(&source, Some(&listed), &removed);
        assert_eq!(
            rows(&merged),
            vec![("Ns.C.Old".to_string(), TestOrigin::Both)]
        );
    }
}
