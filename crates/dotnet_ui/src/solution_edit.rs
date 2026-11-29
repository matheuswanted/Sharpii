use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash as _, Hasher as _},
    path::PathBuf,
    time::SystemTime,
};

use dotnet::add_solution_folder;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Task, WeakEntity, Window,
};
use project::Project;
use ui::{Button, Color, Label, LabelSize, prelude::*};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

/// Asks for the name of a solution folder and writes it into `solution`, under the solution
/// folder `parent` (names joined with `/`; `None` is the root of the solution).
pub(crate) fn new_solution_folder(
    workspace: WeakEntity<Workspace>,
    solution: PathBuf,
    parent: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    workspace
        .update(cx, |workspace, cx| {
            let project = workspace.project().clone();
            workspace.toggle_modal(window, cx, |window, cx| {
                NewSolutionFolderModal::new(project, solution, parent, window, cx)
            });
        })
        .log_err();
}

pub(crate) struct NewSolutionFolderModal {
    project: Entity<Project>,
    solution: PathBuf,
    parent: Option<String>,
    pub(crate) name: Entity<InputField>,
    pub(crate) error: Option<SharedString>,
    _write: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for NewSolutionFolderModal {}
impl ModalView for NewSolutionFolderModal {}

impl Focusable for NewSolutionFolderModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

/// A GUID for the folder record of a `.sln` file: it only has to differ from the others in the
/// file.
fn new_guid(solution_text: &str, name: &str) -> String {
    let mut bits = [0u64; 2];
    for (salt, half) in bits.iter_mut().enumerate() {
        let mut hasher = DefaultHasher::new();
        (salt, solution_text, name, SystemTime::now()).hash(&mut hasher);
        *half = hasher.finish();
    }
    let [high, low] = bits;
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
        high >> 32,
        (high >> 16) & 0xFFFF,
        high & 0xFFFF,
        low >> 48,
        low & 0xFFFF_FFFF_FFFF
    )
}

impl NewSolutionFolderModal {
    fn new(
        project: Entity<Project>,
        solution: PathBuf,
        parent: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputField::new(window, cx, "Folder name").tab_stop(true));
        Self {
            project,
            solution,
            parent,
            name,
            error: None,
            _write: None,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    pub(crate) fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).text(cx);
        let fs = self.project.read(cx).fs().clone();
        let solution = self.solution.clone();
        let parent = self.parent.clone();
        self._write = Some(cx.spawn(async move |this, cx| {
            let written = async {
                let text = fs.load(&solution).await?;
                let edited = add_solution_folder(
                    &solution.to_string_lossy(),
                    &text,
                    parent.as_deref(),
                    &name,
                    &new_guid(&text, &name),
                )?;
                fs.atomic_write(solution.clone(), edited).await
            }
            .await;
            this.update(cx, |this, cx| match written {
                Ok(()) => cx.emit(DismissEvent),
                Err(error) => {
                    this.error = Some(format!("{error:#}").into());
                    cx.notify();
                }
            })
            .log_err();
        }));
    }
}

impl Render for NewSolutionFolderModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match &self.parent {
            Some(parent) => format!("New Solution Folder in {parent}"),
            None => "New Solution Folder".to_string(),
        };
        v_flex()
            .id("new-solution-folder-modal")
            .key_context("NewSolutionFolderModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_3(cx)
            .w(rems(24.))
            .p_3()
            .gap_2()
            .child(Label::new(title))
            .child(self.name.clone())
            .when_some(self.error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("new-solution-folder-cancel", "Cancel").on_click(cx.listener(
                            |this, _, window, cx| this.cancel(&menu::Cancel, window, cx),
                        )),
                    )
                    .child(
                        Button::new("new-solution-folder-create", "Create")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(&menu::Confirm, window, cx)
                            })),
                    ),
            )
    }
}
