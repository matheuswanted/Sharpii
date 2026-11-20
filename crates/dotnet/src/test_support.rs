use std::collections::BTreeSet;

use crate::{
    SourcePosition, SourceSymbol, SourceSymbolKind, SourceTest, TestLocation, TreeEntryKind,
};

/// Deterministic pseudo-random text for "never panics on garbage" tests.
pub(crate) fn pseudo_random_text(length: usize, seed: u64) -> String {
    let mut state = seed;
    let bytes: Vec<u8> = (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `text` cut at every `step` bytes (moved back to a character boundary), excluding the full text.
pub(crate) fn truncations(text: &str, step: usize) -> Vec<&str> {
    let mut cuts = Vec::new();
    let mut cut = step;
    while cut < text.len() {
        let mut boundary = cut;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        cuts.push(text.get(..boundary).unwrap_or_default());
        cut += step;
    }
    cuts
}

/// What MSBuild does to a `--filter` value before VSTest sees it: `%XX` becomes the byte `XX`.
pub(crate) fn msbuild_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(byte) = bytes.get(index) {
        let escaped = (*byte == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(*byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A `textDocument/documentSymbol` answer (hierarchical form) as `SourceSymbol`s. Kinds: 3 is a
/// namespace, 5, 11 and 23 are class, interface and struct, 6 is a method.
pub(crate) fn symbols_from_lsp_json(text: &str) -> Vec<SourceSymbol> {
    let value: serde_json_lenient::Value =
        serde_json_lenient::from_str(text).expect("fixture is JSON");
    symbols_from_lsp_value(&value)
}

/// `symbols_from_lsp_json` for an answer that is already parsed.
pub(crate) fn symbols_from_lsp_value(value: &serde_json_lenient::Value) -> Vec<SourceSymbol> {
    fn position(value: &serde_json_lenient::Value) -> SourcePosition {
        SourcePosition {
            line: value["line"].as_u64().unwrap_or_default() as u32,
            character: value["character"].as_u64().unwrap_or_default() as u32,
        }
    }
    fn symbol(value: &serde_json_lenient::Value) -> SourceSymbol {
        let kind = match value["kind"].as_u64() {
            Some(3) => SourceSymbolKind::Namespace,
            Some(5 | 11 | 23) => SourceSymbolKind::Type,
            Some(6) => SourceSymbolKind::Method,
            _ => SourceSymbolKind::Other,
        };
        SourceSymbol {
            name: value["name"].as_str().unwrap_or_default().to_string(),
            kind,
            start: position(&value["range"]["start"]),
            end: position(&value["range"]["end"]),
            selection_start: position(&value["selectionRange"]["start"]),
            children: value["children"]
                .as_array()
                .map(|children| children.iter().map(symbol).collect())
                .unwrap_or_default(),
        }
    }
    value
        .as_array()
        .map(|symbols| symbols.iter().map(symbol).collect())
        .unwrap_or_default()
}

/// The `[{fqn, path, line, character, display_name}]` files of `fixtures/r4` as `SourceTest`s.
pub(crate) fn expected_source_tests(text: &str) -> Vec<SourceTest> {
    let value: serde_json_lenient::Value =
        serde_json_lenient::from_str(text).expect("fixture is JSON");
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|value| SourceTest {
            fully_qualified_name: value["fqn"].as_str().unwrap_or_default().to_string(),
            display_name: value["display_name"].as_str().map(str::to_string),
            in_abstract_class: false,
            location: TestLocation {
                path: value["path"].as_str().unwrap_or_default().to_string(),
                line: value["line"].as_u64().unwrap_or_default() as u32,
                character: value["character"].as_u64().unwrap_or_default() as u32,
            },
        })
        .collect()
}

/// Worktree entries for `paths`, ordered like the project panel's default sort: directories
/// before files at every level, case-insensitive, children right after their parent. A path
/// ending in `/` is an empty directory; the directories above every path are added.
pub(crate) fn tree_entries(paths: &[&str]) -> Vec<(String, TreeEntryKind)> {
    let mut directories = BTreeSet::new();
    let mut files = BTreeSet::new();
    for path in paths {
        match path.strip_suffix('/') {
            Some(directory) => {
                directories.insert(directory.to_string());
            }
            None => {
                files.insert(path.to_string());
            }
        }
    }
    for path in directories.clone().into_iter().chain(files.iter().cloned()) {
        for (index, _) in path.match_indices('/') {
            directories.insert(path.get(..index).unwrap_or_default().to_string());
        }
    }

    fn parent_of(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(parent, _)| parent)
    }
    fn walk(
        parent: &str,
        directories: &BTreeSet<String>,
        files: &BTreeSet<String>,
        entries: &mut Vec<(String, TreeEntryKind)>,
    ) {
        let mut children_directories: Vec<&String> = directories
            .iter()
            .filter(|directory| parent_of(directory) == parent)
            .collect();
        children_directories.sort_by_key(|directory| directory.to_lowercase());
        let mut children_files: Vec<&String> = files
            .iter()
            .filter(|file| parent_of(file) == parent)
            .collect();
        children_files.sort_by_key(|file| file.to_lowercase());
        for directory in children_directories {
            entries.push((directory.clone(), TreeEntryKind::Directory));
            walk(directory, directories, files, entries);
        }
        for file in children_files {
            entries.push((file.clone(), TreeEntryKind::File));
        }
    }
    let mut entries = Vec::new();
    walk("", &directories, &files, &mut entries);
    entries
}

/// Turns the named directories into unloaded ones, as a git-ignored directory is in a worktree.
pub(crate) fn mark_unloaded(entries: &mut [(String, TreeEntryKind)], directories: &[&str]) {
    for (path, kind) in entries.iter_mut() {
        if directories.contains(&path.as_str()) {
            *kind = TreeEntryKind::UnloadedDirectory;
        }
    }
}
