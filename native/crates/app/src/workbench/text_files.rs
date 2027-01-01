//! textFileService.ts with the text file and untitled model behavior the workbench runs: New Untitled Text File,
//! save with its conflict check and error message (textFileSaveErrorHandler.ts), Save As (`saveAs`,
//! `suggestSavePath`), Save without Formatting, revert, and models following their file on disk
//! (textFileEditorModelManager.ts and textFileEditorModel.ts `onDidFilesChange`, editorService.ts watchers).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::rc::{Rc, Weak};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use config::configuration::Overrides;
use config::service::layout::LAYOUT_SETTINGS_SCHEME;
use exthost::main_thread_files::resource;
use files::encoding;
use files::user_data::FileUserDataProvider;
use files::watcher::{Change, ChangeType, Watcher};
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use gpui::{Context, MouseUpEvent, PromptLevel, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::actions::{CloseOrigin, when_saved};
use super::auto_save::SaveReason;
use super::host_requests::{saved_already, uri_parts};
use super::modal_editor_group::PREFERENCES_EDITOR_SCHEME;
use super::model_events::Cursor;
use super::search_editor_view::SEARCH_EDITOR_SCHEME;
use super::text_input::SavePhase;
use crate::commands::Outcome;
use crate::editor::model_service::{DisposedModels, compute_edits};
use crate::editor::view_state::{self, ViewStates};
use crate::editor::{EditReason, OpenEditor, OpenError, SharedModel, TextDocument, TextModel, on_disk, uri_string};
use crate::host_sync::FileJob;
use crate::languages::{BINARY_TEXT_FILE_MODE, PLAINTEXT};
use crate::notifications::{Action, Notification, Run, Severity};

#[cfg(test)]
pub(super) mod tests;
#[cfg(test)]
mod untitled_tests;

/// `ITextFileSaveOptions`: `force` writes a clean model too; `unlock` makes a write locked file writable first;
/// `elevated` writes as the superuser.
#[derive(Clone, Default)]
pub(super) struct SaveOptions {
    pub close: Option<Rc<CloseOrigin>>,
    /// The group and tab that invoked Save As, before the file picker can change focus.
    pub source_tab: Option<(u32, u32)>,
    pub save_as: Option<Rc<SaveAs>>,
    pub destination: Option<Rc<CloseDestination>>,
    pub pending: Option<Rc<PathBuf>>,
    pub force: bool,
    pub skip_participants: bool,
    /// The code actions on save ran already.
    pub skip_code_actions: bool,
    pub ignore_modified_since: bool,
    pub unlock: bool,
    pub elevated: bool,
}

impl SaveOptions {
    pub(super) fn guard(&self) -> Option<SaveGuard> {
        self.close.clone().map(SaveGuard::Close).or_else(|| self.save_as.clone().map(SaveGuard::SaveAs))
    }
}

/// Closing prepares the draft itself. Ordinary Save As prepares the file while the source stays open.
#[derive(Clone)]
pub(super) enum SaveGuard {
    Close(Rc<CloseOrigin>),
    SaveAs(Rc<SaveAs>),
}

/// A guarded action may yield between edits. Preserve the identity and revision
/// of every side model, including the absence of a model that could open meanwhile.
#[derive(Default)]
pub(super) struct SaveActionModels(HashMap<PathBuf, Option<(Weak<RefCell<TextModel>>, u32)>>);

impl SaveActionModels {
    pub(super) fn capture(w: &Workbench, paths: &HashSet<PathBuf>) -> Self {
        let mut models = Self(paths.iter().map(|path| (path.clone(), None)).collect());
        models.changed(w);
        models
    }

    /// onWillCreateFiles can introduce a resource the original action never
    /// mentioned. Remember identities only, then keep just the approved paths.
    pub(super) fn before_participant(w: &Workbench) -> Self {
        let mut models = Self::default();
        for editor in w.editors.all_editors() {
            let doc = editor.document();
            if doc.scheme == "file" && doc.open_error.is_none() {
                models.0.entry(doc.path.clone()).or_insert_with(|| Some((Rc::downgrade(&editor.model), editor.text_model().version_id)));
            }
        }
        models
    }

    pub(super) fn include(&mut self, paths: &HashSet<PathBuf>, mut before: Self) {
        for path in paths {
            self.0.entry(path.clone()).or_insert_with(|| before.0.remove(path).flatten());
        }
    }

    pub(super) fn paths(&self) -> HashSet<PathBuf> {
        self.0.keys().cloned().collect()
    }

    pub(super) fn is_current(&self, w: &Workbench) -> bool {
        self.0.iter().all(|(path, seen)| match (seen, w.editors.model("file", path)) {
            (None, None) => true,
            (Some((model, version)), Some(editor)) => model.ptr_eq(&Rc::downgrade(&editor.model)) && *version == editor.text_model().version_id,
            _ => false,
        })
    }

    pub(super) fn changed(&mut self, w: &Workbench) {
        for (path, seen) in &mut self.0 {
            *seen = w.editors.model("file", path).map(|editor| (Rc::downgrade(&editor.model), editor.text_model().version_id));
        }
    }

    pub(super) fn missing(&self, paths: &HashSet<PathBuf>) -> Vec<PathBuf> {
        paths.iter().filter(|path| self.0[*path].is_none()).cloned().collect()
    }
}

impl SaveGuard {
    pub(super) fn is_current(&self, w: &Workbench) -> bool {
        match self {
            Self::Close(origin) => origin.is_current(w),
            Self::SaveAs(save) => save.is_current(w),
        }
    }

    /// Cancel staging before releasing the destination to auto save or another explicit save.
    pub(super) fn can_continue(&self, w: &mut Workbench, cx: &mut Context<Workbench>) -> bool {
        if self.is_current(w) { return true }
        if let Self::SaveAs(save) = self { save.cancel(w, cx); }
        false
    }

    pub(super) fn allows_text_edit(&self, w: &Workbench, scheme: &str, path: &Path) -> bool {
        match self {
            Self::Close(origin) => scheme == "untitled" && path == origin.path,
            Self::SaveAs(save) if scheme == "file" && path == save.target => true,
            Self::SaveAs(save) => (scheme != save.scheme || path != save.path) && !w.save_as_pending(scheme, path),
        }
    }

    pub(super) fn destination(&self) -> Option<&Path> {
        match self {
            Self::SaveAs(save) => Some(&save.target),
            Self::Close(_) => None,
        }
    }

    pub(super) fn allows_interactive_edits(&self) -> bool {
        matches!(self, Self::SaveAs(save) if save.scheme != "untitled")
    }

    /// Also checked when the worker replies. A new editor must keep its own contents.
    pub(super) fn allows_create(&self, w: &Workbench, path: &Path) -> bool {
        let affects = |other: &Path| crate::workspace_trust::is_equal_or_parent_path(other, path);
        matches!(self, Self::SaveAs(_))
            && !w.editors.all_editors().any(|editor| {
                let doc = editor.document();
                on_disk(&doc.scheme) && affects(&doc.path)
            })
            && !w.text_files.pending_files.iter().filter_map(Weak::upgrade).any(|pending| affects(&pending))
    }

    /// Inspect off the UI thread, before even the first text edit. The common
    /// single-document action only touches the staged model and needs no disk work.
    pub(super) async fn check_side_files(&self, text: HashSet<PathBuf>, creates: Vec<PathBuf>, cx: &gpui::AsyncApp) -> bool {
        let Self::SaveAs(save) = self else { return text.is_empty() && creates.is_empty() };
        if text.is_empty() && creates.is_empty() { return true }
        let source = on_disk(&save.scheme).then(|| save.path.clone());
        let target = save.target.clone();
        let selected = save.destination.clone();
        cx.background_executor().spawn(async move {
            // The path can name a different file while a listener or its preview is pending.
            let creating = !creates.is_empty();
            check_save_action_paths(source.as_deref(), &target, text, creates).is_some()
                && (!creating || SaveDestination::still_selected(selected.as_deref(), &target, source.as_deref()))
        }).await
    }

    pub(super) fn reject(&self) {
        match self {
            Self::Close(origin) => origin.rejected.set(true),
            Self::SaveAs(save) => save.rejected.set(true),
        }
    }

    /// Only advance the revision in the same update as a participant's own edit.
    pub(super) fn changed(&self, w: &Workbench) {
        match self {
            Self::Close(origin) => origin.changed(w),
            Self::SaveAs(save) => {
                if let Some(model) = save.file.upgrade() {
                    save.file_version.set(model.borrow().version_id);
                }
            }
        }
    }
}

/// Keep identities weak so that a participant cannot keep a closed editor alive. A draft can be
/// reverted and its name reused while an extension is still answering the save.
pub(super) struct SaveAs {
    scheme: String,
    path: PathBuf,
    source_tab: Option<(u32, u32)>,
    source: Weak<RefCell<TextModel>>,
    version: u32,
    draft: Option<Draft>,
    target: PathBuf,
    destination: Option<Arc<SaveDestination>>,
    staged: bool,
    rejected: Cell<bool>,
    file: Weak<RefCell<TextModel>>,
    file_version: Cell<u32>,
    before: SaveAsTarget,
}

/// A pre-existing editor can have unsaved edits of its own. A staged file can also acquire
/// a tab or a host reference while the formatter is running.
struct SaveAsTarget {
    text: String,
    version: u32,
    alternative_version: u32,
    saved_version: u32,
    encoding: String,
    language: String,
    eol: &'static str,
    indentation: crate::editor::Indentation,
    undo: crate::undo_redo::StagedSnapshot,
    undo_redo: crate::editor::edit_stack::UndoService,
}

impl SaveAsTarget {
    fn capture(file: &OpenEditor) -> Option<Self> {
        let document = file.document();
        let key = file.undo_key();
        let model = file.text_model();
        let undo = model.undo_redo.borrow_mut().stage_snapshot(&key)?;
        Some(Self {
            text: document.lines.join(document.eol), encoding: document.encoding.clone(),
            version: model.version_id, alternative_version: file.alternative_version_id(), saved_version: file.saved_alternative_version_id(),
            language: document.language_id.clone(), eol: document.eol, indentation: document.indentation,
            undo, undo_redo: model.undo_redo.clone(),
        })
    }

    fn restore_undo(&self) -> bool {
        self.undo_redo.borrow_mut().restore_staged_snapshot(&self.undo)
    }

    fn dispose(&self, file: OpenEditor, cache: &mut DisposedModels) {
        // Opening the hidden target consumed its disposed-model entry. Restore
        // the digest and versions so the next open validates any retained edits.
        if self.restore_undo() {
            cache.insert_snapshot(file, Some((&self.text, self.version, self.alternative_version)));
        }
    }
}

impl Drop for SaveAsTarget {
    fn drop(&mut self) {
        // A successful save, a newer target edit or an abandoned participant all
        // release the reservation. Only a rollback restores the old branch.
        self.undo_redo.borrow_mut().finish_staging(&self.undo);
    }
}

impl SaveAs {
    fn source_index(&self, w: &Workbench) -> Option<(u32, usize)> {
        let (group, tab) = self.source_tab?;
        let index = w.close_tab_index(group, tab)?;
        let editor = &w.editors.group_tabs(group).0[index];
        self.source.ptr_eq(&Rc::downgrade(&editor.model)).then_some((group, index))
    }

    fn sync_source_views(&self, w: &mut Workbench) {
        for editor in w.editors.all_tabs_mut().filter(|tab| self.source.ptr_eq(&Rc::downgrade(&tab.model))) {
            editor.sync_with_model();
        }
    }

    fn is_current(&self, w: &Workbench) -> bool {
        let Some(source) = w.editors.model(&self.scheme, &self.path) else { return false };
        let Some(file) = w.editors.model("file", &self.target) else { return false };
        !self.rejected.get() && (self.source_tab.is_none() || self.source_index(w).is_some())
            && self.source.ptr_eq(&Rc::downgrade(&source.model)) && source.text_model().version_id == self.version
            && same_draft(&self.draft, &w.draft(&self.scheme, &self.path))
            && self.file.ptr_eq(&Rc::downgrade(&file.model)) && file.text_model().version_id == self.file_version.get()
    }

    fn cancel(&self, w: &mut Workbench, cx: &mut Context<Workbench>) {
        cx.notify();
        let Some(file) = w.editors.model("file", &self.target) else { return };
        if !self.file.ptr_eq(&Rc::downgrade(&file.model)) { return }
        let staged_revision = file.text_model().version_id == self.file_version.get();
        let before = &self.before;
        if staged_revision && self.staged && Rc::strong_count(&file.model) == 1 && !w.editors.has_model_reference(file, std::time::Instant::now())
            && let Some(index) = w.editors.models.iter().position(|model| Rc::ptr_eq(&model.model, &file.model))
        {
            let file = w.editors.models.remove(index);
            before.dispose(file, &mut w.editors.disposed);
            w.editors_changed(cx);
            return;
        }
        // A participant can cancel before the write checks identity. A live
        // target may resume auto save only if it still refers to the selected file.
        if !w.text_files.has_save_as_conflict(file) && self.destination_changed() {
            w.text_files.save_as_conflicts.insert(self.target.clone(), self.file.clone());
            w.show_save_as_error(&self.target, SaveError::ModifiedSince);
        }
        if !staged_revision { return }
        // Restore only the destination revision we staged. Keep its original model and undo history.
        w.update_model("file", &self.target, &before.text, before.alternative_version == before.saved_version, cx);
        w.set_model_language("file", &self.target, &before.language, cx);
        let file = w.editors.model_mut("file", &self.target).expect("restored the reserved model");
        file.document_mut().encoding.clone_from(&before.encoding);
        file.document_mut().eol = before.eol;
        file.set_indentation(before.indentation);
        file.restore_alternative_version_ids(before.alternative_version, before.saved_version);
        before.restore_undo();
    }

    fn destination_changed(&self) -> bool {
        let source = on_disk(&self.scheme).then_some(self.path.as_path());
        !SaveDestination::still_selected(self.destination.as_deref(), &self.target, source)
    }
}

#[derive(PartialEq)]
pub(super) struct CloseDestination {
    path: PathBuf,
    actual: Option<PathBuf>,
    file: Option<SaveDestination>,
}

/// Keep the selected file open across participants so its identity cannot be
/// reused. A missing leaf instead requires an exclusive create at write time.
struct SaveDestination {
    file: std::fs::File,
    revision: files::disk::FileRevision,
}

impl PartialEq for SaveDestination {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

impl SaveDestination {
    fn still_selected(selected: Option<&Self>, target: &Path, source: Option<&Path>) -> bool {
        match selected {
            Some(selected) => selected.validate(&selected.file, target, source).is_ok(),
            None => matches!(Self::exists(target), Ok(false)),
        }
    }

    fn exists(path: &Path) -> std::io::Result<bool> {
        files::unc::check_unc_access(path)?;
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
            Ok(_) => Ok(true),
        }
    }

    fn capture(path: &Path, read_contents: bool) -> std::io::Result<Option<Self>> {
        if !Self::exists(path)? { return Ok(None) }
        let file = match files::disk::open_regular(path, false) {
            Err(error) if !read_contents && error.kind() == ErrorKind::PermissionDenied => files::disk::open_regular(path, true)?,
            opened => opened?,
        };
        let revision = files::disk::FileRevision::from_file(&file)?;
        Ok(Some(Self { file, revision }))
    }

    fn validate(&self, file: &std::fs::File, path: &Path, source: Option<&Path>) -> Result<(), SaveError> {
        let opened = files::disk::FileRevision::from_file(file).map_err(|_| SaveError::ModifiedSince)?;
        if opened != self.revision || !opened.same_file(path).unwrap_or(false) {
            return Err(SaveError::ModifiedSince);
        }
        if let Some(source) = source {
            match opened.same_file(source) {
                Ok(false) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                _ => return Err(SaveError::ModifiedSince),
            }
        }
        Ok(())
    }
}

/// Why a write failed: the `FileOperationResult` the save error message depends on, or another error's message.
#[derive(Debug)]
pub(super) enum SaveError {
    ModifiedSince,
    /// `FILE_WRITE_LOCKED`, after a write with `unlock` when it is true.
    WriteLocked { tried_unlock: bool },
    PermissionDenied,
    Other(String),
}

impl SaveError {
    fn destination_message(self) -> String {
        match self {
            Self::Other(text) => text,
            Self::ModifiedSince => crate::nls::localize_args("rscode/workbench/textFiles#destinationChanged", "The destination changed on disk.", &[]),
            _ => crate::nls::localize_args("rscode/workbench/textFiles#destinationNotWritable", "The destination is not writable.", &[]),
        }
    }
}

/// `IFileStat` of a model's file as last read or written: its modification time and size (the etag's parts).
pub(super) type Stat = (SystemTime, u64);

/// A missing Save As target. Any file present at write time is a conflict, even at the epoch.
const MISSING_TARGET: Stat = (SystemTime::UNIX_EPOCH, u64::MAX);

#[derive(Default)]
pub(super) struct TextFiles {
    pub(super) stats: HashMap<(String, PathBuf), Stat>,
    pending_files: Vec<Weak<PathBuf>>,
    saving_as: Vec<Weak<SaveAs>>,
    /// A rejected Save As can restore a model whose file was replaced. Its
    /// previous etag cannot distinguish that replacement, even on the next save.
    save_as_conflicts: HashMap<PathBuf, Weak<RefCell<TextModel>>>,
    closing_drafts: Vec<Weak<CloseOrigin>>,
    /// The untitled models that were reverted, once for each time.
    reverted_drafts: Vec<Weak<RefCell<TextModel>>>,
    /// textFileEditorModel.ts `preferredLanguageId`: models whose language was picked, which `files.associations`
    /// leaves alone.
    pub preferred_languages: HashSet<(String, PathBuf)>,
    /// `TextFileEditorModelState.ORPHAN`: models whose file is gone.
    pub orphaned: HashSet<PathBuf>,
    /// textFileSaveErrorHandler.ts `messages`: the save error notification of each model by URI.
    save_errors: HashMap<String, u64>,
    /// `pendingResolveSaveConflictMessages`: the conflict editor's help messages.
    pub conflict_messages: Vec<u64>,
    pub(super) watcher: Option<Watcher>,
    /// workspaceWatcher.ts `watchedWorkspaces`: the folders with their excludes, by watch id.
    pub(super) watched_folders: HashMap<(PathBuf, Vec<String>), u64>,
    /// editorService.ts `activeOutOfWorkspaceWatchers`, by watch id.
    pub(super) watched_files: HashMap<PathBuf, u64>,
    next_watch: u64,
    /// Latest `reload_provider_model` generation per `(scheme, path)`, so an older in-flight
    /// `resolveTextContent` reply cannot overwrite a newer reload or a reopened model.
    provider_reload_generations: HashMap<(String, PathBuf), u64>,
    next_provider_reload: u64,
    /// The model the group's code editor showed at the last editors change (`onDidChangeModel`).
    shown_model: Option<u32>,
}

impl TextFiles {
    /// textFileEditorModel.ts `inConflictMode` belongs to the working copy.
    pub(super) fn has_save_as_conflict(&self, model: &OpenEditor) -> bool {
        if self.save_as_conflicts.is_empty() { return false }
        let document = model.document();
        document.scheme == "file" && self.save_as_conflicts.get(&document.path).is_some_and(|file| file.ptr_eq(&Rc::downgrade(&model.model)))
    }
}

/// An untitled model, and how often it was reverted: upstream a revert disposes it, here another group can still show it.
type Draft = (Weak<RefCell<TextModel>>, usize);

fn same_draft(before: &Option<Draft>, now: &Option<Draft>) -> bool {
    match (before, now) {
        (Some((before, reverts)), Some((now, reverts_now))) => Weak::ptr_eq(before, now) && reverts == reverts_now,
        (before, now) => before.is_none() && now.is_none(),
    }
}

impl Workbench {
    pub(super) fn register_text_file_commands(&mut self) {
        // fileCommands.ts NEW_UNTITLED_FILE_COMMAND_ID.
        self.commands.register("workbench.action.files.newUntitledFile", |workbench, args, window, cx| {
            let language = args.first().and_then(|args| args["languageId"].as_str()).map(str::to_string);
            workbench.open_untitled(language, window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.files.saveAs", |workbench, args, _, cx| {
            if let Some(key) = workbench.active_notebook_editor().map(|editor| editor.notebook.clone()) {
                let saved = workbench.save_notebook_as(&key, cx);
                return when_saved(vec![saved], |_| Value::Null, cx);
            }
            // The editor a tab menu passes, else the active one.
            let Some(index) = workbench.context_editor(&args) else { return Outcome::done() };
            let editor = workbench.editors.tab_model(index);
            let (scheme, path) = (editor.document().scheme.clone(), editor.document().path.clone());
            let tab = &workbench.editors.editors[index];
            let source_tab = (scheme != "untitled" && Rc::ptr_eq(&tab.model, &editor.model)).then_some((workbench.editors.id, tab.model_id));
            let saved = workbench.save_as(scheme, path, SaveOptions { source_tab, force: true, ..SaveOptions::default() }, cx);
            when_saved(vec![saved], |_| Value::Null, cx)
        });
        self.commands.register("workbench.action.files.saveWithoutFormatting", |workbench, _, _, cx| {
            let Some(editor) = workbench.editors.active() else { return Outcome::done() };
            let (scheme, path) = (editor.document().scheme.clone(), editor.document().path.clone());
            let saved = workbench.save_model_with(scheme, path, SaveReason::Explicit, SaveOptions { force: true, skip_participants: true, ..SaveOptions::default() }, cx);
            when_saved(vec![saved], |_| Value::Null, cx)
        });
        // The actions of the save error message, on the model of the URI they carry.
        self.commands.register("workbench.files.action.saveModel", |workbench, args, _, cx| {
            workbench.run_on_model(&args, cx, |workbench, scheme, path, cx| workbench.save_model_with(scheme, path, SaveReason::Explicit, SaveOptions { force: true, ..SaveOptions::default() }, cx))
        });
        self.commands.register("workbench.files.action.saveIgnoreModifiedSince", |workbench, args, _, cx| {
            let options = SaveOptions { force: true, ignore_modified_since: true, ..SaveOptions::default() };
            workbench.run_on_model(&args, cx, move |workbench, scheme, path, cx| workbench.save_model_with(scheme, path, SaveReason::Explicit, options, cx))
        });
        self.commands.register("workbench.files.action.unlock", |workbench, args, _, cx| {
            let options = SaveOptions { force: true, unlock: true, ..SaveOptions::default() };
            workbench.run_on_model(&args, cx, move |workbench, scheme, path, cx| workbench.save_model_with(scheme, path, SaveReason::Explicit, options, cx))
        });
        self.commands.register("workbench.files.action.saveModelElevated", |workbench, args, _, cx| {
            let options = SaveOptions { force: true, elevated: true, unlock: args.get(1) == Some(&json!(true)), ..SaveOptions::default() };
            workbench.run_on_model(&args, cx, move |workbench, scheme, path, cx| workbench.save_model_with(scheme, path, SaveReason::Explicit, options, cx))
        });
        self.commands.register("workbench.files.action.saveModelAs", |workbench, args, _, cx| {
            workbench.run_on_model(&args, cx, |workbench, scheme, path, cx| workbench.save_as(scheme, path, SaveOptions { force: true, ..SaveOptions::default() }, cx))
        });
        self.commands.register("workbench.files.action.revertModel", |workbench, args, _, cx| {
            let Some((scheme, path)) = args.first().and_then(|uri| uri_parts(uri).ok()).map(|(scheme, path)| (scheme.to_string(), path)) else { return Outcome::done() };
            if let Err(error) = workbench.revert_text_file(&scheme, &path, cx) {
                workbench.notify_error(error);
            }
            Outcome::done()
        });
    }

    fn run_on_model(&mut self, args: &[Value], cx: &mut Context<Self>, run: impl FnOnce(&mut Self, String, PathBuf, &mut Context<Self>) -> oneshot::Receiver<bool>) -> Outcome {
        let Some((scheme, path)) = args.first().and_then(|uri| uri_parts(uri).ok()).map(|(scheme, path)| (scheme.to_string(), path)) else { return Outcome::done() };
        if self.editors.model(&scheme, &path).is_none() {
            return Outcome::done();
        }
        let saved = run(self, scheme, path, cx);
        when_saved(vec![saved], |_| Value::Null, cx)
    }

    /// `editorService.openEditor({ resource: undefined, options: { pinned: true }, languageId })`: a new untitled model.
    pub(super) fn open_untitled(&mut self, language: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let document = self.untitled_document(language);
        self.leave_locked_group("untitled", &document.path);
        self.editors.open(document, false);
        window.focus(&self.editor_focus, cx);
        self.editors_changed(cx);
    }

    /// multiEditorTabsControl.ts: a double click on the tabs container itself, which the tabs and the editor actions
    /// stop, opens an untitled editor pinned at the end of `group`, the group given explicitly, so also a locked one.
    pub(super) fn double_click_tabs_container(&mut self, group: u32, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.click_count != 2 {
            return;
        }
        cx.stop_propagation();
        self.activate_group(group);
        let document = self.untitled_document(None);
        self.editors.open(document, false);
        let index = self.editors.active_index().expect("the untitled editor just opened");
        self.editors.move_editor(index, self.editors.editors.len() - 1);
        window.focus(&self.editor_focus, cx);
        self.editors_changed(cx);
    }

    /// An empty untitled model with the first free `Untitled-N` name.
    fn untitled_document(&self, language: Option<String>) -> TextDocument {
        let path = (1..).map(|n| PathBuf::from(format!("Untitled-{n}"))).find(|path| self.editors.model("untitled", path).is_none()).expect("a free name");
        let language = self.untitled_language(language);
        TextDocument::untitled(&path, "", language.as_deref(), &self.languages, &self.settings.lock().unwrap())
    }

    /// untitledTextEditorService.ts `massageOptions` for a model without an associated file: `language`, else
    /// `files.defaultLanguage` (`${activeEditorLanguage}` the active editor's language); unknown ids are plain text.
    pub(super) fn untitled_language(&self, language: Option<String>) -> Option<String> {
        let configured = || self.settings.lock().unwrap().get_value(Some("files.defaultLanguage"), &Overrides::default()).and_then(|value| value.as_str().map(str::to_string));
        let language = language.or_else(configured).filter(|language| !language.is_empty());
        let language = match language.as_deref() {
            Some("${activeEditorLanguage}") => self.editors.active().map(|editor| editor.document().language_id.clone()),
            _ => language,
        };
        language.filter(|id| self.languages.is_registered(id))
    }

    /// Record the stat of the version the editor sees, separately from
    /// subsequent reads by the extension host or the conflict editor.
    pub(super) fn read_layout_text(&mut self, path: &Path) -> Result<String, String> {
        let mut settings = self.settings.lock().unwrap();
        let file = settings.layout_file(&path.to_string_lossy()).ok_or_else(|| crate::nls::localize_key(Some("vs/workbench/contrib/namedLayouts/browser/layoutSettingsFileSystemProvider#layoutSettingsNotFound"), "The layout does not exist.").into_owned())?;
        self.text_files.stats.insert((LAYOUT_SETTINGS_SCHEME.into(), path.to_path_buf()), file.stat());
        Ok(file.content.clone())
    }

    /// A model of a disk provider's resource (`on_disk`), its stat kept for the save conflict check.
    pub(super) fn read_document(&mut self, scheme: &str, path: &Path) -> std::io::Result<TextDocument> {
        let bytes = self.read_bytes(scheme, path)?;
        Ok(TextDocument::from_bytes(scheme, path, &bytes, None, &self.languages, &self.settings.lock().unwrap()))
    }

    /// The file's bytes, with its stat kept for the save conflict check: a file resolved without a tab needs it too.
    pub(super) fn read_bytes(&mut self, scheme: &str, path: &Path) -> std::io::Result<Vec<u8>> {
        let (stat, bytes) = read_with_stat(path)?;
        self.keep_stat(scheme, path, stat);
        Ok(bytes)
    }

    pub(super) fn keep_stat(&mut self, scheme: &str, path: &Path, stat: Option<Stat>) {
        if let Some(stat) = stat {
            self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
        }
    }

    /// A file editor's model as `TextFileEditor.setInput` resolves it: a file over `workbench.editorLargeFileConfirmation`
    /// (unless `unlimited`, Open Anyway), one that seems binary (unless `as_text`) or one that does not read is an
    /// empty model with its `OpenError`, which the editor placeholder shows.
    pub(super) fn read_file_editor_document(&mut self, scheme: &str, path: &Path, unlimited: bool, as_text: bool) -> TextDocument {
        let settings = self.settings.clone();
        let settings = settings.lock().unwrap();
        let empty = |error| TextDocument { open_error: Some(error), ..TextDocument::from_text(scheme, path, "", "utf8".into(), None, &self.languages, &settings) };
        let overrides = Overrides { resource: Some(path), ..Overrides::default() };
        let limit_mb = settings.get_value(Some("workbench.editorLargeFileConfirmation"), &overrides).and_then(|value| value.as_f64()).unwrap_or(1024.);
        if files::unc::check_unc_access(path).is_err() {
            return empty(OpenError::Failed);
        }
        if let Ok(metadata) = std::fs::metadata(path)
            && !unlimited
            && metadata.len() as f64 > limit_mb * 1024. * 1024.
        {
            return empty(OpenError::TooLarge(metadata.len()));
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return empty(OpenError::NotFound),
            Err(_) => return empty(OpenError::Failed),
        };
        if !as_text && encoding::detect(&bytes).seems_binary {
            return empty(OpenError::Binary(bytes.len() as u64));
        }
        if let Some(stat) = stat(path) {
            self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
        }
        let document = TextDocument::from_bytes(scheme, path, &bytes, None, &self.languages, &settings);
        match as_text {
            // binaryFileEditor.ts `setPreferredLanguageId(BINARY_TEXT_FILE_MODE)`.
            true => TextDocument::from_text(scheme, path, &encoding::decode(&bytes, &document.encoding), document.encoding, Some(BINARY_TEXT_FILE_MODE), &self.languages, &settings),
            false => document,
        }
    }

    /// `textFileService.save` of a model: an untitled one asks for a path (Save As), a read-only one is not saved, a
    /// clean one is written only with `force`; save participants run first unless skipped. The receiver answers
    /// whether the model was saved.
    pub(super) fn save_model_with(&mut self, scheme: String, path: PathBuf, reason: SaveReason, mut options: SaveOptions, cx: &mut Context<Self>) -> oneshot::Receiver<bool> {
        // textFileEditorModel.ts `doSave` serializes writes. A pending Save As alone may write its
        // staged revision, including when a timer or a notification's Retry predates the save.
        if options.save_as.is_none() && self.save_as_pending(&scheme, &path) {
            return saved_already(false);
        }
        // preferencesEditorInput.ts `SettingsEditor2Input` and the other preferences editors are not working
        // copies: their placeholder model has no file system provider, so a save (Ctrl+S, force) is a no-op
        // instead of an ENOPRO write to `vscode-settings:/settingseditor` (#850).
        if scheme == PREFERENCES_EDITOR_SCHEME {
            let (sender, receiver) = oneshot::channel();
            let _ = sender.send(true);
            return receiver;
        }
        if scheme == SEARCH_EDITOR_SCHEME {
            return self.save_search_editor(path, cx);
        }
        let guard = options.guard();
        if guard.as_ref().is_some_and(|origin| !origin.can_continue(self, cx)) {
            return saved_already(false);
        }
        if scheme == "untitled" && options.destination.is_none() {
            return self.save_untitled(path, options, cx);
        }
        if scheme == super::url_actions::TRUSTED_DOMAINS_SCHEME {
            return self.save_trusted_domains(&path, cx);
        }
        if scheme == super::webview_panels::WEBVIEW_PANEL_SCHEME {
            return self.save_custom_document(&path, cx);
        }
        let (sender, receiver) = oneshot::channel();
        let Some(model) = self.editors.model_mut(&scheme, &path) else {
            let _ = sender.send(false);
            return receiver;
        };
        // An editor placeholder has no text model upstream, so `save` finds nothing to write: its empty document is not
        // the file's text.
        if model.document().open_error.is_some() {
            if let Some(save) = &options.save_as { save.cancel(self, cx); }
            let _ = sender.send(false);
            return receiver;
        }
        if !options.force && !model.is_dirty() {
            let _ = sender.send(true);
            return receiver;
        }
        // A replaced Save As destination requires Overwrite or Revert. A
        // normal Save, even with overwriteFileOnDisk, must offer that choice.
        if self.text_files.has_save_as_conflict(model) && !(reason == SaveReason::Explicit && options.ignore_modified_since) {
            if reason == SaveReason::Explicit {
                self.show_save_error(&scheme, &path, SaveError::ModifiedSince);
                cx.notify();
            }
            let _ = sender.send(false);
            return receiver;
        }
        // textFileEditorModel.ts `doSave`: the edits so far undo as one step back to the saved text.
        model.push_undo_stop();
        if self.readonly(&scheme, &path).is_some() {
            if let Some(save) = &options.save_as { save.cancel(self, cx); }
            let _ = sender.send(false);
            return receiver;
        }
        if !options.skip_participants && !options.skip_code_actions
            && let Some(actions) = self.code_actions_on_save(&scheme, &path, reason, guard.clone(), cx)
        {
            if on_disk(&scheme) && options.pending.is_none() { options.pending = Some(self.track_file_save(&path)); }
            return self.save_after_code_actions(scheme, path, reason, options, actions, cx);
        }
        if !options.skip_participants {
            if let Some(format) = self.format_on_save(&scheme, &path, reason, guard.clone(), cx) {
                if on_disk(&scheme) && options.pending.is_none() { options.pending = Some(self.track_file_save(&path)); }
                return self.save_after_format(scheme, path, reason, options, format, cx);
            }
            self.run_save_participants(&scheme, &path, reason, SavePhase::All, cx);
            if let Some(origin) = guard { origin.changed(self); }
        }
        if let Some(destination) = &options.destination {
            return saved_already(self.write_closing_draft(&path, destination, &options, cx));
        }
        let editor = self.editors.model(&scheme, &path).expect("participants keep the model");
        let version = editor.alternative_version_id();
        let bytes = editor.saved_bytes();
        if scheme == "file" && options.elevated && options.save_as.is_none() {
            let pending = options.pending.clone().unwrap_or_else(|| self.track_file_save(&path));
            let write = cx.background_executor().spawn({
                let path = path.clone();
                async move { write_elevated(&path, &bytes, options.unlock) }
            });
            cx.spawn(async move |workbench, cx| {
                let written = write.await;
                drop(pending);
                let saved = workbench.update(cx, |workbench, cx| {
                    if let Some(stat) = written.is_ok().then(|| stat(&path)).flatten() {
                        workbench.text_files.stats.insert((scheme.clone(), path.clone()), stat);
                    }
                    let saved = workbench.finish_file_save(&scheme, &path, version, written, &options, cx);
                    workbench.save_signal(saved, reason);
                    saved
                });
                let _ = sender.send(saved.unwrap_or(false));
            })
            .detach();
            return receiver;
        }
        if on_disk(&scheme) || scheme == LAYOUT_SETTINGS_SCHEME {
            let language_id = editor.document().language_id.clone();
            let written = self.write_text_file(&scheme, &path, &language_id, &bytes, &options);
            let saved = self.finish_file_save(&scheme, &path, version, written, &options, cx);
            if saved && scheme == LAYOUT_SETTINGS_SCHEME {
                let before = self.model_creation_options();
                let change = self.settings.lock().unwrap().reload_layout_settings();
                if !change.is_empty() {
                    self.configuration_changed(&change, before, cx);
                }
            }
            self.save_signal(saved, reason);
            let _ = sender.send(saved);
            return receiver;
        }
        let write = self.host.run_files(FileJob::Write(resource(&editor.document().uri()), bytes));
        cx.spawn(async move |workbench, cx| {
            let written = match write.await {
                Ok(result) => result.map(drop).map_err(|error| SaveError::Other(error.to_string())),
                Err(_) => Err(SaveError::Other("Canceled".to_string())),
            };
            let saved = workbench.update(cx, |workbench, cx| {
                let saved = workbench.finish_save(&scheme, &path, version, written, cx);
                workbench.save_signal(saved, reason);
                saved
            });
            let _ = sender.send(saved.unwrap_or(false));
        })
        .detach();
        receiver
    }

    /// fileService.ts `validateWriteFile` with the model's last stat as `mtime` and `etag`, then the write: a file
    /// changed on disk since (newer, and of another size) fails with `FILE_MODIFIED_SINCE` unless
    /// `files.saveConflictResolution` is `overwriteFileOnDisk`.
    fn write_text_file(&mut self, scheme: &str, path: &Path, language_id: &str, bytes: &[u8], options: &SaveOptions) -> Result<(), SaveError> {
        let overrides = Overrides { resource: Some(path), override_identifier: Some(language_id) };
        let resolution = self.settings.lock().unwrap().get_value(Some("files.saveConflictResolution"), &overrides);
        let prevent_conflicts = resolution != Some(json!("overwriteFileOnDisk"));
        let current = if scheme == LAYOUT_SETTINGS_SCHEME {
            self.settings.lock().unwrap().layout_file(&path.to_string_lossy()).map(|file| file.stat())
        } else {
            stat(path)
        };
        if let (true, false, Some(&(mtime, size)), Some((disk_mtime, disk_size))) = (prevent_conflicts, options.ignore_modified_since, self.text_files.stats.get(&(scheme.to_string(), path.to_path_buf())), current)
            && ((mtime, size) == MISSING_TARGET || (mtime < disk_mtime && size != disk_size))
        {
            return Err(SaveError::ModifiedSince);
        }
        if scheme == LAYOUT_SETTINGS_SCHEME {
            let mut settings = self.settings.lock().unwrap();
            let resource = path.to_string_lossy();
            settings.write_layout_file(&resource, &String::from_utf8_lossy(bytes)).map_err(SaveError::Other)?;
            if let Some(file) = settings.layout_file(&resource) {
                self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), file.stat());
            }
            return Ok(());
        }
        files::unc::check_unc_access(path).map_err(|error| SaveError::Other(files::unc::provider_message(&error)))?;
        let guarded = options.save_as.as_ref().map(|save| save.destination.as_deref())
            .or_else(|| options.destination.as_ref().map(|destination| destination.file.as_ref()));
        let source = options.save_as.as_ref().filter(|save| on_disk(&save.scheme)).map(|save| save.path.as_path());
        if options.unlock && !matches!(guarded, Some(None)) {
            // diskFileSystemProvider.ts `open` with `unlock`: the owner's write bit, errors logged only.
            if let Some(Some(destination)) = guarded {
                destination.validate(&destination.file, path, source)?;
            }
            if let Err(error) = unlock(path, guarded.flatten()) {
                eprintln!("unlocking {}: {error}", path.display());
            }
        }
        let user_data = scheme == files::user_data::SCHEME
            && FileUserDataProvider::new(self.settings.lock().unwrap().user_home()).enforce_atomic_write_file(&resource(&crate::editor::uri_value(scheme, path)));
        let written = match guarded {
            Some(Some(destination)) => {
                // Open without truncation. Check the same handle that will write,
                // even if the name was replaced by a link while awaiting a provider.
                let mut file = match files::disk::open_regular(path, true) {
                    Ok(file) => file,
                    Err(error) => {
                        // Never offer Unlock or Retry for a replacement file.
                        destination.validate(&destination.file, path, source)?;
                        return Err(write_error(path, error, options.unlock));
                    }
                };
                destination.validate(&file, path, source)?;
                file.set_len(0).and_then(|()| file.write_all(bytes))
            }
            Some(None) => {
                let mut file = std::fs::File::create_new(path).map_err(|error| {
                    if error.kind() == ErrorKind::AlreadyExists || std::fs::symlink_metadata(path).is_ok() {
                        SaveError::ModifiedSince
                    } else {
                        write_error(path, error, options.unlock)
                    }
                })?;
                file.write_all(bytes)
            }
            None if user_data => config::service::write_user_data_file(path, bytes),
            None => std::fs::write(path, bytes),
        };
        written.map_err(|error| write_error(path, error, options.unlock))?;
        if let Some(stat) = stat(path) {
            self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
        }
        Ok(())
    }

    fn finish_file_save(&mut self, scheme: &str, path: &Path, version: u32, written: Result<(), SaveError>, options: &SaveOptions, cx: &mut Context<Self>) -> bool {
        if let Some(save) = &options.save_as && (save.staged || matches!(&written, Err(SaveError::ModifiedSince))) && let Err(error) = written {
            if matches!(error, SaveError::ModifiedSince) {
                self.text_files.save_as_conflicts.insert(path.to_owned(), save.file.clone());
            }
            // A host reference can keep the restored destination alive. Retry or Overwrite
            // would then write its old text instead of the source of this Save As.
            save.cancel(self, cx);
            self.show_save_as_error(path, error);
            return false;
        }
        if scheme == "file" && options.ignore_modified_since && written.is_ok() {
            self.text_files.save_as_conflicts.remove(path);
        }
        self.finish_save(scheme, path, version, written, cx)
            && options.save_as.as_ref().is_none_or(|save| self.finish_save_as(save, cx))
    }

    /// The model is clean up to the version that was written, and the host hears it was saved; a failed save shows
    /// the save error message.
    pub(super) fn finish_save(&mut self, scheme: &str, path: &Path, version: u32, written: Result<(), SaveError>, cx: &mut Context<Self>) -> bool {
        let uri = uri_string(scheme, path);
        if let Err(error) = written {
            self.show_save_error(scheme, path, error);
            cx.notify();
            return false;
        }
        self.close_save_error(&uri, cx);
        self.text_files.orphaned.remove(path);
        // An editor closed while its model was written has nothing left to mark.
        let Some(model) = self.editors.model_mut(scheme, path) else { return true };
        let was_dirty = model.is_dirty();
        model.mark_saved_at(version);
        let became_clean = was_dirty && !model.is_dirty();
        let model = self.editors.model(scheme, path).expect("found above");
        self.host.send_saved(&self.editors, model, became_clean);
        // storedFileWorkingCopy.ts saves only a dirty model, and only those saves reach the history tracker.
        if on_disk(scheme) && was_dirty {
            self.add_local_history_entry(scheme, path, cx);
        }
        cx.notify();
        true
    }

    /// textFileSaveErrorHandler.ts `onSaveError`: one message per model, with the actions that resolve it.
    fn show_save_error(&mut self, scheme: &str, path: &Path, error: SaveError) {
        let uri = uri_string(scheme, path);
        let uri_value = match self.editors.model(scheme, path) {
            Some(model) => model.document().uri(),
            None => json!({ "$mid": 1, "scheme": scheme, "authority": "", "path": path, "query": "", "fragment": "" }),
        };
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        let action = |id: &str, label: String| Action { id: id.into(), label, run: Run::Command(id.into(), vec![uri_value.clone()]) };
        let notification = match error {
            // A save from the opened conflict editor shows its help again (`activeConflictResolutionResource`).
            SaveError::ModifiedSince if self.active_conflict_resolution_path().is_some_and(|conflict| conflict == path) => {
                return self.show_conflict_editor_help(&uri, true);
            }
            SaveError::ModifiedSince => {
                let message = crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#staleSaveError", "Failed to save '{0}': The content of the file is newer. Please compare your version with the file contents or overwrite the content of the file with your changes.", &[&name]);
                let mut notification = Notification::new(Severity::Error, message);
                notification.primary = vec![action("workbench.files.action.resolveConflict", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#compareChanges"), "Compare").into_owned()), action("workbench.files.action.saveIgnoreModifiedSince", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#overwrite"), "Overwrite").into_owned())];
                let configure = Run::Command("workbench.action.openSettings".into(), vec![json!("files.saveConflictResolution")]);
                notification.secondary = vec![Action { id: "workbench.files.action.configureSaveConflict".into(), label: crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#configure"), "Configure").into_owned(), run: configure }];
                notification
            }
            error => {
                let elevated = |label: String, unlock: bool| Action {
                    id: "workbench.files.action.saveModelElevated".into(),
                    label,
                    run: Run::Command("workbench.files.action.saveModelElevated".into(), vec![uri_value.clone(), json!(unlock)]),
                };
                let (message, first) = match error {
                    SaveError::WriteLocked { tried_unlock: true } => {
                        (crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#readonlySaveErrorSudo", "Failed to save '{0}': File is read-only. Select 'Overwrite as Sudo' to retry as superuser.", &[&name]), elevated(crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#overwriteElevatedSudo"), "Overwrite as Sudo...").into_owned(), true))
                    }
                    SaveError::WriteLocked { tried_unlock: false } => {
                        (crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#readonlySaveError", "Failed to save '{0}': File is read-only. Select 'Overwrite' to attempt to make it writeable.", &[&name]), action("workbench.files.action.unlock", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#overwrite"), "Overwrite").into_owned()))
                    }
                    SaveError::PermissionDenied => {
                        (crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#permissionDeniedSaveErrorSudo", "Failed to save '{0}': Insufficient permissions. Select 'Retry as Sudo' to retry as superuser.", &[&name]), elevated(crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#saveElevatedSudo"), "Retry as Sudo...").into_owned(), false))
                    }
                    SaveError::Other(message) => (crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#genericSaveError", "Failed to save '{0}': {1}", &[&name, &message]), action("workbench.files.action.saveModel", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#retry"), "Retry").into_owned())),
                    SaveError::ModifiedSince => unreachable!("matched above"),
                };
                let mut notification = Notification::new(Severity::Error, message);
                notification.primary = vec![first, action("workbench.files.action.saveModelAs", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/fileConstants#saveAs"), "Save As...").into_owned()), action("workbench.files.action.revertModel", crate::nls::localize_key(Some("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#revert"), "Revert").into_owned())];
                notification
            }
        };
        self.notify_save_error(uri, notification);
    }

    /// There is no destination model holding the failed revision to retry.
    fn show_save_as_error(&mut self, path: &Path, error: SaveError) {
        let message = crate::nls::localize_args("rscode/workbench/textFiles#saveAsFailed", "Could not save '{0}'. {1} Use Save As to try again.", &[&path.to_string_lossy(), &error.destination_message()]);
        self.notify_save_error(uri_string("file", path), Notification::new(Severity::Error, message));
    }

    /// `id: hash(model.resource)`: a new error replaces the model's last message (#121539).
    fn notify_save_error(&mut self, uri: String, mut notification: Notification) {
        notification.id = Some(uri.clone());
        if let Some(key) = self.notify(notification) {
            self.text_files.save_errors.insert(uri, key);
        }
    }

    /// `onFileSavedOrReverted`: the model's save error message closes.
    fn close_save_error(&mut self, uri: &str, cx: &mut Context<Self>) {
        let Some(key) = self.text_files.save_errors.remove(uri) else { return };
        self.in_window(cx, move |workbench, window, cx| workbench.close_notification(key, window, cx));
    }

    /// Runs `run` with the workbench's window, for work a caller without one must do there.
    pub(super) fn in_window(&self, cx: &mut Context<Self>, run: impl FnOnce(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) {
        cx.spawn(async move |_, cx| {
            let window = cx.update(|cx| cx.windows().into_iter().find_map(|window| window.downcast::<Workbench>()));
            if let Some(window) = window {
                let _ = window.update(cx, |workbench, window, cx| run(workbench, window, cx));
            }
        })
        .detach();
    }

    /// `textFileService.save` of an untitled model: to its associated file, else to the path picked in the save dialog.
    fn save_untitled(&mut self, path: PathBuf, options: SaveOptions, cx: &mut Context<Self>) -> oneshot::Receiver<bool> {
        let associated_file = self.editors.model("untitled", &path).expect("saving an open model").text_model().associated_file;
        match associated_file {
            true => self.save_as_to("untitled".into(), path.clone(), path, options, cx),
            false => self.save_as("untitled".into(), path, options, cx),
        }
    }

    /// `saveAs` without a target: the save dialog at `suggestSavePath`, then the save to the picked path.
    pub(super) fn save_as(&mut self, scheme: String, path: PathBuf, options: SaveOptions, cx: &mut Context<Self>) -> oneshot::Receiver<bool> {
        if self.save_as_pending(&scheme, &path) { return saved_already(false) }
        if scheme == super::webview_panels::WEBVIEW_PANEL_SCHEME {
            return self.save_custom_document_as(&path, cx);
        }
        // shortcut: Save As of an editor placeholder does nothing, upgrade by copying the file as `doSaveAs` does.
        if self.editors.model(&scheme, &path).is_some_and(|model| model.document().open_error.is_some()) {
            return saved_already(false);
        }
        let (sender, receiver) = oneshot::channel();
        let draft = self.draft(&scheme, &path);
        let suggested = self.suggest_save_path(&scheme, &path);
        let picked = self.pick_file_to_save(suggested, cx);
        cx.spawn(async move |workbench, cx| {
            let Ok(Some(target)) = picked.await else {
                let _ = sender.send(false);
                return;
            };
            let saved = workbench.update(cx, |workbench, cx| match same_draft(&draft, &workbench.draft(&scheme, &path)) {
                true => workbench.save_as_to(scheme, path, target, options, cx),
                false => saved_already(false),
            });
            let saved = match saved {
                Ok(saved) => saved.await.unwrap_or(false),
                Err(_) => false,
            };
            let _ = sender.send(saved);
        })
        .detach();
        receiver
    }

    /// The model of an untitled editor. Its name is free once it is saved, so a dialog that is still open for it could
    /// find a new draft there, or the emptied one in another group.
    fn draft(&self, scheme: &str, path: &Path) -> Option<Draft> {
        let model = Rc::downgrade(&self.editors.model(scheme, path).filter(|_| scheme == "untitled")?.model);
        let reverts = self.text_files.reverted_drafts.iter().filter(|reverted| Weak::ptr_eq(reverted, &model)).count();
        Some((model, reverts))
    }

    /// `saveAs(source, target)`: a read-only target asks to save anyway, an untitled model's associated file that
    /// exists asks to be replaced (#67946); the source's own file saves in place.
    fn save_as_to(&mut self, scheme: String, path: PathBuf, target: PathBuf, options: SaveOptions, cx: &mut Context<Self>) -> oneshot::Receiver<bool> {
        if on_disk(&scheme) && path == target {
            return self.save_model_with(scheme, path, SaveReason::Explicit, SaveOptions { force: true, ..options }, cx);
        }
        let close_to = if options.close.is_some() {
            let Some(destination) = self.close_destination(&target) else {
                self.close_destination_unavailable(&target);
                return saved_already(false);
            };
            Some(Rc::new(destination))
        } else {
            None
        };
        let draft = self.draft(&scheme, &path);
        let readonly = self.readonly("file", &target).is_some();
        let associated = scheme == "untitled" && self.editors.model(&scheme, &path).is_some_and(|model| model.text_model().associated_file);
        let replace = associated && target == path && close_to.as_ref().map_or_else(|| target.exists(), |destination| destination.file.is_some());
        let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let folder = target.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned();
        let (sender, receiver) = oneshot::channel();
        let skip_dialogs = self.skip_dialogs;
        let this = cx.entity().downgrade();
        self.in_window(cx, move |_, window, cx| {
            let readonly_message = (readonly && !skip_dialogs).then(|| (crate::nls::localize_args("vs/workbench/services/textfile/browser/textFileService#confirmMakeWriteable", "'{0}' is marked as read-only. Do you want to save anyway?", &[&name]), crate::nls::localize_key(Some("vs/workbench/services/textfile/browser/textFileService#confirmMakeWriteableDetail"), "Paths can be configured as read-only via settings.").into_owned(), crate::nls::localize_key(Some("vs/workbench/services/textfile/browser/textFileService#makeWriteableButtonLabel"), "&&Save Anyway")));
            let replace_message = (replace && !skip_dialogs).then(|| {
                let detail = crate::nls::localize_args("vs/workbench/services/textfile/browser/textFileService#overwriteIrreversible", "A file or folder with the name '{0}' already exists in the folder '{1}'. Replacing it will overwrite its current contents.", &[&name, &folder]);
                (crate::nls::localize_args("vs/workbench/services/textfile/browser/textFileService#confirmOverwrite", "'{0}' already exists. Do you want to replace it?", &[&name]), detail, crate::nls::localize_key(Some("vs/workbench/services/textfile/browser/textFileService#replaceButtonLabel"), "&&Replace"))
            });
            window
                .spawn(cx, async move |cx| {
                    // textFileService.ts `saveAs`: `confirmMakeWriteable` is answered before `confirmOverwrite` asks.
                    for (message, detail, primary) in [readonly_message, replace_message].into_iter().flatten() {
                        let answer = cx.update(|window, cx| crate::dialog::show_message_box(window, crate::dialog::InTests::Confirm, PromptLevel::Warning, &message, Some(&detail), &[&primary, &crate::nls::localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx));
                        let confirmed = match answer {
                            Ok(answer) => matches!(answer.await, Ok((0, _))),
                            Err(_) => false,
                        };
                        if !confirmed {
                            let _ = sender.send(false);
                            return;
                        }
                    }
                    let saved = this.update(cx, |workbench, cx| {
                        if let Some(destination) = &close_to
                            && workbench.close_destination(&target).as_ref() != Some(destination.as_ref())
                        {
                            workbench.close_destination_unavailable(&target);
                            return saved_already(false);
                        }
                        if options.close.as_ref().is_some_and(|origin| !origin.is_current(workbench)) || !same_draft(&draft, &workbench.draft(&scheme, &path)) {
                            return saved_already(false);
                        }
                        if readonly {
                            workbench.readonly_overrides.insert(("file".into(), target.clone()), false);
                        }
                        if close_to.is_some() {
                            return workbench.save_model_with(scheme, path, SaveReason::Explicit, SaveOptions { destination: close_to, ..options }, cx);
                        }
                        workbench.do_save_as(&scheme, &path, target, options, cx)
                    });
                    let saved = match saved {
                        Ok(saved) => saved.await.unwrap_or(false),
                        Err(_) => false,
                    };
                    let _ = sender.send(saved);
                })
                .detach();
        });
        receiver
    }

    pub(super) fn reserve_draft_close(&mut self, origin: &Rc<CloseOrigin>) -> bool {
        self.text_files.closing_drafts.retain(|save| save.strong_count() > 0);
        if self.text_files.closing_drafts.iter().filter_map(Weak::upgrade).any(|save| save.path == origin.path && save.is_current(self)) {
            self.notify_error(crate::nls::localize_args("rscode/workbench/textFiles#draftSaving", "This draft is already being saved.", &[]));
            return false;
        }
        self.text_files.closing_drafts.push(Rc::downgrade(origin));
        true
    }

    pub(super) fn track_file_save(&mut self, path: &Path) -> Rc<PathBuf> {
        self.text_files.pending_files.retain(|save| save.strong_count() > 0);
        let save = Rc::new(path.to_path_buf());
        self.text_files.pending_files.push(Rc::downgrade(&save));
        save
    }

    /// Only the destination is reserved. Other working copies retain their own auto save schedule.
    pub(super) fn save_as_pending(&self, scheme: &str, path: &Path) -> bool {
        scheme == "file" && self.text_files.saving_as.iter().filter_map(Weak::upgrade).any(|save| save.target == path)
    }

    fn close_destination(&self, path: &Path) -> Option<CloseDestination> {
        files::unc::check_unc_access(path).ok()?;
        let real = OnceCell::new();
        let target_identity = OnceCell::new();
        let uri = crate::uri::Uri::file(&path.to_string_lossy());
        let same_uri = |other: &Path| other == path || uri.is_equal_biased_ignore_path_case(&crate::uri::Uri::file(&other.to_string_lossy()));
        let same_disk = |other: &Path| real.get_or_init(|| save_disk_path(path)).as_ref().is_some_and(|path| {
            if unc_save_path(other) && !unc_save_path(path) { return false }
            let Some(other) = save_disk_path(other) else { return false };
            other == *path || target_identity.get_or_init(|| hard_link_id(path)).as_ref()
                .is_some_and(|id| hard_link_id(&other).as_ref() == Some(id))
        });
        let mut compared = HashSet::new();
        let occupied = self.editors.all_editors().any(|editor| {
            let doc = editor.document();
            on_disk(&doc.scheme) && (same_uri(&doc.path)
                || (editor.is_dirty() || doc.scheme != "file") && compared.insert(Rc::as_ptr(&editor.model)) && same_disk(&doc.path))
        });
        let saving = self.text_files.pending_files.iter().filter_map(Weak::upgrade).any(|other| same_uri(&other) || same_disk(&other));
        if occupied || saving {
            return None;
        }
        Some(CloseDestination { path: path.to_owned(), actual: real.into_inner().unwrap_or_else(|| save_disk_path(path)), file: SaveDestination::capture(path, false).ok()? })
    }

    /// Write the prepared draft without putting its text in a live destination model.
    fn write_closing_draft(&mut self, path: &Path, destination: &CloseDestination, options: &SaveOptions, cx: &mut Context<Self>) -> bool {
        if options.close.as_ref().is_none_or(|origin| !origin.is_current(self)) {
            return false;
        }
        let Some(editor) = self.editors.model("untitled", path) else { return false };
        let (bytes, language) = (editor.saved_bytes(), editor.document().language_id.clone());
        let target = &destination.path;
        if self.readonly("file", target).is_some() || self.close_destination(target).as_ref() != Some(destination) {
            self.close_destination_unavailable(target);
            return false;
        }
        let saved = match self.write_text_file("file", target, &language, &bytes, options) {
            Ok(()) => self.finish_save("file", target, 0, Ok(()), cx),
            Err(error) => {
                let reason = error.destination_message();
                self.notify_error(crate::nls::localize_args("rscode/workbench/textFiles#couldNotSave", "Could not save '{0}'. {1}", &[&target.to_string_lossy(), &reason]));
                false
            }
        };
        self.save_signal(saved, SaveReason::Explicit);
        saved
    }

    fn close_destination_unavailable(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        self.notify_error(crate::nls::localize_args("rscode/workbench/textFiles#destinationUnavailable", "Cannot safely save '{0}' while closing. The destination is open, read-only, or has changed. Try Save As or choose a different destination.", &[&name]));
    }

    /// `doSaveAsTextFile` and `editorService.saveAs`: the target's model takes the source's text, encoding, more
    /// specific language, indentation and EOL. After a successful write the target's editor takes the
    /// source editor's place with its cursors and scroll.
    pub(super) fn do_save_as(&mut self, scheme: &str, path: &Path, target: PathBuf, options: SaveOptions, cx: &mut Context<Self>) -> oneshot::Receiver<bool> {
        if self.save_as_pending(scheme, path) || self.save_as_pending("file", &target)
            || self.text_files.pending_files.iter().filter_map(Weak::upgrade).any(|other| other.as_path() == target)
        {
            return saved_already(false);
        }
        let Some(source) = self.editors.model(scheme, path) else { return saved_already(false) };
        let source_tab = options.source_tab.or_else(|| {
            if scheme == "untitled" { return None }
            let group = self.editors.side_group_owner(self.editors.id).unwrap_or(self.editors.id);
            let (tabs, active) = self.editors.group_tabs(group);
            let tab = active.map(|index| &tabs[index]).filter(|tab| Rc::ptr_eq(&tab.model, &source.model))
                .or_else(|| tabs.iter().find(|tab| Rc::ptr_eq(&tab.model, &source.model)))?;
            Some((group, tab.model_id))
        });
        if let Some((group, tab)) = source_tab
            && self.close_tab_index(group, tab).is_none_or(|index| !Rc::ptr_eq(&self.editors.group_tabs(group).0[index].model, &source.model))
        {
            return saved_already(false);
        }
        // Before the target takes the text: `save` writes no read-only model.
        if source.document().open_error.is_some() || self.readonly("file", &target).is_some() {
            return saved_already(false);
        }
        let existing = self.editors.model("file", &target);
        if let Some(model) = existing && self.text_files.has_save_as_conflict(model) {
            // Overwrite writes the destination model. It can hold an earlier
            // revision, or be empty, when the draft is a different working copy.
            if Rc::ptr_eq(&source.model, &model.model) {
                self.show_save_error("file", &target, SaveError::ModifiedSince);
            } else {
                self.show_save_as_error(&target, SaveError::ModifiedSince);
            }
            cx.notify();
            return saved_already(false);
        }
        let text = source.document().lines.join(source.document().eol);
        let (encoding, language, indentation, eol) = (source.document().encoding.clone(), source.document().language_id.clone(), source.document().indentation, source.document().eol);
        let (source, version) = (Rc::downgrade(&source.model), source.text_model().version_id);
        let draft = self.draft(scheme, path);
        let staged = existing.is_none();
        let destination = match SaveDestination::capture(&target, staged) {
            Ok(file) => file,
            Err(error) => {
                self.show_save_as_error(&target, SaveError::Other(error.to_string()));
                cx.notify();
                return saved_already(false);
            }
        };
        if staged {
            let document = match &destination {
                Some(selected) => {
                    let mut bytes = Vec::new();
                    (&selected.file).read_to_end(&mut bytes).map(|_| {
                        self.keep_stat("file", &target, Some((selected.revision.modified, selected.revision.size)));
                        TextDocument::from_bytes("file", &target, &bytes, None, &self.languages, &self.settings.lock().unwrap())
                    })
                }
                None => {
                    // A file that appears while the save participants run is a conflict.
                    self.text_files.stats.insert(("file".into(), target.clone()), MISSING_TARGET);
                    Ok(TextDocument::from_text("file", &target, "", encoding.clone(), None, &self.languages, &self.settings.lock().unwrap()))
                }
            };
            match document {
                Ok(document) => drop(self.editors.open_model(document)),
                Err(error) => {
                    self.show_save_as_error(&target, SaveError::Other(error.to_string()));
                    cx.notify();
                    return saved_already(false);
                }
            }
            self.editors_changed(cx);
        } else if self.editors.all_editors().any(|editor| editor.document().is("file", &target) && editor.document().open_error.is_some()) {
            // `doSaveAsTextFile` takes the text model another group has.
            // shortcut: a binary or too large target open as a placeholder is refused, upgrade by replacing it so that a
            // failed save keeps its bytes (upstream deletes it first).
            if !self.editors.resolve_placeholder_from_open("file", &target) {
                let error = self.editors.model("file", &target).and_then(|model| model.document().open_error.clone()).expect("a placeholder");
                if error != OpenError::NotFound {
                    let name = target.file_name().unwrap_or(target.as_os_str()).to_string_lossy();
                    self.notify_error(crate::nls::localize_args("vs/workbench/contrib/files/browser/editors/textFileSaveErrorHandler#genericSaveError", "Failed to save '{0}': {1}", &[&name, &super::editor_placeholder::label(&error)]));
                    cx.notify();
                    return saved_already(false);
                }
                let document = TextDocument::from_text("file", &target, "", encoding.clone(), None, &self.languages, &self.settings.lock().unwrap());
                self.editors.resolve_placeholder(document);
                // No file has this stat: one that is there by the write, or by a retry of it, is a conflict.
                self.text_files.stats.insert(("file".into(), target.clone()), MISSING_TARGET);
            }
            self.editors_changed(cx);
        }
        let target_model = self.editors.model("file", &target).expect("opened above");
        let Some(before) = SaveAsTarget::capture(target_model) else { return saved_already(false) };
        let save = Rc::new(SaveAs {
            scheme: scheme.to_owned(), path: path.to_owned(), source_tab, source, version, draft, target: target.clone(), destination: destination.map(Arc::new), staged,
            file: Rc::downgrade(&target_model.model), file_version: Cell::new(target_model.text_model().version_id),
            before, rejected: Cell::new(false),
        });
        let pending = Rc::downgrade(&save);
        save.before.undo_redo.borrow_mut().watch_staged_revision(&save.before.undo, move || {
            // A source edit still needs rollback. Only a newer destination
            // revision or a disposed destination makes restoration impossible.
            let Some(save) = pending.upgrade() else { return true };
            let Some(file) = save.file.upgrade() else { return true };
            file.try_borrow().is_ok_and(|model| model.version_id != save.file_version.get())
        });
        self.text_files.saving_as.retain(|pending| pending.strong_count() > 0);
        self.text_files.saving_as.push(Rc::downgrade(&save));
        self.update_model("file", &target, &text, false, cx);
        let target_model = self.editors.model_mut("file", &target).expect("opened above");
        save.file_version.set(target_model.text_model().version_id);
        target_model.document_mut().encoding = encoding;
        target_model.document_mut().eol = eol;
        target_model.set_indentation(indentation);
        let target_language = target_model.document().language_id.clone();
        if language != PLAINTEXT && target_language == PLAINTEXT {
            self.set_model_language("file", &target, &language, cx);
        }
        // Return the write's receiver even if a formatter or source action has yet to reply.
        self.save_model_with("file".into(), target, SaveReason::Explicit, SaveOptions { force: true, save_as: Some(save), ..options }, cx)
    }

    /// Finish in the same update as the successful write, before resolving the Save As receiver.
    fn finish_save_as(&mut self, save: &SaveAs, cx: &mut Context<Self>) -> bool {
        if !save.is_current(self) { return false }
        let (scheme, path) = (save.scheme.as_str(), save.path.as_path());
        let Some(file) = self.editors.model("file", &save.target).filter(|file| !file.is_dirty()) else { return false };
        if scheme == "untitled" {
            let saved = file.model.clone();
            self.replace_saved_draft(path, &saved);
            if self.editors.model(scheme, path).is_some() {
                self.revert_untitled(path, cx);
                // A draft can still be the original side of an unrelated diff.
                let _ = self.editors.release_models_except(std::time::Instant::now(), |model| !model.document().is(scheme, path));
            }
        } else {
            let saved = file.model.clone();
            save.sync_source_views(self);
            let view = save.source_index(self).map(|(group, index)| {
                let source = &self.editors.group_tabs(group).0[index];
                let viewport = self.editors.group(group).map_or(self.editors.viewport, |group| group.viewport);
                let secondary = self.editors.identical_secondary(source).map(|editor| editor.view_state(viewport));
                let focused = self.editors.side_by_sides.get(&source.model_id) == Some(&self.editors.id);
                (group, index, source.view_state(viewport), secondary, focused)
            });
            if let Err(error) = self.revert_text_file(scheme, path, cx) {
                eprintln!("reverting {}: {error}", path.display());
            }
            if let Some((group, index, primary, secondary, focused)) = view {
                if focused { self.leave_side_group(); }
                self.with_group(group, |w| {
                    if let Some(secondary) = secondary {
                        w.replace_saved_pair(index, &saved, &primary, &secondary);
                    } else {
                        w.replace_editor_with_model(index, &saved);
                        let viewport = w.editors.viewport;
                        w.editors.active_mut().expect("just shown").restore_view_state(&primary, viewport);
                    }
                    w.editors.models.retain(|model| !Rc::ptr_eq(&model.model, &saved));
                });
                if focused && let Some(side) = self.editors.side_group() { self.activate_group(side); }
            }
        }
        self.editors_changed(cx);
        true
    }

    /// sideBySideEditorInput.ts `saveResultToEditor` and editorService.ts `save`: the saved primary
    /// replaces every input for the draft. Identical sides stay side by side, other inputs share a
    /// pinned file tab per group. Keep the draft registered until the last replacement.
    fn replace_saved_draft(&mut self, path: &Path, saved: &SharedModel) {
        let mut shown = false;
        for group in self.editors.group_ids_mru() {
            let (tabs, active) = self.editors.group_tabs(group);
            let (pairs, sources): (Vec<_>, Vec<_>) = (0..tabs.len())
                .filter(|&index| self.group_working_copy(group, index).document().is("untitled", path))
                .partition(|&index| self.editors.diffs.get(&tabs[index].model_id).is_some_and(|diff| diff.original == diff.modified));
            if sources.is_empty() && pairs.is_empty() { continue }
            let existing = tabs.iter().position(|tab| Rc::ptr_eq(&tab.model, saved) && !self.editors.side_by_sides.contains_key(&tab.model_id));
            // Replacing a side-by-side input also removes its secondary group.
            if sources.iter().any(|&index| self.editors.side_by_sides.get(&tabs[index].model_id) == Some(&self.editors.id)) {
                self.leave_side_group();
            }
            self.with_group(group, |w| {
                for index in pairs {
                    w.replace_identical_draft_diff(index, saved);
                }
                let Some(&first) = sources.first() else { return };
                let source = active.filter(|index| sources.contains(index)).unwrap_or(first);
                let destination = existing.unwrap_or(source);
                if existing.is_none() || active == Some(source) {
                    let tab = &w.editors.editors[source];
                    let view_id = w.editors.diffs.get(&tab.model_id).and_then(|diff| diff.modified_editor.as_ref())
                        .unwrap_or_else(|| w.group_working_copy(group, source)).model_id;
                    let viewport = w.editors.viewport;
                    let state = w.editors.code_editor_mut(view_id).map(|editor| {
                        editor.sync_with_model();
                        editor.view_state(viewport)
                    });
                    match existing {
                        Some(index) => w.editors.activate(index),
                        None => w.editors.replace_model(source, saved.clone()),
                    }
                    if let Some(state) = state {
                        let editor = &mut w.editors.editors[destination];
                        editor.sync_with_model();
                        editor.restore_view_state(&state, viewport);
                    }
                }
                w.editors.pin(destination);
                for index in sources.into_iter().rev() {
                    if index != destination { w.editors.close(index); }
                }
            });
            shown = true;
        }
        if shown {
            self.editors.models.retain(|model| !Rc::ptr_eq(&model.model, saved));
        }
    }

    /// A diff of a draft with itself becomes two independent code editors of the saved file.
    fn replace_identical_draft_diff(&mut self, index: usize, saved: &SharedModel) {
        let viewport = self.editors.viewport;
        let state = |editor: &mut OpenEditor| {
            editor.sync_with_model();
            editor.view_state(viewport)
        };
        let id = self.editors.editors[index].model_id;
        let diff = self.editors.diffs.get_mut(&id).expect("an identical draft diff");
        let primary = diff.modified_editor.as_mut().map(state).unwrap_or_default();
        let secondary = diff.original_editor.as_mut().map(state).unwrap_or_default();
        self.replace_saved_pair(index, saved, &primary, &secondary);
    }

    /// sideBySideEditorInput.ts `saveResultToEditor` preserves identical sides on subsequent saves too.
    fn replace_saved_pair(&mut self, index: usize, saved: &SharedModel, primary: &Value, secondary: &Value) {
        self.editors.replace_model(index, saved.clone());
        self.editors.pin(index);
        let entry = &mut self.editors.editors[index];
        entry.restore_view_state(primary, self.editors.viewport);
        let id = entry.model_id;
        self.editors.attach_secondary_editor(id, saved.clone(), secondary, true);
    }

    /// editorGroupView.ts `replaceEditors`: reuse an open file or replace the source in place.
    /// Inserting a new tab first could move the source and leave an unrelated editor at `index`.
    fn replace_editor_with_model(&mut self, index: usize, saved: &SharedModel) {
        let pinned_target = self.editors.editors.iter().position(|editor| {
            Rc::ptr_eq(&editor.model, saved) && self.editors.identical_secondary(editor).is_none()
        });
        match pinned_target {
            Some(open) => {
                self.editors.activate(open);
                self.editors.pin(open);
                self.editors.close(index);
            }
            None => {
                self.editors.activate(index);
                self.editors.replace_model(index, saved.clone());
                self.editors.pin(index);
            }
        }
    }

    /// `suggestSavePath`: an untitled model's associated file; else its name, with the language's extension when
    /// it has none of its own (`suggestFilename`), in the dialog's default folder; a file's own path.
    fn suggest_save_path(&self, scheme: &str, path: &Path) -> PathBuf {
        let Some(model) = self.editors.model(scheme, path) else { return path.to_path_buf() };
        if on_disk(scheme) || model.text_model().associated_file {
            return path.to_path_buf();
        }
        let mut name = crate::untitled::name(model, self.untitled_names_from_content());
        if name.contains('/') || name.starts_with('.') && name.chars().all(|char| char == '.') {
            name = model.document().name();
        }
        let language = &model.document().language_id;
        let name = match language != PLAINTEXT {
            true => self.languages.suggest_file_name(language, &name),
            false => name,
        };
        self.default_file_path().join(name)
    }

    /// textFileEditorModel.ts `onDidChangeFilesAssociation`: a file model without a picked language takes the one
    /// its name and first line give now.
    pub(super) fn files_associations_changed(&mut self, cx: &mut Context<Self>) {
        let associations = self.settings.lock().unwrap().get_value(Some("files.associations"), &Overrides::default()).unwrap_or_default();
        let mut changed = Vec::new();
        for model in self.editors.all_editors().filter(|model| on_disk(&model.document().scheme)) {
            let document = &model.document();
            if self.text_files.preferred_languages.contains(&(document.scheme.clone(), document.path.clone())) {
                continue;
            }
            let configured = crate::languages::Languages::configured_language(&associations, &document.path);
            let language = configured.unwrap_or_else(|| self.languages.language_of(&document.path, &document.lines[0]).to_string());
            if language != document.language_id {
                changed.push((document.scheme.clone(), document.path.clone(), language));
            }
        }
        for (scheme, path, language) in changed {
            self.set_model_language(&scheme, &path, &language, cx);
        }
    }

    /// labels.ts: an untitled model named by its content has its resource path as its label's description.
    pub(super) fn untitled_description(&self, editor: &OpenEditor) -> Option<String> {
        if editor.document().scheme != "untitled" || editor.text_model().associated_file {
            return None;
        }
        let path = editor.document().path.to_string_lossy().into_owned();
        (crate::untitled::name(editor, self.untitled_names_from_content()) != path).then_some(path)
    }

    /// `workbench.editor.untitled.labelFormat` is `content`.
    pub(super) fn untitled_names_from_content(&self) -> bool {
        self.settings.lock().unwrap().get_value(Some("workbench.editor.untitled.labelFormat"), &Overrides::default()) != Some(json!("name"))
    }

    /// `textFileService.revert` of a file's model: read again in its encoding (`forceResolveFromFile`) and clean; a
    /// file that is gone leaves the text and only cleans the model.
    pub(super) fn revert_text_file(&mut self, scheme: &str, path: &Path, cx: &mut Context<Self>) -> Result<(), String> {
        if scheme == LAYOUT_SETTINGS_SCHEME && self.editors.model(scheme, path).is_some() {
            let text = self.read_layout_text(path)?;
            self.update_model(scheme, path, &text, true, cx);
            self.close_save_error(&uri_string(scheme, path), cx);
            return Ok(());
        }
        if !on_disk(scheme) {
            if let Some(model) = self.editors.model_mut(scheme, path) {
                model.mark_saved();
            }
            return Ok(());
        }
        let Some(model) = self.editors.model(scheme, path) else { return Ok(()) };
        let (was_dirty, encoding) = (model.is_dirty(), model.document().encoding.clone());
        let sent = match files::unc::check_unc_access(path).and_then(|()| std::fs::read(path)) {
            Ok(bytes) => {
                let sent = self.update_model(scheme, path, &encoding::decode(&bytes, &encoding), true, cx);
                if let Some(stat) = stat(path) {
                    self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
                }
                sent
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(crate::nls::localize_args("vs/platform/files/common/fileService#err.read", "Unable to read file '{0}' ({1})", &[&path.to_string_lossy(), &error.to_string()])),
        };
        let model = self.editors.model_mut(scheme, path).expect("found above");
        model.mark_saved();
        if scheme == "file" { self.text_files.save_as_conflicts.remove(path); }
        if was_dirty && !sent {
            let model = self.editors.model(scheme, path).expect("found above");
            self.host.send_dirty_state(&self.editors, model, false);
        }
        self.close_save_error(&uri_string(scheme, path), cx);
        cx.notify();
        Ok(())
    }

    /// untitledTextEditorModel.ts `revert`: the text is emptied and the model disposed, also for the extension host;
    /// the caller closes its editor.
    pub(super) fn revert_untitled(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.update_model("untitled", path, "", false, cx);
        let model = self.editors.model_mut("untitled", path).expect("still open");
        let dirty = model.is_dirty();
        model.text_model_mut().associated_file = false;
        model.text_model_mut().host_reference = None;
        self.text_files.reverted_drafts.retain(|reverted| reverted.strong_count() > 0);
        self.text_files.reverted_drafts.push(Rc::downgrade(&model.model));
        if dirty {
            let model = self.editors.model("untitled", path).expect("found above");
            self.host.send_dirty_state(&self.editors, model, false);
        }
    }

    /// `modelService.updateModel`: between undo stops, the model takes the text's EOL and one edit over the lines
    /// that differ (`_computeEdits`); the same text changes nothing. With `clean` the model is clean after it, before
    /// the host hears the change (textFileEditorModel.ts `ignoreDirtyOnModelContentChange`). Answers whether the
    /// host heard a change.
    pub(super) fn update_model(&mut self, scheme: &str, path: &Path, text: &str, clean: bool, cx: &mut Context<Self>) -> bool {
        let mut model = self.editors.model_mut(scheme, path).expect("the caller found the model");
        let (lines, eol) = crate::editor::split_lines(text);
        let new_eol = eol.unwrap_or(model.document().eol);
        let edit = compute_edits(&model.document().lines, &lines, new_eol);
        let differs = edit.is_some() || new_eol != model.document().eol;
        if differs {
            model.push_undo_stop();
        }
        let eol_change = eol.and_then(|eol| model.push_eol(if eol == "\r\n" { 1 } else { 0 }));
        let change = if let Some(edit) = edit {
            // `pushEOL` updates the decorations on the old lines before `pushEditOperations` moves them.
            if let Some(change) = eol_change {
                if clean {
                    model.mark_saved();
                }
                self.model_content_changed(Some(change), Cursor::model_change(), cx);
                model = self.editors.model_mut(scheme, path).expect("the updated model");
            }
            model.execute_edits(vec![(edit.start, edit.end, edit.text, true)], None, EditReason::Unknown("updateModel"))
        } else {
            eol_change
        };
        if differs {
            model.push_undo_stop();
        }
        if clean {
            model.mark_saved();
        }
        let Some(change) = change else { return false };
        self.model_content_changed(Some(change), Cursor::model_change(), cx);
        true
    }

    /// The text file part of `editors_changed`: the host's untitled tab names, the watched folders and visible files
    /// outside them, and the stats of models that are gone.
    pub(super) fn text_files_editors_changed(&mut self) {
        self.host.untitled_names_from_content = self.untitled_names_from_content();
        let models: HashSet<(String, PathBuf)> = self.editors.all_editors().map(|model| (model.document().scheme.clone(), model.document().path.clone())).collect();
        self.text_files.stats.retain(|key, _| models.contains(key));
        self.text_files.save_as_conflicts.retain(|_, model| model.strong_count() > 0);
        self.text_files.orphaned.retain(|path| models.iter().any(|(scheme, open)| on_disk(scheme) && open == path));
        self.text_files.preferred_languages.retain(|key| models.contains(key));
        self.text_files.provider_reload_generations.retain(|key, _| models.contains(key));
        self.watch_visible_file();
        let shown = self.editors.active().map(|editor| editor.model_id);
        if shown != std::mem::replace(&mut self.text_files.shown_model, shown) {
            self.warn_large_file();
        }
    }

    /// `WorkspaceWatcher.watchWorkspace`: the folders recursively, minus `files.watcherExclude`; the changes reach
    /// `files_changed`. Called again when the folders or the settings change, it keeps the watches
    /// whose path and excludes stay: a large folder takes seconds to watch again, and its changes are missed until then.
    pub fn start_file_watcher(&mut self, cx: &mut Context<Self>) {
        let folders = self.folder.as_ref().map(|tree| tree.workspace.folders.as_slice()).unwrap_or_default();
        let requests = crate::extension_host_start::workspace_watches(folders, &self.settings.lock().unwrap());
        // A folder that leaves waits for the queue, and the others behind it: without end in a mount that does not
        // answer. They get a new watcher.
        let leaves = self.text_files.watched_folders.keys().any(|request| !requests.contains(request));
        let is_held_back = leaves && self.text_files.watcher.as_ref().is_some_and(Watcher::is_busy);
        if self.text_files.watcher.is_none() || is_held_back {
            // Without one the next change tries again: the folders that leave are still in `watched_folders`.
            let Some(watcher) = self.new_file_watcher(cx) else { return };
            self.text_files.watcher = Some(watcher);
            self.text_files.watched_folders.clear();
            self.text_files.watched_files.clear();
        }
        let watcher = self.text_files.watcher.as_mut().expect("made above");
        // On the watcher's queue: a recursive watch walks every folder below its root before it returns, seconds in a
        // large tree and forever in a mount that does not answer (rscode#848, rscode#1079). Ended ones first, so the
        // old and the new watches of a tree do not count against inotify's limit together (rscode#1641).
        let ended = self.text_files.watched_folders.extract_if(|request, _| !requests.contains(request)).map(|(_, id)| id).collect();
        watcher.queue_unwatch_all(ended);
        for request in requests {
            if !self.text_files.watched_folders.contains_key(&request) {
                self.text_files.next_watch += 1;
                watcher.queue_watch(self.text_files.next_watch, request.0.clone(), true, request.1.clone());
                self.text_files.watched_folders.insert(request, self.text_files.next_watch);
            }
        }
        self.watch_visible_file();
    }

    fn new_file_watcher(&self, cx: &mut Context<Self>) -> Option<Watcher> {
        let (sender, mut receiver) = mpsc::unbounded::<Vec<Change>>();
        let file_changes = self.file_changes.clone();
        let watcher = Watcher::new(move |changes| {
            file_changes.publish(&changes);
            drop(sender.unbounded_send(changes));
        })
        .inspect_err(|error| eprintln!("[File Watcher] {error}"))
        .ok()?;
        watcher.on_error(self.watch_errors.clone());
        self.file_changes.set_workspace_watcher(&watcher);
        cx.spawn(async move |workbench, cx| {
            while let Some(changes) = receiver.next().await {
                if workbench.update(cx, |workbench, cx| workbench.files_changed(changes, cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        Some(watcher)
    }

    /// editorService.ts `handleVisibleEditorsChange`: the visible file outside the folders is watched alone. A file is
    /// inside a folder by URI, so a folder of another scheme, which no disk watcher covers, holds none.
    fn watch_visible_file(&mut self) {
        if self.text_files.watcher.is_none() {
            return;
        }
        let inside = |path: &Path| self.workspace().is_some_and(|workspace| workspace.folders.iter().filter_map(|folder| folder.local_path()).any(|folder| path.starts_with(folder)));
        // A search editor's resource is its backing file (`SearchEditorInput.resource`).
        let visible = self.editors.active().and_then(|editor| match editor.document().scheme.as_str() {
            super::search_editor_view::SEARCH_EDITOR_SCHEME => self.search_editors.get(&editor.document().path).and_then(|search_editor| search_editor.backing_file.clone()),
            scheme if on_disk(scheme) => Some(editor.document().path.clone()),
            _ => None,
        });
        let visible = visible.filter(|path| !inside(path));
        let text_files = &mut self.text_files;
        let watcher = text_files.watcher.as_mut().expect("started above");
        text_files.watched_files.retain(|path, id| {
            let keep = Some(path) == visible.as_ref();
            if !keep {
                watcher.queue_unwatch(*id);
            }
            keep
        });
        if let Some(path) = visible.filter(|path| !text_files.watched_files.contains_key(path)) {
            // Queued behind the folders' watches, which hold the watcher until their walk ends.
            text_files.next_watch += 1;
            watcher.queue_watch(text_files.next_watch, path.clone(), false, Vec::new());
            text_files.watched_files.insert(path, text_files.next_watch);
        }
    }

    /// `onDidFilesChange`: a clean model whose file was updated or added reads it again; a deleted file orphans
    /// its model once it is still gone 100 ms later (#13665), or closes its clean editors with
    /// `workbench.editor.closeOnFileDelete`; a file added back ends the orphan state.
    pub(super) fn files_changed(&mut self, changes: Vec<Change>, cx: &mut Context<Self>) {
        self.search_editor_files_changed(&changes, cx);
        // explorerService.ts `onDidChangeFiles`: the tree reads the disk as it draws, so a file added to or deleted
        // from a folder it shows draws it again; so does a shown folder deleted or added itself, a workspace folder
        // above all, whose parent the tree does not show and whose deleted children `coalesce` drops.
        if let Some(tree) = self.folder.as_ref() {
            // A `.gitignore` edit or a folder's change lists the rows again for `key_context` too.
            tree.invalidate_rows();
            let shown = |folder: &Path| tree.is_expanded(folder) || tree.workspace.folders.iter().any(|root| root.fs_path() == folder);
            if changes.iter().any(|change| change.kind != ChangeType::Updated && (shown(&change.path) || change.path.parent().is_some_and(shown))) {
                cx.notify();
            }
        }
        // FileUserDataProvider.handleFileChanges: a disk change reaches the `vscode-userdata` model of the path too.
        // Read once: a branch switch changes thousands of files, few of them open.
        let open: HashSet<PathBuf> = self.editors.all_editors().map(|model| model.document().path.clone()).collect();
        let resources = changes.into_iter().filter(|change| open.contains(&change.path)).flat_map(|change| ["file", files::user_data::SCHEME].map(|scheme| (scheme, change.clone())));
        for (scheme, change) in resources {
            let Some(model) = self.editors.model(scheme, &change.path) else { continue };
            // editorPlaceholder.ts: a missing file's placeholder reopens once the file is there; other placeholders keep no model.
            let open_error = model.document().open_error.clone();
            if let Some(error) = open_error {
                if error == OpenError::NotFound && matches!(change.kind, ChangeType::Added | ChangeType::Updated) {
                    self.reopen_file_editor(scheme, &change.path, false, false, cx);
                }
                continue;
            }
            let dirty = model.is_dirty();
            match change.kind {
                ChangeType::Updated | ChangeType::Added => {
                    if self.text_files.orphaned.remove(&change.path) {
                        cx.notify();
                    }
                    if !dirty {
                        self.reload_model(scheme, &change.path, cx);
                    }
                    if self.editors.model(super::save_conflict::CONFLICT_RESOLUTION_SCHEME, &change.path).is_some() {
                        let _ = self.read_conflict_resolution_model(scheme, &change.path, cx);
                    }
                }
                ChangeType::Deleted if !self.text_files.orphaned.contains(&change.path) => {
                    let path = change.path;
                    cx.spawn(async move |workbench, cx| {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        if !path.exists() {
                            let _ = workbench.update(cx, |workbench, cx| workbench.file_deleted(scheme, path, cx));
                        }
                    })
                    .detach();
                }
                ChangeType::Deleted => {}
            }
        }
    }

    fn file_deleted(&mut self, scheme: &str, path: PathBuf, cx: &mut Context<Self>) {
        self.file_deleted_from_history(&path);
        let Some(model) = self.editors.model(scheme, &path) else { return };
        let close = !model.is_dirty() && self.settings.lock().unwrap().get_value(Some("workbench.editor.closeOnFileDelete"), &Overrides::default()) == Some(json!(true));
        if close {
            let mut indices: Vec<usize> = (0..self.editors.editors.len()).filter(|index| self.editors.editors[*index].document().is(scheme, &path)).collect();
            indices.reverse();
            for index in indices {
                self.editors.close(index);
            }
            self.editors_changed(cx);
            return;
        }
        self.text_files.orphaned.insert(path);
        cx.notify();
    }

    /// `resolveFromFile` after a change on disk: a file with the stat the model last saw is not read again
    /// (`FILE_NOT_MODIFIED_SINCE`), else its text replaces the model's as `updateModel` does and the model is clean.
    fn reload_model(&mut self, scheme: &str, path: &Path, cx: &mut Context<Self>) {
        let Some(disk) = stat(path) else { return };
        let key = (scheme.to_string(), path.to_path_buf());
        if self.text_files.stats.get(&key) == Some(&disk) {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else { return };
        let encoding = self.editors.model(scheme, path).expect("the caller found the model").document().encoding.clone();
        self.update_model(scheme, path, &encoding::decode(&bytes, &encoding), true, cx);
        self.text_files.stats.insert(key, disk);
        cx.notify();
    }

    /// `FileService.onDidFilesChange` for a non-disk scheme (for example `git:`): reloads a clean open model
    /// through its extension host provider (`resolveTextContent`) and applies the update via `update_model`.
    pub(crate) fn reload_provider_model(&mut self, uri: &Value, cx: &mut Context<Self>) {
        let Ok((scheme, path)) = super::host_requests::uri_parts(uri) else { return };
        if on_disk(scheme) || scheme == "untitled" {
            return;
        }
        let Some(model) = self.editors.model(scheme, &path) else { return };
        if model.is_dirty() {
            return;
        }
        let key = (scheme.to_owned(), path);
        self.text_files.next_provider_reload = self.text_files.next_provider_reload.wrapping_add(1);
        let generation = self.text_files.next_provider_reload;
        self.text_files.provider_reload_generations.insert(key.clone(), generation);
        let read = self.host.call("workbench", "resolveTextContent", vec![uri.clone()]);
        cx.spawn(async move |workbench, cx| {
            let Ok(Ok(content)) = read.await else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.text_files.provider_reload_generations.get(&key) != Some(&generation) {
                    return;
                }
                let Some(model) = workbench.editors.model(&key.0, &key.1) else { return };
                if model.is_dirty() {
                    return;
                }
                let text = match content {
                    Value::String(text) => text,
                    Value::Array(_) => {
                        let Ok(bytes) = serde_json::from_value::<Vec<u8>>(content) else { return };
                        encoding::decode(&bytes, &model.document().encoding)
                    }
                    _ => return,
                };
                workbench.update_model(&key.0, &key.1, &text, true, cx);
                cx.notify();
            });
        })
        .detach();
    }
}

/// diskFileSystemProvider.ts `toFileSystemProviderWriteError`: no permission on a file without the owner's write
/// bit is `FILE_WRITE_LOCKED`.
fn write_error(path: &Path, error: std::io::Error, tried_unlock: bool) -> SaveError {
    if error.kind() != std::io::ErrorKind::PermissionDenied {
        return SaveError::Other(error.to_string());
    }
    match std::fs::metadata(path) {
        Ok(metadata) if files::disk::write_locked(&metadata) => SaveError::WriteLocked { tried_unlock },
        _ => SaveError::PermissionDenied,
    }
}

fn unlock(path: &Path, destination: Option<&SaveDestination>) -> std::io::Result<()> {
    let metadata = match destination {
        Some(selected) => selected.file.metadata()?,
        None => std::fs::metadata(path)?,
    };
    if !files::disk::write_locked(&metadata) { return Ok(()) }
    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(windows)]
    {
        // pfs.ts `unlock`: libuv's chmod clears the read-only attribute.
        #[expect(clippy::permissions_set_readonly_false, reason = "only the read-only attribute, as libuv's chmod")]
        permissions.set_readonly(false);
    }
    let Some(selected) = destination else { return std::fs::set_permissions(path, permissions) };
    #[cfg(unix)]
    let file = &selected.file;
    #[cfg(windows)]
    let file = {
        // A read handle cannot change the read-only attribute. Verify the
        // handle with FILE_WRITE_ATTRIBUTES before clearing it.
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
        let file = std::fs::File::options().access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).open(path)?;
        if files::disk::FileRevision::from_file(&file)? != selected.revision {
            return Err(ErrorKind::InvalidInput.into());
        }
        file
    };
    file.set_permissions(permissions)
}

/// nativeHostMainService.ts `writeElevated`: the bytes go to a temporary file the superuser copies over the
/// target (with `unlock`, after giving the owner write permission), behind the system's administrator prompt;
/// sudo-prompt's macOS applet is the same prompt as AppleScript's `with administrator privileges`.
fn write_elevated(path: &Path, bytes: &[u8], unlock: bool) -> Result<(), SaveError> {
    let source = std::env::temp_dir().join(format!("code-elevated-{}-{}", std::process::id(), SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_nanos())));
    std::fs::write(&source, bytes).map_err(|error| SaveError::Other(error.to_string()))?;
    let command = match unlock {
        true => r#"do shell script "chmod u+w " & quoted form of item 2 of argv & "; cat " & quoted form of item 1 of argv & " > " & quoted form of item 2 of argv with administrator privileges"#,
        false => r#"do shell script "cat " & quoted form of item 1 of argv & " > " & quoted form of item 2 of argv with administrator privileges"#,
    };
    let output = std::process::Command::new("/usr/bin/osascript").args(["-e", "on run argv", "-e", command, "-e", "end run"]).arg(&source).arg(path).output();
    let _ = std::fs::remove_file(&source);
    let output = output.map_err(|error| SaveError::Other(error.to_string()))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(SaveError::Other(String::from_utf8_lossy(&output.stderr).trim().to_string())),
    }
}

/// A file's bytes and the stat to keep with them, for a read off the main thread.
pub(super) fn read_with_stat(path: &Path) -> std::io::Result<(Option<Stat>, Vec<u8>)> {
    files::unc::check_unc_access(path)?;
    // Before the read: a write in between then fails the next save instead of being overwritten.
    let stat = stat(path);
    Ok((stat, std::fs::read(path)?))
}

pub(super) fn stat(path: &Path) -> Option<Stat> {
    files::unc::check_unc_access(path).ok()?;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// The answer of a save that finished without waiting, as a file save does.
fn unc_save_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

fn save_disk_path(path: &Path) -> Option<PathBuf> {
    files::unc::check_unc_access(path).ok()?;
    path.canonicalize().ok().or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
}

/// A missing leaf can be a new Save As target. A dangling symlink or an
/// inaccessible file is not a missing leaf and must not bypass the identity check.
fn check_save_action_paths(source: Option<&Path>, target: &Path, text: HashSet<PathBuf>, creates: Vec<PathBuf>) -> Option<()> {
    fn resolve(path: &Path) -> Option<PathBuf> {
        use std::path::{Component, Prefix};
        let real = path.canonicalize().ok()?;
        // Windows canonicalizes a local drive with a verbatim prefix. Accept it
        // only on the resolved path. Check both the supplied path and any UNC
        // share reached through a link, including the parent of a new file.
        if !matches!(real.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))) {
            files::unc::check_unc_access(&real).ok()?;
        }
        Some(real)
    }

    let inspect = |path: &Path| {
        if !path.is_absolute() { return None }
        files::unc::check_unc_access(path).ok()?;
        if std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
            return Some((resolve(path.parent()?)?.join(path.file_name()?), None));
        }
        let real = resolve(path)?;
        let metadata = std::fs::metadata(&real).ok()?;
        if !metadata.is_file() { return None }
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let id = hard_link_id(&real)?;
        Some((real, Some(id)))
    };
    let protected = source.into_iter().chain([target]).map(inspect).collect::<Option<Vec<_>>>()?;
    let mut created = HashSet::new();
    for (path, create) in creates.into_iter().map(|path| (path, true)).chain(text.into_iter().map(|path| (path, false))) {
        let (real, id) = inspect(&path)?;
        if protected.iter().any(|(other, other_id)| {
            crate::workspace_trust::is_equal_or_parent_path(other, &real) || id.is_some() && id == *other_id
        }) {
            return None;
        }
        if create {
            if id.is_some() || !created.insert(real) { return None }
        } else if id.is_none() && !created.contains(&real) {
            return None;
        }
    }
    Some(())
}

// Hard links keep distinct canonical paths. On Unix metadata also works for write-only files.
#[cfg(unix)]
fn hard_link_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    (metadata.nlink() > 1).then(|| (metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn hard_link_id(path: &Path) -> Option<same_file::Handle> {
    if unc_save_path(path) {
        files::unc::check_unc_access(path).ok()?;
    }
    same_file::Handle::from_path(path).ok()
}

impl Workbench {
    /// The text file editor's `EditorMemento` from workspace storage.
    pub(super) fn restore_editor_view_states(&mut self) {
        let stored = self.workspace_storage.lock().unwrap().get(view_state::STORAGE_KEY).map(str::to_owned);
        self.editors.view_states = stored.map(|raw| ViewStates::from_memento(&raw)).unwrap_or_default();
        self.load_notebook_view_states();
        self.load_playground_view_states();
    }

    /// `saveState` on shutdown: the open file editors' view states, then the memento.
    pub(super) fn store_editor_view_states(&mut self) {
        let mut editors = std::mem::take(&mut self.editors.editors);
        for editor in &mut editors {
            self.editors.save_view_state(editor);
        }
        self.editors.editors = editors;
        let memento = self.editors.view_states.to_memento();
        self.workspace_storage.lock().unwrap().set(view_state::STORAGE_KEY, memento);
        self.store_notebook_view_states();
        self.store_playground_view_states();
    }
}
