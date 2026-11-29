use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result, bail, ensure};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::xml::{attribute, attribute_map, local_name, normalize_path, strip_bom};

const SOLUTION_FOLDER_TYPE_GUID: &str = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";

/// Solution folders nest a handful of levels in practice. A deeper file is rejected so that
/// walking, comparing and dropping the parsed tree cannot exhaust the stack.
const MAX_FOLDER_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Solution {
    pub name: String,
    /// As given by the caller.
    pub path: String,
    pub items: Vec<SolutionItem>,
}

/// Folder, project and file render and behave differently in a tree (expand, open the project
/// file, open the file), so they are separate variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SolutionItem {
    Folder(SolutionFolder),
    Project(SolutionProject),
    /// A solution-level file ("Solution Items").
    File(SolutionFile),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionFolder {
    pub name: String,
    pub items: Vec<SolutionItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionProject {
    pub name: String,
    /// Relative to the solution directory, `/` separators.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionFile {
    pub path: String,
}

/// Takes bare entry names of one directory, no filesystem access.
pub fn find_solution_files<'a>(directory_entry_names: &[&'a str]) -> Vec<&'a str> {
    let mut found: Vec<&'a str> = directory_entry_names
        .iter()
        .copied()
        .filter(|name| is_solution_file_name(name))
        .collect();
    found.sort_by_cached_key(|name| (name.to_ascii_lowercase(), name.to_string()));
    found
}

fn is_solution_file_name(name: &str) -> bool {
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (extension.eq_ignore_ascii_case("slnx") || extension.eq_ignore_ascii_case("sln"))
}

impl Solution {
    pub fn parse(path: &str, text: &str) -> Result<Solution> {
        let extension = path
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase());
        match extension.as_deref() {
            Some("slnx") => parse_slnx(path, text),
            Some("sln") => parse_sln(path, text),
            _ => bail!("{path} has no .sln or .slnx extension"),
        }
    }

    /// Depth first, document order.
    pub fn projects(&self) -> Vec<&SolutionProject> {
        let mut projects = Vec::new();
        collect_projects(&self.items, &mut projects);
        projects
    }

    /// Every project below the solution folder `folder` (names joined with `/`, the
    /// `RowKey::Folder` path), nested folders included, in document order. Empty for an unknown
    /// folder.
    pub fn projects_in_folder(&self, folder: &str) -> Vec<&SolutionProject> {
        fn find<'a>(items: &'a [SolutionItem], path: &[&str]) -> Option<&'a SolutionFolder> {
            let (first, rest) = path.split_first()?;
            items.iter().find_map(|item| match item {
                SolutionItem::Folder(candidate) if candidate.name == *first => {
                    if rest.is_empty() {
                        Some(candidate)
                    } else {
                        find(&candidate.items, rest)
                    }
                }
                _ => None,
            })
        }
        let path: Vec<&str> = folder
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        let mut projects = Vec::new();
        if let Some(found) = find(&self.items, &path) {
            collect_projects(&found.items, &mut projects);
        }
        projects
    }

    /// A one-project solution for a root that holds only a project file: the name is the file
    /// stem, the project path the file name.
    pub fn single_project(path: &str) -> Solution {
        let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let name = file_stem(path);
        Solution {
            name: name.clone(),
            path: path.to_string(),
            items: vec![SolutionItem::Project(SolutionProject {
                name,
                path: file_name.to_string(),
            })],
        }
    }
}

/// The text of the solution file at `path` with the empty solution folder `name` added under the
/// solution folder `parent` (names joined with `/`; `None` is the root of the solution). The
/// folder goes before the first sibling folder whose name sorts after it, else after the last
/// sibling folder, so that folders the file keeps in order and ahead of its projects stay so.
/// `new_guid` (`{…}` form) identifies the folder in a `.sln` file and is unused for `.slnx`.
pub fn add_solution_folder(
    path: &str,
    text: &str,
    parent: Option<&str>,
    name: &str,
    new_guid: &str,
) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty(), "The folder needs a name.");
    ensure!(
        !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
        "A folder name cannot contain / \\ : * ? \" < > |"
    );
    let parent_segments: Vec<&str> = parent
        .unwrap_or_default()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let solution = Solution::parse(path, text)?;
    let mut siblings = &solution.items;
    for segment in &parent_segments {
        let folder = siblings.iter().find_map(|item| match item {
            SolutionItem::Folder(folder) if folder.name == *segment => Some(folder),
            _ => None,
        });
        siblings = &folder
            .with_context(|| format!("The solution has no folder {segment}."))?
            .items;
    }
    let exists = siblings.iter().any(|item| {
        matches!(item, SolutionItem::Folder(folder) if folder.name.eq_ignore_ascii_case(name))
    });
    ensure!(!exists, "A folder named {name} already exists here.");

    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if path.to_ascii_lowercase().ends_with(".slnx") {
        add_slnx_folder(text, &parent_segments, name, newline)
    } else {
        add_sln_folder(text, &parent_segments, name, new_guid, newline)
    }
}

/// The text of the solution file at `path` without the solution folder `folder` (names joined
/// with `/`) and without everything in it: nested folders, projects and files leave the solution
/// too. Nothing on disk is touched.
pub fn remove_solution_folder(path: &str, text: &str, folder: &str) -> Result<String> {
    let segments: Vec<&str> = folder
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    ensure!(!segments.is_empty(), "No folder was named.");
    if path.to_ascii_lowercase().ends_with(".slnx") {
        remove_slnx_folder(text, &segments)
    } else {
        remove_sln_folder(text, &segments)
    }
}

/// `start..end` widened to whole lines when only blanks share them with it.
fn whole_lines(text: &str, start: usize, end: usize) -> (usize, usize) {
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[end..]
        .find('\n')
        .map_or(text.len(), |index| end + index + 1);
    if text[line_start..start].trim().is_empty() && text[end..line_end].trim().is_empty() {
        (line_start, line_end)
    } else {
        (start, end)
    }
}

fn remove_slnx_folder(text: &str, segments: &[&str]) -> Result<String> {
    let mut target = String::from("/");
    for segment in segments {
        target.push_str(segment);
        target.push('/');
    }
    let body = strip_bom(text);
    let offset = text.len() - body.len();
    let mut reader = Reader::from_str(body);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    loop {
        let event_start = offset + reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .context("solution file is not valid XML")?;
        let event_end = offset + reader.buffer_position() as usize;
        let matches = |start: &quick_xml::events::BytesStart<'_>| -> Result<bool> {
            if local_name(start) != "Folder" {
                return Ok(false);
            }
            let attributes = attribute_map(start)?;
            Ok(attribute(&attributes, "Name").is_some_and(|name| {
                let name = if name.ends_with('/') {
                    name.to_string()
                } else {
                    format!("{name}/")
                };
                name.starts_with(&target)
            }))
        };
        match (&event, open) {
            (Event::Eof, _) => break,
            (Event::Start(_), Some((start, depth))) => open = Some((start, depth + 1)),
            (Event::End(_), Some((start, 0))) => {
                ranges.push((start, event_end));
                open = None;
            }
            (Event::End(_), Some((start, depth))) => open = Some((start, depth - 1)),
            (Event::Start(start), None) if matches(start)? => open = Some((event_start, 0)),
            (Event::Empty(start), None) if matches(start)? => ranges.push((event_start, event_end)),
            _ => {}
        }
    }
    ensure!(!ranges.is_empty(), "The solution has no folder {target}.");
    let mut edited = text.to_string();
    for (start, end) in ranges.into_iter().rev() {
        let (start, end) = whole_lines(&edited, start, end);
        edited.replace_range(start..end, "");
    }
    Ok(edited)
}

