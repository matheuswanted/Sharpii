use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, Error as _, IgnoredAny, MapAccess, Visitor},
};

use crate::packages::{NuGetVersion, VersionRange};
use crate::xml::{attribute, attribute_map, local_name, strip_bom};

pub const NUGET_ORG_SERVICE_INDEX_URL: &str = "https://api.nuget.org/v3/index.json";

const NUGET_ORG_HOST: &str = "api.nuget.org";

/// Resource URLs of a NuGet V3 service index. Each resource type is chosen by its highest known
/// version suffix, so `RegistrationsBaseUrl/3.6.0` (gzip, SemVer 2) wins over the bare
/// `RegistrationsBaseUrl` (SemVer 1 only on nuget.org).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceIndex {
    pub search_query: String,
    pub search_autocomplete: Option<String>,
    pub registrations_base: String,
    pub package_base_address: String,
    /// Contains the placeholders `{lower_id}` and `{lower_version}`.
    pub readme_template: Option<String>,
    pub vulnerability_info: Option<String>,
}

#[derive(Deserialize)]
struct RawServiceIndex {
    #[serde(default)]
    resources: Vec<RawResource>,
}

#[derive(Deserialize)]
struct RawResource {
    #[serde(rename = "@id")]
    url: String,
    #[serde(rename = "@type", default, deserialize_with = "unsplit_list")]
    types: Vec<String>,
}

pub fn parse_service_index(text: &str) -> Result<ServiceIndex> {
    let raw: RawServiceIndex = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet service index is not valid JSON")?;
    let required = |name: &str| {
        resource_url(&raw.resources, name)
            .with_context(|| format!("NuGet service index has no {name} resource"))
    };
    Ok(ServiceIndex {
        search_query: required("SearchQueryService")?,
        search_autocomplete: resource_url(&raw.resources, "SearchAutocompleteService"),
        registrations_base: required("RegistrationsBaseUrl")?,
        package_base_address: required("PackageBaseAddress")?,
        readme_template: resource_url(&raw.resources, "ReadmeUriTemplate"),
        vulnerability_info: resource_url(&raw.resources, "VulnerabilityInfo"),
    })
}

/// The first resource of the highest accepted variant of `name`. Accepted: the bare name and
/// `name/<numeric version>`. Variants such as `/3.0.0-rc` or `/Versioned` are skipped.
fn resource_url(resources: &[RawResource], name: &str) -> Option<String> {
    let mut best: Option<(Vec<u32>, &str)> = None;
    for resource in resources {
        for resource_type in &resource.types {
            let Some(rank) = variant_rank(resource_type, name) else {
                continue;
            };
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, resource.url.as_str()));
            }
        }
    }
    best.map(|(_, url)| url.to_string())
}

fn variant_rank(resource_type: &str, name: &str) -> Option<Vec<u32>> {
    let suffix = resource_type.strip_prefix(name)?;
    if suffix.is_empty() {
        return Some(Vec::new());
    }
    suffix
        .strip_prefix('/')?
        .split('.')
        .map(|part| part.parse().ok())
        .collect()
}

/// `https://example/query?q=...` style URLs: `base` is the service URL taken from the index.
pub fn search_url(
    search_base: &str,
    query: &str,
    skip: u32,
    take: u32,
    include_prerelease: bool,
) -> String {
    query_service_url(search_base, query, skip, take, include_prerelease)
}

pub fn autocomplete_url(
    autocomplete_base: &str,
    query: &str,
    skip: u32,
    take: u32,
    include_prerelease: bool,
) -> String {
    query_service_url(autocomplete_base, query, skip, take, include_prerelease)
}

fn query_service_url(
    base: &str,
    query: &str,
    skip: u32,
    take: u32,
    include_prerelease: bool,
) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{separator}q={}&skip={skip}&take={take}&prerelease={include_prerelease}&semVerLevel=2.0.0",
        percent_encode(query)
    )
}

pub fn registration_index_url(registrations_base: &str, package_id: &str) -> String {
    format!(
        "{}{}/index.json",
        with_trailing_slash(registrations_base),
        path_segment(package_id)
    )
}

pub fn flat_container_versions_url(package_base_address: &str, package_id: &str) -> String {
    format!(
        "{}{}/index.json",
        with_trailing_slash(package_base_address),
        path_segment(package_id)
    )
}

pub fn nuspec_url(package_base_address: &str, package_id: &str, version: &str) -> String {
    let package_id = path_segment(package_id);
    format!(
        "{}{package_id}/{}/{package_id}.nuspec",
        with_trailing_slash(package_base_address),
        version_segment(version)
    )
}

pub fn icon_url(package_base_address: &str, package_id: &str, version: &str) -> String {
    package_file_url(package_base_address, package_id, version, "icon")
}

pub fn readme_url(package_base_address: &str, package_id: &str, version: &str) -> String {
    package_file_url(package_base_address, package_id, version, "readme")
}

fn package_file_url(base: &str, package_id: &str, version: &str, file: &str) -> String {
    format!(
        "{}{}/{}/{file}",
        with_trailing_slash(base),
        path_segment(package_id),
        version_segment(version)
    )
}

fn with_trailing_slash(base: &str) -> String {
    if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{base}/")
    }
}

fn path_segment(text: &str) -> String {
    percent_encode(&text.to_lowercase())
}

/// The flat container is keyed by the normalized version, which has no build metadata.
fn version_segment(version: &str) -> String {
    let without_metadata = version.split('+').next().unwrap_or(version);
    path_segment(without_metadata)
}

fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            for nibble in [byte >> 4, byte & 0x0f] {
                if let Some(digit) = char::from_digit(u32::from(nibble), 16) {
                    encoded.push(digit.to_ascii_uppercase());
                }
            }
        }
    }
    encoded
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageVulnerability {
    #[serde(default)]
    pub advisory_url: String,
    /// 0 Low, 1 Moderate, 2 High, 3 Critical; see `severity_label`. The registration API sends
    /// it as a string, the search API as a number.
    #[serde(default, deserialize_with = "severity")]
    pub severity: Option<u8>,
}

pub fn severity_label(severity: u8) -> &'static str {
    match severity {
        0 => "Low",
        1 => "Moderate",
        2 => "High",
        3 => "Critical",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    #[serde(default, deserialize_with = "count")]
    pub total_hits: u64,
    #[serde(rename = "data", default)]
    pub results: Vec<SearchResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub id: String,
    pub version: String,
    #[serde(default, deserialize_with = "optional_text")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub summary: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub icon_url: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub license_url: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub project_url: Option<String>,
    #[serde(default, deserialize_with = "whitespace_list")]
    pub tags: Vec<String>,
    #[serde(default, deserialize_with = "comma_list")]
    pub authors: Vec<String>,
    #[serde(default, deserialize_with = "comma_list")]
    pub owners: Vec<String>,
    #[serde(default, deserialize_with = "count")]
    pub total_downloads: u64,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub vulnerabilities: Vec<PackageVulnerability>,
    #[serde(default)]
    pub versions: Vec<SearchVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SearchVersion {
    pub version: String,
    #[serde(default, deserialize_with = "count")]
    pub downloads: u64,
}

pub fn parse_search_response(text: &str) -> Result<SearchResponse> {
    serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet search response is not the expected JSON")
}

pub fn parse_flat_container_versions(text: &str) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Versions {
        versions: Vec<String>,
    }
    let parsed: Versions = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet flat container version list is not the expected JSON")?;
    Ok(parsed.versions)
}

/// A page of the VulnerabilityInfo resource, from its `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct VulnerabilityPageRef {
    #[serde(rename = "@name")]
    pub name: String,
    #[serde(rename = "@id")]
    pub url: String,
}

/// The pages of the VulnerabilityInfo index in the order to read them: `base`, then `update`.
pub fn parse_vulnerability_index(text: &str) -> Result<Vec<VulnerabilityPageRef>> {
    serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet vulnerability index is not the expected JSON")
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RawAdvisory {
    url: String,
    #[serde(default)]
    severity: u8,
    versions: String,
}

/// What nuget.org knows about the vulnerabilities of packages, from its pages. Package ids are
/// kept lower-case, as the pages have them. The pages list every package on nuget.org, so a
/// value made with `only_ids` keeps the advisories of those ids and drops the rest while it
/// reads a page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VulnerabilityData {
    advisories: BTreeMap<String, Vec<Advisory>>,
    /// Lower-case ids to keep; `None` keeps every id.
    only: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Advisory {
    url: String,
    severity: u8,
    range: VersionRange,
}

/// An advisory that affects a version: `severity` is 0 Low to 3 Critical, see `severity_label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectingAdvisory {
    pub url: String,
    pub severity: u8,
}

type PageAdvisories = Vec<(String, Vec<RawAdvisory>)>;

/// Reads a page as a map from id to advisories, skipping the ids that are not wanted without
/// building anything for them.
struct PageSeed<'a> {
    only: Option<&'a BTreeSet<String>>,
}

