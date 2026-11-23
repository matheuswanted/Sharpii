use std::fmt;

use crate::project::ProjectFile;

/// Template kinds offered by Rider-style C# file creation commands.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CSharpTemplateKind {
    Class,
    Interface,
    Record,
    RecordStruct,
    Struct,
    Enum,
    StaticClass,
    XunitTestClass,
}

impl CSharpTemplateKind {
    /// All template kinds in the order shown by the New C# Type modal.
    pub const ALL: &'static [Self] = &[
        Self::Class,
        Self::Interface,
        Self::Record,
        Self::RecordStruct,
        Self::Struct,
        Self::Enum,
        Self::StaticClass,
        Self::XunitTestClass,
    ];

    /// Display label in the template picker.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Class => "Class",
            Self::Interface => "Interface",
            Self::Record => "Record",
            Self::RecordStruct => "Record Struct",
            Self::Struct => "Struct",
            Self::Enum => "Enum",
            Self::StaticClass => "Static Class",
            Self::XunitTestClass => "xUnit Test Class",
        }
    }

    /// Short description shown beside the template label.
    pub fn description(&self) -> &'static str {
        match self {
            Self::Class => "public class",
            Self::Interface => "public interface",
            Self::Record => "public sealed record",
            Self::RecordStruct => "public readonly record struct",
            Self::Struct => "public struct",
            Self::Enum => "public enum",
            Self::StaticClass => "public static class",
            Self::XunitTestClass => "public class with [Fact] test method",
        }
    }

    /// Input placeholder text when the modal starts with this template selected.
    pub fn placeholder(&self) -> &'static str {
        match self {
            Self::Class => "Class name or Subfolder/ClassName (e.g. OrderService)...",
            Self::Interface => "Interface name or Subfolder/Name (e.g. IOrderRepository)...",
            Self::Record => "Record name or Subfolder/Name (e.g. CreateOrderRequest)...",
            Self::RecordStruct => "Record struct name or Subfolder/Name (e.g. Money)...",
            Self::Struct => "Struct name or Subfolder/Name (e.g. Point2D)...",
            Self::Enum => "Enum name or Subfolder/Name (e.g. OrderStatus)...",
            Self::StaticClass => "Static class name or Subfolder/Name (e.g. StringExtensions)...",
            Self::XunitTestClass => "Test class name or Subfolder/Name (e.g. OrderServiceTests)...",
        }
    }

    /// Index of this template within [`Self::ALL`].
    pub fn index(&self) -> usize {
        Self::ALL
            .iter()
            .position(|candidate| candidate == self)
            .unwrap_or(0)
    }
}

/// C# namespace declaration style for scaffolded files.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NamespaceStyle {
    FileScoped,
    BlockScoped,
}

/// Detect whether new files should use file-scoped or block-scoped namespaces.
///
/// Precedence:
/// 1. Explicit `.editorconfig` `csharp_style_namespace_declarations` setting.
/// 2. Explicit `<LangVersion>` `< 10` in the enclosing `.csproj`.
/// 3. A sibling `.cs` file in the destination folder.
/// 4. Default to [`NamespaceStyle::FileScoped`].
pub fn detect_namespace_style(
    editorconfig_text: Option<&str>,
    project_file: Option<&ProjectFile>,
    sibling_cs_sample: Option<&str>,
) -> NamespaceStyle {
    if let Some(editorconfig) = editorconfig_text
        && let Some(style) = parse_editorconfig_namespace_style(editorconfig)
    {
        return style;
    }

    if let Some(version_text) = project_file.and_then(|project| project.property("LangVersion"))
        && let Some(major) = parse_csharp_major_version(version_text)
        && major < 10
    {
        return NamespaceStyle::BlockScoped;
    }

    if let Some(sample) = sibling_cs_sample
        && let Some(style) = detect_namespace_style_from_source(sample)
    {
        return style;
    }

    NamespaceStyle::FileScoped
}

