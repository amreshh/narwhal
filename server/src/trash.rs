//! The Trash. A deleted item is moved to `<root>/.narwhal-trash/files/<id>`,
//! and `info/<id>.json` records where it came from and when. The folder sits
//! on the same volume as everything else, so trashing and restoring are
//! cheap renames. API paths can never reach it (see `confined::Root`), and
//! its folders are opened without following symlinks, so it can't be
//! redirected somewhere else either.

use crate::confined::{Dir, Root};
use crate::error::{ApiError, ApiResult};
use crate::fsops::{self, encode_name, entry_nofollow, label, normalize_virtual, now, rename_unique};
use crate::jobs::Task;
use narwhal_shared::{vjoin, vparent, OpReport, TrashItem};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

/// Name of the Trash folder in the root. Reserved: nothing else may use it.
pub const DIR: &str = ".narwhal-trash";

/// A record younger than this is never treated as stale: its item may be
/// moving into the Trash right now.
const RECORD_GRACE_SECS: i64 = 300;

/// Remove the record of an item that is gone, unless the item may still be
/// on its way in.
fn drop_stale_record(info: &Dir, id: &str) {
    for rec in [record(id), partial_record(id)] {
        if info.lstat(&rec).is_ok_and(|m| now() - m.modified > RECORD_GRACE_SECS) {
            let _ = info.unlink(&rec);
        }
    }
}

fn drop_record(info: &Dir, id: &str) {
    for rec in [record(id), partial_record(id)] {
        let _ = info.unlink(&rec);
    }
}

#[derive(Serialize, Deserialize)]
struct Meta {
    /// Original virtual path.
    path: String,
    /// Seconds since the Unix epoch.
    deleted: i64,
    /// From the record's name: see `partial_record`.
    #[serde(skip)]
    partial: bool,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Ids are generated here; anything else from a client is refused, so an id
/// can never name a path outside the Trash.
fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn check_id(id: &str) -> ApiResult<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(ApiError::bad_request("Invalid Trash item"))
    }
}

fn record(id: &str) -> OsString {
    OsString::from(format!("{id}.json"))
}

/// What a folder's record is renamed to before the folder is deleted for
/// good. If that's cut off (cancelled, or by the server's end), what is left
/// isn't taken for the whole folder. A new name takes no space, so this also
/// works on a full disk.
fn partial_record(id: &str) -> OsString {
    OsString::from(format!("{id}.deleting"))
}

/// The `files` and `info` folders. With `create`, missing ones are created;
/// otherwise None means there is no Trash yet. A symlink (or a file) in
/// place of one of them is refused: it could lead anywhere.
fn dirs(root: &Root, create: bool) -> io::Result<Option<(Dir, Dir)>> {
    let open = |parent: &Dir, name: &str| -> io::Result<Option<Dir>> {
        let name = OsStr::new(name);
        if create {
            match parent.mkdir(name, 0o777) {
                Ok(()) => parent.sync()?,
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
        match parent.open_dir(name) {
            Ok(d) => Ok(Some(d)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !create => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(e),
            Err(_) => Err(io::Error::other(format!("{DIR} in the storage root is damaged (not a folder)"))),
        }
    };
    let Some(base) = open(root.dir(), DIR)? else { return Ok(None) };
    let (Some(files), Some(info)) = (open(&base, "files")?, open(&base, "info")?) else { return Ok(None) };
    Ok(Some((files, info)))
}

fn read_meta(info: &Dir, id: &str) -> io::Result<Meta> {
    let (mut file, partial) = match info.open_file(&record(id)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (info.open_file(&partial_record(id))?, true),
        file => (file?, false),
    };
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    let meta: Meta = serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Meta { partial, ..meta })
}

/// `read_meta`, or for a damaged record what is still known: the id says when
/// the item was deleted. It gets the id for a name, in the root.
fn read_or_guess_meta(info: &Dir, id: &str) -> io::Result<Meta> {
    match read_meta(info, id) {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let whole = info.lstat(&record(id));
            let partial = whole.is_err();
            let modified = whole.or_else(|_| info.lstat(&partial_record(id)))?.modified;
            let from_id = id.split_once('-').and_then(|(secs, _)| secs.parse().ok());
            Ok(Meta { path: format!("/{id}"), deleted: from_id.unwrap_or(modified), partial })
        }
        res => res,
    }
}

/// Ids of everything listed in `info`.
fn ids(info: &Dir) -> Vec<String> {
    info.entries()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, _)| {
            let name = name.to_str()?;
            name.strip_suffix(".json").or_else(|| name.strip_suffix(".deleting")).map(str::to_string)
        })
        .filter(|id| valid_id(id))
        .collect()
}

