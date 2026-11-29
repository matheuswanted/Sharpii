//! Everything the New Project / New Solution dialog can decide without touching the disk or
//! running a process: reading the SDK template cache, grouping templates, picking the identity for
//! a language and framework, splitting the parameters for the form, building the `dotnet` argument
//! vectors and reading the text `dotnet` prints.

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json_lenient::Value;

use crate::xml::strip_bom;

/// The `Version` of the cache files this module was written against (SDK 10 and 11).
const KNOWN_CACHE_VERSION: &str = "1.0.0.7";
/// `GroupIdentity` of the `sln` template; it has no `type` or `language` tag.
const SOLUTION_GROUP_IDENTITY: &str = "ItemSolution";
const FRAMEWORK_PARAMETER: &str = "Framework";

// ---------------------------------------------------------------------------------------------
// Template cache
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateKind {
    Project,
    Item,
    /// The `sln` template (group `ItemSolution`, no tags).
    Solution,
    /// Anything else without a known `type` tag: `slnf`, `editorconfig`, `globaljson`, ...
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterKind {
    Choice,
    Bool,
    Integer,
    /// `string`, `text`, and a `DataType` that is missing (the cache omits it for `namespace`).
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterChoice {
    pub value: String,
    pub display_name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateParameter {
    /// The symbol name in `template.json`.
    pub name: String,
    /// The word after `--` on the command line: the HostData `longName`, else `name`.
    pub option_name: String,
    pub kind: ParameterKind,
    pub default_value: Option<String>,
    /// `Description`, else `Documentation`, else empty.
    pub description: String,
    pub display_name: String,
    /// In the order of the cache file.
    pub choices: Vec<ParameterChoice>,
    /// HostData `isHidden`.
    pub is_hidden: bool,
    pub is_required: bool,
    pub allow_multiple_values: bool,
    /// What a bool means when the option is given without a value (`"true"` for most flags).
    pub default_if_option_without_value: Option<String>,
}

/// One template identity, for example `Microsoft.Web.WebApi.CSharp.11.0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub identity: String,
    /// The `GroupIdentity`; the identity itself when the cache has none.
    pub group_identity: String,
    pub precedence: i64,
    pub name: String,
    pub short_names: Vec<String>,
    pub author: String,
    pub description: String,
    pub classifications: Vec<String>,
    /// The `language` tag. `None` when absent or empty (items such as `proto` have `""`).
    pub language: Option<String>,
    pub kind: TemplateKind,
    pub default_name: String,
    pub parameters: Vec<TemplateParameter>,
}

impl Template {
    /// The choices of the `Framework` parameter, empty when the template has none.
    pub fn frameworks(&self) -> impl Iterator<Item = &str> {
        self.parameters
            .iter()
            .filter(|parameter| parameter.name == FRAMEWORK_PARAMETER)
            .flat_map(|parameter| parameter.choices.iter())
            .map(|choice| choice.value.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateCatalog {
    /// The cache `Version`; empty when the file has none.
    pub version: String,
    /// `true` when `version` is not `1.0.0.7`. Such a file is still read as well as it can be:
    /// the shape has been stable, and the caller can decide to distrust the result or fall back
    /// to `parse_template_table`.
    pub unknown_version: bool,
    pub templates: Vec<Template>,
}

/// Why a cache file cannot be used. The caller falls back to `dotnet new list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateCacheError {
    NotJson(String),
    NotAnObject,
    MissingTemplateInfo,
    /// `TemplateInfo` is empty, or no entry has an identity, a name and a short name.
    NoUsableTemplates,
}

impl fmt::Display for TemplateCacheError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJson(reason) => {
                write!(formatter, "the template cache is not valid JSON: {reason}")
            }
            Self::NotAnObject => {
                formatter.write_str("the template cache top level is not an object")
            }
            Self::MissingTemplateInfo => {
                formatter.write_str("the template cache has no TemplateInfo list")
            }
            Self::NoUsableTemplates => {
                formatter.write_str("the template cache lists no usable template")
            }
        }
    }
}

impl Error for TemplateCacheError {}

/// `<DOTNET_CLI_HOME or home>/.templateengine/dotnetcli/<sdk version>/templatecache.json`.
/// An empty `dotnet_cli_home` counts as unset, as it does for the SDK.
pub fn template_cache_path(
    sdk_version: &str,
    home_directory: &Path,
    dotnet_cli_home: Option<&Path>,
) -> PathBuf {
    let base = dotnet_cli_home
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(home_directory);
    base.join(".templateengine")
        .join("dotnetcli")
        .join(sdk_version)
        .join("templatecache.json")
}

/// Reads `templatecache.json`. A UTF-8 BOM is accepted (SDK 10 writes one). Entries and
/// parameters of an unexpected shape are skipped, not fatal; fields that are missing or null get
/// empty values.
pub fn parse_template_cache(text: &str) -> Result<TemplateCatalog, TemplateCacheError> {
    let root: Value = serde_json_lenient::from_str(strip_bom(text))
        .map_err(|error| TemplateCacheError::NotJson(error.to_string()))?;
    let Value::Object(root) = root else {
        return Err(TemplateCacheError::NotAnObject);
    };
    let Some(Value::Array(entries)) = root.get("TemplateInfo") else {
        return Err(TemplateCacheError::MissingTemplateInfo);
    };
    let version = root
        .get("Version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let templates: Vec<Template> = entries.iter().filter_map(read_template).collect();
    if templates.is_empty() {
        return Err(TemplateCacheError::NoUsableTemplates);
    }
    Ok(TemplateCatalog {
        unknown_version: version != KNOWN_CACHE_VERSION,
        version,
        templates,
    })
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct RawTemplate {
    identity: Option<String>,
    group_identity: Option<String>,
    precedence: Option<i64>,
    name: Option<String>,
    short_name_list: Option<Vec<String>>,
    author: Option<String>,
    description: Option<String>,
    classifications: Option<Vec<String>>,
    tags_collection: Option<RawTags>,
    default_name: Option<String>,
    parameters: Option<Vec<Value>>,
    host_data: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTags {
    language: Option<String>,
    r#type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct RawParameter {
    name: Option<String>,
    data_type: Option<String>,
    default_value: Option<String>,
    description: Option<String>,
    documentation: Option<String>,
    display_name: Option<String>,
    choices: Option<Value>,
    precedence: Option<RawPrecedence>,
    default_if_option_without_value: Option<String>,
    allow_multiple_values: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct RawPrecedence {
    is_required: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct RawChoice {
    display_name: Option<String>,
    description: Option<String>,
}

fn read_template(entry: &Value) -> Option<Template> {
    let raw = RawTemplate::deserialize(entry).ok()?;
    let identity = raw.identity.filter(|identity| !identity.is_empty())?;
    let name = raw.name.filter(|name| !name.is_empty())?;
    let short_names: Vec<String> = raw
        .short_name_list
        .unwrap_or_default()
        .into_iter()
        .filter(|short_name| !short_name.is_empty())
        .collect();
    if short_names.is_empty() {
        return None;
    }
    let group_identity = raw
        .group_identity
        .filter(|group| !group.is_empty())
        .unwrap_or_else(|| identity.clone());
    let tags = raw.tags_collection.unwrap_or_default();
    let kind = match tags.r#type.as_deref() {
        Some("project") => TemplateKind::Project,
        Some("item") => TemplateKind::Item,
        _ if group_identity == SOLUTION_GROUP_IDENTITY => TemplateKind::Solution,
        _ => TemplateKind::Other,
    };
    let host_symbols = read_host_symbols(raw.host_data.as_deref());
    let parameters = raw
        .parameters
        .unwrap_or_default()
        .iter()
        .filter_map(|parameter| read_parameter(parameter, &host_symbols))
        .collect();
    Some(Template {
        identity,
        group_identity,
        precedence: raw.precedence.unwrap_or_default(),
        name,
        short_names,
        author: raw.author.unwrap_or_default(),
        description: raw.description.unwrap_or_default(),
        classifications: raw.classifications.unwrap_or_default(),
        language: tags.language.filter(|language| !language.is_empty()),
        kind,
        default_name: raw.default_name.unwrap_or_default(),
        parameters,
    })
}

/// What HostData says about one symbol.
struct HostSymbol {
    name: String,
    long_name: Option<String>,
    is_hidden: bool,
}

/// `HostData` is a JSON document inside a JSON string. Anything unreadable gives no symbols.
fn read_host_symbols(host_data: Option<&str>) -> Vec<HostSymbol> {
    let Some(Value::Object(host)) =
        host_data.and_then(|text| serde_json_lenient::from_str(text).ok())
    else {
        return Vec::new();
    };
    let Some(Value::Object(symbols)) = host.get("symbolInfo") else {
        return Vec::new();
    };
    symbols
        .iter()
        .filter_map(|(name, symbol)| {
            let symbol = symbol.as_object()?;
            Some(HostSymbol {
                name: name.clone(),
                long_name: symbol
                    .get("longName")
                    .and_then(Value::as_str)
                    .filter(|long_name| !long_name.is_empty())
                    .map(str::to_string),
                is_hidden: symbol
                    .get("isHidden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn read_parameter(entry: &Value, host_symbols: &[HostSymbol]) -> Option<TemplateParameter> {
    let raw = RawParameter::deserialize(entry).ok()?;
    let name = raw.name.filter(|name| !name.is_empty())?;
    let host_symbol = host_symbols.iter().find(|symbol| symbol.name == name);
    let kind = match raw.data_type.as_deref() {
        Some("choice") => ParameterKind::Choice,
        Some("bool") => ParameterKind::Bool,
        Some("integer") => ParameterKind::Integer,
        _ => ParameterKind::Text,
    };
    let choices = match &raw.choices {
        Some(Value::Object(choices)) => choices
            .iter()
            .map(|(value, choice)| {
                let choice = RawChoice::deserialize(choice).unwrap_or_default();
                ParameterChoice {
                    value: value.clone(),
                    display_name: choice.display_name.unwrap_or_default(),
                    description: choice.description.unwrap_or_default(),
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let description = raw
        .description
        .filter(|description| !description.is_empty())
        .or(raw.documentation)
        .unwrap_or_default();
    Some(TemplateParameter {
        option_name: host_symbol
            .and_then(|symbol| symbol.long_name.clone())
            .unwrap_or_else(|| name.clone()),
        is_hidden: host_symbol.is_some_and(|symbol| symbol.is_hidden),
        name,
        kind,
        default_value: raw.default_value,
        description,
        display_name: raw.display_name.unwrap_or_default(),
        choices,
        is_required: raw
            .precedence
            .and_then(|precedence| precedence.is_required)
            .unwrap_or(false),
        allow_multiple_values: raw.allow_multiple_values.unwrap_or(false),
        default_if_option_without_value: raw.default_if_option_without_value,
    })
}

// ---------------------------------------------------------------------------------------------
// Groups
// ---------------------------------------------------------------------------------------------

/// One row of the dialog's template list: every identity with the same `GroupIdentity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateGroup {
    pub group_identity: String,
    /// From the identity with the highest precedence, as are the fields below up to `kind`.
    pub name: String,
    pub short_names: Vec<String>,
    pub description: String,
    pub author: String,
    pub classifications: Vec<String>,
    pub kind: TemplateKind,
    /// C#, F#, VB first, then the rest alphabetically. Empty for templates without a language.
    pub languages: Vec<String>,
    pub default_language: Option<String>,
    /// Union of the `Framework` choices, newest identity first. Empty when the group has none.
    pub frameworks: Vec<String>,
}

impl TemplateGroup {
    pub fn short_name(&self) -> &str {
        self.short_names.first().map_or("", String::as_str)
    }
}

/// One entry per group, sorted by name (case-insensitive).
pub fn group_templates(templates: &[Template]) -> Vec<TemplateGroup> {
    let mut group_identities: Vec<&str> = Vec::new();
    for template in templates {
        if !group_identities.contains(&template.group_identity.as_str()) {
            group_identities.push(&template.group_identity);
        }
    }
    let mut groups: Vec<TemplateGroup> = group_identities
        .into_iter()
        .filter_map(|group_identity| {
            let mut members: Vec<&Template> = templates
                .iter()
                .filter(|template| template.group_identity == group_identity)
                .collect();
            // Stable: equal precedence keeps file order.
            members.sort_by_key(|template| std::cmp::Reverse(template.precedence));
            let best = *members.first()?;
            let mut languages: Vec<String> = Vec::new();
            let mut frameworks: Vec<String> = Vec::new();
            for member in &members {
                if let Some(language) = &member.language
                    && !languages.contains(language)
                {
                    languages.push(language.clone());
                }
                for framework in member.frameworks() {
                    if !frameworks.iter().any(|known| known == framework) {
                        frameworks.push(framework.to_string());
                    }
                }
            }
            sort_languages(&mut languages);
            Some(TemplateGroup {
                group_identity: group_identity.to_string(),
                name: best.name.clone(),
                short_names: best.short_names.clone(),
                description: best.description.clone(),
                author: best.author.clone(),
                classifications: best.classifications.clone(),
                kind: best.kind,
                default_language: preferred_language(&languages),
                languages,
                frameworks,
            })
        })
        .collect();
    groups.sort_by_key(|group| group.name.to_lowercase());
    groups
}

/// C#, F#, VB first, then the rest alphabetically.
pub fn sort_languages(languages: &mut [String]) {
    languages.sort_by_key(|language| {
        let rank = match language.as_str() {
            "C#" => 0,
            "F#" => 1,
            "VB" => 2,
            _ => 3,
        };
        (rank, language.clone())
    });
}

fn preferred_language(sorted_languages: &[String]) -> Option<String> {
    sorted_languages.first().cloned()
}

/// The identity that `dotnet new` would run for this choice: same group, language matches, the
/// `Framework` choices contain the framework, highest precedence wins (file order on a tie).
/// `None` for `language` or `framework` accepts any. A template without a language (items such
/// as `proto`) or without a `Framework` parameter (`sln`) matches whatever is asked.
pub fn pick_template<'a>(
    templates: &'a [Template],
    group: &TemplateGroup,
    language: Option<&str>,
    framework: Option<&str>,
) -> Option<&'a Template> {
    let mut best: Option<&Template> = None;
    for template in templates {
        let language_matches = match (language, template.language.as_deref()) {
            (Some(wanted), Some(actual)) => wanted == actual,
            _ => true,
        };
        let framework_matches = match framework {
            Some(wanted) => {
                template.frameworks().next().is_none()
                    || template.frameworks().any(|choice| choice == wanted)
            }
            None => true,
        };
        if template.group_identity == group.group_identity
            && language_matches
            && framework_matches
            && best.is_none_or(|current| template.precedence > current.precedence)
        {
            best = Some(template);
        }
    }
    best
}

/// The `sln` template. Its `Format` parameter is a choice of `sln` and `slnx`, default `slnx`.
pub fn solution_template(templates: &[Template]) -> Option<&Template> {
    templates.iter().find(|template| {
        template.kind == TemplateKind::Solution
            && template
                .short_names
                .iter()
                .any(|short_name| short_name == "sln")
    })
}

// ---------------------------------------------------------------------------------------------
// Categories
// ---------------------------------------------------------------------------------------------

/// What the left pane of the dialog lists. The order of `ALL` is the order on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TemplateCategory {
    Console,
    ClassLibrary,
    Web,
    AiExtensions,
    Services,
    UnitTest,
    Aspire,
    Desktop,
    /// Every group that no rule matches, so that no template is unreachable.
    Other,
}

impl TemplateCategory {
    pub const ALL: [Self; 9] = [
        Self::Console,
        Self::ClassLibrary,
        Self::Web,
        Self::AiExtensions,
        Self::Services,
        Self::UnitTest,
        Self::Aspire,
        Self::Desktop,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Console => "Console",
            Self::ClassLibrary => "Class Library",
            Self::Web => "Web",
            Self::AiExtensions => "AI Extensions",
            Self::Services => "Services",
            Self::UnitTest => "Unit Test",
            Self::Aspire => "Aspire",
            Self::Desktop => "Desktop",
            Self::Other => "Other templates",
        }
    }

    /// The header the category is listed under.
    pub fn section(self) -> &'static str {
        match self {
            Self::Console
            | Self::ClassLibrary
            | Self::Web
            | Self::AiExtensions
            | Self::Services
            | Self::UnitTest => ".NET",
            Self::Aspire | Self::Desktop | Self::Other => "Other",
        }
    }
}

enum CategoryRule {
    /// One of the classifications equals this, ignoring case.
    Classification(&'static str),
    /// One of the short names equals this.
    ShortName(&'static str),
}

/// Checked in order, the first match wins. The order matters: Aspire test projects are Aspire, not
/// Unit Test; a Razor class library carries both `Web` and `Library` and is Web; the Worker
/// Service carries `Web` too and is told apart by its short name.
const CATEGORY_RULES: [(CategoryRule, TemplateCategory); 10] = [
    (
        CategoryRule::Classification(".NET Aspire"),
        TemplateCategory::Aspire,
    ),
    (
        CategoryRule::Classification("Test"),
        TemplateCategory::UnitTest,
    ),
    (
        CategoryRule::Classification("AI"),
        TemplateCategory::AiExtensions,
    ),
    (
        CategoryRule::ShortName("worker"),
        TemplateCategory::Services,
    ),
    (
        CategoryRule::Classification("WPF"),
        TemplateCategory::Desktop,
    ),
    (
        CategoryRule::Classification("WinForms"),
        TemplateCategory::Desktop,
    ),
    (CategoryRule::Classification("Web"), TemplateCategory::Web),
    (
        CategoryRule::Classification("Blazor"),
        TemplateCategory::Web,
    ),
    (
        CategoryRule::Classification("Library"),
        TemplateCategory::ClassLibrary,
    ),
    (
        CategoryRule::Classification("Console"),
        TemplateCategory::Console,
    ),
];

pub fn template_category(group: &TemplateGroup) -> TemplateCategory {
    CATEGORY_RULES
        .iter()
        .find(|(rule, _)| match rule {
            CategoryRule::Classification(wanted) => group
                .classifications
                .iter()
                .any(|classification| classification.eq_ignore_ascii_case(wanted)),
            CategoryRule::ShortName(wanted) => group
                .short_names
                .iter()
                .any(|short_name| short_name == wanted),
        })
        .map_or(TemplateCategory::Other, |(_, category)| *category)
}

// ---------------------------------------------------------------------------------------------
// Form parameters
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterForm {
    pub shown: Vec<TemplateParameter>,
    pub advanced: Vec<TemplateParameter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Excluded,
    Shown,
    Advanced,
}

/// Symbols the dialog has its own control for (compared ignoring case): the project name, the
/// language and framework pickers, the `type` tag symbol, and the restore checkbox
/// (`skipRestore` is `--no-restore`).
const DIALOG_PARAMETERS: [&str; 5] = [
    "name",
    "language",
    "type",
    FRAMEWORK_PARAMETER,
    "skipRestore",
];

/// The one place that decides where a parameter goes. Hidden parameters and the dialog's own
/// symbols are dropped; bool and choice parameters that have a description are shown; the rest
/// is advanced.
fn placement(parameter: &TemplateParameter) -> Placement {
    if parameter.is_hidden
        || DIALOG_PARAMETERS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&parameter.name))
    {
        Placement::Excluded
    } else if matches!(parameter.kind, ParameterKind::Bool | ParameterKind::Choice)
        && !parameter.description.is_empty()
    {
        Placement::Shown
    } else {
        Placement::Advanced
    }
}

pub fn split_parameters(template: &Template) -> ParameterForm {
    let mut form = ParameterForm {
        shown: Vec::new(),
        advanced: Vec::new(),
    };
    for parameter in &template.parameters {
        match placement(parameter) {
            Placement::Excluded => {}
            Placement::Shown => form.shown.push(parameter.clone()),
            Placement::Advanced => form.advanced.push(parameter.clone()),
        }
    }
    form
}

// ---------------------------------------------------------------------------------------------
// Command lines
// ---------------------------------------------------------------------------------------------

/// Inputs of `dotnet new <template>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewArguments<'a> {
    pub short_name: &'a str,
    pub name: Option<&'a str>,
    pub output: Option<&'a str>,
    pub language: Option<&'a str>,
    pub framework: Option<&'a str>,
    /// Each parameter with the value the user chose. Only values that differ from the default
    /// are passed.
    pub parameters: Vec<(&'a TemplateParameter, &'a str)>,
    pub no_restore: bool,
    pub dry_run: bool,
    pub force: bool,
}

/// The arguments after `dotnet`. `--allow-scripts` is never produced, not even for a parameter
/// that claims that option name.
pub fn new_arguments(arguments: &NewArguments<'_>) -> Vec<String> {
    let mut result = vec!["new".to_string(), arguments.short_name.to_string()];
    for (flag, value) in [
        ("-n", arguments.name),
        ("-o", arguments.output),
        ("-lang", arguments.language),
        ("-f", arguments.framework),
    ] {
        if let Some(value) = value {
            result.push(flag.to_string());
            result.push(value.to_string());
        }
    }
    for (parameter, value) in &arguments.parameters {
        if parameter.option_name == "allow-scripts" || !differs_from_default(parameter, value) {
            continue;
        }
        result.push(format!("--{}", parameter.option_name));
        result.push(if parameter.kind == ParameterKind::Bool {
            value.to_ascii_lowercase()
        } else {
            value.to_string()
        });
    }
    for (enabled, flag) in [
        (arguments.no_restore, "--no-restore"),
        (arguments.dry_run, "--dry-run"),
        (arguments.force, "--force"),
    ] {
        if enabled {
            result.push(flag.to_string());
        }
    }
    result
}

/// An empty value is never passed. A bool is compared ignoring case.
fn differs_from_default(parameter: &TemplateParameter, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    match &parameter.default_value {
        None => true,
        Some(default) if parameter.kind == ParameterKind::Bool => {
            !default.eq_ignore_ascii_case(value)
        }
        Some(default) => default != value,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolutionFormat {
    Slnx,
    Sln,
}

impl SolutionFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slnx => "slnx",
            Self::Sln => "sln",
        }
    }
}

/// `dotnet new sln -n <name> --format <format> -o <directory>`.
pub fn new_solution_arguments(name: &str, format: SolutionFormat, directory: &str) -> Vec<String> {
    [
        "new",
        "sln",
        "-n",
        name,
        "--format",
        format.as_str(),
        "-o",
        directory,
    ]
    .map(str::to_string)
    .to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolutionPlacement<'a> {
    /// No flag: the SDK mirrors the directory layout as solution folders.
    Default,
    InRoot,
    /// A solution folder path such as `src/libs`. An empty path means `Default`.
    Folder(&'a str),
}

/// `dotnet sln <solution> add <project> [--solution-folder <folder> | --in-root]`.
pub fn sln_add_arguments(
    solution: &str,
    project: &str,
    placement: SolutionPlacement<'_>,
) -> Vec<String> {
    let mut result: Vec<String> = ["sln", solution, "add", project]
        .map(str::to_string)
        .to_vec();
    match placement {
        SolutionPlacement::InRoot => result.push("--in-root".to_string()),
        SolutionPlacement::Folder(folder) if !folder.is_empty() => {
            result.push("--solution-folder".to_string());
            result.push(folder.to_string());
        }
        SolutionPlacement::Folder(_) | SolutionPlacement::Default => {}
    }
    result
}

/// `dotnet sln <solution> remove <project>`.
pub fn sln_remove_arguments(solution: &str, project: &str) -> Vec<String> {
    ["sln", solution, "remove", project]
        .map(str::to_string)
        .to_vec()
}

// ---------------------------------------------------------------------------------------------
// Output parsers
// ---------------------------------------------------------------------------------------------

/// The paths of the `Create: <path>` lines of `dotnet new --dry-run`, in output order. Paths are
/// relative to the output directory.
pub fn parse_dry_run_created_paths(output: &str) -> Vec<String> {
    dry_run_paths(output, |line| line.strip_prefix("Create:"))
}

/// The paths of the `Overwrite   <path>` lines that `dotnet new --dry-run` prints (and exits
/// with 73) when the template would replace existing files.
pub fn parse_dry_run_conflicts(output: &str) -> Vec<String> {
    dry_run_paths(output, |line| line.strip_prefix("Overwrite"))
}

fn dry_run_paths(output: &str, strip_label: impl Fn(&str) -> Option<&str>) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| strip_label(line.trim()))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SolutionAddOutcome {
    Added,
    /// Exit code 0 with "already contains project".
    AlreadyPresent,
    /// "Could not find project or directory".
    NotFound,
    /// Anything else, with the trimmed output. A localized SDK prints other words and lands here;
    /// run `dotnet` with `DOTNET_CLI_UI_LANGUAGE=en` to avoid that.
    OtherFailure(String),
}

/// Classifies `dotnet sln add`. `exit_code` and `output` (stdout and stderr together).
pub fn classify_sln_add(exit_code: i32, output: &str) -> SolutionAddOutcome {
    let lowered = output.to_lowercase();
    if lowered.contains("could not find project or directory") {
        SolutionAddOutcome::NotFound
    } else if exit_code == 0 && lowered.contains("already contains project") {
        SolutionAddOutcome::AlreadyPresent
    } else if exit_code == 0 && lowered.contains("added to the solution") {
        SolutionAddOutcome::Added
    } else {
        SolutionAddOutcome::OtherFailure(output.trim().to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SolutionRemoveOutcome {
    Removed,
    /// Exit code 0 with "could not be found in the solution": the solution file is unchanged.
    NotInSolution,
    /// Anything else, with the trimmed output.
    OtherFailure(String),
}

/// Classifies `dotnet sln remove`. `exit_code` and `output` (stdout and stderr together).
pub fn classify_sln_remove(exit_code: i32, output: &str) -> SolutionRemoveOutcome {
    let lowered = output.to_lowercase();
    if exit_code == 0 && lowered.contains("could not be found in the solution") {
        SolutionRemoveOutcome::NotInSolution
    } else if exit_code == 0 && lowered.contains("removed from the solution") {
        SolutionRemoveOutcome::Removed
    } else {
        SolutionRemoveOutcome::OtherFailure(output.trim().to_string())
    }
}

/// Reads the fixed-width table of `dotnet new list --columns-all` into groups without
/// parameters, descriptions or frameworks. Columns are found from the header and the dashed
/// line under it. The CLI shortens long names with `...` and the table has no description.
/// Warning lines and anything that does not fit the columns are skipped. No table gives an empty
/// list.
pub fn parse_template_table(output: &str) -> Vec<TemplateGroup> {
    let lines: Vec<&str> = output.lines().collect();
    let Some(rule_index) = lines
        .iter()
        .position(|line| is_table_rule(line))
        .filter(|index| *index > 0)
    else {
        return Vec::new();
    };
    let columns = table_columns(lines[rule_index - 1], lines[rule_index]);
    let (Some(name_column), Some(short_name_column)) = (
        columns.column("template name"),
        columns.column("short name"),
    ) else {
        return Vec::new();
    };
    lines[rule_index + 1..]
        .iter()
        .filter(|line| !line.trim_start().to_lowercase().starts_with("warning"))
        .filter_map(|line| {
            let cells = columns.cells(line)?;
            let name = cells[name_column].trim();
            let short_names: Vec<String> = cells[short_name_column]
                .split(',')
                .map(str::trim)
                .filter(|short_name| !short_name.is_empty())
                .map(str::to_string)
                .collect();
            if name.is_empty() || short_names.is_empty() {
                return None;
            }
            let cell = |label: &str| {
                columns
                    .column(label)
                    .map_or("", |index| cells[index].trim())
            };
            let mut languages = Vec::new();
            let mut bracketed = None;
            for language in cell("language")
                .split(',')
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                let language = language.trim_start_matches('[').trim_end_matches(']');
                if cell("language").contains(&format!("[{language}]")) {
                    bracketed = Some(language.to_string());
                }
                languages.push(language.to_string());
            }
            sort_languages(&mut languages);
            let kind = match cell("type") {
                "project" => TemplateKind::Project,
                "item" => TemplateKind::Item,
                _ if short_names.iter().any(|short_name| short_name == "sln") => {
                    TemplateKind::Solution
                }
                _ => TemplateKind::Other,
            };
            Some(TemplateGroup {
                group_identity: short_names[0].clone(),
                name: name.to_string(),
                description: String::new(),
                author: cell("author").to_string(),
                classifications: cell("tags")
                    .split('/')
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_string)
                    .collect(),
                kind,
                default_language: bracketed.or_else(|| preferred_language(&languages)),
                languages,
                frameworks: Vec::new(),
                short_names,
            })
        })
        .collect()
}

struct TableColumns {
    /// Lowercased header text and the character range of each column.
    columns: Vec<(String, usize, usize)>,
}

impl TableColumns {
    fn column(&self, label: &str) -> Option<usize> {
        self.columns.iter().position(|(name, _, _)| name == label)
    }

    /// The cell texts of a row, or `None` when the gaps between columns are not blank, which
    /// means the line is not a table row.
    fn cells(&self, line: &str) -> Option<Vec<String>> {
        let characters: Vec<char> = line.chars().collect();
        let slice = |start: usize, end: usize| -> String {
            characters
                .get(start..end.min(characters.len()))
                .unwrap_or_default()
                .iter()
                .collect()
        };
        for pair in self.columns.windows(2) {
            if !slice(pair[0].2, pair[1].1).trim().is_empty() {
                return None;
            }
        }
        Some(
            self.columns
                .iter()
                .map(|(_, start, end)| slice(*start, *end))
                .collect(),
        )
    }
}

fn is_table_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains("--")
        && trimmed
            .chars()
            .all(|character| character == '-' || character == ' ')
}

fn table_columns(header: &str, rule: &str) -> TableColumns {
    let header: Vec<char> = header.chars().collect();
    let mut columns = Vec::new();
    let mut start = None;
    // A trailing sentinel closes the last run of dashes.
    for (index, character) in rule.chars().chain(std::iter::once(' ')).enumerate() {
        match (character == '-', start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                let label: String = header
                    .get(begin..index.min(header.len()))
                    .unwrap_or_default()
                    .iter()
                    .collect();
                columns.push((label.trim().to_lowercase(), begin, index));
                start = None;
            }
            _ => {}
        }
    }
    TableColumns { columns }
}

// ---------------------------------------------------------------------------------------------
// Labels and paths shown in the dialog
// ---------------------------------------------------------------------------------------------

/// The label of a template option: the display name with its access-key underscore removed (a
/// doubled `__` stays one underscore), else the CLI option name turned into words.
pub fn parameter_label(parameter: &TemplateParameter) -> String {
    let display_name = remove_access_key(parameter.display_name.trim());
    if !display_name.is_empty() {
        return display_name;
    }
    let words = option_words(&parameter.option_name);
    if words.is_empty() {
        option_words(&parameter.name)
    } else {
        words
    }
}

fn remove_access_key(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '_' {
            if characters.peek() == Some(&'_') {
                characters.next();
                result.push('_');
            }
        } else {
            result.push(character);
        }
    }
    result
}

/// `use-controllers` -> `Use controllers`, `NoHttps` -> `No HTTPS`, `auth` -> `Auth`. Whole words
/// in `ACRONYMS` keep their own casing.
fn option_words(name: &str) -> String {
    let characters: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for (index, character) in characters.iter().enumerate() {
        if matches!(character, '-' | '_' | ' ' | '.') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous = index.checked_sub(1).and_then(|index| characters.get(index));
        let next = characters.get(index + 1);
        let starts_word = character.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_uppercase() && next.is_some_and(|next| next.is_lowercase()))
            });
        if starts_word && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(*character);
    }
    if !current.is_empty() {
        words.push(current);
    }
    let words: Vec<String> = words
        .iter()
        .map(|word| {
            let lower = word.to_lowercase();
            match ACRONYMS.iter().find(|(spelled, _)| *spelled == lower) {
                Some((_, acronym)) => (*acronym).to_string(),
                None => lower,
            }
        })
        .collect();
    let mut result = words.join(" ");
    if let Some(first) = result.chars().next()
        && !words
            .first()
            .is_some_and(|word| ACRONYMS.iter().any(|(_, acronym)| acronym == word))
    {
        let upper: String = first.to_uppercase().collect();
        result.replace_range(..first.len_utf8(), &upper);
    }
    result
}

/// Words of an option name that keep their own casing in a label, by lowercase spelling.
const ACRONYMS: [(&str, &str); 16] = [
    ("https", "HTTPS"),
    ("http", "HTTP"),
    ("openapi", "OpenAPI"),
    ("db", "DB"),
    ("aad", "AAD"),
    ("b2c", "B2C"),
    ("aot", "AOT"),
    ("api", "API"),
    ("url", "URL"),
    ("id", "ID"),
    ("tls", "TLS"),
    ("cli", "CLI"),
    ("sdk", "SDK"),
    ("mvc", "MVC"),
    ("pwa", "PWA"),
    ("grpc", "gRPC"),
];

/// `path` as the command takes it: relative to the directory it runs in when inside it (`.` for
/// the directory itself), absolute otherwise.
pub fn command_path(path: &Path, working_directory: &Path) -> String {
    match path.strip_prefix(working_directory) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// `path` for a message: relative to `base` when inside it, `~/...` when under `home`, absolute
/// otherwise.
pub fn display_path(path: &Path, base: Option<&Path>, home: &Path) -> String {
    if let Some(base) = base
        && let Ok(relative) = path.strip_prefix(base)
    {
        return if relative.as_os_str().is_empty() {
            ".".to_string()
        } else {
            relative.to_string_lossy().into_owned()
        };
    }
    match path.strip_prefix(home) {
        Ok(relative) if relative.as_os_str().is_empty() => "~".to_string(),
        Ok(relative) => format!("~/{}", relative.to_string_lossy()),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// The extension of the project file a template of `language` writes.
pub fn project_file_extension(language: Option<&str>) -> &'static str {
    match language {
        Some("F#") => "fsproj",
        Some("VB") => "vbproj",
        _ => "csproj",
    }
}

/// `dotnet new gitignore`: the SDK template that writes `.gitignore` in the working directory.
pub fn new_gitignore_arguments() -> Vec<String> {
    ["new", "gitignore"].map(str::to_string).to_vec()
}

/// `dotnet restore <project>`.
pub fn restore_arguments(project: &str) -> Vec<String> {
    ["restore", project].map(str::to_string).to_vec()
}

// ---------------------------------------------------------------------------------------------
// Name validation
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    PathSeparator,
    EdgeSpaceOrDot,
    InvalidCharacter(char),
}

impl fmt::Display for NameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("The name cannot be empty."),
            Self::PathSeparator => formatter.write_str("The name cannot contain / or \\."),
            Self::EdgeSpaceOrDot => {
                formatter.write_str("The name cannot start or end with a space or a dot.")
            }
            Self::InvalidCharacter(character) => {
                write!(formatter, "The name cannot contain {character:?}.")
            }
        }
    }
}