fn remove_sln_folder(text: &str, segments: &[&str]) -> Result<String> {
    let mut folders: Vec<(String, String)> = Vec::new();
    let mut parents: HashMap<String, String> = HashMap::new();
    let mut in_nested_projects = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("Project(") {
            let quoted: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            if let [type_guid, folder_name, _, guid, ..] = quoted.as_slice()
                && type_guid.eq_ignore_ascii_case(SOLUTION_FOLDER_TYPE_GUID)
            {
                folders.push((guid.to_ascii_uppercase(), folder_name.to_string()));
            }
        } else if line.starts_with("GlobalSection(NestedProjects)") {
            in_nested_projects = true;
        } else if line == "EndGlobalSection" {
            in_nested_projects = false;
        } else if in_nested_projects && let Some((child, parent)) = line.split_once('=') {
            parents.insert(
                child.trim().to_ascii_uppercase(),
                parent.trim().to_ascii_uppercase(),
            );
        }
    }
    let mut folder_guid: Option<&str> = None;
    for segment in segments {
        let found = folders.iter().find(|(guid, folder_name)| {
            folder_name == segment && parents.get(guid).map(String::as_str) == folder_guid
        });
        let (guid, _) = found.with_context(|| format!("The solution has no folder {segment}."))?;
        folder_guid = Some(guid);
    }
    let mut removed: HashSet<String> = HashSet::new();
    removed.extend(folder_guid.map(str::to_string));
    loop {
        let before = removed.len();
        for (child, parent) in &parents {
            if removed.contains(parent) {
                removed.insert(child.clone());
            }
        }
        if removed.len() == before {
            break;
        }
    }

    let mut edited = String::with_capacity(text.len());
    let mut in_removed_record = false;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim();
        if line.starts_with("Project(") {
            let quoted: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            in_removed_record = quoted
                .get(3)
                .is_some_and(|guid| removed.contains(&guid.to_ascii_uppercase()));
        }
        let names_removed = line.starts_with('{')
            && line
                .get(..38)
                .is_some_and(|guid| removed.contains(&guid.to_ascii_uppercase()));
        if !in_removed_record && !names_removed {
            edited.push_str(raw_line);
        }
        if line == "EndProject" {
            in_removed_record = false;
        }
    }
    Ok(edited)
}

fn add_slnx_folder(
    text: &str,
    parent_segments: &[&str],
    name: &str,
    newline: &str,
) -> Result<String> {
    let mut folder_path = String::from("/");
    for segment in parent_segments.iter().chain([&name]) {
        folder_path.push_str(segment);
        folder_path.push('/');
    }
    let escaped = folder_path.replace('&', "&amp;");
    let element = format!("  <Folder Name=\"{escaped}\" />{newline}");
    if let Some(next) = slnx_element_after_folder(text, &folder_path)? {
        let line_start = text[..next].rfind('\n').map_or(0, |index| index + 1);
        if text[line_start..next].trim().is_empty() {
            let mut edited = String::with_capacity(text.len() + element.len());
            edited.push_str(&text[..line_start]);
            edited.push_str(&text[line_start..next]);
            edited.push_str(element.trim_start());
            edited.push_str(&text[line_start..]);
            return Ok(edited);
        }
    }
    if let Some(close) = text.rfind("</Solution>") {
        let line_start = text[..close].rfind('\n').map_or(0, |index| index + 1);
        let close_has_own_line = text[line_start..close].trim().is_empty();
        let insert_at = if close_has_own_line {
            line_start
        } else {
            close
        };
        let mut edited = String::with_capacity(text.len() + element.len());
        edited.push_str(&text[..insert_at]);
        if !close_has_own_line {
            edited.push_str(newline);
        }
        edited.push_str(&element);
        edited.push_str(&text[insert_at..]);
        return Ok(edited);
    }
    for empty_root in ["<Solution />", "<Solution/>"] {
        if let Some(start) = text.rfind(empty_root) {
            return Ok(format!(
                "{}<Solution>{newline}{element}</Solution>{}",
                &text[..start],
                &text[start + empty_root.len()..]
            ));
        }
    }
    bail!("The solution file has no </Solution> tag.")
}

/// Where the first child of `<Solution>` starts that belongs after a folder named `folder_path`:
/// a folder whose name sorts after it, or the first project or file.
fn slnx_element_after_folder(text: &str, folder_path: &str) -> Result<Option<usize>> {
    let body = strip_bom(text);
    let offset = text.len() - body.len();
    let wanted = folder_path.to_lowercase();
    let mut reader = Reader::from_str(body);
    let mut depth = 0usize;
    loop {
        let event_start = offset + reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .context("solution file is not valid XML")?;
        let (start, opens) = match &event {
            Event::Eof => return Ok(None),
            Event::Start(start) => (Some(start), true),
            Event::Empty(start) => (Some(start), false),
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                continue;
            }
            _ => continue,
        };
        if depth == 1
            && let Some(start) = start
        {
            let belongs_after = match local_name(start).as_str() {
                "Folder" => {
                    let attributes = attribute_map(start)?;
                    attribute(&attributes, "Name").is_some_and(|name| {
                        let mut name = name.to_lowercase();
                        if !name.ends_with('/') {
                            name.push('/');
                        }
                        name > wanted
                    })
                }
                "Project" | "File" => true,
                _ => false,
            };
            if belongs_after {
                return Ok(Some(event_start));
            }
        }
        if opens {
            depth += 1;
        }
    }
}

struct SlnRecordSpan {
    start: usize,
    end: usize,
    guid: String,
    name: String,
    is_folder: bool,
}

