// dotnet-fork:
mod build_output;
mod debug_variables;
mod endpoint_search;
mod endpoints;
mod http_client_urls;
mod launch;
mod launch_settings;
mod leave_try;
mod migrations;
mod namespace_sync;
mod nuget_api;
mod packages;
mod project;
mod route_template;
mod scaffold;
mod solution;
mod solution_tree;
mod templates;
mod test_discovery;
mod test_explorer;
mod test_failure;
mod test_filter;
mod test_run;
mod test_source;
#[cfg(test)]
mod test_support;
mod test_target;
mod test_transcript;
mod test_tree;
mod trx;
mod xml;

// dotnet-fork:
pub use build_output::{
    BuildCommand, BuildDiagnostic, BuildOutcome, BuildPosition, BuildReport, BuildSeverity,
    BuiltOutput, FileProblems, OutputState, build_command_arguments, build_report, build_summary,
    classify_output, clean_summary, merge_incremental, parse_build_output, parse_built_outputs,
};
pub use debug_variables::{Pins, is_bare_type_name, is_pinnable_member, type_suffix};
pub use endpoint_search::{
    Alignment, EndpointQuery, IndexedEndpoint, MAX_SOURCE_BYTES, MatchRank, UrlMatch, browse,
    is_dotnet_directory, is_endpoint_source, is_project_file, match_client_url, match_urls,
    scan_source,
};
pub use endpoints::{
    Endpoint, FileEndpointScan, GroupHelperCall, UnresolvedKind, UnresolvedSite,
    combine_route_parts, extract_constant_initializer, extract_endpoints,
    extract_endpoints_detailed, parse_constant_from_hover,
};
pub use http_client_urls::{HttpClientUrl, extract_http_client_urls};
pub use launch::{
    DebugLaunch, LaunchEntry, LaunchSelection, RunnableProject, browser_url, build_arguments,
    debug_blocker, debug_launch, effective_solution, is_root_project_file_name, launch_sources,
    listening_url, run_arguments, runnable_project, select, split_command_line, wants_browser,
    watch_arguments, working_directory,
};
pub use launch_settings::{LaunchProfile, parse_launch_settings};
pub use leave_try::leaves_try_with_finally;
pub use migrations::{
    MigrationDesignerKind, VSLS_MIGRATIONS_TARGETS, VSLS_MIGRATIONS_TARGETS_FILE_NAME,
    classify_migration_designer, ensure_targets_file, format_pinned_file, write_pinned_file_atomic,
};
pub use namespace_sync::{
    FileNamespaceChange, NamespaceDecl, NamespaceStyleDecl, NamespaceSyncPlan, TextSpanEdit,
    UsingReferenceChange, apply_text_edits, find_namespace_declarations, is_syncable_csharp_path,
    plan_namespace_sync,
};
pub use nuget_api::{
    AffectingAdvisory, AlternatePackage, Dependency, DependencyGroup, Deprecation, DeprecationLeaf,
    DeprecationPage, NUGET_ORG_SERVICE_INDEX_URL, NuGetConfig, PackageEntry, PackageSource,
    PackageVulnerability, RegistrationIndex, RegistrationPage, SearchResponse, SearchResult,
    SearchVersion, ServiceIndex, VulnerabilityData, VulnerabilityPageRef, autocomplete_url,
    best_dependency_group, flat_container_versions_url, format_downloads, icon_url,
    is_nuget_org_url, latest_entry, latest_version, merge_nuget_configs, nuspec_url,
    parse_deprecation_index, parse_deprecation_page, parse_flat_container_versions,
    parse_nuget_config, parse_registration_index, parse_registration_page, parse_search_response,
    parse_service_index, parse_vulnerability_index, readme_url, registration_index_url, search_url,
    severity_label, strip_readme_images,
};
pub use packages::{
    AddPackage, AssetsPackage, CENTRAL_PACKAGES_FILE_NAME, CentralPackageVersion, CentralPackages,
    ChangeOutcome, InstalledPackage, NuGetVersion, PackageUpdate, PackageUsage,
    ProjectPackageVersion, ProjectPackages, RequestedVersion, RestoredAssets, SearchPackage,
    SearchProblem, SearchQuery, SearchReport, SearchSource, VersionRange, VersionSource,
    add_arguments, central_props_candidates, change_outcome, classify_requested_version,
    display_version, first_error_line, installed_packages, is_newer, merge_solution_packages,
    parse_assets, parse_assets_packages, parse_package_search, remove_arguments,
    remove_package_version, restore_is_current, restored_version, search_arguments,
    unused_central_versions, update_arguments, update_commands,
};
pub use project::{
    ItemAction, ItemKind, PackageReference, ProjectFile, ProjectItem, nested_project_directories,
};
pub use route_template::{InterpolatedSegment, RouteTemplate};
pub use scaffold::{
    CSharpTemplateKind, NamespaceStyle, ParsedTypeInput, RenderedCSharpFile, ScaffoldError,
    compute_namespace, detect_namespace_style, parse_type_input, project_root_namespace,
    render_csharp_file, sanitize_namespace_segment,
};
pub use solution::{
    Solution, SolutionFile, SolutionFolder, SolutionItem, SolutionProject, add_solution_folder,
    entry_line, find_solution_files, remove_solution_folder,
};
pub use solution_tree::{
    DependencyNode, DependencyPackage, ProjectDependencies, ProjectFilesMode, RowKey, RowState,
    SolutionRow, TreeEntry, TreeEntryKind, planned_project_keys, resolve_project_reference,
    solution_tree_rows,
};
pub use templates::{
    NameError, NewArguments, ParameterChoice, ParameterForm, ParameterKind, SolutionAddOutcome,
    SolutionFormat, SolutionPlacement, SolutionRemoveOutcome, Template, TemplateCacheError,
    TemplateCatalog, TemplateCategory, TemplateGroup, TemplateKind, TemplateParameter,
    classify_sln_add, classify_sln_remove, command_path, display_path, group_templates,
    new_arguments, new_gitignore_arguments, new_solution_arguments, parameter_label,
    parse_dry_run_conflicts, parse_dry_run_created_paths, parse_template_cache,
    parse_template_table, pick_template, project_file_extension, restore_arguments,
    sln_add_arguments, sln_remove_arguments, solution_template, sort_languages, split_parameters,
    template_cache_path, template_category, validate_name,
};
pub use test_discovery::{
    AttributeUse, MergedTest, SourceFile, SourceTest, SourceTests, TEST_ATTRIBUTES, TestLocation,
    TestOrigin, assign_to_projects, attribute_spelling, merge_tests, merge_tests_after_edits,
    scan_attribute_uses, source_tests, source_tests_per_project, without_attribute_suffix,
};
pub use test_explorer::{
    ExplorerRow, HISTORY_LIMIT, HistoryEntry, ProjectTests, ProjectView, RunPlan, Summary,
    TestRowKey, TestState, TreeSource, format_duration, short_test_name, visible_rows,
};
pub use test_failure::{ExpectedActual, FrameGroup, fold_frames, parse_expected_actual};
pub use test_filter::{BuiltFilter, build_filter, escape_filter_value};
pub use test_run::{
    DiscoveryFailure, ProgressLine, RunFailure, RunFailureKind, SourceLocation, StackFrame,
    TestBuildMode, TestRunner, build_errors, command_line, compiler_errors, is_host_abort,
    is_test_run_start, merge_results, needs_restore_fallback, no_tests_ran_message,
    parse_discovery, parse_progress_line, run_failure, stack_frames, test_debug_environment,
    test_list_arguments, test_run_arguments, test_run_arguments_with_mode, test_runner,
};
pub use test_source::find_declaration_in_text;
pub use test_target::{
    SourcePosition, SourceSymbol, SourceSymbolKind, SourceTestTarget, TestTarget, nearest_project,
    process_ids, test_target_at, test_target_in_syntax_tree, test_target_with_row,
    testing_platform_host,
};
pub use test_transcript::{
    MAX_DETAILED_FAILURES, MAX_LISTED_ROWS, OUTPUT_TAIL_LINES, PathDisplay, TranscriptLeaf,
    file_uri, group_transcript, leaf_transcript, osc8_link, restore_escapes,
    restored_display_offset, run_output_header, sole_test_console_lines, to_crlf,
};
pub use test_tree::{ListedTest, NodeKind, TestNode, build_test_tree, parse_list_tests};
pub use trx::{MAX_CAPTURED_BYTES, Outcome, TestResult, parse_trx};
