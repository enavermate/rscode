//! untitledTextEditor.test.ts 'Untitled text editors' on the workbench's untitled models; the extension host's
//! messages stand in for the service and model events.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use exthost::scan::scan_extension;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::{Value, json};

use crate::host_sync::{HostMessage, HostSync};
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;

struct Untitled<'a> {
    dir: PathBuf,
    workbench: gpui::Entity<Workbench>,
    cx: &'a mut VisualTestContext,
    host: Receiver<HostMessage>,
}

/// A workbench knowing TypeScript and JavaScript over a temp folder whose user settings are `user_settings`.
fn untitled<'a>(name: &str, user_settings: &str, cx: &'a mut TestAppContext) -> Untitled<'a> {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let languages = ["typescript-basics", "javascript"].map(|name| scan_extension(&app_root.join("extensions").join(name), true).unwrap());
    let dir = std::env::temp_dir().join(format!("rscode-untitled-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("User")).unwrap();
    std::fs::write(dir.join("User/settings.json"), user_settings).unwrap();
    let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
    let (sender, host) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, Languages::new(&languages), Arc::new(Mutex::new(settings)), HostSync::new(sender), cx);
        workbench.skip_dialogs = true;
        workbench
    });
    Untitled { dir, workbench, cx, host }
}

impl Untitled<'_> {
    fn run(&mut self, id: &str, args: Vec<Value>) {
        self.workbench.update_in(self.cx, |workbench, window, cx| drop(workbench.execute_command(id, args, window, cx)));
        self.cx.run_until_parked();
    }

    fn new_untitled_file(&mut self, language: Option<&str>) {
        let args = language.map(|language| vec![json!({ "languageId": language })]).unwrap_or_default();
        self.run("workbench.action.files.newUntitledFile", args);
    }

    fn host_request(&mut self, proxy: &'static str, method: &str, args: &[Value]) -> Value {
        self.workbench.update_in(self.cx, |workbench, window, cx| workbench.answer_host_request(proxy, method, args, window, cx)).unwrap()
    }

    /// `untitledTextEditorService.create({ initialValue })` as `$tryCreateDocument` asks for it.
    fn create(&mut self, options: Value) -> PathBuf {
        let uri = self.host_request("MainThreadDocuments", "$tryCreateDocument", &[options]);
        PathBuf::from(uri["path"].as_str().unwrap())
    }

    /// `create({ associatedResource })`: an untitled model for a file path.
    fn create_associated(&mut self, file: &str) -> PathBuf {
        let path = self.dir.join(file);
        self.host_request("MainThreadDocuments", "$tryOpenDocument", &[json!({ "scheme": "untitled", "path": path.to_string_lossy() })]);
        path
    }

    /// `textEditorModel.setValue`, as `modelService.updateModel` applies it.
    fn set_value(&mut self, path: &str, text: &str) {
        self.workbench.update(self.cx, |workbench, cx| workbench.update_model("untitled", Path::new(path), text, false, cx));
    }

    fn read<T>(&mut self, read: impl FnOnce(&Workbench) -> T) -> T {
        self.workbench.read_with(self.cx, |workbench, _| read(workbench))
    }

    fn exists(&mut self, path: &str) -> bool {
        self.read(|workbench| workbench.editors.model("untitled", Path::new(path)).is_some())
    }

    fn is_dirty(&mut self, path: impl AsRef<Path>) -> bool {
        self.read(|workbench| workbench.editors.model("untitled", path.as_ref()).unwrap().is_dirty())
    }

    fn dirty_count(&mut self) -> usize {
        self.read(|workbench| workbench.editors.all_editors().filter(|model| model.is_dirty()).count())
    }

    fn language(&mut self, path: &str) -> String {
        self.read(|workbench| workbench.editors.model("untitled", Path::new(path)).unwrap().document().language_id.clone())
    }

    fn name(&mut self, path: impl AsRef<Path>) -> String {
        self.read(|workbench| workbench.editor_name(workbench.editors.model("untitled", path.as_ref()).unwrap()))
    }

    fn explicit_language(&mut self, path: &str) -> bool {
        self.read(|workbench| workbench.text_files.preferred_languages.contains(&("untitled".to_string(), PathBuf::from(path))))
    }

    fn set_encoding(&mut self, path: &str, encoding: &str) {
        let uri = json!({ "scheme": "untitled", "path": path });
        self.workbench.update(self.cx, |workbench, cx| workbench.set_model_encoding(&uri, "untitled", Path::new(path), encoding, None, cx)).unwrap();
    }

    /// The methods of the host messages since the last call.
    fn host_messages(&mut self) -> Vec<&'static str> {
        self.host.try_iter().map(|message| message.method).collect()
    }

    fn count(&mut self, method: &str) -> usize {
        self.host_messages().iter().filter(|sent| **sent == method).count()
    }

    /// The tab labels the host got since the last call, each new one once (`onDidChangeLabel`).
    fn new_tab_labels(&mut self) -> Vec<String> {
        let mut labels: Vec<String> = Vec::new();
        for message in self.host.try_iter().filter(|message| message.method == "$acceptTabOperation" && message.args[0]["kind"] == 2) {
            let label = message.args[0]["tabDto"]["label"].as_str().unwrap().to_string();
            if labels.last() != Some(&label) {
                labels.push(label);
            }
        }
        labels
    }
}

impl Drop for Untitled<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// editorGroupView.ts doHandleCloseConfirmation: a cancelled or failed Save As vetoes the close.
#[gpui::test]
fn a_close_waits_for_save_as_to_succeed(cx: &mut TestAppContext) {
    let mut s = untitled("close-waits-for-save-as", r#"{ "window.dialogStyle": "custom" }"#, cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    s.new_untitled_file(None);
    s.new_untitled_file(None);
    s.set_value("Untitled-2", "draft");
    let target = s.dir.join("saved.txt");
    let directory = s.dir.join("User");
    for destination in [None, Some(directory)] {
        close_save_as(&mut s, destination);
        assert!(s.read(|w| w.editors.active().is_some_and(|e| e.is_dirty() && e.document().lines[0] == "draft")));
        assert!(!target.exists());
    }
    close_save_as(&mut s, Some(target.clone()));
    assert_eq!(std::fs::read(target).unwrap(), b"draft");
    assert!(s.read(|w| w.editors.editors.len() == 1 && w.editors.editors[0].document().path == Path::new("Untitled-1")));

    let associated = s.dir.join("appeared.txt");
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.api_open_editor(&[json!({ "scheme": "untitled", "path": associated.to_string_lossy() })], window, cx).unwrap();
        w.readonly_overrides.insert(("file".into(), associated.clone()), true);
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.workbench.update(s.cx, |w, cx| w.close_custom_dialog(0, cx)); // Save
    s.cx.run_until_parked();
    assert!(s.read(|w| w.dialogs.iter().any(|dialog| dialog.dialog.message.contains("marked as read-only"))));
    std::fs::write(&associated, "appeared while confirming").unwrap();
    s.workbench.update(s.cx, |w, cx| w.close_custom_dialog(0, cx)); // Save Anyway cannot approve replacing this new file.
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(&associated).unwrap(), b"appeared while confirming");
    assert!(s.is_dirty(&associated));
}

fn close_save_as(s: &mut Untitled<'_>, destination: Option<PathBuf>) {
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.workbench.update(s.cx, |w, cx| w.close_custom_dialog(0, cx)); // Save
    s.cx.run_until_parked();
    s.cx.simulate_new_path_selection(|_| destination.clone());
    s.cx.run_until_parked();
}

/// Two different DiffEditorInputs, with the same untitled primary and no ordinary tab for it.
fn draft_in_two_diffs<'a>(name: &str, cx: &'a mut TestAppContext) -> Untitled<'a> {
    let mut s = untitled(name, r#"{ "window.dialogStyle": "custom", "files.trimTrailingWhitespace": true }"#, cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    let draft = s.create(json!({ "content": "draft   " }));
    for file in ["a.txt", "b.txt"] {
        let original = s.dir.join(file);
        std::fs::write(&original, file).unwrap();
        s.run("_workbench.diff", vec![crate::editor::uri_value("file", &original), crate::editor::uri_value("untitled", &draft), Value::Null, json!([null, { "pinned": true }])]);
    }
    s.read(|w| {
        assert_eq!(w.editors.editors.len(), 2);
        assert!(w.editors.editors.iter().all(|tab| w.editors.diffs.contains_key(&tab.model_id)));
        assert!(std::rc::Rc::ptr_eq(&w.editors.tab_model(0).model, &w.editors.tab_model(1).model));
    });
    s
}

/// sideBySideEditorInput.ts `saveResultToEditor`: a diff with different sides gives way to the saved primary.
#[gpui::test]
fn save_all_replaces_a_diff_whose_only_working_copy_is_an_untitled_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all", cx);
    s.run("workbench.action.closeActiveEditor", vec![]);
    let cursor = crate::editor::Position::new(0, 3);
    s.workbench.update(s.cx, |w, _| {
        assert_eq!(w.editors.editors.len(), 1);
        assert!(w.editors.active_diff().is_some());
        w.editors.active_mut().unwrap().move_to(cursor, false);
    });
    let saved = s.dir.join("saved.txt");
    s.run("saveAll", vec![]);
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(&saved).unwrap(), b"draft");
    assert!(!s.exists("Untitled-1"));
    s.read(|w| {
        assert_eq!(w.editors.editors.len(), 1);
        assert!(w.editors.active_diff().is_none());
        let editor = w.editors.tab_model(0);
        assert!(editor.document().is("file", &saved));
        assert!(!editor.preview && !editor.is_dirty());
        assert_eq!(editor.selection().head, cursor);
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    assert!(s.read(|w| w.editors.editors.is_empty() && w.dialogs.is_empty()));
}

/// editorService.ts `save` replaces an untitled input across groups. Each group can already have
/// another diff of that draft or a tab for the destination.
#[gpui::test]
fn save_all_replaces_shared_diff_drafts_in_each_group_and_keeps_unrelated_edits(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-groups", cx);
    s.run("workbench.action.splitEditor", vec![]);
    let saved = s.dir.join("saved.txt");
    std::fs::write(&saved, "old").unwrap();
    let (group, existing) = s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(saved.clone(), false, window, cx);
        (w.editors.id, w.editors.active_tab().unwrap().model_id)
    });
    s.run("saveAll", vec![]);
    s.new_untitled_file(None);
    s.set_value("Untitled-2", "unrelated edits");
    let unrelated = s.read(|w| w.editors.active_tab().unwrap().model_id);
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(&saved).unwrap(), b"draft");
    assert!(!s.exists("Untitled-1"));
    s.read(|w| {
        assert_eq!(w.editors.id, group);
        let active = w.editors.active_tab().unwrap();
        assert_eq!(active.model_id, unrelated);
        assert!(active.is_dirty());
        assert_eq!(active.document().lines[0], "unrelated edits");
        assert!(w.editors.diffs.is_empty());
        assert_eq!(w.editors.all_tabs().count(), 3);
        let tabs: Vec<_> = w.editors.all_tabs().filter(|tab| tab.document().is("file", &saved)).collect();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].model_id, existing);
        assert!(tabs.iter().all(|tab| !tab.preview && !tab.is_dirty() && tab.document().lines[0] == "draft"));
        assert!(std::rc::Rc::ptr_eq(&tabs[0].model, &tabs[1].model));
    });
}

