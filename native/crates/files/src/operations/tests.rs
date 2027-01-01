//! bulkFileEdits.test.ts and the event cases of workingCopyFileService.test.ts.

use std::collections::BTreeMap;

use super::*;
use crate::{FILE_NOT_FOUND, Stat, provider_error};

/// A file system of plain entries that records the calls the upstream mocks record.
#[derive(Default)]
struct Recorder {
    entries: BTreeMap<String, (u32, Vec<u8>)>,
    log: Vec<String>,
    events: Vec<(FileOperation, Vec<SourceTarget>, &'static str)>,
}

impl FileSystem for Recorder {
    fn capabilities(&mut self, _scheme: &str) -> Option<u32> {
        Some(crate::FILE_FOLDER_COPY)
    }

    fn stat(&mut self, resource: &Resource) -> Result<Stat> {
        if resource.path == "/" {
            return Ok(Stat { file_type: DIRECTORY, ctime: 0, mtime: 0, size: 0, permissions: None });
        }
        let (file_type, bytes) = self.entries.get(&resource.path).ok_or_else(|| provider_error(FILE_NOT_FOUND, resource.path.clone()))?;
        Ok(Stat { file_type: *file_type, ctime: 0, mtime: 0, size: bytes.len() as u64, permissions: None })
    }

    fn read_dir(&mut self, resource: &Resource) -> Result<Vec<(String, u32)>> {
        let prefix = format!("{}/", resource.path.trim_end_matches('/'));
        let children = self.entries.iter().filter(|(path, _)| path.strip_prefix(&prefix).is_some_and(|rest| !rest.contains('/')));
        Ok(children.map(|(path, (file_type, _))| (path[prefix.len()..].to_owned(), *file_type)).collect())
    }

    fn read_file(&mut self, resource: &Resource, _: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        self.log.push(format!("read {}", resource.path));
        Ok(self.entries[&resource.path].1.clone())
    }

    fn write_file(&mut self, resource: &Resource, content: &[u8], _create: bool, _overwrite: bool) -> Result<()> {
        self.log.push(format!("create {} {content:?}", resource.path));
        self.entries.insert(resource.path.clone(), (FILE, content.to_vec()));
        Ok(())
    }

    fn mkdir(&mut self, resource: &Resource) -> Result<()> {
        self.log.push(format!("createFolder {}", resource.path));
        self.entries.insert(resource.path.clone(), (DIRECTORY, Vec::new()));
        Ok(())
    }

    fn delete(&mut self, resource: &Resource, _recursive: bool, _use_trash: bool) -> Result<()> {
        self.log.push(format!("delete {}", resource.path));
        self.entries.retain(|path, _| path != &resource.path && !path.starts_with(&format!("{}/", resource.path)));
        Ok(())
    }

    fn rename(&mut self, from: &Resource, to: &Resource, _overwrite: bool) -> Result<()> {
        self.log.push(format!("move {} {}", from.path, to.path));
        let entry = self.entries.remove(&from.path).unwrap();
        self.entries.insert(to.path.clone(), entry);
        Ok(())
    }

    fn copy(&mut self, from: &Resource, to: &Resource, _overwrite: bool) -> Result<()> {
        self.log.push(format!("copy {} {}", from.path, to.path));
        let entry = self.entries[&from.path].clone();
        self.entries.insert(to.path.clone(), entry);
        Ok(())
    }
}

impl WorkingCopyFiles for Recorder {
    fn participate(&mut self, operation: FileOperation, files: &[SourceTarget], _undo: UndoInfo) {
        self.events.push((operation, files.to_vec(), "will"));
    }

    fn did_run(&mut self, operation: FileOperation, files: &[SourceTarget]) {
        self.events.push((operation, files.to_vec(), "did"));
    }

    fn enable_trash(&mut self) -> bool {
        false
    }