impl Error for NameError {}

/// Checks a project or solution name: not empty, no path separators, no leading or trailing
/// space or dot, and only characters a file name can hold on macOS, Linux and Windows.
pub fn validate_name(name: &str) -> Result<(), NameError> {
    if name.trim().is_empty() {
        return Err(NameError::Empty);
    }
    if name.contains(['/', '\\']) {
        return Err(NameError::PathSeparator);
    }
    if let Some(character) = name
        .chars()
        .find(|character| character.is_control() || "<>:\"|?*".contains(*character))
    {
        return Err(NameError::InvalidCharacter(character));
    }
    if name.starts_with([' ', '.']) || name.ends_with([' ', '.']) {
        return Err(NameError::EdgeSpaceOrDot);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    // source: excerpt of /Users/matheussantos/.templateengine/dotnetcli/11.0.100/templatecache.json
    // (SDK 11.0.100, Version 1.0.0.7, 171 templates; 13 kept whole: webapi C# 11.0 and 9.0, webapi
    // F# 11.0, classlib C# and F# for 10.0 and 11.0, xunit C# 11.0, sln, class C# and VB, proto,
    // editorconfig; MountPointsInfo dropped)
    const CACHE: &str = include_str!("fixtures_templates/templatecache_excerpt.json");
    // source: `dotnet new list --columns-all` run with SDK 11.0.100 in an empty directory on
    // 2026-11-28 (49 templates)
    const LIST_TABLE: &str = include_str!("fixtures_templates/dotnet_new_list_columns_all.txt");
    // source: `dotnet new webapi -n Demo.Api -o Demo.Api --dry-run -lang C#` in an empty directory
    const DRY_RUN_WEBAPI: &str = include_str!("fixtures_templates/dry_run_webapi.txt");
    // source: `dotnet new classlib -n Lib -o Lib --dry-run` where Lib/ already holds the template
    // output (exit code 73)
    const DRY_RUN_CONFLICT: &str = include_str!("fixtures_templates/dry_run_conflict.txt");
    // source: `dotnet sln Demo.slnx add Lib/Lib.csproj`, first run (exit 0)
    const SLN_ADDED: &str = include_str!("fixtures_templates/sln_add_added.txt");
    // source: the same command run a second time (exit 0)
    const SLN_ALREADY: &str = include_str!("fixtures_templates/sln_add_already.txt");
    // source: `dotnet sln Demo.slnx add Nope/Nope.csproj` (exit 1)
    const SLN_NOT_FOUND: &str = include_str!("fixtures_templates/sln_add_notfound.txt");
    // source: `dotnet sln Demo.slnx remove Lib/Lib.csproj` after the add above (exit 0), DOTNET_CLI_UI_LANGUAGE=en
    const SLN_REMOVED: &str = include_str!("fixtures_templates/sln_remove_removed.txt");
    // source: the same command run a second time, and `remove Nope/Nope.csproj` (exit 0 both)
    const SLN_REMOVE_MISSING: &str = include_str!("fixtures_templates/sln_remove_missing.txt");

    fn catalog() -> TemplateCatalog {
        parse_template_cache(CACHE).expect("the fixture parses")
    }

    fn template<'a>(catalog: &'a TemplateCatalog, identity: &str) -> &'a Template {
        catalog
            .templates
            .iter()
            .find(|template| template.identity == identity)
            .expect("identity is in the fixture")
    }

    fn group<'a>(groups: &'a [TemplateGroup], group_identity: &str) -> &'a TemplateGroup {
        groups
            .iter()
            .find(|group| group.group_identity == group_identity)
            .expect("group is in the fixture")
    }

    fn parameter<'a>(template: &'a Template, name: &str) -> &'a TemplateParameter {
        template
            .parameters
            .iter()
            .find(|parameter| parameter.name == name)
            .expect("parameter is in the fixture")
    }

    fn names(parameters: &[TemplateParameter]) -> Vec<&str> {
        parameters
            .iter()
            .map(|parameter| parameter.name.as_str())
            .collect()
    }

    fn synthetic_cache(templates: &str) -> String {
        format!(r#"{{"Version":"1.0.0.7","TemplateInfo":[{templates}]}}"#)
    }

    // ----- cache -----

    #[test]
    fn parses_the_real_cache_excerpt() {
        let catalog = catalog();

        assert_eq!(catalog.version, "1.0.0.7");
        assert!(!catalog.unknown_version);
        assert_eq!(catalog.templates.len(), 13);
    }

    #[test]
    fn reads_the_webapi_identity() {
        let catalog = catalog();
        let webapi = template(&catalog, "Microsoft.Web.WebApi.CSharp.11.0");

        assert_eq!(webapi.group_identity, "Microsoft.Web.WebApi");
        assert_eq!(webapi.precedence, 11000);
        assert_eq!(webapi.short_names, ["webapi"]);
        assert_eq!(webapi.language.as_deref(), Some("C#"));
        assert_eq!(webapi.kind, TemplateKind::Project);
        assert_eq!(webapi.default_name, "WebApplication");
        assert_eq!(webapi.classifications, ["Web", "Web API", "API", "Service"]);

        let auth = parameter(webapi, "auth");
        assert_eq!(auth.kind, ParameterKind::Choice);
        assert_eq!(auth.default_value.as_deref(), Some("None"));
        let local_db = parameter(webapi, "UseLocalDB");
        assert_eq!(local_db.kind, ParameterKind::Bool);
        assert_eq!(local_db.default_value.as_deref(), Some("false"));
        assert_eq!(
            local_db.default_if_option_without_value.as_deref(),
            Some("true")
        );
        assert_eq!(local_db.option_name, "use-local-db");
        let port = parameter(webapi, "kestrelHttpPort");
        assert_eq!(port.kind, ParameterKind::Integer);
        assert!(port.is_hidden);
        assert!(!parameter(webapi, "DisableOpenAPI").is_hidden);
        assert_eq!(
            parameter(webapi, "DisableOpenAPI").option_name,
            "no-openapi"
        );
        // The symbol is hidden in HostData although it has a long name too.
        assert!(parameter(webapi, "UseMinimalAPIs").is_hidden);
    }

    #[test]
    fn reads_choices_in_file_order() {
        let catalog = catalog();
        let xunit = template(&catalog, "Microsoft.Test.xUnit.CSharp.11.0");
        let runner = parameter(xunit, "TestRunner");

        assert_eq!(
            runner
                .choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>(),
            ["Microsoft.Testing.Platform", "VSTest"]
        );
        assert_eq!(
            runner.default_value.as_deref(),
            Some("Microsoft.Testing.Platform")
        );
        let library = template(&catalog, "Microsoft.Common.Library.CSharp.11.0");
        assert_eq!(
            library.frameworks().collect::<Vec<_>>(),
            ["net11.0", "netstandard2.1", "netstandard2.0"]
        );
        assert_eq!(
            parameter(library, FRAMEWORK_PARAMETER).choices[1].display_name,
            ".NET Standard 2.1"
        );
    }

    #[test]
    fn a_template_without_host_data_uses_parameter_names_as_options() {
        let catalog = catalog();
        // `class` has HostData null in the real cache.
        let class = template(&catalog, "DotNet.Common.Class.CSharp");

        assert_eq!(class.kind, TemplateKind::Item);
        assert!(
            class
                .parameters
                .iter()
                .all(|parameter| parameter.option_name == parameter.name)
        );
        assert!(
            class
                .parameters
                .iter()
                .all(|parameter| !parameter.is_hidden)
        );
    }

    #[test]
    fn a_template_without_group_identity_is_its_own_group() {
        let catalog = catalog();
        let editorconfig = template(&catalog, "Microsoft.Standard.QuickStarts.EditorConfigFile");

        assert_eq!(editorconfig.group_identity, editorconfig.identity);
        assert_eq!(editorconfig.kind, TemplateKind::Item);
        assert_eq!(editorconfig.short_names, ["editorconfig", ".editorconfig"]);
    }

    #[test]
    fn an_empty_language_tag_is_no_language() {
        let catalog = catalog();

        assert_eq!(
            template(&catalog, "Microsoft.Web.Grpc.Protobuf.11.0").language,
            None
        );
    }

    #[test]
    fn a_missing_data_type_is_text() {
        let catalog = catalog();
        // The real cache has no DataType on `namespace` of the proto template.
        let proto = template(&catalog, "Microsoft.Web.Grpc.Protobuf.11.0");

        assert_eq!(parameter(proto, "namespace").kind, ParameterKind::Text);
        assert_eq!(
            parameter(proto, "namespace").default_value.as_deref(),
            Some("MyApp.Namespace")
        );
    }

    #[test]
    fn a_byte_order_mark_is_accepted() {
        // SDK 10.0.100 writes its templatecache.json with a UTF-8 BOM.
        let with_bom = format!("\u{feff}{CACHE}");

        assert_eq!(parse_template_cache(&with_bom), Ok(catalog()));
    }

    #[test]
    fn an_unknown_version_is_flagged_and_still_read() {
        let newer = CACHE.replacen("\"Version\":\"1.0.0.7\"", "\"Version\":\"1.0.0.8\"", 1);

        let catalog = parse_template_cache(&newer).expect("parses anyway");

        assert_eq!(catalog.version, "1.0.0.8");
        assert!(catalog.unknown_version);
        assert_eq!(catalog.templates.len(), 13);
    }

    #[test]
    fn a_missing_version_is_flagged() {
        // synthetic
        let text = r#"{"TemplateInfo":[{"Identity":"A","Name":"A","ShortNameList":["a"]}]}"#;

        let catalog = parse_template_cache(text).expect("parses");

        assert_eq!(catalog.version, "");
        assert!(catalog.unknown_version);
    }

    #[test]
    fn unusable_caches_are_errors() {
        // synthetic
        assert!(matches!(
            parse_template_cache(""),
            Err(TemplateCacheError::NotJson(_))
        ));
        assert!(matches!(
            parse_template_cache("{\"Version\":"),
            Err(TemplateCacheError::NotJson(_))
        ));
        assert_eq!(
            parse_template_cache("[1]"),
            Err(TemplateCacheError::NotAnObject)
        );
        assert_eq!(
            parse_template_cache(r#"{"Version":"1.0.0.7"}"#),
            Err(TemplateCacheError::MissingTemplateInfo)
        );
        assert_eq!(
            parse_template_cache(r#"{"TemplateInfo":{}}"#),
            Err(TemplateCacheError::MissingTemplateInfo)
        );
        assert_eq!(
            parse_template_cache(&synthetic_cache("")),
            Err(TemplateCacheError::NoUsableTemplates)
        );
        assert_eq!(
            parse_template_cache(&synthetic_cache(
                r#"5, {"Identity":"A","Name":"A"}, {"Identity":"","Name":"A","ShortNameList":["a"]},
                   {"Identity":"A","Name":"","ShortNameList":["a"]}, {"Identity":"A","Name":"A","ShortNameList":[""]}"#
            )),
            Err(TemplateCacheError::NoUsableTemplates)
        );
        assert!(!TemplateCacheError::NotAnObject.to_string().is_empty());
    }

    #[test]
    fn broken_entries_are_skipped_and_nulls_are_tolerated() {
        // synthetic
        let text = synthetic_cache(
            r#"{"Identity":"Good","Name":"Good","ShortNameList":["good"],"Precedence":null,"Author":null,
                "Classifications":null,"TagsCollection":null,"HostData":null,
                "Parameters":[7, {"Name":"a","DataType":"bool","DefaultValue":null,"Choices":null,
                "Precedence":null},{"Name":5},{"DataType":"bool"}]},
               {"Identity":"Bad","Name":"Bad","ShortNameList":"bad"}"#,
        );

        let catalog = parse_template_cache(&text).expect("parses");

        assert_eq!(catalog.templates.len(), 1);
        let good = &catalog.templates[0];
        assert_eq!(good.precedence, 0);
        assert_eq!(good.kind, TemplateKind::Other);
        assert_eq!(good.language, None);
        assert_eq!(good.parameters.len(), 1);
        assert_eq!(good.parameters[0].default_value, None);
        assert!(!good.parameters[0].is_required);
    }

    #[test]
    fn unreadable_host_data_is_ignored() {
        // synthetic
        for host_data in [
            "\"not json\"",
            "\"[1]\"",
            "\"{\\\"symbolInfo\\\":[]}\"",
            "\"{\\\"symbolInfo\\\":{\\\"a\\\":3}}\"",
        ] {
            let text = synthetic_cache(&format!(
                r#"{{"Identity":"A","Name":"A","ShortNameList":["a"],"HostData":{host_data},
                    "Parameters":[{{"Name":"a","DataType":"string"}}]}}"#
            ));

            let catalog = parse_template_cache(&text).expect("parses");

            assert_eq!(
                catalog.templates[0].parameters[0].option_name, "a",
                "{host_data}"
            );
        }
    }

    #[test]
    fn required_parameters_and_documentation_fallback() {
        // synthetic
        let text = synthetic_cache(
            r#"{"Identity":"A","Name":"A","ShortNameList":["a"],"Parameters":[
                {"Name":"p","DataType":"string","Documentation":"from docs","Description":"",
                 "Precedence":{"IsRequired":true},"AllowMultipleValues":true}]}"#,
        );

        let parameter = &parse_template_cache(&text).expect("parses").templates[0].parameters[0];

        assert_eq!(parameter.description, "from docs");
        assert!(parameter.is_required);
        assert!(parameter.allow_multiple_values);
    }

    #[test]
    fn builds_the_cache_path() {
        assert_eq!(
            template_cache_path("11.0.100", Path::new("/Users/me"), None),
            Path::new("/Users/me/.templateengine/dotnetcli/11.0.100/templatecache.json")
        );
        assert_eq!(
            template_cache_path("10.0.100", Path::new("/Users/me"), Some(Path::new("/cli"))),
            Path::new("/cli/.templateengine/dotnetcli/10.0.100/templatecache.json")
        );
        assert_eq!(
            template_cache_path("10.0.100", Path::new("/Users/me"), Some(Path::new(""))),
            Path::new("/Users/me/.templateengine/dotnetcli/10.0.100/templatecache.json")
        );
    }

    // ----- groups -----

    #[test]
    fn groups_webapi_by_language_and_sdk_band() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);

        let webapi = group(&groups, "Microsoft.Web.WebApi");

        assert_eq!(webapi.name, "ASP.NET Core Web API");
        assert_eq!(webapi.short_name(), "webapi");
        assert_eq!(webapi.kind, TemplateKind::Project);
        assert_eq!(webapi.languages, ["C#", "F#"]);
        assert_eq!(webapi.default_language.as_deref(), Some("C#"));
        assert_eq!(webapi.frameworks, ["net11.0", "net9.0"]);
        assert_eq!(webapi.classifications, ["Web", "Web API", "API", "Service"]);
    }

    #[test]
    fn groups_the_union_of_frameworks_newest_first() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);

        let library = group(&groups, "Microsoft.Common.Library");

        assert_eq!(
            library.frameworks,
            ["net11.0", "netstandard2.1", "netstandard2.0", "net10.0"]
        );
        assert_eq!(library.languages, ["C#", "F#"]);
    }

    #[test]
    fn groups_items_solution_and_ungrouped() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);

        let class = group(&groups, "DotNet.Common.Class");
        assert_eq!(class.kind, TemplateKind::Item);
        assert_eq!(class.languages, ["C#", "VB"]);
        assert!(class.frameworks.is_empty());
        let solution = group(&groups, "ItemSolution");
        assert_eq!(solution.kind, TemplateKind::Solution);
        assert_eq!(solution.short_names, ["sln", "solution"]);
        assert!(solution.languages.is_empty());
        assert_eq!(solution.default_language, None);
        let proto = group(&groups, "Microsoft.Web.Grpc.Protobuf");
        assert!(proto.languages.is_empty());
        let editorconfig = group(&groups, "Microsoft.Standard.QuickStarts.EditorConfigFile");
        assert_eq!(editorconfig.short_name(), "editorconfig");
        assert_eq!(groups.len(), 7);
    }

    #[test]
    fn groups_are_sorted_by_name_ignoring_case() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);

        let sorted: Vec<String> = groups
            .iter()
            .map(|group| group.name.to_lowercase())
            .collect();
        let mut expected = sorted.clone();
        expected.sort();

        assert_eq!(sorted, expected);
    }

    #[test]
    fn languages_without_a_known_rank_sort_after_the_known_ones() {
        // synthetic
        let text = synthetic_cache(
            r#"{"Identity":"Z","GroupIdentity":"G","Name":"G","ShortNameList":["g"],"TagsCollection":{"language":"Zig"}},
               {"Identity":"V","GroupIdentity":"G","Name":"G","ShortNameList":["g"],"TagsCollection":{"language":"VB"}},
               {"Identity":"A","GroupIdentity":"G","Name":"G","ShortNameList":["g"],"TagsCollection":{"language":"Ada"}}"#,
        );
        let catalog = parse_template_cache(&text).expect("parses");

        let groups = group_templates(&catalog.templates);

        assert_eq!(groups[0].languages, ["VB", "Ada", "Zig"]);
    }

    // ----- picking -----

    #[test]
    fn picks_the_band_that_offers_the_framework() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);
        let webapi = group(&groups, "Microsoft.Web.WebApi");
        let pick = |language, framework| {
            pick_template(&catalog.templates, webapi, language, framework)
                .map(|t| t.identity.as_str())
        };

        assert_eq!(
            pick(Some("C#"), Some("net9.0")),
            Some("Microsoft.Web.WebApi.CSharp.9.0")
        );
        assert_eq!(
            pick(Some("C#"), Some("net11.0")),
            Some("Microsoft.Web.WebApi.CSharp.11.0")
        );
        assert_eq!(
            pick(Some("C#"), None),
            Some("Microsoft.Web.WebApi.CSharp.11.0")
        );
        assert_eq!(pick(None, None), Some("Microsoft.Web.WebApi.CSharp.11.0"));
        assert_eq!(
            pick(Some("F#"), Some("net11.0")),
            Some("Microsoft.Web.WebApi.FSharp.11.0")
        );
        assert_eq!(pick(Some("F#"), Some("net9.0")), None);
        assert_eq!(pick(Some("VB"), None), None);
        assert_eq!(pick(Some("C#"), Some("net8.0")), None);
    }

    #[test]
    fn picks_the_highest_precedence_among_matches() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);
        let library = group(&groups, "Microsoft.Common.Library");
        let pick = |language, framework| {
            pick_template(&catalog.templates, library, language, framework)
                .map(|t| t.identity.as_str())
        };

        // netstandard2.0 is offered by both bands; the newer wins.
        assert_eq!(
            pick(Some("C#"), Some("netstandard2.0")),
            Some("Microsoft.Common.Library.CSharp.11.0")
        );
        assert_eq!(
            pick(Some("F#"), Some("net10.0")),
            Some("Microsoft.Common.Library.FSharp.10.0")
        );
    }

    #[test]
    fn items_and_the_solution_ignore_the_framework_and_a_missing_language() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);
        let pick = |group_identity, language, framework| {
            pick_template(
                &catalog.templates,
                group(&groups, group_identity),
                language,
                framework,
            )
            .map(|t| t.identity.as_str())
        };

        assert_eq!(
            pick("DotNet.Common.Class", Some("VB"), Some("net11.0")),
            Some("DotNet.Common.Class.VisualBasic")
        );
        assert_eq!(
            pick("Microsoft.Web.Grpc.Protobuf", Some("C#"), Some("net11.0")),
            Some("Microsoft.Web.Grpc.Protobuf.11.0")
        );
        assert_eq!(
            pick("ItemSolution", Some("C#"), Some("net11.0")),
            Some("Microsoft.Standard.QuickStarts.Solution")
        );
    }

    #[test]
    fn the_solution_template_is_reachable_with_its_format_choice() {
        let catalog = catalog();

        let solution = solution_template(&catalog.templates).expect("sln is in the fixture");

        assert_eq!(solution.identity, "Microsoft.Standard.QuickStarts.Solution");
        let format = parameter(solution, "Format");
        assert_eq!(format.kind, ParameterKind::Choice);
        assert_eq!(format.default_value.as_deref(), Some("slnx"));
        assert_eq!(
            format
                .choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>(),
            ["sln", "slnx"]
        );
        assert_eq!(format.option_name, "format");
        assert_eq!(solution_template(&[]), None);
    }

    // ----- form -----

    #[test]
    fn splits_webapi_parameters() {
        let catalog = catalog();
        let webapi = template(&catalog, "Microsoft.Web.WebApi.CSharp.11.0");

        let form = split_parameters(webapi);

        assert_eq!(
            names(&form.shown),
            [
                "auth",
                "OrgReadAccess",
                "ExcludeLaunchSettings",
                "NoHttps",
                "UseLocalDB",
                "CallsMicrosoftGraph",
                "DisableOpenAPI",
                "UseProgramMain",
                "UseControllers"
            ]
        );
        assert_eq!(
            names(&form.advanced),
            [
                "AAdB2CInstance",
                "SignUpSignInPolicyId",
                "AADInstance",
                "ClientId",
                "Domain",
                "DefaultScope",
                "TenantId",
                "CalledApiUrl",
                "CalledApiScopes"
            ]
        );
    }

    #[test]
    fn splits_xunit_parameters() {
        let catalog = catalog();
        let xunit = template(&catalog, "Microsoft.Test.xUnit.CSharp.11.0");

        let form = split_parameters(xunit);

        assert_eq!(
            names(&form.shown),
            ["XUnitVersion", "TestRunner", "EnablePack"]
        );
        assert_eq!(
            names(&form.advanced),
            ["TargetFrameworkOverride", "langVersion"]
        );
    }

    #[test]
    fn the_form_keeps_the_option_name_default_and_choice_descriptions() {
        let catalog = catalog();
        let xunit = template(&catalog, "Microsoft.Test.xUnit.CSharp.11.0");

        let form = split_parameters(xunit);

        let runner = &form.shown[1];
        assert_eq!(runner.option_name, "test-runner");
        assert_eq!(
            runner.default_value.as_deref(),
            Some("Microsoft.Testing.Platform")
        );
        assert!(!runner.description.is_empty());
        assert!(
            runner
                .choices
                .iter()
                .all(|choice| !choice.description.is_empty())
        );
    }

    #[test]
    fn the_solution_form_shows_only_the_format() {
        let catalog = catalog();
        let solution = solution_template(&catalog.templates).expect("sln");

        let form = split_parameters(solution);

        assert_eq!(names(&form.shown), ["Format"]);
        assert!(form.advanced.is_empty());
    }

    #[test]
    fn placement_rules() {
        // synthetic
        let base = TemplateParameter {
            name: "Thing".to_string(),
            option_name: "thing".to_string(),
            kind: ParameterKind::Bool,
            default_value: None,
            description: "A thing".to_string(),
            display_name: String::new(),
            choices: Vec::new(),
            is_hidden: false,
            is_required: false,
            allow_multiple_values: false,
            default_if_option_without_value: None,
        };
        let with = |change: &dyn Fn(&mut TemplateParameter)| {
            let mut parameter = base.clone();
            change(&mut parameter);
            placement(&parameter)
        };

        assert_eq!(placement(&base), Placement::Shown);
        assert_eq!(with(&|p| p.kind = ParameterKind::Choice), Placement::Shown);
        assert_eq!(with(&|p| p.description.clear()), Placement::Advanced);
        assert_eq!(with(&|p| p.kind = ParameterKind::Text), Placement::Advanced);
        assert_eq!(
            with(&|p| p.kind = ParameterKind::Integer),
            Placement::Advanced
        );
        assert_eq!(with(&|p| p.is_hidden = true), Placement::Excluded);
        for dialog_name in [
            "name",
            "Name",
            "language",
            "type",
            "framework",
            "Framework",
            "skipRestore",
        ] {
            assert_eq!(
                with(&|p| p.name = dialog_name.to_string()),
                Placement::Excluded,
                "{dialog_name}"
            );
        }
    }

    // ----- command lines -----

    fn arguments<'a>(short_name: &'a str) -> NewArguments<'a> {
        NewArguments {
            short_name,
            name: None,
            output: None,
            language: None,
            framework: None,
            parameters: Vec::new(),
            no_restore: false,
            dry_run: false,
            force: false,
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn builds_the_new_command_with_only_changed_parameters() {
        let catalog = catalog();
        let webapi = template(&catalog, "Microsoft.Web.WebApi.CSharp.11.0");
        let use_controllers = parameter(webapi, "UseControllers");
        let disable_openapi = parameter(webapi, "DisableOpenAPI");
        let auth = parameter(webapi, "auth");
        let domain = parameter(webapi, "Domain");

        let result = new_arguments(&NewArguments {
            name: Some("Demo.Api"),
            output: Some("/work/Demo.Api"),
            language: Some("C#"),
            framework: Some("net11.0"),
            parameters: vec![
                (use_controllers, "true"),
                (disable_openapi, "false"),
                (auth, "IndividualB2C"),
                (domain, "qualified.domain.name"),
            ],
            no_restore: true,
            dry_run: true,
            force: true,
            ..arguments("webapi")
        });

        assert_eq!(
            result,
            strings(&[
                "new",
                "webapi",
                "-n",
                "Demo.Api",
                "-o",
                "/work/Demo.Api",
                "-lang",
                "C#",
                "-f",
                "net11.0",
                "--use-controllers",
                "true",
                "--auth",
                "IndividualB2C",
                "--no-restore",
                "--dry-run",
                "--force"
            ])
        );
    }

    #[test]
    fn a_bool_can_be_turned_off_when_the_default_is_on() {
        let catalog = catalog();
        let webapi = template(&catalog, "Microsoft.Web.WebApi.CSharp.11.0");
        let minimal = parameter(webapi, "UseMinimalAPIs");

        let result = new_arguments(&NewArguments {
            parameters: vec![(minimal, "True"), (minimal, "FALSE")],
            ..arguments("webapi")
        });

        assert_eq!(
            result,
            strings(&["new", "webapi", "--use-minimal-apis", "false"])
        );
    }

    #[test]
    fn a_new_command_without_options_is_just_the_template() {
        assert_eq!(
            new_arguments(&arguments("console")),
            strings(&["new", "console"])
        );
    }

    #[test]
    fn an_empty_value_and_a_value_without_default_are_handled() {
        // synthetic
        let text = synthetic_cache(
            r#"{"Identity":"A","Name":"A","ShortNameList":["a"],"Parameters":[
                {"Name":"nodefault","DataType":"string"},{"Name":"emptydefault","DataType":"string","DefaultValue":""}]}"#,
        );
        let catalog = parse_template_cache(&text).expect("parses");
        let parameters = &catalog.templates[0].parameters;

        let result = new_arguments(&NewArguments {
            parameters: vec![
                (&parameters[0], "x"),
                (&parameters[0], ""),
                (&parameters[1], ""),
                (&parameters[1], "y z"),
            ],
            ..arguments("a")
        });

        assert_eq!(
            result,
            strings(&["new", "a", "--nodefault", "x", "--emptydefault", "y z"])
        );
    }

    #[test]
    fn allow_scripts_is_never_emitted() {
        // synthetic
        let text = synthetic_cache(
            r#"{"Identity":"A","Name":"A","ShortNameList":["a"],"HostData":"{\"symbolInfo\":{\"x\":{\"longName\":\"allow-scripts\"}}}",
                "Parameters":[{"Name":"x","DataType":"bool","DefaultValue":"false"}]}"#,
        );
        let catalog = parse_template_cache(&text).expect("parses");

        let result = new_arguments(&NewArguments {
            parameters: vec![(&catalog.templates[0].parameters[0], "true")],
            ..arguments("a")
        });

        assert_eq!(result, strings(&["new", "a"]));
    }

    #[test]
    fn builds_the_solution_commands() {
        assert_eq!(
            new_solution_arguments("Demo", SolutionFormat::Slnx, "/work/Demo"),
            strings(&[
                "new",
                "sln",
                "-n",
                "Demo",
                "--format",
                "slnx",
                "-o",
                "/work/Demo"
            ])
        );
        assert_eq!(
            new_solution_arguments("Demo", SolutionFormat::Sln, "."),
            strings(&["new", "sln", "-n", "Demo", "--format", "sln", "-o", "."])
        );
        assert_eq!(
            sln_add_arguments(
                "Demo.slnx",
                "src/Lib/Lib.csproj",
                SolutionPlacement::Folder("src/libs")
            ),
            strings(&[
                "sln",
                "Demo.slnx",
                "add",
                "src/Lib/Lib.csproj",
                "--solution-folder",
                "src/libs"
            ])
        );
        assert_eq!(
            sln_add_arguments("Demo.slnx", "Lib.csproj", SolutionPlacement::InRoot),
            strings(&["sln", "Demo.slnx", "add", "Lib.csproj", "--in-root"])
        );
        assert_eq!(
            sln_add_arguments("Demo.slnx", "Lib.csproj", SolutionPlacement::Default),
            strings(&["sln", "Demo.slnx", "add", "Lib.csproj"])
        );
        assert_eq!(
            sln_add_arguments("Demo.slnx", "Lib.csproj", SolutionPlacement::Folder("")),
            strings(&["sln", "Demo.slnx", "add", "Lib.csproj"])
        );
        assert_eq!(
            sln_remove_arguments("Demo.slnx", "Lib.csproj"),
            strings(&["sln", "Demo.slnx", "remove", "Lib.csproj"])
        );
    }

    // ----- output parsers -----

    #[test]
    fn reads_created_paths_from_a_dry_run() {
        assert_eq!(
            parse_dry_run_created_paths(DRY_RUN_WEBAPI),
            strings(&[
                "Demo.Api/Demo.Api.csproj",
                "Demo.Api/Demo.Api.http",
                "Demo.Api/Program.cs",
                "Demo.Api/Properties/launchSettings.json",
                "Demo.Api/appsettings.Development.json",
                "Demo.Api/appsettings.json",
            ])
        );
        assert_eq!(
            parse_dry_run_conflicts(DRY_RUN_WEBAPI),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reads_conflicts_from_a_dry_run() {
        assert_eq!(
            parse_dry_run_conflicts(DRY_RUN_CONFLICT),
            strings(&["Lib/Class1.cs", "Lib/Lib.csproj"])
        );
        assert_eq!(
            parse_dry_run_created_paths(DRY_RUN_CONFLICT),
            Vec::<String>::new()
        );
    }

    #[test]
    fn dry_run_parsing_handles_odd_input() {
        // synthetic
        assert_eq!(parse_dry_run_created_paths(""), Vec::<String>::new());
        assert_eq!(
            parse_dry_run_created_paths(
                "  Create:   a b/c.txt  \r\nCreate:\nCreated: x\nCreate: d.cs\r\n"
            ),
            strings(&["a b/c.txt", "d.cs"])
        );
    }

    #[test]
    fn classifies_sln_add_output() {
        assert_eq!(classify_sln_add(0, SLN_ADDED), SolutionAddOutcome::Added);
        assert_eq!(
            classify_sln_add(0, SLN_ALREADY),
            SolutionAddOutcome::AlreadyPresent
        );
        assert_eq!(
            classify_sln_add(1, SLN_NOT_FOUND),
            SolutionAddOutcome::NotFound
        );
    }

    #[test]
    fn classifies_sln_remove_output() {
        assert_eq!(
            classify_sln_remove(0, SLN_REMOVED),
            SolutionRemoveOutcome::Removed
        );
        assert_eq!(
            classify_sln_remove(0, SLN_REMOVE_MISSING),
            SolutionRemoveOutcome::NotInSolution
        );
    }

    #[test]
    fn classifies_other_sln_remove_results_as_failures() {
        // synthetic
        assert_eq!(
            classify_sln_remove(1, "  Invalid solution `x.sln`.\n"),
            SolutionRemoveOutcome::OtherFailure("Invalid solution `x.sln`.".to_string())
        );
        assert_eq!(
            classify_sln_remove(1, SLN_REMOVE_MISSING),
            SolutionRemoveOutcome::OtherFailure(SLN_REMOVE_MISSING.trim().to_string())
        );
        assert_eq!(
            classify_sln_remove(0, ""),
            SolutionRemoveOutcome::OtherFailure(String::new())
        );
    }

    #[test]
    fn classifies_other_sln_add_results_as_failures() {
        // synthetic
        assert_eq!(
            classify_sln_add(1, "  Invalid solution `x.sln`.\n"),
            SolutionAddOutcome::OtherFailure("Invalid solution `x.sln`.".to_string())
        );
        assert_eq!(
            classify_sln_add(1, SLN_ALREADY),
            SolutionAddOutcome::OtherFailure(SLN_ALREADY.trim().to_string())
        );
        assert_eq!(
            classify_sln_add(0, ""),
            SolutionAddOutcome::OtherFailure(String::new())
        );
        assert_eq!(
            classify_sln_add(1, "Project `a` added to the solution."),
            SolutionAddOutcome::OtherFailure("Project `a` added to the solution.".to_string())
        );
    }

    #[test]
    fn reads_the_template_table() {
        let groups = parse_template_table(LIST_TABLE);

        assert_eq!(groups.len(), 49);
        let classlib = groups
            .iter()
            .find(|group| group.short_name() == "classlib")
            .expect("row");
        assert_eq!(classlib.name, "Class Library");
        assert_eq!(classlib.languages, ["C#", "F#", "VB"]);
        assert_eq!(classlib.default_language.as_deref(), Some("C#"));
        assert_eq!(classlib.kind, TemplateKind::Project);
        assert_eq!(classlib.author, "Microsoft");
        assert_eq!(classlib.classifications, ["Common", "Library"]);
        assert!(classlib.frameworks.is_empty());
        assert_eq!(classlib.description, "");
    }

    #[test]
    fn reads_table_rows_of_other_shapes() {
        let groups = parse_template_table(LIST_TABLE);
        let row = |short_name: &str| {
            groups
                .iter()
                .find(|group| group.short_name() == short_name)
                .expect("row is in the table")
        };

        let solution = row("sln");
        assert_eq!(solution.kind, TemplateKind::Solution);
        assert_eq!(solution.short_names, ["sln", "solution"]);
        assert!(solution.languages.is_empty());
        let gitattributes = row("gitattributes");
        assert_eq!(gitattributes.kind, TemplateKind::Item);
        assert_eq!(
            gitattributes.short_names,
            ["gitattributes", ".gitattributes"]
        );
        assert_eq!(row("web").languages, ["C#", "F#"]);
        assert_eq!(row("razorclasslib").languages, ["C#"]);
        assert_eq!(row("wpflib").languages, ["C#", "VB"]);
        assert_eq!(row("slnf").kind, TemplateKind::Other);
        assert_eq!(row("blazorwasm").name, "Blazor WebAssembly Standalone...");
    }

    #[test]
    fn the_table_marks_the_bracketed_language_as_default() {
        // synthetic
        let table = "Template Name  Short Name  Language    Type     Author     Tags\n\
                     -------------  ----------  ----------  -------  ---------  ----\n\
                     Thing          thing       C#,[F#],VB  project  Microsoft  A/B\n\
                     Other          other       Ada,Zig     item     Microsoft  \n";

        let groups = parse_template_table(table);

        assert_eq!(groups[0].languages, ["C#", "F#", "VB"]);
        assert_eq!(groups[0].default_language.as_deref(), Some("F#"));
        assert_eq!(groups[1].languages, ["Ada", "Zig"]);
        assert_eq!(groups[1].default_language.as_deref(), Some("Ada"));
        assert_eq!(groups[1].classifications, Vec::<String>::new());
    }

    #[test]
    fn the_table_skips_warnings_and_lines_that_are_not_rows() {
        // synthetic: the warning text is the form `dotnet new` prints, placed before and inside the table
        let table = format!(
            "Warning: Failed to scan /tmp/x. Details: Could not find a part of the path.\n\
             These templates matched your input:\n\n{}\n  Warning: Failed to scan /tmp/y\n\
             To use a template, run: dotnet new <TEMPLATE>\n",
            LIST_TABLE
                .split_once("\n\n")
                .expect("blank line after the intro")
                .1
                .trim_end()
        );

        let groups = parse_template_table(&table);

        assert_eq!(groups.len(), 49);
        assert!(
            groups
                .iter()
                .all(|group| !group.name.to_lowercase().contains("warning"))
        );
        assert!(groups.iter().all(|group| !group.name.starts_with("To use")));
    }

    #[test]
    fn the_table_without_a_table_is_empty() {
        // synthetic
        for text in [
            "",
            "No templates found matching: 'x'.\n",
            "-----  -----\nA  b\n",
            "Foo  Bar\n---  ---\nA    b\n",
        ] {
            assert_eq!(parse_template_table(text), Vec::new(), "{text:?}");
        }
    }

    #[test]
    fn the_table_skips_short_and_empty_rows() {
        // synthetic
        let table = "Template Name  Short Name\n\
                     -------------  ----------\n\
                     Thing          thing\n\
                     NoShort\n\
                                    orphan\n\
                     Wide name that overflows its column  x\n";

        let groups = parse_template_table(table);

        assert_eq!(
            groups
                .iter()
                .map(|group| group.short_name())
                .collect::<Vec<_>>(),
            ["thing"]
        );
        assert_eq!(groups[0].languages, Vec::<String>::new());
        assert_eq!(groups[0].kind, TemplateKind::Other);
    }

    // ----- names -----

    #[test]
    fn accepts_ordinary_names() {
        for name in [
            "App",
            "Company.Product.Api",
            "my-app_2",
            "Café",
            "a b",
            "a..b",
        ] {
            assert_eq!(validate_name(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn rejects_bad_names_with_a_typed_error() {
        assert_eq!(validate_name(""), Err(NameError::Empty));
        assert_eq!(validate_name("   "), Err(NameError::Empty));
        assert_eq!(validate_name("a/b"), Err(NameError::PathSeparator));
        assert_eq!(validate_name("a\\b"), Err(NameError::PathSeparator));
        assert_eq!(validate_name(" a"), Err(NameError::EdgeSpaceOrDot));
        assert_eq!(validate_name("a "), Err(NameError::EdgeSpaceOrDot));
        assert_eq!(validate_name(".a"), Err(NameError::EdgeSpaceOrDot));
        assert_eq!(validate_name("a."), Err(NameError::EdgeSpaceOrDot));
        assert_eq!(validate_name(".."), Err(NameError::EdgeSpaceOrDot));
        for character in ['<', '>', ':', '"', '|', '?', '*', '\0', '\n', '\t'] {
            assert_eq!(
                validate_name(&format!("a{character}b")),
                Err(NameError::InvalidCharacter(character))
            );
        }
        assert_eq!(NameError::Empty.to_string(), "The name cannot be empty.");
        assert_eq!(
            NameError::InvalidCharacter('*').to_string(),
            "The name cannot contain '*'."
        );
    }

    // ----- labels and paths -----

    fn labelled(name: &str, option_name: &str, display_name: &str) -> TemplateParameter {
        TemplateParameter {
            name: name.to_string(),
            option_name: option_name.to_string(),
            kind: ParameterKind::Bool,
            default_value: None,
            description: String::new(),
            display_name: display_name.to_string(),
            choices: Vec::new(),
            is_hidden: false,
            is_required: false,
            allow_multiple_values: false,
            default_if_option_without_value: None,
        }
    }

    #[test]
    fn a_display_name_loses_its_access_key_underscore() {
        let program_main = labelled(
            "UseProgramMain",
            "use-program-main",
            "Do not use _top-level statements",
        );
        assert_eq!(
            parameter_label(&program_main),
            "Do not use top-level statements"
        );
        let doubled = labelled("X", "x", "Snake__case and _key");
        assert_eq!(parameter_label(&doubled), "Snake_case and key");
    }

    #[test]
    fn without_a_display_name_the_option_name_becomes_words() {
        for (name, option_name, expected) in [
            ("UseControllers", "use-controllers", "Use controllers"),
            ("NoHttps", "NoHttps", "No HTTPS"),
            ("auth", "auth", "Auth"),
            ("OrgReadAccess", "OrgReadAccess", "Org read access"),
            ("kestrelHttpPort", "kestrelHttpPort", "Kestrel HTTP port"),
            ("NoOpenapi", "NoOpenapi", "No OpenAPI"),
            ("UseLocalDB", "UseLocalDB", "Use local DB"),
            ("a", "individual-b2c-auth", "Individual B2C auth"),
            ("PublishAot", "publish-aot", "Publish AOT"),
            ("grpc", "grpc", "gRPC"),
            ("ApiUrlId", "api-url-id", "API URL ID"),
            ("TlsSdkCli", "tls-sdk-cli", "TLS SDK CLI"),
            ("MvcPwa", "mvc-pwa", "MVC PWA"),
            ("a", "use_http2", "Use http2"),
        ] {
            assert_eq!(
                parameter_label(&labelled(name, option_name, "")),
                expected,
                "{option_name}"
            );
        }
    }

    #[test]
    fn the_labels_of_the_webapi_options_read_as_words() {
        let catalog = catalog();
        let webapi = template(&catalog, "Microsoft.Web.WebApi.CSharp.9.0");
        let labels: Vec<String> = webapi.parameters.iter().map(parameter_label).collect();
        assert!(labels.contains(&"Do not use top-level statements".to_string()));
        assert!(labels.contains(&"Auth".to_string()));
        assert!(labels.contains(&"No HTTPS".to_string()));
        assert!(labels.contains(&"Org read access".to_string()));
        assert!(
            labels
                .iter()
                .all(|label| !label.contains('_') || label.contains("__"))
        );
    }

    #[test]
    fn command_paths_are_relative_inside_the_working_directory_and_absolute_outside() {
        let directory = Path::new("/work/Demo");
        assert_eq!(
            command_path(Path::new("/work/Demo/src/App"), directory),
            "src/App"
        );
        assert_eq!(command_path(Path::new("/work/Demo"), directory), ".");
        assert_eq!(
            command_path(Path::new("/work/Other/App"), directory),
            "/work/Other/App"
        );
        assert_eq!(
            command_path(Path::new("/work/DemoX/App"), directory),
            "/work/DemoX/App"
        );
    }

    #[test]
    fn displayed_paths_prefer_the_base_then_the_home_directory() {
        let base = Path::new("/home/me/Demo");
        let home = Path::new("/home/me");
        assert_eq!(
            display_path(
                Path::new("/home/me/Demo/src/App/App.csproj"),
                Some(base),
                home
            ),
            "src/App/App.csproj"
        );
        assert_eq!(
            display_path(Path::new("/home/me/Other/App"), Some(base), home),
            "~/Other/App"
        );
        assert_eq!(
            display_path(Path::new("/home/me/Demo"), None, home),
            "~/Demo"
        );
        assert_eq!(
            display_path(Path::new("/srv/App"), Some(base), home),
            "/srv/App"
        );
    }

    #[test]
    fn the_extra_commands_are_the_sdk_templates_and_restore() {
        assert_eq!(new_gitignore_arguments(), ["new", "gitignore"]);
        assert_eq!(
            restore_arguments("src/App/App.csproj"),
            ["restore", "src/App/App.csproj"]
        );
        assert_eq!(project_file_extension(Some("F#")), "fsproj");
        assert_eq!(project_file_extension(Some("VB")), "vbproj");
        assert_eq!(project_file_extension(Some("C#")), "csproj");
        assert_eq!(project_file_extension(None), "csproj");
    }

    #[test]
    fn the_excerpt_groups_land_in_their_categories() {
        let catalog = catalog();
        let groups = group_templates(&catalog.templates);
        let category = |group_identity| template_category(group(&groups, group_identity));

        assert_eq!(category("Microsoft.Web.WebApi"), TemplateCategory::Web);
        assert_eq!(
            category("Microsoft.Common.Library"),
            TemplateCategory::ClassLibrary
        );
        assert_eq!(category("Microsoft.Test.xUnit"), TemplateCategory::UnitTest);
        assert_eq!(
            category("Microsoft.Standard.QuickStarts.EditorConfigFile"),
            TemplateCategory::Other,
            "a group no rule matches is not lost"
        );
    }

    #[test]
    fn the_category_rules_place_the_templates_of_the_installed_sdks() {
        // source: short names and classifications of the project templates in the SDK 11.0.100,
        // 10.0.400 and 9.0.203 caches on this machine (`~/.templateengine/dotnetcli`)
        let cases: [(&str, &[&str], TemplateCategory); 22] = [
            ("console", &["Common", "Console"], TemplateCategory::Console),
            (
                "classlib",
                &["Common", "Library"],
                TemplateCategory::ClassLibrary,
            ),
            ("web", &["Web", "Empty"], TemplateCategory::Web),
            (
                "webapi",
                &["Web", "Web API", "API", "Service"],
                TemplateCategory::Web,
            ),
            (
                "grpc",
                &["Web", "gRPC", "API", "Service"],
                TemplateCategory::Web,
            ),
            (
                "blazor",
                &["Web", "Blazor", "WebAssembly"],
                TemplateCategory::Web,
            ),
            (
                "blazorwebworker",
                &["Web", "Blazor", "WebAssembly", "Worker", "Library"],
                TemplateCategory::Web,
            ),
            (
                "blazorwasm-servicedefaults",
                &["Blazor", "WebAssembly", "Library", "OpenTelemetry"],
                TemplateCategory::Web,
            ),
            (
                "razorclasslib",
                &["Web", "Razor", "Library"],
                TemplateCategory::Web,
            ),
            (
                "mcpserver",
                &["Common", "AI", "MCP"],
                TemplateCategory::AiExtensions,
            ),
            (
                "worker",
                &["Common", "Worker", "Web"],
                TemplateCategory::Services,
            ),
            (
                "xunit",
                &["Test", "xUnit", "Desktop", "Web"],
                TemplateCategory::UnitTest,
            ),
            (
                "mstest-playwright",
                &["Test", "MSTest", "Playwright", "Desktop", "Web"],
                TemplateCategory::UnitTest,
            ),
            (
                "aspire-apphost",
                &["Common", ".NET Aspire", "Cloud"],
                TemplateCategory::Aspire,
            ),
            (
                "aspire-servicedefaults",
                &[
                    "Common",
                    ".NET Aspire",
                    "Cloud",
                    "Web",
                    "Web API",
                    "API",
                    "Service",
                ],
                TemplateCategory::Aspire,
            ),
            (
                "aspire-xunit",
                &[
                    "Common",
                    ".NET Aspire",
                    "Cloud",
                    "Web",
                    "Web API",
                    "API",
                    "Service",
                    "Test",
                    "xUnit",
                ],
                TemplateCategory::Aspire,
            ),
            ("wpf", &["Common", "WPF"], TemplateCategory::Desktop),
            ("wpflib", &["Common", "WPF"], TemplateCategory::Desktop),
            (
                "winforms",
                &["Common", "WinForms"],
                TemplateCategory::Desktop,
            ),
            (
                "winformslib",
                &["Common", "WinForms"],
                TemplateCategory::Desktop,
            ),
            ("editorconfig", &["Config"], TemplateCategory::Other),
            ("sln", &["Solution"], TemplateCategory::Other),
        ];
        for (short_name, classifications, expected) in cases {
            let group = TemplateGroup {
                group_identity: short_name.to_string(),
                name: short_name.to_string(),
                short_names: vec![short_name.to_string()],
                description: String::new(),
                author: String::new(),
                classifications: classifications.iter().map(ToString::to_string).collect(),
                kind: TemplateKind::Project,
                languages: Vec::new(),
                default_language: None,
                frameworks: Vec::new(),
            };
            assert_eq!(template_category(&group), expected, "{short_name}");
        }
    }

    #[test]
    fn categories_are_listed_in_screen_order_under_two_sections() {
        let sections: Vec<&str> = TemplateCategory::ALL
            .iter()
            .map(|category| category.section())
            .collect();
        assert_eq!(
            sections,
            [
                ".NET", ".NET", ".NET", ".NET", ".NET", ".NET", "Other", "Other", "Other"
            ]
        );
        assert_eq!(TemplateCategory::Other.label(), "Other templates");
    }
}