fn save_all_as(s: &mut Untitled<'_>, destination: Option<PathBuf>) -> futures::channel::oneshot::Receiver<Result<Value, Value>> {
    let crate::commands::Outcome::Pending(saved) = s.workbench.update(s.cx, |w, cx| w.save_all(true, cx)) else { panic!("Save All waits for the picker") };
    s.cx.run_until_parked();
    s.cx.simulate_new_path_selection(|_| destination.clone());
    s.cx.run_until_parked();
    saved
}

fn draft_on_both_sides(s: &mut Untitled<'_>) -> u32 {
    let path = s.create(json!({ "content": "shared" }));
    let uri = crate::editor::uri_value("untitled", &path);
    s.run("_workbench.diff", vec![uri.clone(), uri, Value::Null, json!([null, { "pinned": true }])]);
    s.workbench.update(s.cx, |w, _| {
        let id = w.editors.active_tab().unwrap().model_id;
        let input = w.editors.diffs.get_mut(&id).unwrap();
        input.original_editor.as_mut().unwrap().move_to(crate::editor::Position::new(0, 1), false);
        input.modified_editor.as_mut().unwrap().move_to(crate::editor::Position::new(0, 4), false);
        id
    })
}

/// sideBySideEditorInput.ts `saveResultToEditor`: identical inputs keep two views of the saved primary.
#[gpui::test]
fn saving_an_identical_diff_keeps_both_views_and_confirms_closing_the_one_dirty_tab(cx: &mut TestAppContext) {
    let mut s = untitled("diff-save-identical", r#"{ "window.dialogStyle": "custom" }"#, cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    let old = draft_on_both_sides(&mut s);
    let target = s.dir.join("saved.txt");
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert!(!s.exists("Untitled-1"));
    let assert_views = |w: &Workbench| {
        assert!(w.editors.diffs.is_empty());
        assert_eq!(w.editors.editors.len(), 1);
        let primary = w.editors.active_tab().unwrap();
        assert_ne!(primary.model_id, old);
        assert!(w.editors.plain_side_by_sides.contains(&primary.model_id));
        let secondary = w.editors.group_active_tab(w.editors.side_group().unwrap()).unwrap();
        assert_ne!(primary.model_id, secondary.model_id);
        assert!(std::rc::Rc::ptr_eq(&primary.model, &secondary.model));
        assert!(primary.document().is("file", &target) && !primary.is_dirty());
        assert!(!primary.preview && !secondary.preview);
        assert_eq!(primary.selection().head, crate::editor::Position::new(0, 4));
        assert_eq!(secondary.selection().head, crate::editor::Position::new(0, 1));
    };
    s.read(assert_views);
    s.run("workbench.action.closeActiveEditor", vec![]);
    assert!(s.read(|w| w.editors.editors.is_empty() && w.editors.side_by_sides.is_empty() && w.dialogs.is_empty()));
    s.run("workbench.action.reopenClosedEditor", vec![]);
    s.read(assert_views);
    let owner = s.workbench.update(s.cx, |w, cx| {
        let owner = w.editors.id;
        w.activate_group(w.editors.side_group().unwrap());
        w.update_model("file", &target, "shared\nchanged", false, cx);
        w.editors.active_mut().unwrap().move_to(crate::editor::Position::new(1, 3), false);
        owner
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.editors.side_group_owner(w.editors.id), Some(owner));
        assert_eq!(w.dialogs.len(), 1, "the secondary pane closes with its owner");
        w.close_custom_dialog(1, cx);
    });
    s.cx.run_until_parked();
    assert!(s.read(|w| w.editors.id == owner && w.editors.editors.is_empty() && w.editors.side_by_sides.is_empty()));
    assert_eq!(std::fs::read(&target).unwrap(), b"shared");
    s.run("workbench.action.reopenClosedEditor", vec![]);
    s.read(|w| {
        let primary = w.editors.active_tab().unwrap();
        let secondary = w.editors.group_active_tab(w.editors.side_group().unwrap()).unwrap();
        assert!(primary.document().is("file", &target));
        assert!(std::rc::Rc::ptr_eq(&primary.model, &secondary.model));
    });
    s.workbench.update(s.cx, |w, cx| {
        w.activate_group(w.editors.side_group().unwrap());
        w.update_model("file", &target, "saved from secondary", false, cx);
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.editors.side_group_owner(w.editors.id), Some(owner));
        assert_eq!(w.dialogs.len(), 1);
        w.close_custom_dialog(0, cx);
    });
    s.cx.run_until_parked();
    assert!(s.read(|w| w.editors.id == owner && w.editors.editors.is_empty() && w.editors.side_by_sides.is_empty()));
    assert_eq!(std::fs::read(&target).unwrap(), b"saved from secondary");
}

#[gpui::test]
fn closing_a_saved_pair_does_not_discard_after_switching_to_an_unrelated_group(cx: &mut TestAppContext) {
    let mut s = untitled("diff-close-other-owner", r#"{ "window.dialogStyle": "custom" }"#, cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    draft_on_both_sides(&mut s);
    let target = s.dir.join("saved.txt");
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    let owner = s.workbench.update(s.cx, |w, cx| {
        w.update_model("file", &target, "keep", false, cx);
        w.editors.id
    });
    s.run("workbench.action.newGroupRight", vec![]);
    let other = s.workbench.update(s.cx, |w, _| {
        let other = w.editors.id;
        w.activate_group(owner);
        w.activate_group(w.editors.side_group().unwrap());
        other
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.dialogs.len(), 1);
        w.activate_group(other);
        w.close_custom_dialog(1, cx);
    });
    s.cx.run_until_parked();
    s.read(|w| {
        assert_eq!(w.editors.id, other);
        let tab = w.editors.group_active_tab(owner).unwrap();
        assert!(w.editors.identical_secondary(tab).is_some());
        assert!(tab.is_dirty());
        assert_eq!(tab.document().lines[0], "keep");
    });
}

#[gpui::test]
fn saving_an_identical_diff_does_not_convert_the_existing_plain_file_tab(cx: &mut TestAppContext) {
    let mut s = untitled("diff-save-identical-existing", r#"{ "window.dialogStyle": "custom" }"#, cx);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "old").unwrap();
    let existing = s.workbench.update_in(s.cx, |w, window, cx| {
        w.skip_dialogs = false;
        w.open_file(target.clone(), true, window, cx);
        w.editors.active_tab().unwrap().model_id
    });
    draft_on_both_sides(&mut s);
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    s.read(|w| {
        assert_eq!(w.editors.editors.len(), 2);
        let plain = w.editors.editors.iter().find(|tab| tab.model_id == existing).unwrap();
        let pair = w.editors.active_tab().unwrap();
        assert!(!w.editors.side_by_sides.contains_key(&existing));
        assert!(w.editors.side_by_sides.contains_key(&pair.model_id));
        assert!(std::rc::Rc::ptr_eq(&plain.model, &pair.model));
        assert_ne!(w.host.published_tab_id(w.editors.id, plain), w.host.published_tab_id(w.editors.id, pair));
    });
    s.workbench.update(s.cx, |w, cx| {
        w.update_model("file", &target, "later", false, cx);
        for editor in w.editors.all_tabs_mut() {
            editor.sync_with_model();
            let column = if editor.model_id == existing { 2 } else { 1 };
            editor.move_to(crate::editor::Position::new(0, column), false);
        }
        w.editors.active_mut().unwrap().move_to(crate::editor::Position::new(0, 4), false);
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.read(|w| {
        assert!(w.dialogs.is_empty() && w.editors.side_by_sides.is_empty());
        let file = w.editors.active_tab().unwrap();
        assert_eq!(file.model_id, existing);
        assert!(file.is_dirty());
        assert_eq!(file.document().lines[0], "later");
    });
    s.run("workbench.action.reopenClosedEditor", vec![]);
    s.read(|w| {
        assert_eq!(w.editors.editors.len(), 2);
        let plain = w.editors.editors.iter().find(|tab| tab.model_id == existing).unwrap();
        let pair = w.editors.active_tab().unwrap();
        let secondary = w.editors.group_active_tab(w.editors.side_group().unwrap()).unwrap();
        assert!(!w.editors.side_by_sides.contains_key(&existing));
        assert!(std::rc::Rc::ptr_eq(&plain.model, &pair.model));
        assert!(std::rc::Rc::ptr_eq(&plain.model, &secondary.model));
        assert_eq!(plain.selection().head, crate::editor::Position::new(0, 2));
        assert_eq!(pair.selection().head, crate::editor::Position::new(0, 4));
        assert_eq!(secondary.selection().head, crate::editor::Position::new(0, 1));
        assert!(plain.is_dirty());
        assert_eq!(plain.document().lines[0], "later");
    });
    // Discard reverts through the plain editor. The pair still has its cursor on the removed
    // line when close_confirmed closes it before another frame can sync the views.
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.editors.editors[0].model_id, existing);
        assert_eq!(w.editors.active_index(), Some(1));
        w.update_model("file", &target, "later\nsecond", false, cx);
        let pair = &mut w.editors.editors[1];
        pair.sync_with_model();
        pair.move_to(crate::editor::Position::new(1, 3), false);
        w.editors.activate(0);
        w.editors_changed(cx);
    });
    s.run("workbench.action.closeAllEditors", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.dialogs.len(), 1);
        assert_eq!(w.editors.editors[1].selection().head.line, 1);
        w.close_custom_dialog(1, cx);
    });
    s.cx.run_until_parked();
    assert!(s.read(|w| w.dialogs.is_empty() && w.editors.editors.is_empty() && w.editors.side_by_sides.is_empty()));
    assert_eq!(std::fs::read(&target).unwrap(), b"shared");
}

