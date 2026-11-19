use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail, ensure};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::xml::{
    attribute, attribute_map, local_name, normalize_path, push_text_event, strip_bom,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFile {
    /// Raw `Sdk` attribute of `<Project>` (for example `Aspire.AppHost.Sdk/13.1.0`), else the name
    /// of the first `<Sdk Name="..."/>` child, else the `Sdk` of the first `<Import Sdk="...">`.
    /// `None` is a classic (non-SDK) project.
    pub sdk: Option<String>,
    /// `TargetFramework`, or `TargetFrameworks` split on `;`. Raw, may hold `$(...)`.
    pub target_frameworks: Vec<String>,
    pub output_type: Option<String>,
    pub is_test_project: bool,
    pub package_references: Vec<PackageReference>,
    /// Normalised relative paths, document order, duplicates kept.
    pub project_references: Vec<String>,
    pub items: Vec<ProjectItem>,
    properties: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageReference {
    pub name: String,
    /// Raw, for example `[7.2.0]`.
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectItem {
    pub kind: ItemKind,
    pub action: ItemAction,
    /// Raw attribute text, `;` separated, backslashes kept.
    pub specification: String,
    /// Raw `Exclude` attribute, meaningful on `Include` items.
    pub exclude: Option<String>,
    pub link: Option<String>,
    /// The item or its `ItemGroup` has a `Condition`.
    pub conditional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    Compile,
    Content,
    /// MSBuild's `None` item type.
    NoneItem,
    EmbeddedResource,
    /// `Page`, `Resource`, `AdditionalFiles` or `ApplicationDefinition`, by element name.
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemAction {
    Include,
    Remove,
    Update,
}

/// MSBuild item type names are case-insensitive.
fn item_kind(element_name: &str) -> Option<ItemKind> {
    let other = |name: &str| Some(ItemKind::Other(name.to_string()));
    match element_name.to_ascii_lowercase().as_str() {
        "compile" => Some(ItemKind::Compile),
        "content" => Some(ItemKind::Content),
        "none" => Some(ItemKind::NoneItem),
        "embeddedresource" => Some(ItemKind::EmbeddedResource),
        "page" => other("Page"),
        "resource" => other("Resource"),
        "additionalfiles" => other("AdditionalFiles"),
        "applicationdefinition" => other("ApplicationDefinition"),
        _ => None,
    }
}

/// What the text of the element being read is stored into when the element closes.
enum Capture {
    Property(String),
    Link(usize),
    PackageVersion,
}

struct PendingPackage {
    name: String,
    version: Option<String>,
    version_from_element: Option<String>,
    version_override: Option<String>,
}

impl PendingPackage {
    fn finish(self) -> PackageReference {
        PackageReference {
            name: self.name,
            version: self
                .version
                .or(self.version_from_element)
                .or(self.version_override),
        }
    }
}

/// The state of one pass over the XML of a project file. Depth 1 holds the groups, depth 2 the
/// properties and items, depth 3 the metadata of an item.
struct ProjectReader {
    project: ProjectFile,
    path: Vec<String>,
    saw_root: bool,
    group_conditional: bool,
    capture: Option<(Capture, usize)>,
    buffer: String,
    current_item: Option<usize>,
    pending_package: Option<PendingPackage>,
}

impl ProjectReader {
    fn start_element(&mut self, start: &BytesStart<'_>, is_empty: bool) -> Result<()> {
        let name = local_name(start);
        let attributes = attribute_map(start)?;
        let has_condition = attribute(&attributes, "Condition").is_some();
        let depth = self.path.len();
        let group = self.path.get(1).cloned();
        match (depth, group.as_deref()) {
            (0, _) => {
                ensure!(!self.saw_root, "more than one root element");
                ensure!(
                    name == "Project",
                    "root element is <{name}>, expected <Project>"
                );
                self.saw_root = true;
                self.project.sdk = attribute(&attributes, "Sdk").map(str::to_string);
            }
            (1, _) => match name.as_str() {
                "Sdk" if self.project.sdk.is_none() => {
                    self.project.sdk = attribute(&attributes, "Name").map(str::to_string);
                }
                "Import" if self.project.sdk.is_none() => {
                    self.project.sdk = attribute(&attributes, "Sdk").map(str::to_string);
                }
                "ItemGroup" | "PropertyGroup" => self.group_conditional = has_condition,
                _ => {}
            },
            (2, Some("PropertyGroup")) => self.start_property(&name, has_condition, is_empty),
            (2, Some("ItemGroup")) => {
                self.current_item = None;
                let conditional = has_condition || self.group_conditional;
                self.start_item(&name, &attributes, conditional, is_empty);
            }
            (3, Some("ItemGroup")) if !is_empty => self.start_item_metadata(&name),
            _ => {}
        }
        if !is_empty {
            self.path.push(name);
        } else if depth == 1 {
            self.group_conditional = false;
        }
        Ok(())
    }

    fn start_property(&mut self, name: &str, has_condition: bool, is_empty: bool) {
        if has_condition || self.group_conditional {
            return;
        }
        if is_empty {
            self.project
                .properties
                .insert(name.to_ascii_lowercase(), String::new());
        } else {
            self.buffer.clear();
            self.capture = Some((Capture::Property(name.to_ascii_lowercase()), 3));
        }
    }

    fn start_item(
        &mut self,
        name: &str,
        attributes: &[(String, String)],
        conditional: bool,
        is_empty: bool,
    ) {
        if let Some(kind) = item_kind(name) {
            let (action, specification) = if let Some(value) = attribute(attributes, "Include") {
                (ItemAction::Include, value)
            } else if let Some(value) = attribute(attributes, "Remove") {
                (ItemAction::Remove, value)
            } else if let Some(value) = attribute(attributes, "Update") {
                (ItemAction::Update, value)
            } else {
                return;
            };
            self.project.items.push(ProjectItem {
                kind,
                action,
                specification: specification.to_string(),
                exclude: attribute(attributes, "Exclude").map(str::to_string),
                link: attribute(attributes, "Link").map(str::to_string),
                conditional,
            });
            self.current_item = Some(self.project.items.len() - 1);
        } else if name.eq_ignore_ascii_case("PackageReference") {
            if let Some(package_name) = attribute(attributes, "Include") {
                let package = PendingPackage {
                    name: package_name.to_string(),
                    version: attribute(attributes, "Version").map(str::to_string),
                    version_from_element: None,
                    version_override: attribute(attributes, "VersionOverride").map(str::to_string),
                };
                if is_empty {
                    self.project.package_references.push(package.finish());
                } else {
                    self.pending_package = Some(package);
                }
            }
        } else if name.eq_ignore_ascii_case("ProjectReference")
            && let Some(include) = attribute(attributes, "Include")
        {
            self.project
                .project_references
                .push(normalize_path(include));
        }
    }

    fn start_item_metadata(&mut self, name: &str) {
        let parent = self.path.last().map(String::as_str);
        if name == "Link"
            && let Some(index) = self.current_item
        {
            self.buffer.clear();
            self.capture = Some((Capture::Link(index), 4));
        } else if name == "Version"
            && parent.is_some_and(|parent| parent.eq_ignore_ascii_case("PackageReference"))
            && self.pending_package.is_some()
        {
            self.buffer.clear();
            self.capture = Some((Capture::PackageVersion, 4));
        }
    }

    fn end_element(&mut self) {
        if let Some((target, capture_length)) = self.capture.take() {
            if self.path.len() == capture_length {
                let value = self.buffer.trim().to_string();
                match target {
                    Capture::Property(name) => {
                        self.project.properties.insert(name, value);
                    }
                    Capture::Link(index) => {
                        if let Some(item) = self.project.items.get_mut(index) {
                            item.link = Some(value);
                        }
                    }
                    Capture::PackageVersion => {
                        if let Some(package) = self.pending_package.as_mut() {
                            package.version_from_element = Some(value);
                        }
                    }
                }
            } else {
                self.capture = Some((target, capture_length));
            }
        }
        let closed = self.path.pop();
        if self.path.len() == 1 {
            self.group_conditional = false;
        }
        if self.path.len() <= 2 {
            self.current_item = None;
        }
        if self.path.len() == 2
            && closed
                .as_deref()
                .is_some_and(|closed| closed.eq_ignore_ascii_case("PackageReference"))
            && let Some(package) = self.pending_package.take()
        {
            self.project.package_references.push(package.finish());
        }
    }

    fn finish(mut self) -> Result<ProjectFile> {
        ensure!(self.saw_root, "no <Project> element");
        if let Some(open) = self.path.last() {
            bail!("unexpected end of file inside <{open}>");
        }
        let project = &mut self.project;
        project.target_frameworks = match project.property("TargetFramework") {
            Some(framework) if !framework.is_empty() => vec![framework.to_string()],
            _ => project
                .property("TargetFrameworks")
                .map(|frameworks| {
                    frameworks
                        .split(';')
                        .map(str::trim)
                        .filter(|framework| !framework.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        };
        project.output_type = project.property("OutputType").map(str::to_string);
        project.is_test_project = match project.property("IsTestProject") {
            Some(value) if value.eq_ignore_ascii_case("true") => true,
            Some(value) if value.eq_ignore_ascii_case("false") => false,
            _ => project
                .package_references
                .iter()
                .any(|package| is_test_package(&package.name)),
        };
        Ok(self.project)
    }
}

impl ProjectFile {
    pub fn parse(text: &str) -> Result<ProjectFile> {
        let mut reader = Reader::from_str(strip_bom(text));
        let mut state = ProjectReader {
            project: ProjectFile {
                sdk: None,
                target_frameworks: Vec::new(),
                output_type: None,
                is_test_project: false,
                package_references: Vec::new(),
                project_references: Vec::new(),
                items: Vec::new(),
                properties: BTreeMap::new(),
            },
            path: Vec::new(),
            saw_root: false,
            group_conditional: false,
            capture: None,
            buffer: String::new(),
            current_item: None,
            pending_package: None,
        };
        loop {
            let event = reader
                .read_event()
                .context("project file is not valid XML")?;
            match &event {
                Event::Start(start) => state.start_element(start, false)?,
                Event::Empty(start) => state.start_element(start, true)?,
                _ => {}
            }
            if let Some((_, capture_length)) = &state.capture
                && state.path.len() == *capture_length
            {
                push_text_event(&mut state.buffer, &event)?;
            }
            match event {
                Event::End(_) => state.end_element(),
                Event::Eof => break,
                _ => {}
            }
        }
        state.finish()
    }

    /// Last unconditional value of an MSBuild property declared in the file. Property names are
    /// case-insensitive.
    pub fn property(&self, name: &str) -> Option<&str> {
        self.properties
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Whether `relative_path` (relative to the project directory, `/` separators) is part of the
    /// project, following MSBuild's evaluation of the default `Compile`, `EmbeddedResource` and
    /// `None` items plus the explicit items.
    ///
    /// `nested_project_directories` is not MSBuild behaviour: MSBuild keeps the files of a project
    /// that lives inside this one's directory. A file tree reads better without them, so callers
    /// pass them in (see [`nested_project_directories`]) and MSBuild's answer stays testable with
    /// an empty list.
    ///
    /// Not modelled: the default `Content` items the Web and Razor SDKs add (json, config, cshtml,
    /// razor, `wwwroot`), and the position of an `<Import Sdk>` among the items.
    pub fn includes(&self, relative_path: &str, nested_project_directories: &[String]) -> bool {
        if relative_path.is_empty()
            || relative_path.starts_with('/')
            || relative_path.starts_with("../")
        {
            return false;
        }
        let lowercase_path = relative_path.to_ascii_lowercase();
        let inside_nested_project = nested_project_directories.iter().any(|directory| {
            lowercase_path
                .strip_prefix(&directory.to_ascii_lowercase())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if inside_nested_project {
            return false;
        }

        let mut kinds = vec![
            ItemKind::Compile,
            ItemKind::Content,
            ItemKind::NoneItem,
            ItemKind::EmbeddedResource,
        ];
        for item in &self.items {
            if !kinds.contains(&item.kind) {
                kinds.push(item.kind.clone());
            }
        }
        kinds
            .iter()
            .any(|kind| self.kind_holds(kind, relative_path))
    }

    fn kind_holds(&self, kind: &ItemKind, relative_path: &str) -> bool {
        let mut held = self.sdk.is_some() && self.default_holds(kind, relative_path);
        for item in self
            .items
            .iter()
            .filter(|item| &item.kind == kind && !item.conditional)
        {
            match item.action {
                ItemAction::Include => {
                    let excluded = item
                        .exclude
                        .as_deref()
                        .is_some_and(|exclude| matches_any(exclude, relative_path));
                    if matches_any(&item.specification, relative_path) && !excluded {
                        held = true;
                    }
                }
                ItemAction::Remove => {
                    if matches_any(&item.specification, relative_path) {
                        held = false;
                    }
                }
                ItemAction::Update => {}
            }
        }
        held
    }

    fn default_holds(&self, kind: &ItemKind, relative_path: &str) -> bool {
        let flag = |name: &str| {
            self.property(name)
                .is_none_or(|value| !value.eq_ignore_ascii_case("false"))
        };
        if !flag("EnableDefaultItems") {
            return false;
        }
        let lowercase = relative_path.to_ascii_lowercase();
        let mut segments = lowercase.rsplit('/');
        let file_name = segments.next().unwrap_or_default();
        let in_dot_directory = segments.any(|segment| segment.starts_with('.'));
        let in_top_level_build_directory =
            lowercase.starts_with("bin/") || lowercase.starts_with("obj/");
        let extension = file_name.rsplit_once('.').map(|(_, extension)| extension);
        let default_excluded = in_top_level_build_directory
            || in_dot_directory
            || file_name == ".ds_store"
            || [".user", ".sln", ".slnx", ".vssscc"]
                .iter()
                .any(|suffix| file_name.ends_with(suffix))
            || extension.is_some_and(|extension| extension.ends_with("proj"))
            || self
                .property("DefaultItemExcludes")
                .is_some_and(|excludes| matches_any(excludes, relative_path));
        if default_excluded {
            return false;
        }
        match (kind, extension) {
            (ItemKind::Compile, Some("cs")) => flag("EnableDefaultCompileItems"),
            (ItemKind::EmbeddedResource, Some("resx")) => {
                flag("EnableDefaultEmbeddedResourceItems")
            }
            (ItemKind::NoneItem, Some("cs" | "resx")) => false,
            (ItemKind::NoneItem, _) => flag("EnableDefaultNoneItems"),
            _ => false,
        }
    }
}

fn is_test_package(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "microsoft.net.test.sdk"
        || name.starts_with("xunit")
        || name.starts_with("nunit")
        || name.starts_with("mstest")
}

fn matches_any(list: &str, relative_path: &str) -> bool {
    list.split(';')
        .map(str::trim)
        .filter(|glob| !glob.is_empty() && !glob.contains("$("))
        .any(|glob| glob_matches(glob, relative_path))
}

/// Directories (relative to this project's directory, `/` separators, no trailing slash) of the
/// OTHER projects that live strictly inside this project's directory. Both inputs are paths
/// relative to the solution directory.
pub fn nested_project_directories(project_path: &str, all_project_paths: &[&str]) -> Vec<String> {
    let project_path = normalize_path(project_path);
    let project_directory = directory_of(&project_path);
    let mut nested: Vec<String> = Vec::new();
    for other_path in all_project_paths {
        let other_path = normalize_path(other_path);
        if other_path == project_path {
            continue;
        }
        let other_directory = directory_of(&other_path);
        let inside = if project_directory.is_empty() {
            Some(other_directory)
        } else {
            strip_prefix_ignore_ascii_case(other_directory, project_directory)
                .and_then(|rest| rest.strip_prefix('/'))
        };
        if let Some(inside) = inside
            && !inside.is_empty()
            && !nested.iter().any(|existing| existing == inside)
        {
            nested.push(inside.to_string());
        }
    }
    nested
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .and_then(|_| text.get(prefix.len()..))
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// MSBuild's glob subset, ASCII case-insensitive. `\` counts as `/`, a leading `./` is dropped,
/// `**` as a whole segment matches any number of segments, `*` and `?` work inside a segment and
/// never cross a `/`, and a trailing `/` means everything below that directory.
pub(crate) fn glob_matches(pattern: &str, relative_path: &str) -> bool {
    let mut pattern = pattern.replace('\\', "/");
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest.to_string();
    }
    if pattern.ends_with('/') {
        pattern.push_str("**");
    }
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = relative_path.split('/').collect();

    let (mut pattern_index, mut path_index) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    loop {
        if path_index == path_segments.len() {
            return pattern_segments
                .iter()
                .skip(pattern_index)
                .all(|segment| *segment == "**");
        }
        let Some(path_segment) = path_segments.get(path_index) else {
            return false;
        };
        match pattern_segments.get(pattern_index) {
            Some(&"**") => {
                backtrack = Some((pattern_index, path_index));
                pattern_index += 1;
            }
            Some(pattern_segment) if segment_matches(pattern_segment, path_segment) => {
                pattern_index += 1;
                path_index += 1;
            }
            _ => match backtrack {
                Some((star_index, star_path_index)) => {
                    pattern_index = star_index + 1;
                    path_index = star_path_index + 1;
                    backtrack = Some((star_index, star_path_index + 1));
                }
                None => return false,
            },
        }
    }
}

/// Wildcard matching with the two-pointer algorithm: linear in practice, quadratic at worst, so
/// patterns like `*a*a*a*b` cannot blow up.
fn segment_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pattern_index, mut text_index) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while let Some(text_char) = text.get(text_index) {
        match pattern.get(pattern_index) {
            Some('*') => {
                backtrack = Some((pattern_index, text_index));
                pattern_index += 1;
            }
            Some('?') => {
                pattern_index += 1;
                text_index += 1;
            }
            Some(pattern_char) if chars_equal(*pattern_char, *text_char) => {
                pattern_index += 1;
                text_index += 1;
            }
            _ => match backtrack {
                Some((star_index, star_text_index)) => {
                    pattern_index = star_index + 1;
                    text_index = star_text_index + 1;
                    backtrack = Some((star_index, star_text_index + 1));
                }
                None => return false,
            },
        }
    }
    pattern
        .iter()
        .skip(pattern_index)
        .all(|character| *character == '*')
}

fn chars_equal(left: char, right: char) -> bool {
    left.eq_ignore_ascii_case(&right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::truncations;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeSet;

    // source for the csproj fixtures: vs-core-api-net11/<Name>/<Name>.csproj (working tree of
    // vs-core-api-net11 on 2026-11-18, uncommitted net11 changes); copied from
    // zed-dotnet-plan/design/fixtures/W0/csproj.<Name>.csproj
    const VENDOR_CORE_API: &str = include_str!("../fixtures/csproj.VendorCoreApi.csproj");
    const UNIT_TEST: &str = include_str!("../fixtures/csproj.VendorSmart.Core.Api.UnitTest.csproj");
    const INTEGRATION_TEST: &str =
        include_str!("../fixtures/csproj.VendorSmart.Core.Api.IntegrationTest.csproj");
    const APP_HOST: &str = include_str!("../fixtures/csproj.VendorSmart.Core.Api.AppHost.csproj");
    const GRID_SYSTEMS: &str =
        include_str!("../fixtures/csproj.GridSystems.Delorean.VendorBR.csproj");
    const COMMON: &str = include_str!("../fixtures/csproj.VendorSmart.Core.Common.csproj");
    const VENDORS: &str = include_str!("../fixtures/csproj.VendorSmart.Core.Vendors.csproj");

    fn parse(text: &str) -> ProjectFile {
        ProjectFile::parse(text).unwrap()
    }

    fn package<'a>(project: &'a ProjectFile, name: &str) -> Option<&'a PackageReference> {
        project
            .package_references
            .iter()
            .find(|package| package.name == name)
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().filter(|line| !line.is_empty()).collect()
    }

    fn members_on_disk<'a>(
        project: &ProjectFile,
        on_disk: &[&'a str],
        nested: &[String],
    ) -> BTreeSet<&'a str> {
        on_disk
            .iter()
            .copied()
            .filter(|path| project.includes(path, nested))
            .collect()
    }

    #[test]
    fn parse_csproj_real_vendorcoreapi() {
        let project = parse(VENDOR_CORE_API);

        assert_eq!(project.sdk.as_deref(), Some("Microsoft.NET.Sdk.Web"));
        assert_eq!(project.target_frameworks, ["net11.0"]);
        assert!(!project.is_test_project);
        assert_eq!(project.package_references.len(), 31);
        assert_eq!(
            package(&project, "Dapper").and_then(|p| p.version.as_deref()),
            Some("2.1.79")
        );
        assert_eq!(
            package(&project, "Scalar.AspNetCore").and_then(|p| p.version.as_deref()),
            Some("2.16.5")
        );
        assert_eq!(project.project_references.len(), 12);
        assert!(
            project.project_references.contains(
                &"../VendorSmart.Core.Administration/VendorSmart.Core.Administration.csproj"
                    .to_string()
            )
        );
        assert_eq!(project.items.len(), 3);
        assert_eq!(project.items[0].kind, ItemKind::EmbeddedResource);
        assert_eq!(project.items[0].action, ItemAction::Include);
        assert_eq!(project.items[0].specification, "Database\\*");
        assert_eq!(project.items[1].kind, ItemKind::NoneItem);
        assert_eq!(project.items[1].action, ItemAction::Include);
        assert_eq!(project.items[1].specification, "..\\.editorconfig");
        assert_eq!(project.items[1].link.as_deref(), Some(".editorconfig"));
        assert_eq!(project.items[2].kind, ItemKind::NoneItem);
        assert_eq!(project.items[2].action, ItemAction::Update);
        assert_eq!(project.items[2].specification, "Images\\no_image.png");
        assert_eq!(project.property("Version"), Some("2.13.30.1215"));
    }

    #[test]
    fn parse_csproj_real_unit_test_project_is_a_test_project() {
        let project = parse(UNIT_TEST);

        assert!(project.is_test_project);
        assert_eq!(
            package(&project, "xunit").and_then(|p| p.version.as_deref()),
            Some("2.9.3")
        );
        assert_eq!(
            package(&project, "FluentAssertions").and_then(|p| p.version.as_deref()),
            Some("[7.2.0]")
        );
        assert_eq!(
            package(&project, "Microsoft.NET.Test.Sdk").and_then(|p| p.version.as_deref()),
            Some("18.7.0")
        );
        assert_eq!(project.project_references.len(), 1);
        assert_eq!(project.package_references.len(), 7);
    }

    #[test]
    fn parse_csproj_real_integration_test_project() {
        let project = parse(INTEGRATION_TEST);

        assert!(project.is_test_project);
        assert_eq!(
            project
                .items
                .iter()
                .filter(|item| item.kind == ItemKind::EmbeddedResource
                    && item.action == ItemAction::Include)
                .count(),
            3
        );
        assert_eq!(project.package_references.len(), 14);
        assert_eq!(project.project_references.len(), 2);
    }

    #[test]
    fn parse_csproj_real_apphost_custom_sdk() {
        let project = parse(APP_HOST);

        assert_eq!(project.sdk.as_deref(), Some("Aspire.AppHost.Sdk/13.1.0"));
        assert_eq!(project.output_type.as_deref(), Some("Exe"));
        assert!(!project.is_test_project);
        assert_eq!(project.package_references.len(), 0);
        assert_eq!(project.project_references.len(), 1);
    }

    #[test]
    fn parse_csproj_real_gridsystems_remove_and_update_items() {
        let project = parse(GRID_SYSTEMS);

        let items: Vec<(ItemKind, ItemAction, &str)> = project
            .items
            .iter()
            .map(|item| (item.kind.clone(), item.action, item.specification.as_str()))
            .collect();
        assert_eq!(
            items,
            [
                (
                    ItemKind::NoneItem,
                    ItemAction::Remove,
                    "EmailTemplate\\*.html"
                ),
                (ItemKind::NoneItem, ItemAction::Remove, "Resources\\*.json"),
                (
                    ItemKind::EmbeddedResource,
                    ItemAction::Include,
                    "Resources\\*.json"
                ),
                (
                    ItemKind::Compile,
                    ItemAction::Update,
                    "Properties\\Resources.Designer.cs"
                ),
                (
                    ItemKind::EmbeddedResource,
                    ItemAction::Update,
                    "Properties\\Resources.resx"
                ),
            ]
        );
        assert_eq!(project.package_references.len(), 10);
    }

    #[test]
    fn parse_csproj_real_common_remove_and_include_pairs() {
        let project = parse(COMMON);

        let count = |kind: ItemKind, action: ItemAction| {
            project
                .items
                .iter()
                .filter(|item| item.kind == kind && item.action == action)
                .count()
        };
        assert_eq!(project.items.len(), 14);
        assert_eq!(count(ItemKind::EmbeddedResource, ItemAction::Include), 2);
        assert_eq!(count(ItemKind::NoneItem, ItemAction::Remove), 11);
        assert_eq!(count(ItemKind::Compile, ItemAction::Remove), 1);
        assert_eq!(project.package_references.len(), 11);
    }

    #[test]
    fn parse_csproj_real_vendors_framework_reference_and_duplicate_project_reference() {
        let project = parse(VENDORS);

        assert_eq!(project.project_references.len(), 7);
        assert_eq!(
            project
                .project_references
                .iter()
                .filter(|reference| reference.as_str()
                    == "../VendorSmart.Core.Common/VendorSmart.Core.Common.csproj")
                .count(),
            2
        );
        assert_eq!(project.package_references.len(), 2);
        assert_eq!(project.items, Vec::new());
    }

    #[test]
    fn parse_csproj_synthetic_target_frameworks_plural() {
        // synthetic
        let project = parse(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFrameworks>net8.0;net11.0;</TargetFrameworks></PropertyGroup></Project>",
        );
        assert_eq!(project.target_frameworks, ["net8.0", "net11.0"]);
    }

    #[test]
    fn parse_csproj_synthetic_package_version_as_child_element() {
        // synthetic
        let project = parse(
            "<Project Sdk=\"x\"><ItemGroup>\
            <PackageReference Include=\"A\"><Version>1.0</Version></PackageReference>\
            <PackageReference Update=\"B\" Version=\"2.0\" />\
            <PackageReference Include=\"C\" />\
            <PackageReference Include=\"D\" VersionOverride=\"4.0\" />\
            <PackageReference Include=\"E\" Version=\"5.0\"></PackageReference>\
            </ItemGroup></Project>",
        );
        let packages: Vec<(&str, Option<&str>)> = project
            .package_references
            .iter()
            .map(|package| (package.name.as_str(), package.version.as_deref()))
            .collect();
        assert_eq!(
            packages,
            [
                ("A", Some("1.0")),
                ("C", None),
                ("D", Some("4.0")),
                ("E", Some("5.0"))
            ]
        );
    }

    #[test]
    fn parse_csproj_synthetic_test_project_detection_table() {
        // synthetic
        let with_package = |package: &str| {
            parse(&format!(
                "<Project Sdk=\"x\"><ItemGroup><PackageReference Include=\"{package}\" Version=\"1\" /></ItemGroup></Project>"
            ))
            .is_test_project
        };
        assert!(with_package("NUnit3TestAdapter"));
        assert!(with_package("MSTest.TestFramework"));
        assert!(with_package("xunit.v3"));
        assert!(with_package("Microsoft.NET.Test.Sdk"));
        assert!(!with_package("Newtonsoft.Json"));
        let explicit = |flag: &str, package: &str| {
            parse(&format!(
                "<Project Sdk=\"x\"><PropertyGroup><IsTestProject>{flag}</IsTestProject></PropertyGroup>{package}</Project>"
            ))
            .is_test_project
        };
        let xunit = "<ItemGroup><PackageReference Include=\"xunit\" Version=\"1\" /></ItemGroup>";
        assert!(!explicit("false", xunit));
        assert!(explicit("true", ""));
    }

    #[test]
    fn parse_csproj_synthetic_link_child_element_and_conditional_items() {
        // synthetic
        let project = parse(
            "<Project Sdk=\"x\">\
            <PropertyGroup><A>1</A><A Condition=\"'$(X)'=='y'\">2</A></PropertyGroup>\
            <PropertyGroup Condition=\"'$(X)'=='y'\"><B>3</B></PropertyGroup>\
            <ItemGroup><Compile Include=\"..\\x.cs\"><Link>L\\x.cs</Link></Compile></ItemGroup>\
            <ItemGroup Condition=\"'$(X)'=='y'\"><Compile Include=\"y.cs\" /></ItemGroup>\
            <ItemGroup><None Include=\"z.txt\" Condition=\"Exists('z.txt')\" /><None Include=\"w.txt\" /></ItemGroup>\
            </Project>",
        );
        assert_eq!(project.items.len(), 4);
        assert_eq!(project.items[0].specification, "..\\x.cs");
        assert_eq!(project.items[0].link.as_deref(), Some("L\\x.cs"));
        assert!(!project.items[0].conditional);
        assert!(project.items[1].conditional);
        assert!(project.items[2].conditional);
        assert!(!project.items[3].conditional);
        assert_eq!(project.property("A"), Some("1"));
        assert_eq!(project.property("B"), None);
    }

    #[test]
    fn parse_csproj_property_and_item_names_are_case_insensitive() {
        // synthetic; the same csproj through `dotnet msbuild -getProperty -getItem` gives
        // TargetFrameworks `net8.0;net11.0`, a PackageReference, a ProjectReference, no
        // `notes.txt` and no `a.cs` (zed-dotnet-plan/reports/W0-round2/msbuild-case)
        let project = parse(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\
            <PropertyGroup><targetframework>net11.0</targetframework>\
            <enabledefaultcompileitems>false</enabledefaultcompileitems>\
            <OUTPUTTYPE>Exe</OUTPUTTYPE></PropertyGroup>\
            <ItemGroup><packagereference Include=\"Foo.Bar\" Version=\"1.0.0\" />\
            <projectreference Include=\"..\\B\\B.csproj\" />\
            <none Remove=\"notes.txt\" /><COMPILE Include=\"x.cs\" /></ItemGroup></Project>",
        );
        assert_eq!(project.target_frameworks, ["net11.0"]);
        assert_eq!(project.property("TargetFramework"), Some("net11.0"));
        assert_eq!(project.output_type.as_deref(), Some("Exe"));
        assert_eq!(project.package_references.len(), 1);
        assert_eq!(project.project_references, ["../B/B.csproj"]);
        assert!(!project.includes("a.cs", &[]));
        assert!(project.includes("x.cs", &[]));
        assert!(!project.includes("notes.txt", &[]));
        assert!(project.includes("other.txt", &[]));
    }

    #[test]
    fn parse_csproj_empty_target_framework_defers_to_target_frameworks() {
        // synthetic; MSBuild multi-targets when `TargetFramework` is empty
        let project = parse(
            "<Project Sdk=\"x\"><PropertyGroup><TargetFramework />\
            <TargetFrameworks>net8.0;net11.0</TargetFrameworks></PropertyGroup></Project>",
        );
        assert_eq!(project.target_frameworks, ["net8.0", "net11.0"]);
        let empty_only = parse(
            "<Project Sdk=\"x\"><PropertyGroup><TargetFramework /></PropertyGroup></Project>",
        );
        assert_eq!(empty_only.target_frameworks, Vec::<String>::new());
    }

    #[test]
    fn parse_csproj_metadata_of_a_later_element_does_not_attach_to_an_empty_item() {
        // synthetic: `<Foo>` is not an item, so its `<Link>` belongs to no item
        let project = parse(
            "<Project Sdk=\"x\"><ItemGroup><Compile Include=\"a.cs\"/>\
            <Foo><Link>x</Link></Foo></ItemGroup></Project>",
        );
        assert_eq!(project.items.len(), 1);
        assert_eq!(project.items[0].link, None);
    }

    #[test]
    fn glob_matching_is_ascii_case_insensitive_only() {
        // synthetic: the doc and the design say ASCII; U+1E9E (capital sharp s) lowercases to
        // U+00DF in Unicode but is not an ASCII letter
        assert!(glob_matches("*.CS", "a.cs"));
        assert!(!glob_matches("stra\u{1e9e}e.cs", "stra\u{df}e.cs"));
        assert!(glob_matches("stra\u{df}e.cs", "STRA\u{df}E.cs"));
    }

    #[test]
    fn nested_project_directories_ignore_the_case_of_solution_paths() {
        // synthetic: slnx paths that differ only by case (macOS and Windows file systems)
        assert_eq!(
            nested_project_directories(
                "src/App/App.csproj",
                &["src/App/App.csproj", "Src/App/Sub/Sub.csproj"]
            ),
            ["Sub"]
        );
        assert_eq!(
            nested_project_directories("src/App/App.csproj", &["SRC/APP2/App2.csproj"]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn parse_csproj_accepts_bom_and_rejects_malformed_input() {
        // synthetic
        assert!(ProjectFile::parse("\u{feff}<Project Sdk=\"x\"/>").is_ok());
        for case in [
            "",
            "hello",
            "<Solution/>",
            "<Project><ItemGroup>",
            "<Project Sdk=\"x\"><PropertyGroup><A>1</B></PropertyGroup></Project>",
            "<Project/><Project/>",
        ] {
            assert!(
                ProjectFile::parse(case).is_err(),
                "expected an error for {case:?}"
            );
        }
        for fixture in [VENDOR_CORE_API, UNIT_TEST, COMMON, GRID_SYSTEMS] {
            for truncated in truncations(fixture, 41) {
                let _ = ProjectFile::parse(truncated);
            }
        }
    }

    macro_rules! real_project {
        ($name:literal, $csproj:expr) => {
            (
                $name,
                $csproj,
                include_str!(concat!(
                    "../fixtures/membership/real/",
                    $name,
                    ".ondisk.txt"
                )),
                include_str!(concat!(
                    "../fixtures/membership/real/",
                    $name,
                    ".members.txt"
                )),
            )
        };
    }

    #[test]
    fn includes_matches_msbuild_for_every_real_project() {
        // source: `dotnet msbuild <proj> -getItem:...` and a walk of the project directory in
        // vs-core-api-net11 (working tree on 2026-11-18, uncommitted net11 changes), see
        // zed-dotnet-plan/design/W0.md 6.1; copied from design/fixtures/W0/membership/real/
        let projects = [
            real_project!("VendorCoreApi", VENDOR_CORE_API),
            real_project!("VendorSmart.Core.Api.UnitTest", UNIT_TEST),
            real_project!("VendorSmart.Core.Api.IntegrationTest", INTEGRATION_TEST),
            real_project!("VendorSmart.Core.Api.AppHost", APP_HOST),
            real_project!("GridSystems.Delorean.VendorBR", GRID_SYSTEMS),
            real_project!("VendorSmart.Core.Common", COMMON),
            real_project!("VendorSmart.Core.Vendors", VENDORS),
        ];
        for (name, csproj, on_disk, members) in projects {
            let project = parse(csproj);
            let expected: BTreeSet<&str> = lines(members)
                .into_iter()
                .filter(|path| !path.starts_with(".."))
                .collect();
            let actual = members_on_disk(&project, &lines(on_disk), &[]);
            let missing: Vec<_> = expected.difference(&actual).collect();
            let extra: Vec<_> = actual.difference(&expected).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "{name}: missing {missing:?}, extra {extra:?}"
            );
            assert!(!expected.is_empty(), "{name}: empty fixture");
        }
    }

    // source: zed-dotnet-plan/design/fixtures/W0/membership/probe/ (synthetic project; MSBuild's
    // answer in expected.msbuild.json)
    const PROBE_APP: &str = include_str!("../fixtures/membership/probe/App.csproj");
    const PROBE_FILES: &str = include_str!("../fixtures/membership/probe/files.txt");
    const PROBE_EXPECTED: &str = include_str!("../fixtures/membership/probe/expected.msbuild.json");

    fn probe_files() -> Vec<&'static str> {
        lines(PROBE_FILES)
            .into_iter()
            .filter_map(|path| path.strip_prefix("App/"))
            .collect()
    }

    #[test]
    fn includes_matches_msbuild_for_probe_project() {
        let project = parse(PROBE_APP);
        let actual = members_on_disk(&project, &probe_files(), &[]);

        let expected_json: serde_json_lenient::Value =
            serde_json_lenient::from_str(PROBE_EXPECTED).unwrap();
        let mut expected = BTreeSet::new();
        for entries in expected_json["Items"].as_object().unwrap().values() {
            for entry in entries.as_array().unwrap() {
                let identity = entry["Identity"].as_str().unwrap();
                if !identity.starts_with("..") {
                    expected.insert(identity);
                }
            }
        }
        assert_eq!(actual, expected);
        assert_eq!(
            actual.iter().copied().collect::<Vec<_>>(),
            [
                "Lower.CS",
                "Models/M.cs",
                "Other/bin/Nested.cs",
                "Program.cs",
                "Sub/Inner.cs",
                "readme.md"
            ]
        );
        for excluded in [
            ".hidden/Hidden.cs",
            ".nested/x/N.cs",
            "bin/Debug/B.cs",
            "obj/O.cs",
            "Gen/Gen.cs",
            "Models/Skip.cs",
            "notes.txt",
            "a.user",
            ".DS_Store",
            "Sub/Sub.csproj",
        ] {
            assert!(
                !project.includes(excluded, &[]),
                "{excluded} should not be a member"
            );
        }
    }

    #[test]
    fn includes_excludes_nested_project_directories() {
        let project = parse(PROBE_APP);
        // D3 in design/W0.md: MSBuild keeps Sub/Inner.cs, the file tree does not
        let nested =
            nested_project_directories("App/App.csproj", &["App/App.csproj", "App/Sub/Sub.csproj"]);

        assert_eq!(nested, ["Sub"]);
        assert!(project.includes("Sub/Inner.cs", &[]));
        assert!(!project.includes("Sub/Inner.cs", &nested));
        assert!(!project.includes("sub/Inner.cs", &nested));
        assert!(project.includes("Subway/Other.cs", &nested));
        assert!(project.includes("Program.cs", &nested));
        assert!(project.includes("Models/M.cs", &nested));
    }

    #[test]
    fn includes_honours_enable_default_item_toggles() {
        // synthetic, measured with `dotnet msbuild -getItem` (design/W0.md 2.3 P5)
        let with = |properties: &str, items: &str| {
            parse(&format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>{properties}</PropertyGroup><ItemGroup>{items}</ItemGroup></Project>"
            ))
        };
        let compile_off = with(
            "<EnableDefaultCompileItems>false</EnableDefaultCompileItems>",
            "",
        );
        assert!(!compile_off.includes("a.cs", &[]));
        assert!(compile_off.includes("b.txt", &[]));
        assert!(compile_off.includes("c.resx", &[]));

        let none_off = with("<EnableDefaultNoneItems>false</EnableDefaultNoneItems>", "");
        assert!(!none_off.includes("b.txt", &[]));
        assert!(none_off.includes("a.cs", &[]));

        let resource_off = with(
            "<EnableDefaultEmbeddedResourceItems>false</EnableDefaultEmbeddedResourceItems>",
            "",
        );
        assert!(!resource_off.includes("c.resx", &[]));
        assert!(resource_off.includes("b.txt", &[]));

        let all_off = with(
            "<EnableDefaultItems>false</EnableDefaultItems>",
            "<Compile Include=\"listed.cs\" />",
        );
        assert!(!all_off.includes("a.cs", &[]));
        assert!(!all_off.includes("b.txt", &[]));
        assert!(!all_off.includes("c.resx", &[]));
        assert!(all_off.includes("listed.cs", &[]));
    }

    #[test]
    fn includes_honours_custom_default_item_excludes() {
        // synthetic, measured (design/W0.md 2.3 P5)
        let project = parse(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>\
            <DefaultItemExcludes>$(DefaultItemExcludes);skip/**;*.gen.cs</DefaultItemExcludes>\
            </PropertyGroup></Project>",
        );
        assert!(!project.includes("skip/s.cs", &[]));
        assert!(!project.includes("x.gen.cs", &[]));
        assert!(project.includes("a.cs", &[]));
    }

    #[test]
    fn includes_rejects_paths_outside_the_project() {
        let project = parse(PROBE_APP);
        assert!(!project.includes("../x.cs", &[]));
        assert!(!project.includes("/abs/x.cs", &[]));
        assert!(!project.includes("", &[]));
    }

    #[test]
    fn glob_matches_msbuild_semantics() {
        // synthetic, rules measured in design/W0.md 2.3 P5
        let cases = [
            ("**/*.cs", "a.cs", true),
            ("**/*.cs", "a/b/c.cs", true),
            ("*.cs", "a/b.cs", false),
            ("*.cs", "b.cs", true),
            ("Database\\*", "Database/x.sql", true),
            ("Database\\*", "Database/sub/x.sql", false),
            ("Gen\\**", "Gen/x/y.cs", true),
            ("Gen\\**", "Gen/x.cs", true),
            ("Gen\\**", "Other/x.cs", false),
            ("a?c.cs", "abc.cs", true),
            ("a?c.cs", "ac.cs", false),
            (
                "email\\templates\\JobCreated.html",
                "Email/Templates/JobCreated.html",
                true,
            ),
            ("dir/", "dir/x/y.cs", true),
            ("dir/", "other/y.cs", false),
            ("./a.cs", "a.cs", true),
            ("", "a.cs", false),
            ("a/**/b.cs", "a/b.cs", true),
            ("a/**/b.cs", "a/x/y/b.cs", true),
            ("a/**/b.cs", "a/x/y/c.cs", false),
            ("**", "a/b/c", true),
            ("*", "a", true),
            ("*", "a/b", false),
            ("*a*b", "xxaxxb", true),
            ("*a*b", "xxaxxc", false),
        ];
        for (pattern, path, expected) in cases {
            assert_eq!(glob_matches(pattern, path), expected, "{pattern} vs {path}");
        }
    }

    #[test]
    fn glob_matches_does_not_blow_up_on_pathological_patterns() {
        // synthetic; time is observed by the test harness, not asserted
        let name = "a".repeat(5_000);
        assert!(!glob_matches("*a*a*a*a*a*a*a*b", &name));
        assert!(!glob_matches(
            "**/**/**/**/*a*a*a*a*b",
            &format!("{name}/{name}")
        ));
    }

    #[test]
    fn nested_project_directories_returns_only_inner_directories() {
        // synthetic
        let all = [
            "src/App/App.csproj",
            "src/App/Sub/Sub.csproj",
            "src/App/Sub/Deeper/Deeper.csproj",
            "src/Sibling/Sibling.csproj",
            "src/App/Same.csproj",
            "src/App2/App2.csproj",
            "src/App2/Inside/Inside.csproj",
        ];
        assert_eq!(
            nested_project_directories("src/App/App.csproj", &all),
            ["Sub", "Sub/Deeper"]
        );
        assert_eq!(
            nested_project_directories("src/Sibling/Sibling.csproj", &all),
            Vec::<String>::new()
        );
        assert_eq!(
            nested_project_directories("src/App2/App2.csproj", &all),
            ["Inside"]
        );
        assert_eq!(
            nested_project_directories(
                "Root.csproj",
                &["Root.csproj", "a/A.csproj", "a/b/B.csproj", "C.csproj"]
            ),
            ["a", "a/b"]
        );
        assert_eq!(
            nested_project_directories("a\\A.csproj", &["a\\b\\B.csproj"]),
            ["b"]
        );
    }

    macro_rules! synthetic_case {
        ($name:literal) => {
            (
                $name,
                include_str!(concat!(
                    "../fixtures/membership/synthetic/",
                    $name,
                    ".csproj"
                )),
                include_str!(concat!(
                    "../fixtures/membership/synthetic/",
                    $name,
                    ".files.txt"
                )),
                include_str!(concat!(
                    "../fixtures/membership/synthetic/",
                    $name,
                    ".members.txt"
                )),
            )
        };
    }

    #[test]
    fn parse_csproj_synthetic_sdk_forms_and_exclude_attribute() {
        // synthetic: zed-dotnet-plan/design/fixtures/W0/membership/synthetic/*.csproj
        let (_, none_remove, _, _) = synthetic_case!("none-remove-keeps-compile");
        let (_, child, _, _) = synthetic_case!("sdk-child-element");
        let (_, import, _, _) = synthetic_case!("sdk-import-form");
        let (_, classic, _, _) = synthetic_case!("classic-non-sdk");
        let (_, exclude, _, _) = synthetic_case!("exclude-attribute-defaults-off");

        assert_eq!(parse(none_remove).sdk.as_deref(), Some("Microsoft.NET.Sdk"));
        assert_eq!(parse(child).sdk.as_deref(), Some("Microsoft.NET.Sdk"));
        assert_eq!(parse(import).sdk.as_deref(), Some("Microsoft.NET.Sdk"));
        assert_eq!(parse(classic).sdk, None);
        let exclude = parse(exclude);
        assert_eq!(exclude.items.len(), 1);
        assert_eq!(exclude.items[0].exclude.as_deref(), Some("a.CS;Skip\\**"));
        assert_eq!(parse(none_remove).items[0].exclude, None);
    }

    #[test]
    fn includes_matches_msbuild_for_every_synthetic_case() {
        // synthetic: MSBuild's answers from zed-dotnet-plan/design/proof/W0/membership_probe.py;
        // the `gap-web-sdk-none-off` case is documented in the design (2.4) and not modelled
        let cases = [
            synthetic_case!("classic-non-sdk"),
            synthetic_case!("sdk-import-form"),
            synthetic_case!("sdk-child-element"),
            synthetic_case!("none-remove-keeps-compile"),
            synthetic_case!("exclude-attribute-defaults-off"),
            synthetic_case!("exclude-attribute-defaults-on"),
            synthetic_case!("document-order-defaults-off"),
            synthetic_case!("document-order-defaults-on"),
            synthetic_case!("cross-kind-membership"),
        ];
        for (name, csproj, files, members) in cases {
            let project = parse(csproj);
            let expected: BTreeSet<&str> = lines(members).into_iter().collect();
            let actual = members_on_disk(&project, &lines(files), &[]);
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn includes_classic_non_sdk_project_lists_only_explicit_items() {
        let (_, csproj, _, _) = synthetic_case!("classic-non-sdk");
        let project = parse(csproj);
        for member in ["Program.cs", "Sub/Listed.cs", "App.config"] {
            assert!(project.includes(member, &[]), "{member}");
        }
        for other in ["Other.cs", "Sub/Unlisted.cs", "notes.txt"] {
            assert!(!project.includes(other, &[]), "{other}");
        }
    }

    #[test]
    fn includes_remove_of_one_kind_does_not_touch_the_default_items_of_another() {
        let (_, csproj, _, _) = synthetic_case!("none-remove-keeps-compile");
        let project = parse(csproj);
        assert!(project.includes("a.cs", &[]));
        assert!(!project.includes("b.cs", &[]));
        assert!(!project.includes("notes.txt", &[]));
        assert!(project.includes("keep.txt", &[]));
    }

    #[test]
    fn includes_applies_items_in_document_order() {
        let (_, off, _, _) = synthetic_case!("document-order-defaults-off");
        let (_, on, _, _) = synthetic_case!("document-order-defaults-on");
        let off = parse(off);
        assert_eq!(
            ["a.cs", "b.cs", "c.cs"].map(|path| off.includes(path, &[])),
            [false, true, false]
        );
        let on = parse(on);
        assert_eq!(
            ["c.cs", "d.cs", "e.cs"].map(|path| on.includes(path, &[])),
            [true, false, true]
        );
    }

    #[test]
    fn includes_exclude_attribute_only_limits_its_own_include_item() {
        let (_, off, _, _) = synthetic_case!("exclude-attribute-defaults-off");
        let (_, on, _, _) = synthetic_case!("exclude-attribute-defaults-on");
        let off = parse(off);
        let off_members: Vec<&str> = [
            "Keep/f.cs",
            "Skip/Deep/g.cs",
            "Skip/e.cs",
            "Skip/h.txt",
            "a.cs",
            "b.cs",
        ]
        .into_iter()
        .filter(|path| off.includes(path, &[]))
        .collect();
        assert_eq!(off_members, ["Keep/f.cs", "b.cs"]);
        let on = parse(on);
        assert!(on.includes("Skip/e.cs", &[]));
        assert!(on.includes("Skip/f.cs", &[]));
    }
}