    fn empty_file(&mut self, _resource: &Resource) -> Vec<u8> {
        panic!("Undo must restore the original contents, not create an empty file")
    }
}

/// `applyDelete`: deletes entries of `types`, undoes the delete and returns the logged calls.
fn apply_delete(types: &[u32], options: FileEditOptions) -> Vec<String> {
    let mut fs = Recorder::default();
    fs.entries.insert("/workspace".into(), (DIRECTORY, Vec::new()));
    let mut edits = Vec::new();
    for (index, file_type) in types.iter().enumerate() {
        let path = format!("/workspace/entry-{index}");
        fs.entries.insert(path.clone(), (*file_type, vec![index as u8, 128, 255]));
        let folder = file_type & DIRECTORY != 0;
        edits.push(FileEdit::Delete { old: Resource::file(path), options: options.over(true, folder), undoes_create: false });
    }
    let mut undo = apply(&mut fs, edits, None).unwrap();
    undo.reverse(&mut fs).unwrap();
    fs.log
}

#[test]
fn delete_skips_undo_contents_for_non_regular_files() {
    assert_eq!(apply_delete(&[0], FileEditOptions::default()), ["delete /workspace/entry-0"]);
}

#[test]
fn delete_preserves_undo_contents_for_regular_files() {
    assert_eq!(apply_delete(&[FILE], FileEditOptions::default()), ["read /workspace/entry-0", "delete /workspace/entry-0", "create /workspace/entry-0 [0, 128, 255]"]);
}

#[test]
fn undo_restores_only_regular_files_in_a_mixed_deletion() {
    assert_eq!(
        apply_delete(&[FILE, 0, FILE], FileEditOptions::default()),
        [
            "read /workspace/entry-0",
            "read /workspace/entry-2",
            "delete /workspace/entry-0",
            "delete /workspace/entry-1",
            "delete /workspace/entry-2",
            "create /workspace/entry-0 [0, 128, 255]",
            "create /workspace/entry-2 [2, 128, 255]",
        ]
    );
}

#[test]
fn delete_does_not_restore_non_regular_files_when_the_folder_option_is_set() {
    assert_eq!(apply_delete(&[0], FileEditOptions { folder: Some(true), ..FileEditOptions::default() }), ["delete /workspace/entry-0"]);
}

#[test]
fn delete_preserves_undo_for_empty_folders() {
    assert_eq!(apply_delete(&[DIRECTORY], FileEditOptions::default()), ["delete /workspace/entry-0", "createFolder /workspace/entry-0"]);
}

#[test]
fn delete_skips_undo_contents_exceeding_the_size_limit() {
    assert_eq!(apply_delete(&[FILE], FileEditOptions { max_size: Some(2.0), ..FileEditOptions::default() }), ["delete /workspace/entry-0"]);
}

/// workingCopyFileService.test.ts 'createFolder': the participant and the did event see the one folder.
#[test]
fn create_folder_runs_participants_and_reports_after() {
    let mut fs = Recorder::default();
    let folder = Resource::file("/path/folder");
    create_folder(&mut fs, std::slice::from_ref(&folder), UndoInfo::default()).unwrap();
    let files = vec![SourceTarget { source: None, target: folder }];
    assert_eq!(fs.events, [(FileOperation::Create, files.clone(), "will"), (FileOperation::Create, files, "did")]);
}

/// 'move - source identical to target': the events run though nothing moves.
#[test]
fn move_onto_itself_still_runs_the_events() {
    let mut fs = Recorder::default();
    fs.entries.insert("/path/file.txt".into(), (FILE, Vec::new()));
    let file = Resource::file("/path/file.txt");
    move_or_copy(&mut fs, &[MoveOrCopy { source: file.clone(), target: file, overwrite: true }], Mode::Move, UndoInfo::default()).unwrap();
    assert_eq!(fs.events.len(), 2);
    assert!(fs.log.is_empty());
}

/// workspace.test.ts 'applyEdit should fail when renaming deleted resource': delete A, then rename A to A.
#[test]
fn rename_of_a_deleted_file_onto_itself_fails() {
    let mut fs = Recorder::default();
    fs.entries.insert("/a".into(), (FILE, Vec::new()));
    let a = Resource::file("/a");
    let edits = vec![
        FileEdit::Delete { old: a.clone(), options: FileEditOptions::default(), undoes_create: false },
        FileEdit::Rename { old: a.clone(), new: a, options: FileEditOptions::default() },
    ];
    assert!(apply(&mut fs, edits, None).is_err());
}

/// Undo of a rename moves the file back without asking the participants (`isUndoing`), redo moves it again.
#[test]
fn rename_undo_and_redo_skip_participants() {
    let mut fs = Recorder::default();
    fs.entries.insert("/a".into(), (FILE, b"x".to_vec()));
    let (a, b) = (Resource::file("/a"), Resource::file("/b"));
    let mut undo = apply(&mut fs, vec![FileEdit::Rename { old: a.clone(), new: b.clone(), options: FileEditOptions::default() }], Some(1)).unwrap();
    undo.reverse(&mut fs).unwrap();
    undo.reverse(&mut fs).unwrap();
    assert_eq!(fs.log, ["move /a /b", "move /b /a", "move /a /b"]);
    let wills = fs.events.iter().filter(|(_, _, when)| *when == "will").count();
    assert_eq!(wills, 1);
    assert_eq!(fs.events.len(), 4);
}

#[test]
fn exclusive_create_undo_checks_identity_and_redo_preserves_the_original_bytes() {
    let dir = std::env::temp_dir().join(format!("files-test-exclusive-undo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let (path, moved) = (dir.join("side"), dir.join("moved"));
    let options = FileEditOptions { skip_trash_bin: Some(true), ..FileEditOptions::default() };
    let create = ExclusiveCreate::from_edit(FileEdit::Create {
        new: Resource::from_fs_path(&path), options, contents: Some(vec![0, 128, 255]),
    }).unwrap();
    let group = new_undo_group();
    let mut fs = crate::disk::Disk;
    let CreatedFile { mut undo, written } = create.run(&mut fs, group).unwrap();
    written.unwrap();
    // A different file can have exactly the same bytes and etag.
    let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    let write = |bytes: [u8; 3]| {
        std::fs::write(&path, bytes).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(stamp).unwrap();
    };
    std::fs::rename(&path, &moved).unwrap();
    write([0, 128, 255]);
    assert!(undo.reverse(&mut fs).is_err());
    assert!(path.exists());
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&moved, &path).unwrap();
    // An in-place edit can also preserve both the identity and the etag.
    write([1, 128, 255]);
    assert!(undo.reverse(&mut fs).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), [1, 128, 255]);
    write([0, 128, 255]);
    undo.reverse(&mut fs).unwrap();
    assert!(!path.exists());
    std::fs::write(&path, "competing file").unwrap();
    assert!(undo.reverse(&mut fs).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"competing file");
    std::fs::remove_file(&path).unwrap();
    undo.reverse(&mut fs).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), [0, 128, 255]);
    assert_eq!(undo.group, group);
    undo.reverse(&mut fs).unwrap();
    assert!(!path.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn exclusive_undo_pins_an_unlinked_file_until_its_record_is_dropped() {
    use std::os::unix::fs::MetadataExt;
    let dir = std::env::temp_dir().join(format!("files-undo-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("side");
    let edit = FileEdit::Create {
        new: Resource::from_fs_path(&path), options: FileEditOptions::default(), contents: Some(b"same".to_vec()),
    };
    let mut fs = crate::disk::Disk;
    let CreatedFile { mut undo, written } = ExclusiveCreate::from_edit(edit).unwrap().run(&mut fs, new_undo_group()).unwrap();
    written.unwrap();
    let original = std::fs::metadata(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let Some(ExclusiveUndo::Delete { pinned, .. }) = undo.exclusive.as_deref() else { panic!("missing exclusive undo") };
    assert_eq!(pinned._inode.metadata().unwrap().nlink(), 0);
    std::fs::write(&path, b"same").unwrap();
    let replacement = std::fs::File::options().write(true).open(&path).unwrap();
    replacement.set_modified(original.modified().unwrap()).unwrap();
    assert_ne!(replacement.metadata().unwrap().ino(), original.ino());
    assert!(undo.reverse(&mut fs).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"same");
    drop(undo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exclusive_undo_reserves_capacity_before_writing_and_releases_it_on_error_or_drop() {
    static COUNT: AtomicUsize = AtomicUsize::new(MAX_UNDO_PINS - 1);
    let dir = std::env::temp_dir().join(format!("files-undo-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("first");
    let other = dir.join("second");
    let create = |path: &std::path::Path| ExclusiveUndo::create(&Resource::from_fs_path(path), b"text", UndoPinSlot::acquire(&COUNT)?);
    let (first, written) = create(&path).unwrap();
    written.unwrap();
    assert!(create(&other).is_err());
    assert!(!other.exists());
    drop(first);
    assert!(create(&path).is_err(), "the original file still exists");
    let (second, written) = create(&other).unwrap();
    written.unwrap();
    let mut entry = second;
    let options = FileEditOptions { skip_trash_bin: Some(true), ..FileEditOptions::default() };
    let mut edit = FileEdit::Delete { old: Resource::from_fs_path(&other), options, undoes_create: false };
    entry.reverse(&mut edit, &mut crate::disk::Disk).unwrap();
    assert_eq!(COUNT.load(Ordering::Relaxed), MAX_UNDO_PINS - 1);
    assert!(!other.exists());
    entry.reverse(&mut edit, &mut crate::disk::Disk).unwrap();
    assert_eq!(std::fs::read(&other).unwrap(), b"text");
    drop(entry);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A dangling link reports exists() == false. Only the exclusive open prevents
/// writing through one installed after the workbench checked the new resource.
#[cfg(unix)]
#[test]
fn exclusive_create_refuses_a_late_dangling_link() {
    let dir = std::env::temp_dir().join(format!("files-test-exclusive-create-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let (side, target) = (dir.join("side"), dir.join("target"));
    let create = ExclusiveCreate::from_edit(FileEdit::Create {
        new: Resource::from_fs_path(&side), options: FileEditOptions::default(), contents: Some(b"new".to_vec()),
    }).unwrap();
    std::os::unix::fs::symlink(&target, &side).unwrap();
    let mut fs = Recorder::default();
    let Err(error) = create.run(&mut fs, new_undo_group()) else { panic!("followed a competing link") };
    assert_eq!(crate::provider_code(&error), crate::FILE_EXISTS);
    assert!(!target.exists());
    assert!(fs.events.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// `ignoreIfExists` without `overwrite` skips a create whose target exists; consecutive edits of a kind form one group.
#[test]
fn create_skips_existing_targets_and_groups_by_kind() {
    let mut fs = Recorder::default();
    fs.entries.insert("/a".into(), (FILE, b"keep".to_vec()));
    let skip = FileEditOptions { ignore_if_exists: Some(true), ..FileEditOptions::default() };
    let edits = vec![
        FileEdit::Create { new: Resource::file("/a"), options: skip, contents: Some(Vec::new()) },
        FileEdit::Create { new: Resource::file("/b"), options: FileEditOptions::default(), contents: Some(b"new".to_vec()) },
        FileEdit::Delete { old: Resource::file("/missing"), options: FileEditOptions { ignore_if_not_exists: Some(true), ..FileEditOptions::default() }, undoes_create: false },
    ];
    let undo = apply(&mut fs, edits, None).unwrap();
    assert_eq!(fs.log, ["create /b [110, 101, 119]"]);
    assert_eq!(undo.operations.len(), 2);
    assert_eq!(fs.entries["/a"].1, b"keep");
}

/// A missing file without `ignoreIfNotExists` fails the delete before anything runs.
#[test]
fn delete_of_a_missing_file_fails() {
    let mut fs = Recorder::default();
    let edit = FileEdit::Delete { old: Resource::file("/missing"), options: FileEditOptions::default(), undoes_create: false };
    assert_eq!(apply(&mut fs, vec![edit], None).unwrap_err().message, "file:///missing does not exist and can not be deleted");
    assert!(fs.events.is_empty());
}

/// bulkFileEdits.ts `isDeleteOfAncestor`: a folder deleted after its contents is checked once they are gone.
#[test]
fn bulk_edit_deletes_a_folder_after_its_contents_in_a_step_of_its_own() {
    let mut fs = Recorder::default();
    fs.entries.insert("/f".into(), (DIRECTORY, Vec::new()));
    fs.entries.insert("/f/a".into(), (FILE, b"a".to_vec()));
    fs.entries.insert("/g".into(), (FILE, b"g".to_vec()));
    let delete = |path: &str| FileEdit::Delete { old: Resource::file(path), options: FileEditOptions::default(), undoes_create: false };
    let undo = apply(&mut fs, vec![delete("/f/a"), delete("/g"), delete("/f")], None).unwrap();
    assert_eq!(undo.operations.len(), 2, "the folder's delete is its own step");
    assert!(fs.entries.is_empty());
    assert_eq!(is_equal_or_parent(&Resource::file("/F/a"), &Resource::file("/f")), !cfg!(target_os = "linux"));
    assert!(!is_equal_or_parent(&Resource::file("/fa"), &Resource::file("/f")));
}