/// A pending Save As can return focus to the secondary pane or leave another tab active.
#[gpui::test]
fn save_as_of_a_saved_pair_replaces_its_owner_and_preserves_both_views(cx: &mut TestAppContext) {
    let mut s = untitled("diff-pair-save-again", "{}", cx);
    let source = s.dir.join("first.txt");
    std::fs::write(&source, "old").unwrap();
    let (owner, plain) = s.workbench.update_in(s.cx, |w, window, cx| {
        w.skip_dialogs = false;
        w.open_file(source.clone(), true, window, cx);
        (w.editors.id, w.editors.active_tab().unwrap().model_id)
    });
    draft_on_both_sides(&mut s);
    let mut saved = save_all_as(&mut s, Some(source.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    s.workbench.update(s.cx, |w, cx| {
        w.update_model("file", &source, "shared\nedited", false, cx);
        w.editors.active_mut().unwrap().move_to(crate::editor::Position::new(1, 4), false);
        w.activate_group(w.editors.side_group().unwrap());
        w.editors.active_mut().unwrap().sync_with_model();
        w.editors.active_mut().unwrap().move_to(crate::editor::Position::new(1, 1), false);
    });
    for (name, secondary_focused) in [("second.txt", true), ("third.txt", false)] {
        let target = s.dir.join(name);
        s.workbench.update(s.cx, |w, _| {
            w.leave_side_group();
            if secondary_focused { w.activate_group(w.editors.side_group().unwrap()); }
        });
        s.run("workbench.action.files.saveAs", vec![]);
        if secondary_focused {
            assert!(s.read(|w| w.editors.side_group_owner(w.editors.id) == Some(owner)));
        }
        s.cx.simulate_new_path_selection(|_| Some(target.clone()));
        s.cx.run_until_parked();
        assert_eq!(std::fs::read(&target).unwrap(), b"shared\nedited");
        assert_eq!(std::fs::read(&source).unwrap(), b"shared");
        s.read(|w| {
            let tabs = w.editors.group_tabs(owner).0;
            assert_eq!(tabs.len(), 2);
            assert_eq!(tabs[0].model_id, plain);
            assert!(tabs[0].document().is("file", &source));
            let pair = w.editors.group_active_tab(owner).unwrap();
            let secondary = w.editors.identical_secondary(pair).expect("two views of the new file");
            assert!(pair.document().is("file", &target));
            assert_eq!(pair.selection().head, crate::editor::Position::new(1, 4));
            assert_eq!(secondary.selection().head, crate::editor::Position::new(1, 1));
            assert_eq!(w.editors.id, if secondary_focused { w.editors.side_by_sides[&pair.model_id] } else { owner });
            assert!(!w.editors.models.iter().any(|file| file.document().is("file", &target)));
        });
    }
}

/// FormatOnSaveParticipant can complete asynchronously even when it finds no formatter.
#[gpui::test]
fn save_all_waits_for_format_on_save_without_a_provider_before_replacing_both_diffs(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-no-formatter", cx);
    s.workbench.update(s.cx, |w, _| w.update_user_setting("editor.formatOnSave", json!(true)));
    let target = s.dir.join("saved.txt");
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert_eq!(std::fs::read(&target).unwrap(), b"draft");
    assert!(!s.exists("Untitled-1"));
    s.read(|w| {
        assert!(w.editors.diffs.is_empty());
        assert_eq!(w.editors.editors.len(), 1);
        let file = w.editors.tab_model(0);
        assert!(file.document().is("file", &target) && !file.is_dirty() && !file.preview);
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    assert!(s.read(|w| w.editors.editors.is_empty() && w.dialogs.is_empty()));
}

fn format_save_all(s: &mut Untitled<'_>) {
    s.workbench.update(s.cx, |w, _| {
        w.update_user_setting("editor.formatOnSave", json!(true));
        w.language_features.register("$registerDocumentFormattingSupport", vec![json!(9), json!("*"), json!({ "value": "test.ext" }), json!("Formatter")]);
    });
}

fn pending_formatter(s: &Untitled<'_>) -> HostMessage {
    s.host.try_iter().find(|m| m.method == "$provideDocumentFormattingEdits").expect("Save As waits for formatting")
}

fn delayed_auto_save(s: &mut Untitled<'_>) {
    s.workbench.update(s.cx, |w, cx| {
        w.update_user_setting("files.autoSave", json!("afterDelay"));
        w.update_user_setting("files.autoSaveDelay", json!(50));
        w.auto_save_models_changed(cx);
    });
    s.cx.run_until_parked();
}

fn advance_auto_save(s: &mut Untitled<'_>) {
    s.workbench.update(s.cx, |_, cx| cx.notify());
    s.cx.run_until_parked();
    s.cx.executor().advance_clock(Duration::from_millis(60));
    s.cx.run_until_parked();
}

#[gpui::test]
fn configuring_a_default_formatter_does_not_keep_the_save_as_destination_reserved(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-configure-formatter", cx);
    format_save_all(&mut s);
    delayed_auto_save(&mut s);
    s.workbench.update(s.cx, |w, _| {
        w.language_features.register("$registerDocumentFormattingSupport", vec![json!(10), json!("*"), json!({ "value": "test.second" }), json!("Second")]);
    });
    let target = s.dir.join("saved.txt");
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert_eq!(std::fs::read(&target).unwrap(), b"draft");
    s.workbench.update(s.cx, |w, cx| {
        let configure = w.notifications.model.items.iter().find(|item| {
            item.priority == crate::notifications::Priority::Silent && item.primary.iter().any(|action| action.label == "Configure...")
        }).expect("the formatter notification is still waiting for a choice");
        assert!(w.notifications.replies.contains_key(&configure.key));
        assert!(!w.save_as_pending("file", &target));
        w.update_model("file", &target, "manual   ", false, cx);
    });
    s.run("workbench.action.files.save", vec![]);
    assert_eq!(std::fs::read(&target).unwrap(), b"manual");
    s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, "automatic", false, cx));
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"automatic");
}

fn organize_imports_on_save(s: &mut Untitled<'_>) {
    s.workbench.update(s.cx, |w, _| {
        w.update_user_setting("editor.codeActionsOnSave", json!({ "source.organizeImports": "explicit" }));
        w.language_features.register("$registerCodeActionSupport", vec![json!(7), json!("*"), json!({}), json!("test"), json!("test.ext"), json!(true)]);
    });
}

fn pending_organize_imports(s: &Untitled<'_>) -> HostMessage {
    s.host.try_iter().find(|m| m.method == "$provideCodeActions" && m.args[3]["only"] == "source.organizeImports").unwrap()
}

fn organize_imports_via_command(s: &mut Untitled<'_>) {
    organize_imports_on_save(s);
    s.workbench.update_in(s.cx, |w, window, cx| {
        let register = exthost::session::ForwardedRequest { req: 1, proxy: "MainThreadCommands", method: "$registerCommand".into(), args: vec![json!("test.organize")] };
        drop(w.handle_host_request(register, window, cx));
    });
}

/// codeAction.ts `applyCodeAction` awaits the resolved command even when it supplies no edit.
#[gpui::test]
fn save_as_waits_for_a_resolved_source_command_before_replacing_the_file(cx: &mut TestAppContext) {
    let mut s = untitled("save-as-source-command", "{}", cx);
    let source = s.dir.join("source.txt");
    let target = s.dir.join("saved.txt");
    std::fs::write(&source, "original").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(source.clone(), true, window, cx);
        w.update_model("file", &source, "changed", false, cx);
    });
    organize_imports_via_command(&mut s);
    let mut saved = s.workbench.update(s.cx, |w, cx| w.do_save_as("file", &source, target.clone(), Default::default(), cx));
    s.cx.run_until_parked();
    let action = pending_organize_imports(&s);
    action.reply.unwrap().send(Ok(json!({ "cacheId": 1, "actions": [
        { "title": "Order", "kind": "source.organizeImports", "cacheId": [1, 0] }
    ] }))).unwrap();
    s.cx.run_until_parked();
    let resolve = s.host.try_iter().find(|m| m.method == "$resolveCodeAction").unwrap();
    resolve.reply.unwrap().send(Ok(json!({ "command": { "id": "test.organize", "arguments": [action.args[1]] } }))).unwrap();
    s.cx.run_until_parked();
    let command = s.host.try_iter().find(|m| m.method == "$executeContributedCommand").expect("the resolved command runs");
    assert_eq!(command.args, [json!("test.organize"), crate::editor::uri_value("file", &target)]);
    assert!(saved.try_recv().unwrap().is_none() && !target.exists());
    command.reply.unwrap().send(Ok(Value::Null)).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(true));
    assert_eq!(std::fs::read(&source).unwrap(), b"original");
    assert_eq!(std::fs::read(&target).unwrap(), b"changed");
    assert!(s.read(|w| w.editors.active_tab().unwrap().document().is("file", &target)));
}