fn add_sln_folder(
    text: &str,
    parent_segments: &[&str],
    name: &str,
    new_guid: &str,
    newline: &str,
) -> Result<String> {
    let mut folders: Vec<(String, String)> = Vec::new();
    let mut records: Vec<SlnRecordSpan> = Vec::new();
    let mut parents: HashMap<String, String> = HashMap::new();
    let mut in_nested_projects = false;
    let mut global_start = None;
    let mut nested_end = None;
    let mut global_end = None;
    let mut offset = 0;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim();
        if line.starts_with("Project(") {
            let quoted: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            if let [type_guid, record_name, _, guid, ..] = quoted.as_slice() {
                let is_folder = type_guid.eq_ignore_ascii_case(SOLUTION_FOLDER_TYPE_GUID);
                if is_folder {
                    folders.push((guid.to_ascii_uppercase(), record_name.to_string()));
                }
                records.push(SlnRecordSpan {
                    start: offset,
                    end: offset,
                    guid: guid.to_ascii_uppercase(),
                    name: record_name.to_string(),
                    is_folder,
                });
            }
        } else if line == "EndProject" {
            if let Some(record) = records.last_mut() {
                record.end = offset + raw_line.len();
            }
        } else if line == "Global" {
            global_start.get_or_insert(offset);
        } else if line.starts_with("GlobalSection(NestedProjects)") {
            in_nested_projects = true;
        } else if line == "EndGlobalSection" {
            if in_nested_projects {
                nested_end = Some(offset);
            }
            in_nested_projects = false;
        } else if line == "EndGlobal" {
            global_end = Some(offset);
        } else if in_nested_projects && let Some((child, parent)) = line.split_once('=') {
            parents.insert(
                child.trim().to_ascii_uppercase(),
                parent.trim().to_ascii_uppercase(),
            );
        }
        offset += raw_line.len();
    }

    let mut parent_guid: Option<&str> = None;
    for segment in parent_segments {
        let found = folders.iter().find(|(guid, folder_name)| {
            folder_name == segment && parents.get(guid).map(String::as_str) == parent_guid
        });
        let (guid, _) = found.with_context(|| format!("The solution has no folder {segment}."))?;
        parent_guid = Some(guid);
    }

    let global_start = global_start.context("The solution file has no Global section.")?;
    let record = format!(
        "Project(\"{SOLUTION_FOLDER_TYPE_GUID}\") = \"{name}\", \"{name}\", \"{new_guid}\"{newline}EndProject{newline}"
    );
    let siblings: Vec<&SlnRecordSpan> = records
        .iter()
        .filter(|record| parents.get(&record.guid).map(String::as_str) == parent_guid)
        .collect();
    let lowercase_name = name.to_lowercase();
    let record_position = siblings
        .iter()
        .find(|sibling| sibling.is_folder && sibling.name.to_lowercase() > lowercase_name)
        .map(|sibling| sibling.start)
        .or_else(|| {
            siblings
                .iter()
                .rfind(|sibling| sibling.is_folder)
                .map(|sibling| sibling.end)
        })
        .or_else(|| siblings.first().map(|sibling| sibling.start))
        .unwrap_or(global_start);
    let mut insertions = vec![(record_position, record)];
    if let Some(parent_guid) = parent_guid {
        let row = format!("\t\t{new_guid} = {parent_guid}{newline}");
        match nested_end {
            Some(nested_end) => insertions.push((nested_end, row)),
            None => insertions.push((
                global_end.context("The solution file has no EndGlobal line.")?,
                format!(
                    "\tGlobalSection(NestedProjects) = preSolution{newline}{row}\tEndGlobalSection{newline}"
                ),
            )),
        }
    }
    insertions.sort_by_key(|(position, _)| std::cmp::Reverse(*position));
    let mut edited = text.to_string();
    for (position, inserted) in insertions {
        edited.insert_str(position, &inserted);
    }
    Ok(edited)
}

/// The 0-based line of the first line of `text` that holds `entry_path` as a whole quoted value,
/// once `\` is read as `/`, so that a `.slnx` attribute and a `.sln` row both match and
/// `Ghost/Ghost.csproj` does not match a line for `MyGhost/Ghost.csproj`. `None` when no line does.
pub fn entry_line(text: &str, entry_path: &str) -> Option<u32> {
    if entry_path.is_empty() {
        return None;
    }
    let quoted = [format!("\"{entry_path}\""), format!("'{entry_path}'")];
    let position = text.lines().position(|line| {
        let line = line.replace('\\', "/");
        quoted.iter().any(|quoted| line.contains(quoted.as_str()))
    })?;
    u32::try_from(position).ok()
}

fn collect_projects<'a>(items: &'a [SolutionItem], projects: &mut Vec<&'a SolutionProject>) {
    for item in items {
        match item {
            SolutionItem::Folder(folder) => collect_projects(&folder.items, projects),
            SolutionItem::Project(project) => projects.push(project),
            SolutionItem::File(_) => {}
        }
    }
}

fn file_stem(path: &str) -> String {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match file_name.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => file_name.to_string(),
    }
}

