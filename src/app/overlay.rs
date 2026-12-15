//! What is open on top of the board, and so where key presses go.
//!
//! `App::overlay` is the only record of it. Each variant owns the data that
//! exists while that overlay is open, so closing an overlay drops its data
//! and two overlays can't be half-open at once.

use crate::app::{
    App, ConfirmAction, DialogState, InputMode, LinearPickerState, LinkPickerState, ProjectRename,
    PruneDialogState, StackDetailsState,
};

/// Where the keys go when nothing else is open over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Board,
    Sidebar,
}

#[derive(Debug, Default)]
pub enum Overlay {
    /// Nothing open: keys go to the board.
    #[default]
    None,
    /// Typing a board search. The query lives in each project's
    /// `BoardFilter`, since it keeps filtering the board after the search
    /// field closes.
    Search,
    /// The project sidebar is open and has the keys.
    Sidebar,
    /// Renaming a project, on top of the open sidebar.
    SidebarRename(ProjectRename),
    Dialog(Box<DialogState>),
    ImportPicker(LinearPickerState),
    LinkPicker(LinkPickerState),
    StackDetails(StackDetailsState),
    PruneDialog(PruneDialogState),
    DebugInspector(DebugInspectorState),
    /// Closing help goes back to `from`.
    Help {
        from: Focus,
    },
    Confirm(ConfirmState),
}

/// What an open import picker is for.
#[derive(Debug)]
pub enum PickerPurpose {
    /// Create a new card from the selection.
    Import,
    /// Attach the selection to this issue dialog, which the picker opened
    /// over and hands back when it closes.
    Attach(Box<DialogState>),
}

/// A y/n prompt: what is asked, what a yes does, and where the keys go once
/// it is answered.
#[derive(Debug)]
pub struct ConfirmState {
    pub message: String,
    pub action: ConfirmAction,
    pub from: Focus,
}

#[derive(Debug)]
pub struct DebugInspectorState {
    pub json: String,
    pub scroll: usize,
}

impl DebugInspectorState {
    pub fn line_count(&self) -> usize {
        self.json.lines().count()
    }

    pub fn last_line(&self) -> usize {
        self.line_count().saturating_sub(1)
    }
}

impl Overlay {
    /// The key map and footer for this overlay.
    pub fn input_mode(&self) -> InputMode {
        match self {
            Overlay::None => InputMode::Normal,
            Overlay::Search => InputMode::Search,
            Overlay::Sidebar => InputMode::Sidebar,
            Overlay::SidebarRename(_) => InputMode::SidebarRename,
            Overlay::Dialog(_) => InputMode::Dialog,
            Overlay::ImportPicker(_) => InputMode::LinearPicker,
            Overlay::LinkPicker(_) => InputMode::LinkPicker,
            Overlay::StackDetails(_) => InputMode::StackDetails,
            Overlay::PruneDialog(_) => InputMode::PruneDialog,
            Overlay::DebugInspector(_) => InputMode::DebugInspector,
            Overlay::Help { .. } => InputMode::Help,
            Overlay::Confirm(_) => InputMode::Confirm,
        }
    }

    /// What the keys go back to when this overlay closes.
    fn focus_under(&self) -> Focus {
        match self {
            Overlay::Sidebar | Overlay::SidebarRename(_) => Focus::Sidebar,
            Overlay::Help { from } | Overlay::Confirm(ConfirmState { from, .. }) => *from,
            Overlay::None
            | Overlay::Search
            | Overlay::Dialog(_)
            | Overlay::ImportPicker(_)
            | Overlay::LinkPicker(_)
            | Overlay::StackDetails(_)
            | Overlay::PruneDialog(_)
            | Overlay::DebugInspector(_) => Focus::Board,
        }
    }

    /// What is left once this overlay closes: the dialog under an attach
    /// picker, the sidebar under a rename, help or prompt that started
    /// there, otherwise the board.
    fn underneath(self) -> Overlay {
        match self {
            Overlay::ImportPicker(LinearPickerState {
                purpose: PickerPurpose::Attach(dialog),
                ..
            }) => Overlay::Dialog(dialog),
            Overlay::SidebarRename(_) => Overlay::Sidebar,
            Overlay::Help { from } | Overlay::Confirm(ConfirmState { from, .. }) => from.into(),
            Overlay::None
            | Overlay::Search
            | Overlay::Sidebar
            | Overlay::Dialog(_)
            | Overlay::ImportPicker(_)
            | Overlay::LinkPicker(_)
            | Overlay::StackDetails(_)
            | Overlay::PruneDialog(_)
            | Overlay::DebugInspector(_) => Overlay::None,
        }
    }
}

impl From<Focus> for Overlay {
    fn from(focus: Focus) -> Self {
        match focus {
            Focus::Board => Overlay::None,
            Focus::Sidebar => Overlay::Sidebar,
        }
    }
}

impl App {
    /// What is open over the board. Only `app` can set it, so an overlay
    /// opens through the `open_*` methods.
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    /// Put a test's app in a state no `open_*` method builds from a plain
    /// fixture (a dialog with chosen fields, a filled prune list).
    #[cfg(test)]
    pub fn set_overlay(&mut self, overlay: Overlay) {
        self.overlay = overlay;
    }

    pub fn input_mode(&self) -> InputMode {
        self.overlay.input_mode()
    }

    /// Whether the sidebar is on screen: it has the keys, or a prompt that
    /// opened from it does.
    pub fn sidebar_open(&self) -> bool {
        self.overlay.focus_under() == Focus::Sidebar
    }