#[gpui::test]
fn save_as_rechecks_both_models_after_a_source_action_command(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-command-race", cx);
    organize_imports_via_command(&mut s);
    let target = s.dir.join("saved.txt");
    std::fs::write(&target, "original").unwrap();
    for edit_source in [true, false] {
        let mut saved = save_all_as(&mut s, Some(target.clone()));
        let action = pending_organize_imports(&s);
        let insert = json!({ "range": { "startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 1 }, "text": "ordered " });
        action.reply.unwrap().send(Ok(json!({ "actions": [{
            "title": "Order", "kind": "source.organizeImports", "command": { "id": "test.organize" },
            "edit": { "edits": [{ "resource": action.args[1], "textEdit": insert }] }
        }] }))).unwrap();
        s.cx.run_until_parked();
        let command = s.host.try_iter().find(|m| m.method == "$executeContributedCommand").expect("the command follows the edit");
        assert!(saved.try_recv().unwrap().is_none());
        assert!(s.read(|w| w.editors.model("file", &target).unwrap().document().lines[0].starts_with("ordered ")));
        if edit_source {
            s.set_value("Untitled-1", "later");
        } else {
            s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, "independent", false, cx));
        }
        command.reply.unwrap().send(Ok(Value::Null)).unwrap();
        s.cx.run_until_parked();
        assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        s.read(|w| {
            assert!(!w.save_as_pending("file", &target));
            assert_eq!(w.editors.diffs.len(), 2);
            assert!(w.editors.tab_model(0).is_dirty());
            assert_eq!(w.editors.tab_model(0).document().lines[0], "later");
            let file = w.editors.model("file", &target);
            if edit_source {
                assert!(file.is_none());
            } else {
                assert!(file.is_some_and(|file| file.is_dirty() && file.document().lines[0] == "independent"));
            }
        });
    }
}

#[gpui::test]
fn save_all_keeps_a_newer_diff_draft_and_accepts_the_next_save_participants_edits(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-newer", cx);
    format_save_all(&mut s);
    delayed_auto_save(&mut s);
    let target = s.dir.join("saved.txt");
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let formatter = pending_formatter(&s);
    assert_eq!(formatter.args[1]["scheme"], "file");
    assert!(saved.try_recv().unwrap().is_none() && !target.exists());
    s.set_value("Untitled-1", "later");
    advance_auto_save(&mut s);
    assert!(!target.exists(), "a pending destination cannot auto save the older draft");
    let formatted = json!([{ "range": { "startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 1 }, "text": "formatted " }]);
    formatter.reply.unwrap().send(Ok(formatted.clone())).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
    assert!(!target.exists());
    s.read(|w| {
        assert!(w.editors.model("file", &target).is_none(), "no stale copy for auto save");
        assert_eq!(w.editors.diffs.len(), 2);
        for index in 0..2 {
            let draft = w.editors.tab_model(index);
            assert!(draft.is_dirty());
            assert_eq!(draft.document().lines[0], "later");
        }
    });
    organize_imports_on_save(&mut s);
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let action = pending_organize_imports(&s);
    let mut insert = formatted[0].clone();
    insert["text"] = json!("ordered ");
    action.reply.unwrap().send(Ok(json!({ "actions": [{
        "title": "Order", "kind": "source.organizeImports", "edit": { "edits": [{ "resource": action.args[1], "textEdit": insert }] }
    }] }))).unwrap();
    s.cx.run_until_parked();
    pending_formatter(&s).reply.unwrap().send(Ok(formatted)).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert_eq!(std::fs::read(&target).unwrap(), b"formatted ordered later");
    assert!(!s.exists("Untitled-1"));
    s.read(|w| {
        assert!(w.editors.diffs.is_empty());
        let file = w.editors.tab_model(0);
        assert!(file.document().is("file", &target) && !file.is_dirty());
        assert_eq!(file.document().lines[0], "formatted ordered later");
    });
}

#[gpui::test]
fn save_as_accepts_a_source_action_editing_the_destination_and_another_file(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-action-batch", cx);
    organize_imports_on_save(&mut s);
    let target = s.dir.join("saved.txt");
    let other = s.dir.join("other.txt");
    std::fs::write(&other, "other").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| w.open_file(other.clone(), true, window, cx));
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let action = pending_organize_imports(&s);
    let insert = json!({ "range": { "startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 1 }, "text": "ordered " });
    action.reply.unwrap().send(Ok(json!({ "actions": [{
        "title": "Order", "kind": "source.organizeImports", "edit": { "edits": [
            { "resource": action.args[1], "textEdit": insert },
            { "resource": crate::editor::uri_value("file", &other), "textEdit": insert }
        ] }
    }] }))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert_eq!(std::fs::read(&target).unwrap(), b"ordered draft");
    assert_eq!(std::fs::read(&other).unwrap(), b"other");
    assert!(!s.exists("Untitled-1"));
    s.read(|w| {
        assert!(w.editors.diffs.is_empty());
        assert!(!w.editors.model("file", &target).unwrap().is_dirty());
        let edited = w.editors.model("file", &other).unwrap();
        assert!(edited.is_dirty());
        assert_eq!(edited.document().lines[0], "ordered other");
    });
}

#[gpui::test]
fn save_as_rejects_an_action_requiring_confirmation_before_applying_any_edits(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-action-confirm", cx);
    organize_imports_on_save(&mut s);
    delayed_auto_save(&mut s);
    let target = s.dir.join("saved.txt");
    let other = s.dir.join("other.txt");
    std::fs::write(&other, "other").unwrap();
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let action = pending_organize_imports(&s);
    let insert = json!({ "range": { "startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 1 }, "text": "unexpected " });
    action.reply.unwrap().send(Ok(json!({ "actions": [{
        "title": "Confirm", "kind": "source.organizeImports", "edit": { "edits": [
            { "resource": crate::editor::uri_value("file", &other), "textEdit": insert },
            { "resource": action.args[1], "textEdit": insert, "metadata": { "needsConfirmation": true } }
        ] }
    }] }))).unwrap();
    advance_auto_save(&mut s);
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
    assert!(!target.exists());
    assert_eq!(std::fs::read(&other).unwrap(), b"other");
    assert!(s.is_dirty("Untitled-1"));
    s.read(|w| {
        assert_eq!(w.editors.diffs.len(), 2);
        assert!(w.editors.model("file", &target).is_none());
        assert!(w.editors.model("file", &other).is_none());
    });
}

#[gpui::test]
fn save_all_does_not_save_over_edits_to_the_target_while_the_formatter_is_pending(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-target-changed", cx);
    format_save_all(&mut s);
    delayed_auto_save(&mut s);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "old").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| w.open_file(target.clone(), true, window, cx));
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let formatter = pending_formatter(&s);
    s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, "another edit", false, cx));
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert!(s.is_dirty("Untitled-1"));
    s.read(|w| {
        assert_eq!(w.editors.diffs.len(), 2);
        let file = w.editors.model("file", &target).unwrap();
        assert!(file.is_dirty());
        assert_eq!(file.document().lines[0], "another edit");
    });
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"another edit", "automatic saves resume after the reservation ends");
}

#[gpui::test]
fn cancelled_save_as_preserves_dirty_tracking_across_undo_and_redo(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-rollback-undo", cx);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "original").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(target.clone(), true, window, cx);
        w.update_model("file", &target, "saved", false, cx);
    });
    s.run("workbench.action.files.save", vec![]);
    assert_eq!(std::fs::read(&target).unwrap(), b"saved");
    format_save_all(&mut s);
    let check = |w: &Workbench, text: &str, dirty: bool| {
        let file = w.editors.active().unwrap();
        assert!(file.document().is("file", &target));
        assert_eq!(file.document().lines[0], text);
        assert_eq!(file.is_dirty(), dirty);
        (file.alternative_version_id(), file.text_model().version_id)
    };
    for (draft, before, previous, dirty) in [("changed", "saved", "original", false), ("changed again", "unsaved", "saved", true)] {
        if dirty {
            s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, before, false, cx));
        }
        let (alternative, revision) = s.read(|w| check(w, before, dirty));
        let mut saved = s.workbench.update(s.cx, |w, cx| w.do_save_as("untitled", Path::new("Untitled-1"), target.clone(), Default::default(), cx));
        s.cx.run_until_parked();
        let formatter = pending_formatter(&s);
        let staged = s.read(|w| w.editors.model("file", &target).unwrap().text_model().version_id);
        s.set_value("Untitled-1", draft);
        formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
        s.cx.run_until_parked();
        assert_eq!(saved.try_recv().unwrap(), Some(false));
        assert_eq!(std::fs::read(&target).unwrap(), b"saved");
        let (restored, rolled_back) = s.read(|w| check(w, before, dirty));
        assert_eq!(restored, alternative);
        assert!(revision < staged && staged < rolled_back);
        s.run("undo", vec![]);
        s.read(|w| check(w, previous, !dirty));
        s.run("redo", vec![]);
        let (redone, after_redo) = s.read(|w| check(w, before, dirty));
        assert_eq!(redone, alternative);
        assert!(after_redo > rolled_back);
        s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, "next edit", false, cx));
        let (next, after_edit) = s.read(|w| check(w, "next edit", true));
        assert_eq!(next, after_edit);
        assert!(next > after_redo);
        s.run("undo", vec![]);
        assert_eq!(s.read(|w| check(w, before, dirty)).0, alternative);
    }
}

#[gpui::test]
fn cancelling_save_as_keeps_a_redo_that_predates_staging(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-rollback-redo", cx);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "original").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(target.clone(), true, window, cx);
        w.update_model("file", &target, "prior edit", false, cx);
    });
    s.run("undo", vec![]);
    let check = |w: &Workbench, text: &str, dirty: bool| {
        let file = w.editors.active().unwrap();
        assert!(file.document().is("file", &target));
        assert_eq!(file.document().lines[0], text);
        assert_eq!(file.is_dirty(), dirty);
    };
    s.read(|w| check(w, "original", false));
    format_save_all(&mut s);
    let mut save = s.workbench.update(s.cx, |w, cx| w.do_save_as("untitled", Path::new("Untitled-1"), target.clone(), Default::default(), cx));
    s.cx.run_until_parked();
    let formatter = pending_formatter(&s);
    s.read(|w| check(w, "draft", true));
    s.set_value("Untitled-1", "later");
    formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(save.try_recv().unwrap(), Some(false));
    assert!(s.is_dirty("Untitled-1"));
    assert!(s.read(|w| !w.save_as_pending("file", &target)));
    s.read(|w| check(w, "original", false));
    s.run("redo", vec![]);
    s.read(|w| check(w, "prior edit", true));
    s.run("undo", vec![]);
    s.read(|w| check(w, "original", false));
    assert_eq!(std::fs::read(&target).unwrap(), b"original");
}

