//! untitledTextEditor.test.ts 'Untitled text editors' on the workbench's untitled models; the extension host's
//! messages stand in for the service and model events.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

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

#[gpui::test]
fn cancelled_or_failed_save_all_preserves_both_diffs_and_their_draft(cx: &mut TestAppContext) {
    let mut s = draft_in_two_diffs("diff-save-all-failed", cx);
    let ids = s.read(|w| w.editors.editors.iter().map(|tab| tab.model_id).collect::<Vec<_>>());
    for destination in [None, Some(s.dir.join("User"))] {
        let crate::commands::Outcome::Pending(mut saved) = s.workbench.update(s.cx, |w, cx| w.save_all(true, cx)) else { panic!("Save All waits for the picker") };
        s.cx.run_until_parked();
        s.cx.simulate_new_path_selection(|_| destination.clone());
        s.cx.run_until_parked();
        assert_eq!(saved.try_recv().unwrap(), Some(Ok(json!(false))));
        s.read(|w| {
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