    /// Close what is open and go back to what it opened over.
    pub fn close_overlay(&mut self) {
        self.overlay = std::mem::take(&mut self.overlay).underneath();
    }

    /// Close everything, back to the board.
    pub fn close_overlays(&mut self) {
        self.overlay = Overlay::None;
    }

    /// Give the keys to the sidebar, with the focused project selected.
    pub fn open_sidebar(&mut self) {
        let focused = self
            .projects
            .iter()
            .position(|project| project.id() == self.focused_project)
            .unwrap_or(0);
        if let Some(sidebar) = self.sidebar.as_mut() {
            sidebar.selected = focused;
            self.overlay = Overlay::Sidebar;
        }
    }

    pub fn open_sidebar_rename(&mut self, rename: ProjectRename) {
        self.overlay = Overlay::SidebarRename(rename);
    }

    pub fn open_stack_details(&mut self, details: StackDetailsState) {
        self.overlay = Overlay::StackDetails(details);
    }

    /// Whether the open picker attaches to the issue dialog under it.
    pub fn is_attaching(&self) -> bool {
        self.import_picker()
            .is_some_and(LinearPickerState::is_attach)
    }

    /// The issue dialog, also while an attach picker is open over it.
    pub fn dialog(&self) -> Option<&DialogState> {
        match &self.overlay {
            Overlay::Dialog(dialog)
            | Overlay::ImportPicker(LinearPickerState {
                purpose: PickerPurpose::Attach(dialog),
                ..
            }) => Some(dialog),
            _ => None,
        }
    }

    pub fn dialog_mut(&mut self) -> Option<&mut DialogState> {
        match &mut self.overlay {
            Overlay::Dialog(dialog)
            | Overlay::ImportPicker(LinearPickerState {
                purpose: PickerPurpose::Attach(dialog),
                ..
            }) => Some(dialog),
            _ => None,
        }
    }

    /// Close the issue dialog and hand it over, when it has the keys.
    pub fn take_dialog(&mut self) -> Option<Box<DialogState>> {
        match std::mem::take(&mut self.overlay) {
            Overlay::Dialog(dialog) => Some(dialog),
            other => {
                self.overlay = other;
                None
            }
        }
    }

    pub fn import_picker(&self) -> Option<&LinearPickerState> {
        match &self.overlay {
            Overlay::ImportPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn import_picker_mut(&mut self) -> Option<&mut LinearPickerState> {
        match &mut self.overlay {
            Overlay::ImportPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn link_picker(&self) -> Option<&LinkPickerState> {
        match &self.overlay {
            Overlay::LinkPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn link_picker_mut(&mut self) -> Option<&mut LinkPickerState> {
        match &mut self.overlay {
            Overlay::LinkPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn stack_details(&self) -> Option<&StackDetailsState> {
        match &self.overlay {
            Overlay::StackDetails(details) => Some(details),
            _ => None,
        }
    }

    pub fn stack_details_mut(&mut self) -> Option<&mut StackDetailsState> {
        match &mut self.overlay {
            Overlay::StackDetails(details) => Some(details),
            _ => None,
        }
    }

    pub fn prune_dialog(&self) -> Option<&PruneDialogState> {
        match &self.overlay {
            Overlay::PruneDialog(dialog) => Some(dialog),
            _ => None,
        }
    }

    pub fn prune_dialog_mut(&mut self) -> Option<&mut PruneDialogState> {
        match &mut self.overlay {
            Overlay::PruneDialog(dialog) => Some(dialog),
            _ => None,
        }
    }

    pub fn debug_inspector(&self) -> Option<&DebugInspectorState> {
        match &self.overlay {
            Overlay::DebugInspector(inspector) => Some(inspector),
            _ => None,
        }
    }

    pub fn debug_inspector_mut(&mut self) -> Option<&mut DebugInspectorState> {
        match &mut self.overlay {
            Overlay::DebugInspector(inspector) => Some(inspector),
            _ => None,
        }
    }

    pub fn sidebar_rename_mut(&mut self) -> Option<&mut ProjectRename> {
        match &mut self.overlay {
            Overlay::SidebarRename(rename) => Some(rename),
            _ => None,
        }
    }

    pub fn confirm(&self) -> Option<&ConfirmState> {
        match &self.overlay {
            Overlay::Confirm(confirm) => Some(confirm),
            _ => None,
        }
    }

    /// What a yes to the open prompt would do.
    pub fn pending_confirm(&self) -> Option<&ConfirmAction> {
        self.confirm().map(|confirm| &confirm.action)
    }

    pub fn open_help(&mut self) {
        self.overlay = Overlay::Help {
            from: self.overlay.focus_under(),
        };
    }

    pub fn open_debug_inspector(&mut self, json: String) {
        self.overlay = Overlay::DebugInspector(DebugInspectorState { json, scroll: 0 });
    }

    /// Ask a y/n question over the board, or over the sidebar when it has
    /// the keys.
    pub fn start_confirm(&mut self, message: String, action: ConfirmAction) {
        self.overlay = Overlay::Confirm(ConfirmState {
            message,
            action,
            from: self.overlay.focus_under(),
        });
    }

    /// Close the prompt on a yes and hand over what to do.
    pub fn take_confirm_action(&mut self) -> Option<ConfirmAction> {
        match std::mem::take(&mut self.overlay) {
            Overlay::Confirm(confirm) => {
                self.overlay = confirm.from.into();
                Some(confirm.action)
            }
            other => {
                self.overlay = other;
                None
            }
        }
    }
}