#[gpui::test]
fn pending_save_as_excludes_other_saves_of_its_target_and_restores_prior_edits_on_cancel(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-reserved", cx);
    let target = s.dir.join("existing.txt");
    let other = s.dir.join("other.txt");
    std::fs::write(&target, "old").unwrap();
    std::fs::write(&other, "other").unwrap();
    format_save_all(&mut s);
    delayed_auto_save(&mut s);
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(other.clone(), true, window, cx);
        w.open_file(target.clone(), true, window, cx);
        w.update_model("file", &target, "prior edits", false, cx);
        w.auto_save_models_changed(cx); // A timer already exists when Save As starts.
    });
    s.cx.run_until_parked();
    let mut saved = s.workbench.update(s.cx, |w, cx| {
        w.do_save_as("untitled", Path::new("Untitled-1"), target.clone(), Default::default(), cx)
    });
    s.cx.run_until_parked();
    let formatter = pending_formatter(&s);
    let uri = crate::editor::uri_value("file", &target);
    s.workbench.update(s.cx, |w, cx| {
        let mut explicit = w.try_save_document(&uri, cx).unwrap();
        assert_eq!(explicit.try_recv().unwrap(), Some(false));
        let mut competing = w.do_save_as("untitled", Path::new("Untitled-1"), target.clone(), Default::default(), cx);
        assert_eq!(competing.try_recv().unwrap(), Some(false));
        w.update_model("file", &other, "independent", false, cx);
    });
    s.run("workbench.action.files.saveWithoutFormatting", vec![]);
    s.run("workbench.files.action.saveIgnoreModifiedSince", vec![uri]);
    advance_auto_save(&mut s);
    assert!(saved.try_recv().unwrap().is_none());
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert_eq!(std::fs::read(&other).unwrap(), b"independent");
    s.set_value("Untitled-1", "new draft");
    formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(false));
    s.read(|w| {
        let file = w.editors.model("file", &target).unwrap();
        assert_eq!(file.document().lines[0], "prior edits");
        assert!(file.is_dirty());
    });
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"prior edits");
}

#[gpui::test]
fn discarding_the_diff_draft_does_not_release_its_staged_target_for_auto_save(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-discard-pending", cx);
    format_save_all(&mut s);
    delayed_auto_save(&mut s);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "original").unwrap();
    let mut saved = save_all_as(&mut s, Some(target.clone()));
    let formatter = pending_formatter(&s);
    close_shared_draft(&mut s, 1);
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"original");
    formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
    assert!(s.read(|w| w.editors.model("file", &target).is_none() && !w.save_as_pending("file", &target)));
    advance_auto_save(&mut s);
    assert_eq!(std::fs::read(&target).unwrap(), b"original");
}

#[gpui::test]
fn save_all_keeps_a_file_that_appears_while_formatting_the_diff_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-target-appeared", cx);
    format_save_all(&mut s);
    for (name, held_by_host) in [("appeared.txt", false), ("opened.txt", true)] {
        let target = s.dir.join(name);
        let mut saved = save_all_as(&mut s, Some(target.clone()));
        let formatter = pending_formatter(&s);
        if held_by_host {
            let uri = crate::editor::uri_value("file", &target);
            s.workbench.update(s.cx, |w, cx| w.try_open_document(&uri, &json!({}), &Value::Null, false, cx)).unwrap();
        }
        std::fs::write(&target, "another writer").unwrap();
        formatter.reply.unwrap().send(Ok(json!([]))).unwrap();
        s.cx.run_until_parked();
        assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
        assert_eq!(std::fs::read(&target).unwrap(), b"another writer");
        assert!(s.is_dirty("Untitled-1"));
        s.read(|w| {
            assert_eq!(w.editors.diffs.len(), 2);
            assert_eq!(w.editors.tab_model(0).document().lines[0], "draft   ");
            assert!(!w.save_as_pending("file", &target));
            let file = w.editors.model("file", &target);
            assert_eq!(file.is_some(), held_by_host);
            if let Some(file) = file {
                assert!(!file.is_dirty());
                assert_eq!(file.document().lines[0], "");
            }
            assert_save_as_error_without_file_actions(w, &target);
        });
    }
    let retry = s.dir.join("retry.txt");
    let mut saved = save_all_as(&mut s, Some(retry.clone()));
    pending_formatter(&s).reply.unwrap().send(Ok(json!([]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(true))));
    assert_eq!(std::fs::read(retry).unwrap(), b"draft");
    assert_eq!(std::fs::read(s.dir.join("opened.txt")).unwrap(), b"another writer");
}

fn assert_save_as_error_without_file_actions(w: &Workbench, target: &Path) {
    let uri = crate::editor::uri_string("file", target);
    let error = w.notifications.model.items.iter().find(|item| item.id.as_deref() == Some(uri.as_str())).unwrap();
    assert!(error.message.text().contains("Save As"));
    assert!(error.primary.is_empty() && error.secondary.is_empty(), "the destination no longer contains the failed revision");
}

#[gpui::test]
fn cancelled_or_failed_save_all_preserves_both_diffs_and_their_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-failed", cx);
    s.workbench.update(s.cx, |w, _| w.update_user_setting("editor.formatOnSave", json!(true)));
    let ids = s.read(|w| w.editors.editors.iter().map(|tab| tab.model_id).collect::<Vec<_>>());
    for destination in [None, Some(s.dir.join("User")), Some(s.dir.join("missing/fail.txt"))] {
        let mut saved = save_all_as(&mut s, destination.clone());
        assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
        s.read(|w| {
            if let Some(target) = &destination { assert_save_as_error_without_file_actions(w, target); }
            assert_eq!(w.editors.editors.iter().map(|tab| tab.model_id).collect::<Vec<_>>(), ids);
            for index in 0..2 {
                let draft = w.editors.tab_model(index);
                assert!(draft.document().is("untitled", Path::new("Untitled-1")) && draft.is_dirty());
                assert_eq!(draft.document().lines[0], "draft   ");
            }
        });
    }
}

#[gpui::test]
fn save_all_keeps_a_diff_that_only_uses_the_draft_as_its_original(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-original", cx);
    let (other, saved) = (s.dir.join("other.txt"), s.dir.join("saved.txt"));
    std::fs::write(&other, "other").unwrap();
    let original = crate::editor::uri_value("untitled", Path::new("Untitled-1"));
    s.run("_workbench.diff", vec![original, crate::editor::uri_value("file", &other)]);
    let tab = s.read(|w| w.editors.active_tab().unwrap().model_id);
    s.run("saveAll", vec![]);
    s.workbench.update(s.cx, |w, cx| w.update_model("file", &other, "new edits", false, cx));
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(saved).unwrap(), b"draft");
    assert_eq!(std::fs::read(&other).unwrap(), b"other");
    s.read(|w| {
        assert_eq!(w.editors.active_tab().unwrap().model_id, tab);
        let diff = w.editors.active_diff().unwrap();
        assert!(w.editors.model(&diff.original.scheme, &diff.original.path).is_some());
        let editor = w.editors.tab_model(w.editors.active_index().unwrap());
        assert!(editor.document().is("file", &other) && editor.is_dirty());
        assert_eq!(editor.document().lines[0], "new edits");
    });
}

#[gpui::test]
fn closing_one_of_two_diffs_keeps_the_shared_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-one", cx);
    s.run("workbench.action.closeActiveEditor", vec![]);
    s.read(|w| {
        assert!(w.dialogs.is_empty());
        assert_eq!(w.editors.editors.len(), 1);
        assert!(w.editors.tab_model(0).is_dirty());
        assert_eq!(w.editors.tab_model(0).document().lines[0], "draft   ");
        assert!(w.text_files.reverted_drafts.is_empty());
    });
    s.run("workbench.action.closeActiveEditor", vec![]);
    assert_eq!(s.read(|w| w.dialogs.len()), 1);
}

fn draft_in_separate_groups<'a>(name: &str, cx: &'a mut TestAppContext) -> Untitled<'a> {
    let mut s = draft_in_two_diffs(name, cx);
    s.run("workbench.action.moveEditorToNextGroup", vec![]);
    s.read(|w| {
        let groups = w.groups_in_grid_order();
        assert_eq!(groups.len(), 2);
        let diff = |group| &w.editors.diffs[&w.editors.group_active_tab(group).unwrap().model_id];
        assert_ne!(diff(groups[0]).original, diff(groups[1]).original);
        assert_eq!(diff(groups[0]).modified, diff(groups[1]).modified);
    });
    s
}

#[gpui::test]
fn closing_a_diff_by_its_published_id_keeps_a_different_diff_of_the_draft_in_another_group(cx: &mut TestAppContext) {
    let mut s = draft_in_separate_groups("diff-close-other-group", cx);
    let closed = s.workbench.update_in(s.cx, |w, window, cx| {
        let id = w.host.published_tab_id(w.editors.id, w.editors.active_tab().unwrap()).unwrap().to_owned();
        w.close_tabs(&[json!(id)], window, cx)
    });
    assert!(matches!(closed, crate::commands::Outcome::Ready(Ok(Value::Bool(true)))));
    s.cx.run_until_parked();
    s.read(|w| {
        assert!(w.dialogs.is_empty() && w.text_files.reverted_drafts.is_empty());
        assert_eq!(w.editors.diffs.len(), 1);
        let draft = w.editors.editor_model(w.editors.all_tabs().next().unwrap());
        assert!(draft.is_dirty());
        assert_eq!(draft.document().lines[0], "draft   ");
    });
    close_shared_draft(&mut s, 2); // Cancel the last close.
    assert!(s.is_dirty("Untitled-1"));
    assert_eq!(s.read(|w| w.editors.diffs.len()), 1);
}

