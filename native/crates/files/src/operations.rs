//! The working copy file service (workbench/services/workingCopy/common/workingCopyFileService.ts) and bulk file edits
//! (workbench/contrib/bulkEdit/browser/bulkFileEdits.ts): file operations that run the file operation participants
//! first and report themselves after, and the workspace edits built from them with their undo.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::{DIRECTORY, FILE, FileSystem, Mode, Resource, Result, TRASH};

/// `FileOperation` of platform/files/common/files.ts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FileOperation {
    Create = 0,
    Delete = 1,
    Move = 2,
    Copy = 3,
}

/// `SourceTargetPair`.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTarget {
    pub source: Option<Resource>,
    pub target: Resource,
}

/// `IFileOperationUndoRedoInfo`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UndoInfo {
    pub undo_redo_group_id: Option<u64>,
    pub is_undoing: bool,
}

/// What the working copy file service needs around the file service.
pub trait WorkingCopyFiles: FileSystem {
    /// `WorkingCopyFileOperationParticipant.participate`: the extension host's `onWill*` listeners and their edits.
    fn participate(&mut self, operation: FileOperation, files: &[SourceTarget], undo: UndoInfo);
    /// `onDidRunWorkingCopyFileOperation`.
    fn did_run(&mut self, operation: FileOperation, files: &[SourceTarget]);
    /// Only the extension event. A guarded side file can acquire a dirty
    /// working copy while its Undo or Redo is waiting on the file worker.
    fn notify_file_operation(&mut self, _operation: FileOperation, _files: &[SourceTarget]) {}
    /// `files.enableTrash`.
    fn enable_trash(&mut self) -> bool;
    /// `ITextFileService.getEncodedReadable(resource)`: the bytes of a new empty file in its `files.encoding`.
    fn empty_file(&mut self, resource: &Resource) -> Vec<u8>;
}

/// `ICreateFileOperation`.
pub struct CreateFile {
    pub resource: Resource,
    pub contents: Vec<u8>,
    pub overwrite: bool,
}

/// `IMoveOperation` / `ICopyOperation`.
pub struct MoveOrCopy {
    pub source: Resource,
    pub target: Resource,
    pub overwrite: bool,
}

/// `IDeleteOperation`.
pub struct Delete {
    pub resource: Resource,
    pub recursive: bool,
    pub use_trash: bool,
}

/// `WorkingCopyFileService.create`.
pub fn create(fs: &mut impl WorkingCopyFiles, operations: &[CreateFile], undo: UndoInfo) -> Result<()> {
    if operations.is_empty() {
        return Ok(());
    }
    let mut validated = Ok(());
    for operation in operations {
        validated = validated.and(crate::validate_create_file(fs, &operation.resource, operation.overwrite));
    }
    validated?;
    let files: Vec<SourceTarget> = operations.iter().map(|operation| SourceTarget { source: None, target: operation.resource.clone() }).collect();
    run_participants(fs, FileOperation::Create, &files, undo);
    // `Promises.settled`: every create runs, the first failure is the result.
    let mut created = Ok(());
    for operation in operations {
        created = created.and(crate::create_file(fs, &operation.resource, &operation.contents, operation.overwrite));
    }
    created?;
    fs.did_run(FileOperation::Create, &files);
    Ok(())
}

/// `WorkingCopyFileService.createFolder`.
pub fn create_folder(fs: &mut impl WorkingCopyFiles, resources: &[Resource], undo: UndoInfo) -> Result<()> {
    if resources.is_empty() {
        return Ok(());
    }
    let files: Vec<SourceTarget> = resources.iter().map(|resource| SourceTarget { source: None, target: resource.clone() }).collect();
    run_participants(fs, FileOperation::Create, &files, undo);
    let mut created = Ok(());
    for resource in resources {
        created = created.and(crate::create_folder(fs, resource));
    }
    created?;
    fs.did_run(FileOperation::Create, &files);
    Ok(())
}