fn parse_editorconfig_namespace_style(editorconfig: &str) -> Option<NamespaceStyle> {
    let mut detected = None;
    for raw_line in editorconfig.lines() {
        let without_comment = strip_editorconfig_comment(raw_line).trim();
        if without_comment.is_empty() || without_comment.starts_with('[') {
            continue;
        }
        let Some((key, raw_value)) = without_comment.split_once('=') else {
            continue;
        };
        if !key
            .trim()
            .eq_ignore_ascii_case("csharp_style_namespace_declarations")
        {
            continue;
        }
        let setting = raw_value
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match setting.as_str() {
            "block_scoped" => detected = Some(NamespaceStyle::BlockScoped),
            "file_scoped" => detected = Some(NamespaceStyle::FileScoped),
            _ => {}
        }
    }
    detected
}

fn strip_editorconfig_comment(line: &str) -> &str {
    match line.find(['#', ';']) {
        Some(index) => &line[..index],
        None => line,
    }
}

fn parse_csharp_major_version(version_text: &str) -> Option<u32> {
    let trimmed = version_text.trim();
    if trimmed.is_empty() || !trimmed.bytes().next()?.is_ascii_digit() {
        return None;
    }
    let digits: String = trimmed
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok()
}

fn detect_namespace_style_from_source(source: &str) -> Option<NamespaceStyle> {
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("namespace")
            && rest.starts_with(char::is_whitespace)
        {
            if trimmed.ends_with(';') {
                return Some(NamespaceStyle::FileScoped);
            }
            return Some(NamespaceStyle::BlockScoped);
        }
    }
    None
}

/// Errors produced when validating a C# type name or relative subfolder path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScaffoldError {
    EmptyName,
    InvalidPath(String),
    InvalidIdentifier(String),
    ReservedKeyword(String),
}

impl fmt::Display for ScaffoldError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => write!(formatter, "Enter a C# type name."),
            Self::InvalidPath(message) => write!(formatter, "{message}"),
            Self::InvalidIdentifier(name) => write!(
                formatter,
                "Invalid C# identifier '{name}': start with a letter or '_', then letters, digits, or '_'."
            ),
            Self::ReservedKeyword(keyword) => {
                write!(formatter, "'{keyword}' is a reserved C# keyword.")
            }
        }
    }
}

impl std::error::Error for ScaffoldError {}

/// Parsed user input specifying optional nested subdirectories and a validated C# type name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTypeInput {
    pub subdirectories: Vec<String>,
    pub type_name: String,
    pub file_name: String,
}

/// Parses and validates raw input like `OrderService`, `OrderService.cs`, or `Contracts/IOrderService`.
pub fn parse_type_input(raw_input: &str) -> Result<ParsedTypeInput, ScaffoldError> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err(ScaffoldError::EmptyName);
    }

    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(ScaffoldError::InvalidPath(
            "Enter a path relative to the target folder.".to_string(),
        ));
    }
    if normalized.ends_with('/') {
        return Err(ScaffoldError::InvalidPath(
            "Path must end with a C# type name, not '/'.".to_string(),
        ));
    }

    let segments: Vec<&str> = normalized.split('/').collect();
    let Some((raw_leaf, directory_segments)) = segments.split_last() else {
        return Err(ScaffoldError::EmptyName);
    };

    let mut subdirectories = Vec::with_capacity(directory_segments.len());
    for segment in directory_segments {
        validate_subdirectory_segment(segment)?;
        subdirectories.push((*segment).to_string());
    }

    let trimmed_leaf = raw_leaf.trim();
    let type_name = strip_cs_extension(trimmed_leaf);
    validate_csharp_identifier(type_name)?;

    Ok(ParsedTypeInput {
        subdirectories,
        type_name: type_name.to_string(),
        file_name: format!("{type_name}.cs"),
    })
}