#[gpui::test]
fn close_all_prompts_only_on_the_last_group_editing_the_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_separate_groups("diff-close-all-groups", cx);
    s.run("workbench.action.closeAllEditors", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.editors.diffs.len(), 1, "the first group needed no prompt");
        assert_eq!(w.dialogs.len(), 1);
        assert!(w.editors.tab_model(0).is_dirty());
        w.close_custom_dialog(1, cx); // Don't Save
    });
    s.cx.run_until_parked();
    s.read(|w| {
        assert!(w.dialogs.is_empty() && w.editors.diffs.is_empty());
        assert_eq!(w.text_files.reverted_drafts.len(), 1);
    });
}

fn close_shared_draft(s: &mut Untitled<'_>, button: usize) {
    s.run("workbench.action.closeAllEditors", vec![]);
    let name = s.name("Untitled-1");
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.dialogs.len(), 1);
        assert_eq!(w.dialogs[0].dialog.message, format!("Do you want to save the changes you made to {name}?"));
        w.close_custom_dialog(button, cx);
    });
    s.cx.run_until_parked();
}

/// editorActions.ts AbstractCloseAllAction and editorService.ts save. A participant changes the
/// shared revision before the file is written. One successful Save As closes both inputs.
#[gpui::test]
fn close_all_saves_the_untitled_side_of_two_diffs_once(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-save", cx);
    for destination in [None, Some(s.dir.join("User"))] {
        close_shared_draft(&mut s, 0);
        s.cx.simulate_new_path_selection(|_| destination.clone());
        s.cx.run_until_parked();
        assert_eq!(s.read(|w| w.editors.editors.len()), 2);
        assert!(s.is_dirty("Untitled-1"));
        assert_eq!(s.read(|w| w.text_files.reverted_drafts.len()), 0);
    }
    s.set_value("Untitled-1", "ready   ");
    let saved = s.dir.join("saved.txt");
    close_shared_draft(&mut s, 0);
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(saved).unwrap(), b"ready");
    assert!(s.read(|w| w.editors.editors.is_empty()));
    assert_eq!(s.read(|w| w.text_files.reverted_drafts.len()), 1);
}

#[gpui::test]
fn a_swap_in_the_second_diff_vetoes_saving_the_shared_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-swap", cx);
    let saved = s.dir.join("saved.txt");
    close_shared_draft(&mut s, 0);
    s.run("workbench.action.compareEditor.swapSides", vec![]);
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert!(!saved.exists());
    s.read(|w| {
        assert_eq!(w.editors.editors.len(), 2);
        assert_eq!(w.editors.tab_model(0).document().lines[0], "draft   ");
        assert_eq!(w.editors.tab_model(1).document().name(), "b.txt");
    });
}

#[gpui::test]
fn closing_shared_diffs_keeps_a_newer_draft_then_discards_it_once(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-edit", cx);
    let saved = s.dir.join("saved.txt");
    close_shared_draft(&mut s, 0);
    s.set_value("Untitled-1", "newer");
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert!(!saved.exists());
    assert_eq!(s.read(|w| w.editors.editors.len()), 2);
    assert_eq!(s.read(|w| w.editors.tab_model(1).document().lines[0].clone()), "newer");
    close_shared_draft(&mut s, 1); // Don't Save
    assert!(s.read(|w| w.editors.editors.is_empty()));
    assert_eq!(s.read(|w| w.text_files.reverted_drafts.len()), 1);
}

#[gpui::test]
fn close_all_saves_the_remaining_diff_when_the_first_tab_is_already_gone(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-gone", cx);
    s.run("workbench.action.closeAllEditors", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        w.editors.close(0);
        w.editors_changed(cx);
        w.close_custom_dialog(0, cx);
    });
    s.cx.run_until_parked();
    let saved = s.dir.join("remaining.txt");
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(saved).unwrap(), b"draft");
    assert!(s.read(|w| w.editors.editors.is_empty()));
}

#[gpui::test]
fn close_all_keeps_edits_to_the_first_draft_while_saving_another_with_the_same_name(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-distinct", cx);
    s.new_untitled_file(None);
    s.set_value("Untitled-2", "draft\nother");
    assert_eq!(s.name("Untitled-1"), s.name("Untitled-2"));
    s.run("workbench.action.closeAllEditors", vec![]);
    s.workbench.update(s.cx, |w, cx| {
        assert_eq!(w.dialogs[0].dialog.message, "Do you want to save the changes to the following 2 files?");
        w.close_custom_dialog(0, cx);
    });
    s.cx.run_until_parked();
    let (first, second) = (s.dir.join("first.txt"), s.dir.join("second.txt"));
    s.cx.simulate_new_path_selection(|_| Some(first.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(first).unwrap(), b"draft");
    s.set_value("Untitled-1", "edited after saving");
    s.cx.simulate_new_path_selection(|_| Some(second.clone()));
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(second).unwrap(), b"draft\nother");
    assert_eq!(s.read(|w| w.editors.editors.len()), 3);
    assert_eq!(s.read(|w| w.editors.tab_model(0).document().lines[0].clone()), "edited after saving");
    assert_eq!(s.read(|w| w.text_files.reverted_drafts.len()), 0);
}

#[gpui::test]
fn close_all_without_dialogs_reverts_a_shared_draft_once(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-close-no-dialogs", cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = true);
    s.run("workbench.action.closeAllEditors", vec![]);
    assert!(s.read(|w| w.editors.editors.is_empty()));
    assert_eq!(s.read(|w| w.text_files.reverted_drafts.len()), 1);
}

/// An extension may save a draft twice; the name is free after the first save, and a new draft takes it.
#[gpui::test]
fn a_second_save_dialog_of_a_saved_draft_leaves_the_new_draft_alone(cx: &mut TestAppContext) {
    let mut s = untitled("second-save-dialog", "{}", cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    s.new_untitled_file(None);
    s.set_value("Untitled-1", "first");
    let uri = json!({ "scheme": "untitled", "path": "Untitled-1" });
    let [mut first, mut second] = [(); 2].map(|()| s.workbench.update(s.cx, |w, cx| w.try_save_document(&uri, cx)).unwrap());
    s.cx.run_until_parked();
    let (saved, other) = (s.dir.join("first.txt"), s.dir.join("second.txt"));
    s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
    s.cx.run_until_parked();
    assert_eq!(first.try_recv().unwrap(), Some(true));
    assert_eq!(std::fs::read(&saved).unwrap(), b"first");

    s.new_untitled_file(None);
    s.set_value("Untitled-1", "new draft");
    s.cx.simulate_new_path_selection(|_| Some(other.clone()));
    s.cx.run_until_parked();
    assert_eq!(second.try_recv().unwrap(), Some(false));
    assert!(!other.exists());
    assert!(s.is_dirty("Untitled-1"));
}

/// The first save replaces the draft in both groups. The second picker cannot overwrite its result.
#[gpui::test]
fn a_second_save_dialog_of_a_split_draft_keeps_the_saved_file(cx: &mut TestAppContext) {
    let mut s = untitled("second-save-split", "{}", cx);
    s.workbench.update(s.cx, |w, _| w.skip_dialogs = false);
    s.new_untitled_file(None);
    s.set_value("Untitled-1", "first");
    s.run("workbench.action.splitEditor", vec![]);
    let uri = json!({ "scheme": "untitled", "path": "Untitled-1" });
    let [mut first, mut second] = [(); 2].map(|()| s.workbench.update(s.cx, |w, cx| w.try_save_document(&uri, cx)).unwrap());
    s.cx.run_until_parked();
    let saved = s.dir.join("first.txt");
    for _ in 0..2 {
        s.cx.simulate_new_path_selection(|_| Some(saved.clone()));
        s.cx.run_until_parked();
    }
    assert_eq!((first.try_recv().unwrap(), second.try_recv().unwrap()), (Some(true), Some(false)));
    assert_eq!(s.read(|w| w.editors.all_tabs().filter(|tab| tab.document().is("file", &saved)).count()), 2);
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "first");
}

#[gpui::test]
fn close_save_as_preserves_a_dirty_hard_link_destination(cx: &mut TestAppContext) {
    let mut s = untitled("close-save-hard-link", r#"{ "window.dialogStyle": "custom" }"#, cx);
    let target = s.dir.join("original.txt");
    let alias = s.dir.join("alias.txt");
    std::fs::write(&target, "original").unwrap();
    std::fs::hard_link(&target, &alias).unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.skip_dialogs = false;
        w.open_file(target.clone(), true, window, cx);
        w.update_model("file", &target, "unsaved changes", false, cx);
    });
    s.new_untitled_file(None);
    s.set_value("Untitled-1", "draft");
    close_save_as(&mut s, Some(alias));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
    assert!(s.is_dirty("Untitled-1"));
}