impl<'de> DeserializeSeed<'de> for PageSeed<'_> {
    type Value = PageAdvisories;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for PageSeed<'_> {
    type Value = PageAdvisories;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an object from package id to advisories")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut kept = Vec::new();
        while let Some(id) = map.next_key::<String>()? {
            let id = id.to_ascii_lowercase();
            if self.only.is_none_or(|only| only.contains(&id)) {
                kept.push((id, map.next_value::<Vec<RawAdvisory>>()?));
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(kept)
    }
}

impl VulnerabilityData {
    /// Data that keeps only the advisories of `ids` (any spelling).
    pub fn only_ids(ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            advisories: BTreeMap::new(),
            only: Some(ids.into_iter().map(|id| id.to_ascii_lowercase()).collect()),
        }
    }

    /// Whether the advisories of every id in `ids` (lower-case) were kept: false when a page
    /// has to be read again for an id that was not wanted the first time.
    pub fn covers(&self, ids: &BTreeSet<String>) -> bool {
        self.only.as_ref().is_none_or(|only| ids.is_subset(only))
    }

    /// How many package ids have advisories here.
    pub fn package_count(&self) -> usize {
        self.advisories.len()
    }

    /// Adds a page: a JSON object from lower-case package id to its advisories. An advisory
    /// whose version range cannot be read is skipped.
    pub fn add_page(&mut self, text: &str) -> Result<()> {
        let mut deserializer = serde_json_lenient::Deserializer::from_str(strip_bom(text));
        let page = PageSeed {
            only: self.only.as_ref(),
        }
        .deserialize(&mut deserializer)
        .context("NuGet vulnerability page is not the expected JSON")?;
        for (id, raw) in page {
            let entry = self.advisories.entry(id).or_default();
            for advisory in raw {
                if let Ok(range) = VersionRange::parse(&advisory.versions) {
                    entry.push(Advisory {
                        url: advisory.url,
                        severity: advisory.severity,
                        range,
                    });
                }
            }
        }
        Ok(())
    }

    /// The advisories of `id` whose range holds `version`, each URL once.
    pub fn affecting(&self, id: &str, version: &NuGetVersion) -> Vec<AffectingAdvisory> {
        let mut found: Vec<AffectingAdvisory> = Vec::new();
        for advisory in self
            .advisories
            .get(&id.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .filter(|advisory| advisory.range.contains(version))
        {
            match found.iter_mut().find(|known| known.url == advisory.url) {
                Some(known) => known.severity = known.severity.max(advisory.severity),
                None => found.push(AffectingAdvisory {
                    url: advisory.url.clone(),
                    severity: advisory.severity,
                }),
            }
        }
        found
    }
}

/// One version of a package, from a registration page leaf's `catalogEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageEntry {
    pub version: String,
    #[serde(default = "listed_by_default")]
    pub listed: bool,
    #[serde(default, deserialize_with = "optional_text")]
    pub published: Option<String>,
    #[serde(default, deserialize_with = "comma_list")]
    pub authors: Vec<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub icon_url: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub license_expression: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub license_url: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub project_url: Option<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub readme_url: Option<String>,
    #[serde(default, deserialize_with = "whitespace_list")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub require_license_acceptance: bool,
    #[serde(default)]
    pub dependency_groups: Vec<DependencyGroup>,
    #[serde(default)]
    pub deprecation: Option<Deprecation>,
    #[serde(default)]
    pub vulnerabilities: Vec<PackageVulnerability>,
}

fn listed_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyGroup {
    /// `None` for the group that applies to every framework.
    #[serde(default, deserialize_with = "optional_text")]
    pub target_framework: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Dependency {
    pub id: String,
    #[serde(default, deserialize_with = "optional_text")]
    pub range: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Deprecation {
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, deserialize_with = "optional_text")]
    pub message: Option<String>,
    #[serde(default)]
    pub alternate_package: Option<AlternatePackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AlternatePackage {
    pub id: String,
    #[serde(default, deserialize_with = "optional_text")]
    pub range: Option<String>,
}

/// A page of a registration index. `entries` is `None` when the index only links to the page;
/// fetch `url` and run it through `parse_registration_page`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationPage {
    pub url: String,
    pub lower: String,
    pub upper: String,
    pub entries: Option<Vec<PackageEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationIndex {
    pub pages: Vec<RegistrationPage>,
}

impl RegistrationIndex {
    pub fn pages_to_fetch(&self) -> Vec<&str> {
        self.pages
            .iter()
            .filter(|page| page.entries.is_none() && !page.url.is_empty())
            .map(|page| page.url.as_str())
            .collect()
    }

    /// Entries of the pages that came inline, in page order.
    pub fn inline_entries(&self) -> impl Iterator<Item = &PackageEntry> {
        self.pages
            .iter()
            .filter_map(|page| page.entries.as_deref())
            .flatten()
    }
}

#[derive(Deserialize)]
struct RawRegistrationIndex {
    #[serde(default)]
    items: Vec<RawRegistrationPage>,
}

#[derive(Deserialize)]
struct RawRegistrationPage {
    #[serde(rename = "@id", default)]
    url: String,
    #[serde(default)]
    lower: String,
    #[serde(default)]
    upper: String,
    items: Option<Vec<RawLeaf>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLeaf {
    catalog_entry: PackageEntry,
}

impl From<RawRegistrationPage> for RegistrationPage {
    fn from(raw: RawRegistrationPage) -> Self {
        Self {
            url: raw.url,
            lower: raw.lower,
            upper: raw.upper,
            entries: raw
                .items
                .map(|leaves| leaves.into_iter().map(|leaf| leaf.catalog_entry).collect()),
        }
    }
}

pub fn parse_registration_index(text: &str) -> Result<RegistrationIndex> {
    let raw: RawRegistrationIndex = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet registration index is not the expected JSON")?;
    Ok(RegistrationIndex {
        pages: raw.items.into_iter().map(RegistrationPage::from).collect(),
    })
}

pub fn parse_registration_page(text: &str) -> Result<RegistrationPage> {
    let raw: RawRegistrationPage = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet registration page is not the expected JSON")?;
    Ok(raw.into())
}

/// Newest listed version. With `include_prerelease` false, prereleases are skipped.
/// What the deprecation lookup keeps of a registration leaf: the version and its deprecation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeprecationLeaf {
    pub version: String,
    pub deprecation: Option<Deprecation>,
}

/// A page of a registration index as the deprecation lookup reads it. `leaves` is `None` when
/// the index only links to the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeprecationPage {
    pub url: String,
    pub lower: String,
    pub upper: String,
    pub leaves: Option<Vec<DeprecationLeaf>>,
}

#[derive(Deserialize)]
struct RawDeprecationIndex {
    #[serde(default)]
    items: Vec<RawDeprecationPage>,
}

#[derive(Deserialize)]
struct RawDeprecationPage {
    #[serde(rename = "@id", default)]
    url: String,
    #[serde(default)]
    lower: String,
    #[serde(default)]
    upper: String,
    items: Option<Vec<RawDeprecationLeaf>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDeprecationLeaf {
    catalog_entry: RawDeprecationEntry,
}

#[derive(Deserialize)]
struct RawDeprecationEntry {
    version: String,
    #[serde(default)]
    deprecation: Option<Deprecation>,
}

impl From<RawDeprecationPage> for DeprecationPage {
    fn from(raw: RawDeprecationPage) -> Self {
        Self {
            url: raw.url,
            lower: raw.lower,
            upper: raw.upper,
            leaves: raw.items.map(|leaves| {
                leaves
                    .into_iter()
                    .map(|leaf| DeprecationLeaf {
                        version: leaf.catalog_entry.version,
                        deprecation: leaf.catalog_entry.deprecation,
                    })
                    .collect()
            }),
        }
    }
}

/// The registration index with only what the deprecation of a version needs: descriptions,
/// tags and dependencies of every leaf are never built.
pub fn parse_deprecation_index(text: &str) -> Result<Vec<DeprecationPage>> {
    let raw: RawDeprecationIndex = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet registration index is not the expected JSON")?;
    Ok(raw.items.into_iter().map(DeprecationPage::from).collect())
}

pub fn parse_deprecation_page(text: &str) -> Result<Vec<DeprecationLeaf>> {
    let raw: RawDeprecationPage = serde_json_lenient::from_str(strip_bom(text))
        .context("NuGet registration page is not the expected JSON")?;
    Ok(DeprecationPage::from(raw).leaves.unwrap_or_default())
}

pub fn latest_entry(entries: &[PackageEntry], include_prerelease: bool) -> Option<&PackageEntry> {
    let newest = newest_version(
        entries
            .iter()
            .filter(|entry| entry.listed)
            .map(|entry| entry.version.as_str()),
        include_prerelease,
    )?;
    entries
        .iter()
        .find(|entry| entry.listed && entry.version == newest)
}

/// For lists that carry no listing information, such as the flat container version list.
pub fn latest_version(versions: &[String], include_prerelease: bool) -> Option<&str> {
    newest_version(versions.iter().map(String::as_str), include_prerelease)
}

fn newest_version<'a>(
    versions: impl Iterator<Item = &'a str>,
    include_prerelease: bool,
) -> Option<&'a str> {
    versions
        .filter_map(|text| NuGetVersion::parse(text).ok().map(|parsed| (parsed, text)))
        .filter(|(parsed, _)| include_prerelease || !parsed.is_prerelease())
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, text)| text)
}

