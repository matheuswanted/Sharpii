//! NuGet package logic that needs no IO: reading `PackageReference` and Central Package
//! Management files, parsing `dotnet package list` / `dotnet package search` JSON, building the
//! `dotnet package` command lines (with guards against the dangerous shapes) and comparing
//! NuGet versions.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context as _, Result, bail, ensure};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::Deserialize;

use crate::xml::{attribute, attribute_map, local_name, push_text_event, strip_bom};

pub const CENTRAL_PACKAGES_FILE_NAME: &str = "Directory.Packages.props";

// ---------------------------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------------------------

/// A NuGet (SemVer 2 flavoured) version: one to four numeric parts, an optional prerelease label
/// and optional build metadata. Ordering follows NuGet: missing numeric parts count as zero,
/// build metadata is ignored, prerelease labels compare case-insensitively and a prerelease sorts
/// below the same version without one. `Display` gives back the text that was parsed.
#[derive(Debug, Clone)]
pub struct NuGetVersion {
    original: String,
    numbers: [u64; 4],
    prerelease: Vec<PrereleaseIdentifier>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PrereleaseIdentifier {
    /// Numbers sort below text and compare by value.
    Numeric(u64),
    /// Upper-cased: NuGet compares labels with `OrdinalIgnoreCase`, which folds to upper case.
    Text(String),
}

impl NuGetVersion {
    pub fn parse(text: &str) -> Result<NuGetVersion> {
        let original = text.trim();
        ensure!(!original.is_empty(), "version is empty");
        let without_metadata = original.split_once('+').map_or(original, |(core, _)| core);
        let (core, prerelease_text) = match without_metadata.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (without_metadata, None),
        };

        let parts = core.split('.').collect::<Vec<_>>();
        ensure!(
            parts.len() <= 4,
            "version {original:?} has more than four numeric parts"
        );
        let mut numbers = [0u64; 4];
        for (slot, part) in numbers.iter_mut().zip(&parts) {
            ensure!(
                !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()),
                "version {original:?} has a non-numeric part {part:?}"
            );
            *slot = part
                .parse()
                .with_context(|| format!("version {original:?} has a part that is too large"))?;
        }

        let mut prerelease = Vec::new();
        if let Some(prerelease_text) = prerelease_text {
            for identifier in prerelease_text.split('.') {
                ensure!(
                    !identifier.is_empty()
                        && identifier
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
                    "version {original:?} has an invalid prerelease label"
                );
                if identifier.bytes().all(|byte| byte.is_ascii_digit()) {
                    prerelease.push(PrereleaseIdentifier::Numeric(
                        identifier.parse().with_context(|| {
                            format!(
                                "version {original:?} has a prerelease number that is too large"
                            )
                        })?,
                    ));
                } else {
                    prerelease.push(PrereleaseIdentifier::Text(identifier.to_ascii_uppercase()));
                }
            }
        }

        Ok(NuGetVersion {
            original: original.to_string(),
            numbers,
            prerelease,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    pub fn as_str(&self) -> &str {
        &self.original
    }
}

impl FromStr for NuGetVersion {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        NuGetVersion::parse(text)
    }
}

impl fmt::Display for NuGetVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.original)
    }
}

impl PartialEq for NuGetVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for NuGetVersion {}

impl Hash for NuGetVersion {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.numbers.hash(state);
        self.prerelease.hash(state);
    }
}

impl PartialOrd for NuGetVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NuGetVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                // Vec ordering is lexicographic and a shorter label sorts first when it is a
                // prefix of the longer one, which is the SemVer rule.
                (false, false) => self.prerelease.cmp(&other.prerelease),
            }
        })
    }
}

/// Whether `latest` is a newer version than `current`. Text that is not a version (a range such
/// as `[7.2.0]`, a property reference) falls back to "different text".
fn is_newer(latest: &str, current: &str) -> bool {
    match (NuGetVersion::parse(latest), NuGetVersion::parse(current)) {
        (Ok(latest), Ok(current)) => latest > current,
        _ => latest != current,
    }
}

// ---------------------------------------------------------------------------------------------
// Reading project and props files
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemName {
    PackageReference,
    PackageVersion,
    GlobalPackageReference,
}