/// Number of items in the Trash (without creating it).
pub fn count(root: &Root) -> u32 {
    match dirs(root, false) {
        Ok(Some((_, info))) => ids(&info).len() as u32,
        _ => 0,
    }
}

/// Move items to the Trash, until `task` is cancelled. `ids` in the report
/// lists their Trash ids.
pub fn trash(root: &Root, paths: &[String], task: &Task) -> OpReport {
    let mut report = OpReport::default();
    let (files, info) = match dirs(root, true) {
        Ok(Some(d)) => d,
        res => {
            let why = res.err().map(|e| ApiError::from(e).message).unwrap_or_default();
            report.errors.push(format!("Could not open the Trash: {why}"));
            return report;
        }
    };
    let failed = |vp: &str, e: ApiError| format!("{}: {}", label(vp), e.message);
    for batch in paths.chunks(BATCH) {
        // Every item's record first, and on disk before anything moves: after
        // a power cut, an item without one couldn't be restored.
        let mut ready = Vec::new();
        for vp in batch {
            if task.stopped() {
                break;
            }
            match prepare(root, &info, vp) {
                Ok(p) => ready.push((vp, p)),
                Err(e) => report.errors.push(failed(vp, e)),
            }
        }
        let names = info.sync();
        for (vp, p) in ready {
            if task.stopped() {
                let _ = info.unlink(&record(&p.id));
                continue;
            }
            let synced = match &names {
                Ok(()) => p.record.sync_all(),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            };
            match synced.map_err(ApiError::from).and_then(|()| move_in(&files, &p)) {
                Ok(()) => {
                    report.done += 1;
                    report.ids.push(p.id);
                    task.item_done();
                }
                Err(e) => {
                    let _ = info.unlink(&record(&p.id));
                    report.errors.push(failed(vp, e));
                }
            }
        }
        if task.stopped() {
            // Unless that was the last of them.
            report.cancelled = report.done as usize + report.errors.len() < paths.len();
            break;
        }
    }
    report
}

/// Items whose records are written together. They stay open meanwhile.
const BATCH: usize = 64;

/// An item about to move to the Trash.
struct Prepared {
    dir: Dir,
    name: OsString,
    id: String,
    record: File,
}