/// `WorkingCopyFileService.move` / `copy`.
pub fn move_or_copy(fs: &mut impl WorkingCopyFiles, operations: &[MoveOrCopy], mode: Mode, undo: UndoInfo) -> Result<()> {
    for operation in operations {
        crate::validate_move_or_copy(fs, &operation.source, &operation.target, mode, operation.overwrite)?;
    }
    let files: Vec<SourceTarget> = operations.iter().map(|operation| SourceTarget { source: Some(operation.source.clone()), target: operation.target.clone() }).collect();
    let kind = if mode == Mode::Move { FileOperation::Move } else { FileOperation::Copy };
    run_participants(fs, kind, &files, undo);
    for operation in operations {
        crate::move_or_copy(fs, &operation.source, &operation.target, mode, operation.overwrite)?;
    }
    fs.did_run(kind, &files);
    Ok(())
}

/// `WorkingCopyFileService.delete`.
pub fn delete(fs: &mut impl WorkingCopyFiles, operations: &[Delete], undo: UndoInfo) -> Result<()> {
    for operation in operations {
        crate::validate_delete(fs, &operation.resource, operation.recursive, operation.use_trash)?;
    }
    let files: Vec<SourceTarget> = operations.iter().map(|operation| SourceTarget { source: None, target: operation.resource.clone() }).collect();
    run_participants(fs, FileOperation::Delete, &files, undo);
    for operation in operations {
        crate::delete(fs, &operation.resource, operation.recursive, operation.use_trash)?;
    }
    fs.did_run(FileOperation::Delete, &files);
    Ok(())
}

/// The file service participant (mainThreadFileSystemEventService.ts) skips operations that undo an earlier one.
fn run_participants(fs: &mut impl WorkingCopyFiles, operation: FileOperation, files: &[SourceTarget], undo: UndoInfo) {
    if !undo.is_undoing {
        fs.participate(operation, files, undo);
    }
}

/// `WorkspaceFileEditOptions`; unset and false differ where options are spread over defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileEditOptions {
    pub overwrite: Option<bool>,
    pub ignore_if_not_exists: Option<bool>,
    pub ignore_if_exists: Option<bool>,
    pub recursive: Option<bool>,
    pub copy: Option<bool>,
    pub folder: Option<bool>,
    pub skip_trash_bin: Option<bool>,
    pub max_size: Option<f64>,
}

impl FileEditOptions {
    /// `{ recursive, folder, ...options }`: the given values unless the options set them.
    fn over(&self, recursive: bool, folder: bool) -> FileEditOptions {
        FileEditOptions { recursive: self.recursive.or(Some(recursive)), folder: self.folder.or(Some(folder)), ..self.clone() }
    }

    /// `overwrite === undefined && ignoreIfExists`: skip the edit when its target exists.
    fn skips_existing(&self) -> bool {
        self.overwrite.is_none() && self.ignore_if_exists == Some(true)
    }
}

/// `RenameEdit`, `CopyEdit`, `DeleteEdit` and `CreateEdit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FileEdit {
    Rename { old: Resource, new: Resource, options: FileEditOptions },
    Copy { old: Resource, new: Resource, options: FileEditOptions },
    Delete { old: Resource, options: FileEditOptions, undoes_create: bool },
    Create { new: Resource, options: FileEditOptions, contents: Option<Vec<u8>> },
}

impl FileEdit {
    fn same_kind(&self, other: &FileEdit) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// One local CreateOperation for a guarded save. Never run other participants or
/// reload a model that may have opened since the workbench checked this path.
pub struct ExclusiveCreate {
    slot: UndoPinSlot,
    resource: Resource,
    options: FileEditOptions,
    contents: Option<Vec<u8>>,
}

/// Opening the new file is already a change. Even a failed write needs its Undo.
pub struct CreatedFile {
    pub undo: FileUndo,
    pub written: Result<()>,
}

impl ExclusiveCreate {
    pub fn from_edit(edit: FileEdit) -> Option<Self> {
        let FileEdit::Create { new, options, contents } = edit else { return None };
        if new.scheme != "file" || !new.authority.is_empty() || !new.query.is_empty()
            || options.overwrite == Some(true) || options.ignore_if_exists == Some(true) || options.folder == Some(true)
            || options.copy == Some(true) || options.recursive == Some(true) || options.max_size.is_some()
        {
            return None;
        }
        let path = crate::disk::fs_path(&new);
        if !path.is_absolute() || path.file_name().is_none() { return None }
        // The entire action is prepared before any edit. Reserve all its slots now.
        Some(Self { resource: new, options, contents, slot: UndoPinSlot::acquire(&UNDO_PINS).ok()? })
    }