impl ItemName {
    fn from_element(name: &str) -> Option<ItemName> {
        if name.eq_ignore_ascii_case("PackageReference") {
            Some(ItemName::PackageReference)
        } else if name.eq_ignore_ascii_case("PackageVersion") {
            Some(ItemName::PackageVersion)
        } else if name.eq_ignore_ascii_case("GlobalPackageReference") {
            Some(ItemName::GlobalPackageReference)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScannedItem {
    name: ItemName,
    include: String,
    version: Option<String>,
    version_override: Option<String>,
    conditional: bool,
}

#[derive(Default)]
struct Scan {
    items: Vec<ScannedItem>,
    manage_centrally: Option<String>,
}

enum Capture {
    Version,
    VersionOverride,
    ManageCentrally,
}

/// One pass over a project or props file. Depth 1 holds the groups, depth 2 the items and
/// properties, depth 3 the metadata of an item.
struct Scanner {
    scan: Scan,
    path: Vec<String>,
    saw_root: bool,
    group_conditional: bool,
    pending: Option<ScannedItem>,
    capture: Option<(Capture, usize)>,
    buffer: String,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

impl Scanner {
    fn start_element(&mut self, start: &BytesStart<'_>, is_empty: bool) -> Result<()> {
        let name = local_name(start);
        let attributes = attribute_map(start)?;
        let has_condition = attribute(&attributes, "Condition").is_some();
        let depth = self.path.len();
        let group = self.path.get(1).map(String::as_str);
        match depth {
            0 => {
                ensure!(!self.saw_root, "more than one root element");
                ensure!(
                    name == "Project",
                    "root element is <{name}>, expected <Project>"
                );
                self.saw_root = true;
            }
            1 => self.group_conditional = has_condition,
            2 if group == Some("ItemGroup") => {
                if let Some(item_name) = ItemName::from_element(&name)
                    && let Some(include) = non_empty(attribute(&attributes, "Include"))
                {
                    let item = ScannedItem {
                        name: item_name,
                        include,
                        version: non_empty(attribute(&attributes, "Version")),
                        version_override: non_empty(attribute(&attributes, "VersionOverride")),
                        conditional: has_condition || self.group_conditional,
                    };
                    if is_empty {
                        self.scan.items.push(item);
                    } else {
                        self.pending = Some(item);
                    }
                }
            }
            2 if group == Some("PropertyGroup") => {
                if name.eq_ignore_ascii_case("ManagePackageVersionsCentrally")
                    && !has_condition
                    && !self.group_conditional
                    && !is_empty
                {
                    self.buffer.clear();
                    self.capture = Some((Capture::ManageCentrally, 3));
                }
            }
            3 if self.pending.is_some() && !is_empty => {
                if name == "Version" {
                    self.buffer.clear();
                    self.capture = Some((Capture::Version, 4));
                } else if name == "VersionOverride" {
                    self.buffer.clear();
                    self.capture = Some((Capture::VersionOverride, 4));
                }
            }
            _ => {}
        }
        if !is_empty {
            self.path.push(name);
        } else if depth == 1 {
            self.group_conditional = false;
        }
        Ok(())
    }

    fn end_element(&mut self) {
        if let Some((target, capture_length)) = self.capture.take() {
            if self.path.len() == capture_length {
                let value = non_empty(Some(&self.buffer));
                match target {
                    Capture::ManageCentrally => self.scan.manage_centrally = value,
                    Capture::Version => {
                        if let Some(item) = self.pending.as_mut() {
                            item.version = value.or(item.version.take());
                        }
                    }
                    Capture::VersionOverride => {
                        if let Some(item) = self.pending.as_mut() {
                            item.version_override = value.or(item.version_override.take());
                        }
                    }
                }
            } else {
                self.capture = Some((target, capture_length));
            }
        }
        self.path.pop();
        if self.path.len() == 1 {
            self.group_conditional = false;
        }
        if self.path.len() == 2
            && let Some(item) = self.pending.take()
        {
            self.scan.items.push(item);
        }
    }
}

fn scan_packages(text: &str, kind: &str) -> Result<Scan> {
    let mut reader = Reader::from_str(strip_bom(text));
    let mut scanner = Scanner {
        scan: Scan::default(),
        path: Vec::new(),
        saw_root: false,
        group_conditional: false,
        pending: None,
        capture: None,
        buffer: String::new(),
    };
    loop {
        let event = reader
            .read_event()
            .with_context(|| format!("{kind} is not valid XML"))?;
        match &event {
            Event::Start(start) => scanner.start_element(start, false)?,
            Event::Empty(start) => scanner.start_element(start, true)?,
            _ => {}
        }
        if let Some((_, capture_length)) = &scanner.capture
            && scanner.path.len() == *capture_length
        {
            push_text_event(&mut scanner.buffer, &event)?;
        }
        match event {
            Event::End(_) => scanner.end_element(),
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(scanner.saw_root, "no <Project> element in {kind}");
    if let Some(open) = scanner.path.last() {
        bail!("unexpected end of {kind} inside <{open}>");
    }
    Ok(scanner.scan)
}

fn is_true(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("true")
}

/// A `PackageVersion` or `GlobalPackageReference` entry of a `Directory.Packages.props`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CentralPackageVersion {
    pub id: String,
    /// Raw, for example `[7.2.2]`.
    pub version: Option<String>,
    /// The entry or its `ItemGroup` has a `Condition`.
    pub conditional: bool,
}

/// The package related content of a `Directory.Packages.props`. `Import`s of other props files
/// and `$(...)` property references are not followed: versions stay raw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CentralPackages {
    /// `ManagePackageVersionsCentrally` is `true` in an unconditional property.
    pub manage_versions_centrally: bool,
    pub package_versions: Vec<CentralPackageVersion>,
    /// `GlobalPackageReference` entries: every project gets them, so they are never "unused".
    pub global_package_references: Vec<CentralPackageVersion>,
}

impl CentralPackages {
    pub fn parse(text: &str) -> Result<CentralPackages> {
        let scan = scan_packages(text, "Directory.Packages.props")?;
        let entry = |item: &ScannedItem| CentralPackageVersion {
            id: item.include.clone(),
            version: item.version.clone(),
            conditional: item.conditional,
        };
        Ok(CentralPackages {
            manage_versions_centrally: scan.manage_centrally.as_deref().is_some_and(is_true),
            package_versions: scan
                .items
                .iter()
                .filter(|item| item.name == ItemName::PackageVersion)
                .map(entry)
                .collect(),
            global_package_references: scan
                .items
                .iter()
                .filter(|item| item.name == ItemName::GlobalPackageReference)
                .map(entry)
                .collect(),
        })
    }

    /// The entry for `id` (case-insensitive): the first unconditional one, else the first one.
    pub fn version_of(&self, id: &str) -> Option<&CentralPackageVersion> {
        let mut matching = self
            .package_versions
            .iter()
            .filter(|entry| entry.id.eq_ignore_ascii_case(id));
        let first = matching.next()?;
        if first.conditional {
            Some(matching.find(|entry| !entry.conditional).unwrap_or(first))
        } else {
            Some(first)
        }
    }
}

/// Where the version of a package reference is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    /// `Version` on the reference, in the project file.
    Project,
    /// The `PackageVersion` of the props file.
    Central,
    /// `VersionOverride` on the reference, honoured only under central versions.
    Override,
    /// No version anywhere: the reference does not restore.
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPackage {
    pub id: String,
    /// Raw, may be a range such as `[7.2.2]` or hold `$(...)`.
    pub requested_version: Option<String>,
    pub version_source: VersionSource,
    /// The reference or its `ItemGroup` has a `Condition` (for example per target framework).
    pub conditional: bool,
}

/// The `PackageReference` items of a project file, in document order. A package referenced
/// twice (for example once per target framework) gives two entries. `central` is the nearest
/// `Directory.Packages.props`, when there is one. Central versions apply when the props file
/// turns them on, unless the project sets `ManagePackageVersionsCentrally` itself.
pub fn installed_packages(
    project_text: &str,
    central: Option<&CentralPackages>,
) -> Result<Vec<InstalledPackage>> {
    let scan = scan_packages(project_text, "project file")?;
    let centrally = match scan.manage_centrally.as_deref() {
        Some(value) => is_true(value),
        None => central.is_some_and(|central| central.manage_versions_centrally),
    };
    Ok(scan
        .items
        .iter()
        .filter(|item| item.name == ItemName::PackageReference)
        .map(|item| {
            let central_version = || {
                central
                    .and_then(|central| central.version_of(&item.include))
                    .and_then(|entry| entry.version.clone())
            };
            let (requested_version, version_source) =
                match (centrally, &item.version_override, &item.version) {
                    (true, Some(version), _) => (Some(version.clone()), VersionSource::Override),
                    (_, _, Some(version)) => (Some(version.clone()), VersionSource::Project),
                    (true, None, None) => match central_version() {
                        Some(version) => (Some(version), VersionSource::Central),
                        None => (None, VersionSource::Missing),
                    },
                    (false, _, None) => (None, VersionSource::Missing),
                };
            InstalledPackage {
                id: item.include.clone(),
                requested_version,
                version_source,
                conditional: item.conditional,
            }
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPackages {
    /// Whatever identifies the project to the caller, usually its path.
    pub project: String,
    pub packages: Vec<InstalledPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPackageVersion {
    pub project: String,
    pub version: Option<String>,
}

/// One package id across a solution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUsage {
    /// Spelling of the first project that references it.
    pub id: String,
    /// One entry per project and distinct version, in project order.
    pub projects: Vec<ProjectPackageVersion>,
    /// Projects ask for different versions (a project without a version counts as different).
    pub versions_differ: bool,
}

/// Package id (case-insensitive) to the projects using it, sorted by id.
pub fn merge_solution_packages(projects: &[ProjectPackages]) -> Vec<PackageUsage> {
    let mut usages: BTreeMap<String, PackageUsage> = BTreeMap::new();
    for project in projects {
        for package in &project.packages {
            let usage = usages
                .entry(package.id.to_ascii_lowercase())
                .or_insert_with(|| PackageUsage {
                    id: package.id.clone(),
                    projects: Vec::new(),
                    versions_differ: false,
                });
            let entry = ProjectPackageVersion {
                project: project.project.clone(),
                version: package.requested_version.clone(),
            };
            if !usage.projects.contains(&entry) {
                usage.projects.push(entry);
            }
        }
    }
    let mut usages = usages.into_values().collect::<Vec<_>>();
    for usage in &mut usages {
        let versions = usage
            .projects
            .iter()
            .map(|entry| entry.version.as_deref().map(str::to_ascii_lowercase))
            .collect::<BTreeSet<_>>();
        usage.versions_differ = versions.len() > 1;
    }
    usages
}

/// The `Directory.Packages.props` paths MSBuild would look at for a project, nearest first: the
/// project's own directory, then each parent up to and including `stop_directory`. When the
/// project is not under `stop_directory` the walk goes up to the filesystem root. The caller
/// uses the first one that exists.
pub fn central_props_candidates(project_path: &Path, stop_directory: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut directory = project_path.parent();
    while let Some(current) = directory {
        candidates.push(current.join(CENTRAL_PACKAGES_FILE_NAME));
        if current == stop_directory {
            break;
        }
        directory = current.parent();
    }
    candidates
}

// ---------------------------------------------------------------------------------------------
// Orphans under central versions
// ---------------------------------------------------------------------------------------------

/// Ids of the `PackageVersion` entries no given project references, in file order. Only as
/// reliable as `projects`: pass every project that uses this props file, and know that a
/// reference declared in an imported `.props` or `.targets` file is invisible here.
pub fn unused_central_versions(
    central: &CentralPackages,
    projects: &[ProjectPackages],
) -> Vec<String> {
    let used = projects
        .iter()
        .flat_map(|project| &project.packages)
        .map(|package| package.id.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    central
        .package_versions
        .iter()
        .filter(|entry| !used.contains(&entry.id.to_ascii_lowercase()))
        .filter(|entry| seen.insert(entry.id.to_ascii_lowercase()))
        .map(|entry| entry.id.clone())
        .collect()
}

fn offset(reader: &Reader<&[u8]>) -> Result<usize> {
    usize::try_from(reader.buffer_position()).context("file is too large")
}

/// The props text without the `PackageVersion` entry for `id` (case-insensitive). Every other
/// byte is kept. When the element is alone on its line the whole line goes, newline included;
/// otherwise only the element. Fails when there is no such entry or more than one (for example
/// one per target framework), since the caller has to say which.
pub fn remove_package_version(props_text: &str, id: &str) -> Result<String> {
    let body = strip_bom(props_text);
    let bom_length = props_text.len() - body.len();
    let mut reader = Reader::from_str(body);
    let matches = |start: &BytesStart<'_>| -> Result<bool> {
        if !local_name(start).eq_ignore_ascii_case("PackageVersion") {
            return Ok(false);
        }
        let attributes = attribute_map(start)?;
        Ok(attribute(&attributes, "Include")
            .is_some_and(|include| include.trim().eq_ignore_ascii_case(id)))
    };

    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut depth = 0usize;
    loop {
        let start_offset = offset(&reader)?;
        let event = reader
            .read_event()
            .context("Directory.Packages.props is not valid XML")?;
        let end_offset = offset(&reader)?;
        match &event {
            Event::Start(start) => {
                if open.is_none() && matches(start)? {
                    open = Some((start_offset, depth));
                }
                depth += 1;
            }
            Event::Empty(start) => {
                if open.is_none() && matches(start)? {
                    spans.push((start_offset, end_offset));
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if let Some((open_start, open_depth)) = open
                    && open_depth == depth
                {
                    spans.push((open_start, end_offset));
                    open = None;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let (start, end) = match spans.as_slice() {
        [] => bail!("no PackageVersion entry for {id}"),
        [span] => *span,
        _ => bail!("more than one PackageVersion entry for {id}"),
    };
    let line_start = body
        .get(..start)
        .context("entry offset is not inside the file")?
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let before = body
        .get(line_start..start)
        .context("entry offset is not inside the file")?;
    let after = body
        .get(end..)
        .context("entry offset is not inside the file")?;
    let line_rest_length = after.find('\n').unwrap_or(after.len());
    let line_rest = after.get(..line_rest_length).unwrap_or_default();
    let alone = before
        .chars()
        .all(|character| character == ' ' || character == '\t')
        && line_rest
            .chars()
            .all(|character| matches!(character, ' ' | '\t' | '\r'));
    let (cut_start, cut_end) = if alone {
        let newline = usize::from(line_rest_length < after.len());
        (line_start, end + line_rest_length + newline)
    } else {
        (start, end)
    };
    let mut result = String::with_capacity(props_text.len());
    result.push_str(props_text.get(..bom_length).unwrap_or_default());
    result.push_str(body.get(..cut_start).unwrap_or_default());
    result.push_str(body.get(cut_end..).unwrap_or_default());
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// `dotnet package list --format json`
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Vulnerability {
    pub severity: String,
    #[serde(rename = "advisoryurl")]
    pub advisory_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlternativePackage {
    pub id: String,
    pub version_range: Option<String>,
}

/// A top-level or transitive package of one framework. Which optional fields are set depends on
/// the flags the command ran with.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedPackage {
    pub id: String,
    /// Absent for transitive packages.
    pub requested_version: Option<String>,
    pub resolved_version: Option<String>,
    /// Only with `--outdated`.
    pub latest_version: Option<String>,
    #[serde(default)]
    pub vulnerabilities: Vec<Vulnerability>,
    #[serde(default)]
    pub deprecation_reasons: Vec<String>,
    pub alternative_package: Option<AlternativePackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ListedFramework {
    pub framework: String,
    #[serde(default, rename = "topLevelPackages")]
    pub top_level_packages: Vec<ListedPackage>,
    #[serde(default, rename = "transitivePackages")]
    pub transitive_packages: Vec<ListedPackage>,
}

/// A project that was not restored has no frameworks, or frameworks without packages: that is
/// "nothing known", and a matching entry in `problems` says why.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ListedProject {
    pub path: String,
    #[serde(default)]
    pub frameworks: Vec<ListedFramework>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ListProblem {
    pub project: Option<String>,
    pub level: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PackageListReport {
    pub version: u32,
    #[serde(default)]
    pub parameters: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub problems: Vec<ListProblem>,
    #[serde(default)]
    pub projects: Vec<ListedProject>,
}

pub fn parse_package_list(text: &str) -> Result<PackageListReport> {
    serde_json_lenient::from_str(strip_bom(text))
        .context("`dotnet package list` output is not the expected JSON")
}

/// Everything known about one package of one project, merged over the plain, outdated,
/// vulnerable and deprecated listings and over the project's target frameworks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageStatus {
    pub project: String,
    pub id: String,
    pub requested_version: Option<String>,
    pub resolved_version: Option<String>,
    /// The highest of the `latestVersion`s seen.
    pub latest_version: Option<String>,
    /// Without duplicates (same advisory URL), first seen first.
    pub vulnerabilities: Vec<Vulnerability>,
    pub deprecation_reasons: Vec<String>,
    pub alternative_package: Option<AlternativePackage>,
    /// Only transitive in every listing that mentions it.
    pub is_transitive: bool,
    pub frameworks: Vec<String>,
}

impl PackageStatus {
    /// `latest_version` is newer than what is resolved (else requested).
    pub fn has_update(&self) -> bool {
        match (
            self.latest_version.as_deref(),
            self.resolved_version
                .as_deref()
                .or(self.requested_version.as_deref()),
        ) {
            (Some(latest), Some(current)) => is_newer(latest, current),
            (Some(_), None) => true,
            _ => false,
        }
    }
}

/// One status per project and package id (case-insensitive), in order of first appearance.
pub fn merge_package_status(reports: &[PackageListReport]) -> Vec<PackageStatus> {
    let mut statuses: Vec<PackageStatus> = Vec::new();
    let mut index: BTreeMap<(String, String), usize> = BTreeMap::new();
    for report in reports {
        for project in &report.projects {
            for framework in &project.frameworks {
                let top_level = framework
                    .top_level_packages
                    .iter()
                    .map(|package| (package, false));
                let transitive = framework
                    .transitive_packages
                    .iter()
                    .map(|package| (package, true));
                for (package, is_transitive) in top_level.chain(transitive) {
                    let key = (project.path.clone(), package.id.to_ascii_lowercase());
                    let position = *index.entry(key).or_insert_with(|| {
                        statuses.push(PackageStatus {
                            project: project.path.clone(),
                            id: package.id.clone(),
                            requested_version: None,
                            resolved_version: None,
                            latest_version: None,
                            vulnerabilities: Vec::new(),
                            deprecation_reasons: Vec::new(),
                            alternative_package: None,
                            is_transitive: true,
                            frameworks: Vec::new(),
                        });
                        statuses.len() - 1
                    });
                    if let Some(status) = statuses.get_mut(position) {
                        fold_listed_package(status, package, &framework.framework, is_transitive);
                    }
                }
            }
        }
    }
    statuses
}

fn fold_listed_package(
    status: &mut PackageStatus,
    package: &ListedPackage,
    framework: &str,
    is_transitive: bool,
) {
    status.is_transitive &= is_transitive;
    if !status.frameworks.iter().any(|known| known == framework) {
        status.frameworks.push(framework.to_string());
    }
    if status.requested_version.is_none() {
        status.requested_version = package.requested_version.clone();
    }
    if status.resolved_version.is_none() {
        status.resolved_version = package.resolved_version.clone();
    }
    if let Some(latest) = &package.latest_version
        && status
            .latest_version
            .as_deref()
            .is_none_or(|known| is_newer(latest, known))
    {
        status.latest_version = Some(latest.clone());
    }
    for vulnerability in &package.vulnerabilities {
        if !status
            .vulnerabilities
            .iter()
            .any(|known| known.advisory_url == vulnerability.advisory_url)
        {
            status.vulnerabilities.push(vulnerability.clone());
        }
    }
    for reason in &package.deprecation_reasons {
        if !status.deprecation_reasons.contains(reason) {
            status.deprecation_reasons.push(reason.clone());
        }
    }
    if status.alternative_package.is_none() {
        status.alternative_package = package.alternative_package.clone();
    }
}

// ---------------------------------------------------------------------------------------------
// `dotnet package search --format json`
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPackage {
    /// Private feeds return it lower-cased.
    pub id: String,
    /// A plain search.
    pub latest_version: Option<String>,
    /// An `--exact-match` search: one entry per version.
    pub version: Option<String>,
    pub total_downloads: Option<u64>,
    /// Absent on private feeds.
    pub owners: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchSource {
    pub source_name: String,
    #[serde(default)]
    pub packages: Vec<SearchPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchProblem {
    pub text: String,
    pub problem_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchReport {
    pub version: u32,
    #[serde(default)]
    pub problems: Vec<SearchProblem>,
    #[serde(default)]
    pub search_result: Vec<SearchSource>,
}

pub fn parse_package_search(text: &str) -> Result<SearchReport> {
    serde_json_lenient::from_str(strip_bom(text))
        .context("`dotnet package search` output is not the expected JSON")
}

impl SearchReport {
    /// Versions of `id` (case-insensitive) from an `--exact-match` search, newest first, each
    /// once even when several sources have it. Entries that are not versions are dropped.
    pub fn versions_of(&self, id: &str) -> Vec<NuGetVersion> {
        let mut versions = self
            .search_result
            .iter()
            .flat_map(|source| &source.packages)
            .filter(|package| package.id.eq_ignore_ascii_case(id))
            .filter_map(|package| package.version.as_deref())
            .filter_map(|version| NuGetVersion::parse(version).ok())
            .collect::<Vec<_>>();
        versions.sort_by(|left, right| right.cmp(left));
        versions.dedup();
        versions
    }
}

// ---------------------------------------------------------------------------------------------
// Command lines. Arguments exclude the leading `dotnet`.
// ---------------------------------------------------------------------------------------------

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn checked_package_id(id: &str) -> Result<&str> {
    ensure!(!id.is_empty(), "package id is empty");
    ensure!(
        !id.starts_with('-')
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
        "{id:?} is not a package id"
    );
    Ok(id)
}

fn checked_exact_version(version: &str) -> Result<&str> {
    NuGetVersion::parse(version)
        .with_context(|| format!("{version:?} is not an exact package version"))?;
    Ok(version.trim())
}

fn checked_project(project: &str) -> Result<&str> {
    ensure!(
        !project.starts_with('-') && project.to_ascii_lowercase().ends_with("proj"),
        "{project:?} is not a project file"
    );
    Ok(project)
}

fn checked_value<'a>(what: &str, value: &'a str) -> Result<&'a str> {
    ensure!(
        !value.trim().is_empty() && !value.starts_with('-'),
        "{what} {value:?} is empty or looks like an option"
    );
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddPackage {
    pub id: String,
    pub project: String,
    /// Required: without it, with `--no-restore`, the CLI writes `Version="*"`.
    pub version: String,
    pub prerelease: bool,
    pub source: Option<String>,
    pub no_restore: bool,
}

/// `package add <id> --project <project> --version <version> ...`. Fails for an empty or
/// option-like id, a project that is not a `*proj` file, and a version that is not an exact
/// version (empty, `*`, a range).
pub fn add_arguments(add: &AddPackage) -> Result<Vec<String>> {
    let mut arguments = strings(&["package", "add", checked_package_id(&add.id)?]);
    arguments.extend(strings(&[
        "--project",
        checked_project(&add.project)?,
        "--version",
        checked_exact_version(&add.version)?,
    ]));
    if add.prerelease {
        arguments.push("--prerelease".to_string());
    }
    if let Some(source) = &add.source {
        arguments.extend(strings(&["--source", checked_value("source", source)?]));
    }
    if add.no_restore {
        arguments.push("--no-restore".to_string());
    }
    Ok(arguments)
}

/// One package moved to one version in one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUpdate {
    pub project: String,
    pub id: String,
    pub version: String,
}

/// `package update <id>@<version>... --project <project>`. There is always at least one package
/// and each has a version: a bare `dotnet package update` upgrades everything, majors included.
/// Every update must be for `project`.
pub fn update_arguments(project: &str, updates: &[PackageUpdate]) -> Result<Vec<String>> {
    ensure!(
        !updates.is_empty(),
        "refusing `dotnet package update` without packages: it would upgrade every package"
    );
    let mut arguments = strings(&["package", "update"]);
    for update in updates {
        ensure!(
            update.project == project,
            "update of {} is for {}, not {project}",
            update.id,
            update.project
        );
        arguments.push(format!(
            "{}@{}",
            checked_package_id(&update.id)?,
            checked_exact_version(&update.version)?
        ));
    }
    arguments.extend(strings(&["--project", checked_project(project)?]));
    Ok(arguments)
}

/// `package remove <id> --project <project>`.
pub fn remove_arguments(project: &str, id: &str) -> Result<Vec<String>> {
    Ok(strings(&[
        "package",
        "remove",
        checked_package_id(id)?,
        "--project",
        checked_project(project)?,
    ]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Installed,
    Outdated,
    Vulnerable,
    Deprecated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListQuery {
    /// A project or solution file; `None` leaves it to the working directory.
    pub project: Option<String>,
    pub kind: ListKind,
    pub include_transitive: bool,
    /// Only with `ListKind::Outdated`.
    pub include_prerelease: bool,
    /// Only with an outdated, vulnerable or deprecated listing (the plain one reads no feed).
    pub sources: Vec<String>,
    pub no_restore: bool,
}

/// `package list [--project p] [--outdated|--vulnerable|--deprecated] ... --format json`.
pub fn list_arguments(query: &ListQuery) -> Result<Vec<String>> {
    ensure!(
        !query.include_prerelease || query.kind == ListKind::Outdated,
        "--include-prerelease needs an outdated listing"
    );
    ensure!(
        query.sources.is_empty() || query.kind != ListKind::Installed,
        "--source needs an outdated, vulnerable or deprecated listing"
    );
    let mut arguments = strings(&["package", "list"]);
    if let Some(project) = &query.project {
        arguments.extend(strings(&["--project", checked_value("project", project)?]));
    }
    match query.kind {
        ListKind::Installed => {}
        ListKind::Outdated => arguments.push("--outdated".to_string()),
        ListKind::Vulnerable => arguments.push("--vulnerable".to_string()),
        ListKind::Deprecated => arguments.push("--deprecated".to_string()),
    }
    if query.include_transitive {
        arguments.push("--include-transitive".to_string());
    }
    if query.include_prerelease {
        arguments.push("--include-prerelease".to_string());
    }
    for source in &query.sources {
        arguments.extend(strings(&["--source", checked_value("source", source)?]));
    }
    if query.no_restore {
        arguments.push("--no-restore".to_string());
    }
    arguments.extend(strings(&["--format", "json"]));
    Ok(arguments)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub term: String,
    pub take: Option<u32>,
    pub skip: Option<u32>,
    pub sources: Vec<String>,
    pub prerelease: bool,
    /// The term is a package id and the result lists its versions.
    pub exact_match: bool,
}

/// `package search <term> ... --format json`. `--exact-match` makes the CLI ignore `--take` and
/// `--skip`, so asking for both is an error.
pub fn search_arguments(query: &SearchQuery) -> Result<Vec<String>> {
    ensure!(
        !(query.exact_match && (query.take.is_some() || query.skip.is_some())),
        "--exact-match ignores --take and --skip"
    );
    let mut arguments = strings(&["package", "search"]);
    arguments.push(checked_value("search term", query.term.trim())?.to_string());
    for source in &query.sources {
        arguments.extend(strings(&["--source", checked_value("source", source)?]));
    }
    if let Some(take) = query.take {
        arguments.extend(strings(&["--take", &take.to_string()]));
    }
    if let Some(skip) = query.skip {
        arguments.extend(strings(&["--skip", &skip.to_string()]));
    }
    if query.prerelease {
        arguments.push("--prerelease".to_string());
    }
    if query.exact_match {
        arguments.push("--exact-match".to_string());
    }
    arguments.extend(strings(&["--format", "json"]));
    Ok(arguments)
}

/// The explicit (project, id, version) list for "update all": the top-level packages of an
/// outdated listing whose latest version is newer than the resolved one, to that latest version.
/// With `project` only that project's path, else every project of the report. Transitive
/// packages are left out: `dotnet package update` cannot move them.
pub fn updates_from_outdated(
    report: &PackageListReport,
    project: Option<&str>,
) -> Vec<PackageUpdate> {
    merge_package_status(std::slice::from_ref(report))
        .into_iter()
        .filter(|status| !status.is_transitive)
        .filter(|status| project.is_none_or(|project| status.project == project))
        .filter(PackageStatus::has_update)
        .filter_map(|status| {
            Some(PackageUpdate {
                project: status.project,
                id: status.id,
                version: status.latest_version?,
            })
        })
        .collect()
}

/// One `package update` command per project, in order of first appearance. Fails like
/// `update_arguments`.
pub fn update_commands(updates: &[PackageUpdate]) -> Result<Vec<Vec<String>>> {
    let mut projects: Vec<&str> = Vec::new();
    for update in updates {
        if !projects.contains(&update.project.as_str()) {
            projects.push(&update.project);
        }
    }
    projects
        .into_iter()
        .map(|project| {
            let group = updates
                .iter()
                .filter(|update| update.project == project)
                .cloned()
                .collect::<Vec<_>>();
            update_arguments(project, &group)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Requested versions: plain, pinned, ranges
// ---------------------------------------------------------------------------------------------

/// What the version text of a `PackageReference` or `PackageVersion` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedVersion {
    /// `13.0.1`: a minimum, the CLI's normal output.
    Plain,
    /// `[7.2.2]`: exactly this version, a deliberate pin.
    ExactPin,
    /// `[1.0,2.0)`, `(,3.0]`, `[1.0,)`.
    Range,
    /// `1.*`, `*-*`.
    Floating,
}

impl RequestedVersion {
    /// Everything but a plain version was written on purpose and is not upgraded in bulk.
    pub fn is_pinned(self) -> bool {
        self != RequestedVersion::Plain
    }
}

pub fn classify_requested_version(text: &str) -> RequestedVersion {
    let text = text.trim();
    if text.contains('*') {
        return RequestedVersion::Floating;
    }
    let opens = text.starts_with('[') || text.starts_with('(');
    let closes = text.ends_with(']') || text.ends_with(')');
    if !(opens && closes) {
        return RequestedVersion::Plain;
    }
    if text.starts_with('[') && text.ends_with(']') && !text.contains(',') {
        RequestedVersion::ExactPin
    } else {
        RequestedVersion::Range
    }
}

/// The version as a person reads it: `[7.2.2]` becomes `7.2.2` and build metadata (`+build.694`)
/// is dropped. Ranges and floating versions stay as written, they have no single version.
pub fn display_version(text: &str) -> String {
    let text = text.trim();
    let inner = match classify_requested_version(text) {
        RequestedVersion::ExactPin => text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .map_or(text, str::trim),
        RequestedVersion::Plain => text,
        RequestedVersion::Range | RequestedVersion::Floating => return text.to_string(),
    };
    inner
        .split_once('+')
        .map_or(inner, |(version, _)| version)
        .to_string()
}

// ---------------------------------------------------------------------------------------------
// Did a `dotnet` run work? Exit code AND output.
// ---------------------------------------------------------------------------------------------

/// A line the CLI or MSBuild prints for an error: `error: NU1605: ...`, `error NU1101: ...` or
/// `path(1,2): error CS0103: ...`.
fn is_error_line(line: &str) -> bool {
    let line = line.trim_start();
    let lower = line.to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("error ")
        || lower.contains(": error ")
        || lower.contains(": error:")
}

fn is_failed_restore_line(line: &str) -> bool {
    line.to_ascii_lowercase().contains("failed to restore")
}

/// The text of the first error line, without its `error:` label. Falls back to the
/// "Failed to restore" line.
pub fn first_error_line(lines: &[String]) -> Option<String> {
    let error = lines.iter().find(|line| is_error_line(line)).map(|line| {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let after_label = if lower.starts_with("error") {
            Some("error".len())
        } else {
            lower
                .find(": error")
                .map(|position| position + ": error".len())
        };
        let text = match after_label {
            Some(position) => trimmed[position..].trim_start_matches([':', ' ']),
            None => trimmed,
        };
        text.trim().to_string()
    });
    error.or_else(|| {
        lines
            .iter()
            .find(|line| is_failed_restore_line(line))
            .map(|line| line.trim().to_string())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeOutcome {
    Succeeded,
    /// Exit code 0, yet the output has errors or a failed restore: the project file was changed
    /// (`dotnet package add` writes the reference first) but the packages did not restore.
    RestoreFailed(String),
    /// The command itself failed.
    Failed(String),
}

/// `dotnet package add|update|remove` and `dotnet restore` exit with 0 after an `error: NU1605`
/// restore failure, so the output decides as well.
pub fn change_outcome(lines: &[String], exit_code: Option<i32>) -> ChangeOutcome {
    let error = first_error_line(lines);
    match exit_code {
        Some(0) => match error {
            Some(error) => ChangeOutcome::RestoreFailed(error),
            None => ChangeOutcome::Succeeded,
        },
        Some(code) => ChangeOutcome::Failed(
            error.unwrap_or_else(|| format!("dotnet exited with code {code}")),
        ),
        None => ChangeOutcome::Failed(
            error.unwrap_or_else(|| "dotnet was ended by a signal".to_string()),
        ),
    }
}

/// The JSON document of a `dotnet package list --format json` run in its output lines: from the
/// first line that starts with `{` to the brace that closes it. Lines around it (a warning on
/// stderr, a banner) are ignored.
pub fn extract_json_document(lines: &[String]) -> Option<String> {
    let start = lines
        .iter()
        .position(|line| line.trim_start().starts_with('{'))?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut document = String::new();
    for line in lines.iter().skip(start) {
        for character in line.chars() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    in_string = false;
                }
            } else {
                match character {
                    '"' => in_string = true,
                    '{' => depth += 1,
                    '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        document.push_str(line);
        document.push('\n');
        if depth == 0 && !in_string {
            return Some(document);
        }
    }
    None
}

/// An error `problems` entry that only says a project was not restored: the page shows that as
/// "Restore needed", not as a failed check.
pub fn is_restore_needed_problem(problem: &ListProblem) -> bool {
    problem.text.contains("No assets file was found") || problem.text.contains("Run restore")
}

/// The report of a check, or the message of its failure: no document in the output, an error
/// entry in `problems` that is not "restore needed", or a non-zero exit with nothing explaining
/// it. A missing feed or a failed restore must never read as "nothing to update".
pub fn list_check_report(
    lines: &[String],
    exit_code: Option<i32>,
) -> std::result::Result<PackageListReport, String> {
    let failure_message = |fallback: String| first_error_line(lines).unwrap_or(fallback);
    let exit_text = |code: Option<i32>| match code {
        Some(code) => format!("dotnet exited with code {code}"),
        None => "dotnet was ended by a signal".to_string(),
    };
    let Some(document) = extract_json_document(lines) else {
        let first = lines
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
            .map_or_else(|| exit_text(exit_code), str::to_string);
        return Err(failure_message(first));
    };
    let report =
        parse_package_list(&document).map_err(|error| failure_message(format!("{error:#}")))?;
    let is_error = |problem: &&ListProblem| {
        problem
            .level
            .as_deref()
            .is_none_or(|level| level.eq_ignore_ascii_case("error"))
    };
    if let Some(problem) = report
        .problems
        .iter()
        .filter(is_error)
        .find(|problem| !is_restore_needed_problem(problem))
    {
        let first = problem.text.lines().next().unwrap_or_default().trim();
        return Err(first.to_string());
    }
    let restore_needed = report.problems.iter().any(is_restore_needed_problem);
    if exit_code != Some(0) && !restore_needed {
        return Err(failure_message(exit_text(exit_code)));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const REAL_PROPS: &str = include_str!("fixtures_packages/vs_core_api.Directory.Packages.props");
    const REAL_PROJECT: &str = include_str!("fixtures_packages/VendorCoreApi.csproj");
    const LIST_PLAIN: &str = include_str!("fixtures_packages/list_plain.json");
    const LIST_PLAIN_TRANSITIVE: &str =
        include_str!("fixtures_packages/list_plain_transitive.json");
    const LIST_OUTDATED_SOLUTION: &str =
        include_str!("fixtures_packages/list_outdated_solution.json");
    const LIST_OUTDATED_TRANSITIVE: &str =
        include_str!("fixtures_packages/list_outdated_transitive.json");
    const LIST_VULNERABLE: &str = include_str!("fixtures_packages/list_vulnerable_transitive.json");
    const LIST_DEPRECATED: &str = include_str!("fixtures_packages/list_deprecated.json");
    const LIST_NO_RESTORE: &str = include_str!("fixtures_packages/list_no_restore.json");
    const SEARCH_TERM: &str = include_str!("fixtures_packages/search_term.json");
    const SEARCH_EXACT: &str = include_str!("fixtures_packages/search_exact_match.json");

    const THROWAWAY_PROJECT: &str = "/private/tmp/claude-501/-Users-matheussantos-Projects/0aece2e9-dddd-435c-a27e-78608786f9d9/scratchpad/n0b/p1/p1.csproj";

    fn version(text: &str) -> NuGetVersion {
        NuGetVersion::parse(text).unwrap()
    }

    fn central(text: &str) -> CentralPackages {
        CentralPackages::parse(text).unwrap()
    }

    fn installed(id: &str, version: Option<&str>, source: VersionSource) -> InstalledPackage {
        InstalledPackage {
            id: id.to_string(),
            requested_version: version.map(str::to_string),
            version_source: source,
            conditional: false,
        }
    }

    fn project_packages(project: &str, packages: Vec<InstalledPackage>) -> ProjectPackages {
        ProjectPackages {
            project: project.to_string(),
            packages,
        }
    }

    // -- NuGetVersion ---------------------------------------------------------------------

    #[test]
    fn versions_compare_numerically_not_textually() {
        // synthetic
        assert!(version("1.10.0") > version("1.9.0"));
        assert!(version("2.0.0") > version("1.99.99"));
        assert!(version("1.0.0.1") > version("1.0.0"));
    }

    #[test]
    fn four_part_versions_from_the_outdated_listing_compare() {
        // real: list_outdated_solution.json, AWSSDK.Core 4.1.1.1 -> 4.1.1.2
        assert!(version("4.1.1.2") > version("4.1.1.1"));
        assert!(version("4.1.2.1") > version("4.1.2"));
    }

    #[test]
    fn missing_numeric_parts_count_as_zero() {
        // synthetic
        assert_eq!(version("1.0"), version("1.0.0"));
        assert_eq!(version("1"), version("1.0.0.0"));
        assert!(version("1.1") > version("1.0.0.9"));
    }

    #[test]
    fn prerelease_sorts_below_the_release() {
        // synthetic
        assert!(version("1.0.0-rc.1") < version("1.0.0"));
        assert!(version("1.0.0") < version("1.0.1-alpha"));
    }

    #[test]
    fn prerelease_labels_follow_the_semver_precedence_example() {
        // synthetic, the ordering example of the SemVer 2 specification
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for window in ordered.windows(2) {
            assert!(
                version(window[0]) < version(window[1]),
                "{} < {}",
                window[0],
                window[1]
            );
        }
    }

    #[test]
    fn real_prerelease_label_parses() {
        // real: vs_core_api.Directory.Packages.props, DotNet.Glob 3.2.0-alpha.36
        let glob = version("3.2.0-alpha.36");
        assert!(glob.is_prerelease());
        assert!(glob < version("3.2.0"));
        assert!(glob > version("3.2.0-alpha.9"));
    }

    #[test]
    fn build_metadata_is_ignored() {
        // synthetic
        assert_eq!(version("1.0.0+abc"), version("1.0.0+xyz"));
        assert_eq!(version("1.0.0-beta+1"), version("1.0.0-beta"));
        assert!(!version("1.0.0+abc").is_prerelease());
    }

    #[test]
    fn prerelease_labels_ignore_case() {
        // synthetic
        assert_eq!(version("1.0.0-BETA.1"), version("1.0.0-beta.1"));
        assert!(version("1.0.0-Alpha") < version("1.0.0-beta"));
    }

    #[test]
    fn equal_versions_hash_alike_and_display_keeps_the_text() {
        // synthetic
        use std::collections::HashSet;
        let set = [version("1.0"), version("1.0.0.0")]
            .into_iter()
            .collect::<HashSet<_>>();
        assert_eq!(set.len(), 1);
        assert_eq!(
            version("  1.0.0-RC.1+Build ").to_string(),
            "1.0.0-RC.1+Build"
        );
        assert_eq!(version("1.0").as_str(), "1.0");
        assert_eq!("2.0.0".parse::<NuGetVersion>().unwrap(), version("2.0.0"));
    }

    #[test]
    fn text_that_is_not_a_version_is_rejected() {
        // synthetic
        for text in [
            "",
            "  ",
            "a.b",
            "1..2",
            "1.2.3.4.5",
            "[1.0.0]",
            "[1.0,2.0)",
            "1.*",
            "*",
            "$(Version)",
            "1.0.0-",
            "1.0.0-a..b",
            "99999999999999999999.0",
            "1.0.0-99999999999999999999",
        ] {
            assert!(NuGetVersion::parse(text).is_err(), "{text:?}");
        }
    }

    // -- Central Package Management -------------------------------------------------------

    #[test]
    fn real_props_file_gives_all_entries() {
        // real: vs_core_api.Directory.Packages.props (copy of vs-core-api-dotnet11)
        let props = central(REAL_PROPS);

        assert!(props.manage_versions_centrally);
        assert_eq!(props.package_versions.len(), 73);
        assert!(props.global_package_references.is_empty());
        assert_eq!(
            props
                .version_of("Dapper")
                .and_then(|entry| entry.version.as_deref()),
            Some("2.1.89")
        );
        assert_eq!(
            props
                .version_of("FluentAssertions")
                .and_then(|entry| entry.version.as_deref()),
            Some("[7.2.2]")
        );
        assert_eq!(
            props
                .version_of("DotNet.Glob")
                .and_then(|entry| entry.version.as_deref()),
            Some("3.2.0-alpha.36")
        );
        assert!(
            props
                .package_versions
                .iter()
                .all(|entry| !entry.conditional)
        );
    }

    #[test]
    fn version_lookup_ignores_case_and_misses_unknown_ids() {
        // real: vs_core_api.Directory.Packages.props
        let props = central(REAL_PROPS);

        assert!(props.version_of("DAPPER").is_some());
        assert!(props.version_of("NotThere").is_none());
    }

    #[test]
    fn props_without_the_property_or_with_false_do_not_manage_centrally() {
        // synthetic
        let none = central(
            "<Project><ItemGroup><PackageVersion Include=\"A\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let off = central(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally>false</ManagePackageVersionsCentrally></PropertyGroup></Project>",
        );
        let on_uppercase = central(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally> TRUE </ManagePackageVersionsCentrally></PropertyGroup></Project>",
        );

        assert!(!none.manage_versions_centrally);
        assert_eq!(none.package_versions.len(), 1);
        assert!(!off.manage_versions_centrally);
        assert!(on_uppercase.manage_versions_centrally);
    }

    #[test]
    fn conditional_property_does_not_turn_central_versions_on() {
        // synthetic
        let conditional_property = central(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally Condition=\"'$(X)'==''\">true</ManagePackageVersionsCentrally></PropertyGroup></Project>",
        );
        let conditional_group = central(
            "<Project><PropertyGroup Condition=\"'$(X)'==''\"><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup></Project>",
        );

        assert!(!conditional_property.manage_versions_centrally);
        assert!(!conditional_group.manage_versions_centrally);
    }

    #[test]
    fn global_package_references_and_conditions_are_read() {
        // synthetic
        let props = central(
            r#"<Project>
  <ItemGroup>
    <GlobalPackageReference Include="StyleCop.Analyzers" Version="1.2.0-beta.556" />
  </ItemGroup>
  <ItemGroup Condition="'$(TargetFramework)' == 'net8.0'">
    <PackageVersion Include="Legacy" Version="1.0.0" />
  </ItemGroup>
  <ItemGroup>
    <PackageVersion Include="Legacy" Version="2.0.0" Condition="'$(TargetFramework)' == 'net10.0'" />
    <PackageVersion Include="Legacy" Version="3.0.0" />
    <PackageVersion Include="OnlyConditional" Version="1.0.0" Condition="'$(X)'=='y'" />
    <PackageVersion Include="NoVersion" />
  </ItemGroup>
</Project>"#,
        );

        assert_eq!(props.global_package_references.len(), 1);
        assert_eq!(props.global_package_references[0].id, "StyleCop.Analyzers");
        assert_eq!(props.package_versions.len(), 5);
        assert_eq!(
            props
                .version_of("Legacy")
                .and_then(|entry| entry.version.as_deref()),
            Some("3.0.0")
        );
        assert!(
            props
                .version_of("OnlyConditional")
                .is_some_and(|entry| entry.conditional)
        );
        assert_eq!(
            props
                .version_of("NoVersion")
                .and_then(|entry| entry.version.as_deref()),
            None
        );
    }

    #[test]
    fn props_with_a_bom_and_version_child_elements_parse() {
        // synthetic
        let props = central(
            "\u{feff}<Project><ItemGroup><PackageVersion Include=\"A\"><Version>1.5.0</Version></PackageVersion></ItemGroup></Project>",
        );

        assert_eq!(
            props
                .version_of("A")
                .and_then(|entry| entry.version.as_deref()),
            Some("1.5.0")
        );
    }

    #[test]
    fn malformed_props_are_errors() {
        // synthetic
        assert!(CentralPackages::parse("<Project><ItemGroup>").is_err());
        assert!(CentralPackages::parse("<Other/>").is_err());
        assert!(CentralPackages::parse("").is_err());
        assert!(CentralPackages::parse("not xml <").is_err());
    }

    // -- Installed packages ---------------------------------------------------------------

    #[test]
    fn real_project_takes_every_version_from_the_real_props() {
        // real: VendorCoreApi.csproj and Directory.Packages.props of vs-core-api-dotnet11
        let props = central(REAL_PROPS);

        let packages = installed_packages(REAL_PROJECT, Some(&props)).unwrap();

        assert_eq!(packages.len(), 30);
        assert!(
            packages
                .iter()
                .all(|package| package.version_source == VersionSource::Central
                    && package.requested_version.is_some()
                    && !package.conditional)
        );
        let dapper = packages
            .iter()
            .find(|package| package.id == "Dapper")
            .unwrap();
        assert_eq!(dapper.requested_version.as_deref(), Some("2.1.89"));
        let design = packages
            .iter()
            .find(|package| package.id == "Microsoft.EntityFrameworkCore.Design")
            .unwrap();
        assert_eq!(design.version_source, VersionSource::Central);
    }

    #[test]
    fn real_project_without_the_props_has_missing_versions() {
        // real: VendorCoreApi.csproj
        let packages = installed_packages(REAL_PROJECT, None).unwrap();

        assert_eq!(packages.len(), 30);
        assert!(
            packages
                .iter()
                .all(|package| package.version_source == VersionSource::Missing
                    && package.requested_version.is_none())
        );
    }

    #[test]
    fn version_sources_are_told_apart() {
        // synthetic
        let props = central(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup>\
             <PackageVersion Include=\"Central\" Version=\"1.0.0\"/>\
             <PackageVersion Include=\"Overridden\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let project = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Central" />
    <PackageReference Include="Pinned" Version="3.1.0" />
    <PackageReference Include="Overridden" VersionOverride="9.9.9" />
    <PackageReference Include="ChildOverride"><VersionOverride>8.0.0</VersionOverride></PackageReference>
    <PackageReference Include="ChildVersion"><Version>2.0.0</Version><PrivateAssets>all</PrivateAssets></PackageReference>
    <PackageReference Include="Absent" />
  </ItemGroup>
</Project>"#;

        let packages = installed_packages(project, Some(&props)).unwrap();

        assert_eq!(
            packages,
            vec![
                installed("Central", Some("1.0.0"), VersionSource::Central),
                installed("Pinned", Some("3.1.0"), VersionSource::Project),
                installed("Overridden", Some("9.9.9"), VersionSource::Override),
                installed("ChildOverride", Some("8.0.0"), VersionSource::Override),
                installed("ChildVersion", Some("2.0.0"), VersionSource::Project),
                installed("Absent", None, VersionSource::Missing),
            ]
        );
    }

    #[test]
    fn version_override_is_ignored_without_central_versions() {
        // synthetic
        let props = central(
            "<Project><ItemGroup><PackageVersion Include=\"A\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let project = "<Project><ItemGroup><PackageReference Include=\"A\" VersionOverride=\"2.0.0\" /></ItemGroup></Project>";

        let packages = installed_packages(project, Some(&props)).unwrap();

        assert_eq!(packages, vec![installed("A", None, VersionSource::Missing)]);
    }

    #[test]
    fn project_property_turns_central_versions_off_or_on() {
        // synthetic
        let on = central(
            "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageVersion Include=\"A\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let off = central(
            "<Project><ItemGroup><PackageVersion Include=\"A\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let opt_out = "<Project><PropertyGroup><ManagePackageVersionsCentrally>false</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageReference Include=\"A\" /></ItemGroup></Project>";
        let opt_in = "<Project><PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup><ItemGroup><PackageReference Include=\"A\" /></ItemGroup></Project>";

        assert_eq!(
            installed_packages(opt_out, Some(&on)).unwrap(),
            vec![installed("A", None, VersionSource::Missing)]
        );
        assert_eq!(
            installed_packages(opt_in, Some(&off)).unwrap(),
            vec![installed("A", Some("1.0.0"), VersionSource::Central)]
        );
    }

    #[test]
    fn conditional_references_are_flagged() {
        // synthetic
        let project = r#"<Project>
  <ItemGroup Condition="'$(TargetFramework)' == 'net8.0'">
    <PackageReference Include="ByGroup" Version="1.0.0" />
  </ItemGroup>
  <ItemGroup>
    <PackageReference Include="ByElement" Version="1.0.0" Condition="'$(X)' == 'y'" />
    <PackageReference Include="Plain" Version="1.0.0" />
  </ItemGroup>
  <ItemGroup>
    <PackageReference Include="Plain2" Version="1.0.0" />
  </ItemGroup>
</Project>"#;

        let packages = installed_packages(project, None).unwrap();

        let flags = packages
            .iter()
            .map(|package| (package.id.as_str(), package.conditional))
            .collect::<Vec<_>>();
        assert_eq!(
            flags,
            vec![
                ("ByGroup", true),
                ("ByElement", true),
                ("Plain", false),
                ("Plain2", false)
            ]
        );
    }

    #[test]
    fn a_package_referenced_twice_keeps_both_entries() {
        // synthetic
        let project = r#"<Project>
  <ItemGroup Condition="'$(TargetFramework)' == 'net8.0'"><PackageReference Include="A" Version="1.0.0" /></ItemGroup>
  <ItemGroup Condition="'$(TargetFramework)' == 'net10.0'"><PackageReference Include="A" Version="2.0.0" /></ItemGroup>
</Project>"#;

        let packages = installed_packages(project, None).unwrap();

        assert_eq!(packages.len(), 2);
        assert!(packages.iter().all(|package| package.conditional));
    }

    #[test]
    fn references_in_other_places_and_without_include_are_skipped() {
        // synthetic
        let project = "\u{feff}<Project><Target Name=\"T\"><ItemGroup><PackageReference Include=\"InTarget\" Version=\"1.0.0\"/></ItemGroup></Target>\
                       <ItemGroup><PackageReference Update=\"A\" Version=\"1.0.0\"/><PackageReference Include=\"\" Version=\"1.0.0\"/><Reference Include=\"B\"/></ItemGroup></Project>";

        assert_eq!(installed_packages(project, None).unwrap(), Vec::new());
    }

    #[test]
    fn malformed_project_is_an_error() {
        // synthetic
        assert!(installed_packages("<Project><ItemGroup>", None).is_err());
        assert!(installed_packages("<Nope/>", None).is_err());
    }

    // -- Solution merge -------------------------------------------------------------------

    #[test]
    fn solution_merge_flags_differing_versions() {
        // synthetic
        let projects = vec![
            project_packages(
                "A.csproj",
                vec![
                    installed("Serilog", Some("4.0.0"), VersionSource::Project),
                    installed("Same", Some("1.0.0"), VersionSource::Project),
                ],
            ),
            project_packages(
                "B.csproj",
                vec![
                    installed("serilog", Some("4.1.0"), VersionSource::Project),
                    installed("Same", Some("1.0.0"), VersionSource::Project),
                    installed("OnlyB", None, VersionSource::Missing),
                ],
            ),
        ];

        let usages = merge_solution_packages(&projects);

        let summary = usages
            .iter()
            .map(|usage| {
                (
                    usage.id.as_str(),
                    usage.projects.len(),
                    usage.versions_differ,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            vec![
                ("OnlyB", 1, false),
                ("Same", 2, false),
                ("Serilog", 2, true)
            ]
        );
        assert_eq!(usages[2].projects[1].project, "B.csproj");
        assert_eq!(usages[2].projects[1].version.as_deref(), Some("4.1.0"));
    }

    #[test]
    fn solution_merge_counts_a_missing_version_as_different_and_dedups_a_project() {
        // synthetic
        let projects = vec![
            project_packages(
                "A.csproj",
                vec![
                    installed("X", Some("1.0.0"), VersionSource::Project),
                    installed("X", Some("1.0.0"), VersionSource::Project),
                ],
            ),
            project_packages(
                "B.csproj",
                vec![installed("X", None, VersionSource::Missing)],
            ),
        ];

        let usages = merge_solution_packages(&projects);

        assert_eq!(usages.len(), 1);
        assert_eq!(usages[0].projects.len(), 2);
        assert!(usages[0].versions_differ);
        assert_eq!(merge_solution_packages(&[]), Vec::new());
    }

    #[test]
    fn solution_merge_of_central_projects_never_differs() {
        // real: VendorCoreApi.csproj and Directory.Packages.props of vs-core-api-dotnet11, the
        // same project listed twice stands in for two projects on one props file
        let props = central(REAL_PROPS);
        let packages = installed_packages(REAL_PROJECT, Some(&props)).unwrap();
        let projects = vec![
            project_packages("A", packages.clone()),
            project_packages("B", packages),
        ];

        let usages = merge_solution_packages(&projects);

        assert_eq!(usages.len(), 30);
        assert!(usages.iter().all(|usage| !usage.versions_differ));
    }

    // -- Props path candidates ------------------------------------------------------------

    #[test]
    fn candidates_walk_from_the_project_directory_to_the_stop_directory() {
        // synthetic
        let candidates =
            central_props_candidates(Path::new("/repo/src/Api/Api.csproj"), Path::new("/repo"));

        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/repo/src/Api/Directory.Packages.props"),
                PathBuf::from("/repo/src/Directory.Packages.props"),
                PathBuf::from("/repo/Directory.Packages.props"),
            ]
        );
    }

    #[test]
    fn candidates_for_a_project_in_the_stop_directory_are_just_that_directory() {
        // synthetic
        let candidates =
            central_props_candidates(Path::new("/repo/Api.csproj"), Path::new("/repo"));

        assert_eq!(
            candidates,
            vec![PathBuf::from("/repo/Directory.Packages.props")]
        );
    }

    #[test]
    fn candidates_walk_to_the_root_when_the_project_is_outside_the_stop_directory() {
        // synthetic
        let candidates =
            central_props_candidates(Path::new("/a/b/P.csproj"), Path::new("/elsewhere"));

        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/a/b/Directory.Packages.props"),
                PathBuf::from("/a/Directory.Packages.props"),
                PathBuf::from("/Directory.Packages.props"),
            ]
        );
    }

    #[test]
    fn candidates_for_a_bare_file_name_are_the_current_directory() {
        // synthetic
        let candidates = central_props_candidates(Path::new("P.csproj"), Path::new("/repo"));

        assert_eq!(candidates, vec![PathBuf::from("Directory.Packages.props")]);
    }

    // -- Orphans --------------------------------------------------------------------------

    #[test]
    fn unused_versions_are_the_entries_no_project_references() {
        // synthetic
        let props = central(
            "<Project><ItemGroup>\
             <PackageVersion Include=\"Used\" Version=\"1.0.0\"/>\
             <PackageVersion Include=\"Orphan\" Version=\"1.0.0\"/>\
             <PackageVersion Include=\"Orphan\" Version=\"2.0.0\" Condition=\"'$(X)'=='y'\"/>\
             <PackageVersion Include=\"UsedByOther\" Version=\"1.0.0\"/>\
             <PackageVersion Include=\"Another\" Version=\"1.0.0\"/>\
             </ItemGroup><ItemGroup><GlobalPackageReference Include=\"Analyzer\" Version=\"1.0.0\"/></ItemGroup></Project>",
        );
        let projects = vec![
            project_packages("A", vec![installed("used", None, VersionSource::Central)]),
            project_packages(
                "B",
                vec![installed("UsedByOther", None, VersionSource::Central)],
            ),
        ];

        assert_eq!(
            unused_central_versions(&props, &projects),
            vec!["Orphan".to_string(), "Another".to_string()]
        );
        assert_eq!(
            unused_central_versions(&props, &[]).len(),
            4,
            "global references are never listed, duplicates once"
        );
    }

    #[test]
    fn the_real_project_leaves_most_real_entries_unused() {
        // real: VendorCoreApi.csproj and Directory.Packages.props of vs-core-api-dotnet11, one of
        // the 12 projects of that solution
        let props = central(REAL_PROPS);
        let packages = installed_packages(REAL_PROJECT, Some(&props)).unwrap();

        let unused =
            unused_central_versions(&props, &[project_packages("VendorCoreApi", packages)]);

        assert_eq!(unused.len(), 73 - 30);
        assert!(!unused.contains(&"Dapper".to_string()));
        assert!(unused.contains(&"xunit".to_string()));
    }

    #[test]
    fn removing_an_entry_alone_on_its_line_removes_the_line() {
        // synthetic
        let text = "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"A\" Version=\"1.0.0\" />\n    <PackageVersion Include=\"B\" Version=\"2.0.0\" />\n  </ItemGroup>\n</Project>\n";

        assert_eq!(
            remove_package_version(text, "A").unwrap(),
            "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"B\" Version=\"2.0.0\" />\n  </ItemGroup>\n</Project>\n"
        );
    }

    #[test]
    fn removing_keeps_crlf_line_endings_and_tabs() {
        // synthetic
        let text = "<Project>\r\n\t<ItemGroup>\r\n\t\t<PackageVersion Include=\"a\" Version=\"1.0.0\"/>\r\n\t\t<PackageVersion Include=\"B\" Version=\"2.0.0\"/>\r\n\t</ItemGroup>\r\n</Project>\r\n";

        assert_eq!(
            remove_package_version(text, "A").unwrap(),
            "<Project>\r\n\t<ItemGroup>\r\n\t\t<PackageVersion Include=\"B\" Version=\"2.0.0\"/>\r\n\t</ItemGroup>\r\n</Project>\r\n"
        );
        assert_eq!(
            remove_package_version(text, "B").unwrap(),
            "<Project>\r\n\t<ItemGroup>\r\n\t\t<PackageVersion Include=\"a\" Version=\"1.0.0\"/>\r\n\t</ItemGroup>\r\n</Project>\r\n"
        );
    }

    #[test]
    fn removing_an_entry_that_shares_its_line_removes_only_the_element() {
        // synthetic
        let text = "<Project><ItemGroup>\n  <PackageVersion Include=\"A\" Version=\"1\" /> <PackageVersion Include=\"B\" Version=\"2\" />\n  <PackageVersion Include=\"C\" Version=\"3\" /> <!-- keep -->\n</ItemGroup></Project>";

        assert_eq!(
            remove_package_version(text, "A").unwrap(),
            "<Project><ItemGroup>\n   <PackageVersion Include=\"B\" Version=\"2\" />\n  <PackageVersion Include=\"C\" Version=\"3\" /> <!-- keep -->\n</ItemGroup></Project>"
        );
        assert_eq!(
            remove_package_version(text, "C").unwrap(),
            "<Project><ItemGroup>\n  <PackageVersion Include=\"A\" Version=\"1\" /> <PackageVersion Include=\"B\" Version=\"2\" />\n   <!-- keep -->\n</ItemGroup></Project>"
        );
    }

    #[test]
    fn removing_a_multi_line_entry_removes_all_its_lines() {
        // synthetic
        let text = "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"A\">\n      <Version>1.0.0</Version>\n    </PackageVersion>\n    <PackageVersion Include=\"B\" Version=\"2\" />\n  </ItemGroup>\n</Project>\n";

        assert_eq!(
            remove_package_version(text, "A").unwrap(),
            "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"B\" Version=\"2\" />\n  </ItemGroup>\n</Project>\n"
        );
    }

    #[test]
    fn removing_the_last_line_without_a_newline_and_keeping_a_bom() {
        // synthetic
        let text = "\u{feff}<PackageVersion Include=\"A\" Version=\"1\" />";

        assert_eq!(remove_package_version(text, "A").unwrap(), "\u{feff}");
        let with_bom =
            "\u{feff}<Project>\n  <PackageVersion Include=\"A\" Version=\"1\"/>\n</Project>";
        assert_eq!(
            remove_package_version(with_bom, "A").unwrap(),
            "\u{feff}<Project>\n</Project>"
        );
    }

    #[test]
    fn removing_ignores_a_commented_out_entry() {
        // synthetic
        let text = "<Project>\n  <!-- <PackageVersion Include=\"A\" Version=\"0\" /> -->\n  <PackageVersion Include=\"A\" Version=\"1\" />\n</Project>\n";

        assert_eq!(
            remove_package_version(text, "A").unwrap(),
            "<Project>\n  <!-- <PackageVersion Include=\"A\" Version=\"0\" /> -->\n</Project>\n"
        );
    }

    #[test]
    fn removing_a_missing_or_ambiguous_entry_fails() {
        // synthetic
        let text = "<Project>\n  <PackageVersion Include=\"A\" Version=\"1\" Condition=\"X\"/>\n  <PackageVersion Include=\"A\" Version=\"2\"/>\n</Project>\n";

        assert!(remove_package_version(text, "Nope").is_err());
        assert!(remove_package_version(text, "A").is_err());
        assert!(remove_package_version("<Project>", "A").is_err());
    }

    #[test]
    fn removing_from_the_real_props_changes_exactly_one_line() {
        // real: vs_core_api.Directory.Packages.props
        let line = "    <PackageVersion Include=\"Dapper\" Version=\"2.1.89\" />\n";
        assert!(REAL_PROPS.contains(line));

        let result = remove_package_version(REAL_PROPS, "Dapper").unwrap();

        assert_eq!(result, REAL_PROPS.replacen(line, "", 1));
        assert_eq!(central(&result).package_versions.len(), 72);
    }

    // -- list JSON ------------------------------------------------------------------------

    #[test]
    fn plain_listing_has_requested_and_resolved_versions() {
        // real: list_plain.json, `dotnet package list --format json` on a throwaway project
        let report = parse_package_list(LIST_PLAIN).unwrap();

        assert_eq!(report.version, 1);
        assert_eq!(report.parameters, "");
        assert!(report.sources.is_empty());
        assert!(report.problems.is_empty());
        let framework = &report.projects[0].frameworks[0];
        assert_eq!(framework.framework, "net8.0");
        assert_eq!(framework.top_level_packages.len(), 3);
        assert_eq!(framework.top_level_packages[0].id, "Newtonsoft.Json");
        assert_eq!(
            framework.top_level_packages[0].requested_version.as_deref(),
            Some("12.0.1")
        );
        assert_eq!(
            framework.top_level_packages[0].resolved_version.as_deref(),
            Some("12.0.1")
        );
        assert_eq!(framework.top_level_packages[0].latest_version, None);
        assert!(framework.transitive_packages.is_empty());
    }

    #[test]
    fn transitive_listing_has_packages_without_a_requested_version() {
        // real: list_plain_transitive.json
        let report = parse_package_list(LIST_PLAIN_TRANSITIVE).unwrap();

        let framework = &report.projects[0].frameworks[0];
        assert_eq!(framework.top_level_packages.len(), 3);
        assert!(framework.transitive_packages.len() >= 3);
        let transitive = &framework.transitive_packages[0];
        assert_eq!(transitive.id, "System.Text.Encodings.Web");
        assert_eq!(transitive.requested_version, None);
        assert_eq!(transitive.resolved_version.as_deref(), Some("8.0.0"));
    }

    #[test]
    fn outdated_listing_of_a_solution_has_latest_versions_and_unrestored_projects() {
        // real: list_outdated_solution.json, `--outdated` over a copy of vs-core-api-dotnet11
        let report = parse_package_list(LIST_OUTDATED_SOLUTION).unwrap();

        assert_eq!(report.parameters, "--outdated");
        assert_eq!(report.sources.len(), 2);
        assert!(report.projects.len() > 3);
        let first = &report.projects[0];
        assert!(first.path.ends_with("VendorCoreApi/VendorCoreApi.csproj"));
        let npgsql = first.frameworks[0]
            .top_level_packages
            .iter()
            .find(|package| package.id == "Npgsql")
            .unwrap();
        assert_eq!(npgsql.resolved_version.as_deref(), Some("10.0.3"));
        assert_eq!(npgsql.latest_version.as_deref(), Some("11.0.0"));
        let nothing = report
            .projects
            .iter()
            .find(|project| project.path.ends_with("AppHost.csproj"))
            .unwrap();
        assert!(nothing.frameworks.is_empty());
    }

    #[test]
    fn outdated_transitive_listing_has_latest_versions_for_transitive_packages() {
        // real: list_outdated_transitive.json
        let report = parse_package_list(LIST_OUTDATED_TRANSITIVE).unwrap();

        let framework = &report.projects[0].frameworks[0];
        assert_eq!(framework.top_level_packages.len(), 2);
        assert_eq!(framework.transitive_packages[1].id, "xunit.analyzers");
        assert_eq!(
            framework.transitive_packages[1].latest_version.as_deref(),
            Some("2.3.0")
        );
    }

    #[test]
    fn vulnerable_listing_has_severity_and_advisory_urls() {
        // real: list_vulnerable_transitive.json, Newtonsoft.Json 12.0.1 and System.Text.Json 8.0.0
        let report = parse_package_list(LIST_VULNERABLE).unwrap();

        assert_eq!(report.parameters, "--vulnerable --include-transitive");
        let packages = &report.projects[0].frameworks[0].top_level_packages;
        assert_eq!(packages.len(), 2);
        assert_eq!(
            packages[0].vulnerabilities,
            vec![Vulnerability {
                severity: "High".to_string(),
                advisory_url: "https://github.com/advisories/GHSA-5crp-9r3c-p9vr".to_string(),
            }]
        );
        assert_eq!(packages[1].vulnerabilities.len(), 2);
        assert_eq!(
            packages[1].vulnerabilities[1].advisory_url,
            "https://github.com/advisories/GHSA-8g4q-xg66-9fp4"
        );
    }

    #[test]
    fn deprecated_listing_has_reasons_and_the_alternative() {
        // real: list_deprecated.json, xunit 2.9.3
        let report = parse_package_list(LIST_DEPRECATED).unwrap();

        let package = &report.projects[0].frameworks[0].top_level_packages[0];
        assert_eq!(package.id, "xunit");
        assert_eq!(package.deprecation_reasons, vec!["Legacy".to_string()]);
        assert_eq!(
            package.alternative_package,
            Some(AlternativePackage {
                id: "xunit.v3".to_string(),
                version_range: Some(">= 0.0.0".to_string()),
            })
        );
    }

    #[test]
    fn listing_without_restore_has_a_problem_and_no_frameworks() {
        // real: list_no_restore.json, a project never restored, `--no-restore`
        let report = parse_package_list(LIST_NO_RESTORE).unwrap();

        assert_eq!(report.problems.len(), 1);
        assert_eq!(report.problems[0].level.as_deref(), Some("error"));
        assert!(
            report.problems[0]
                .text
                .starts_with("No assets file was found")
        );
        assert!(
            report.problems[0]
                .project
                .as_deref()
                .is_some_and(|project| project.ends_with("p2.csproj"))
        );
        assert!(report.projects[0].frameworks.is_empty());
    }

    #[test]
    fn list_parser_tolerates_bom_missing_fields_and_rejects_other_json() {
        // synthetic
        let report = parse_package_list(
            "\u{feff}{\"version\":1,\"projects\":[{\"path\":\"p.csproj\",\"frameworks\":[{\"framework\":\"net8.0\"}]}]}",
        )
        .unwrap();

        assert!(
            report.projects[0].frameworks[0]
                .top_level_packages
                .is_empty()
        );
        assert!(
            report.projects[0].frameworks[0]
                .transitive_packages
                .is_empty()
        );
        assert!(parse_package_list("[]").is_err());
        assert!(parse_package_list("").is_err());
        assert!(parse_package_list("{}").is_err());
        assert!(parse_package_list("Determining projects to restore...").is_err());
    }

    // -- status merge ---------------------------------------------------------------------

    #[test]
    fn status_merge_combines_the_four_listings() {
        // real: list_plain_transitive.json, list_outdated_transitive.json,
        // list_vulnerable_transitive.json, list_deprecated.json (same throwaway project)
        let reports = [
            parse_package_list(LIST_PLAIN_TRANSITIVE).unwrap(),
            parse_package_list(LIST_OUTDATED_TRANSITIVE).unwrap(),
            parse_package_list(LIST_VULNERABLE).unwrap(),
            parse_package_list(LIST_DEPRECATED).unwrap(),
        ];

        let statuses = merge_package_status(&reports);

        let find = |id: &str| statuses.iter().find(|status| status.id == id).unwrap();
        let newtonsoft = find("Newtonsoft.Json");
        assert_eq!(newtonsoft.project, THROWAWAY_PROJECT);
        assert_eq!(newtonsoft.requested_version.as_deref(), Some("12.0.1"));
        assert_eq!(newtonsoft.latest_version.as_deref(), Some("13.0.4"));
        assert_eq!(newtonsoft.vulnerabilities.len(), 1);
        assert!(newtonsoft.has_update());
        assert!(!newtonsoft.is_transitive);
        assert_eq!(newtonsoft.frameworks, vec!["net8.0".to_string()]);
        let json = find("System.Text.Json");
        assert_eq!(json.vulnerabilities.len(), 2);
        assert_eq!(json.latest_version.as_deref(), Some("11.0.0"));
        let xunit = find("xunit");
        assert_eq!(xunit.deprecation_reasons, vec!["Legacy".to_string()]);
        assert_eq!(
            xunit
                .alternative_package
                .as_ref()
                .map(|package| package.id.as_str()),
            Some("xunit.v3")
        );
        assert!(!xunit.has_update());
        let encodings = find("System.Text.Encodings.Web");
        assert!(encodings.is_transitive);
        assert_eq!(encodings.latest_version.as_deref(), Some("11.0.0"));
        assert_eq!(
            statuses
                .iter()
                .filter(|status| status.id == "Newtonsoft.Json")
                .count(),
            1
        );
    }

    #[test]
    fn status_merge_unions_frameworks_and_keeps_the_highest_latest_version() {
        // synthetic
        let report = parse_package_list(
            r#"{"version":1,"projects":[{"path":"p.csproj","frameworks":[
              {"framework":"net8.0","topLevelPackages":[{"id":"A","requestedVersion":"1.0.0","resolvedVersion":"1.0.0","latestVersion":"1.5.0",
                "vulnerabilities":[{"severity":"Low","advisoryurl":"u1"}],"deprecationReasons":["Legacy"]}]},
              {"framework":"net10.0","topLevelPackages":[{"id":"a","requestedVersion":"1.0.0","resolvedVersion":"1.0.0","latestVersion":"1.10.0",
                "vulnerabilities":[{"severity":"Low","advisoryurl":"u1"},{"severity":"High","advisoryurl":"u2"}],"deprecationReasons":["Legacy","Other"]}],
                "transitivePackages":[{"id":"T","resolvedVersion":"2.0.0"}]}]}]}"#,
        )
        .unwrap();

        let statuses = merge_package_status(&[report]);

        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].id, "A");
        assert_eq!(statuses[0].latest_version.as_deref(), Some("1.10.0"));
        assert_eq!(statuses[0].vulnerabilities.len(), 2);
        assert_eq!(
            statuses[0].deprecation_reasons,
            vec!["Legacy".to_string(), "Other".to_string()]
        );
        assert_eq!(
            statuses[0].frameworks,
            vec!["net8.0".to_string(), "net10.0".to_string()]
        );
        assert!(statuses[1].is_transitive);
    }

    #[test]
    fn a_package_top_level_in_one_framework_is_not_transitive() {
        // synthetic
        let report = parse_package_list(
            r#"{"version":1,"projects":[{"path":"p.csproj","frameworks":[
              {"framework":"net8.0","transitivePackages":[{"id":"A","resolvedVersion":"1.0.0"}]},
              {"framework":"net10.0","topLevelPackages":[{"id":"A","requestedVersion":"1.0.0","resolvedVersion":"1.0.0"}]}]}]}"#,
        )
        .unwrap();

        let statuses = merge_package_status(&[report]);

        assert_eq!(statuses.len(), 1);
        assert!(!statuses[0].is_transitive);
        assert_eq!(statuses[0].requested_version.as_deref(), Some("1.0.0"));
    }

    #[test]
    fn status_merge_keeps_projects_apart_and_ignores_unrestored_ones() {
        // real: list_outdated_solution.json
        let statuses = merge_package_status(&[parse_package_list(LIST_OUTDATED_SOLUTION).unwrap()]);

        let projects = statuses
            .iter()
            .map(|status| status.project.as_str())
            .collect::<BTreeSet<_>>();
        assert!(projects.len() >= 2);
        assert!(
            statuses
                .iter()
                .all(|status| !status.project.ends_with("AppHost.csproj"))
        );
        assert_eq!(merge_package_status(&[]), Vec::new());
    }

    #[test]
    fn has_update_compares_versions_and_falls_back_to_difference() {
        // synthetic
        let status =
            |requested: Option<&str>, resolved: Option<&str>, latest: Option<&str>| PackageStatus {
                project: "p".to_string(),
                id: "A".to_string(),
                requested_version: requested.map(str::to_string),
                resolved_version: resolved.map(str::to_string),
                latest_version: latest.map(str::to_string),
                vulnerabilities: Vec::new(),
                deprecation_reasons: Vec::new(),
                alternative_package: None,
                is_transitive: false,
                frameworks: Vec::new(),
            };

        assert!(status(None, Some("1.9.0"), Some("1.10.0")).has_update());
        assert!(!status(None, Some("2.0.0"), Some("2.0.0")).has_update());
        assert!(!status(None, Some("2.0.0"), Some("1.0.0")).has_update());
        assert!(!status(None, Some("2.0.0"), None).has_update());
        assert!(status(Some("[7.2.0]"), None, Some("7.3.0")).has_update());
        assert!(status(None, None, Some("1.0.0")).has_update());
    }

    // -- search JSON ----------------------------------------------------------------------

    #[test]
    fn plain_search_has_latest_version_downloads_and_owners() {
        // real: search_term.json, `dotnet package search Newtonsoft.Json --take 2 --format json`
        let report = parse_package_search(SEARCH_TERM).unwrap();

        assert_eq!(report.version, 2);
        assert!(report.problems.is_empty());
        assert_eq!(report.search_result[0].source_name, "nuget.org");
        let packages = &report.search_result[0].packages;
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].id, "Newtonsoft.Json");
        assert_eq!(packages[0].latest_version.as_deref(), Some("13.0.4"));
        assert_eq!(packages[0].total_downloads, Some(10_000_616_498));
        assert_eq!(
            packages[0].owners.as_deref(),
            Some("dotnetfoundation, jamesnk, newtonsoft")
        );
        assert_eq!(packages[0].version, None);
    }

    #[test]
    fn exact_match_search_lists_versions_newest_first() {
        // real: search_exact_match.json (first four versions of Newtonsoft.Json)
        let report = parse_package_search(SEARCH_EXACT).unwrap();

        let packages = &report.search_result[0].packages;
        assert_eq!(packages[0].version.as_deref(), Some("3.5.8"));
        assert_eq!(packages[0].latest_version, None);
        let versions = report
            .versions_of("newtonsoft.json")
            .iter()
            .map(NuGetVersion::to_string)
            .collect::<Vec<_>>();
        assert_eq!(versions, vec!["4.0.3", "4.0.2", "4.0.1", "3.5.8"]);
        assert!(report.versions_of("Other").is_empty());
    }

    #[test]
    fn search_versions_are_deduplicated_across_sources_and_lowercase_ids_match() {
        // synthetic: a private feed returns lower-cased ids and no owners
        let report = parse_package_search(
            r#"{"version":2,"problems":[],"searchResult":[
              {"sourceName":"nuget.org","packages":[{"id":"Acme.Core","version":"1.0.0"},{"id":"Acme.Core","version":"1.1.0-beta"}]},
              {"sourceName":"github","packages":[{"id":"acme.core","version":"1.0.0"},{"id":"acme.core","version":"not a version"}]}]}"#,
        )
        .unwrap();

        let versions = report
            .versions_of("ACME.CORE")
            .iter()
            .map(NuGetVersion::to_string)
            .collect::<Vec<_>>();
        assert_eq!(versions, vec!["1.1.0-beta", "1.0.0"]);
        assert_eq!(report.search_result[1].packages[0].owners, None);
    }

    #[test]
    fn search_problems_and_empty_results_parse() {
        // real: output of `dotnet package search Newtonsoft --source http://127.0.0.1:9/v3/index.json`
        // (an HTTP source is refused), text shortened
        let report = parse_package_search(
            "{\n  \"version\": 2,\n  \"problems\": [\n    {\n      \"text\": \"You are running the \\u0027search\\u0027 operation with an \\u0027HTTP\\u0027 source\",\n      \"problemType\": \"Error\"\n    }\n  ],\n  \"searchResult\": []\n}",
        )
        .unwrap();

        assert_eq!(report.problems[0].problem_type.as_deref(), Some("Error"));
        assert!(report.problems[0].text.contains("'search'"));
        assert!(report.search_result.is_empty());
        assert!(parse_package_search("nope").is_err());
    }

    // -- add / update / remove ------------------------------------------------------------

    fn add(id: &str, version: &str) -> AddPackage {
        AddPackage {
            id: id.to_string(),
            project: "/r/App/App.csproj".to_string(),
            version: version.to_string(),
            prerelease: false,
            source: None,
            no_restore: false,
        }
    }

    #[test]
    fn add_builds_the_arguments_the_help_describes() {
        // synthetic, flags checked against `dotnet package add --help` (SDK 11.0.100)
        assert_eq!(
            add_arguments(&add("Newtonsoft.Json", "13.0.4")).unwrap(),
            strings(&[
                "package",
                "add",
                "Newtonsoft.Json",
                "--project",
                "/r/App/App.csproj",
                "--version",
                "13.0.4"
            ])
        );
        let mut full = add("Serilog", "4.3.0-dev-02358");
        full.prerelease = true;
        full.source = Some("https://api.nuget.org/v3/index.json".to_string());
        full.no_restore = true;
        assert_eq!(
            add_arguments(&full).unwrap(),
            strings(&[
                "package",
                "add",
                "Serilog",
                "--project",
                "/r/App/App.csproj",
                "--version",
                "4.3.0-dev-02358",
                "--prerelease",
                "--source",
                "https://api.nuget.org/v3/index.json",
                "--no-restore"
            ])
        );
    }

    #[test]
    fn add_refuses_a_missing_or_floating_version() {
        // synthetic
        for version in ["", "  ", "*", "1.*", "[1.0.0]", "latest", "-1.0.0"] {
            assert!(add_arguments(&add("A", version)).is_err(), "{version:?}");
        }
    }

    #[test]
    fn add_refuses_bad_ids_projects_and_sources() {
        // synthetic
        for id in ["", "--version", "-x", "A B", "A@1.0.0", "A;B", "a/b"] {
            assert!(add_arguments(&add(id, "1.0.0")).is_err(), "{id:?}");
        }
        let mut project = add("A", "1.0.0");
        for bad in ["", "--help", "/r/App", "/r/App/App.sln"] {
            project.project = bad.to_string();
            assert!(add_arguments(&project).is_err(), "{bad:?}");
        }
        let mut source = add("A", "1.0.0");
        for bad in ["", "--configfile"] {
            source.source = Some(bad.to_string());
            assert!(add_arguments(&source).is_err(), "{bad:?}");
        }
        let mut fsharp = add("A", "1.0.0");
        fsharp.project = "App.FSPROJ".to_string();
        assert!(add_arguments(&fsharp).is_ok());
    }

    fn update(project: &str, id: &str, version: &str) -> PackageUpdate {
        PackageUpdate {
            project: project.to_string(),
            id: id.to_string(),
            version: version.to_string(),
        }
    }

    #[test]
    fn update_names_each_package_with_its_version() {
        // synthetic, shape checked against `dotnet package update --help` (SDK 11.0.100) and a
        // real `dotnet package update Newtonsoft.Json@13.0.4 --project p2.csproj` run
        assert_eq!(
            update_arguments("/r/A.csproj", &[update("/r/A.csproj", "Dapper", "2.1.100")]).unwrap(),
            strings(&[
                "package",
                "update",
                "Dapper@2.1.100",
                "--project",
                "/r/A.csproj"
            ])
        );
        assert_eq!(
            update_arguments(
                "/r/A.csproj",
                &[
                    update("/r/A.csproj", "Dapper", "2.1.100"),
                    update("/r/A.csproj", "Npgsql", "11.0.0-rc.1")
                ]
            )
            .unwrap(),
            strings(&[
                "package",
                "update",
                "Dapper@2.1.100",
                "Npgsql@11.0.0-rc.1",
                "--project",
                "/r/A.csproj"
            ])
        );
    }

    #[test]
    fn update_refuses_the_shapes_that_upgrade_everything() {
        // synthetic
        assert!(update_arguments("/r/A.csproj", &[]).is_err());
        assert!(update_arguments("/r/A.csproj", &[update("/r/A.csproj", "Dapper", "")]).is_err());
        assert!(update_arguments("/r/A.csproj", &[update("/r/A.csproj", "", "1.0.0")]).is_err());
        assert!(update_arguments("/r/A.csproj", &[update("/r/A.csproj", "Dapper", "*")]).is_err());
        assert!(
            update_arguments(
                "/r/A.csproj",
                &[update("/r/A.csproj", "--vulnerable", "1.0.0")]
            )
            .is_err()
        );
        assert!(
            update_arguments("/r/A.csproj", &[update("/r/A.csproj", "A@1.0.0", "1.0.0")]).is_err()
        );
        assert!(
            update_arguments("/r/A.csproj", &[update("/r/B.csproj", "Dapper", "1.0.0")]).is_err()
        );
        assert!(update_arguments("/r", &[update("/r", "Dapper", "1.0.0")]).is_err());
    }

    #[test]
    fn remove_builds_the_arguments_and_guards() {
        // synthetic, flags checked against `dotnet package remove --help` (SDK 11.0.100)
        assert_eq!(
            remove_arguments("/r/A.csproj", "Dapper").unwrap(),
            strings(&["package", "remove", "Dapper", "--project", "/r/A.csproj"])
        );
        assert!(remove_arguments("/r/A.csproj", "").is_err());
        assert!(remove_arguments("/r/A.csproj", "-h").is_err());
        assert!(remove_arguments("", "Dapper").is_err());
    }

    // -- list / search arguments ----------------------------------------------------------

    fn list(kind: ListKind) -> ListQuery {
        ListQuery {
            project: None,
            kind,
            include_transitive: false,
            include_prerelease: false,
            sources: Vec::new(),
            no_restore: false,
        }
    }

    #[test]
    fn list_arguments_cover_the_four_kinds() {
        // synthetic, flags checked against `dotnet package list --help` (SDK 11.0.100)
        assert_eq!(
            list_arguments(&list(ListKind::Installed)).unwrap(),
            strings(&["package", "list", "--format", "json"])
        );
        assert_eq!(
            list_arguments(&list(ListKind::Outdated)).unwrap(),
            strings(&["package", "list", "--outdated", "--format", "json"])
        );
        assert_eq!(
            list_arguments(&list(ListKind::Vulnerable)).unwrap(),
            strings(&["package", "list", "--vulnerable", "--format", "json"])
        );
        assert_eq!(
            list_arguments(&list(ListKind::Deprecated)).unwrap(),
            strings(&["package", "list", "--deprecated", "--format", "json"])
        );
    }

    #[test]
    fn list_arguments_with_every_option() {
        // synthetic
        let query = ListQuery {
            project: Some("/r/App.sln".to_string()),
            kind: ListKind::Outdated,
            include_transitive: true,
            include_prerelease: true,
            sources: vec!["https://api.nuget.org/v3/index.json".to_string()],
            no_restore: true,
        };

        assert_eq!(
            list_arguments(&query).unwrap(),
            strings(&[
                "package",
                "list",
                "--project",
                "/r/App.sln",
                "--outdated",
                "--include-transitive",
                "--include-prerelease",
                "--source",
                "https://api.nuget.org/v3/index.json",
                "--no-restore",
                "--format",
                "json"
            ])
        );
    }

    #[test]
    fn list_arguments_refuse_combinations_the_cli_rejects() {
        // synthetic
        let mut prerelease = list(ListKind::Vulnerable);
        prerelease.include_prerelease = true;
        assert!(list_arguments(&prerelease).is_err());
        let mut source = list(ListKind::Installed);
        source.sources = vec!["s".to_string()];
        assert!(list_arguments(&source).is_err());
        let mut option_like = list(ListKind::Installed);
        option_like.project = Some("--outdated".to_string());
        assert!(list_arguments(&option_like).is_err());
    }

    fn search(term: &str) -> SearchQuery {
        SearchQuery {
            term: term.to_string(),
            take: None,
            skip: None,
            sources: Vec::new(),
            prerelease: false,
            exact_match: false,
        }
    }

    #[test]
    fn search_arguments_with_every_option() {
        // synthetic, flags checked against `dotnet package search --help` (SDK 11.0.100)
        assert_eq!(
            search_arguments(&search("serilog")).unwrap(),
            strings(&["package", "search", "serilog", "--format", "json"])
        );
        let mut query = search(" serilog ");
        query.take = Some(20);
        query.skip = Some(40);
        query.sources = vec!["a".to_string(), "b".to_string()];
        query.prerelease = true;
        assert_eq!(
            search_arguments(&query).unwrap(),
            strings(&[
                "package",
                "search",
                "serilog",
                "--source",
                "a",
                "--source",
                "b",
                "--take",
                "20",
                "--skip",
                "40",
                "--prerelease",
                "--format",
                "json"
            ])
        );
    }

    #[test]
    fn exact_match_search_refuses_take_and_skip() {
        // synthetic
        let mut query = search("Newtonsoft.Json");
        query.exact_match = true;
        assert_eq!(
            search_arguments(&query).unwrap(),
            strings(&[
                "package",
                "search",
                "Newtonsoft.Json",
                "--exact-match",
                "--format",
                "json"
            ])
        );
        query.take = Some(5);
        assert!(search_arguments(&query).is_err());
        query.take = None;
        query.skip = Some(5);
        assert!(search_arguments(&query).is_err());
    }

    #[test]
    fn search_refuses_an_empty_or_option_like_term_and_source() {
        // synthetic
        assert!(search_arguments(&search("")).is_err());
        assert!(search_arguments(&search("   ")).is_err());
        assert!(search_arguments(&search("--configfile")).is_err());
        let mut query = search("a");
        query.sources = vec!["--take".to_string()];
        assert!(search_arguments(&query).is_err());
    }

    // -- update all -----------------------------------------------------------------------

    #[test]
    fn updates_come_from_the_outdated_top_level_packages_of_the_whole_solution() {
        // real: list_outdated_solution.json
        let report = parse_package_list(LIST_OUTDATED_SOLUTION).unwrap();

        let updates = updates_from_outdated(&report, None);

        assert!(updates.iter().any(|update| {
            update.id == "Npgsql"
                && update.version == "11.0.0"
                && update
                    .project
                    .ends_with("VendorCoreApi/VendorCoreApi.csproj")
        }));
        assert!(updates.iter().any(|update| update.id == "AWSSDK.S3"
            && update.version == "4.1.2.1"
            && update.project.ends_with("FileStorage.csproj")));
        assert!(updates.iter().all(|update| !update.version.is_empty()));
        let projects = updates
            .iter()
            .map(|update| update.project.as_str())
            .collect::<BTreeSet<_>>();
        assert!(projects.len() >= 2);
    }

    #[test]
    fn updates_can_be_limited_to_one_project() {
        // real: list_outdated_solution.json
        let report = parse_package_list(LIST_OUTDATED_SOLUTION).unwrap();
        let core_api = report.projects[0].path.clone();

        let updates = updates_from_outdated(&report, Some(&core_api));

        assert_eq!(updates.len(), 6);
        assert!(updates.iter().all(|update| update.project == core_api));
        assert_eq!(updates[0], update(&core_api, "AWSSDK.Core", "4.1.1.2"));
        assert!(updates_from_outdated(&report, Some("/nowhere.csproj")).is_empty());
    }

    #[test]
    fn updates_skip_transitive_packages_and_packages_already_current() {
        // real: list_outdated_transitive.json (two outdated top-level, two outdated transitive)
        let report = parse_package_list(LIST_OUTDATED_TRANSITIVE).unwrap();

        let updates = updates_from_outdated(&report, None);

        assert_eq!(
            updates
                .iter()
                .map(|update| (update.id.as_str(), update.version.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("Newtonsoft.Json", "13.0.4"),
                ("System.Text.Json", "11.0.0")
            ]
        );
        let current = parse_package_list(
            r#"{"version":1,"projects":[{"path":"/r/A.csproj","frameworks":[{"framework":"net8.0","topLevelPackages":[
               {"id":"Same","requestedVersion":"1.0.0","resolvedVersion":"1.0.0","latestVersion":"1.0.0"},
               {"id":"Lower","requestedVersion":"2.0.0","resolvedVersion":"2.0.0","latestVersion":"1.0.0"},
               {"id":"NoLatest","requestedVersion":"2.0.0","resolvedVersion":"2.0.0"}]}]}]}"#,
        )
        .unwrap();
        assert!(updates_from_outdated(&current, None).is_empty());
    }

    #[test]
    fn update_commands_group_updates_per_project() {
        // synthetic
        let updates = vec![
            update("/r/A.csproj", "X", "2.0.0"),
            update("/r/B.csproj", "Y", "3.0.0"),
            update("/r/A.csproj", "Z", "4.0.0"),
        ];

        assert_eq!(
            update_commands(&updates).unwrap(),
            vec![
                strings(&[
                    "package",
                    "update",
                    "X@2.0.0",
                    "Z@4.0.0",
                    "--project",
                    "/r/A.csproj"
                ]),
                strings(&["package", "update", "Y@3.0.0", "--project", "/r/B.csproj"]),
            ]
        );
        assert_eq!(update_commands(&[]).unwrap(), Vec::<Vec<String>>::new());
        assert!(update_commands(&[update("/r/A.csproj", "X", "*")]).is_err());
    }

    #[test]
    fn update_all_for_the_real_outdated_listing_builds_valid_commands() {
        // real: list_outdated_solution.json
        let report = parse_package_list(LIST_OUTDATED_SOLUTION).unwrap();

        let commands = update_commands(&updates_from_outdated(&report, None)).unwrap();

        assert!(commands.len() >= 2);
        for command in &commands {
            assert_eq!(&command[..2], strings(&["package", "update"]).as_slice());
            assert!(command[2].contains('@'));
            assert_eq!(command[command.len() - 2], "--project");
        }
    }

    // -- requested versions ---------------------------------------------------------------

    #[test]
    fn requested_versions_are_classified() {
        // real: the owner's props pin `[7.2.2]` and `[1.1.2]`; the rest is NuGet's documented syntax
        for (text, kind) in [
            ("13.0.1", RequestedVersion::Plain),
            ("8.4.0+build.694", RequestedVersion::Plain),
            ("2.0.0-preview.1", RequestedVersion::Plain),
            ("$(SerilogVersion)", RequestedVersion::Plain),
            ("[7.2.2]", RequestedVersion::ExactPin),
            (" [1.1.2] ", RequestedVersion::ExactPin),
            ("[1.0,2.0)", RequestedVersion::Range),
            ("(,3.0]", RequestedVersion::Range),
            ("[1.0,)", RequestedVersion::Range),
            ("(1.0,2.0)", RequestedVersion::Range),
            ("1.*", RequestedVersion::Floating),
            ("*", RequestedVersion::Floating),
            ("1.0.*-*", RequestedVersion::Floating),
        ] {
            assert_eq!(classify_requested_version(text), kind, "{text}");
        }
        assert!(!RequestedVersion::Plain.is_pinned());
        assert!(RequestedVersion::ExactPin.is_pinned());
        assert!(RequestedVersion::Range.is_pinned());
        assert!(RequestedVersion::Floating.is_pinned());
    }

    #[test]
    fn the_owners_pinned_packages_are_found_in_his_props() {
        // real: vs_core_api.Directory.Packages.props
        let props = central(REAL_PROPS);
        let fluent = props.version_of("FluentAssertions").unwrap();
        assert_eq!(
            classify_requested_version(fluent.version.as_deref().unwrap()),
            RequestedVersion::ExactPin
        );
        let newtonsoft = props.version_of("Newtonsoft.Json");
        if let Some(entry) = newtonsoft {
            assert_eq!(
                classify_requested_version(entry.version.as_deref().unwrap()),
                RequestedVersion::Plain
            );
        }
    }

    #[test]
    fn versions_are_displayed_without_brackets_and_build_metadata() {
        assert_eq!(display_version("[7.2.2]"), "7.2.2");
        assert_eq!(display_version("8.4.0+build.694"), "8.4.0");
        assert_eq!(display_version("[8.4.0+build.694]"), "8.4.0");
        assert_eq!(display_version("1.0.0-beta.2+sha.5114f85"), "1.0.0-beta.2");
        assert_eq!(display_version("13.0.1"), "13.0.1");
        assert_eq!(display_version("[1.0,2.0)"), "[1.0,2.0)");
        assert_eq!(display_version("1.*"), "1.*");
    }

    // -- did the command work -------------------------------------------------------------

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn a_restore_failure_after_exit_code_zero_is_a_failure() {
        // real: `dotnet package add Serilog.Sinks.Console --version 6.1.1` in a project that
        // references Serilog 2.0.0. Exit code 0, the reference was written, the restore failed.
        let output = lines(include_str!("fixtures_packages/add_restore_failed.txt"));

        let outcome = change_outcome(&output, Some(0));

        match outcome {
            ChangeOutcome::RestoreFailed(message) => {
                assert!(message.starts_with("NU1605: Warning As Error"), "{message}");
                assert!(!message.starts_with("error"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_clean_run_is_a_success_and_a_bad_exit_code_a_failure() {
        let clean = lines(
            "info : Adding PackageReference for package 'Dapper' into project 'A.csproj'.\nwarn : NU1507: There are 2 package sources defined\ninfo : Writing assets file to disk.\n    0 Error(s)",
        );
        assert_eq!(change_outcome(&clean, Some(0)), ChangeOutcome::Succeeded);
        assert_eq!(
            change_outcome(&clean, Some(1)),
            ChangeOutcome::Failed("dotnet exited with code 1".to_string())
        );
        assert_eq!(
            change_outcome(&lines("error: NU1101: Unable to find package X"), Some(1)),
            ChangeOutcome::Failed("NU1101: Unable to find package X".to_string())
        );
        assert_eq!(
            change_outcome(&clean, None),
            ChangeOutcome::Failed("dotnet was ended by a signal".to_string())
        );
        let failed_restore_only = lines("log  : Failed to restore /r/A.csproj (in 68 ms).");
        assert_eq!(
            change_outcome(&failed_restore_only, Some(0)),
            ChangeOutcome::RestoreFailed(
                "log  : Failed to restore /r/A.csproj (in 68 ms).".to_string()
            )
        );
    }

    #[test]
    fn msbuild_style_error_lines_count_and_are_cleaned() {
        let output = lines(
            "/r/A.csproj : error NU1101: Unable to find package Nope. No packages exist with this id",
        );
        assert_eq!(
            first_error_line(&output).as_deref(),
            Some("NU1101: Unable to find package Nope. No packages exist with this id")
        );
        assert_eq!(
            first_error_line(&lines("info : fine\nwarn : not an error")),
            None
        );
    }

    #[test]
    fn the_json_document_is_found_between_other_lines() {
        let output = lines(
            "warn : something on stderr\n{\n  \"version\": 1,\n  \"text\": \"a } brace and a \\\" quote\"\n}\ntrailing noise {",
        );
        let document = extract_json_document(&output).unwrap();
        assert!(document.trim_end().ends_with('}'));
        assert!(!document.contains("trailing noise"));
        assert!(!document.contains("warn"));
        assert_eq!(extract_json_document(&lines("no json here")), None);
        assert_eq!(extract_json_document(&lines("{\n  \"unclosed\": 1")), None);
    }

    #[test]
    fn a_successful_check_gives_the_report() {
        // real: list_outdated_solution.json
        let output = lines(LIST_OUTDATED_SOLUTION);
        let report = list_check_report(&output, Some(0)).unwrap();
        assert!(!report.projects.is_empty());
    }

    #[test]
    fn a_check_that_prints_nothing_parseable_fails_with_the_first_error_line() {
        // real: `dotnet package list --vulnerable --include-transitive` given as one argument
        let usage = lines(
            "Unrecognized command or argument '--vulnerable --include-transitive'.\nDescription:\n  List all package references of the project or solution.",
        );
        assert_eq!(
            list_check_report(&usage, Some(1)).unwrap_err(),
            "Unrecognized command or argument '--vulnerable --include-transitive'."
        );
        assert_eq!(
            list_check_report(&[], Some(0)).unwrap_err(),
            "dotnet exited with code 0"
        );
        assert_eq!(
            list_check_report(&lines("error: NU1605: Detected package downgrade"), Some(1))
                .unwrap_err(),
            "NU1605: Detected package downgrade"
        );
    }

    #[test]
    fn a_non_zero_exit_with_a_report_that_explains_nothing_is_a_failure() {
        let report = lines(LIST_PLAIN);
        assert_eq!(
            list_check_report(&report, Some(1)).unwrap_err(),
            "dotnet exited with code 1"
        );
        assert!(list_check_report(&report, Some(0)).is_ok());
    }

    #[test]
    fn an_error_problem_fails_the_check_but_restore_needed_does_not() {
        // real: list_no_restore.json, printed with exit code 1 by SDK 11.0.100
        let restore_needed = lines(LIST_NO_RESTORE);
        let report = list_check_report(&restore_needed, Some(1)).unwrap();
        assert_eq!(report.problems.len(), 1);
        assert!(is_restore_needed_problem(&report.problems[0]));

        let failed = lines(
            r#"{ "version": 1, "problems": [ { "project": "/r/A.csproj", "level": "error", "text": "NU1301: Unable to load the service index for source https://example.invalid/v3/index.json.\nsecond line" } ], "projects": [] }"#,
        );
        assert_eq!(
            list_check_report(&failed, Some(1)).unwrap_err(),
            "NU1301: Unable to load the service index for source https://example.invalid/v3/index.json."
        );
        let warning_only = lines(
            r#"{ "version": 1, "problems": [ { "level": "warn", "text": "NU1507: two sources" } ], "projects": [] }"#,
        );
        assert!(list_check_report(&warning_only, Some(0)).is_ok());
    }
}