/// Write the record of the item `vp`, under a new id.
fn prepare(root: &Root, info: &Dir, vp: &str) -> ApiResult<Prepared> {
    let Some((dir, name)) = fsops::locate(root, vp)? else {
        return Err(ApiError::forbidden("The root folder cannot be deleted"));
    };
    dir.lstat(&name)?;
    let meta = serde_json::to_vec(&Meta { path: normalize_virtual(vp)?, deleted: now(), partial: false })
        .map_err(|e| ApiError::internal(e.to_string()))?;
    loop {
        let id = format!("{}-{}-{}", now(), std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
        match info.create_file(&record(&id), 0o666) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(&meta) {
                    let _ = info.unlink(&record(&id));
                    return Err(e.into());
                }
                return Ok(Prepared { dir, name, id, record: file });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

fn move_in(files: &Dir, item: &Prepared) -> ApiResult<()> {
    item.dir.rename_noreplace(&item.name, files, OsStr::new(&item.id)).map_err(|e| {
        if crate::confined::errno(&e) == Some(rustix::io::Errno::XDEV) {
            ApiError::bad_request("It is on a different volume than the Trash; use Delete Permanently (Shift+Del)")
        } else {
            e.into()
        }
    })
}

/// Everything in the Trash, most recently deleted first. An item whose
/// record is damaged is listed under its id.
pub fn list(root: &Root) -> ApiResult<Vec<TrashItem>> {
    let Some((files, info)) = dirs(root, false)? else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    let counter = fsops::Counter::new();
    for id in ids(&info) {
        let Ok(meta) = read_or_guess_meta(&info, &id) else { continue };
        match entry_nofollow(&files, OsStr::new(&id), meta.path, &counter) {
            Some(entry) => out.push(TrashItem { id, entry, deleted: meta.deleted, partial: meta.partial }),
            None => drop_stale_record(&info, &id),
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.deleted));
    Ok(out)
}

/// Put items back where they were. Missing folders are recreated, and a
/// name that has been taken meanwhile gets a " (1)" suffix. `ids` in the
/// report lists the restored paths. An item whose record is damaged goes to
/// the root, under its id. Ends early once `task` is cancelled.
pub fn restore(root: &Root, ids: &[String], task: &Task) -> OpReport {
    let mut report = OpReport::default();
    let trash = dirs(root, false);
    for id in ids {
        if task.stopped() {
            report.cancelled = true;
            break;
        }
        let mut name = id.clone();
        let res = (|| -> ApiResult<String> {
            check_id(id)?;
            let Some((files, info)) = trash.as_ref().map_err(|e| ApiError::internal(e.to_string()))? else {
                return Err(ApiError::not_found("No such item in the Trash"));
            };
            let meta = read_or_guess_meta(info, id)?;
            // The record names the item, which had this name before: it isn't
            // held to the rules for new names. A broken record may have none;
            // fall back to the id.
            let mut dirs = fsops::names(&meta.path)?;
            let old_name = dirs.pop().unwrap_or_else(|| id.into());
            name = label(&encode_name(&old_name));
            files.lstat(OsStr::new(id))?;
            if meta.partial {
                return Err(ApiError::conflict("Only a part of it is left, as deleting it was cut off"));
            }
            let dir = fsops::make_dirs(root, "/", &dirs)?;
            let target = rename_unique(files, OsStr::new(id), &dir, &old_name)?;
            let _ = info.unlink(&record(id));
            Ok(vjoin(&normalize_virtual(&vparent(&meta.path))?, &encode_name(&target)))
        })();
        match res {
            Ok(path) => {
                report.done += 1;
                report.ids.push(path);
                task.item_done();
            }
            Err(e) => report.errors.push(format!("{name}: {}", e.message)),
        }
    }
    report
}

fn purge_one(files: &Dir, info: &Dir, id: &str, task: &Task) -> ApiResult<()> {
    check_id(id)?;
    let name = OsStr::new(id);
    let is_dir = files.lstat(name).is_ok_and(|m| m.is_dir());
    let marked = is_dir && mark_partial(info, id)?;
    let removed = Cell::new(false);
    let count = || {
        removed.set(true);
        task.entry_done();
    };
    match files.remove_while(name, &|| task.check(), &count) {
        Ok(()) => drop_record(info, id),
        Err(e) if e.kind() == io::ErrorKind::NotFound => drop_stale_record(info, id),
        Err(e) => {
            // Nothing was deleted: it's still whole.
            if marked && !removed.get() {
                let _ = info.rename(&partial_record(id), info, &record(id));
            }
            return Err(e.into());
        }
    }
    Ok(())
}

/// Mark an item as only partly there. False if it was already, or has no
/// record.
fn mark_partial(info: &Dir, id: &str) -> io::Result<bool> {
    match info.rename(&record(id), info, &partial_record(id)) {
        Ok(()) => {
            // For a power cut. Deleting matters more, e.g. on a full disk.
            let _ = info.sync();
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Delete items from the Trash for good.
pub fn purge(root: &Root, ids: &[String], task: &Task) -> OpReport {
    let mut report = OpReport::default();
    let (files, info) = match dirs(root, false) {
        Ok(Some(d)) => d,
        // No Trash: nothing to delete.
        Ok(None) => return report,
        Err(e) => {
            report.errors.push(format!("Could not open the Trash: {}", ApiError::from(e).message));
            return report;
        }
    };
    let name = |id: &str| read_meta(&info, id).map(|m| label(&m.path)).unwrap_or(id.to_string());
    fsops::for_each(ids, task, name, |id| purge_one(&files, &info, id, task))
}

/// Delete everything in the Trash, including leftovers without a record.
/// Deleting can take a while; what is moved to the Trash meanwhile stays.
pub fn empty(root: &Root, task: &Task) -> OpReport {
    let Ok(Some((files, info))) = dirs(root, false) else { return purge(root, &[], task) };
    let mut report = purge(root, &ids(&info), task);
    if !report.cancelled {
        remove_leftovers(&files, &info, &mut report, task);
    }
    report
}

/// Remove items that have no record. An item's record is written before the
/// item is moved in, so one with a record was just trashed (or could not be
/// deleted, which is reported already).
fn remove_leftovers(files: &Dir, info: &Dir, report: &mut OpReport, task: &Task) {
    for (name, _) in files.entries().unwrap_or_default() {
        let is_missing = |suffix: &str| {
            let mut rec = name.clone();
            rec.push(suffix);
            info.lstat(&rec).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        };
        if !(is_missing(".json") && is_missing(".deleting")) {
            continue;
        }
        match fsops::remove(files, &name, task) {
            Err(_) if task.stopped() => {
                report.cancelled = true;
                return;
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                report.errors.push(format!("{}: {}", name.display(), ApiError::from(e).message));
            }
            _ => {}
        }
    }
}

/// Delete items that have been in the Trash for more than `days` days.
pub fn expire(root: &Root, days: u64) -> OpReport {
    let Ok(Some((_, info))) = dirs(root, false) else { return OpReport::default() };
    let age = i64::try_from(days).unwrap_or(i64::MAX).saturating_mul(86_400);
    let cutoff = now().saturating_sub(age);
    let old: Vec<String> = ids(&info)
        .into_iter()
        .filter(|id| read_or_guess_meta(&info, id).map(|m| m.deleted < cutoff).unwrap_or(false))
        .collect();
    purge(root, &old, &Task::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn setup() -> (tempfile::TempDir, PathBuf, Root) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(path.join("docs/sub")).unwrap();
        fs::write(path.join("docs/a.txt"), b"hello").unwrap();
        fs::write(path.join("docs/sub/b.txt"), b"world!").unwrap();
        let root = Root::open(&path, DIR).unwrap();
        (tmp, path, root)
    }

    /// An operation nobody cancels.
    fn go() -> Task {
        Task::default()
    }

    #[test]
    fn trash_and_restore() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs/a.txt".into(), "/docs/sub".into()], &go());
        assert_eq!(r.done, 2, "{:?}", r.errors);
        assert!(!path.join("docs/a.txt").exists());
        assert!(!path.join("docs/sub").exists());
        assert_eq!(count(&root), 2);

        let items = list(&root).unwrap();
        assert_eq!(items.len(), 2);
        let file = items.iter().find(|i| i.entry.name == "a.txt").unwrap();
        assert_eq!(file.entry.path, "/docs/a.txt");
        assert_eq!(file.entry.size, 5);

        // The name was taken meanwhile: restore next to it.
        fs::write(path.join("docs/a.txt"), b"new").unwrap();
        let r = restore(&root, std::slice::from_ref(&file.id), &go());
        assert_eq!(r.ids, vec!["/docs/a (1).txt".to_string()]);
        assert_eq!(fs::read(path.join("docs/a (1).txt")).unwrap(), b"hello");
        assert_eq!(count(&root), 1);
    }

    #[test]
    fn restore_recreates_missing_folders() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs/sub/b.txt".into()], &go());
        fs::remove_dir_all(path.join("docs")).unwrap();
        let r = restore(&root, &r.ids, &go());
        assert_eq!(r.done, 1, "{:?}", r.errors);
        assert_eq!(fs::read(path.join("docs/sub/b.txt")).unwrap(), b"world!");
    }

    #[test]
    fn purge_empty_and_expire() {
        let (_t, path, root) = setup();
        assert_eq!((count(&root), list(&root).unwrap().len(), empty(&root, &go()).done), (0, 0, 0), "no Trash yet");
        let r = trash(&root, &["/docs/a.txt".into()], &go());
        assert_eq!(purge(&root, &r.ids, &go()).done, 1);
        assert_eq!(count(&root), 0);
        assert!(fs::read_dir(path.join(DIR).join("files")).unwrap().next().is_none());

        trash(&root, &["/docs/sub".into()], &go());
        assert_eq!(expire(&root, 30).done, 0);
        // Huge values mean "keep", not an overflow that empties the Trash.
        assert_eq!(expire(&root, u64::MAX).done, 0);
        assert_eq!(count(&root), 1);
        empty(&root, &go());
        assert_eq!(count(&root), 0);
        assert!(list(&root).unwrap().is_empty());
    }

    #[test]
    fn items_trashed_while_it_is_emptied_are_kept() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs/a.txt".into()], &go());
        fs::write(path.join(DIR).join("files/leftover"), b"x").unwrap();
        // The last step of `empty`, as if a.txt was trashed after the list of
        // what to delete was made.
        let (files, info) = dirs(&root, false).unwrap().unwrap();
        let mut report = OpReport::default();
        remove_leftovers(&files, &info, &mut report, &go());
        assert_eq!(report, OpReport::default());
        assert_eq!(files.entries().unwrap().len(), 1, "only the leftover is gone");
        assert_eq!(restore(&root, &r.ids, &go()).done, 1);
        assert_eq!(fs::read(path.join("docs/a.txt")).unwrap(), b"hello");
    }

    #[test]
    fn items_are_restored_under_their_own_name() {
        use std::os::unix::ffi::OsStrExt;
        let (_t, path, root) = setup();
        let names = ["back\\slash.txt", " spaces ", "new\nline"].map(OsStr::new);
        for name in names.into_iter().chain([OsStr::from_bytes(b"x\xe9.txt")]) {
            let dir = path.join("docs").join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(name), b"x").unwrap();
            let vpath = format!("/docs/{0}/{0}", encode_name(name));
            let r = trash(&root, std::slice::from_ref(&vpath), &go());
            assert_eq!(list(&root).unwrap()[0].entry.path, vpath);
            fs::remove_dir(&dir).unwrap();
            let r = restore(&root, &r.ids, &go());
            assert_eq!((r.ids, r.errors), (vec![vpath], vec![]));
            assert!(dir.join(name).exists());
        }
    }

    #[test]
    fn records_of_items_on_their_way_in_are_kept() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs/a.txt".into()], &go());
        // As if `list` ran between writing the record and moving the item.
        fs::rename(path.join(DIR).join("files").join(&r.ids[0]), path.join("away")).unwrap();
        assert!(list(&root).unwrap().is_empty());
        assert_eq!(count(&root), 1, "a fresh record survives a listing");
        empty(&root, &go());
        assert_eq!(count(&root), 1, "and emptying the Trash");
    }

    #[test]
    fn trash_is_unreachable_and_ids_are_checked() {
        let (_t, path, root) = setup();
        trash(&root, &["/docs/a.txt".into()], &go());
        assert!(fsops::open_dir(&root, &format!("/{DIR}/files")).is_err());
        assert!(fsops::list_dir(&root, "/", true).unwrap().entries.iter().all(|e| e.name != DIR));
        assert!(fsops::sanitize_name(DIR).is_err());
        assert!(restore(&root, &["../../docs".into()], &go()).errors.len() == 1);
        assert!(purge(&root, &["../docs".into()], &go()).errors.len() == 1);
        assert!(path.join("docs").exists());
        assert!(trash(&root, &["/".into()], &go()).errors.len() == 1);
        // Not through a symlink either.
        std::os::unix::fs::symlink(DIR, path.join("t")).unwrap();
        assert!(fsops::list_dir(&root, "/t", true).is_err());
    }

    #[test]
    fn trash_is_unreachable_through_a_link_back_to_the_root() {
        use narwhal_shared::{RenameReq, TransferOp};
        let (_t, path, root) = setup();
        trash(&root, &["/docs/a.txt".into()], &go());
        std::os::unix::fs::symlink("..", path.join("docs/up")).unwrap();
        let through = format!("/docs/up/{DIR}");
        let paths = vec![through.clone()];
        assert_eq!(fsops::delete(&root, &paths, &go()).errors.len(), 1);
        assert_eq!(trash(&root, &paths, &go()).errors.len(), 1);
        for op in [TransferOp::Copy, TransferOp::Move] {
            let dest = fsops::open_dest(&root, "/docs/sub").unwrap();
            assert_eq!(fsops::transfer(&root, &paths, &dest, op, &go()).errors.len(), 1, "{op:?}");
        }
        assert!(fsops::rename(&root, &RenameReq { path: through.clone(), new_name: "x".into() }).is_err());
        assert!(fsops::size_of(&root, &through, &false.into()).is_err());
        assert!(fsops::make_dirs(&root, "/docs/up", &[DIR.into(), "files".into()]).is_err());
        assert_eq!((count(&root), list(&root).unwrap().len()), (1, 1));
        assert!(!path.join("docs/sub").join(DIR).exists());
        // Only the root's own entry is special.
        assert_eq!(fsops::delete(&root, &["/docs/up/docs/sub/b.txt".into()], &go()).done, 1);
    }

    #[test]
    fn a_trash_folder_that_is_a_symlink_is_never_used() {
        let (_t, path, root) = setup();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(outside.path().join("files/victim")).unwrap();
        fs::create_dir(outside.path().join("info")).unwrap();
        std::os::unix::fs::symlink(outside.path(), path.join(DIR)).unwrap();
        empty(&root, &go());
        expire(&root, 0);
        assert!(outside.path().join("files/victim").exists(), "nothing outside the root may be deleted");
        assert_eq!(trash(&root, &["/docs/a.txt".into()], &go()).errors.len(), 1);
        assert!(path.join("docs/a.txt").exists());
    }

    #[test]
    fn items_with_a_damaged_record_are_not_lost() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs/a.txt".into(), "/docs/sub".into()], &go());
        for (id, damage) in r.ids.iter().zip(["", "{\"path\": \"/do"]) {
            fs::write(path.join(DIR).join("info").join(format!("{id}.json")), damage).unwrap();
        }
        let items = list(&root).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| r.ids.contains(&i.id) && i.entry.name == i.id && now() - i.deleted < 60));
        let id = r.ids[0].clone();
        assert_eq!(restore(&root, std::slice::from_ref(&id), &go()).ids, [format!("/{id}")]);
        assert_eq!(fs::read(path.join(id)).unwrap(), b"hello");

        // The other one expires like any item, by the time in its id.
        assert_eq!(expire(&root, 30).done, 0);
        let old = "1000-1-1";
        let place = |dir: &str, name: &str| path.join(DIR).join(dir).join(name);
        fs::rename(place("files", &r.ids[1]), place("files", old)).unwrap();
        fs::rename(place("info", &format!("{}.json", r.ids[1])), place("info", "1000-1-1.json")).unwrap();
        assert_eq!(expire(&root, 30).done, 1);
        assert_eq!(count(&root), 0);
    }

    #[test]
    fn many_items_are_trashed_in_batches() {
        let (_t, path, root) = setup();
        let mut paths: Vec<String> = (0..BATCH * 2 + 5).map(|n| format!("/docs/{n}")).collect();
        for p in &paths {
            fs::write(path.join(&p[1..]), p).unwrap();
        }
        paths.insert(BATCH, "/docs/none".into());
        let r = trash(&root, &paths, &go());
        assert_eq!((r.done as usize, r.ids.len(), r.errors.len()), (paths.len() - 1, paths.len() - 1, 1));
        assert_eq!(count(&root) as usize, paths.len() - 1, "no record is left of the one that failed");
        assert_eq!(restore(&root, &r.ids, &go()).ids.len(), paths.len() - 1);
        assert_eq!(fs::read(path.join("docs/7")).unwrap(), b"/docs/7");
    }

    #[test]
    fn emptying_can_be_cancelled() {
        let (_t, _path, root) = setup();
        trash(&root, &["/docs/a.txt".into()], &go());
        let task = go();
        task.stop();
        let r = empty(&root, &task);
        assert!(r.cancelled && r.done == 0 && r.errors.is_empty(), "{r:?}");
        assert_eq!(list(&root).unwrap().len(), 1);
    }

    #[test]
    fn a_partly_deleted_folder_is_not_taken_for_a_whole_one() {
        let (_t, path, root) = setup();
        let r = trash(&root, &["/docs".into()], &go());
        let id = r.ids[0].clone();
        let (files, info) = dirs(&root, false).unwrap().unwrap();
        let item = || list(&root).unwrap().remove(0);

        // Stopped before anything was deleted: still whole.
        let stopped = go();
        stopped.stop();
        assert!(purge_one(&files, &info, &id, &stopped).is_err());
        assert!(!item().partial);

        // Cut off halfway.
        assert!(mark_partial(&info, &id).unwrap() && !mark_partial(&info, &id).unwrap());
        fs::remove_file(path.join(DIR).join("files").join(&id).join("a.txt")).unwrap();
        assert!(item().partial && item().entry.path == "/docs" && count(&root) == 1);
        let r = restore(&root, std::slice::from_ref(&id), &go());
        assert_eq!((r.done, r.errors.len()), (0, 1));
        assert!(!path.join("docs").exists());
        // Stopping again doesn't make it whole.
        assert!(purge_one(&files, &info, &id, &stopped).is_err());
        assert!(item().partial);
        // It isn't a leftover, but can be deleted.
        let mut report = OpReport::default();
        remove_leftovers(&files, &info, &mut report, &go());
        assert_eq!(count(&root), 1);
        assert_eq!(purge(&root, &[id], &go()).done, 1);
        assert!(files.entries().unwrap().is_empty() && info.entries().unwrap().is_empty());
    }

    #[test]
    fn moving_to_the_trash_and_back_can_be_cancelled() {
        let (_t, path, root) = setup();
        let stopped = go();
        stopped.stop();
        let r = trash(&root, &["/docs/a.txt".into()], &stopped);
        assert_eq!(r, OpReport { cancelled: true, ..Default::default() });
        assert!(path.join("docs/a.txt").exists());
        assert_eq!(count(&root), 0, "no record is left");
        let r = trash(&root, &["/docs/a.txt".into()], &go());
        assert!(restore(&root, &r.ids, &stopped).cancelled);
        assert_eq!(count(&root), 1);
    }
}