/// Exact match, else the nearest lower `netX.Y` (5.0 and up), else the highest `netstandard`,
/// else the first group.
pub fn best_dependency_group<'a>(
    groups: &'a [DependencyGroup],
    project_framework: &str,
) -> Option<&'a DependencyGroup> {
    let wanted = normalized_framework(project_framework);
    groups
        .iter()
        .find(|group| group_framework(group) == wanted)
        .or_else(|| nearest_lower_modern_group(groups, &wanted))
        .or_else(|| highest_netstandard_group(groups))
        .or_else(|| groups.first())
}

fn normalized_framework(framework: &str) -> String {
    framework.trim_start_matches('.').to_lowercase()
}

fn group_framework(group: &DependencyGroup) -> String {
    normalized_framework(group.target_framework.as_deref().unwrap_or_default())
}

fn nearest_lower_modern_group<'a>(
    groups: &'a [DependencyGroup],
    wanted: &str,
) -> Option<&'a DependencyGroup> {
    let wanted_version = framework_version(wanted.split('-').next().unwrap_or(wanted), "net", 5)?;
    groups
        .iter()
        .filter_map(|group| Some((framework_version(&group_framework(group), "net", 5)?, group)))
        .filter(|(version, _)| *version <= wanted_version)
        .max_by_key(|(version, _)| *version)
        .map(|(_, group)| group)
}

fn highest_netstandard_group(groups: &[DependencyGroup]) -> Option<&DependencyGroup> {
    groups
        .iter()
        .filter_map(|group| {
            Some((
                framework_version(&group_framework(group), "netstandard", 0)?,
                group,
            ))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, group)| group)
}

/// `net8.0` with prefix `net` is `(8, 0)`. A platform suffix or a major below `minimum_major`
/// (which keeps `net48` and `net462` out of the modern `net5.0+` family) gives `None`.
fn framework_version(framework: &str, prefix: &str, minimum_major: u32) -> Option<(u32, u32)> {
    let (major, minor) = framework.strip_prefix(prefix)?.split_once('.')?;
    let major: u32 = major.parse().ok()?;
    let minor: u32 = minor.parse().ok()?;
    (major >= minimum_major).then_some((major, minor))
}

// ---------------------------------------------------------------------------------------------
// README text
// ---------------------------------------------------------------------------------------------

/// Tags that only lay out or decorate: dropped, their inner text stays.
const STRIPPED_TAGS: [&str; 10] = [
    "img", "picture", "source", "p", "div", "span", "center", "br", "a", "sub",
];

/// The README without what the markdown view cannot draw: images (`![alt](url)`), badge links
/// (`[![alt](img)](link)`) and layout tags (`<img>`, `<p align="center">`, ...), outside code
/// fences. A heading or line that held only those is dropped, so a row of badges does not become
/// a heading of links.
pub fn strip_readme_images(text: &str) -> String {
    let mut output: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fence = !in_fence;
            output.push(line.to_string());
            continue;
        }
        if in_fence {
            output.push(line.to_string());
            continue;
        }
        let mut stripped = strip_html_tags(&strip_markdown_images(line));
        if stripped != line {
            let indent = &line[..line.len() - line.trim_start().len()];
            let words: Vec<&str> = stripped.split_whitespace().collect();
            stripped = format!("{indent}{}", words.join(" "));
        }
        let was_blank = line.trim().is_empty();
        let heading_text = stripped.trim_start().trim_start_matches('#');
        let is_empty_heading =
            stripped.trim_start().starts_with('#') && heading_text.trim().is_empty();
        if is_empty_heading || (stripped.trim().is_empty() && !was_blank) {
            continue;
        }
        output.push(stripped);
    }
    let mut collapsed: Vec<String> = Vec::new();
    for line in output {
        if line.trim().is_empty()
            && collapsed
                .last()
                .is_some_and(|previous| previous.trim().is_empty())
        {
            continue;
        }
        collapsed.push(line);
    }
    let mut result = collapsed.join("\n");
    if text.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// The index just past the `close` that matches the `open` at `start` (which is `open`).
fn matching_bracket(text: &str, start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, character) in text.get(start..)?.char_indices() {
        if character == open {
            depth += 1;
        } else if character == close {
            depth -= 1;
            if depth == 0 {
                return Some(start + offset + close.len_utf8());
            }
        }
    }
    None
}

/// `![alt](url)` starting at `start`: the index past it.
fn image_end(text: &str, start: usize) -> Option<usize> {
    let rest = text.get(start..)?;
    if !rest.starts_with("![") {
        return None;
    }
    let alt_end = matching_bracket(text, start + 1, '[', ']')?;
    if !text.get(alt_end..)?.starts_with('(') {
        return None;
    }
    matching_bracket(text, alt_end, '(', ')')
}

/// Removes `![alt](url)` and `[![alt](img)](link)`.
fn strip_markdown_images(line: &str) -> String {
    let mut output = String::new();
    let mut position = 0;
    while position < line.len() {
        let rest = &line[position..];
        if rest.starts_with("[![")
            && let Some(inner_end) = image_end(line, position + 1)
            && line[inner_end..].starts_with(']')
            && line[inner_end + 1..].starts_with('(')
            && let Some(end) = matching_bracket(line, inner_end + 1, '(', ')')
        {
            position = end;
            continue;
        }
        if let Some(end) = image_end(line, position) {
            position = end;
            continue;
        }
        let Some(character) = rest.chars().next() else {
            break;
        };
        output.push(character);
        position += character.len_utf8();
    }
    output
}

/// Removes the tags of `STRIPPED_TAGS` (opening, closing, self-closing), keeping the text between.
fn strip_html_tags(line: &str) -> String {
    let mut output = String::new();
    let mut position = 0;
    while position < line.len() {
        let rest = &line[position..];
        if rest.starts_with('<')
            && let Some(close) = rest.find('>')
        {
            let inner = rest[1..close].trim_start_matches('/');
            let name: String = inner
                .chars()
                .take_while(|character| character.is_ascii_alphanumeric())
                .collect();
            if STRIPPED_TAGS
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(&name))
            {
                position += close + 1;
                continue;
            }
        }
        let Some(character) = rest.chars().next() else {
            break;
        };
        output.push(character);
        position += character.len_utf8();
    }
    output
}

/// 1234 gives `1.2K`, 206000 gives `206K`, 1_500_000_000 gives `1.5B`.
pub fn format_downloads(downloads: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1_000, "K"), (1_000_000, "M"), (1_000_000_000, "B")];
    if downloads < 1_000 {
        return downloads.to_string();
    }
    let downloads = u128::from(downloads);
    for (index, (unit, suffix)) in UNITS.iter().enumerate() {
        let unit = u128::from(*unit);
        let whole = (downloads + unit / 2) / unit;
        let is_last = index + 1 == UNITS.len();
        if whole >= 1_000 && !is_last {
            continue;
        }
        if whole >= 100 {
            return format!("{whole}{suffix}");
        }
        let tenths = (downloads * 10 + unit / 2) / unit;
        return if tenths % 10 == 0 {
            format!("{}{suffix}", tenths / 10)
        } else {
            format!("{}.{}{suffix}", tenths / 10, tenths % 10)
        };
    }
    downloads.to_string()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TextOrList {
    Text(String),
    List(Vec<String>),
}

fn trimmed_items<'de, D: Deserializer<'de>>(
    deserializer: D,
    split_text: fn(&str) -> Vec<String>,
) -> Result<Vec<String>, D::Error> {
    let items = match Option::<TextOrList>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(TextOrList::Text(text)) => split_text(&text),
        Some(TextOrList::List(items)) => items,
    };
    Ok(items
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect())
}

/// Authors and owners are a JSON array in search results and a comma separated string in
/// registration entries.
fn comma_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    trimmed_items(deserializer, |text| {
        text.split(',').map(str::to_string).collect()
    })
}

fn whitespace_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    trimmed_items(deserializer, |text| {
        text.split_whitespace().map(str::to_string).collect()
    })
}

fn unsplit_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    trimmed_items(deserializer, |text| vec![text.to_string()])
}

/// Empty strings, which the registration API uses for "none", become `None`.
fn optional_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty()))
}

fn count<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or(0))
}

