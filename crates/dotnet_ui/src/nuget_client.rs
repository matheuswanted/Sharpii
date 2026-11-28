use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use async_compression::futures::bufread::GzipDecoder;
use collections::HashMap;
use dotnet::{
    AssetsPackage, CentralPackages, Deprecation, DeprecationLeaf, NUGET_ORG_SERVICE_INDEX_URL,
    NuGetConfig, NuGetVersion, PackageEntry, PackageSource, ProjectFile, ProjectPackages,
    RegistrationPage, SearchPackage, SearchQuery, SearchResponse, ServiceIndex, Solution,
    VulnerabilityData, central_props_candidates, flat_container_versions_url, installed_packages,
    merge_nuget_configs, parse_assets, parse_deprecation_index, parse_deprecation_page,
    parse_flat_container_versions, parse_nuget_config, parse_package_search,
    parse_registration_index, parse_registration_page, parse_search_response, parse_service_index,
    parse_vulnerability_index, readme_url, registration_index_url, remove_package_version,
    search_arguments, search_url, unused_central_versions,
};
use fs::Fs;
use futures::{AsyncReadExt as _, StreamExt as _, io::BufReader};
use gpui::AsyncApp;
use http_client::{AsyncBody, HttpClient, StatusCode};

use crate::test_runner::{DotnetInvocation, ProcessEvent, TestLauncher};

pub(crate) const PAGE_SIZE: u32 = 20;