pub(crate) fn parse_slnx(path: &str, text: &str) -> Result<Solution> {
    let mut reader = Reader::from_str(strip_bom(text));
    let mut stack: Vec<String> = Vec::new();
    let mut folder_paths: Vec<Vec<String>> = Vec::new();
    let mut saw_root = false;
    let mut tree = FolderTree::default();
    loop {
        let event = reader
            .read_event()
            .context("solution file is not valid XML")?;
        let (start, is_empty) = match &event {
            Event::Start(start) => (Some(start), false),
            Event::Empty(start) => (Some(start), true),
            _ => (None, false),
        };
        if let Some(start) = start {
            let name = local_name(start);
            if stack.is_empty() {
                ensure!(!saw_root, "more than one root element");
                ensure!(
                    name == "Solution",
                    "root element is <{name}>, expected <Solution>"
                );
                saw_root = true;
            } else if matches!(
                stack.last().map(String::as_str),
                Some("Solution" | "Folder")
            ) {
                let attributes = attribute_map(start)?;
                let current_folder = folder_paths.last().cloned().unwrap_or_default();
                match name.as_str() {
                    "Folder" => {
                        let folder_name = attribute(&attributes, "Name")
                            .context("Folder element without a Name")?;
                        let folder_path: Vec<String> = folder_name
                            .split('/')
                            .filter(|segment| !segment.is_empty())
                            .map(str::to_string)
                            .collect();
                        ensure!(!folder_path.is_empty(), "Folder element without a Name");
                        ensure!(
                            folder_path.len() <= MAX_FOLDER_DEPTH,
                            "solution folder {folder_name:?} is nested more than {MAX_FOLDER_DEPTH} levels deep"
                        );
                        tree.folder_items(&folder_path)
                            .context("solution folder could not be created")?;
                        if !is_empty {
                            folder_paths.push(folder_path);
                        }
                    }
                    "Project" => {
                        let project_path =
                            attribute(&attributes, "Path").context("<Project> without a Path")?;
                        let project_path = normalize_path(project_path);
                        tree.folder_items(&current_folder)
                            .context("solution folder could not be found")?
                            .push(SolutionItem::Project(SolutionProject {
                                name: file_stem(&project_path),
                                path: project_path,
                            }));
                    }
                    "File" => {
                        let file_path =
                            attribute(&attributes, "Path").context("<File> without a Path")?;
                        tree.folder_items(&current_folder)
                            .context("solution folder could not be found")?
                            .push(SolutionItem::File(SolutionFile {
                                path: normalize_path(file_path),
                            }));
                    }
                    _ => {}
                }
            }
            if !is_empty {
                stack.push(name);
            }
        }
        match event {
            Event::End(_) => {
                if stack.pop().as_deref() == Some("Folder") {
                    folder_paths.pop();
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(saw_root, "no <Solution> element");
    if let Some(open) = stack.last() {
        bail!("unexpected end of file inside <{open}>");
    }
    Ok(Solution {
        name: file_stem(path),
        path: path.to_string(),
        items: tree.items,
    })
}

/// The folders of a `.slnx` built so far. `positions` maps a folder's path to the item positions
/// that lead to it, so finding a folder never scans its siblings.
#[derive(Default)]
struct FolderTree {
    items: Vec<SolutionItem>,
    positions: HashMap<Vec<String>, Vec<usize>>,
}

impl FolderTree {
    /// The items of the folder at `path`, creating missing folders. Several `<Folder>` elements
    /// with the same name share one folder; the first one fixes its position.
    fn folder_items(&mut self, path: &[String]) -> Option<&mut Vec<SolutionItem>> {
        for length in 1..=path.len() {
            let prefix = path.get(..length)?;
            if self.positions.contains_key(prefix) {
                continue;
            }
            let mut route = match length {
                1 => Vec::new(),
                _ => self.positions.get(path.get(..length - 1)?)?.clone(),
            };
            let siblings = Self::items_at(&mut self.items, &route)?;
            siblings.push(SolutionItem::Folder(SolutionFolder {
                name: path.get(length - 1)?.clone(),
                items: Vec::new(),
            }));
            route.push(siblings.len() - 1);
            self.positions.insert(prefix.to_vec(), route);
        }
        let route = match path {
            [] => Vec::new(),
            _ => self.positions.get(path)?.clone(),
        };
        Self::items_at(&mut self.items, &route)
    }

    fn items_at<'a>(
        items: &'a mut Vec<SolutionItem>,
        route: &[usize],
    ) -> Option<&'a mut Vec<SolutionItem>> {
        let mut current = items;
        for position in route {
            match current.get_mut(*position) {
                Some(SolutionItem::Folder(folder)) => current = &mut folder.items,
                _ => return None,
            }
        }
        Some(current)
    }
}

/// Whether `start` is part of a loop of parents (such a record goes to the root). Errors when the
/// chain of parents above `start` is deeper than `MAX_FOLDER_DEPTH` without ending or looping.
fn is_on_cycle(start: &str, parents: &HashMap<String, String>) -> Result<bool> {
    let mut chain = vec![start];
    while let Some(parent) = parents.get(chain.last().copied().unwrap_or(start)) {
        if chain.contains(&parent.as_str()) {
            return Ok(parent == start);
        }
        ensure!(
            chain.len() <= MAX_FOLDER_DEPTH,
            "solution folder nesting is deeper than {MAX_FOLDER_DEPTH} levels above {start}"
        );
        chain.push(parent);
    }
    Ok(false)
}

struct SlnRecord {
    guid: String,
    is_folder: bool,
    name: String,
    path: String,
    files: Vec<String>,
}

pub(crate) fn parse_sln(path: &str, text: &str) -> Result<Solution> {
    let mut lines = strip_bom(text)
        .split('\n')
        .map(str::trim)
        .enumerate()
        .map(|(index, line)| (index + 1, line))
        .filter(|(_, line)| !line.is_empty());
    let (_, header) = lines.next().context("not a Visual Studio solution file")?;
    ensure!(
        header.starts_with("Microsoft Visual Studio Solution File"),
        "not a Visual Studio solution file"
    );

    let mut records: Vec<SlnRecord> = Vec::new();
    let mut current: Option<SlnRecord> = None;
    let mut in_solution_items = false;
    let mut in_nested_projects = false;
    let mut parents: HashMap<String, String> = HashMap::new();
    for (number, line) in lines {
        if line.starts_with("Project(") {
            ensure!(
                current.is_none(),
                "unterminated Project record before line {number}"
            );
            in_solution_items = false;
            let quoted: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            let [type_guid, name, project_path, guid, ..] = quoted.as_slice() else {
                bail!("malformed Project line {number}");
            };
            current = Some(SlnRecord {
                guid: guid.to_ascii_uppercase(),
                is_folder: type_guid.eq_ignore_ascii_case(SOLUTION_FOLDER_TYPE_GUID),
                name: name.to_string(),
                path: normalize_path(project_path),
                files: Vec::new(),
            });
        } else if line == "EndProject" {
            in_solution_items = false;
            records.extend(current.take());
        } else if let Some(record) = current.as_mut() {
            if line.starts_with("ProjectSection(SolutionItems)") {
                in_solution_items = true;
            } else if line == "EndProjectSection" {
                in_solution_items = false;
            } else if in_solution_items && let Some((left, _)) = line.split_once('=') {
                record.files.push(normalize_path(left.trim()));
            }
        } else if line.starts_with("GlobalSection(NestedProjects)") {
            in_nested_projects = true;
        } else if line == "EndGlobalSection" {
            in_nested_projects = false;
        } else if in_nested_projects && let Some((child, parent)) = line.split_once('=') {
            parents.insert(
                child.trim().to_ascii_uppercase(),
                parent.trim().to_ascii_uppercase(),
            );
        }
    }
    ensure!(current.is_none(), "unterminated Project record");

    records.retain(|record| record.is_folder || record.path.to_ascii_lowercase().ends_with("proj"));
    let folder_guids: HashSet<&str> = records
        .iter()
        .filter(|record| record.is_folder)
        .map(|record| record.guid.as_str())
        .collect();
    let mut roots = Vec::new();
    let mut children: HashMap<&str, Vec<&SlnRecord>> = HashMap::new();
    for record in &records {
        let parent = parents
            .get(&record.guid)
            .map(String::as_str)
            .filter(|parent| folder_guids.contains(parent));
        match parent {
            Some(parent) if !is_on_cycle(&record.guid, &parents)? => {
                children.entry(parent).or_default().push(record);
            }
            _ => roots.push(record),
        }
    }

    fn build(record: &SlnRecord, children: &HashMap<&str, Vec<&SlnRecord>>) -> SolutionItem {
        if !record.is_folder {
            return SolutionItem::Project(SolutionProject {
                name: record.name.clone(),
                path: record.path.clone(),
            });
        }
        let mut items: Vec<SolutionItem> = children
            .get(record.guid.as_str())
            .into_iter()
            .flatten()
            .map(|child| build(child, children))
            .collect();
        items.extend(
            record
                .files
                .iter()
                .map(|file| SolutionItem::File(SolutionFile { path: file.clone() })),
        );
        SolutionItem::Folder(SolutionFolder {
            name: record.name.clone(),
            items,
        })
    }

    Ok(Solution {
        name: file_stem(path),
        path: path.to_string(),
        items: roots
            .into_iter()
            .map(|record| build(record, &children))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{pseudo_random_text, truncations};
    use pretty_assertions::assert_eq;

    // source: vs-core-api-net11/VendorSmart.Core.Api.slnx (working tree of vs-core-api-net11 on
    // 2026-11-18, file unchanged from HEAD); copied from zed-dotnet-plan/design/fixtures/W0/
    const VENDORSMART_SLNX: &str = include_str!("../fixtures/VendorSmart.Core.Api.slnx");
    // source: `dotnet sln Sample.sln migrate` on the generated .sln below, see
    // zed-dotnet-plan/design/W0.md 6.1 (generated by the dotnet CLI, real nested-folder encoding)
    const GENERATED_MIGRATED_SLNX: &str =
        include_str!("../fixtures/Sample.generated.migrated.slnx");
    // source: `dotnet new sln --format sln` + `dotnet sln add --solution-folder`, see
    // zed-dotnet-plan/design/W0.md 6.1 (generated by the dotnet CLI)
    const GENERATED_SLN: &str = include_str!("../fixtures/Sample.generated.sln");
    // synthetic: hand-written .sln with SolutionItems, an SDK-style type GUID and an orphan parent
    const SYNTHETIC_SLN: &str = include_str!("../fixtures/Sample.solutionitems.synthetic.sln");
    // synthetic: `dotnet sln migrate` output of the hand-written .sln above
    const SYNTHETIC_MIGRATED_SLNX: &str =
        include_str!("../fixtures/Sample.solutionitems.synthetic.migrated.slnx");
    // synthetic: implicit parent folders, duplicate folders, backslash path, entity in a path,
    // fsproj/vbproj, a commented-out project, ignored child elements
    const SYNTHETIC_EXTRAS_SLNX: &str = include_str!("../fixtures/slnx-extras.synthetic.slnx");

    fn folder<'a>(items: &'a [SolutionItem], name: &str) -> &'a SolutionFolder {
        items
            .iter()
            .find_map(|item| match item {
                SolutionItem::Folder(folder) if folder.name == name => Some(folder),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no folder {name}"))
    }

    fn project_paths(items: &[SolutionItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                SolutionItem::Project(project) => Some(project.path.as_str()),
                _ => None,
            })
            .collect()
    }

    fn file_paths(items: &[SolutionItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                SolutionItem::File(file) => Some(file.path.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn add_solution_folder_writes_both_formats_at_the_root_and_nested() {
        const GUID: &str = "{11111111-2222-3333-4444-555555555555}";
        for (path, text) in [
            ("Sample.slnx", GENERATED_MIGRATED_SLNX),
            ("Sample.sln", GENERATED_SLN),
        ] {
            let edited = add_solution_folder(path, text, None, "Docs", GUID).unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            assert!(folder(&solution.items, "Docs").items.is_empty(), "{path}");
            assert_eq!(
                folder_names(&solution.items),
                ["Docs", "Src", "Tests"],
                "{path}: before the first folder that sorts after it"
            );
            let edited = add_solution_folder(path, text, None, "Zeta", GUID).unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            assert_eq!(
                solution
                    .items
                    .iter()
                    .map(|item| match item {
                        SolutionItem::Folder(folder) => folder.name.as_str(),
                        SolutionItem::Project(project) => project.name.as_str(),
                        SolutionItem::File(file) => file.path.as_str(),
                    })
                    .collect::<Vec<_>>(),
                ["Src", "Tests", "Zeta", "Tool"],
                "{path}: after the last folder, before the projects"
            );
            let edited = add_solution_folder(path, text, Some("Src"), "Alpha", GUID).unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            assert_eq!(
                folder_names(&folder(&solution.items, "Src").items),
                ["Alpha", "Nested"],
                "{path}"
            );
            assert_eq!(
                solution.projects().len(),
                Solution::parse(path, text).unwrap().projects().len()
            );

            let edited = add_solution_folder(path, text, Some("Src/Nested"), "Deep", GUID).unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            let nested = folder(&folder(&solution.items, "Src").items, "Nested");
            assert!(folder(&nested.items, "Deep").items.is_empty(), "{path}");

            let duplicate = add_solution_folder(path, text, None, "src", GUID).unwrap_err();
            assert_eq!(
                duplicate.to_string(),
                "A folder named src already exists here."
            );
            assert!(add_solution_folder(path, text, Some("Nope"), "Docs", GUID).is_err());
            assert!(add_solution_folder(path, text, None, "a/b", GUID).is_err());
            assert!(add_solution_folder(path, text, None, "  ", GUID).is_err());
        }
    }

    #[test]
    fn remove_solution_folder_takes_the_folder_and_what_is_in_it_out_of_both_formats() {
        for (path, text) in [
            ("Sample.slnx", GENERATED_MIGRATED_SLNX),
            ("Sample.sln", GENERATED_SLN),
        ] {
            let edited = remove_solution_folder(path, text, "Src/Nested").unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            assert_eq!(folder_names(&folder(&solution.items, "Src").items), [""; 0]);
            assert_eq!(
                solution
                    .projects()
                    .iter()
                    .map(|project| project.name.as_str())
                    .collect::<Vec<_>>(),
                ["Lib.Core", "App.Tests", "Tool"],
                "{path}"
            );

            let edited = remove_solution_folder(path, text, "Src").unwrap();
            let solution = Solution::parse(path, &edited).unwrap();
            assert_eq!(folder_names(&solution.items), ["Tests"], "{path}");
            assert_eq!(
                solution
                    .projects()
                    .iter()
                    .map(|project| project.name.as_str())
                    .collect::<Vec<_>>(),
                ["App.Tests", "Tool"],
                "{path}"
            );
            assert!(!edited.contains("Lib.Core"), "{path}");
            assert!(
                !edited.contains("EE24DF81-F69B-4624-B704-A2DF77A3DBF4"),
                "{path}: the rows of the removed project are gone too"
            );

            assert!(remove_solution_folder(path, text, "Nope").is_err());

            let added = add_solution_folder(
                path,
                text,
                None,
                "Docs",
                "{11111111-2222-3333-4444-555555555555}",
            )
            .unwrap();
            assert_eq!(
                remove_solution_folder(path, &added, "Docs").unwrap(),
                text,
                "{path}"
            );
        }
    }

    #[test]
    fn add_solution_folder_handles_an_empty_solution_and_a_missing_nested_section() {
        const GUID: &str = "{11111111-2222-3333-4444-555555555555}";
        for text in ["<Solution>\n</Solution>\n", "<Solution />\n"] {
            let edited = add_solution_folder("Empty.slnx", text, None, "Docs", GUID).unwrap();
            assert_eq!(
                edited,
                "<Solution>\n  <Folder Name=\"/Docs/\" />\n</Solution>\n"
            );
        }

        let with_folder = add_solution_folder("Sample.sln", GENERATED_SLN, None, "Docs", GUID)
            .unwrap()
            .lines()
            .filter(|line| !line.contains(" = {") || line.starts_with("Project("))
            .collect::<Vec<_>>()
            .join("\n")
            .replace(
                "\tGlobalSection(NestedProjects) = preSolution\n\tEndGlobalSection\n",
                "",
            );
        assert!(!with_folder.contains("NestedProjects"));
        let edited = add_solution_folder(
            "Sample.sln",
            &with_folder,
            Some("Docs"),
            "Deep",
            "{99999999-2222-3333-4444-555555555555}",
        )
        .unwrap();
        let solution = Solution::parse("Sample.sln", &edited).unwrap();
        assert!(
            folder(&folder(&solution.items, "Docs").items, "Deep")
                .items
                .is_empty()
        );
    }

    fn folder_names(items: &[SolutionItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match item {
                SolutionItem::Folder(folder) => Some(folder.name.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn find_solution_files_returns_slnx_and_sln_sorted_by_name() {
        // synthetic
        assert_eq!(
            find_solution_files(&["b.sln", "a.slnx", "readme.md", "c.SLN"]),
            vec!["a.slnx", "b.sln", "c.SLN"]
        );
        assert_eq!(
            find_solution_files(&["b.sln", "B.sln", "a.sln"]),
            vec!["a.sln", "B.sln", "b.sln"]
        );
    }

    #[test]
    fn find_solution_files_ignores_other_extensions_and_paths() {
        // synthetic
        assert_eq!(
            find_solution_files(&[
                "a.slnf",
                "a.slnx.bak",
                "sln",
                ".sln",
                "dir/x.sln",
                "d\\x.sln",
                ""
            ]),
            Vec::<&str>::new()
        );
        assert_eq!(find_solution_files(&[]), Vec::<&str>::new());
    }

    #[test]
    fn parse_slnx_real_vendorsmart_solution() {
        let solution = parse_slnx("VendorSmart.Core.Api.slnx", VENDORSMART_SLNX).unwrap();

        assert_eq!(solution.name, "VendorSmart.Core.Api");
        let root_order: Vec<String> = solution
            .items
            .iter()
            .map(|item| match item {
                SolutionItem::Folder(folder) => format!("folder {}", folder.name),
                SolutionItem::Project(_) => "project".to_string(),
                SolutionItem::File(_) => "file".to_string(),
            })
            .collect();
        assert_eq!(
            root_order,
            [
                "folder Common",
                "folder Legacy",
                "folder Modules",
                "folder Solution Items",
                "project",
                "project",
                "project",
                "project",
                "project"
            ]
        );
        assert_eq!(solution.projects().len(), 19);

        let common = folder(&solution.items, "Common");
        assert_eq!(
            project_paths(&common.items).first().copied(),
            Some("VendorSmart.Core.Common.Api/VendorSmart.Core.Common.Api.csproj")
        );
        assert_eq!(project_paths(&common.items).len(), 3);
        assert_eq!(
            project_paths(&folder(&solution.items, "Modules").items).len(),
            8
        );

        let solution_items = file_paths(&folder(&solution.items, "Solution Items").items);
        assert_eq!(solution_items.len(), 10);
        assert!(solution_items.contains(&".editorconfig"));
        assert!(solution_items.contains(&"Dockerfile_localstack"));

        let root_projects = project_paths(&solution.items);
        assert!(root_projects.contains(&"VendorCoreApi/VendorCoreApi.csproj"));
        assert!(
            root_projects
                .contains(&"VendorSmart.Core.Api.UnitTest/VendorSmart.Core.Api.UnitTest.csproj")
        );
        assert!(
            solution
                .projects()
                .iter()
                .all(|project| !project.path.contains('\\'))
        );
    }

    #[test]
    fn parse_slnx_builds_nested_folders_from_path_names() {
        let solution = parse_slnx("Sample.slnx", GENERATED_MIGRATED_SLNX).unwrap();

        assert_eq!(folder_names(&solution.items), ["Src", "Tests"]);
        let src = folder(&solution.items, "Src");
        assert_eq!(project_paths(&src.items), ["src/Lib.Core/Lib.Core.csproj"]);
        let nested = folder(&src.items, "Nested");
        assert_eq!(
            project_paths(&nested.items),
            ["src/Lib With Space/Lib With Space.csproj"]
        );
        assert_eq!(
            solution
                .projects()
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            ["Lib.Core", "Lib With Space", "App.Tests", "Tool"]
        );
        assert_eq!(project_paths(&solution.items), ["Tool/Tool.csproj"]);
    }

    #[test]
    fn parse_slnx_synthetic_extras() {
        let solution = parse_slnx("x.slnx", SYNTHETIC_EXTRAS_SLNX).unwrap();

        let a = folder(&solution.items, "A");
        assert_eq!(file_paths(&a.items), ["a.txt"]);
        let c = folder(&folder(&a.items, "B").items, "C");
        assert_eq!(project_paths(&c.items), ["c/C.csproj"]);
        assert_eq!(
            folder_names(&solution.items)
                .iter()
                .filter(|name| **name == "Dup")
                .count(),
            1
        );
        assert_eq!(
            project_paths(&solution.items),
            ["w/Win Path.csproj", "web/App & Co.fsproj", "sub/Web.vbproj"]
        );
        assert!(
            solution
                .projects()
                .iter()
                .all(|project| project.path != "commented/Out.csproj")
        );
        assert_eq!(solution.projects()[0].name, "C");
    }

    #[test]
    fn parse_slnx_synthetic_solution_items_and_orphan() {
        let solution = parse_slnx("x.slnx", SYNTHETIC_MIGRATED_SLNX).unwrap();

        let items = folder(&solution.items, "Solution Items");
        assert_eq!(
            file_paths(&items.items),
            [".editorconfig", "docs/README.md"]
        );
        assert_eq!(project_paths(&items.items), ["src/Lib/Lib.csproj"]);
        assert_eq!(
            project_paths(&solution.items),
            ["gone/Missing.csproj", "web/Web.csproj"]
        );
    }

    #[test]
    fn parse_slnx_accepts_utf8_bom() {
        // synthetic
        let solution = parse_slnx("x.slnx", "\u{feff}<Solution/>").unwrap();
        assert_eq!(solution.items, Vec::new());
    }

    #[test]
    fn parse_slnx_rejects_malformed_input() {
        let first_half = VENDORSMART_SLNX
            .get(..VENDORSMART_SLNX.len() / 2)
            .unwrap_or_default();
        let random = pseudo_random_text(10_000, 7);
        // synthetic
        let cases = [
            "",
            "hello",
            "<Solution>",
            "<Solution><Folder Name=\"/a/\">",
            first_half,
            "<Solution><Folder></Solution>",
            "<Other/>",
            "<Solution><Project/></Solution>",
            "<Solution><Folder/></Solution>",
            "<Solution><Project Path=\"a&bogus;\"/></Solution>",
            "</a></b>",
            random.as_str(),
        ];
        for case in cases {
            assert!(
                parse_slnx("x.slnx", case).is_err(),
                "expected an error for {:?}",
                case.chars().take(40).collect::<String>()
            );
        }
    }

    #[test]
    fn parse_slnx_truncated_real_file_never_panics() {
        for truncated in truncations(VENDORSMART_SLNX, 37) {
            let _ = parse_slnx("x.slnx", truncated);
        }
    }

    #[test]
    fn parse_sln_generated_by_dotnet_cli() {
        let solution = parse_sln("Sample.sln", GENERATED_SLN).unwrap();

        assert_eq!(solution.name, "Sample");
        assert_eq!(folder_names(&solution.items), ["Src", "Tests"]);
        let src = folder(&solution.items, "Src");
        assert_eq!(project_paths(&src.items), ["src/Lib.Core/Lib.Core.csproj"]);
        let nested = folder(&src.items, "Nested");
        assert_eq!(
            project_paths(&nested.items),
            ["src/Lib With Space/Lib With Space.csproj"]
        );
        let tests = folder(&solution.items, "Tests");
        assert_eq!(
            project_paths(&tests.items),
            ["tests/App.Tests/App.Tests.csproj"]
        );
        assert_eq!(project_paths(&solution.items), ["Tool/Tool.csproj"]);
        assert!(
            solution
                .projects()
                .iter()
                .all(|project| !project.path.contains('\\'))
        );
    }

    #[test]
    fn parse_sln_synthetic_solution_items_and_orphan_parent() {
        let solution = parse_sln("x.sln", SYNTHETIC_SLN).unwrap();

        let items = folder(&solution.items, "Solution Items");
        assert_eq!(
            file_paths(&items.items),
            [".editorconfig", "docs/README.md"]
        );
        assert_eq!(project_paths(&items.items), ["src/Lib/Lib.csproj"]);
        assert_eq!(
            project_paths(&solution.items),
            ["web/Web.csproj", "gone/Missing.csproj"]
        );
        assert_eq!(solution.projects().len(), 3);
    }

    #[test]
    fn parse_sln_skips_projects_without_a_proj_extension() {
        // synthetic
        let text = "Microsoft Visual Studio Solution File, Format Version 12.00\n\
            Project(\"{E24C65DC-7377-472B-9ABA-BC803B73C61A}\") = \"WebSite\", \"WebSite\\\", \"{11111111-1111-1111-1111-111111111111}\"\n\
            EndProject\n\
            Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Lib\", \"Lib\\Lib.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\n\
            EndProject\n";
        let solution = parse_sln("x.sln", text).unwrap();
        assert_eq!(project_paths(&solution.items), ["Lib/Lib.csproj"]);
    }

    #[test]
    fn parse_sln_tolerates_crlf_bom_and_extra_whitespace() {
        let crlf = GENERATED_SLN.replace('\n', "\r\n");
        assert_eq!(
            parse_sln("Sample.sln", &crlf).unwrap(),
            parse_sln("Sample.sln", GENERATED_SLN).unwrap()
        );
        // synthetic
        let indented = format!(
            "\u{feff}   \n  {}",
            GENERATED_SLN.trim_start_matches('\u{feff}')
        );
        assert_eq!(
            parse_sln("Sample.sln", &indented).unwrap(),
            parse_sln("Sample.sln", GENERATED_SLN).unwrap()
        );
    }

    fn nested_sln(levels: usize) -> String {
        let folder_type = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
        let mut text =
            String::from("Microsoft Visual Studio Solution File, Format Version 12.00\n");
        for index in 0..levels {
            text.push_str(&format!(
                "Project(\"{folder_type}\") = \"F{index}\", \"F{index}\", \"{{G{index}}}\"\nEndProject\n"
            ));
        }
        text.push_str("Global\nGlobalSection(NestedProjects) = preSolution\n");
        for index in 1..levels {
            text.push_str(&format!("{{G{index}}} = {{G{}}}\n", index - 1));
        }
        text.push_str("EndGlobalSection\nEndGlobal\n");
        text
    }

    fn depth_of(items: &[SolutionItem]) -> usize {
        items
            .iter()
            .map(|item| match item {
                SolutionItem::Folder(folder) => 1 + depth_of(&folder.items),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn parse_sln_accepts_nesting_up_to_the_limit_and_rejects_deeper() {
        // synthetic
        let solution = parse_sln("x.sln", &nested_sln(MAX_FOLDER_DEPTH)).unwrap();
        assert_eq!(depth_of(&solution.items), MAX_FOLDER_DEPTH);
        let error = parse_sln("x.sln", &nested_sln(MAX_FOLDER_DEPTH + 2)).unwrap_err();
        assert!(error.to_string().contains("deeper than 64"), "{error}");
        assert!(parse_sln("x.sln", &nested_sln(100_000)).is_err());
    }

    #[test]
    fn parse_sln_a_folder_that_leads_into_a_cycle_stays_below_the_cycle() {
        // synthetic: A and B are each other's parent (both go to the root); C is nested in A
        let folder_type = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
        let project = |name: &str, guid: &str| {
            format!(
                "Project(\"{folder_type}\") = \"{name}\", \"{name}\", \"{{{guid}}}\"\nEndProject\n"
            )
        };
        let text = format!(
            "Microsoft Visual Studio Solution File, Format Version 12.00\n{}{}{}\
             Global\nGlobalSection(NestedProjects) = preSolution\n\
             {{A}} = {{B}}\n{{B}} = {{A}}\n{{C}} = {{A}}\nEndGlobalSection\nEndGlobal\n",
            project("A", "A"),
            project("B", "B"),
            project("C", "C")
        );
        let solution = parse_sln("x.sln", &text).unwrap();
        let names: Vec<&str> = solution
            .items
            .iter()
            .filter_map(|item| match item {
                SolutionItem::Folder(folder) => Some(folder.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["A", "B"]);
        assert_eq!(folder(&solution.items, "A").items.len(), 1);
    }

    #[test]
    fn parse_sln_solution_items_section_ends_with_its_record() {
        // synthetic: the first record never closes its `ProjectSection`; the next record's
        // `a = b` lines must not become solution files
        let folder_type = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
        let text = format!(
            "Microsoft Visual Studio Solution File, Format Version 12.00\n\
             Project(\"{folder_type}\") = \"One\", \"One\", \"{{1}}\"\n\
             \tProjectSection(SolutionItems) = preProject\n\t\tkept.txt = kept.txt\n\
             EndProject\n\
             Project(\"{folder_type}\") = \"Two\", \"Two\", \"{{2}}\"\n\
             \tsomething = else\n\
             EndProject\n"
        );
        let solution = parse_sln("x.sln", &text).unwrap();
        assert_eq!(folder(&solution.items, "One").items.len(), 1);
        assert_eq!(folder(&solution.items, "Two").items, Vec::new());
    }

    #[test]
    fn parse_slnx_accepts_folder_names_up_to_the_limit_and_rejects_deeper() {
        // synthetic
        let name = |segments: usize| "/a".repeat(segments) + "/";
        let text =
            |segments: usize| format!("<Solution><Folder Name=\"{}\"/></Solution>", name(segments));
        let solution = parse_slnx("x.slnx", &text(MAX_FOLDER_DEPTH)).unwrap();
        assert_eq!(depth_of(&solution.items), MAX_FOLDER_DEPTH);
        assert!(parse_slnx("x.slnx", &text(MAX_FOLDER_DEPTH + 1)).is_err());
    }

    #[test]
    fn parse_slnx_with_many_sibling_folders_is_not_quadratic() {
        // synthetic: scanning the siblings of each folder would take about 6 s here in release
        let mut text = String::from("<Solution>");
        for index in 0..100_000 {
            text.push_str(&format!("<Folder Name=\"/f{index}/\"/>"));
        }
        text.push_str("</Solution>");
        let solution = parse_slnx("x.slnx", &text).unwrap();
        assert_eq!(solution.items.len(), 100_000);
    }

    #[test]
    fn parse_sln_rejects_malformed_input() {
        // synthetic
        let header = "Microsoft Visual Studio Solution File, Format Version 12.00\n";
        assert!(parse_sln("x.sln", "").is_err());
        assert!(parse_sln("x.sln", "hello").is_err());
        assert_eq!(parse_sln("x.sln", header).unwrap().items, Vec::new());
        assert!(
            parse_sln(
                "x.sln",
                &format!("{header}Project(\"{{A}}\") = \"N\", \"p.csproj\"\nEndProject\n")
            )
            .is_err()
        );
        assert!(
            parse_sln(
                "x.sln",
                &format!("{header}Project(\"{{A}}\") = \"N\", \"p.csproj\", \"{{B}}\"\n")
            )
            .is_err()
        );
        for fixture in [GENERATED_SLN, SYNTHETIC_SLN] {
            for truncated in truncations(fixture, 50) {
                let _ = parse_sln("x.sln", truncated);
            }
        }
    }

    #[test]
    fn parse_sln_nested_projects_cycles_terminate() {
        // synthetic
        let folder_type = "{2150E333-8FDC-42A3-9474-1A3956D46DE8}";
        let text = format!(
            "Microsoft Visual Studio Solution File, Format Version 12.00\n\
            Project(\"{folder_type}\") = \"A\", \"A\", \"{{AAAA}}\"\nEndProject\n\
            Project(\"{folder_type}\") = \"B\", \"B\", \"{{BBBB}}\"\nEndProject\n\
            Project(\"{folder_type}\") = \"S\", \"S\", \"{{SSSS}}\"\nEndProject\n\
            Project(\"{{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}}\") = \"P\", \"p.csproj\", \"{{PPPP}}\"\nEndProject\n\
            Global\n\
            \tGlobalSection(NestedProjects) = preSolution\n\
            \t\t{{AAAA}} = {{BBBB}}\n\
            \t\t{{BBBB}} = {{AAAA}}\n\
            \t\t{{SSSS}} = {{SSSS}}\n\
            \t\t{{PPPP}} = {{AAAA}}\n\
            \tEndGlobalSection\n\
            EndGlobal\n"
        );
        let solution = parse_sln("x.sln", &text).unwrap();
        assert_eq!(folder_names(&solution.items), ["A", "B", "S"]);
        assert_eq!(
            project_paths(&folder(&solution.items, "A").items),
            ["p.csproj"]
        );
    }

    #[test]
    fn solution_parse_dispatches_on_extension() {
        assert!(Solution::parse("a.slnx", VENDORSMART_SLNX).is_ok());
        assert!(Solution::parse("A.SLN", GENERATED_SLN).is_ok());
        let error = Solution::parse("x.txt", "<Solution/>").unwrap_err();
        assert!(error.to_string().contains(".slnx"), "{error}");
        assert!(Solution::parse("noextension", "").is_err());
    }

    #[test]
    fn solution_projects_flattens_in_document_order() {
        let solution = parse_slnx("x.slnx", VENDORSMART_SLNX).unwrap();
        let projects = solution.projects();

        assert_eq!(projects.len(), 19);
        assert_eq!(
            projects.first().map(|project| project.path.as_str()),
            Some("VendorSmart.Core.Common.Api/VendorSmart.Core.Common.Api.csproj")
        );
        assert_eq!(
            projects
                .iter()
                .skip(1)
                .take(2)
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            ["VendorSmart.Core.Common", "VendorSmart.Core.Models"]
        );
        assert_eq!(
            projects.last().map(|project| project.name.as_str()),
            Some("VendorSmart.Core.Api.UnitTest")
        );
    }

    // synthetic: zed-dotnet-plan/fixtures/SolutionDemo/Alpha.slnx (a missing project `Ghost` and a
    // missing file `Docs/missing-file.md`)
    const ALPHA_SLNX: &str = include_str!("../fixtures/Alpha.synthetic.slnx");

    fn names<'a>(projects: &[&'a SolutionProject]) -> Vec<&'a str> {
        projects
            .iter()
            .map(|project| project.name.as_str())
            .collect()
    }

    #[test]
    fn projects_in_folder_collects_nested_folders() {
        let solution = parse_slnx("VendorSmart.Core.Api.slnx", VENDORSMART_SLNX).unwrap();

        assert_eq!(solution.projects_in_folder("Modules").len(), 8);
        assert_eq!(
            names(&solution.projects_in_folder("Legacy")),
            vec![
                "GridSystems.Delorean.VendorBR",
                "GridSystems.Ecosystem.ExportToExcel",
                "VendorSmart.Core.Legacy"
            ]
        );
        assert!(solution.projects_in_folder("Nope").is_empty());
        assert!(solution.projects_in_folder("Solution Items").is_empty());

        // synthetic: a folder inside a folder
        let nested = parse_slnx(
            "N.slnx",
            "<Solution><Folder Name=\"/A/\"><Project Path=\"a/a.csproj\" /></Folder>\
             <Folder Name=\"/A/B/\"><Project Path=\"b/b.csproj\" /></Folder>\
             <Folder Name=\"/C/\"><Project Path=\"c/c.csproj\" /></Folder></Solution>",
        )
        .unwrap();
        assert_eq!(names(&nested.projects_in_folder("A")), vec!["a", "b"]);
        assert_eq!(names(&nested.projects_in_folder("A/B")), vec!["b"]);
        assert_eq!(names(&nested.projects_in_folder("C")), vec!["c"]);
    }

    #[test]
    fn single_project_names_the_file_stem() {
        let solution = Solution::single_project("/r/App/My.App.csproj");

        assert_eq!(solution.name, "My.App");
        assert_eq!(solution.path, "/r/App/My.App.csproj");
        assert_eq!(
            solution.items,
            vec![SolutionItem::Project(SolutionProject {
                name: "My.App".to_string(),
                path: "My.App.csproj".to_string(),
            })]
        );
        assert_eq!(Solution::single_project("App.csproj").projects().len(), 1);
    }

    #[test]
    fn entry_line_finds_the_entry_in_slnx_and_sln() {
        assert_eq!(entry_line(ALPHA_SLNX, "Ghost/Ghost.csproj"), Some(9));
        assert_eq!(entry_line(ALPHA_SLNX, "Docs/missing-file.md"), Some(3));
        // The classic solution spells the path with backslashes.
        assert_eq!(
            entry_line(GENERATED_SLN, "src/Lib.Core/Lib.Core.csproj"),
            Some(7)
        );
        assert_eq!(
            entry_line(GENERATED_SLN, "src/Lib With Space/Lib With Space.csproj"),
            Some(11)
        );
    }

    #[test]
    fn entry_line_matches_the_whole_path_not_the_end_of_another() {
        // synthetic
        let text = "<Solution>\n  <Project Path=\"MyGhost/Ghost.csproj\" />\n  <Project Path=\"Other/Ghost/Ghost.csproj\" />\n  <Project Path=\"Ghost/Ghost.csproj\" />\n  <Project Path='Ghost/Ghost.csproj.bak' />\n</Solution>";
        assert_eq!(entry_line(text, "Ghost/Ghost.csproj"), Some(3));
        assert_eq!(entry_line(text, "Ghost/Ghost.csproj.bak"), Some(4));
        assert_eq!(entry_line(text, "Ghost/Ghost"), None);
    }

    #[test]
    fn entry_line_is_none_when_absent() {
        assert_eq!(entry_line(ALPHA_SLNX, "Nope/Nope.csproj"), None);
        assert_eq!(entry_line(ALPHA_SLNX, ""), None);
        assert_eq!(entry_line("", "a"), None);
    }
}
