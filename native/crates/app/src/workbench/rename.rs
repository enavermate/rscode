//! rename.ts and renameWidget.ts: F2 asks the providers where the symbol at the cursor is (`prepareRename`), shows the
//! rename input over it, and applies the providers' workspace edit for the typed name.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use exthost::main_thread_bulk_edits::{EditKind, file_edit, kind};
use files::operations::{ExclusiveCreate, FileOperation};
use futures::channel::oneshot;
use futures::future::{Either, select};
use gpui::{AnyElement, AnyWindowHandle, AsyncApp, BoxShadow, Context, FocusHandle, Task, WeakEntity, Window, deferred, div, point, prelude::*, px};
use serde_json::{Value, json};

use super::Workbench;
use super::editor_message::{MessagePart, horizontal_in_page};
use super::input_box_view::{InputId, InputLook, InputView};
use super::text_files::{SaveActionModels, SaveGuard};
use crate::commands::{Outcome, error_value};
use crate::editor::{OpenEditor, Position, VerticalReveal, char_column, utf16_column};
use crate::host_sync::FileJob;
use crate::input_box::InputBox;
use crate::language_features::Candidate;
use crate::notifications::{Notification, Severity};
use crate::workbench::editor_options::RENAME_ENABLE_PREVIEW;

pub(super) const REGISTER: &str = "$registerRenameSupport";
/// `RenameCandidateView.getLayoutInfo`: a candidate row's height is the line height and 2px above and below.
const CANDIDATE_PADDING: f32 = 2.;

pub(super) struct Rename {
    /// The running `prepareRename` or rename edits request; dropping it cancels the host calls.
    request: Option<Task<()>>,
    pub(super) widget: Option<RenameWidget>,
    pub(super) view: InputView,
    pub(super) focus: FocusHandle,
}

impl Rename {
    pub(super) fn new(cx: &mut Context<Workbench>) -> Rename {
        Rename { request: None, widget: None, view: InputView::default(), focus: cx.focus_handle() }
    }
}

/// The input of one `getInput`, over the symbol's range.
pub(super) struct RenameWidget {
    model_id: u32,
    version_id: u32,
    start: Position,
    end: Position,
    /// The cursor when F2 ran, which the edits are asked at.
    position: Position,
    current_name: String,
    /// The ordered providers and the one whose location was taken (`_providerRenameIdx`).
    handles: Vec<u64>,
    provider_index: usize,
    pub(super) input: InputBox,
}

/// A resolved rename location: its range, its text, the providers' reject reasons.
struct Location {
    start: Position,
    end: Position,
    text: String,
    reject_reason: Option<String>,
}

impl Workbench {
    pub(super) fn register_rename(&mut self) {
        self.commands.register("editor.action.rename", |workbench, _, window, cx| {
            workbench.run_rename(window, cx);
            Outcome::done()
        });
        for (id, wants_preview) in [("acceptRenameInput", false), ("acceptRenameInputWithPreview", true)] {
            self.commands.register(id, move |workbench, _, window, cx| {
                workbench.accept_rename_input(wants_preview, window, cx);
                Outcome::done()
            });
        }
        self.commands.register("cancelRenameInput", |workbench, _, window, cx| {
            workbench.cancel_rename_input(true, window, cx);
            Outcome::done()
        });
        // No `NewSymbolNamesProvider` runs (AI rename suggestions are removed), so the list never has a candidate
        // and both move back to the current name.
        for id in ["focusNextRenameSuggestion", "focusPreviousRenameSuggestion"] {
            self.commands.register(id, |workbench, _, _, cx| {
                if let Some(widget) = workbench.rename.widget.as_mut() {
                    widget.input.value = widget.current_name.clone();
                    cx.notify();
                }
                Outcome::done()
            });
        }
        self.register_model_command("_executeDocumentRenameProvider", |workbench, args, cx| workbench.execute_document_rename_provider(&args, cx));
        self.register_model_command("_executePrepareRename", |workbench, args, cx| workbench.execute_prepare_rename(&args, cx));
    }

    /// `editorHasRenameProvider` and `renameInputVisible`.
    pub(super) fn rename_context(&self, context: &mut crate::contextkey::KeyContext) {
        let Some(editor) = self.editors.active() else { return };
        context.insert("editorHasRenameProvider".into(), json!(!self.rename_handles(editor).is_empty()));
        context.insert("renameInputVisible".into(), json!(self.rename.widget.is_some()));
    }

    pub(super) fn rename_input_focused(&self, window: &Window) -> bool {
        self.rename.widget.is_some() && self.rename.focus.is_focused(window)
    }

    fn rename_handles(&self, editor: &OpenEditor) -> Vec<u64> {
        let uri = editor.document().uri();
        let candidate = Candidate { uri: &uri, language: &editor.document().language_id };
        self.language_features.ordered(REGISTER, &candidate).iter().map(|registration| registration.handle).collect()
    }