fn severity<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Level {
        Number(u8),
        Text(String),
    }
    match Option::<Level>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Level::Number(level)) => Ok(Some(level)),
        Some(Level::Text(text)) => text.trim().parse().map(Some).map_err(|_| {
            D::Error::custom(format!("vulnerability severity {text:?} is not a number"))
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSource {
    pub name: String,
    pub url: String,
    pub protocol_version: Option<String>,
    /// The host is `api.nuget.org`: the caller reaches it over HTTP, every other source through
    /// the `dotnet` CLI.
    pub is_nuget_org: bool,
}

/// The `packageSources` and `disabledPackageSources` of one NuGet.Config file. The
/// `packageSourceCredentials` and `apikeys` sections are skipped without being read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NuGetConfig {
    sources: Vec<PackageSource>,
    clears_sources: bool,
    disabled: Vec<(String, bool)>,
    clears_disabled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigSection {
    Other,
    PackageSources,
    DisabledPackageSources,
}

pub fn parse_nuget_config(text: &str) -> Result<NuGetConfig> {
    let mut reader = Reader::from_str(strip_bom(text));
    let mut config = NuGetConfig::default();
    let mut section = ConfigSection::Other;
    loop {
        let event = reader
            .read_event()
            .context("NuGet.Config is not valid XML")?;
        match &event {
            Event::Start(start) | Event::Empty(start) => {
                match local_name(start).to_ascii_lowercase().as_str() {
                    "packagesources" => section = ConfigSection::PackageSources,
                    "disabledpackagesources" => section = ConfigSection::DisabledPackageSources,
                    "packagesourcecredentials" | "apikeys" => {
                        if matches!(event, Event::Start(_)) {
                            reader
                                .read_to_end(start.name())
                                .context("NuGet.Config is not valid XML")?;
                        }
                    }
                    "clear" => config.clear(section),
                    "add" => config.add(section, start)?,
                    _ => {}
                }
            }
            Event::End(end) => {
                let name = String::from_utf8_lossy(end.local_name().as_ref()).to_ascii_lowercase();
                if name == "packagesources" || name == "disabledpackagesources" {
                    section = ConfigSection::Other;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(config)
}

impl NuGetConfig {
    fn clear(&mut self, section: ConfigSection) {
        match section {
            ConfigSection::PackageSources => {
                self.sources.clear();
                self.clears_sources = true;
            }
            ConfigSection::DisabledPackageSources => {
                self.disabled.clear();
                self.clears_disabled = true;
            }
            ConfigSection::Other => {}
        }
    }

    fn add(&mut self, section: ConfigSection, start: &BytesStart<'_>) -> Result<()> {
        if section == ConfigSection::Other {
            return Ok(());
        }
        let attributes = attribute_map(start)?;
        let (Some(key), Some(value)) = (
            attribute(&attributes, "key"),
            attribute(&attributes, "value"),
        ) else {
            return Ok(());
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() {
            return Ok(());
        }
        match section {
            ConfigSection::PackageSources => {
                if !value.is_empty() {
                    self.sources.push(PackageSource {
                        name: key.to_string(),
                        url: value.to_string(),
                        protocol_version: attribute(&attributes, "protocolVersion")
                            .map(str::trim)
                            .filter(|version| !version.is_empty())
                            .map(str::to_string),
                        is_nuget_org: is_nuget_org_url(value),
                    });
                }
            }
            ConfigSection::DisabledPackageSources => {
                self.disabled
                    .push((key.to_string(), value.eq_ignore_ascii_case("true")));
            }
            ConfigSection::Other => {}
        }
        Ok(())
    }
}

/// `configs` run from the highest precedence (closest to the project) to the lowest. A source
/// with the same name (ignoring case) in a higher config replaces the lower one in place, a
/// `<clear />` drops everything from the lower configs, and disabled sources are left out.
pub fn merge_nuget_configs(configs: &[NuGetConfig]) -> Vec<PackageSource> {
    let mut sources: Vec<PackageSource> = Vec::new();
    let mut disabled: Vec<(String, bool)> = Vec::new();
    for config in configs.iter().rev() {
        if config.clears_sources {
            sources.clear();
        }
        for source in &config.sources {
            match sources
                .iter_mut()
                .find(|existing| existing.name.eq_ignore_ascii_case(&source.name))
            {
                Some(existing) => *existing = source.clone(),
                None => sources.push(source.clone()),
            }
        }
        if config.clears_disabled {
            disabled.clear();
        }
        for (name, is_disabled) in &config.disabled {
            match disabled
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                Some(existing) => existing.1 = *is_disabled,
                None => disabled.push((name.clone(), *is_disabled)),
            }
        }
    }
    sources.retain(|source| {
        !disabled
            .iter()
            .any(|(name, is_disabled)| *is_disabled && name.eq_ignore_ascii_case(&source.name))
    });
    sources
}

pub fn is_nuget_org_url(url: &str) -> bool {
    url_host(url).is_some_and(|host| host == NUGET_ORG_HOST)
}

/// Lowercase host without user info and port, or `None` when there is no `scheme://`.
fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_and_port = authority.rsplit('@').next()?;
    let host = host_and_port.split(':').next()?;
    Some(host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    // Real responses fetched with curl from nuget.org on 2026-11-28 and trimmed to a few
    // entries; each constant names its source URL.

    /// https://api.nuget.org/v3/index.json
    const SERVICE_INDEX: &str = include_str!("fixtures_nuget/service_index.json");
    /// https://azuresearch-usnc.nuget.org/query?q=serilog&skip=0&take=2&prerelease=false&semVerLevel=2.0.0
    const SEARCH: &str = include_str!("fixtures_nuget/search.json");
    /// https://api.nuget.org/v3-flatcontainer/serilog/index.json
    const FLAT_VERSIONS: &str = include_str!("fixtures_nuget/flat_versions.json");
    /// https://api.nuget.org/v3/registration5-gz-semver2/serilog/index.json (pages not inline)
    const REGISTRATION_INDEX_PAGED: &str =
        include_str!("fixtures_nuget/registration_index_paged.json");
    /// https://api.nuget.org/v3/registration5-gz-semver2/microsoft.aspnetcore.http.features/index.json
    /// (pages inline)
    const REGISTRATION_INDEX_INLINE: &str =
        include_str!("fixtures_nuget/registration_index_inline.json");
    /// https://api.nuget.org/v3/registration5-gz-semver2/serilog/page/4.3.0-dev-02360/4.4.1-dev-02453.json
    const REGISTRATION_PAGE: &str = include_str!("fixtures_nuget/registration_page.json");
    /// Leaves taken from the registration of Microsoft.AspNetCore.Http.Features (deprecation
    /// without alternate) and Microsoft.Azure.ServiceBus (deprecation with alternate package),
    /// at .../registration5-gz-semver2/<id-lower>/index.json, joined into one page by hand.
    const REGISTRATION_PAGE_DEPRECATED: &str =
        include_str!("fixtures_nuget/registration_page_deprecated.json");
    /// https://api.nuget.org/v3/registration5-gz-semver2/system.text.json/page/5.0.0-rc.2.20475.5/9.0.0-preview.7.24405.7.json
    const REGISTRATION_PAGE_VULNERABLE: &str =
        include_str!("fixtures_nuget/registration_page_vulnerable.json");

    /// https://api.nuget.org/v3/vulnerabilities/index.json
    const VULNERABILITY_INDEX: &str = include_str!("fixtures_nuget/vulnerability_index.json");
    /// The `base` page of that index, trimmed to seven packages that cover every range shape.
    const VULNERABILITY_BASE: &str = include_str!("fixtures_nuget/vulnerability_base.json");
    /// The `update` page of that index, whole.
    const VULNERABILITY_UPDATE: &str = include_str!("fixtures_nuget/vulnerability_update.json");

    const NUGET_ORG_BASE: &str = "https://api.nuget.org/v3-flatcontainer/";

    #[test]
    fn service_index_picks_the_highest_variant_of_each_resource() {
        let index = parse_service_index(SERVICE_INDEX).unwrap();
        assert_eq!(
            index,
            ServiceIndex {
                search_query: "https://azuresearch-usnc.nuget.org/query".into(),
                search_autocomplete: Some("https://azuresearch-usnc.nuget.org/autocomplete".into()),
                registrations_base: "https://api.nuget.org/v3/registration5-gz-semver2/".into(),
                package_base_address: NUGET_ORG_BASE.into(),
                readme_template: Some(
                    "https://api.nuget.org/v3-flatcontainer/{lower_id}/{lower_version}/readme"
                        .into()
                ),
                vulnerability_info: Some(
                    "https://api.nuget.org/v3/vulnerabilities/index.json".into()
                ),
            }
        );
    }

    #[test]
    fn service_index_handles_array_types_order_and_unaccepted_variants() {
        // synthetic
        let text = r#"{"version":"3.0.0","resources":[
            {"@id":"https://a/search-rc","@type":"SearchQueryService/3.0.0-rc"},
            {"@id":"https://a/search-35","@type":"SearchQueryService/3.5.0"},
            {"@id":"https://a/search-bare","@type":"SearchQueryService"},
            {"@id":"https://a/search-310","@type":["Other","SearchQueryService/3.10.0"]},
            {"@id":"https://a/reg","@type":"RegistrationsBaseUrl/Versioned"},
            {"@id":"https://a/reg-bare","@type":"RegistrationsBaseUrl"},
            {"@id":"https://a/flat","@type":"PackageBaseAddress/3.0.0"},
            {"@id":"https://a/lookalike","@type":"SearchQueryServiceExtra"}
        ]}"#;
        let index = parse_service_index(text).unwrap();
        assert_eq!(index.search_query, "https://a/search-310");
        assert_eq!(index.registrations_base, "https://a/reg-bare");
        assert_eq!(index.search_autocomplete, None);
        assert_eq!(index.readme_template, None);
        assert_eq!(index.vulnerability_info, None);
    }

    #[test]
    fn service_index_keeps_the_first_resource_of_a_variant() {
        // synthetic
        let text = r#"{"resources":[
            {"@id":"https://first/q","@type":"SearchQueryService/3.5.0"},
            {"@id":"https://second/q","@type":"SearchQueryService/3.5.0"},
            {"@id":"https://a/r","@type":"RegistrationsBaseUrl"},
            {"@id":"https://a/f","@type":"PackageBaseAddress/3.0.0"}
        ]}"#;
        assert_eq!(
            parse_service_index(text).unwrap().search_query,
            "https://first/q"
        );
    }

    #[test]
    fn service_index_reports_a_missing_required_resource_and_bad_json() {
        // synthetic
        let error = parse_service_index(
            r#"{"resources":[{"@id":"https://a/q","@type":"SearchQueryService"}]}"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("RegistrationsBaseUrl"),
            "{error}"
        );
        assert!(parse_service_index(r#"{"resources":[]}"#).is_err());
        assert!(parse_service_index("not json").is_err());
        assert!(parse_service_index("\u{feff}{\"resources\":[]}").is_err());
    }

    #[test]
    fn search_url_encodes_the_query_and_sets_paging_and_semver() {
        // synthetic
        assert_eq!(
            search_url("https://s/query", "serilog sinks", 20, 10, true),
            "https://s/query?q=serilog%20sinks&skip=20&take=10&prerelease=true&semVerLevel=2.0.0"
        );
        assert_eq!(
            search_url("https://s/query", "C# & é+", 0, 5, false),
            "https://s/query?q=C%23%20%26%20%C3%A9%2B&skip=0&take=5&prerelease=false&semVerLevel=2.0.0"
        );
        assert_eq!(
            search_url("https://s/query?x=1", "a", 0, 1, false),
            "https://s/query?x=1&q=a&skip=0&take=1&prerelease=false&semVerLevel=2.0.0"
        );
        assert_eq!(
            autocomplete_url("https://s/autocomplete", "Newt", 0, 8, true),
            "https://s/autocomplete?q=Newt&skip=0&take=8&prerelease=true&semVerLevel=2.0.0"
        );
    }

    #[test]
    fn package_urls_lowercase_the_id_and_the_version() {
        // synthetic
        assert_eq!(
            registration_index_url(
                "https://api.nuget.org/v3/registration5-gz-semver2/",
                "Newtonsoft.Json"
            ),
            "https://api.nuget.org/v3/registration5-gz-semver2/newtonsoft.json/index.json"
        );
        assert_eq!(
            flat_container_versions_url("https://f", "Serilog"),
            "https://f/serilog/index.json"
        );
        assert_eq!(
            nuspec_url(NUGET_ORG_BASE, "Serilog", "4.0.0-Beta.1"),
            "https://api.nuget.org/v3-flatcontainer/serilog/4.0.0-beta.1/serilog.nuspec"
        );
        assert_eq!(
            icon_url(NUGET_ORG_BASE, "Serilog", "4.4.0"),
            "https://api.nuget.org/v3-flatcontainer/serilog/4.4.0/icon"
        );
        assert_eq!(
            readme_url(NUGET_ORG_BASE, "Serilog", "4.4.0+abc"),
            "https://api.nuget.org/v3-flatcontainer/serilog/4.4.0/readme"
        );
    }

    #[test]
    fn search_response_reads_every_field_of_a_real_result() {
        let response = parse_search_response(SEARCH).unwrap();
        assert_eq!(response.total_hits, 2450);
        assert_eq!(response.results.len(), 1);
        let serilog = &response.results[0];
        assert_eq!(serilog.id, "Serilog");
        assert_eq!(serilog.version, "4.4.0");
        assert_eq!(
            serilog.description.as_deref(),
            Some("Simple .NET logging with fully-structured events")
        );
        assert_eq!(serilog.summary, None);
        assert_eq!(serilog.title.as_deref(), Some("Serilog"));
        assert_eq!(
            serilog.icon_url.as_deref(),
            Some("https://api.nuget.org/v3-flatcontainer/serilog/4.4.0/icon")
        );
        assert_eq!(
            serilog.license_url.as_deref(),
            Some("https://www.nuget.org/packages/Serilog/4.4.0/license")
        );
        assert_eq!(serilog.project_url.as_deref(), Some("https://serilog.net/"));
        assert_eq!(
            serilog.tags,
            ["serilog", "logging", "semantic", "structured"]
        );
        assert_eq!(serilog.authors, ["Serilog Contributors"]);
        assert_eq!(serilog.owners, ["serilog"]);
        assert_eq!(serilog.total_downloads, 3_699_989_553);
        assert!(serilog.verified);
        assert!(serilog.vulnerabilities.is_empty());
        assert_eq!(
            serilog.versions,
            [
                SearchVersion {
                    version: "0.1.6".into(),
                    downloads: 1_392_046
                },
                SearchVersion {
                    version: "0.1.7".into(),
                    downloads: 19_786
                },
                SearchVersion {
                    version: "0.1.8".into(),
                    downloads: 18_753
                },
            ]
        );
    }

    #[test]
    fn search_response_accepts_strings_arrays_nulls_and_missing_fields() {
        // synthetic
        let text = r#"{"totalHits":2,"data":[
            {"id":"A","version":"1.0.0","authors":"One, Two","owners":["x"],"tags":"a b  c",
             "description":"","totalDownloads":null,
             "vulnerabilities":[{"advisoryUrl":"https://adv","severity":3}]},
            {"id":"B","version":"2.0.0","authors":null,"tags":["t",""]}
        ]}"#;
        let response = parse_search_response(text).unwrap();
        let first = &response.results[0];
        assert_eq!(first.authors, ["One", "Two"]);
        assert_eq!(first.owners, ["x"]);
        assert_eq!(first.tags, ["a", "b", "c"]);
        assert_eq!(first.description, None);
        assert_eq!(first.total_downloads, 0);
        assert_eq!(
            first.vulnerabilities,
            [PackageVulnerability {
                advisory_url: "https://adv".into(),
                severity: Some(3)
            }]
        );
        let second = &response.results[1];
        assert!(second.authors.is_empty());
        assert_eq!(second.tags, ["t"]);
        assert!(!second.verified);
        assert!(second.versions.is_empty());
        assert_eq!(parse_search_response("{}").unwrap().total_hits, 0);
        assert!(parse_search_response("42").is_err());
        assert!(parse_search_response(r#"{"data":[{"id":"A"}]}"#).is_err());
    }

    #[test]
    fn flat_container_versions_are_read_in_file_order() {
        let versions = parse_flat_container_versions(FLAT_VERSIONS).unwrap();
        assert_eq!(versions.len(), 9);
        assert_eq!(versions[0], "0.1.6");
        assert_eq!(versions[8], "4.4.1-dev-02453");
        assert!(parse_flat_container_versions("{}").is_err());
        assert!(
            parse_flat_container_versions("{\"versions\":[]}")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn registration_index_reports_pages_that_still_need_fetching() {
        let index = parse_registration_index(REGISTRATION_INDEX_PAGED).unwrap();
        assert_eq!(index.pages.len(), 2);
        assert_eq!(index.pages[0].lower, "0.1.6");
        assert_eq!(index.pages[0].upper, "1.2.47");
        assert_eq!(index.pages[1].lower, "4.3.0-dev-02360");
        assert_eq!(
            index.pages_to_fetch(),
            [
                "https://api.nuget.org/v3/registration5-gz-semver2/serilog/page/0.1.6/1.2.47.json",
                "https://api.nuget.org/v3/registration5-gz-semver2/serilog/page/4.3.0-dev-02360/4.4.1-dev-02453.json",
            ]
        );
        assert_eq!(index.inline_entries().count(), 0);
    }

    #[test]
    fn registration_index_with_inline_pages_needs_no_fetch() {
        let index = parse_registration_index(REGISTRATION_INDEX_INLINE).unwrap();
        assert!(index.pages_to_fetch().is_empty());
        let versions: Vec<&str> = index
            .inline_entries()
            .map(|entry| entry.version.as_str())
            .collect();
        assert_eq!(versions, ["0.0.1-alpha", "3.1.13"]);
        let unlisted = index.inline_entries().next().unwrap();
        assert!(!unlisted.listed);
        assert_eq!(unlisted.license_expression, None);
        assert_eq!(unlisted.tags, Vec::<String>::new());
    }

    #[test]
    fn registration_index_mixes_inline_and_linked_pages() {
        // synthetic
        let text = r#"{"items":[
            {"@id":"https://r/page/1.json","lower":"1.0.0","upper":"1.5.0"},
            {"@id":"https://r/index.json#page/2","lower":"2.0.0","upper":"2.0.0","items":[]},
            {"lower":"3.0.0","upper":"3.0.0"}
        ]}"#;
        let index = parse_registration_index(text).unwrap();
        assert_eq!(index.pages_to_fetch(), ["https://r/page/1.json"]);
        assert_eq!(index.pages[1].entries, Some(Vec::new()));
        assert!(parse_registration_index("{}").unwrap().pages.is_empty());
        assert!(parse_registration_index("nope").is_err());
    }

    #[test]
    fn registration_page_reads_a_real_entry_with_dependency_groups() {
        let page = parse_registration_page(REGISTRATION_PAGE).unwrap();
        assert_eq!(
            page.url,
            "https://api.nuget.org/v3/registration5-gz-semver2/serilog/page/4.3.0-dev-02360/4.4.1-dev-02453.json"
        );
        assert_eq!(page.lower, "4.3.0-dev-02360");
        assert_eq!(page.upper, "4.4.1-dev-02453");
        let entries = page.entries.unwrap();
        assert_eq!(entries.len(), 2);
        let entry = &entries[1];
        assert_eq!(entry.version, "4.4.1-dev-02453");
        assert!(entry.listed);
        assert_eq!(
            entry.published.as_deref(),
            Some("2026-10-23T22:40:11.76+00:00")
        );
        assert_eq!(entry.authors, ["Serilog Contributors"]);
        assert_eq!(
            entry.description.as_deref(),
            Some("Simple .NET logging with fully-structured events")
        );
        assert_eq!(
            entry.icon_url.as_deref(),
            Some("https://api.nuget.org/v3-flatcontainer/serilog/4.4.1-dev-02453/icon")
        );
        assert_eq!(entry.license_expression.as_deref(), Some("Apache-2.0"));
        assert_eq!(
            entry.license_url.as_deref(),
            Some("https://www.nuget.org/packages/Serilog/4.4.1-dev-02453/license")
        );
        assert_eq!(entry.project_url.as_deref(), Some("https://serilog.net/"));
        assert_eq!(
            entry.readme_url.as_deref(),
            Some("https://www.nuget.org/packages/Serilog/4.4.1-dev-02453#show-readme-container")
        );
        assert_eq!(entry.tags, ["serilog", "logging", "semantic"]);
        assert!(!entry.require_license_acceptance);
        assert_eq!(entry.deprecation, None);
        assert!(entry.vulnerabilities.is_empty());
        let frameworks: Vec<Option<&str>> = entry
            .dependency_groups
            .iter()
            .map(|group| group.target_framework.as_deref())
            .collect();
        assert_eq!(
            frameworks,
            [
                Some("net10.0"),
                Some(".NETFramework4.6.2"),
                Some(".NETFramework4.7.1")
            ]
        );
        assert!(entry.dependency_groups[0].dependencies.is_empty());
        assert_eq!(
            entry.dependency_groups[1].dependencies,
            [
                Dependency {
                    id: "System.Diagnostics.DiagnosticSource".into(),
                    range: Some("[8.0.1, )".into())
                },
                Dependency {
                    id: "System.Threading.Channels".into(),
                    range: Some("[8.0.0, )".into())
                },
            ]
        );
    }

    #[test]
    fn registration_page_reads_deprecation_with_and_without_an_alternate() {
        let page = parse_registration_page(REGISTRATION_PAGE_DEPRECATED).unwrap();
        let entries = page.entries.unwrap();
        let plain = entries[0].deprecation.as_ref().unwrap();
        assert_eq!(plain.reasons, ["Other", "Legacy"]);
        assert!(
            plain
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with("This package has been deprecated"))
        );
        assert_eq!(plain.alternate_package, None);

        let replaced = entries[1].deprecation.as_ref().unwrap();
        assert_eq!(replaced.reasons, ["Legacy"]);
        assert!(
            replaced
                .message
                .as_deref()
                .is_some_and(|message| message.contains("Azure.Messaging.ServiceBus"))
        );
        assert_eq!(
            replaced.alternate_package,
            Some(AlternatePackage {
                id: "Azure.Messaging.ServiceBus".into(),
                range: Some("*".into())
            })
        );
    }

    #[test]
    fn registration_page_reads_vulnerabilities_with_string_severity() {
        let page = parse_registration_page(REGISTRATION_PAGE_VULNERABLE).unwrap();
        let entries = page.entries.unwrap();
        assert!(entries[0].vulnerabilities.is_empty());
        assert_eq!(
            entries[1].vulnerabilities,
            [PackageVulnerability {
                advisory_url: "https://github.com/advisories/GHSA-8g4q-xg66-9fp4".into(),
                severity: Some(2),
            }]
        );
        assert_eq!(severity_label(2), "High");
    }

    #[test]
    fn registration_entry_defaults_and_malformed_values() {
        // synthetic
        let text = r#"{"@id":"https://r/p.json","items":[{"catalogEntry":{
            "version":"1.0.0","authors":"A, B","tags":"x y",
            "deprecation":{"reasons":["CriticalBugs"]},
            "vulnerabilities":[{"advisoryUrl":"https://adv"}],
            "dependencyGroups":[{"dependencies":[{"id":"Dep"}]}]}}]}"#;
        let entry = parse_registration_page(text)
            .unwrap()
            .entries
            .unwrap()
            .remove(0);
        assert!(entry.listed);
        assert_eq!(entry.authors, ["A", "B"]);
        assert_eq!(entry.tags, ["x", "y"]);
        assert_eq!(entry.published, None);
        assert_eq!(
            entry.deprecation,
            Some(Deprecation {
                reasons: vec!["CriticalBugs".into()],
                message: None,
                alternate_package: None
            })
        );
        assert_eq!(entry.vulnerabilities[0].severity, None);
        assert_eq!(entry.dependency_groups[0].target_framework, None);
        assert_eq!(entry.dependency_groups[0].dependencies[0].range, None);

        let bad_severity = r#"{"items":[{"catalogEntry":{"version":"1.0.0",
            "vulnerabilities":[{"severity":"high"}]}}]}"#;
        assert!(parse_registration_page(bad_severity).is_err());
        assert!(parse_registration_page(r#"{"items":[{"catalogEntry":{}}]}"#).is_err());
        assert!(parse_registration_page("[").is_err());
    }

    fn entry(version: &str, listed: bool) -> PackageEntry {
        // synthetic
        let text = format!(r#"{{"version":"{version}","listed":{listed}}}"#);
        serde_json_lenient::from_str(&text).unwrap()
    }

    #[test]
    fn latest_entry_skips_unlisted_and_optionally_prereleases() {
        // synthetic
        let entries = [
            entry("1.0.0", true),
            entry("2.0.0", true),
            entry("3.0.0", false),
            entry("2.1.0-beta.1", true),
            entry("not a version", true),
        ];
        assert_eq!(latest_entry(&entries, false).unwrap().version, "2.0.0");
        assert_eq!(
            latest_entry(&entries, true).unwrap().version,
            "2.1.0-beta.1"
        );
        assert!(latest_entry(&[entry("1.0.0-rc", true)], false).is_none());
        assert!(latest_entry(&[entry("1.0.0", false)], true).is_none());
        assert!(latest_entry(&[], true).is_none());
    }

    #[test]
    fn latest_version_orders_numerically_not_textually() {
        // synthetic
        let versions: Vec<String> = ["0.9.0", "0.10.0", "1.0.0-rc.2", "1.0.0-rc.10"]
            .map(String::from)
            .into();
        assert_eq!(latest_version(&versions, false), Some("0.10.0"));
        assert_eq!(latest_version(&versions, true), Some("1.0.0-rc.10"));
        assert_eq!(latest_version(&[], false), None);
    }

    fn group(framework: Option<&str>) -> DependencyGroup {
        // synthetic
        DependencyGroup {
            target_framework: framework.map(str::to_string),
            dependencies: Vec::new(),
        }
    }

    fn chosen(groups: &[DependencyGroup], project: &str) -> Option<Option<String>> {
        best_dependency_group(groups, project).map(|group| group.target_framework.clone())
    }

    #[test]
    fn best_dependency_group_prefers_exact_then_nearest_lower_net() {
        // synthetic
        let groups = [
            group(Some("net10.0")),
            group(Some("net6.0")),
            group(Some("net8.0")),
            group(Some(".NETStandard2.0")),
            group(Some(".NETFramework4.6.2")),
        ];
        assert_eq!(chosen(&groups, "net8.0"), Some(Some("net8.0".into())));
        assert_eq!(chosen(&groups, "NET8.0"), Some(Some("net8.0".into())));
        assert_eq!(chosen(&groups, "net9.0"), Some(Some("net8.0".into())));
        assert_eq!(chosen(&groups, "net7.0"), Some(Some("net6.0".into())));
        assert_eq!(
            chosen(&groups, "net9.0-windows"),
            Some(Some("net8.0".into()))
        );
        assert_eq!(chosen(&groups, "net11.0"), Some(Some("net10.0".into())));
    }

    #[test]
    fn best_dependency_group_falls_back_to_netstandard_then_first() {
        // synthetic
        let groups = [
            group(Some(".NETFramework4.6.2")),
            group(Some(".NETStandard1.3")),
            group(Some(".NETStandard2.0")),
            group(Some("net8.0")),
        ];
        assert_eq!(
            chosen(&groups, "net6.0"),
            Some(Some(".NETStandard2.0".into()))
        );
        assert_eq!(
            chosen(&groups, "net48"),
            Some(Some(".NETStandard2.0".into()))
        );
        assert_eq!(
            chosen(&groups, ".NETStandard1.3"),
            Some(Some(".NETStandard1.3".into()))
        );

        let without_standard = [group(Some(".NETFramework4.6.2")), group(Some("net8.0"))];
        assert_eq!(
            chosen(&without_standard, "net48"),
            Some(Some(".NETFramework4.6.2".into()))
        );
        assert_eq!(chosen(&[group(None)], "net8.0"), Some(None));
        assert_eq!(chosen(&[], "net8.0"), None);
    }

    #[test]
    fn best_dependency_group_does_not_treat_net48_as_net_four_point_eight() {
        // synthetic
        let groups = [group(Some("net48")), group(Some("net6.0"))];
        assert_eq!(chosen(&groups, "net7.0"), Some(Some("net6.0".into())));
        assert_eq!(chosen(&groups, "netcoreapp3.1"), Some(Some("net48".into())));
    }

    #[test]
    fn format_downloads_is_compact() {
        // synthetic
        assert_eq!(format_downloads(0), "0");
        assert_eq!(format_downloads(999), "999");
        assert_eq!(format_downloads(1_000), "1K");
        assert_eq!(format_downloads(1_234), "1.2K");
        assert_eq!(format_downloads(10_500), "10.5K");
        assert_eq!(format_downloads(99_960), "100K");
        assert_eq!(format_downloads(206_000), "206K");
        assert_eq!(format_downloads(999_499), "999K");
        assert_eq!(format_downloads(999_600), "1M");
        assert_eq!(format_downloads(1_500_000), "1.5M");
        assert_eq!(format_downloads(1_500_000_000), "1.5B");
        assert_eq!(format_downloads(3_699_989_553), "3.7B");
        assert_eq!(format_downloads(2_000_000_000_000), "2000B");
    }

    #[test]
    fn severity_labels_cover_the_defined_levels() {
        // synthetic
        assert_eq!(severity_label(0), "Low");
        assert_eq!(severity_label(1), "Moderate");
        assert_eq!(severity_label(2), "High");
        assert_eq!(severity_label(3), "Critical");
        assert_eq!(severity_label(4), "Unknown");
    }

    // The NuGet.Config texts below are synthetic. The secret values must never show up.

    const SECRET: &str = "s3cr3t-value";

    fn config_text() -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <config><add key="globalPackagesFolder" value="/tmp/packages" /></config>
  <packageSources>
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" protocolVersion="3" />
    <add key="Internal" value="https://pkgs.example.test/nuget/v3/index.json" />
    <add key="local" value="/var/feeds/local" />
  </packageSources>
  <packageSourceCredentials>
    <Internal>
      <add key="Username" value="someone" />
      <add key="ClearTextPassword" value="{SECRET}" />
    </Internal>
  </packageSourceCredentials>
  <apikeys>
    <add key="https://pkgs.example.test/nuget" value="{SECRET}" />
  </apikeys>
  <disabledPackageSources>
    <add key="local" value="true" />
  </disabledPackageSources>
</configuration>"#
        )
    }

    fn source(name: &str, url: &str) -> PackageSource {
        PackageSource {
            name: name.into(),
            url: url.into(),
            protocol_version: None,
            is_nuget_org: is_nuget_org_url(url),
        }
    }

    #[test]
    fn nuget_config_reads_sources_and_skips_credentials_and_api_keys() {
        // synthetic
        let config = parse_nuget_config(&config_text()).unwrap();
        assert_eq!(
            config.sources,
            [
                PackageSource {
                    name: "nuget.org".into(),
                    url: "https://api.nuget.org/v3/index.json".into(),
                    protocol_version: Some("3".into()),
                    is_nuget_org: true,
                },
                source("Internal", "https://pkgs.example.test/nuget/v3/index.json"),
                source("local", "/var/feeds/local"),
            ]
        );
        assert_eq!(config.disabled, [("local".to_string(), true)]);
        assert!(!format!("{config:?}").contains(SECRET));
        assert!(!format!("{config:?}").contains("someone"));

        let merged = merge_nuget_configs(&[config]);
        let names: Vec<&str> = merged.iter().map(|source| source.name.as_str()).collect();
        assert_eq!(names, ["nuget.org", "Internal"]);
        assert!(!format!("{merged:?}").contains(SECRET));
    }

    #[test]
    fn nuget_config_skips_credential_sections_in_any_case_and_keeps_reading_after() {
        // synthetic
        let text = format!(
            r#"<configuration>
  <PackageSourceCredentials><Feed><add key="Password" value="{SECRET}" /></Feed></PackageSourceCredentials>
  <APIKeys/>
  <packageSourceCredentials/>
  <packageSources><add key="After" value="https://after.example.test/index.json" /></packageSources>
</configuration>"#
        );
        let config = parse_nuget_config(&text).unwrap();
        assert_eq!(
            config.sources,
            [source("After", "https://after.example.test/index.json")]
        );
        assert!(!format!("{config:?}").contains(SECRET));
    }

    #[test]
    fn nuget_config_clear_drops_earlier_entries_of_the_same_file() {
        // synthetic
        let text = r#"<configuration><packageSources>
            <add key="before" value="https://before.test/index.json" />
            <clear />
            <add key="after" value="https://after.test/index.json" />
        </packageSources></configuration>"#;
        let config = parse_nuget_config(text).unwrap();
        assert!(config.clears_sources);
        assert_eq!(
            config.sources,
            [source("after", "https://after.test/index.json")]
        );
    }

    #[test]
    fn nuget_config_ignores_incomplete_entries_and_elements_outside_the_sections() {
        // synthetic
        let text = "\u{feff}<configuration>
            <add key=\"stray\" value=\"https://stray.test/index.json\" />
            <clear />
            <packageSources>
              <add key=\"no-value\" />
              <add value=\"https://no-key.test/index.json\" />
              <add key=\"empty\" value=\"\" />
              <add key=\"ok\" value=\"https://ok.test/index.json\" protocolVersion=\" \" />
            </packageSources>
            <disabledPackageSources><add key=\"ok\" value=\"false\" /></disabledPackageSources>
        </configuration>";
        let config = parse_nuget_config(text).unwrap();
        assert!(!config.clears_sources);
        assert_eq!(config.sources, [source("ok", "https://ok.test/index.json")]);
        assert_eq!(merge_nuget_configs(&[config]).len(), 1);
    }

    #[test]
    fn nuget_config_reports_malformed_xml_and_accepts_an_empty_file() {
        // synthetic
        assert!(parse_nuget_config("<configuration><packageSources></configuration>").is_err());
        assert_eq!(
            merge_nuget_configs(&[parse_nuget_config("<configuration/>").unwrap()]),
            []
        );
        assert_eq!(merge_nuget_configs(&[]), []);
    }

    fn parsed(text: &str) -> NuGetConfig {
        parse_nuget_config(text).unwrap()
    }

    #[test]
    fn merge_applies_highest_precedence_first_and_replaces_by_name_in_place() {
        // synthetic
        let project = parsed(
            r#"<configuration><packageSources>
                <add key="B" value="https://project.test/b" />
                <add key="Extra" value="https://project.test/extra" />
            </packageSources></configuration>"#,
        );
        let user = parsed(
            r#"<configuration><packageSources>
                <add key="a" value="https://user.test/a" />
                <add key="b" value="https://user.test/b" />
            </packageSources></configuration>"#,
        );
        let merged = merge_nuget_configs(&[project, user]);
        assert_eq!(
            merged,
            [
                source("a", "https://user.test/a"),
                source("B", "https://project.test/b"),
                source("Extra", "https://project.test/extra"),
            ]
        );
    }

    #[test]
    fn merge_clear_in_a_higher_config_drops_lower_configs_only() {
        // synthetic
        let project = parsed(
            r#"<configuration><packageSources><clear />
                <add key="only" value="https://project.test/only" />
            </packageSources></configuration>"#,
        );
        let user = parsed(
            r#"<configuration><packageSources>
                <add key="user" value="https://user.test/index.json" />
            </packageSources></configuration>"#,
        );
        assert_eq!(
            merge_nuget_configs(&[project, user.clone()]),
            [source("only", "https://project.test/only")]
        );
        let lower_clear =
            parsed("<configuration><packageSources><clear /></packageSources></configuration>");
        assert_eq!(
            merge_nuget_configs(&[user, lower_clear]),
            [source("user", "https://user.test/index.json")]
        );
    }

    #[test]
    fn merge_disabled_sources_can_be_re_enabled_or_cleared_by_precedence() {
        // synthetic
        let sources = parsed(
            r#"<configuration><packageSources>
                <add key="one" value="https://one.test/index.json" />
                <add key="two" value="https://two.test/index.json" />
            </packageSources>
            <disabledPackageSources><add key="one" value="true" /><add key="two" value="true" /></disabledPackageSources>
            </configuration>"#,
        );
        let enable_one = parsed(
            r#"<configuration><disabledPackageSources><add key="ONE" value="false" /></disabledPackageSources></configuration>"#,
        );
        let merged = merge_nuget_configs(&[enable_one, sources.clone()]);
        let names: Vec<&str> = merged.iter().map(|source| source.name.as_str()).collect();
        assert_eq!(names, ["one"]);

        let clear_disabled = parsed(
            r#"<configuration><disabledPackageSources><clear /></disabledPackageSources></configuration>"#,
        );
        assert_eq!(merge_nuget_configs(&[clear_disabled, sources]).len(), 2);
    }

    #[test]
    fn nuget_org_is_recognised_by_host_only() {
        // synthetic
        assert!(is_nuget_org_url("https://api.nuget.org/v3/index.json"));
        assert!(is_nuget_org_url("HTTPS://API.NuGet.org:443/v3/index.json"));
        assert!(is_nuget_org_url(
            "https://user:pw@api.nuget.org/v3/index.json"
        ));
        assert!(!is_nuget_org_url(
            "https://api.nuget.org@evil.test/v3/index.json"
        ));
        assert!(!is_nuget_org_url(
            "https://evil.test/api.nuget.org/v3/index.json"
        ));
        assert!(!is_nuget_org_url(
            "https://api.nuget.org.evil.test/v3/index.json"
        ));
        assert!(!is_nuget_org_url("https://www.nuget.org/api/v2"));
        assert!(!is_nuget_org_url("/var/feeds/api.nuget.org"));
        assert!(!is_nuget_org_url(""));
    }

    #[test]
    fn nuget_org_service_index_constant_is_a_nuget_org_url() {
        assert!(is_nuget_org_url(NUGET_ORG_SERVICE_INDEX_URL));
    }

    // -- README text ----------------------------------------------------------------------

    #[test]
    fn badges_after_a_heading_leave_the_heading_alone() {
        // real: the README of Serilog 4.0.0 as nuget.org serves it
        let readme = include_str!("fixtures_nuget/readme_serilog.md");

        let text = strip_readme_images(readme);

        assert_eq!(text.lines().next(), Some("# Serilog"));
        assert!(!text.contains("!["));
        assert!(!text.contains("img.shields.io"));
        assert!(text.contains("Serilog is a diagnostic logging library"));
    }

    #[test]
    fn a_heading_that_starts_with_a_logo_keeps_its_name() {
        // real: the README of Newtonsoft.Json 13.0.4
        let readme = include_str!("fixtures_nuget/readme_newtonsoft.md");

        let text = strip_readme_images(readme);

        assert_eq!(text.lines().next(), Some("# Json.NET"));
        assert!(!text.contains("!["));
        assert!(!text.contains("shields.io"));
    }

    #[test]
    fn image_markdown_and_layout_tags_go_and_text_stays() {
        let text = strip_readme_images(
            "<p align=\"center\">\n  <img src=\"logo.png\" width=\"80\" />\n</p>\n\n![alt text](a.png) Plain [link](https://x) text\n[![b](i.svg)](https://l) after\n<a href=\"u\">kept words</a>\n",
        );

        assert_eq!(text, "\nPlain [link](https://x) text\nafter\nkept words\n");
    }

    #[test]
    fn an_empty_heading_is_dropped_and_code_fences_are_left_alone() {
        let text = strip_readme_images(
            "# ![logo](a.png)\n## Usage\n```html\n<img src=\"x\"> ![kept](in-code.png)\n```\n### [![only](b.svg)](l)\n",
        );

        assert_eq!(
            text,
            "## Usage\n```html\n<img src=\"x\"> ![kept](in-code.png)\n```\n"
        );
    }

    #[test]
    fn a_broken_image_is_left_as_it_is_and_nested_brackets_work() {
        assert_eq!(
            strip_readme_images("![unclosed(a.png)"),
            "![unclosed(a.png)"
        );
        assert_eq!(strip_readme_images("x ![a [b] c](u(1).png) y"), "x y");
        assert_eq!(strip_readme_images("naïve ![é](ü.png) text"), "naïve text");
    }

    #[test]
    fn the_vulnerability_index_lists_base_then_update() {
        let pages = parse_vulnerability_index(VULNERABILITY_INDEX).unwrap();

        assert_eq!(
            pages
                .iter()
                .map(|page| page.name.as_str())
                .collect::<Vec<_>>(),
            ["base", "update"]
        );
        assert!(pages[0].url.ends_with("vulnerability.base.json"));
        assert!(parse_vulnerability_index("{}").is_err());
    }

    fn data() -> VulnerabilityData {
        let mut data = VulnerabilityData::default();
        data.add_page(VULNERABILITY_BASE).unwrap();
        data.add_page(VULNERABILITY_UPDATE).unwrap();
        data
    }

    fn affecting(data: &VulnerabilityData, id: &str, version: &str) -> Vec<(u8, String)> {
        data.affecting(id, &NuGetVersion::parse(version).unwrap())
            .into_iter()
            .map(|advisory| (advisory.severity, advisory.url))
            .collect()
    }

    #[test]
    fn a_version_inside_a_range_is_vulnerable_and_the_fixed_one_is_not() {
        let data = data();

        assert_eq!(
            affecting(&data, "Newtonsoft.Json", "12.0.1"),
            [(
                2,
                "https://github.com/advisories/GHSA-5crp-9r3c-p9vr".to_string()
            )]
        );
        assert_eq!(affecting(&data, "newtonsoft.json", "13.0.1"), []);
        assert_eq!(affecting(&data, "Newtonsoft.Json", "13.0.4"), []);
        assert_eq!(affecting(&data, "Serilog", "1.0.0"), []);
    }

    #[test]
    fn overlapping_ranges_of_one_advisory_count_once_and_other_ranges_still_match() {
        let data = data();

        // 8.0.0 is in [7.0.0, 8.0.4) and in [8.0.0, 8.0.4]: two advisories, the second twice.
        let found = affecting(&data, "System.Text.Json", "8.0.0");
        assert_eq!(found.len(), 2);
        assert_eq!(affecting(&data, "System.Text.Json", "8.0.4").len(), 1);
        assert_eq!(affecting(&data, "System.Text.Json", "8.0.5"), []);
        assert_eq!(affecting(&data, "System.Text.Json", "6.0.9").len(), 1);
    }

    #[test]
    fn the_update_page_adds_to_the_base_page() {
        let data = data();

        assert_eq!(affecting(&data, "Refitter", "2.1.0").len(), 1);
        assert_eq!(affecting(&data, "Refitter", "2.1.1"), []);
    }

    #[test]
    fn a_page_that_is_not_an_object_is_an_error_and_an_unreadable_range_is_skipped() {
        let mut data = VulnerabilityData::default();
        assert!(data.add_page("[]").is_err());

        // synthetic
        data.add_page(
            r#"{"x":[{"url":"u1","severity":3,"versions":"$(V)"},{"url":"u2","severity":3,"versions":"[1.0]"}]}"#,
        )
        .unwrap();
        assert_eq!(affecting(&data, "x", "1.0.0"), [(3, "u2".to_string())]);
    }
    #[test]
    fn data_for_some_ids_keeps_only_their_advisories_and_says_what_it_covers() {
        let mut data = VulnerabilityData::only_ids(["Newtonsoft.Json".to_string()]);
        data.add_page(VULNERABILITY_BASE).unwrap();
        data.add_page(VULNERABILITY_UPDATE).unwrap();

        assert_eq!(data.package_count(), 1);
        assert_eq!(
            affecting(&data, "Newtonsoft.Json", "12.0.1"),
            [(
                2,
                "https://github.com/advisories/GHSA-5crp-9r3c-p9vr".to_string()
            )]
        );
        assert_eq!(
            affecting(&data, "System.Text.Json", "8.0.0"),
            [],
            "an id that was not wanted is dropped while the page is read"
        );
        assert_eq!(affecting(&data, "Refitter", "2.1.0"), []);
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<BTreeSet<_>>();
        assert!(data.covers(&ids(&["newtonsoft.json"])));
        assert!(!data.covers(&ids(&["newtonsoft.json", "serilog"])));
        assert!(VulnerabilityData::default().covers(&ids(&["anything"])));
        assert!(
            VulnerabilityData::only_ids(["x".to_string()])
                .add_page("[]")
                .is_err()
        );
    }

    #[test]
    fn the_deprecation_of_a_leaf_is_read_without_building_the_rest_of_it() {
        let leaves = parse_deprecation_page(REGISTRATION_PAGE_DEPRECATED).unwrap();

        assert_eq!(
            leaves
                .iter()
                .map(|leaf| leaf.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0-rc2-final", "0.0.2-preview"]
        );
        let deprecation = leaves[1].deprecation.as_ref().expect("deprecated");
        assert_eq!(deprecation.reasons, ["Legacy"]);
        assert_eq!(
            deprecation
                .alternate_package
                .as_ref()
                .map(|package| package.id.as_str()),
            Some("Azure.Messaging.ServiceBus")
        );
        let full = parse_registration_page(REGISTRATION_PAGE_DEPRECATED).unwrap();
        assert_eq!(
            full.entries.unwrap()[1].deprecation.as_ref(),
            Some(deprecation),
            "the same deprecation as the full parse"
        );

        let index = parse_deprecation_index(REGISTRATION_INDEX_PAGED).unwrap();
        assert_eq!(index.len(), 2);
        assert!(index.iter().all(|page| page.leaves.is_none()));
        assert!(index[1].url.ends_with("4.4.1-dev-02453.json"));
        let inline = parse_deprecation_index(REGISTRATION_INDEX_INLINE).unwrap();
        assert!(inline.iter().all(|page| page.leaves.is_some()));
    }
}