#[gpui::test]
fn close_save_as_checks_target_and_waits_for_the_standard_participants(cx: &mut TestAppContext) {
    let mut s = untitled("close-save-participants", r#"{ "window.dialogStyle": "custom", "workbench.editor.closeEmptyGroups": false, "editor.formatOnSave": true, "editor.codeActionsOnSave": { "source.organizeImports": "explicit" } }"#, cx);
    let target = s.dir.join("existing.txt");
    std::fs::write(&target, "old").unwrap();
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.open_file(target.clone(), true, window, cx);
        w.skip_dialogs = false;
        w.language_features.register("$registerCodeActionSupport", vec![json!(7), json!("*"), json!({}), json!("test"), json!("test.ext"), json!(true)]);
        let register = exthost::session::ForwardedRequest { req: 1, proxy: "MainThreadCommands", method: "$registerCommand".into(), args: vec![json!("test.unrelatedCommand")] };
        drop(w.handle_host_request(register, window, cx));
    });
    crate::workbench::editor_groups::tests::move_active_editor_to_another_group(&s.workbench, s.cx);
    s.set_value("Untitled-1", "draft");
    s.new_untitled_file(None);
    s.workbench.update(s.cx, |w, cx| { w.editors.activate(0); w.editors_changed(cx); });
    let (origin, tab, other) = s.read(|w| {
        let active = w.editors.active().expect("draft tab");
        assert!(active.is_dirty() && active.document().is("untitled", Path::new("Untitled-1")));
        (w.editors.id, active.model_id, w.groups_in_grid_order().into_iter().find(|&group| group != w.editors.id).unwrap())
    });
    let mut pending = s.workbench.update(s.cx, |w, cx| w.save_model_with("file".into(), target.clone(), crate::workbench::auto_save::SaveReason::Explicit, super::SaveOptions { force: true, ..Default::default() }, cx));
    s.cx.run_until_parked();
    let provider = |s: &Untitled<'_>| s.host.try_iter().find(|m| m.method == "$provideCodeActions" && m.args[3]["only"] == "source.organizeImports").expect("save should request the standard source action");
    let ordinary = provider(&s);
    s.workbench.update_in(s.cx, |w, window, cx| w.focus_group(other, window, cx));
    s.run("workbench.action.closeActiveEditor", vec![]);
    assert!(s.read(|w| w.editors.model("file", &target).is_none()), "only the in-flight save reserves the file");
    s.workbench.update_in(s.cx, |w, window, cx| w.focus_group(origin, window, cx));
    close_save_as(&mut s, Some(target.clone()));
    assert!(s.is_dirty("Untitled-1"), "a pending target save must not consume the draft");
    assert!(!s.host.try_iter().any(|m| m.method == "$provideCodeActions" && m.args[3]["only"] == "source.organizeImports"));
    ordinary.reply.unwrap().send(Ok(json!({ "actions": [] }))).unwrap();
    s.cx.run_until_parked();
    assert!(matches!(pending.try_recv(), Ok(Some(false))));
    s.workbench.update_in(s.cx, |w, window, cx| {
        w.focus_group(other, window, cx);
        w.open_file(target.clone(), true, window, cx);
        w.focus_group(origin, window, cx);
    });
    close_save_as(&mut s, Some(target.clone()));
    assert!(s.is_dirty("Untitled-1"), "a clean but open target is not overwritten by closing");

    s.workbench.update(s.cx, |w, cx| w.update_model("file", &target, "unsaved target", false, cx));
    close_save_as(&mut s, Some(target.clone()));
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert!(s.is_dirty("Untitled-1"));
    assert_eq!(s.read(|w| w.editors.model("file", &target).unwrap().document().lines[0].clone()), "unsaved target");

    let saved = s.dir.join("saved.txt");
    let edit = |uri: &Value, text, column| json!({ "edits": [{ "resource": uri, "textEdit": { "range": { "startLineNumber": 1, "startColumn": column, "endLineNumber": 1, "endColumn": column }, "text": text } }] });
    close_save_as(&mut s, Some(saved.clone()));
    let action = provider(&s);
    action.reply.unwrap().send(Ok(json!({ "cacheId": 1, "actions": [
        { "title": "First", "kind": "source.organizeImports", "edit": edit(&action.args[1], "!", 6) },
        { "title": "Second", "kind": "source.organizeImports", "cacheId": [1, 1] }
    ] }))).unwrap();
    s.cx.run_until_parked();
    let resolve = s.host.try_iter().find(|m| m.method == "$resolveCodeAction").expect("resolve second action");
    assert!(resolve.cancellable, "resolveCodeAction providers receive a cancellation token");
    resolve.reply.unwrap().send(Ok(json!({ "command": { "id": "test.unrelatedCommand" } }))).unwrap();
    s.cx.run_until_parked();
    assert!(!s.host.try_iter().any(|m| m.method == "$executeContributedCommand"));
    assert!(!saved.exists() && s.is_dirty("Untitled-1"));

    close_save_as(&mut s, Some(saved.clone()));
    let late = provider(&s);
    s.set_value("Untitled-1", "new draft");
    late.reply.unwrap().send(Ok(json!({ "actions": [{ "title": "Late", "kind": "source.organizeImports", "edit": edit(&late.args[1], "late ", 1) }] }))).unwrap();
    s.cx.run_until_parked();
    assert!(!saved.exists());
    assert_eq!(s.read(|w| w.editors.active().unwrap().document().lines[0].clone()), "new draft");

    let opened = s.dir.join("opened-while-saving.txt");
    std::fs::write(&opened, "old").unwrap();
    close_save_as(&mut s, Some(opened.clone()));
    let waiting = provider(&s);
    s.workbench.update_in(s.cx, |w, window, cx| w.open_file(opened.clone(), true, window, cx));
    waiting.reply.unwrap().send(Ok(json!({ "actions": [] }))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(opened).unwrap(), b"old");
    assert!(s.is_dirty("Untitled-1"));
    s.workbench.update(s.cx, |w, cx| { w.editors.activate(0); w.editors_changed(cx); });

    s.workbench.update(s.cx, |w, _| w.language_features.register("$registerDocumentFormattingSupport", vec![json!(9), json!("*"), json!({ "value": "test.ext" }), json!("Formatter")]));
    close_save_as(&mut s, Some(saved.clone()));
    let action = provider(&s);
    assert_eq!(action.args[1]["scheme"], "untitled", "close prepares the draft, not a staged destination");
    assert!(!saved.exists());
    assert!(s.is_dirty("Untitled-1"), "close must await the participant");
    action.reply.unwrap().send(Ok(json!({ "actions": [
        { "title": "First", "kind": "source.organizeImports", "edit": edit(&action.args[1], "!", 10) },
        { "title": "Second", "kind": "source.organizeImports", "edit": edit(&action.args[1], "ordered ", 1) }
    ] }))).unwrap();
    s.cx.run_until_parked();
    assert!(!saved.exists());
    let formatter = s.host.try_iter().find(|m| m.method == "$provideDocumentFormattingEdits").expect("the write waits for formatting");
    s.workbench.update_in(s.cx, |w, window, cx| w.focus_group(other, window, cx));
    s.host_messages();
    formatter.reply.unwrap().send(Ok(json!([edit(&formatter.args[1], "formatted ", 1)["edits"][0]["textEdit"]]))).unwrap();
    s.cx.run_until_parked();
    assert_eq!(std::fs::read(saved).unwrap(), b"formatted ordered new draft!");
    assert!(s.read(|w| w.editors.id == other && w.editors.active().unwrap().document().is("file", &target) && w.close_tab_index(origin, tab).is_none() && w.editors.group_tabs(origin).0.len() == 2));
    let actual = s.read(|w| crate::host_sync::snapshot_id(w.editors.active().unwrap()));
    assert!(!s.host.try_iter().any(|m| (m.method == "$acceptDocumentsAndEditorsDelta" && m.args[0].get("newActiveEditor").is_some_and(|id| id.as_str() != Some(actual.as_str())))
        || (m.method == "$acceptEditorTabModel" && m.args[0].as_array().into_iter().flatten().any(|group| group["groupId"] == origin && group["isActive"] == true))),
        "removing the draft may resend the real active editor, never the temporary group");
}

#[gpui::test]
fn revert_and_close_discards_only_the_active_editor_without_a_prompt(cx: &mut TestAppContext) {
    let mut untitled = untitled("revert-and-close", "{}", cx);
    untitled.workbench.update(untitled.cx, |workbench, _| workbench.skip_dialogs = false);
    untitled.new_untitled_file(None);
    untitled.set_value("Untitled-1", "keep");
    untitled.new_untitled_file(None);
    untitled.set_value("Untitled-2", "discard");
    untitled.run("workbench.action.revertAndCloseActiveEditor", Vec::new());
    assert!(!untitled.exists("Untitled-2"));
    assert!(untitled.is_dirty("Untitled-1"));
    untitled.run("workbench.action.revertAndCloseActiveEditor", Vec::new());
    assert_eq!(untitled.dirty_count(), 0);
    untitled.run("workbench.action.revertAndCloseActiveEditor", Vec::new());
    assert!(untitled.read(|workbench| workbench.editors.active_index().is_none()));
}

