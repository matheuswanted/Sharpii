use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context as _, Result};

/// Design-time MSBuild targets injected into Roslyn's process environment to exclude EF Core
/// `*.Designer.cs` migration files until they are opened in an editor tab.
pub const VSLS_MIGRATIONS_TARGETS: &str = include_str!("../resources/vsls-migrations.targets");

/// File name materialized inside the migrations data directory.
pub const VSLS_MIGRATIONS_TARGETS_FILE_NAME: &str = "vsls-migrations.targets";

static ATOMIC_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Why a file is classified as an excluded EF Core migration designer by `vsls-migrations.targets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationDesignerKind {
    /// Under a `Migrations/` directory segment (`**/Migrations/**/*.Designer.cs`).
    MigrationsDirectory,
    /// Outside `Migrations/`, matched by `VsLsAutoDetect=true`
    /// (`^\d{12,15}_.+\.Designer\.cs$`) with a sibling `<digits>_<Name>.cs` file.
    AutoDetected,
}

/// Classifies `path` (ideally relative to the owning `.csproj` directory, matching MSBuild's
/// `Compile` glob root) according to the same rules as `vsls-migrations.targets`:
///
/// 1. Any `*.Designer.cs` file inside a `Migrations/` path segment is excluded unconditionally.
/// 2. Any `<12..=15 digits>_<non-empty>.Designer.cs` file elsewhere is excluded if its sibling
///    `<digits>_<Name>.cs` exists (checked via `sibling_exists`).
pub fn classify_migration_designer(
    path: &Path,
    sibling_exists: impl FnOnce(&Path) -> bool,
) -> Option<MigrationDesignerKind> {
    let file_name = path.file_name()?.to_str()?;
    let stem = file_name.strip_suffix(".Designer.cs")?;

    if path
        .parent()
        .is_some_and(|parent| has_migrations_component(parent))
    {
        return Some(MigrationDesignerKind::MigrationsDirectory);
    }

    if !is_timestamped_migration_stem(stem) {
        return None;
    }

    let sibling_path = path.with_file_name(format!("{stem}.cs"));
    if sibling_exists(&sibling_path) {
        Some(MigrationDesignerKind::AutoDetected)
    } else {
        None
    }
}

fn has_migrations_component(directory: &Path) -> bool {
    directory.components().any(|component| {
        matches!(
            component,
            Component::Normal(segment) if segment == "Migrations"
        )
    })
}

fn is_timestamped_migration_stem(stem: &str) -> bool {
    let Some((digits, migration_name)) = stem.split_once('_') else {
        return false;
    };
    (12..=15).contains(&digits.len())
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && !migration_name.is_empty()
}

/// Formats the `VsLsPinnedFile` text content: sorted, deduplicated, one absolute path per line.
pub fn format_pinned_file<'a>(paths: impl IntoIterator<Item = &'a Path>) -> String {
    let unique: BTreeSet<String> = paths
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|line| !line.is_empty())
        .collect();
    let mut formatted = String::new();
    for line in unique {
        formatted.push_str(&line);
        formatted.push('\n');
    }
    formatted
}

/// Ensures `vsls-migrations.targets` exists in `directory` with the embedded contents. Avoids
/// rewriting when the file already matches so mtimes and MSBuild evaluation caches stay stable.
pub fn ensure_targets_file(directory: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(directory).with_context(|| {
        format!(
            "creating migrations targets directory {}",
            directory.display()
        )
    })?;
    let targets_path = directory.join(VSLS_MIGRATIONS_TARGETS_FILE_NAME);
    if std::fs::read_to_string(&targets_path)
        .ok()
        .is_some_and(|existing| existing == VSLS_MIGRATIONS_TARGETS)
    {
        return Ok(targets_path);
    }
    write_pinned_file_atomic(&targets_path, VSLS_MIGRATIONS_TARGETS)?;
    Ok(targets_path)
}

/// Atomically writes `content` to `path` via a unique sibling temp file followed by rename, so
/// concurrent MSBuild reads never observe a truncated pin or targets file.
pub fn write_pinned_file_atomic(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("pin file path has no parent directory: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating parent directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("pinned");
    let sequence = ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));

    let write_result =
        std::fs::write(&temp_path, content).and_then(|()| std::fs::rename(&temp_path, path));
    if let Err(error) = write_result {
        if let Err(remove_error) = std::fs::remove_file(&temp_path)
            && remove_error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| {
                format!(
                    "atomically writing {} (cleanup of {} also failed: {remove_error})",
                    path.display(),
                    temp_path.display()
                )
            });
        }
        return Err(error).with_context(|| format!("atomically writing {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pretty_assertions::assert_eq;

    use super::*;

    fn scratch_directory(name: &str) -> PathBuf {
        let sequence = ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "zed-dotnet-migrations-test-{}-{}-{sequence}",
            std::process::id(),
            name
        ));
        std::fs::create_dir_all(&directory).expect("create test scratch directory");
        directory
    }

    #[test]
    fn targets_resource_embeds_design_time_guard() {
        assert!(VSLS_MIGRATIONS_TARGETS.contains("$(DesignTimeBuild)"));
        assert!(VSLS_MIGRATIONS_TARGETS.contains("$(VsLsKeepMigrations)"));
        assert!(VSLS_MIGRATIONS_TARGETS.contains("VsLsPruneMigrations"));
        assert!(VSLS_MIGRATIONS_TARGETS.contains("VsLsPinnedFile"));
        assert!(VSLS_MIGRATIONS_TARGETS.contains("VsLsAutoDetect"));
    }

    #[test]
    fn classifies_designer_under_migrations_directory_without_checking_sibling() {
        let sibling_checked = Cell::new(false);
        let check = |_: &Path| {
            sibling_checked.set(true);
            false
        };

        assert_eq!(
            classify_migration_designer(
                Path::new("Migrations/20240101120000_Init.Designer.cs"),
                check
            ),
            Some(MigrationDesignerKind::MigrationsDirectory)
        );
        assert!(!sibling_checked.get());

        assert_eq!(
            classify_migration_designer(
                Path::new("Data/Migrations/Postgres/CustomName.Designer.cs"),
                check
            ),
            Some(MigrationDesignerKind::MigrationsDirectory)
        );
        assert!(!sibling_checked.get());

        assert_eq!(
            classify_migration_designer(Path::new("Migrations/Sub/2024_Short.Designer.cs"), check),
            Some(MigrationDesignerKind::MigrationsDirectory)
        );
    }

    #[test]
    fn classifies_auto_detected_timestamped_designer_only_when_sibling_exists() {
        let mut requested_sibling = None;
        let result = classify_migration_designer(
            Path::new("Persistence/20240101120000_Init.Designer.cs"),
            |sibling| {
                requested_sibling = Some(sibling.to_path_buf());
                true
            },
        );
        assert_eq!(result, Some(MigrationDesignerKind::AutoDetected));
        assert_eq!(
            requested_sibling,
            Some(PathBuf::from("Persistence/20240101120000_Init.cs"))
        );

        assert_eq!(
            classify_migration_designer(
                Path::new("Persistence/20240101120000_Init.Designer.cs"),
                |_| false
            ),
            None
        );

        // 12 digits (minimum) and 15 digits (maximum) both match.
        assert_eq!(
            classify_migration_designer(Path::new("Db/202401011200_Min.Designer.cs"), |_| true),
            Some(MigrationDesignerKind::AutoDetected)
        );
        assert_eq!(
            classify_migration_designer(
                Path::new("Db/202401011200001_Max_With_Underscores.Designer.cs"),
                |_| true
            ),
            Some(MigrationDesignerKind::AutoDetected)
        );
    }

    #[test]
    fn rejects_non_migration_designer_and_non_designer_files() {
        let always_has_sibling = |_: &Path| true;

        // WinForms / ResX designers outside Migrations/.
        assert_eq!(
            classify_migration_designer(Path::new("Forms/Form1.Designer.cs"), always_has_sibling),
            None
        );
        assert_eq!(
            classify_migration_designer(
                Path::new("Properties/Resources.Designer.cs"),
                always_has_sibling
            ),
            None
        );
        // Folder name that merely contains "Migrations" is not a "Migrations" segment.
        assert_eq!(
            classify_migration_designer(
                Path::new("MyMigrations/Custom.Designer.cs"),
                always_has_sibling
            ),
            None
        );
        // Non-Designer files inside Migrations/.
        assert_eq!(
            classify_migration_designer(
                Path::new("Migrations/20240101120000_Init.cs"),
                always_has_sibling
            ),
            None
        );
        assert_eq!(
            classify_migration_designer(
                Path::new("Migrations/AppDbContextModelSnapshot.cs"),
                always_has_sibling
            ),
            None
        );
        // Out-of-range digit counts or missing migration name after underscore.
        assert_eq!(
            classify_migration_designer(
                Path::new("Db/20240101120_TooShort.Designer.cs"),
                always_has_sibling
            ),
            None
        );
        assert_eq!(
            classify_migration_designer(
                Path::new("Db/2024010112000012_TooLong.Designer.cs"),
                always_has_sibling
            ),
            None
        );
        assert_eq!(
            classify_migration_designer(
                Path::new("Db/20240101120000_.Designer.cs"),
                always_has_sibling
            ),
            None
        );
        // Lowercase `.designer.cs` does not match MSBuild's case-sensitive regex.
        assert_eq!(
            classify_migration_designer(
                Path::new("Db/20240101120000_Init.designer.cs"),
                always_has_sibling
            ),
            None
        );
    }

    #[test]
    fn format_pinned_file_sorts_deduplicates_and_terminates_lines() {
        assert_eq!(format_pinned_file(std::iter::empty::<&Path>()), "");

        let paths = [
            Path::new("/repo/App/Migrations/20240201_Second.Designer.cs"),
            Path::new("/repo/App/Migrations/20240101_First.Designer.cs"),
            Path::new("/repo/App/Migrations/20240201_Second.Designer.cs"),
            Path::new(""),
        ];
        assert_eq!(
            format_pinned_file(paths),
            "/repo/App/Migrations/20240101_First.Designer.cs\n/repo/App/Migrations/20240201_Second.Designer.cs\n"
        );
    }

    #[test]
    fn ensure_targets_file_materializes_and_is_idempotent() {
        let directory = scratch_directory("ensure-targets");

        let targets_path = ensure_targets_file(&directory).expect("materialize targets");
        assert_eq!(
            targets_path,
            directory.join(VSLS_MIGRATIONS_TARGETS_FILE_NAME)
        );
        assert_eq!(
            std::fs::read_to_string(&targets_path).expect("read targets"),
            VSLS_MIGRATIONS_TARGETS
        );

        let modified_before = std::fs::metadata(&targets_path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let targets_path_again = ensure_targets_file(&directory).expect("second ensure");
        assert_eq!(targets_path_again, targets_path);
        let modified_after = std::fs::metadata(&targets_path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        assert_eq!(modified_before, modified_after);

        // Overwrites stale content if outdated.
        std::fs::write(&targets_path, "<Project>stale</Project>").expect("write stale");
        ensure_targets_file(&directory).expect("refresh stale targets");
        assert_eq!(
            std::fs::read_to_string(&targets_path).expect("read refreshed targets"),
            VSLS_MIGRATIONS_TARGETS
        );

        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn write_pinned_file_atomic_replaces_content_and_leaves_no_temp_files() {
        let directory = scratch_directory("atomic-write");
        let pin_path = directory.join("pinned-1-2.txt");

        write_pinned_file_atomic(&pin_path, "/a/First.Designer.cs\n").expect("first write");
        assert_eq!(
            std::fs::read_to_string(&pin_path).expect("read first"),
            "/a/First.Designer.cs\n"
        );

        write_pinned_file_atomic(&pin_path, "/a/Second.Designer.cs\n").expect("second write");
        assert_eq!(
            std::fs::read_to_string(&pin_path).expect("read second"),
            "/a/Second.Designer.cs\n"
        );

        write_pinned_file_atomic(&pin_path, "").expect("empty write");
        assert_eq!(std::fs::read_to_string(&pin_path).expect("read empty"), "");

        let entries: Vec<String> = std::fs::read_dir(&directory)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(entries, vec!["pinned-1-2.txt".to_string()]);

        std::fs::remove_dir_all(&directory).ok();
    }
}