fn validate_subdirectory_segment(segment: &str) -> Result<(), ScaffoldError> {
    if segment.is_empty() || segment == "." || segment == ".." {
        return Err(ScaffoldError::InvalidPath(
            "Subfolder path cannot contain empty segments, '.', or '..'.".to_string(),
        ));
    }
    if segment.chars().any(|character| {
        character.is_control() || matches!(character, ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err(ScaffoldError::InvalidPath(format!(
            "Invalid character in subfolder name '{segment}'."
        )));
    }
    Ok(())
}

fn strip_cs_extension(value: &str) -> &str {
    if value.len() >= 3 && value[value.len() - 3..].eq_ignore_ascii_case(".cs") {
        &value[..value.len() - 3]
    } else {
        value
    }
}

fn validate_csharp_identifier(identifier: &str) -> Result<(), ScaffoldError> {
    let mut characters = identifier.chars();
    let Some(first) = characters.next() else {
        return Err(ScaffoldError::EmptyName);
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(ScaffoldError::InvalidIdentifier(identifier.to_string()));
    }
    if is_csharp_keyword(identifier) {
        return Err(ScaffoldError::ReservedKeyword(identifier.to_string()));
    }
    Ok(())
}

fn is_csharp_keyword(identifier: &str) -> bool {
    matches!(
        identifier,
        "abstract"
            | "as"
            | "base"
            | "bool"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "checked"
            | "class"
            | "const"
            | "continue"
            | "decimal"
            | "default"
            | "delegate"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "event"
            | "explicit"
            | "extern"
            | "false"
            | "finally"
            | "fixed"
            | "float"
            | "for"
            | "foreach"
            | "goto"
            | "if"
            | "implicit"
            | "in"
            | "int"
            | "interface"
            | "internal"
            | "is"
            | "lock"
            | "long"
            | "namespace"
            | "new"
            | "null"
            | "object"
            | "operator"
            | "out"
            | "override"
            | "params"
            | "private"
            | "protected"
            | "public"
            | "readonly"
            | "ref"
            | "return"
            | "sbyte"
            | "sealed"
            | "short"
            | "sizeof"
            | "stackalloc"
            | "static"
            | "string"
            | "struct"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "uint"
            | "ulong"
            | "unchecked"
            | "unsafe"
            | "ushort"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "while"
    )
}

/// Converts a folder or project name segment into a valid C# namespace identifier segment.
pub fn sanitize_namespace_segment(segment: &str) -> String {
    let mut sanitized = String::with_capacity(segment.len() + 1);
    for character in segment.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }
    if sanitized
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        sanitized.insert(0, '_');
    }
    sanitized
}

/// Resolves the project's root namespace from `<RootNamespace>`, `<AssemblyName>`, or the `.csproj` stem.
pub fn project_root_namespace(
    project_file_path: &str,
    project_file: Option<&ProjectFile>,
) -> String {
    let raw_root = project_file
        .and_then(|project| usable_ms_property(project.property("RootNamespace")))
        .or_else(|| {
            project_file.and_then(|project| usable_ms_property(project.property("AssemblyName")))
        })
        .unwrap_or_else(|| project_stem(project_file_path));

    sanitize_dotted_namespace(raw_root)
}

fn usable_ms_property(value: Option<&str>) -> Option<&str> {
    let trimmed = value?.trim();
    if trimmed.is_empty() || trimmed.contains("$(") {
        None
    } else {
        Some(trimmed)
    }
}

fn project_stem(project_file_path: &str) -> &str {
    let file_name = project_file_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(project_file_path);
    for suffix in [".csproj", ".fsproj", ".vbproj"] {
        if file_name.len() > suffix.len()
            && file_name[file_name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            return &file_name[..file_name.len() - suffix.len()];
        }
    }
    file_name
}

fn sanitize_dotted_namespace(raw_namespace: &str) -> String {
    raw_namespace
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(sanitize_namespace_segment)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

/// Computes the full namespace by combining `root_namespace` with sanitized folder segments.
pub fn compute_namespace(root_namespace: &str, relative_segments: &[&str]) -> Option<String> {
    let mut parts: Vec<String> = root_namespace
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(sanitize_namespace_segment)
        .filter(|segment| !segment.is_empty())
        .collect();

    for segment in relative_segments {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sanitized = sanitize_namespace_segment(trimmed);
        if !sanitized.is_empty() {
            parts.push(sanitized);
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("."))
    }
}

/// Rendered C# file content together with the initial 0-based cursor line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedCSharpFile {
    pub content: String,
    pub cursor_row: u32,
    pub cursor_column: u32,
}