#[gpui::test]
fn new_untitled_models_are_clean_until_edited_and_a_revert_disposes_them(cx: &mut TestAppContext) {
    let mut untitled = untitled("basics", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.new_untitled_file(None);
    assert!(untitled.exists("Untitled-1") && untitled.exists("Untitled-2"));
    assert!(untitled.read(|workbench| workbench.editors.model("file", Path::new("testing")).is_none()));
    assert!(untitled.read(|workbench| !workbench.editors.model("untitled", Path::new("Untitled-1")).unwrap().text_model().associated_file));
    assert!(!untitled.is_dirty("Untitled-2"));
    untitled.host_messages();
    untitled.set_value("Untitled-2", "foo bar");
    assert!(untitled.is_dirty("Untitled-2"));
    assert!(untitled.host_messages().contains(&"$acceptDirtyStateChanged"));
    assert_eq!(untitled.dirty_count(), 1);
    untitled.run("workbench.action.files.revert", Vec::new());
    assert!(!untitled.exists("Untitled-2"), "the revert disposed the dirty model");
    assert_eq!(untitled.dirty_count(), 0);
    untitled.run("workbench.action.files.revert", Vec::new());
    assert!(!untitled.exists("Untitled-1"), "the revert disposed the clean model");
}

#[gpui::test]
fn an_untitled_model_with_an_associated_file_is_dirty_from_the_start(cx: &mut TestAppContext) {
    let mut untitled = untitled("associated-dirty", "{}", cx);
    let path = untitled.create_associated("file.txt");
    assert!(untitled.read(|workbench| workbench.editors.model("untitled", &path).unwrap().text_model().associated_file));
    assert!(untitled.is_dirty(&path));
    assert!(untitled.host_messages().contains(&"$acceptDirtyStateChanged"));
}

#[gpui::test]
fn create_options_set_the_initial_value_resource_and_associated_file(cx: &mut TestAppContext) {
    let mut untitled = untitled("create-options", "{}", cx);
    let first = untitled.create(json!({}));
    let first = first.to_str().unwrap().to_string();
    untitled.set_value(&first, "foo bar");
    assert!(untitled.is_dirty(&first));
    untitled.set_value(&first, "");
    assert!(!untitled.is_dirty(&first));
    let second = untitled.create(json!({ "content": "Hello World" }));
    assert_eq!(untitled.read(|workbench| workbench.editors.model("untitled", &second).unwrap().document().lines.clone()), ["Hello World"]);
    let models = untitled.read(|workbench| workbench.editors.models.len());
    let uri = untitled.host_request("MainThreadDocuments", "$tryOpenDocument", &[json!({ "scheme": "untitled", "path": first })]);
    assert_eq!((uri["path"].as_str(), untitled.read(|workbench| workbench.editors.models.len())), (Some(first.as_str()), models), "an existing untitled resource gives its model");
    let associated = untitled.create_associated("file44.txt");
    assert!(untitled.read(|workbench| workbench.editors.model("untitled", &associated).unwrap().text_model().associated_file));
    assert!(untitled.is_dirty(&associated));
}

#[gpui::test]
fn an_untitled_model_with_an_associated_file_stays_dirty_when_emptied(cx: &mut TestAppContext) {
    let mut untitled = untitled("associated-emptied", "{}", cx);
    let path = untitled.create_associated("file.txt");
    let path = path.to_str().unwrap().to_string();
    untitled.set_value(&path, "foo bar");
    assert!(untitled.is_dirty(&path));
    untitled.set_value(&path, "");
    assert!(untitled.is_dirty(&path));
}

#[gpui::test]
fn an_untitled_model_with_an_initial_value_is_dirty(cx: &mut TestAppContext) {
    let mut untitled = untitled("initial-value", "{}", cx);
    let path = untitled.create(json!({ "content": "Hello World" }));
    assert!(untitled.is_dirty(&path));
}

#[gpui::test]
fn new_untitled_models_take_the_files_default_language(cx: &mut TestAppContext) {
    let mut untitled = untitled("default-language", r#"{ "files.defaultLanguage": "javascript" }"#, cx);
    untitled.new_untitled_file(None);
    assert_eq!(untitled.language("Untitled-1"), "javascript");
    let created = untitled.create(json!({}));
    assert_eq!(untitled.language(created.to_str().unwrap()), "javascript", "$tryCreateDocument goes through the same service");
    let associated = untitled.create_associated("file.foo");
    assert_eq!(untitled.language(associated.to_str().unwrap()), "plaintext", "an associated file keeps the language of its path");
}

#[gpui::test]
fn the_files_default_language_active_editor_language_takes_the_active_editors_language(cx: &mut TestAppContext) {
    let mut untitled = untitled("active-editor-language", r#"{ "files.defaultLanguage": "${activeEditorLanguage}" }"#, cx);
    untitled.new_untitled_file(Some("typescript"));
    untitled.new_untitled_file(None);
    assert_eq!(untitled.language("Untitled-2"), "typescript");
}

#[gpui::test]
fn a_language_given_on_create_wins_over_the_files_default_language(cx: &mut TestAppContext) {
    let mut untitled = untitled("language-over-default", r#"{ "files.defaultLanguage": "javascript" }"#, cx);
    untitled.new_untitled_file(Some("typescript"));
    assert_eq!(untitled.language("Untitled-1"), "typescript");
}

#[gpui::test]
fn a_picked_language_is_remembered_as_set_explicitly(cx: &mut TestAppContext) {
    let mut untitled = untitled("explicit-language", "{}", cx);
    untitled.new_untitled_file(None);
    assert!(!untitled.explicit_language("Untitled-1"));
    untitled.workbench.update(untitled.cx, |workbench, cx| workbench.set_active_language("plaintext", cx));
    assert!(untitled.explicit_language("Untitled-1"));
    assert_eq!(untitled.language("Untitled-1"), "plaintext");
}

#[gpui::test]
fn a_language_set_by_an_extension_is_remembered_as_set_explicitly(cx: &mut TestAppContext) {
    // #159202: a language set on the model, not through the input, counts as explicit too.
    let mut untitled = untitled("extension-language", "{}", cx);
    untitled.new_untitled_file(None);
    assert!(!untitled.explicit_language("Untitled-1"));
    untitled.host_request("MainThreadLanguages", "$changeLanguage", &[json!({ "scheme": "untitled", "path": "Untitled-1" }), json!("typescript")]);
    assert!(untitled.explicit_language("Untitled-1"));
    assert_eq!(untitled.language("Untitled-1"), "typescript");
}

#[gpui::test]
fn closing_a_clean_untitled_editor_disposes_its_model(cx: &mut TestAppContext) {
    let mut untitled = untitled("will-dispose", "{}", cx);
    untitled.new_untitled_file(None);
    assert!(untitled.exists("Untitled-1"));
    untitled.run("workbench.action.closeActiveEditor", Vec::new());
    assert!(!untitled.exists("Untitled-1"));
}

#[gpui::test]
fn every_set_value_of_an_untitled_model_is_a_content_change(cx: &mut TestAppContext) {
    let mut untitled = untitled("content", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.host_messages();
    for value in ["foo", "bar", "", "foo"] {
        untitled.set_value("Untitled-1", value);
    }
    assert_eq!(untitled.count("$acceptModelChanged"), 4);
}

#[gpui::test]
fn the_name_of_an_untitled_model_follows_its_first_line(cx: &mut TestAppContext) {
    let mut untitled = untitled("name", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.host_messages();
    let mut renames = Vec::new();
    let cases = [
        ("foo", "foo"),
        ("bar", "bar"),
        ("", "Untitled-1"),
        ("        ", "Untitled-1"),
        ("([]}", "Untitled-1"),
        ("([]}hello   ", "([]}hello"),
        ("12345678901234567890123456789012345678901234567890", "1234567890123456789012345678901234567890"),
        ("123456789012345678901234567890123456789\u{1F31E}", "123456789012345678901234567890123456789"),
        ("hello\u{202E}world", "helloworld"),
    ];
    for (value, name) in cases {
        untitled.set_value("Untitled-1", value);
        assert_eq!(untitled.name("Untitled-1"), name, "{value:?}");
        for label in untitled.new_tab_labels() {
            if renames.last() != Some(&label) {
                renames.push(label);
            }
        }
    }
    assert_eq!(renames.len(), 7, "{renames:?}");
    untitled.set_value("Untitled-1", "Hello\nWorld");
    assert_eq!(untitled.new_tab_labels(), ["Hello"]);
    untitled.set_value("Untitled-1", "Hello\nWhelloorld");
    assert!(untitled.new_tab_labels().is_empty(), "the change was not on the first line");
    let with_contents = untitled.create(json!({ "content": "Foo" }));
    assert_eq!(untitled.name(&with_contents), "Foo");
}

#[gpui::test]
fn an_untitled_model_tells_the_host_its_dirty_state_once(cx: &mut TestAppContext) {
    let mut untitled = untitled("dirty", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.host_messages();
    untitled.set_value("Untitled-1", "foo");
    assert_eq!(untitled.count("$acceptDirtyStateChanged"), 1);
    untitled.set_value("Untitled-1", "bar");
    assert_eq!(untitled.count("$acceptDirtyStateChanged"), 0, "another change does not fire");
}

#[gpui::test]
fn setting_the_same_encoding_again_changes_nothing(cx: &mut TestAppContext) {
    let mut untitled = untitled("model-encoding", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.host_messages();
    untitled.set_encoding("Untitled-1", "utf16le");
    assert_eq!(untitled.count("$acceptEncodingChanged"), 1);
    untitled.set_encoding("Untitled-1", "utf16le");
    assert_eq!(untitled.count("$acceptEncodingChanged"), 0);
}

#[gpui::test]
fn a_dirty_untitled_model_is_kept_until_it_is_clean(cx: &mut TestAppContext) {
    let mut untitled = untitled("can-dispose", "{}", cx);
    untitled.new_untitled_file(None);
    untitled.set_value("Untitled-1", "foo");
    untitled.workbench.update(untitled.cx, |workbench, _| {
        workbench.editors.close(0);
        workbench.editors.release_models(Instant::now());
    });
    assert!(untitled.exists("Untitled-1"), "canDispose waits while the model is dirty");
    untitled.set_value("Untitled-1", "");
    untitled.workbench.update(untitled.cx, |workbench, _| workbench.editors.release_models(Instant::now()));
    assert!(!untitled.exists("Untitled-1"));
}

/// textFileService.ts `saveAs`: an untitled model's associated file that is read-only and exists asks
/// `confirmMakeWriteable`, then `confirmOverwrite`, through `dialogService.confirm`, which `window.dialogStyle: custom`
/// shows as the workbench's custom dialog with the warning codicon.
#[gpui::test]
fn save_as_confirmations_follow_the_dialog_style(cx: &mut TestAppContext) {
    let mut untitled = untitled("save-as-dialog-style", r#"{ "window.dialogStyle": "custom" }"#, cx);
    let path = untitled.create_associated("file.txt");
    std::fs::write(&path, "old").unwrap();
    untitled.workbench.update(untitled.cx, |workbench, _| {
        workbench.skip_dialogs = false;
        workbench.readonly_overrides.insert(("file".into(), path.clone()), true);
    });
    let mut saved = untitled.workbench.update(untitled.cx, |workbench, cx| workbench.save_as_to("untitled".into(), path.clone(), path.clone(), super::SaveOptions::default(), cx));
    untitled.cx.run_until_parked();
    let shown = |untitled: &mut Untitled| untitled.read(|workbench| workbench.dialogs.iter().map(|shown| (shown.dialog.icon, shown.dialog.message.clone())).collect::<Vec<_>>());
    assert_eq!(shown(&mut untitled), [("warning", "'file.txt' is marked as read-only. Do you want to save anyway?".to_owned())]);
    untitled.workbench.update(untitled.cx, |workbench, cx| workbench.close_custom_dialog(0, cx));
    untitled.cx.run_until_parked();
    assert_eq!(shown(&mut untitled), [("warning", "'file.txt' already exists. Do you want to replace it?".to_owned())]);
    untitled.workbench.update(untitled.cx, |workbench, cx| workbench.close_custom_dialog(1, cx));
    untitled.cx.run_until_parked();
    assert_eq!(saved.try_recv(), Ok(Some(false)), "Cancel keeps the file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
}
