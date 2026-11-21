use std::path::PathBuf;

use collections::HashMap;
use dotnet::{FrameGroup, Outcome, TestResult, fold_frames, stack_frames};
use fs::MTime;
use gpui::{App, Entity};
use lsp::LanguageServerId;
use project::Project;

use crate::build_problems::merge_server_diagnostics;

/// The failed assertions of the last run are published under this id. The build uses
/// `usize::MAX`; neither is ever handed out by the language server registry, which counts up from
/// 0, so a real server cannot collide with them and removing a server never clears them.
pub(crate) const TEST_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1);

/// Lines of a failure message a diagnostic quotes.
const MESSAGE_LINES: usize = 4;
/// Characters of a failure message a diagnostic quotes.
const MESSAGE_CHARS: usize = 400;

/// One failed test and the place in the test's own code where it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub test_name: String,
    pub path: String,
    /// 1-based, as a stack frame prints it.
    pub line: u32,
    pub message: String,
}

impl Failure {
    /// The first frame of the stack with a source file is where the assertion is in the user's code.
    /// A failed result without such a frame has nowhere to be shown: the result pane has it.
    pub(crate) fn of(result: &TestResult) -> Option<Failure> {
        if result.outcome != Outcome::Failed {
            return None;
        }
        let location = fold_frames(stack_frames(result.stack_trace.as_deref()?))
            .into_iter()
            .find_map(|group| match group {
                FrameGroup::User(frame) => frame.location,
                FrameGroup::Hidden(_) => None,
            })?;
        Some(Failure {
            test_name: result.test_name.clone(),
            path: location.path,
            line: location.line,
            message: result.message.clone().unwrap_or_default(),
        })
    }

    fn diagnostic(&self) -> lsp::Diagnostic {
        let quoted: String = self
            .message
            .lines()
            .take(MESSAGE_LINES)
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(MESSAGE_CHARS)
            .collect();
        let line = self.line.saturating_sub(1);
        lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(line, 0), lsp::Position::new(line + 1, 0)),
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            source: Some("dotnet test".to_string()),
            message: lsp::DiagnosticMessage::String(format!("Test failed: {quoted}")),
            ..lsp::Diagnostic::default()
        }
    }
}

struct PublishedFile {
    /// The modification time of the file when its diagnostics were published; a change on disk
    /// that leaves it as it was (a rescan) is not an edit.
    stamp: Option<MTime>,
    diagnostics: Vec<(String, lsp::Diagnostic)>,
}

/// The failed assertions of the last run as diagnostics of their files.
#[derive(Default)]
pub(crate) struct TestProblems {
    published: HashMap<PathBuf, PublishedFile>,
}

impl TestProblems {
    pub(crate) fn is_empty(&self) -> bool {
        self.published.is_empty()
    }

    /// Adds the diagnostics of `failures`, replacing the earlier ones of the same tests.
    pub(crate) fn publish_failures(
        &mut self,
        project: &Entity<Project>,
        failures: &[Failure],
        cx: &mut App,
    ) {
        if failures.is_empty() {
            return;
        }
        let mut touched: Vec<PathBuf> = Vec::new();
        for failure in failures {
            for (path, file) in &mut self.published {
                let before = file.diagnostics.len();
                file.diagnostics
                    .retain(|(name, _)| name != &failure.test_name);
                if file.diagnostics.len() != before && !touched.contains(path) {
                    touched.push(path.clone());
                }
            }
            let path = PathBuf::from(&failure.path);
            let stamp = file_stamp(project, &path, cx);
            let file = self.published.entry(path.clone()).or_insert(PublishedFile {
                stamp,
                diagnostics: Vec::new(),
            });
            file.stamp = stamp;
            file.diagnostics
                .push((failure.test_name.clone(), failure.diagnostic()));
            if !touched.contains(&path) {
                touched.push(path);
            }
        }
        self.publish(project, touched, cx);
    }

    /// Removes the diagnostics of the tests `matches` accepts: they start running again.
    pub(crate) fn clear_where(
        &mut self,
        project: &Entity<Project>,
        matches: impl Fn(&str) -> bool,
        cx: &mut App,
    ) {
        let mut touched = Vec::new();
        for (path, file) in &mut self.published {
            let before = file.diagnostics.len();
            file.diagnostics.retain(|(name, _)| !matches(name));
            if file.diagnostics.len() != before {
                touched.push(path.clone());
            }
        }
        self.publish(project, touched, cx);
    }

    /// The files with unsaved edits: what the test said about them is not true of the text any more.
    pub(crate) fn clear_edited(&mut self, project: &Entity<Project>, cx: &mut App) {
        if self.published.is_empty() {
            return;
        }
        let edited: Vec<PathBuf> = project
            .read(cx)
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|buffer| {
                let buffer = buffer.read(cx);
                if !buffer.is_dirty() {
                    return None;
                }
                Some(buffer.file()?.as_local()?.abs_path(cx))
            })
            .filter(|path| self.published.contains_key(path))
            .collect();
        self.clear_files(project, edited, cx);
    }

    /// Files that changed on disk. A file whose modification time is the one it had when its
    /// diagnostics were published did not change.
    pub(crate) fn clear_changed(
        &mut self,
        project: &Entity<Project>,
        changed: Vec<PathBuf>,
        cx: &mut App,
    ) {
        let changed: Vec<PathBuf> = changed
            .into_iter()
            .filter(|path| {
                self.published
                    .get(path)
                    .is_some_and(|file| file_stamp(project, path, cx) != file.stamp)
            })
            .collect();
        self.clear_files(project, changed, cx);
    }

    fn clear_files(&mut self, project: &Entity<Project>, paths: Vec<PathBuf>, cx: &mut App) {
        let mut touched = Vec::new();
        for path in paths {
            if self.published.get_mut(&path).is_some_and(|file| {
                file.diagnostics.clear();
                true
            }) {
                touched.push(path);
            }
        }
        self.publish(project, touched, cx);
    }

    /// One merge for the files, each with all of its remaining diagnostics (none: the file is cleared).
    fn publish(&mut self, project: &Entity<Project>, paths: Vec<PathBuf>, cx: &mut App) {
        let updates: Vec<(PathBuf, Vec<lsp::Diagnostic>)> = paths
            .into_iter()
            .map(|path| {
                let diagnostics = self
                    .published
                    .get(&path)
                    .map(|file| file.diagnostics.iter().map(|(_, d)| d.clone()).collect())
                    .unwrap_or_default();
                (path, diagnostics)
            })
            .collect();
        self.published
            .retain(|_, file| !file.diagnostics.is_empty());
        merge_server_diagnostics(project, TEST_SERVER_ID, updates, cx);
    }
}

pub(crate) fn file_stamp(
    project: &Entity<Project>,
    path: &std::path::Path,
    cx: &App,
) -> Option<MTime> {
    let project = project.read(cx);
    for buffer in project.opened_buffers(cx) {
        let buffer = buffer.read(cx);
        if buffer
            .file()
            .and_then(|file| file.as_local())
            .is_some_and(|local| local.abs_path(cx) == path)
        {
            return buffer.file().and_then(|file| file.disk_state().mtime());
        }
    }
    let (worktree, relative) = project.find_worktree(path, cx)?;
    worktree.read(cx).entry_for_path(&relative)?.mtime
}