    pub fn path(&self) -> std::path::PathBuf {
        crate::disk::fs_path(&self.resource)
    }

    /// bulkFileEdits.ts CreateOperation's encoding and inverse, with exclusive
    /// creation at the actual open, even if a link appeared after preflight.
    pub fn run(self, fs: &mut impl WorkingCopyFiles, group: u64) -> Result<CreatedFile> {
        let Self { resource, options, contents, slot } = self;
        let bytes = contents.unwrap_or_else(|| fs.empty_file(&resource));
        let (exclusive, written) = ExclusiveUndo::create(&resource, &bytes, slot)?;
        let inverse = FileEdit::Delete { old: resource, options, undoes_create: false };
        Ok(CreatedFile { undo: FileUndo { operations: vec![vec![inverse]], group, exclusive: Some(Box::new(exclusive)) }, written })
    }
}

/// These are long-lived Undo records. Bound their descriptors independently of
/// transient Save As targets. Exhaustion must fail before creating another file.
const MAX_UNDO_PINS: usize = 32;
static UNDO_PINS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct UndoPinSlot(&'static AtomicUsize);

impl UndoPinSlot {
    fn acquire(used: &'static AtomicUsize) -> Result<Self> {
        let slot = Self(used);
        // Only the number of open slots is shared. Drop also rolls back a failed reservation.
        if used.fetch_add(1, Ordering::Relaxed) >= MAX_UNDO_PINS {
            return Err(crate::plain_error("Too many created files are pending undo."));
        }
        Ok(slot)
    }
}

impl Drop for UndoPinSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct CreatedRevision {
    revision: crate::disk::FileRevision,
    // A Unix (device, inode) pair can be reused as soon as the last link and
    // descriptor go away. On Windows the revision itself owns a file handle.
    #[cfg(unix)]
    _inode: std::fs::File,
    _slot: UndoPinSlot,
}

impl PartialEq for CreatedRevision {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

/// Only the inverse of an ExclusiveCreate carries this state. Keep a revision
/// and a content fingerprint until Undo, then the actual bytes needed by Redo.
#[derive(Debug, PartialEq)]
enum ExclusiveUndo {
    Delete { pinned: CreatedRevision, fingerprint: u64 },
    Create,
    Unverified,
}

impl ExclusiveUndo {
    fn fingerprint(bytes: &[u8]) -> u64 {
        use std::hash::{DefaultHasher, Hasher};
        let mut hash = DefaultHasher::new();
        hash.write(bytes);
        hash.finish()
    }

    fn create(resource: &Resource, bytes: &[u8], slot: UndoPinSlot) -> Result<(Self, Result<()>)> {
        use std::io::{Seek, Write};
        let path = crate::disk::path(resource)?;
        let mut file = std::fs::File::create_new(&path).map_err(|error| crate::disk::io_error(error, "open", &path))?;
        let written = file.write_all(bytes).map_err(|error| crate::disk::io_error(error, "write", &path));
        // Even a partial write created a file. Its offset, not the current
        // length of the file, identifies the prefix that this operation wrote.
        let bytes = if written.is_ok() {
            bytes
        } else {
            let Some(prefix) = file.stream_position().ok().and_then(|offset| bytes.get(..usize::try_from(offset).ok()?)) else {
                return Ok((Self::Unverified, written));
            };
            prefix
        };
        let revision = match crate::disk::FileRevision::from_file(&file) {
            Ok(revision) => revision,
            Err(error) => {
                let error = crate::disk::io_error(error, "fstat", &path);
                return Ok((Self::Unverified, written.and(Err(error))));
            }
        };
        if revision.size != bytes.len() as u64 {
            let error = crate::plain_error(format!("{} has changed in the meantime", resource.for_error()));
            return Ok((Self::Unverified, written.and(Err(error))));
        }
        // Prefer a read-only pin so a generated executable can run. Check it
        // while the writer still pins the original inode, including on unlink.
        #[cfg(unix)]
        let inode = crate::disk::open_regular(&path, false).ok()
            .filter(|pin| crate::disk::FileRevision::from_file(pin).is_ok_and(|now| now == revision))
            .unwrap_or(file);
        let pinned = CreatedRevision {
            revision,
            #[cfg(unix)]
            _inode: inode,
            _slot: slot,
        };
        Ok((Self::Delete { pinned, fingerprint: Self::fingerprint(bytes) }, written))
    }

    fn reverse(&mut self, edit: &mut FileEdit, fs: &mut impl WorkingCopyFiles) -> Result<()> {
        use std::io::Read;
        match (&*self, &*edit) {
            (Self::Delete { pinned, fingerprint }, FileEdit::Delete { old, options, .. }) => {
                let revision = &pinned.revision;
                let path = crate::disk::path(old)?;
                let changed = || crate::plain_error(format!("{} has changed in the meantime", old.for_error()));
                let file = crate::disk::open_regular(&path, false).map_err(|error| crate::disk::io_error(error, "open", &path))?;
                let unchanged = || crate::disk::FileRevision::from_file(&file).is_ok_and(|now| &now == revision)
                    && std::fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_file()) && revision.same_file(&path).unwrap_or(false);
                if !unchanged() { return Err(changed()) }
                let trash = options.skip_trash_bin != Some(true) && fs.capabilities(&old.scheme).is_some_and(|caps| caps & TRASH != 0) && fs.enable_trash();
                crate::validate_delete(fs, old, false, trash)?;
                let mut bytes = Vec::new();
                (&file).take(revision.size.saturating_add(1)).read_to_end(&mut bytes).map_err(|error| crate::disk::io_error(error, "read", &path))?;
                if bytes.len() as u64 != revision.size || Self::fingerprint(&bytes) != *fingerprint || !unchanged() { return Err(changed()) }
                fs.delete(old, false, trash)?;
                drop(file);
                *self = Self::Create;
                fs.notify_file_operation(FileOperation::Delete, &[SourceTarget { source: None, target: old.clone() }]);
                *edit = FileEdit::Create { new: old.clone(), options: options.clone(), contents: Some(bytes) };
                Ok(())
            }
            (Self::Create, FileEdit::Create { new, options, contents: Some(bytes) }) => {
                let (next, written) = Self::create(new, bytes, UndoPinSlot::acquire(&UNDO_PINS)?)?;
                if written.is_ok() {
                    fs.notify_file_operation(FileOperation::Create, &[SourceTarget { source: None, target: new.clone() }]);
                }
                *edit = FileEdit::Delete { old: new.clone(), options: options.clone(), undoes_create: false };
                *self = next;
                written
            }
            _ => Err(crate::plain_error("Could not verify the created file.")),
        }
    }
}

/// `FileUndoRedoElement`: the edits that reverse each group of the applied edit, in order, and the edit's
/// `UndoRedoGroup` id. It crosses from the extension host thread to the workbench as JSON.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileUndo {
    pub operations: Vec<Vec<FileEdit>>,
    pub group: u64,
    // Guarded creates travel on the local FileJob channel, never as a host DTO.
    #[serde(skip)]
    exclusive: Option<Box<ExclusiveUndo>>,
}

/// `new UndoRedoGroup()`: a group id no other edit has (`UndoRedoGroup._ID`).
pub fn new_undo_group() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl FileUndo {
    /// `undo` and `redo` (`_reverse`): performs each group and keeps what reverses it again.
    pub fn reverse(&mut self, fs: &mut impl WorkingCopyFiles) -> Result<()> {
        if let Some(exclusive) = &mut self.exclusive {
            let Some(edit) = self.operations.first_mut().and_then(|group| group.first_mut()) else {
                return Err(crate::plain_error("Could not verify the created file."));
            };
            return exclusive.reverse(edit, fs);
        }
        for operation in &mut self.operations {
            *operation = perform(fs, operation, UndoInfo { undo_redo_group_id: None, is_undoing: true })?;
        }
        Ok(())
    }

    /// `IWorkspaceUndoRedoElement.resources`.
    pub fn resources(&self) -> Vec<Resource> {
        let mut resources = Vec::new();
        for edit in self.operations.iter().flatten() {
            match edit {
                FileEdit::Rename { old, new, .. } | FileEdit::Copy { old, new, .. } => resources.extend([new.clone(), old.clone()]),
                FileEdit::Delete { old, .. } => resources.push(old.clone()),
                FileEdit::Create { new, .. } => resources.push(new.clone()),
            }
        }
        resources
    }
}

/// `BulkFileEdits.apply`: consecutive edits of one kind run as one operation; the result undoes them all.
pub fn apply(fs: &mut impl WorkingCopyFiles, edits: Vec<FileEdit>, undo_redo_group_id: Option<u64>) -> Result<FileUndo> {
    let mut groups: Vec<Vec<FileEdit>> = Vec::new();
    for edit in edits {
        match groups.last_mut() {
            Some(group) if group[0].same_kind(&edit) && !is_delete_of_ancestor(&edit, group) => group.push(edit),
            _ => groups.push(vec![edit]),
        }
    }
    // bulkEditService.ts: an edit without a running group's id starts a group of its own.
    let undo_group = undo_redo_group_id.unwrap_or_else(new_undo_group);
    let mut undo = FileUndo { group: undo_group, ..FileUndo::default() };
    for group in groups {
        undo.operations.push(perform(fs, &group, UndoInfo { undo_redo_group_id: Some(undo_group), is_undoing: false })?);
    }
    Ok(undo)
}

/// `isDeleteOfAncestor`: a group's deletes are all checked before any runs, so a folder deleted after its contents (a
/// non-recursive delete of a folder the group just emptied) starts a group of its own.
fn is_delete_of_ancestor(edit: &FileEdit, group: &[FileEdit]) -> bool {
    let FileEdit::Delete { old: folder, .. } = edit else { return false };
    group.iter().any(|other| matches!(other, FileEdit::Delete { old, .. } if is_equal_or_parent(old, folder)))
}

/// `extUriBiasedIgnorePathCase.isEqualOrParent`: path case counts only for Linux files.
fn is_equal_or_parent(resource: &Resource, folder: &Resource) -> bool {
    if resource.scheme != folder.scheme || !resource.authority.eq_ignore_ascii_case(&folder.authority) {
        return false;
    }
    let ignore_case = resource.scheme != "file" || !cfg!(target_os = "linux");
    let fold = |path: &str| if ignore_case { path.to_lowercase() } else { path.to_owned() };
    let (path, folder) = (fold(&resource.path), fold(folder.path.trim_end_matches('/')));
    path == folder || path.strip_prefix(&folder).is_some_and(|rest| rest.starts_with('/'))
}

/// `RenameOperation`, `CopyOperation`, `DeleteOperation` or `CreateOperation.perform` for a group of one kind: the
/// edits that reverse it, empty for a `Noop`.
fn perform(fs: &mut impl WorkingCopyFiles, group: &[FileEdit], undo: UndoInfo) -> Result<Vec<FileEdit>> {
    match group.first() {
        Some(FileEdit::Rename { .. }) => rename(fs, group, undo),
        Some(FileEdit::Copy { .. }) => copy(fs, group, undo),
        Some(FileEdit::Delete { .. }) => delete_edits(fs, group, undo),
        Some(FileEdit::Create { .. }) => create_edits(fs, group, undo),
        None => Ok(Vec::new()),
    }
}

fn rename(fs: &mut impl WorkingCopyFiles, group: &[FileEdit], undo: UndoInfo) -> Result<Vec<FileEdit>> {
    let mut moves = Vec::new();
    let mut undoes = Vec::new();
    for edit in group {
        let FileEdit::Rename { old, new, options } = edit else { continue };
        if options.skips_existing() && crate::exists(fs, new)? {
            continue;
        }
        moves.push(MoveOrCopy { source: old.clone(), target: new.clone(), overwrite: options.overwrite == Some(true) });
        undoes.push(FileEdit::Rename { old: new.clone(), new: old.clone(), options: options.clone() });
    }
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    move_or_copy(fs, &moves, Mode::Move, undo)?;
    Ok(undoes)
}

fn copy(fs: &mut impl WorkingCopyFiles, group: &[FileEdit], undo: UndoInfo) -> Result<Vec<FileEdit>> {
    let mut copies = Vec::new();
    for edit in group {
        let FileEdit::Copy { old, new, options } = edit else { continue };
        if options.skips_existing() && crate::exists(fs, new)? {
            continue;
        }
        copies.push(MoveOrCopy { source: old.clone(), target: new.clone(), overwrite: options.overwrite == Some(true) });
    }
    if copies.is_empty() {
        return Ok(Vec::new());
    }
    move_or_copy(fs, &copies, Mode::Copy, undo)?;
    // Upstream pairs the copied stats with the edits by index, skipped edits included.
    let mut undoes = Vec::new();
    for (index, copied) in copies.iter().enumerate() {
        let FileEdit::Copy { options, .. } = &group[index] else { continue };
        let is_directory = crate::resolve(fs, &copied.target)?.file_type & DIRECTORY != 0;
        let folder = options.folder == Some(true) || is_directory;
        undoes.push(FileEdit::Delete { old: copied.target.clone(), options: options.over(true, folder), undoes_create: false });
    }
    Ok(undoes)
}

fn create_edits(fs: &mut impl WorkingCopyFiles, group: &[FileEdit], undo: UndoInfo) -> Result<Vec<FileEdit>> {
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let mut undoes = Vec::new();
    for edit in group {
        let FileEdit::Create { new, options, contents } = edit else { continue };
        // An untitled resource is left to a later text edit.
        if new.scheme == "untitled" {
            continue;
        }
        if options.skips_existing() && crate::exists(fs, new)? {
            continue;
        }
        let folder = options.folder == Some(true);
        if folder {
            folders.push(new.clone());
        } else {
            let bytes = contents.clone().unwrap_or_else(|| fs.empty_file(new));
            files.push(CreateFile { resource: new.clone(), contents: bytes, overwrite: options.overwrite == Some(true) });
        }
        undoes.push(FileEdit::Delete { old: new.clone(), options: options.clone(), undoes_create: !folder && contents.is_none() });
    }
    if folders.is_empty() && files.is_empty() {
        return Ok(Vec::new());
    }
    create_folder(fs, &folders, undo)?;
    create(fs, &files, undo)?;
    Ok(undoes)
}

fn delete_edits(fs: &mut impl WorkingCopyFiles, group: &[FileEdit], undo: UndoInfo) -> Result<Vec<FileEdit>> {
    let mut deletes = Vec::new();
    let mut undoes = Vec::new();
    for edit in group {
        let FileEdit::Delete { old, options, undoes_create } = edit else { continue };
        let Ok(stat) = crate::resolve(fs, old) else {
            if options.ignore_if_not_exists != Some(true) {
                return Err(crate::plain_error(format!("{} does not exist and can not be deleted", uri_string(old))));
            }
            continue;
        };
        let has_trash = fs.capabilities(&old.scheme).is_some_and(|capabilities| capabilities & TRASH != 0);
        let use_trash = options.skip_trash_bin != Some(true) && has_trash && fs.enable_trash();
        deletes.push(Delete { resource: old.clone(), recursive: options.recursive == Some(true), use_trash });
        if stat.file_type & (FILE | DIRECTORY) == 0 {
            continue;
        }
        // A file too large is not restored by undo.
        let mut contents = None;
        let mut exceeds_max_size = false;
        if !undoes_create && options.folder != Some(true) {
            exceeds_max_size = options.max_size.is_some_and(|max_size| stat.size as f64 > max_size);
            if !exceeds_max_size {
                match crate::read_file(fs, old) {
                    Ok(bytes) => contents = Some(bytes),
                    Err(error) => eprintln!("[bulk edit] {error}"),
                }
            }
        }
        if !exceeds_max_size {
            undoes.push(FileEdit::Create { new: old.clone(), options: options.clone(), contents });
        }
    }
    if deletes.is_empty() {
        return Ok(Vec::new());
    }
    delete(fs, &deletes, undo)?;
    Ok(undoes)
}

/// `URI.toString()` without its percent-encoding, for the error of a missing file.
fn uri_string(resource: &Resource) -> String {
    format!("{}://{}{}", resource.scheme, resource.authority, resource.path)
}

#[cfg(test)]
mod tests;