    /// `RenameController.run`: the location from `prepareRename` or the word at the cursor, a reject reason as an
    /// editor message, else the input.
    fn run_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename.request = None;
        self.cancel_rename_input(false, window, cx);
        let Some(editor) = self.editors.active() else { return };
        if self.active_editor_readonly().is_some() {
            return;
        }
        let handles = self.rename_handles(editor);
        if handles.is_empty() {
            return;
        }
        let position = editor.selection().head;
        let (model_id, version_id) = (editor.model_id, editor.text_model().version_id);
        let resolve = self.resolve_rename_location(editor, &handles, position);
        let operation = self.start_cancellable_operation();
        let request = cx.spawn_in(window, async move |workbench, cx| {
            let resolved = resolve.await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.rename.request = None;
                let Ok((location, provider_index)) = resolved else { return };
                if super::editor_state::is_cancelled(&operation) {
                    return;
                }
                let Some(editor) = workbench.editors.active() else { return };
                // EditorStateCancellationTokenSource(Position | Value).
                if (editor.model_id, editor.text_model().version_id) != (model_id, version_id) || editor.selection().head != position {
                    return;
                }
                if let Some(reason) = location.reject_reason {
                    return workbench.show_editor_message(vec![MessagePart::text(reason)], cx);
                }
                workbench.show_rename_input(location, position, handles, provider_index, window, cx);
            });
        });
        self.rename.request = Some(self.show_editor_progress_while(request, super::editor_progress::SHOW_WHILE_DELAY, cx));
    }

    /// `RenameSkeleton.resolveRenameLocation`: the providers that can resolve in order, stopping at the first that
    /// cannot; none answering takes the word at the position. A failed call ends the run (`Err`).
    fn resolve_rename_location(&self, editor: &OpenEditor, handles: &[u64], position: Position) -> impl Future<Output = Result<(Location, usize), ()>> + use<> {
        let uri = editor.document().uri();
        let lines = editor.document().lines.clone();
        let word = editor.document().word_at(&self.languages, position.line, position.column);
        let supports_resolve: Vec<bool> = handles.iter().map(|handle| self.language_features.registration(*handle).is_some_and(|registration| registration.supports_resolve)).collect();
        let call = self.host.caller();
        let handles = handles.to_vec();
        async move {
            let mut rejects = Vec::new();
            for (index, handle) in handles.iter().enumerate() {
                if !supports_resolve[index] {
                    break;
                }
                let args = vec![json!(handle), uri.clone(), position_value(&lines, position)];
                let answer = call("ExtHostLanguageFeatures", "$resolveRenameLocation", args).await.map_err(drop)?.map_err(drop)?;
                if answer.is_null() {
                    continue;
                }
                if let Some(reason) = answer["rejectReason"].as_str() {
                    rejects.push(reason.to_owned());
                    continue;
                }
                let (start, end) = range_positions(&lines, &answer["range"]);
                return Ok((Location { start, end, text: answer["text"].as_str().unwrap_or_default().to_owned(), reject_reason: None }, index));
            }
            let reject_reason = (!rejects.is_empty()).then(|| rejects.join("\n"));
            let location = match word {
                Some(word) => {
                    let text = lines[position.line].chars().skip(word.start).take(word.len()).collect();
                    Location { start: Position::new(position.line, word.start), end: Position::new(position.line, word.end), text, reject_reason }
                }
                None => Location { start: position, end: position, text: String::new(), reject_reason },
            };
            Ok((location, 0))
        }
    }

    /// `RenameWidget.getInput` and `_show`: the name selected as far as the editor's one-line selection inside the
    /// range covers it, the line revealed centered when outside the viewport.
    fn show_rename_input(&mut self, location: Location, position: Position, handles: Vec<u64>, provider_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = self.editors.viewport;
        let Some(editor) = self.editors.active_mut() else { return };
        let selection = editor.selection();
        let (start, end) = (selection.start(), selection.end());
        let name_length = location.text.chars().count();
        let (select_start, select_end) = match start != end && start.line == end.line && location.start <= start && end <= location.end {
            true => (start.column - location.start.column, end.column.min(location.end.column) - location.start.column),
            false => (0, name_length),
        };
        let mut input = InputBox::new(location.text.clone());
        input.select(select_start, select_end);
        let scroll = editor.scroll;
        editor.reveal_range(position, position, VerticalReveal::CenterIfOutsideViewport, viewport);
        let scrolled = editor.scroll != scroll;
        self.rename.widget = Some(RenameWidget {
            model_id: editor.model_id,
            version_id: editor.text_model().version_id,
            start: location.start,
            end: location.end,
            position,
            current_name: location.text,
            handles,
            provider_index,
            input,
        });
        self.rename.view.reset();
        window.focus(&self.rename.focus, cx);
        if scrolled {
            self.editor_scrolled(cx);
        }
        cx.notify();
    }

    /// `_currentCancelInput`: the input goes; the editor takes the focus back when asked to.
    pub(super) fn cancel_rename_input(&mut self, focus_editor: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename.widget.take().is_none() {
            return;
        }
        if focus_editor {
            window.focus(&self.editor_focus, cx);
        }
        cx.notify();
    }

    /// On each render: another model, a changed value or a cursor outside the symbol's range cancels the input
    /// (`EditorStateCancellationTokenSource` with the location's range).
    pub(super) fn follow_rename_editor_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(widget) = &self.rename.widget else { return };
        let holds = self.editors.active().is_some_and(|editor| {
            let head = editor.selection().head;
            (editor.model_id, editor.text_model().version_id) == (widget.model_id, widget.version_id) && widget.start <= head && head <= widget.end
        });
        if !holds {
            self.cancel_rename_input(true, window, cx);
        }
    }

    /// `onDidBlurEditorWidget`: the focus left the editor for another part of the window, which keeps it.
    pub(super) fn rename_editor_blurred(&mut self) {
        self.rename.widget = None;
    }

    /// `_currentAcceptInput` and the rest of `run`: an unchanged or blank name cancels; otherwise the edits are asked
    /// for, a reject reason is an info notification, and the edit applies with the selection collapsed, through the
    /// Refactor Preview when asked for and `editor.rename.enablePreview` is on (`supportPreview`).
    fn accept_rename_input(&mut self, wants_preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(widget) = self.rename.widget.take() else { return };
        window.focus(&self.editor_focus, cx);
        cx.notify();
        let new_name = widget.input.value.clone();
        if new_name == widget.current_name || new_name.trim().is_empty() {
            return;
        }
        let Some(editor) = self.editors.active() else { return };
        if (editor.model_id, editor.text_model().version_id) != (widget.model_id, widget.version_id) {
            return;
        }
        let show_preview = wants_preview && self.rename_supports_preview();
        let uri = editor.document().uri();
        let position = position_value(&editor.document().lines, widget.position);
        let calls: Vec<_> = widget.handles[widget.provider_index..]
            .iter()
            .map(|handle| (*handle, vec![json!(handle), uri.clone(), position.clone(), json!(new_name)]))
            .collect();
        let call = self.host.caller();
        let request = cx.spawn_in(window, async move |workbench, cx| {
            let mut rejects = Vec::new();
            let mut result = None;
            for (_, args) in calls {
                match call("ExtHostLanguageFeatures", "$provideRenameEdits", args).await {
                    Ok(Ok(Value::Null)) => rejects.push(crate::nls::localize_key(Some("vs/editor/contrib/rename/browser/rename#no result"), "No result.").into_owned()),
                    Ok(Ok(edit)) if edit["rejectReason"].is_string() => rejects.push(edit["rejectReason"].as_str().unwrap_or_default().to_owned()),
                    Ok(Ok(edit)) => {
                        result = Some(Ok(edit));
                        break;
                    }
                    Ok(Err(_)) => {
                        result = Some(Err(()));
                        break;
                    }
                    Err(_) => return,
                }
            }
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.rename.request = None;
                match result {
                    None => {
                        workbench.notify(Notification::new(Severity::Info, rejects.join("\n")));
                    }
                    Some(Err(())) => workbench.notify_error(crate::nls::localize_key(Some("vs/editor/contrib/rename/browser/rename#rename.failed"), "Rename failed to compute edits")),
                    Some(Ok(edit)) => {
                        // rename.ts: the undo element's `quotableLabel`.
                        let label = crate::nls::localize_args("vs/editor/contrib/rename/browser/rename#quotableLabel", "Renaming {0} to {1}", &[&widget.current_name, &new_name]);
                        workbench.apply_rename_edit(edit, show_preview, widget.model_id, label, window, cx)
                    }
                }
                cx.notify();
            });
        });
        self.rename.request = Some(self.show_editor_progress_while(request, super::editor_progress::SHOW_WHILE_DELAY, cx));
    }

    /// `bulkEditService.apply(renameResult, { showPreview })`: an edit that needs confirmation shows the preview too;
    /// the preview answers the checked edits, none on Discard.
    fn apply_rename_edit(&mut self, edit: Value, show_preview: bool, model_id: u32, label: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.active_mut().filter(|editor| editor.model_id == model_id) else { return };
        let head = editor.selection().head;
        editor.set_selections(vec![crate::editor::Selection::caret(head)]);
        let needs_confirmation = edit["edits"].as_array().into_iter().flatten().any(|edit| edit["metadata"]["needsConfirmation"] == true);
        let preview = (show_preview || needs_confirmation).then(|| self.preview_workspace_edit(&edit, window, cx));
        cx.spawn_in(window, async move |workbench, cx| {
            let edit = match preview {
                None => edit,
                Some(Outcome::Ready(Ok(checked))) => checked,
                Some(Outcome::Pending(receiver)) => match receiver.await {
                    Ok(Ok(checked)) => checked,
                    _ => return,
                },
                Some(Outcome::Ready(Err(_))) => return,
            };
            if let Err(error) = apply_workspace_edit(&workbench, cx, &edit, Some(&label), None).await {
                eprintln!("rename: {error}");
                let _ = workbench.update(cx, |workbench, _| workbench.notify_error(crate::nls::localize_key(Some("vs/editor/contrib/rename/browser/rename#rename.failedApply"), "Rename failed to apply edits")));
            }
        })
        .detach();
    }

    /// `supportPreview`: the Refactor Preview handles bulk edits, so the setting decides.
    fn rename_supports_preview(&self) -> bool {
        self.global_editor_option(&RENAME_ENABLE_PREVIEW)
    }

    /// `rename` for `vscode.executeDocumentRenameProvider`: the edit of the first provider that answers.
    fn execute_document_rename_provider(&mut self, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let Some(editor) = super::host_requests::uri_parts(&args.first().cloned().unwrap_or_default()).ok().and_then(|(scheme, path)| self.editors.model(scheme, &path)) else {
            return Outcome::Ready(Err(error_value("Illegal argument")));
        };
        let Some(new_name) = args.get(2).and_then(Value::as_str) else {
            return Outcome::Ready(Err(error_value("Illegal argument")));
        };
        let uri = editor.document().uri();
        let position = args.get(1).cloned().unwrap_or_default();
        let calls: Vec<_> = self
            .rename_handles(editor)
            .into_iter()
            .map(|handle| vec![json!(handle), uri.clone(), position.clone(), json!(new_name)])
            .collect();
        let call = self.host.caller();
        let (sender, receiver) = oneshot::channel();
        cx.background_spawn(async move {
            let mut rejects = Vec::new();
            for args in calls {
                match call("ExtHostLanguageFeatures", "$provideRenameEdits", args).await {
                    Ok(Ok(Value::Null)) => rejects.push(crate::nls::localize_key(Some("vs/editor/contrib/rename/browser/rename#no result"), "No result.").into_owned()),
                    Ok(Ok(edit)) if edit["rejectReason"].is_string() => rejects.push(edit["rejectReason"].as_str().unwrap_or_default().to_owned()),
                    Ok(result) => {
                        let _ = sender.send(result);
                        return;
                    }
                    Err(_) => return,
                }
            }
            let _ = sender.send(Ok(json!({ "edits": [], "rejectReason": rejects.join("\n") })));
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// `_executePrepareRename`: the location, a reject reason thrown as an error.
    fn execute_prepare_rename(&mut self, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let Some(editor) = super::host_requests::uri_parts(&args.first().cloned().unwrap_or_default()).ok().and_then(|(scheme, path)| self.editors.model(scheme, &path)) else {
            return Outcome::Ready(Err(error_value("Illegal argument")));
        };
        let lines = &editor.document().lines;
        let position = args.get(1).cloned().unwrap_or_default();
        let position = position_at(lines, &position["lineNumber"], &position["column"]);
        let resolve = self.resolve_rename_location(editor, &self.rename_handles(editor), position);
        let lines = lines.clone();
        let (sender, receiver) = oneshot::channel();
        cx.background_spawn(async move {
            let result = match resolve.await {
                Err(()) => Err(error_value("Canceled")),
                Ok((location, _)) => match location.reject_reason {
                    Some(reason) => Err(error_value(&reason)),
                    None => Ok(json!({ "range": range_value(&lines, location.start, location.end), "text": location.text })),
                },
            };
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// The rename box (renameWidget.css with `_updateStyles`): the input with its button row at the symbol's start,
    /// below the line when more than six candidate rows fit under it in the window, else above.
    pub(super) fn rename_widget(&self, editor: &OpenEditor, content_left: f32, char_width: f32, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let widget = self.rename.widget.as_ref().filter(|widget| widget.model_id == editor.model_id)?;
        let viewport = self.editors.viewport;
        let view_line = editor.position_view_line(widget.start, false);
        let segment = editor.segment(view_line);
        let left = editor.segment_pixel_left(segment, widget.start.column, char_width) - editor.scroll.left + content_left;
        let line_top = editor.line_top(view_line, viewport) - editor.scroll.top;
        let editor_bounds = self.text_area_bounds.get();
        let window_size = window.viewport_size().map(f32::from);
        // `_updateFont`: the input takes the editor's font info, the label 0.8 of its size.
        let font = self.editor_font_info(editor);
        // .rename-box: a 1px border around the 26px input row, at least 200px wide; `.preview` adds 4px padding
        // (none below) and the 18.2px label.
        let preview_label = self.rename_supports_preview().then(|| {
            let label = |command: &str| self.keybindings.resolver.lookup_keybindings(command).first().map(|item| crate::keybindings::label(&item.keybinding)).unwrap_or_default();
            crate::nls::localize_args("vs/editor/contrib/rename/browser/renameWidget#label", "{0} to Rename, {1} to Preview", &[&label("acceptRenameInput"), &label("acceptRenameInputWithPreview")])
        });
        let (width, height) = if preview_label.is_some() { (210., 50.2) } else { (202., 28.) };
        let below_available = window_size.height - (editor_bounds.origin.y + line_top);
        let candidate_height = viewport.line_height + 2. * CANDIDATE_PADDING;
        let fits_below = editor_bounds.origin.y + line_top + viewport.line_height + height <= window_size.height;
        let fits_above = editor_bounds.origin.y + line_top - height >= 0.;
        let below = match below_available > candidate_height * 6. {
            true => fits_below || !fits_above,
            false => !fits_above && fits_below,
        };
        let top = if below { line_top + viewport.line_height } else { line_top - height };
        let left = horizontal_in_page(left, width, editor_bounds, window_size);
        let focused = self.rename.focus.is_focused(window);
        let input_border = self.theme.color("input.border");
        let row_border = if focused { Some(self.color("focusBorder")) } else { input_border };
        let row = div()
            .w(px(200.))
            .h(px(26.))
            .p(px(3.))
            .when_some(row_border, |row, color| row.border_1().border_color(color))
            .when(row_border.is_none(), |row| row.p(px(4.)))
            .rounded(px(4.))
            .bg(self.color("input.background"))
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(184.))
                    .h(px(font.line_height))
                    .flex()
                    .font_family(font.family)
                    .font_weight(font.weight)
                    .text_size(px(font.size))
                    .line_height(px(font.line_height))
                    .child(self.input_text(InputId::Rename, InputLook { password: false, placeholder: None, focused }, cx)),
            );
        let shadow = self.theme.color("widget.shadow");
        let border = self.theme.color("widget.border");
        let element = div()
            .id("rename-box")
            .absolute()
            .left(px(left))
            .top(px(top))
            .min_w(px(width))
            .when_some(border, |element, color| element.border_1().border_color(color))
            .rounded(px(8.))
            .bg(self.color("editorWidget.background"))
            .text_color(self.foreground_or("input.foreground"))
            .when_some(shadow, |element, color| element.shadow(vec![BoxShadow { color: color.into(), offset: point(px(0.), px(0.)), blur_radius: px(8.), spread_radius: px(2.), inset: false }]))
            .track_focus(&self.rename.focus)
            .cursor_default()
            .occlude()
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .when(preview_label.is_some(), |element| element.pt(px(4.)).px(px(4.)))
            .child(row)
            .children(preview_label.map(|label| div().w(px(200.)).h(px(18.2)).font_family(".SystemUIFont").line_height(px(18.2)).text_size(px(font.size * 0.8)).opacity(0.8).child(label)));
        Some(deferred(element).with_priority(1).into_any_element())
    }
}

/// `BulkEdit.perform` for an edit the workbench holds: consecutive edits of one kind run together in the workspace
/// edit's order, all in one undo group. Guarded creates run individually so a
/// later failure cannot discard the inverse of an earlier successful create.
/// The text edits' undo element is `label`, "Workspace Edit" without one.
pub(super) async fn apply_workspace_edit(workbench: &WeakEntity<Workbench>, cx: &mut AsyncApp, dto: &Value, label: Option<&str>, save: Option<(&SaveGuard, AnyWindowHandle)>) -> Result<(), String> {
    let undo_group = files::operations::new_undo_group();
    let guard = save.map(|(guard, _)| guard);
    let (batch, creates) = match guard {
        Some(guard) => prepare_save_edits(&dto["edits"], guard.destination())?,
        None => (Cow::Borrowed(&dto["edits"]), Vec::new()),
    };
    let edits = batch.as_array().map(Vec::as_slice).unwrap_or_default();
    let message = |error: Value| error["message"].as_str().unwrap_or_default().to_owned();
    let mut models = SaveActionModels::default();
    if let Some(guard) = guard {
        let text = edited_files(guard, edits)?;
        if !text.is_empty() {
            models = workbench.update(cx, |w, _| SaveActionModels::capture(w, &text)).map_err(|error| error.to_string())?;
        }
        let paths = creates.iter().map(ExclusiveCreate::path).collect::<Vec<_>>();
        if !guard.check_side_files(text, paths, cx).await {
            return Err("Canceled".to_owned());
        }
        // Check all live models after disk preflight, before the first change.
        let allowed = workbench.update(cx, |w, _| {
            guard.is_current(w) && models.is_current(w) && creates.iter().all(|create| guard.allows_create(w, &create.path()))
                && edits.iter().all(|edit| allowed_in_save(guard, w, edit))
        }).map_err(|error| error.to_string())?;
        if !allowed { return Err("Canceled".to_owned()) }
    }
    let mut creates = creates.into_iter();
    let mut after_create = false;
    for group in edits.chunk_by(|a, b| kind(a) == kind(b)) {
        if let Some((guard, window)) = save {
            if kind(&group[0]) == EditKind::File {
                let mut participant = CreateParticipant { workbench, window, guard, models: &mut models, pending: creates.as_slice(), undo_group, label };
                participant.run(group, cx).await?;
                for (index, edit) in group.iter().enumerate() {
                    let create = creates.next().expect("preflight prepared every file edit");
                    if index > 0 && !guard.check_side_files(HashSet::new(), vec![create.path()], cx).await {
                        return Err("Canceled".to_owned());
                    }
                    create_in_save(workbench, cx, guard, &models, create, &edit["newResource"]["path"], undo_group).await?;
                }
                after_create = true;
                continue;
            }
            let paths = edited_files(guard, group)?;
            // A side file may now be a link to one of the protected models.
            if after_create && !guard.check_side_files(paths.clone(), Vec::new(), cx).await {
                return Err("Canceled".to_owned());
            }
            if !paths.is_empty() && kind(&group[0]) == EditKind::Text {
                load_save_text(workbench, cx, guard, &mut models, paths).await?;
            }
        }
        let job = workbench.update(cx, |w, cx| {
            if let Some(guard) = guard && (!guard.is_current(w) || !models.is_current(w) || !group.iter().all(|edit| allowed_in_save(guard, w, edit))) {
                return Err("Canceled".to_owned());
            }
            match kind(&group[0]) {
                EditKind::Text => {
                    let subset;
                    let text = if group.len() == edits.len() {
                        batch.as_ref()
                    } else {
                        subset = json!(group);
                        &subset
                    };
                    w.apply_workspace_text_edits(text, &Value::Null, undo_group, label, cx).map_err(message)?;
                    if let Some(guard) = guard {
                        guard.changed(w);
                        models.changed(w);
                    }
                }
                EditKind::Cell => {
                    w.apply_workspace_cell_edits(group, undo_group, cx).map_err(message)?;
                }
                EditKind::File => {
                    let files = group.iter().map(file_edit).collect::<files::Result<Vec<_>>>().map_err(|error| error.message)?;
                    return Ok(Some(w.host.run_files(FileJob::Apply(files, Some(undo_group)))));
                }
            }
            Ok(None)
        }).map_err(|error| error.to_string())??;
        if let Some(receiver) = job {
            let undo = receiver.await.map_err(|_| "Canceled".to_owned())?.map_err(|error| error.message)?;
            workbench.update(cx, |w, _| w.push_file_undo(undo)).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Validate the whole action before applying its first edit. Keep the host
/// batch borrowed unless a UNC host needs the destination model's casing.
fn prepare_save_edits<'a>(edits: &'a Value, target: Option<&Path>) -> Result<(Cow<'a, Value>, Vec<ExclusiveCreate>), String> {
    let mut batch = Cow::Borrowed(edits);
    let mut creates = Vec::new();
    for (index, edit) in edits.as_array().into_iter().flatten().enumerate() {
        let (uri, destination) = if kind(edit) == EditKind::File {
            let file = file_edit(edit).map_err(|error| error.message)?;
            let Some(create) = ExclusiveCreate::from_edit(file) else { return Err("Canceled".to_owned()) };
            creates.push(create);
            (&edit["newResource"], None)
        } else {
            let uri = &edit["resource"];
            // Only a closing draft tracks an untitled model across waits.
            if target.is_none() && uri["scheme"] == "untitled" { continue }
            (uri, target)
        };
        if let Some(host) = save_edit_authority(uri, destination)? {
            batch.to_mut()[index]["resource"]["authority"] = host.into();
        }
    }
    Ok((batch, creates))
}

/// Only the selected Windows UNC file may have an authority. URI.toString
/// folds the host, so return its original spelling for the staged model lookup.
fn save_edit_authority(uri: &Value, target: Option<&Path>) -> Result<Option<String>, String> {
    use std::path::{Component, Prefix};
    if uri["scheme"] != "file" || ["query", "fragment"].iter().any(|key| uri[*key].as_str().is_some_and(|value| !value.is_empty())) {
        return Err("Canceled".to_owned());
    }
    let host = uri["authority"].as_str().unwrap_or_default();
    let path = uri["path"].as_str().unwrap_or_default();
    if host.is_empty() {
        // A raw UNC path in the path component is not a local file URI.
        if cfg!(windows) && path.starts_with(['/', '\\']) && path[1..].starts_with(['/', '\\']) { return Err("Canceled".to_owned()) }
        return Ok(None);
    }
    let Some(target) = target.filter(|target| {
        matches!(target.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::UNC(..)))
    }) else {
        return Err("Canceled".to_owned());
    };
    let selected = crate::uri::Uri::file(&target.to_string_lossy());
    if path != selected.path || host.to_lowercase() != selected.authority.to_lowercase() || !files::unc::is_unc_access_allowed(target) {
        return Err("Canceled".to_owned());
    }
    Ok((host != selected.authority).then_some(selected.authority))
}

/// Keep the same resource identity as bulk_text_edits after preflight.
fn edited_files(guard: &SaveGuard, edits: &[Value]) -> Result<HashSet<PathBuf>, String> {
    let mut paths = HashSet::new();
    for edit in edits.iter().filter(|edit| kind(edit) != EditKind::File) {
        let (scheme, path) = super::host_requests::uri_parts(&edit["resource"]).map_err(|_| "Canceled".to_owned())?;
        if scheme == "file" && guard.destination() != Some(path.as_path()) { paths.insert(path); }
    }
    Ok(paths)
}

/// Bulk text edits otherwise resolve missing models synchronously. Read a side
/// file only at its turn in the action, which can be after a create of that file.
async fn load_save_text(workbench: &WeakEntity<Workbench>, cx: &mut AsyncApp, guard: &SaveGuard, models: &mut SaveActionModels, paths: HashSet<PathBuf>) -> Result<(), String> {
    let missing = models.missing(&paths);
    if missing.is_empty() { return Ok(()) }
    let reads = cx.background_executor().spawn(async move {
        missing.into_iter().map(|path| {
            let read = super::text_files::read_with_stat(&path);
            (path, read)
        }).collect::<Vec<_>>()
    }).await;
    if !guard.check_side_files(paths, Vec::new(), cx).await { return Err("Canceled".to_owned()) }
    workbench.update(cx, |w, cx| {
        if !guard.is_current(w) || !models.is_current(w) || reads.iter().any(|(path, _)| !guard.allows_text_edit(w, "file", path)) {
            return Err("Canceled".to_owned());
        }
        for (path, read) in reads {
            w.open_read_model("file", &path, read, cx).map_err(|error| error["message"].as_str().unwrap_or_default().to_owned())?;
        }
        models.changed(w);
        Ok(())
    }).map_err(|error| error.to_string())?
}

/// mainThreadFileSystemEventService.ts runs the listener before the working
/// copy service creates the files. Keep it outside the exclusive file job:
/// confirmation and the returned edits need the workbench that awaits the job.
struct CreateParticipant<'a> {
    workbench: &'a WeakEntity<Workbench>,
    window: AnyWindowHandle,
    guard: &'a SaveGuard,
    models: &'a mut SaveActionModels,
    pending: &'a [ExclusiveCreate],
    undo_group: u64,
    label: Option<&'a str>,
}

impl CreateParticipant<'_> {
    fn current(&self, w: &Workbench) -> bool {
        self.guard.is_current(w) && self.models.is_current(w) && self.pending.iter().all(|create| self.guard.allows_create(w, &create.path()))
    }

    async fn run(&mut self, group: &[Value], cx: &mut AsyncApp) -> Result<(), String> {
        let Some((edit, before)) = self.request(group, cx).await? else { return self.recheck(cx).await };
        let (batch, _) = prepare_save_edits(&edit["edits"], self.guard.destination())?;
        let edits = batch.as_array().ok_or_else(|| "Invalid onWillCreateFiles workspace edit".to_owned())?;
        if edits.is_empty() { return self.recheck(cx).await }
        let paths = edited_files(self.guard, edits)?;
        self.models.include(&paths, before);
        if !paths.is_empty() {
            // Siblings must exist before the create. Recheck the selection and
            // aliases before reading them, then again after the asynchronous reads.
            if self.pending.iter().any(|create| paths.contains(&create.path())) {
                return Err("onWillCreateFiles cannot edit a file before it is created".to_owned());
            }
            self.recheck(cx).await?;
            load_save_text(self.workbench, cx, self.guard, self.models, paths).await?;
        }
        self.recheck(cx).await?;
        let workbench = self.workbench;
        workbench.update(cx, |w, cx| {
            if !self.current(w) || !edits.iter().all(|edit| allowed_in_save(self.guard, w, edit)) {
                return Err("Canceled".to_owned());
            }
            w.apply_workspace_text_edits(batch.as_ref(), &Value::Null, self.undo_group, self.label, cx)
                .map_err(|error| error["message"].as_str().unwrap_or_default().to_owned())?;
            self.guard.changed(w);
            self.models.changed(w);
            Ok(())
        }).map_err(|error| error.to_string())?
    }

    /// Also recheck the selected file and outstanding siblings after an empty
    /// response, a timeout or an explicit Skip Changes.
    async fn recheck(&self, cx: &mut AsyncApp) -> Result<(), String> {
        let paths = self.pending.iter().map(ExclusiveCreate::path).collect();
        if !self.guard.check_side_files(self.models.paths(), paths, cx).await
            || !self.workbench.update(cx, |w, _| self.current(w)).unwrap_or(false)
        {
            return Err("Canceled".to_owned());
        }
        Ok(())
    }

    async fn request(&self, group: &[Value], cx: &mut AsyncApp) -> Result<Option<(Value, SaveActionModels)>, String> {
        let request = self.workbench.update(cx, |w, _| {
            if !self.current(w) { return Err("Canceled".to_owned()) }
            let timeout = w.setting("files.participants.timeout");
            let millis = timeout.as_f64().unwrap_or_default();
            if millis <= 0.0 { return Ok(None) }
            let files = self.pending.iter().zip(group).map(|(create, edit)| {
                json!({ "target": create_target(&create.path(), &edit["newResource"]["path"]) })
            }).collect();
            let before = SaveActionModels::before_participant(w);
            let args = vec![json!(FileOperation::Create as u8), Value::Array(files), timeout];
            let call = w.host.call_cancellable("ExtHostFileSystemEventService", "$onWillRunFileOperation", args);
            Ok(Some((call, Duration::from_millis(millis as u64), before)))
        }).map_err(|error| error.to_string())??;
        let Some((call, timeout, before)) = request else { return Ok(None) };
        // Dropping the receiver cancels the host request. The deadline never
        // applies to the user's confirmation or Refactor Preview.
        let mut data = match select(call, cx.background_executor().timer(timeout)).await {
            Either::Left((Ok(Ok(data)), _)) => data,
            Either::Left((Ok(Err(error)), _)) => {
                eprintln!("[file participants] {error}");
                return Ok(None);
            }
            Either::Left((Err(_), _)) => return Err("Canceled".to_owned()),
            Either::Right(_) => return Ok(None),
        };
        if data.is_null() { return Ok(None) }
        let edits = data["edit"]["edits"].as_array().ok_or_else(|| "Invalid onWillCreateFiles workspace edit".to_owned())?;
        if edits.is_empty() { return Ok(None) }
        if edits.iter().any(|edit| kind(edit) != EditKind::Text || !edit["textEdit"].is_object()) {
            return Err("Save As supports only text edits from onWillCreateFiles".to_owned());
        }
        let needs_confirmation = edits.iter().any(|edit| edit["metadata"]["needsConfirmation"] == true);
        let names = data["extensionNames"].as_array().map(Vec::as_slice).unwrap_or_default();
        let answer = self.ask(cx, |w, window, cx| {
            w.confirm_participant_edits(FileOperation::Create as u64, names, needs_confirmation, window, cx)
        }).await?;
        if answer.is_null() { return Ok(None) }
        let preview = answer.as_bool().ok_or_else(|| "Invalid file participant confirmation".to_owned())?;
        let edit = if preview || needs_confirmation {
            self.ask(cx, |w, window, cx| w.preview_workspace_edit(&data["edit"], window, cx)).await?
        } else {
            data["edit"].take()
        };
        Ok(Some((edit, before)))
    }

    async fn ask(&self, cx: &mut AsyncApp, ask: impl FnOnce(&mut Workbench, &mut Window, &mut Context<Workbench>) -> Outcome) -> Result<Value, String> {
        let Ok(Ok(Some(answer))) = self.window.update(cx, |_, window, cx| {
            self.workbench.update(cx, |w, cx| self.current(w).then(|| ask(w, window, cx)))
        }) else { return Err("Canceled".to_owned()) };
        match answer {
            Outcome::Ready(result) => result,
            Outcome::Pending(pending) => pending.await.map_err(|_| "Canceled".to_owned())?,
        }.map_err(|error| error["message"].as_str().unwrap_or("Canceled").to_owned())
    }
}

fn create_target(path: &Path, uri_path: &Value) -> Value {
    // fsPath lowercases the Windows drive. Both events carry its URI spelling.
    let mut target = crate::editor::uri_value("file", path);
    if cfg!(windows) { target["path"].clone_from(uri_path); }
    target
}

async fn create_in_save(workbench: &WeakEntity<Workbench>, cx: &mut AsyncApp, guard: &SaveGuard, models: &SaveActionModels, create: ExclusiveCreate, uri_path: &Value, group: u64) -> Result<(), String> {
    let path = create.path();
    let receiver = workbench.update(cx, |w, _| {
        if !guard.is_current(w) || !models.is_current(w) || !guard.allows_create(w, &path) { return None }
        let (reply, receiver) = oneshot::channel();
        drop(w.host.run_files(FileJob::CreateExclusive(Box::new(create), group, reply)));
        Some(receiver)
    }).map_err(|error| error.to_string())?.ok_or_else(|| "Canceled".to_owned())?;
    let files::operations::CreatedFile { undo, written } = receiver.await.map_err(|_| "Canceled".to_owned())?.map_err(|error| error.message)?;
    // Even a failed write or a stale save must leave the creation undoable.
    let current = workbench.update(cx, |w, _| {
        w.push_file_undo(undo);
        if written.is_ok() {
            // Report the create without reloading any live side model.
            w.host.send("ExtHostFileSystemEventService", "$onDidRunFileOperation", vec![
                json!(FileOperation::Create as u8), json!([{ "target": create_target(&path, uri_path) }]),
            ]);
        }
        guard.is_current(w) && models.is_current(w) && guard.allows_create(w, &path)
    }).map_err(|error| error.to_string())?;
    if !current { return Err("Canceled".to_owned()) }
    written.map_err(|error| error.message)
}

fn allowed_in_save(guard: &SaveGuard, w: &Workbench, edit: &Value) -> bool {
    use super::host_requests::uri_parts;
    match kind(edit) {
        EditKind::Text => edit["textEdit"].is_object()
            && (edit["textEdit"]["insertAsSnippet"] != true || guard.allows_interactive_edits())
            && uri_parts(&edit["resource"]).is_ok_and(|(scheme, path)| guard.allows_text_edit(w, scheme, &path)),
        EditKind::Cell => matches!(guard, SaveGuard::SaveAs(_)) && edit["cellEdit"].is_object()
            && uri_parts(&edit["resource"]).is_ok_and(|(scheme, path)| !w.save_as_pending(scheme, &path) && guard.allows_text_edit(w, scheme, &path)),
        EditKind::File => matches!(guard, SaveGuard::SaveAs(_)), // Checked as an ExclusiveCreate.
    }
}

/// `IPosition` with a 1-based UTF-16 column.
fn position_value(lines: &[String], position: Position) -> Value {
    json!({ "lineNumber": position.line + 1, "column": utf16_column(&lines[position.line], position.column) + 1 })
}

fn range_value(lines: &[String], start: Position, end: Position) -> Value {
    json!({
        "startLineNumber": start.line + 1,
        "startColumn": utf16_column(&lines[start.line], start.column) + 1,
        "endLineNumber": end.line + 1,
        "endColumn": utf16_column(&lines[end.line], end.column) + 1,
    })
}

/// An `IRange`'s start and end as char positions, clamped to the lines.
fn range_positions(lines: &[String], range: &Value) -> (Position, Position) {
    (position_at(lines, &range["startLineNumber"], &range["startColumn"]), position_at(lines, &range["endLineNumber"], &range["endColumn"]))
}

fn position_at(lines: &[String], line: &Value, column: &Value) -> Position {
    let line = (line.as_u64().unwrap_or(1).max(1) as usize - 1).min(lines.len() - 1);
    let column = column.as_u64().unwrap_or(1).max(1) as usize - 1;
    Position::new(line, char_column(&lines[line], column))
}

#[cfg(test)]
mod tests;