const CONFIG_FILE_NAMES: [&str; 3] = ["NuGet.Config", "nuget.config", "NuGet.config"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectInfo {
    pub path: PathBuf,
    pub name: String,
    /// As the solution lists it, relative to the solution directory.
    pub relative: String,
    pub target_frameworks: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct CentralFile {
    pub path: PathBuf,
    pub packages: CentralPackages,
}

/// What the solution's files say, read in one pass.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    pub projects: Vec<ProjectInfo>,
    pub packages: Vec<ProjectPackages>,
    pub central: Vec<CentralFile>,
    /// Project path to the index in `central` of the props file that applies to it.
    pub central_of: HashMap<PathBuf, usize>,
    /// Projects whose file was read but is not valid: they list no packages, and what they
    /// restored says nothing about what they ask for now.
    pub unreadable: BTreeSet<PathBuf>,
    /// When each project file and central props file was saved: a save that changes nothing
    /// the page reads still makes the restore of that project out of date.
    pub modified: BTreeMap<PathBuf, std::time::SystemTime>,
    pub warnings: Vec<String>,
}

pub(crate) async fn load_solution_files(fs: Arc<dyn Fs>, solution_file: PathBuf) -> Result<Loaded> {
    let solution_directory = solution_file
        .parent()
        .context("the solution file has no directory")?
        .to_path_buf();
    let text = fs.load(&solution_file).await.with_context(|| {
        format!(
            "could not read {}",
            relative_name(&solution_file, &solution_directory)
        )
    })?;
    let solution = Solution::parse(&solution_file.to_string_lossy(), &text)?;
    let mut loaded = Loaded::default();
    let mut props_cache: HashMap<PathBuf, Option<usize>> = HashMap::default();
    for entry in solution.projects() {
        let path = solution_directory.join(&entry.path);
        let Ok(project_text) = fs.load(&path).await else {
            loaded
                .warnings
                .push(format!("{} could not be read.", entry.name));
            continue;
        };
        if let Some(saved_at) = modified_time(fs.as_ref(), &path).await {
            loaded.modified.insert(path.clone(), saved_at);
        }
        let target_frameworks = ProjectFile::parse(&project_text)
            .map(|file| file.target_frameworks)
            .unwrap_or_default();
        let central = central_for_project(
            &fs,
            &path,
            &solution_directory,
            &mut loaded,
            &mut props_cache,
        )
        .await;
        let packages = match installed_packages(
            &project_text,
            central.map(|index| &loaded.central[index].packages),
        ) {
            Ok(packages) => packages,
            Err(error) => {
                loaded.warnings.push(format!(
                    "{} has an unreadable project file: {error}",
                    entry.name
                ));
                loaded.unreadable.insert(path.clone());
                Vec::new()
            }
        };
        if let Some(index) = central {
            loaded.central_of.insert(path.clone(), index);
        }
        loaded.packages.push(ProjectPackages {
            project: path.to_string_lossy().into_owned(),
            packages,
        });
        loaded.projects.push(ProjectInfo {
            path,
            name: entry.name.clone(),
            relative: entry.path.clone(),
            target_frameworks,
        });
    }
    Ok(loaded)
}

/// A file as the page names it: relative to the solution directory, else the file name.
fn relative_name(path: &Path, solution_directory: &Path) -> String {
    path.strip_prefix(solution_directory)
        .ok()
        .or_else(|| path.file_name().map(Path::new))
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

async fn central_for_project(
    fs: &Arc<dyn Fs>,
    project_path: &Path,
    solution_directory: &Path,
    loaded: &mut Loaded,
    cache: &mut HashMap<PathBuf, Option<usize>>,
) -> Option<usize> {
    let root = project_path.ancestors().last().unwrap_or(project_path);
    for candidate in central_props_candidates(project_path, root) {
        if let Some(found) = cache.get(&candidate) {
            if found.is_some() {
                return *found;
            }
            continue;
        }
        let found = match fs.load(&candidate).await {
            Ok(text) => match CentralPackages::parse(&text) {
                Ok(packages) => {
                    if let Some(saved_at) = modified_time(fs.as_ref(), &candidate).await {
                        loaded.modified.insert(candidate.clone(), saved_at);
                    }
                    loaded.central.push(CentralFile {
                        path: candidate.clone(),
                        packages,
                    });
                    Some(loaded.central.len() - 1)
                }
                Err(error) => {
                    loaded.warnings.push(format!(
                        "{} could not be read: {error}",
                        relative_name(&candidate, solution_directory)
                    ));
                    None
                }
            },
            Err(_) => None,
        };
        cache.insert(candidate, found);
        if found.is_some() {
            return found;
        }
    }
    None
}

/// The package sources in force for the solution: the NuGet.Config files from the solution
/// directory upwards, then the user-level one. Those files hold credentials, so only
/// `parse_nuget_config` reads them (it skips the credential sections) and nothing from them is
/// logged: a failure is reported with the path alone.
pub(crate) async fn read_package_sources(
    fs: &dyn Fs,
    solution_directory: &Path,
) -> Vec<PackageSource> {
    let mut configs = Vec::new();
    for directory in solution_directory.ancestors() {
        for name in CONFIG_FILE_NAMES {
            if let Some(config) = load_config(fs, &directory.join(name)).await {
                configs.push(config);
                break;
            }
        }
    }
    let user_config = paths::home_dir()
        .join(".nuget")
        .join("NuGet")
        .join("NuGet.Config");
    if let Some(config) = load_config(fs, &user_config).await {
        configs.push(config);
    }
    if configs.is_empty() {
        return vec![PackageSource {
            name: "nuget.org".to_string(),
            url: NUGET_ORG_SERVICE_INDEX_URL.to_string(),
            protocol_version: Some("3".to_string()),
            is_nuget_org: true,
        }];
    }
    merge_nuget_configs(&configs)
}

async fn load_config(fs: &dyn Fs, path: &Path) -> Option<NuGetConfig> {
    if !fs.is_file(path).await {
        return None;
    }
    let Ok(text) = fs.load(path).await else {
        log::warn!("NuGet.Config {} could not be read", path.display());
        return None;
    };
    match parse_nuget_config(&text) {
        Ok(config) => Some(config),
        Err(_) => {
            log::warn!("NuGet.Config {} is not valid", path.display());
            None
        }
    }
}

async fn fetch_text(http: &Arc<dyn HttpClient>, url: &str) -> Result<Option<String>> {
    let mut response = http
        .get(url, AsyncBody::default(), true)
        .await
        .with_context(|| format!("could not reach {url}"))?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .with_context(|| format!("could not read the answer of {url}"))?;
    ensure!(status.is_success(), "{url} answered {status}");
    if body.starts_with(&[0x1f, 0x8b]) {
        let mut decompressed = Vec::new();
        GzipDecoder::new(BufReader::new(body.as_slice()))
            .read_to_end(&mut decompressed)
            .await
            .with_context(|| format!("could not decompress the answer of {url}"))?;
        body = decompressed;
    }
    Ok(Some(
        String::from_utf8(body).context("the answer is not text")?,
    ))
}

pub(crate) async fn load_service_index(http: Arc<dyn HttpClient>) -> Result<ServiceIndex> {
    let text = fetch_text(&http, NUGET_ORG_SERVICE_INDEX_URL)
        .await?
        .context("the nuget.org service index is missing")?;
    parse_service_index(&text)
}

pub(crate) async fn search_nuget_org(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    query: String,
    skip: u32,
    include_prerelease: bool,
) -> Result<SearchResponse> {
    let url = search_url(
        &index.search_query,
        &query,
        skip,
        PAGE_SIZE,
        include_prerelease,
    );
    let text = fetch_text(&http, &url)
        .await?
        .context("nuget.org search is not available")?;
    parse_search_response(&text)
}

pub(crate) struct RemoteDetails {
    /// Every version nuget.org lists, oldest first.
    pub versions: Vec<String>,
    pub entries: Vec<PackageEntry>,
    /// Every registration page, without its entries: `load_registration_page` brings the one
    /// that holds a version in again when that version is chosen.
    pub pages: Vec<RegistrationPage>,
}

pub(crate) async fn load_remote_details(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    id: String,
) -> Result<Option<RemoteDetails>> {
    let flat = fetch_text(
        &http,
        &flat_container_versions_url(&index.package_base_address, &id),
    )
    .await;
    let registration = load_registration(&http, &index, &id).await;
    match (flat, registration) {
        (Ok(None), Ok(None)) => Ok(None),
        (Err(error), Err(_)) => Err(error),
        (flat, registration) => {
            let mut versions = match flat {
                Ok(Some(text)) => parse_flat_container_versions(&text)?,
                _ => Vec::new(),
            };
            let (entries, pages) = registration.ok().flatten().unwrap_or_default();
            if versions.is_empty() {
                versions = entries.iter().map(|entry| entry.version.clone()).collect();
            }
            Ok(Some(RemoteDetails {
                versions,
                entries,
                pages,
            }))
        }
    }
}

/// The registration index, with the newest page fetched for the default selection. The older
/// pages stay in the second part of the answer until a version in them is chosen.
async fn load_registration(
    http: &Arc<dyn HttpClient>,
    index: &ServiceIndex,
    id: &str,
) -> Result<Option<(Vec<PackageEntry>, Vec<RegistrationPage>)>> {
    let Some(text) =
        fetch_text(http, &registration_index_url(&index.registrations_base, id)).await?
    else {
        return Ok(None);
    };
    let registration = parse_registration_index(&text)?;
    drop(text);
    let mut entries: Vec<PackageEntry> = registration.inline_entries().cloned().collect();
    let newest = registration
        .pages
        .iter()
        .rfind(|page| page.entries.is_none() && !page.url.is_empty())
        .map(|page| page.url.clone());
    let pages: Vec<RegistrationPage> = registration
        .pages
        .into_iter()
        .filter(|page| !page.url.is_empty())
        .map(|page| RegistrationPage {
            entries: None,
            ..page
        })
        .collect();
    if let Some(newest) = newest {
        entries.extend(load_registration_page(http.clone(), newest).await?);
    }
    Ok(Some((entries, pages)))
}

pub(crate) async fn load_registration_page(
    http: Arc<dyn HttpClient>,
    url: String,
) -> Result<Vec<PackageEntry>> {
    let text = fetch_text(&http, &url)
        .await?
        .with_context(|| format!("{url} is missing"))?;
    Ok(parse_registration_page(&text)?.entries.unwrap_or_default())
}

pub(crate) async fn load_readme(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    id: String,
    version: String,
) -> Result<Option<String>> {
    fetch_text(
        &http,
        &readme_url(&index.package_base_address, &id, &version),
    )
    .await
}

/// Every version of `id` nuget.org lists, oldest first; `None` when it has no such package.
pub(crate) async fn load_package_versions(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    id: String,
) -> Result<Option<Vec<String>>> {
    match fetch_text(
        &http,
        &flat_container_versions_url(&index.package_base_address, &id),
    )
    .await?
    {
        Some(text) => Ok(Some(parse_flat_container_versions(&text)?)),
        None => Ok(None),
    }
}

/// What nuget.org knows about the vulnerabilities of `ids`: the pages of its VulnerabilityInfo
/// resource, `base` first. The pages list every package on nuget.org; only the advisories of
/// `ids` are kept, and each page is dropped as soon as it has been read.
pub(crate) async fn load_vulnerability_data(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    ids: BTreeSet<String>,
) -> Result<VulnerabilityData> {
    let url = index
        .vulnerability_info
        .context("nuget.org does not offer vulnerability data")?;
    let text = fetch_text(&http, &url)
        .await?
        .context("the nuget.org vulnerability index is missing")?;
    let mut data = VulnerabilityData::only_ids(ids);
    for page in parse_vulnerability_index(&text)? {
        let text = fetch_text(&http, &page.url)
            .await?
            .with_context(|| format!("the vulnerability page {} is missing", page.name))?;
        data.add_page(&text)?;
    }
    Ok(data)
}

/// The deprecation of one version of a package, from its registration leaf. The registration
/// index is read first; the page that holds the version is fetched when it is not inline. Only
/// the version and the deprecation of each leaf are built.
pub(crate) async fn load_deprecation(
    http: Arc<dyn HttpClient>,
    index: ServiceIndex,
    id: String,
    version: NuGetVersion,
) -> Result<Option<Deprecation>> {
    let Some(text) = fetch_text(
        &http,
        &registration_index_url(&index.registrations_base, &id),
    )
    .await?
    else {
        return Ok(None);
    };
    let pages = parse_deprecation_index(&text)?;
    drop(text);
    let leaf = |leaves: &[DeprecationLeaf]| {
        leaves
            .iter()
            .find(|leaf| NuGetVersion::parse(&leaf.version).is_ok_and(|known| known == version))
            .map(|leaf| leaf.deprecation.clone())
    };
    for page in &pages {
        let covers = matches!(
            (NuGetVersion::parse(&page.lower), NuGetVersion::parse(&page.upper)),
            (Ok(lower), Ok(upper)) if lower <= version && version <= upper
        );
        if !covers {
            continue;
        }
        let fetched;
        let leaves: &[DeprecationLeaf] = match &page.leaves {
            Some(leaves) => leaves,
            None if !page.url.is_empty() => {
                let text = fetch_text(&http, &page.url)
                    .await?
                    .with_context(|| format!("{} is missing", page.url))?;
                fetched = parse_deprecation_page(&text)?;
                &fetched
            }
            None => continue,
        };
        if let Some(found) = leaf(leaves) {
            return Ok(found);
        }
    }
    Ok(None)
}

/// What a restore left for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Restored {
    pub packages: Vec<AssetsPackage>,
    /// Lower-case ids the project asked for when it was restored; `None` when the file does
    /// not say.
    pub direct: Option<BTreeSet<String>>,
    /// The project file, or the props file that gives it versions, was saved after the restore.
    pub project_newer: bool,
}

/// The project files whose restored set is wanted: each project with the files that decide
/// what it asks for (the project file itself, and the central props file when it has one).
#[derive(Clone)]
pub(crate) struct AssetsRequest {
    pub project: PathBuf,
    pub inputs: Vec<PathBuf>,
}

/// The packages the last restore resolved for each project, read from `obj/project.assets.json`;
/// `None` for a project without a readable assets file.
pub(crate) async fn read_assets(
    fs: Arc<dyn Fs>,
    requests: Vec<AssetsRequest>,
) -> Vec<(PathBuf, Option<Restored>)> {
    let mut assets = Vec::new();
    for request in requests {
        let file = request
            .project
            .parent()
            .map(|directory| directory.join("obj").join("project.assets.json"));
        let restored = match file {
            Some(file) => match fs.load(&file).await {
                Ok(text) => match parse_assets(&text) {
                    Ok(parsed) => {
                        let restored_at = modified_time(fs.as_ref(), &file).await;
                        let mut project_newer = false;
                        if let Some(restored_at) = restored_at {
                            for input in &request.inputs {
                                project_newer |= modified_time(fs.as_ref(), input)
                                    .await
                                    .is_some_and(|saved_at| saved_at > restored_at);
                            }
                        }
                        Some(Restored {
                            packages: parsed.packages,
                            direct: parsed.direct,
                            project_newer,
                        })
                    }
                    Err(_) => None,
                },
                Err(_) => None,
            },
            None => None,
        };
        assets.push((request.project, restored));
    }
    assets
}

async fn modified_time(fs: &dyn Fs, path: &Path) -> Option<std::time::SystemTime> {
    let metadata = fs.metadata(path).await.ok().flatten()?;
    Some(metadata.mtime.timestamp_for_user())
}

pub(crate) struct DotnetOutput {
    pub lines: Vec<String>,
}

/// How `dotnet` is started for this solution: the launcher, the solution directory and the
/// environment of its shell.
#[derive(Clone)]
pub(crate) struct Cli {
    pub launcher: TestLauncher,
    pub directory: PathBuf,
    pub environment: HashMap<String, String>,
}

impl Cli {
    /// Every `dotnet` the page starts: no MSBuild worker nodes or build server left behind, in
    /// English so the output can be read for errors.
    pub(crate) fn invocation(&self, arguments: Vec<String>) -> DotnetInvocation {
        let mut environment = self.environment.clone();
        environment.insert("DOTNET_CLI_UI_LANGUAGE".to_string(), "en".to_string());
        environment.insert("MSBUILDDISABLENODEREUSE".to_string(), "1".to_string());
        environment.insert("DOTNET_CLI_USE_MSBUILD_SERVER".to_string(), "0".to_string());
        DotnetInvocation {
            arguments,
            directory: self.directory.clone(),
            environment,
        }
    }

    /// Runs `dotnet` to its end and gathers stdout. Dropping the future kills the process.
    async fn run(&self, arguments: Vec<String>, cx: &mut AsyncApp) -> Result<DotnetOutput> {
        let launcher = self.launcher.0.clone();
        let invocation = self.invocation(arguments);
        let process = cx.update(|cx| launcher.launch_stdout_only(invocation, cx))?;
        Self::collect(process).await
    }

    async fn collect(mut process: crate::test_runner::RunningProcess) -> Result<DotnetOutput> {
        let mut lines = Vec::new();
        while let Some(event) = process.events.next().await {
            match event {
                ProcessEvent::Line(line) => lines.push(line),
                ProcessEvent::Exited(_) => break,
            }
        }
        Ok(DotnetOutput { lines })
    }

    /// `dotnet package search` against one source; the CLI authenticates by itself.
    pub(crate) async fn search(
        &self,
        source_name: &str,
        term: &str,
        skip: u32,
        include_prerelease: bool,
        cx: &mut AsyncApp,
    ) -> Result<Vec<SearchPackage>> {
        let arguments = search_arguments(&SearchQuery {
            term: term.to_string(),
            take: Some(PAGE_SIZE),
            skip: Some(skip),
            sources: vec![source_name.to_string()],
            prerelease: include_prerelease,
            exact_match: false,
        })?;
        let output = self.run(arguments, cx).await?;
        let report = parse_package_search(&output.lines.join("\n"))?;
        let packages: Vec<SearchPackage> = report
            .search_result
            .into_iter()
            .flat_map(|source| source.packages)
            .collect();
        if packages.is_empty()
            && let Some(problem) = report.problems.first()
        {
            anyhow::bail!("{source_name}: {}", problem.text);
        }
        Ok(packages)
    }

    /// The versions of one package id on a source that is not nuget.org.
    pub(crate) async fn versions(
        &self,
        source_name: &str,
        id: &str,
        include_prerelease: bool,
        cx: &mut AsyncApp,
    ) -> Result<Vec<String>> {
        let arguments = search_arguments(&SearchQuery {
            term: id.to_string(),
            take: None,
            skip: None,
            sources: vec![source_name.to_string()],
            prerelease: include_prerelease,
            exact_match: true,
        })?;
        let output = self.run(arguments, cx).await?;
        let report = parse_package_search(&output.lines.join("\n"))?;
        Ok(report
            .versions_of(id)
            .into_iter()
            .map(|version| version.as_str().to_string())
            .collect())
    }
}

/// After a remove under central versions: drops the `PackageVersion` line of `id` from every
/// props file that applies to the affected projects and that no project references any more.
/// Returns the files that were rewritten.
pub(crate) async fn remove_orphaned_versions(
    fs: Arc<dyn Fs>,
    solution_file: PathBuf,
    id: String,
    affected: Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let loaded = load_solution_files(fs.clone(), solution_file).await?;
    let mut indexes: Vec<usize> = affected
        .iter()
        .filter_map(|project| loaded.central_of.get(project).copied())
        .collect();
    indexes.sort_unstable();
    indexes.dedup();
    let mut rewritten = Vec::new();
    for index in indexes {
        let Some(file) = loaded.central.get(index) else {
            continue;
        };
        let users: Vec<ProjectPackages> = loaded
            .packages
            .iter()
            .filter(|packages| loaded.central_of.get(Path::new(&packages.project)) == Some(&index))
            .cloned()
            .collect();
        if !unused_central_versions(&file.packages, &users)
            .iter()
            .any(|unused| unused.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let text = fs
            .load(&file.path)
            .await
            .with_context(|| format!("could not read {}", file.path.display()))?;
        let updated = remove_package_version(&text, &id)
            .with_context(|| format!("{} was not changed", file.path.display()))?;
        fs.atomic_write(file.path.clone(), updated)
            .await
            .with_context(|| format!("could not write {}", file.path.display()))?;
        rewritten.push(file.path.clone());
    }
    Ok(rewritten)
}