/// Renders a Rider-style C# source file for `kind` with the cursor positioned inside the body.
pub fn render_csharp_file(
    kind: CSharpTemplateKind,
    type_name: &str,
    namespace: Option<&str>,
    style: NamespaceStyle,
) -> RenderedCSharpFile {
    let declaration = match kind {
        CSharpTemplateKind::Class | CSharpTemplateKind::XunitTestClass => {
            format!("public class {type_name}")
        }
        CSharpTemplateKind::Interface => format!("public interface {type_name}"),
        CSharpTemplateKind::Record => format!("public sealed record {type_name}"),
        CSharpTemplateKind::RecordStruct => format!("public readonly record struct {type_name}"),
        CSharpTemplateKind::Struct => format!("public struct {type_name}"),
        CSharpTemplateKind::Enum => format!("public enum {type_name}"),
        CSharpTemplateKind::StaticClass => format!("public static class {type_name}"),
    };

    let mut lines: Vec<String> = Vec::new();
    if kind == CSharpTemplateKind::XunitTestClass {
        lines.push("using Xunit;".to_string());
        lines.push(String::new());
    }

    let indent = match (namespace, style) {
        (Some(namespace_name), NamespaceStyle::BlockScoped) => {
            lines.push(format!("namespace {namespace_name}"));
            lines.push("{".to_string());
            "    "
        }
        (Some(namespace_name), NamespaceStyle::FileScoped) => {
            lines.push(format!("namespace {namespace_name};"));
            lines.push(String::new());
            ""
        }
        (None, _) => "",
    };

    lines.push(format!("{indent}{declaration}"));
    lines.push(format!("{indent}{{"));
    let (cursor_row, cursor_column) = if kind == CSharpTemplateKind::XunitTestClass {
        lines.push(format!("{indent}    [Fact]"));
        lines.push(format!("{indent}    public void Test1()"));
        lines.push(format!("{indent}    {{"));
        let row = lines.len() as u32;
        let column = (indent.len() + 8) as u32;
        lines.push(format!("{indent}        "));
        lines.push(format!("{indent}    }}"));
        (row, column)
    } else {
        let row = lines.len() as u32;
        let column = (indent.len() + 4) as u32;
        lines.push(format!("{indent}    "));
        (row, column)
    };
    lines.push(format!("{indent}}}"));

    if namespace.is_some() && style == NamespaceStyle::BlockScoped {
        lines.push("}".to_string());
    }

    let mut content = lines.join("\n");
    content.push('\n');

    RenderedCSharpFile {
        content,
        cursor_row,
        cursor_column,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_type_input_accepts_simple_cs_extension_and_nested_paths() {
        assert_eq!(
            parse_type_input("OrderService"),
            Ok(ParsedTypeInput {
                subdirectories: vec![],
                type_name: "OrderService".to_string(),
                file_name: "OrderService.cs".to_string(),
            })
        );
        assert_eq!(
            parse_type_input("  IOrderRepository.cs "),
            Ok(ParsedTypeInput {
                subdirectories: vec![],
                type_name: "IOrderRepository".to_string(),
                file_name: "IOrderRepository.cs".to_string(),
            })
        );
        assert_eq!(
            parse_type_input("Contracts\\V1/OrderDto.CS"),
            Ok(ParsedTypeInput {
                subdirectories: vec!["Contracts".to_string(), "V1".to_string()],
                type_name: "OrderDto".to_string(),
                file_name: "OrderDto.cs".to_string(),
            })
        );
    }

    #[test]
    fn parse_type_input_rejects_empty_invalid_identifiers_keywords_and_traversal() {
        assert_eq!(parse_type_input("   "), Err(ScaffoldError::EmptyName));
        assert!(matches!(
            parse_type_input("123Bad"),
            Err(ScaffoldError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            parse_type_input("class"),
            Err(ScaffoldError::ReservedKeyword(_))
        ));
        assert!(matches!(
            parse_type_input("../Escape"),
            Err(ScaffoldError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_type_input("/AbsName"),
            Err(ScaffoldError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_type_input("Folder/"),
            Err(ScaffoldError::InvalidPath(_))
        ));
    }

    #[test]
    fn root_namespace_and_compute_namespace_follow_msbuild_fallbacks() {
        let with_root = ProjectFile::parse(
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace><AssemblyName>OtherName</AssemblyName></PropertyGroup></Project>"#,
        )
        .unwrap();
        assert_eq!(
            project_root_namespace("src/Billing/Billing.csproj", Some(&with_root)),
            "Acme.Billing"
        );

        let with_assembly = ProjectFile::parse(
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><RootNamespace>$(MSBuildProjectName)</RootNamespace><AssemblyName>My-App.Core</AssemblyName></PropertyGroup></Project>"#,
        )
        .unwrap();
        assert_eq!(
            project_root_namespace("src/Core/Core.csproj", Some(&with_assembly)),
            "My_App.Core"
        );

        assert_eq!(
            project_root_namespace("src/2026App/2026App.csproj", None),
            "_2026App"
        );

        assert_eq!(
            compute_namespace("Acme.Billing", &["Services", "v1-api", ""]),
            Some("Acme.Billing.Services.v1_api".to_string())
        );
        assert_eq!(compute_namespace("", &[]), None);
    }

    #[test]
    fn detect_namespace_style_respects_editorconfig_lang_version_and_sibling_sample() {
        let editorconfig = r#"
root = true

[*.cs]
# preferred setting
csharp_style_namespace_declarations = block_scoped:warning
"#;
        assert_eq!(
            detect_namespace_style(Some(editorconfig), None, Some("namespace Foo;\n")),
            NamespaceStyle::BlockScoped
        );

        let csharp9 = ProjectFile::parse(
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><LangVersion>9.0</LangVersion></PropertyGroup></Project>"#,
        )
        .unwrap();
        assert_eq!(
            detect_namespace_style(None, Some(&csharp9), Some("namespace Foo;\n")),
            NamespaceStyle::BlockScoped
        );

        assert_eq!(
            detect_namespace_style(None, None, Some("// comment\nnamespace Foo.Bar\n{\n}\n")),
            NamespaceStyle::BlockScoped
        );
        assert_eq!(
            detect_namespace_style(None, None, None),
            NamespaceStyle::FileScoped
        );
    }

    #[test]
    fn render_csharp_file_covers_all_templates_and_cursor_positions() {
        for &kind in CSharpTemplateKind::ALL {
            let file_scoped = render_csharp_file(
                kind,
                "SampleType",
                Some("Acme.Core"),
                NamespaceStyle::FileScoped,
            );
            let lines: Vec<&str> = file_scoped.content.lines().collect();
            let cursor_line = lines[file_scoped.cursor_row as usize];
            assert_eq!(cursor_line.len(), file_scoped.cursor_column as usize);
            assert!(cursor_line.chars().all(|character| character == ' '));

            let block_scoped = render_csharp_file(
                kind,
                "SampleType",
                Some("Acme.Core"),
                NamespaceStyle::BlockScoped,
            );
            let block_lines: Vec<&str> = block_scoped.content.lines().collect();
            let block_cursor_line = block_lines[block_scoped.cursor_row as usize];
            assert_eq!(block_cursor_line.len(), block_scoped.cursor_column as usize);
            assert!(block_cursor_line.chars().all(|character| character == ' '));
            assert_eq!(block_scoped.cursor_column, file_scoped.cursor_column + 4);

            let global_ns =
                render_csharp_file(kind, "SampleType", None, NamespaceStyle::FileScoped);
            assert!(!global_ns.content.contains("namespace "));
        }

        let class_file = render_csharp_file(
            CSharpTemplateKind::Class,
            "OrderService",
            Some("Acme.Billing.Services"),
            NamespaceStyle::FileScoped,
        );
        assert_eq!(
            class_file.content,
            "namespace Acme.Billing.Services;\n\npublic class OrderService\n{\n    \n}\n"
        );
        assert_eq!((class_file.cursor_row, class_file.cursor_column), (4, 4));

        let test_file = render_csharp_file(
            CSharpTemplateKind::XunitTestClass,
            "OrderServiceTests",
            Some("Acme.Billing.Tests"),
            NamespaceStyle::BlockScoped,
        );
        assert!(
            test_file
                .content
                .contains("using Xunit;\n\nnamespace Acme.Billing.Tests\n{\n")
        );
        assert!(
            test_file
                .content
                .contains("    public class OrderServiceTests\n")
        );
        assert!(test_file.content.contains(
            "        [Fact]\n        public void Test1()\n        {\n            \n        }\n"
        ));
        assert_eq!((test_file.cursor_row, test_file.cursor_column), (9, 12));
    }
}
