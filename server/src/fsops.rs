//! Synchronous filesystem operations, confined to the storage root.
//!
//! Every function takes the `Root` and *virtual* paths (see
//! `narwhal_shared`). They are run on Tokio's blocking pool by the handlers.
//! All access goes through `confined`, so no path leads outside the root,
//! even when folders are swapped for symlinks while a request runs.

use crate::confined::{self, Dir, Found, Meta, Root};
use crate::error::{ApiError, ApiResult};
use crate::jobs::Task;
use narwhal_shared::{
    raw_byte, raw_char, shown, vjoin, vname, CreateReq, DiskInfo, Entry, EntryKind, Listing, OpReport, Place,
    RenameReq, SearchReport, SizeReport, TransferOp, MAX_CHILDREN,
};
use rustix::fs::FileType;
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Hard cap on entries visited by a recursive search or size walk.
const WALK_LIMIT: usize = 500_000;

/// Longest name of a file or folder, in bytes.
const NAME_MAX: usize = 255;

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Split a virtual path into validated components. Rejects `..`.
pub(crate) fn components(virt: &str) -> ApiResult<Vec<String>> {
    let mut out = Vec::new();
    for c in Path::new(virt).components() {
        match c {
            // The Trash folder is only reachable through the Trash API.
            Component::Normal(s) if out.is_empty() && s == crate::trash::DIR => {
                return Err(ApiError::not_found("No such file or folder"))
            }
            Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(ApiError::forbidden("Path may not contain '..'"))
            }
        }
    }
    Ok(out)
}

/// A name on disk as it appears in virtual paths. Bytes that are not valid
/// UTF-8 become `raw_char`s, and so do the bytes of a name that contains such
/// characters itself: every name has its own text, which `decode_name` undoes.
pub fn encode_name(name: &OsStr) -> String {
    let mut out = String::with_capacity(name.len());
    for chunk in name.as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            if raw_byte(c).is_some() {
                out.extend(c.encode_utf8(&mut [0; 4]).bytes().map(raw_char));
            } else {
                out.push(c);
            }
        }
        out.extend(chunk.invalid().iter().copied().map(raw_char));
    }
    out
}

/// The name on disk that a component of a virtual path stands for. What it
/// decodes is never ASCII, so checks for `/` and `..` hold before and after.
pub fn decode_name(name: &str) -> OsString {
    let mut out = Vec::with_capacity(name.len());
    for c in name.chars() {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    OsString::from_vec(out)
}

/// The names on disk along a virtual path.
pub(crate) fn names(virt: &str) -> ApiResult<Vec<OsString>> {
    Ok(components(virt)?.iter().map(|n| decode_name(n)).collect())
}

/// Normalize a virtual path: `a//b/./c/` -> `/a/b/c`.
pub fn normalize_virtual(virt: &str) -> ApiResult<String> {
    Ok(format!("/{}", components(virt)?.join("/")))
}

/// The folder `virt` leads to. Symlinks are followed while they stay
/// inside the root.
pub fn open_dir(root: &Root, virt: &str) -> ApiResult<Dir> {
    Ok(root.open_dir(&names(virt)?)?)
}

/// The folder that holds `virt`, and its name there: for working on the
/// entry itself, which is never followed if it is a symlink. None for the
/// root. The Trash is refused here too: a symlink on the way can lead back to
/// the root, where `names` doesn't see it.
pub fn locate(root: &Root, virt: &str) -> ApiResult<Option<(Dir, OsString)>> {
    let mut names = names(virt)?;
    let Some(name) = names.pop() else { return Ok(None) };
    let dir = root.open_dir(&names)?;
    if root.hides(&dir, &name) {
        return Err(ApiError::not_found("No such file or folder"));
    }
    Ok(Some((dir, name)))
}

/// The file `virt` leads to, opened only to name it, with its metadata.
pub fn open_file(root: &Root, virt: &str) -> ApiResult<(OwnedFd, Meta)> {
    let not_a_file = || ApiError::bad_request("Only files can be downloaded");
    match root.find(&names(virt)?)? {
        Found::Dir(_) => Err(not_a_file()),
        Found::Other(fd) => {
            let meta = confined::fstat(&fd)?;
            if meta.is_file() {
                Ok((fd, meta))
            } else {
                Err(not_a_file())
            }
        }
    }
}

/// Name for error messages ("/" for the root).
pub(crate) fn label(vp: &str) -> String {
    match vname(vp) {
        "" => "/".into(),
        n => shown(n),
    }
}

/// Validate a single file or folder name supplied by the client.
pub fn sanitize_name(raw: &str) -> ApiResult<String> {
    // Browsers may send a full path for uploads on some platforms; keep the basename.
    check_name(raw.rsplit(['/', '\\']).next().unwrap_or(""))
}

pub(crate) fn check_name(raw: &str) -> ApiResult<String> {
    let name = raw.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains(['\0', '/', '\\']) {
        return Err(ApiError::bad_request("Invalid name"));
    }
    if name == crate::trash::DIR {
        return Err(ApiError::bad_request("That name is reserved for the Trash"));
    }
    if is_temp(name) {
        return Err(ApiError::bad_request("That name is reserved for unfinished uploads"));
    }
    if name.len() > NAME_MAX {
        return Err(ApiError::bad_request("Name is too long"));
    }
    Ok(name.to_string())
}

/// Split the relative path of an uploaded file (`photos/2024/a.jpg`, sent
/// for folder uploads) into its folders and its file name. Every component
/// is validated, so `..` and the like are refused.
pub fn split_upload_path(rel: &str) -> ApiResult<(Vec<String>, String)> {
    let mut parts = rel.split('/').filter(|p| !p.is_empty()).map(check_name).collect::<ApiResult<Vec<_>>>()?;
    let name = parts.pop().ok_or_else(|| ApiError::bad_request("Invalid name"))?;
    Ok((parts, name))
}

/// Open the folder `vbase`, create the folders `dirs` below it as needed,
/// and return the deepest one. Existing folders are reused, including
/// symlinks to folders inside the root.
pub fn make_dirs(root: &Root, vbase: &str, dirs: &[OsString]) -> ApiResult<Dir> {
    let mut names = names(vbase)?;
    let mut dir = root.open_dir(&names)?;
    for d in dirs {
        names.push(d.clone());
        let name = d.as_os_str();
        if root.hides(&dir, name) {
            return Err(ApiError::not_found("No such file or folder"));
        }
        dir = match dir.mkdir(name, 0o777) {
            Ok(()) => {
                dir.sync()?;
                dir.open_dir(name)?
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match dir.open_dir(name) {
                Ok(sub) => sub,
                // A symlink (followed, inside the root only) or a file.
                Err(_) => match root.open_dir(&names) {
                    Ok(sub) => sub,
                    Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
                        return Err(ApiError::conflict(format!("'{}' already exists and is not a folder", d.display())))
                    }
                    Err(e) => return Err(e.into()),
                },
            },
            Err(e) => return Err(e.into()),
        };
    }
    Ok(dir)
}

/// The folder an upload to `dirs` below `vbase` goes to, or as much of the
/// way there as exists already.
pub fn nearest_dir(root: &Root, vbase: &str, dirs: &[OsString]) -> ApiResult<Dir> {
    let mut names = names(vbase)?;
    let mut dir = root.open_dir(&names)?;
    for d in dirs {
        names.push(d.clone());
        match root.open_dir(&names) {
            Ok(sub) => dir = sub,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dir)
}

/// `name`, then `stem (1).ext`, `stem (2).ext`, ... (endless). The stem is
/// shortened where the name would get too long.
fn name_candidates(name: &OsStr) -> impl Iterator<Item = OsString> + '_ {
    let bytes = name.as_bytes();
    let (stem, ext) = match bytes.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 => bytes.split_at(i),
        _ => (bytes, &b""[..]),
    };
    std::iter::once(name.to_owned()).chain((1u64..).map(move |n| {
        let suffix = format!(" ({n})");
        // An "extension" that leaves no room for a stem isn't one.
        let (stem, ext) = if suffix.len() + ext.len() + 4 > NAME_MAX { (bytes, &b""[..]) } else { (stem, ext) };
        let mut v = shorten(stem, NAME_MAX - suffix.len() - ext.len()).to_vec();
        v.extend_from_slice(suffix.as_bytes());
        v.extend_from_slice(ext);
        OsString::from_vec(v)
    }))
}

/// At most `max` bytes of a name, without cutting a UTF-8 character in two.
fn shorten(name: &[u8], max: usize) -> &[u8] {
    if name.len() <= max {
        return name;
    }
    let continues = |i: usize| name[i] & 0xC0 == 0x80;
    // A character has at most three more bytes. (In names that aren't UTF-8,
    // anything goes.)
    let cut = (max.saturating_sub(3)..=max).rev().find(|&i| !continues(i)).unwrap_or(max);
    &name[..cut]
}

/// `name` if it is free in `dir`, otherwise `stem (1).ext`, `stem (2).ext`, ...
pub fn unique_name(dir: &Dir, name: &OsStr) -> OsString {
    name_candidates(name).find(|n| dir.lstat(n).is_err()).expect("infinite iterator")
}

/// Lower-case hex SHA-256 of a digest's bytes.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn file_sha256(mut file: File) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    // sha2 0.11 hashers no longer implement io::Write, so no io::copy.
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(hex(&hasher.finalize()))
}

/// A file in `dir` called `name` or `name (n)` with exactly this content.
/// When a retried upload's first attempt did arrive (only the answer was
/// lost), this finds it, so the retry doesn't create a duplicate. Stops at
/// the first free name, as an earlier attempt can't be beyond it.
pub fn find_identical(dir: &Dir, name: &OsStr, size: u64, sha256: &str) -> Option<OsString> {
    for candidate in name_candidates(name).take(1000) {
        let meta = dir.lstat(&candidate).ok()?;
        if meta.is_file() && meta.len == size && file_sha256(dir.open_file(&candidate).ok()?).ok()? == sha256 {
            return Some(candidate);
        }
    }
    None
}

/// Move `name` from `from` into `to` as `to_name`, or `to_name (1)`… if
/// taken. Never overwrites. Returns the name it got.
pub fn rename_unique(from: &Dir, name: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<OsString> {
    for _ in 0..100 {
        let target = unique_name(to, to_name);
        match from.rename_noreplace(name, to, &target) {
            Ok(()) => return Ok(target),
            // Someone took the name in the meantime: pick the next one.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "Could not find a free name"))
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

const TEMP_PREFIX: &str = ".narwhal-upload-";

/// An unfinished upload or copy (a file, or a folder being copied). Hidden
/// from listings and searches, and removed when old, so nothing else may get
/// such a name (see `new_temp`).
fn is_temp(name: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix(TEMP_PREFIX)
        .and_then(|n| n.strip_suffix(".part"))
        .and_then(|n| n.split_once('-'))
        .is_some_and(|(pid, seq)| number(pid) && number(seq))
}

/// Temp entries of uploads and copies that were cut off by a server restart
/// are left behind (live ones are modified all the time). Remove them once
/// they are a day old, whenever their folder is listed.
fn remove_if_stale(dir: &Dir, name: &OsStr) {
    if dir.lstat(name).is_ok_and(|m| now() - m.modified > 86_400) {
        let _ = dir.remove(name);
    }
}

/// Create a fresh hidden temp file in `dir` for an upload and return it with
/// its name.
pub fn create_temp(dir: &Dir) -> io::Result<(File, OsString)> {
    new_temp(|name| dir.create_file(name, 0o666))
}

/// Have `create` make an entry under a fresh temp name, and return what it
/// gives with that name. `create` must fail if the name is taken, even by a
/// planted symlink, so the data can never be written somewhere else.
fn new_temp<T>(create: impl Fn(&OsStr) -> io::Result<T>) -> io::Result<(T, OsString)> {
    for _ in 0..100 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = OsString::from(format!("{TEMP_PREFIX}{}-{seq}.part", std::process::id()));
        match create(&name) {
            Ok(made) => return Ok((made, name)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "Could not create a temporary file"))
}

/// Counts what is in folders, for one answer to a client. Each folder takes
/// a few round trips on network storage, so a listing of many of them stops
/// counting after a while instead of taking forever.
pub struct Counter {
    until: Instant,
}

impl Counter {
    pub fn new() -> Self {
        Counter { until: Instant::now() + Duration::from_millis(500) }
    }

    /// Number of entries of the folder `open` gives, up to `MAX_CHILDREN`.
    fn count(&self, open: impl FnOnce() -> Option<Dir>) -> Option<u32> {
        if Instant::now() >= self.until {
            return None;
        }
        open()?.count_entries(MAX_CHILDREN as usize).ok().map(|n| n as u32)
    }
}

/// Build an `Entry` for `name` in `dir` (whose virtual path is `vpath`).
/// A symlink is described by its target, looked up from the root, so only
/// targets inside the root are described at all. Returns None if the entry
/// vanished meanwhile.
pub fn entry_for(root: &Root, dir: &Dir, name: &OsStr, vpath: String, counter: &Counter) -> Option<Entry> {
    let lmeta = dir.lstat(name).ok()?;
    let target = if lmeta.is_symlink() {
        // Broken, or leading out of the root: not described.
        names(&vpath).ok().and_then(|names| match root.find(&names).ok()? {
            Found::Dir(d) => Some((d.stat().ok()?, counter.count(|| Some(d)))),
            Found::Other(fd) => Some((confined::fstat(&fd).ok()?, None)),
        })
    } else if lmeta.is_dir() {
        Some((lmeta, counter.count(|| dir.open_dir(name).ok())))
    } else {
        Some((lmeta, None))
    };
    Some(describe(vpath, lmeta.is_symlink(), target))
}

/// An `Entry` for `name` itself, never following a symlink (for the Trash,
/// where a link's target means nothing). `vpath` is where it used to be.
pub fn entry_nofollow(dir: &Dir, name: &OsStr, vpath: String, counter: &Counter) -> Option<Entry> {
    let meta = dir.lstat(name).ok()?;
    let children = if meta.is_dir() { counter.count(|| dir.open_dir(name).ok()) } else { None };
    let mut e = describe(vpath, meta.is_symlink(), Some((meta, children)));
    if e.symlink {
        // Its target is relative to where it was; described as a link only.
        (e.kind, e.size) = (EntryKind::Other, 0);
    }
    Some(e)
}

fn describe(vpath: String, symlink: bool, target: Option<(Meta, Option<u32>)>) -> Entry {
    let (kind, size, modified, mode, children) = match target {
        Some((m, children)) => {
            let kind = if m.is_dir() {
                EntryKind::Dir
            } else if m.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            (kind, if m.is_file() { m.len } else { 0 }, Some(m.modified), Some(m.mode), children)
        }
        None => (EntryKind::Other, 0, None, None, None),
    };
    let name = shown(vname(&vpath));
    Entry { hidden: name.starts_with('.'), name, path: vpath, kind, size, children, modified, symlink, mode }
}

/// What is in a folder. With `clean_up`, leftovers of uploads and copies
/// that were cut off are removed on the way (never in read-only mode).
pub fn list_dir(root: &Root, virt: &str, clean_up: bool) -> ApiResult<Listing> {
    let dir = open_dir(root, virt)?;
    let vdir = normalize_virtual(virt)?;
    let in_root = root.is_root(&dir);
    let counter = Counter::new();
    let mut entries = Vec::new();
    for (name, _) in dir.entries()? {
        let encoded = encode_name(&name);
        if in_root && encoded == crate::trash::DIR {
            continue;
        }
        if is_temp(&encoded) {
            if clean_up {
                remove_if_stale(&dir, &name);
            }
            continue;
        }
        if let Some(e) = entry_for(root, &dir, &name, vjoin(&vdir, &encoded), &counter) {
            entries.push(e);
        }
    }
    Ok(Listing { path: vdir, entries })
}

pub fn create_dir(root: &Root, req: &CreateReq) -> ApiResult<String> {
    let dir = open_dir(root, &req.path)?;
    let name = sanitize_name(&req.name)?;
    dir.mkdir(OsStr::new(&name), 0o777)?;
    Ok(vjoin(&normalize_virtual(&req.path)?, &encode_name(OsStr::new(&name))))
}

pub fn create_file(root: &Root, req: &CreateReq) -> ApiResult<String> {
    let dir = open_dir(root, &req.path)?;
    let name = sanitize_name(&req.name)?;
    dir.create_file(OsStr::new(&name), 0o666)?;
    Ok(vjoin(&normalize_virtual(&req.path)?, &encode_name(OsStr::new(&name))))
}

pub fn rename(root: &Root, req: &RenameReq) -> ApiResult<String> {
    let Some((dir, old)) = locate(root, &req.path)? else {
        return Err(ApiError::forbidden("The root folder cannot be renamed"));
    };
    let src_meta = dir.lstat(&old)?;
    if req.new_name.contains(['/', '\\']) {
        return Err(ApiError::bad_request("Name may not contain slashes"));
    }
    let name = sanitize_name(&req.new_name)?;
    let new = OsStr::new(&name);
    if new == old {
        return normalize_virtual(&req.path);
    }
    let exists = || ApiError::conflict(format!("\"{name}\" already exists"));
    match dir.lstat(new) {
        // Same file under another spelling: a case-only rename on a
        // case-insensitive filesystem. Not two hard links to one file, which
        // `rename` would leave as they are.
        Ok(t) if t.same_file(&src_meta) && !both_listed(&dir, &old, new)? => dir.rename(&old, &dir, new)?,
        Ok(_) => return Err(exists()),
        Err(_) => dir.rename_noreplace(&old, &dir, new).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                exists()
            } else {
                e.into()
            }
        })?,
    }
    let vparent = narwhal_shared::vparent(&normalize_virtual(&req.path)?);
    Ok(vjoin(&vparent, &encode_name(new)))
}

/// Whether the folder has an entry for each of the two names.
fn both_listed(dir: &Dir, a: &OsStr, b: &OsStr) -> io::Result<bool> {
    let entries = dir.entries()?;
    let listed = |name: &OsStr| entries.iter().any(|(n, _)| n == name);
    Ok(listed(a) && listed(b))
}

/// Do `one` for each of `items`, until `task` is cancelled. Errors are
/// reported with what `name` makes of the item.
pub(crate) fn for_each(
    items: &[String],
    task: &Task,
    name: impl Fn(&str) -> String,
    one: impl Fn(&str) -> ApiResult<()>,
) -> OpReport {
    let mut report = OpReport::default();
    for item in items {
        match task.check().map_err(ApiError::from).and_then(|()| one(item)) {
            Ok(()) => {
                report.done += 1;
                task.item_done();
            }
            Err(_) if task.stopped() => {
                report.cancelled = true;
                break;
            }
            Err(e) => report.errors.push(format!("{}: {}", name(item), e.message)),
        }
    }
    report
}

/// Delete `name` in `dir`, unless `task` is cancelled: then what is deleted
/// by then is gone.
pub(crate) fn remove(dir: &Dir, name: &OsStr, task: &Task) -> io::Result<()> {
    dir.remove_while(name, &|| task.check(), &|| task.entry_done())
}

pub fn delete(root: &Root, paths: &[String], task: &Task) -> OpReport {
    for_each(paths, task, label, |vp| match locate(root, vp)? {
        None => Err(ApiError::forbidden("The root folder cannot be deleted")),
        Some((dir, name)) => Ok(remove(&dir, &name, task)?),
    })
}

/// Copy `name` in `from` (a file, symlink or folder tree) to `to_name` in
/// `to`, or to `to_name (1)`... if taken. Symlinks are copied as links.
/// Returns the name it got.
///
/// The copy is made under a hidden temp name and renamed once it is
/// complete, so a copy that fails, is cancelled, or is cut off with the
/// server, never looks like a finished one.
pub fn copy(from: &Dir, name: &OsStr, to: &Dir, to_name: &OsStr, task: &Task) -> io::Result<OsString> {
    copy_as(from, name, to, to_name, OnDisk::Later, task)
}

/// When a copy has to be on disk.
#[derive(Clone, Copy, PartialEq)]
enum OnDisk {
    /// Whenever the system gets to it: the source is still there.
    Later,
    /// Before `copy_as` returns, as the source is deleted next.
    Now,
}

fn copy_as(from: &Dir, name: &OsStr, to: &Dir, to_name: &OsStr, sync: OnDisk, task: &Task) -> io::Result<OsString> {
    let meta = from.lstat(name)?;
    let (filled, tmp) = match meta.kind {
        // New folders stay private until they get the source's mode.
        FileType::Directory => {
            let ((), tmp) = new_temp(|tmp| to.mkdir(tmp, 0o700))?;
            (copy_tree(from.open_dir(name), &meta, to, &tmp, sync, task), tmp)
        }
        _ => {
            let (filled, tmp) = new_temp(|tmp| match copy_entry(from, name, &meta, to, tmp, sync, task) {
                // Not created: try another name, or give up.
                Err(CopyError::Create(e)) => Err(e),
                Err(CopyError::Fill(e)) => Ok(Err(e)),
                Ok(()) => Ok(Ok(())),
            })?;
            (filled, tmp)
        }
    };
    let res = filled.and_then(|()| rename_unique(to, &tmp, to, to_name));
    match &res {
        // Only now: an old temp entry would be taken for a leftover.
        Ok(got) => keep_modified(to, got, &meta),
        Err(_) => {
            let _ = to.remove(&tmp);
        }
    }
    if sync == OnDisk::Now && res.is_ok() {
        to.sync()?; // The new name.
    }
    res
}

/// Give a copy the source's modification time. A copy without it is still a
/// good copy, so filesystems that refuse don't matter.
fn keep_modified(dir: &Dir, name: &OsStr, source: &Meta) {
    let _ = dir.set_modified(name, source);
}

enum CopyError {
    /// Nothing was created.
    Create(io::Error),
    /// The new entry is incomplete.
    Fill(io::Error),
}

impl From<CopyError> for io::Error {
    fn from(e: CopyError) -> Self {
        match e {
            CopyError::Create(e) | CopyError::Fill(e) => e,
        }
    }
}

/// Bytes copied before looking whether to go on.
const COPY_STEP: u64 = 64 << 20;

/// Copy one entry that is not a folder to `to_name`, which must not exist.
fn copy_entry(
    from: &Dir,
    name: &OsStr,
    meta: &Meta,
    to: &Dir,
    to_name: &OsStr,
    sync: OnDisk,
    task: &Task,
) -> Result<(), CopyError> {
    use CopyError::{Create, Fill};
    match meta.kind {
        FileType::Symlink => {
            let target = from.read_link(name).map_err(Create)?;
            to.symlink(&target, to_name).map_err(Create)?;
        }
        FileType::RegularFile => {
            let src = from.open_file(name).map_err(Create)?;
            let mut dst = to.create_file(to_name, 0o600).map_err(Create)?;
            loop {
                task.check().map_err(Fill)?;
                let copied = io::copy(&mut (&src).take(COPY_STEP), &mut dst).map_err(Fill)?;
                task.copied(copied);
                if copied < COPY_STEP {
                    break;
                }
            }
            // The source's permissions, but never setuid/setgid on a copy.
            dst.set_permissions(Permissions::from_mode(meta.mode & 0o777)).map_err(Fill)?;
            if sync == OnDisk::Now {
                dst.sync_all().map_err(Fill)?;
            }
        }
        // FIFOs, sockets and devices: opening a FIFO would block forever.
        _ => {
            return Err(Create(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("\"{}\" is a special file and cannot be copied", name.display()),
            )))
        }
    }
    task.entry_done();
    Ok(())
}

/// Owner can still add to and enter the folder with this mode, so it can
/// be applied before the folder is filled.
fn fillable(mode: u32) -> bool {
    mode & 0o300 == 0o300
}

/// Fill the new folder `tmp` in `to` with a copy of what is in `src`, whose
/// metadata is `meta`. Depth first and without recursion, keeping one source
/// and one target folder per level open.
fn copy_tree(src: io::Result<Dir>, meta: &Meta, to: &Dir, tmp: &OsStr, sync: OnDisk, task: &Task) -> io::Result<()> {
    struct Level {
        src: Dir,
        dst: Dir,
        meta: Meta,
        /// Below the top folder, for folders whose mode is applied last.
        path: Vec<OsString>,
        todo: Vec<OsString>,
    }
    let level = |src: Dir, dst: Dir, meta: Meta, path: Vec<OsString>| -> io::Result<Level> {
        let todo = src.entries()?.into_iter().map(|(n, _)| n).collect();
        Ok(Level { src, dst, meta, path, todo })
    };
    let mut levels = vec![level(src?, to.open_dir(tmp)?, *meta, Vec::new())?];
    // Modes that would keep the owner out (e.g. read-only folders) are
    // applied once everything is copied, deepest first.
    let mut restrictive: Vec<(Vec<OsString>, u32)> = Vec::new();
    let mut touched = Instant::now();
    while let Some(top) = levels.last_mut() {
        task.check()?;
        // Changes further down don't show on the temp folder itself: keep a
        // copy that takes days from being taken for a leftover.
        if touched.elapsed() > Duration::from_secs(3600) {
            to.touch(tmp)?;
            touched = Instant::now();
        }
        let Some(child) = top.todo.pop() else {
            let done = levels.pop().expect("a level is open");
            // Nothing is added to it any more, so its time stays.
            if let (Some(parent), Some(name)) = (levels.last(), done.path.last()) {
                keep_modified(&parent.dst, name, &done.meta);
            }
            // Before its mode is set, which may not allow it any more.
            if sync == OnDisk::Now {
                done.dst.sync()?;
            }
            if fillable(done.meta.mode) {
                done.dst.set_mode(done.meta.mode)?;
            } else {
                restrictive.push((done.path, done.meta.mode));
            }
            continue;
        };
        let m = match top.src.lstat(&child) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // deleted meanwhile
            Err(e) => return Err(e),
        };
        if !m.is_dir() {
            copy_entry(&top.src, &child, &m, &top.dst, &child, sync, task)?;
            keep_modified(&top.dst, &child, &m);
            continue;
        }
        top.dst.mkdir(&child, 0o700)?;
        let (src, dst) = (top.src.open_dir(&child)?, top.dst.open_dir(&child)?);
        let mut path = top.path.clone();
        path.push(child);
        let next = level(src, dst, m, path)?;
        levels.push(next);
    }
    for (path, mode) in restrictive {
        let mut dir = to.open_dir(tmp)?;
        for name in &path {
            dir = dir.open_dir(name)?;
        }
        dir.set_mode(mode)?;
    }
    Ok(())
}

/// Move `name` to another filesystem (e.g. a second volume): copy, then
/// delete. The copy is on disk before the source goes, so a power cut can't
/// take both. Once the copy is made, it can't be cancelled any more: that
/// would leave a part of the source.
fn move_across(from: &Dir, name: &OsStr, to: &Dir, task: &Task) -> io::Result<()> {
    copy_as(from, name, to, name, OnDisk::Now, task)?;
    from.remove(name)
}

fn transfer_one(root: &Root, vp: &str, dest: &Dir, op: TransferOp, task: &Task) -> ApiResult<()> {
    let Some((src_dir, name)) = locate(root, vp)? else {
        return Err(ApiError::forbidden("The root folder cannot be moved"));
    };
    src_dir.lstat(&name)?;
    // Compare real locations, so a symlinked destination cannot point back
    // into the source. The source itself is not followed: a symlink is
    // copied or moved as a link.
    let src_real = src_dir.real_path()?.join(&name);
    if dest.real_path()?.starts_with(&src_real) {
        return Err(ApiError::bad_request("A folder cannot be copied or moved into itself"));
    }
    if op == TransferOp::Move && src_dir.stat()?.same_file(&dest.stat()?) {
        return Ok(()); // Moving onto itself: nothing to do.
    }
    if name == crate::trash::DIR && root.is_root(dest) {
        return Err(ApiError::bad_request("That name is reserved for the Trash"));
    }
    if is_temp(&encode_name(&name)) {
        return Err(ApiError::bad_request("It is an unfinished upload or copy"));
    }
    match op {
        TransferOp::Copy => {
            copy(&src_dir, &name, dest, &name, task)?;
        }
        TransferOp::Move => match rename_unique(&src_dir, &name, dest, &name) {
            Ok(_) => {}
            Err(e) if confined::errno(&e) == Some(Errno::XDEV) => move_across(&src_dir, &name, dest, task)?,
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}

/// The folder to copy or move things to.
pub fn open_dest(root: &Root, virt: &str) -> ApiResult<Dir> {
    root.open_dir(&names(virt)?).map_err(|e| match e.kind() {
        io::ErrorKind::NotADirectory => ApiError::bad_request("Destination is not a folder"),
        _ => e.into(),
    })
}

pub fn transfer(root: &Root, paths: &[String], dest: &Dir, op: TransferOp, task: &Task) -> OpReport {
    for_each(paths, task, label, |vp| transfer_one(root, vp, dest, op, task))
}

/// Folders still to walk: (parent, name, virtual path). Each is opened when
/// its turn comes, so only the parents of pending folders stay open.
type Todo = Vec<(Rc<Dir>, OsString, String)>;

/// Case-insensitive recursive name search below `virt`, for up to `limit`
/// results. Does not follow symlinked folders (avoids loops). Stops early,
/// with what it has, once `stop` is set.
pub fn search(root: &Root, virt: &str, query: &str, limit: usize, stop: &AtomicBool) -> ApiResult<SearchReport> {
    search_up_to(root, virt, query, limit, WALK_LIMIT, stop)
}

/// `search`, visiting at most `max_visits` entries.
fn search_up_to(
    root: &Root,
    virt: &str,
    query: &str,
    limit: usize,
    max_visits: usize,
    stop: &AtomicBool,
) -> ApiResult<SearchReport> {
    let mut report = SearchReport::default();
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(report);
    }
    let start = open_dir(root, virt)?;
    let mut next = Some((Rc::new(start), normalize_virtual(virt)?));
    let mut todo: Todo = Vec::new();
    let mut visited = 0usize;
    let counter = Counter::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            report.partial = true;
            return Ok(report);
        }
        let (dir, vdir) = match next.take() {
            Some(start) => start,
            None => match todo.pop() {
                Some((parent, name, vpath)) => match parent.open_dir(&name) {
                    Ok(d) => (Rc::new(d), vpath),
                    Err(_) => continue,
                },
                None => break,
            },
        };
        let in_root = root.is_root(&dir);
        let Ok(entries) = dir.entries() else { continue };
        for (name, kind) in entries {
            visited += 1;
            if visited > max_visits || stop.load(Ordering::Relaxed) {
                report.partial = true;
                return Ok(report);
            }
            let encoded = encode_name(&name);
            if (in_root && encoded == crate::trash::DIR) || is_temp(&encoded) {
                continue;
            }
            let vpath = vjoin(&vdir, &encoded);
            if shown(&encoded).to_lowercase().contains(&needle) {
                if let Some(e) = entry_for(root, &dir, &name, vpath.clone(), &counter) {
                    if report.entries.len() >= limit {
                        report.partial = true; // One more than fits.
                        return Ok(report);
                    }
                    report.entries.push(e);
                }
            }
            if kind == FileType::Directory {
                todo.push((dir.clone(), name, vpath));
            }
        }
    }
    Ok(report)
}

/// Total size of a file or folder tree (symlinks are not followed). Stops
/// early, with a partial report, once `stop` is set.
pub fn size_of(root: &Root, virt: &str, stop: &AtomicBool) -> ApiResult<SizeReport> {
    size_up_to(root, virt, WALK_LIMIT, stop)
}

/// `size_of`, visiting at most `limit` entries.
fn size_up_to(root: &Root, virt: &str, limit: usize, stop: &AtomicBool) -> ApiResult<SizeReport> {
    let mut report = SizeReport::default();
    let start = match locate(root, virt)? {
        None => root.dir().try_clone()?,
        Some((dir, name)) => {
            let meta = dir.lstat(&name)?;
            if !meta.is_dir() {
                report.bytes = meta.len;
                report.files = 1;
                return Ok(report);
            }
            dir.open_dir(&name)?
        }
    };
    let mut next = Some(Rc::new(start));
    let mut todo: Vec<(Rc<Dir>, OsString)> = Vec::new();
    let mut visited = 0usize;
    loop {
        if stop.load(Ordering::Relaxed) {
            report.partial = true;
            return Ok(report);
        }
        let dir = match next.take() {
            Some(start) => start,
            None => match todo.pop() {
                Some((parent, name)) => match parent.open_dir(&name) {
                    Ok(d) => Rc::new(d),
                    Err(_) => continue,
                },
                None => break,
            },
        };
        let in_root = root.is_root(&dir);
        let Ok(entries) = dir.entries() else { continue };
        for (name, kind) in entries {
            visited += 1;
            if visited > limit || stop.load(Ordering::Relaxed) {
                report.partial = true;
                return Ok(report);
            }
            if in_root && name == crate::trash::DIR {
                continue;
            }
            if kind == FileType::Directory {
                report.dirs += 1;
                todo.push((dir.clone(), name));
            } else if let Ok(m) = dir.lstat(&name) {
                report.files += 1;
                report.bytes += m.len;
            }
        }
    }
    Ok(report)
}

/// Space on the volume `dir` is on.
pub fn disk_info(dir: &Dir) -> Option<DiskInfo> {
    let s = rustix::fs::fstatvfs(dir).ok()?;
    Some(DiskInfo { total: s.f_blocks.saturating_mul(s.f_frsize), available: s.f_bavail.saturating_mul(s.f_frsize) })
}

/// Sidebar places: configured ones if any, otherwise the root plus its
/// top-level (non-hidden) folders.
pub fn places(root: &Root, root_name: &str, configured: &[Place]) -> Vec<Place> {
    let mut out = vec![Place { name: root_name.to_string(), path: "/".into() }];
    if !configured.is_empty() {
        out.extend(configured.iter().filter(|p| open_dir(root, &p.path).is_ok()).cloned());
        return out;
    }
    let mut dirs: Vec<String> = root
        .dir()
        .entries()
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, kind)| match kind {
            FileType::Directory => true,
            FileType::Symlink => root.open_dir(&[name]).is_ok(),
            _ => false,
        })
        .map(|(name, _)| encode_name(&name))
        .filter(|n| !n.starts_with('.') && n != "lost+found")
        .collect();
    dirs.sort_by_key(|d| d.to_lowercase());
    out.extend(dirs.into_iter().take(24).map(|n| Place { path: format!("/{n}"), name: shown(&n) }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use narwhal_shared::TransferReq;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// A walk nobody stops.
    static GO: AtomicBool = AtomicBool::new(false);

    fn setup() -> (tempfile::TempDir, PathBuf, Root) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(path.join("docs/sub")).unwrap();
        fs::write(path.join("docs/a.txt"), b"hello").unwrap();
        fs::write(path.join("docs/sub/b.txt"), b"world!").unwrap();
        let root = Root::open(&path, crate::trash::DIR).unwrap();
        (tmp, path, root)
    }

    /// An operation nobody cancels.
    fn go() -> Task {
        Task::default()
    }

    fn transfer(root: &Root, req: &TransferReq) -> ApiResult<OpReport> {
        Ok(super::transfer(root, &req.paths, &open_dest(root, &req.dest)?, req.op, &go()))
    }

    fn os(s: &str) -> &OsStr {
        OsStr::new(s)
    }

    #[test]
    fn identical_files_are_found_by_content() {
        let (_t, path, root) = setup();
        let dir = open_dir(&root, "/docs").unwrap();
        let hash = file_sha256(fs::File::open(path.join("docs/a.txt")).unwrap()).unwrap();
        assert_eq!(hash, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
        assert_eq!(find_identical(&dir, os("a.txt"), 5, &hash), Some("a.txt".into()));
        // Another file under the name: the copy is found as "a (1).txt".
        fs::write(path.join("docs/a.txt"), b"other").unwrap();
        assert_eq!(find_identical(&dir, os("a.txt"), 5, &hash), None);
        fs::write(path.join("docs/a (1).txt"), b"hello").unwrap();
        assert_eq!(find_identical(&dir, os("a.txt"), 5, &hash), Some("a (1).txt".into()));
        assert_eq!(find_identical(&dir, os("new.txt"), 5, &hash), None);
    }

    #[test]
    fn large_files_hash_like_a_one_shot_digest() {
        use sha2::{Digest, Sha256};
        let t = tempfile::tempdir().unwrap();
        // Several read buffers' worth, and not a whole number of them.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(t.path().join("big"), &data).unwrap();
        let hash = file_sha256(fs::File::open(t.path().join("big")).unwrap()).unwrap();
        assert_eq!(hash, hex(&Sha256::digest(&data)));
    }

    #[test]
    fn upload_temps_are_hidden_and_stale_ones_removed() {
        let (_t, path, root) = setup();
        let (_f, live) = create_temp(&open_dir(&root, "/docs").unwrap()).unwrap();
        let stale = path.join("docs/.narwhal-upload-1-1.part");
        fs::write(&stale, b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        fs::File::options().write(true).open(&stale).unwrap().set_modified(old).unwrap();
        // A folder copy that was cut off.
        let stale_dir = path.join("docs/.narwhal-upload-1-2.part");
        fs::create_dir_all(stale_dir.join("sub")).unwrap();
        fs::File::open(&stale_dir).unwrap().set_modified(old).unwrap();
        // Read-only mode hides them, but removes nothing.
        assert_eq!(list_dir(&root, "/docs", false).unwrap().entries.len(), 2);
        assert!(stale.exists() && stale_dir.exists());
        let names: Vec<_> = list_dir(&root, "/docs", true).unwrap().entries.into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(path.join("docs").join(live).exists());
        assert!(!stale.exists() && !stale_dir.exists());
    }

    #[test]
    fn traversal_is_rejected() {
        let (_t, _path, root) = setup();
        assert!(open_file(&root, "/../etc/passwd").is_err());
        assert!(open_file(&root, "docs/../../x").is_err());
        assert!(open_file(&root, "/docs/a.txt").is_ok());
    }

    #[test]
    fn symlink_escape_is_rejected() {
        let (_t, path, root) = setup();
        symlink("/etc", path.join("evil")).unwrap();
        symlink("../../etc/passwd", path.join("docs/passwd")).unwrap();
        assert!(open_file(&root, "/evil/passwd").is_err());
        assert!(open_file(&root, "/docs/passwd").is_err());
        assert!(list_dir(&root, "/evil", true).is_err());
        assert!(make_dirs(&root, "/evil", &[]).is_err());
    }

    #[test]
    fn listings_do_not_describe_targets_outside_the_root() {
        let (tmp, path, root) = setup();
        let outside = tempfile::tempdir_in(tmp.path().parent().unwrap()).unwrap();
        fs::write(outside.path().join("secret"), b"1234567").unwrap();
        symlink(outside.path().join("secret"), path.join("docs/out")).unwrap();
        symlink("a.txt", path.join("docs/in")).unwrap();
        let l = list_dir(&root, "/docs", true).unwrap();
        let get = |n: &str| l.entries.iter().find(|e| e.name == n).unwrap().clone();
        let (out, inside) = (get("out"), get("in"));
        assert!(out.symlink && out.kind == EntryKind::Other && out.size == 0 && out.modified.is_none());
        assert!(inside.symlink && inside.kind == EntryKind::File && inside.size == 5);
    }

    #[test]
    fn list_and_sizes() {
        let (_t, _path, root) = setup();
        let l = list_dir(&root, "/docs", true).unwrap();
        assert_eq!(l.path, "/docs");
        assert_eq!(l.entries.len(), 2);
        let s = size_of(&root, "/docs", &GO).unwrap();
        assert_eq!(s.bytes, 11);
        assert_eq!(s.files, 2);
        assert_eq!(s.dirs, 1);
        let s = size_of(&root, "/", &GO).unwrap();
        assert_eq!((s.bytes, s.files, s.dirs), (11, 2, 2));
        assert_eq!(size_of(&root, "/docs/a.txt", &GO).unwrap().bytes, 5);
    }

    #[test]
    fn copy_move_rename_delete() {
        let (_t, path, root) = setup();
        let r = transfer(
            &root,
            &TransferReq { paths: vec!["/docs/a.txt".into()], dest: "/docs".into(), op: TransferOp::Copy },
        )
        .unwrap();
        assert_eq!(r.done, 1);
        assert!(path.join("docs/a (1).txt").exists());

        let r = transfer(
            &root,
            &TransferReq { paths: vec!["/docs".into()], dest: "/docs/sub".into(), op: TransferOp::Move },
        )
        .unwrap();
        assert_eq!(r.errors.len(), 1, "moving a folder into itself must fail");

        rename(&root, &RenameReq { path: "/docs/sub".into(), new_name: "renamed".into() }).unwrap();
        assert!(path.join("docs/renamed/b.txt").exists());
        assert!(rename(&root, &RenameReq { path: "/docs/renamed".into(), new_name: "a.txt".into() }).is_err());

        let r = delete(&root, &["/docs/renamed".into(), "/".into()], &go());
        assert_eq!(r.done, 1);
        assert_eq!(r.errors.len(), 1, "root must not be deletable");
        assert!(!path.join("docs/renamed").exists());
    }

    #[test]
    fn search_finds_nested() {
        let (_t, _path, root) = setup();
        let hits = search(&root, "/", "B.TXT", 10, &GO).unwrap().entries;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/docs/sub/b.txt");
    }

    #[test]
    fn case_only_rename_does_not_clobber_another_file() {
        let (_t, path, root) = setup();
        fs::write(path.join("Foo"), b"one").unwrap();
        fs::write(path.join("foo"), b"two").unwrap();
        let r = rename(&root, &RenameReq { path: "/Foo".into(), new_name: "foo".into() });
        assert_eq!(r.unwrap_err().status, axum::http::StatusCode::CONFLICT);
        assert_eq!(fs::read(path.join("Foo")).unwrap(), b"one");
        assert_eq!(fs::read(path.join("foo")).unwrap(), b"two");
    }

    #[test]
    fn case_only_rename_works_when_free() {
        let (_t, path, root) = setup();
        fs::write(path.join("Foo"), b"one").unwrap();
        let p = rename(&root, &RenameReq { path: "/Foo".into(), new_name: "foo".into() }).unwrap();
        assert_eq!(p, "/foo");
        assert_eq!(fs::read(path.join("foo")).unwrap(), b"one");
    }

    #[test]
    fn rename_noreplace_refuses_existing_target() {
        let (_t, path, root) = setup();
        let (docs, sub) = (open_dir(&root, "/docs").unwrap(), open_dir(&root, "/docs/sub").unwrap());
        let err = docs.rename_noreplace(os("a.txt"), &sub, os("b.txt")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(path.join("docs/sub/b.txt")).unwrap(), b"world!");
        assert!(path.join("docs/a.txt").exists());
    }

    #[test]
    fn rename_unique_picks_a_free_name() {
        let (_t, path, root) = setup();
        fs::write(path.join("up.part"), b"new").unwrap();
        let docs = open_dir(&root, "/docs").unwrap();
        let t = rename_unique(root.dir(), os("up.part"), &docs, os("a.txt")).unwrap();
        assert_eq!(t, "a (1).txt");
        assert_eq!(fs::read(path.join("docs/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(path.join("docs/a (1).txt")).unwrap(), b"new");
    }

    #[test]
    fn copy_into_itself_through_symlink_is_rejected() {
        let (_t, path, root) = setup();
        symlink("docs", path.join("link")).unwrap();
        for op in [TransferOp::Copy, TransferOp::Move] {
            let r = transfer(&root, &TransferReq { paths: vec!["/docs".into()], dest: "/link".into(), op }).unwrap();
            assert_eq!((r.done, r.errors.len()), (0, 1), "{op:?} into itself via a link must fail");
        }
        let r = transfer(
            &root,
            &TransferReq { paths: vec!["/docs".into()], dest: "/link/sub".into(), op: TransferOp::Copy },
        )
        .unwrap();
        assert_eq!(r.errors.len(), 1);
        assert!(!path.join("docs/docs").exists());
        assert!(!path.join("docs/sub/docs").exists());
    }

    #[test]
    fn moving_a_symlink_moves_the_link_itself() {
        let (_t, path, root) = setup();
        symlink("docs", path.join("docs/sub/up")).unwrap();
        // The link points at an ancestor, but moving the link (not its target) is fine.
        let r = transfer(
            &root,
            &TransferReq { paths: vec!["/docs/sub/up".into()], dest: "/".into(), op: TransferOp::Move },
        )
        .unwrap();
        assert_eq!(r.done, 1, "{:?}", r.errors);
        assert!(fs::symlink_metadata(path.join("up")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn the_trash_folder_name_cannot_be_moved_into_the_root() {
        let (_t, path, root) = setup();
        fs::create_dir(path.join("docs").join(crate::trash::DIR)).unwrap();
        for op in [TransferOp::Copy, TransferOp::Move] {
            let req = TransferReq { paths: vec![format!("/docs/{}", crate::trash::DIR)], dest: "/".into(), op };
            assert_eq!(transfer(&root, &req).unwrap().errors.len(), 1, "{op:?}");
        }
        assert!(!path.join(crate::trash::DIR).exists());
    }

    #[test]
    fn copy_preserves_tree_links_and_permissions() {
        let (_t, path, root) = setup();
        symlink("a.txt", path.join("docs/ln")).unwrap();
        fs::set_permissions(path.join("docs/a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(path.join("docs/sub"), fs::Permissions::from_mode(0o555)).unwrap();
        copy(root.dir(), os("docs"), root.dir(), os("copy"), &go()).unwrap();
        assert_eq!(fs::read(path.join("copy/sub/b.txt")).unwrap(), b"world!");
        assert_eq!(fs::read_link(path.join("copy/ln")).unwrap(), Path::new("a.txt"));
        let mode = |p: &str| fs::metadata(path.join(p)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("copy/a.txt"), 0o640);
        assert_eq!(mode("copy/sub"), 0o555);
        assert_eq!(mode("copy"), mode("docs"));
        fs::set_permissions(path.join("docs/sub"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(path.join("copy/sub"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn copies_are_never_setuid() {
        let (_t, path, root) = setup();
        fs::set_permissions(path.join("docs/a.txt"), fs::Permissions::from_mode(0o4755)).unwrap();
        let docs = open_dir(&root, "/docs").unwrap();
        copy(&docs, os("a.txt"), &docs, os("c.txt"), &go()).unwrap();
        assert_eq!(fs::metadata(path.join("docs/c.txt")).unwrap().permissions().mode() & 0o7777, 0o755);
    }

    #[test]
    fn copy_handles_deep_trees_without_stack_overflow() {
        let (_t, path, root) = setup();
        let mut deep = path.join("deep");
        for _ in 0..1500 {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        copy(root.dir(), os("deep"), root.dir(), os("deep2"), &go()).unwrap();
        assert!(path.join("deep2").join(deep.strip_prefix(path.join("deep")).unwrap()).is_dir());
        root.dir().remove(os("deep2")).unwrap();
        assert!(!path.join("deep2").exists());
    }

    #[test]
    fn failed_copy_cleans_up_and_never_overwrites() {
        let (_t, path, root) = setup();
        rustix::fs::mknodat(
            open_dir(&root, "/docs/sub").unwrap(),
            "pipe",
            FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o644),
            0,
        )
        .unwrap();
        assert!(copy(root.dir(), os("docs"), root.dir(), os("copy"), &go()).is_err());
        assert!(!path.join("copy").exists());
        let left: Vec<_> = fs::read_dir(&path).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["docs"], "partial copy must be removed");
        // An existing destination is left alone.
        let (docs, sub) = (open_dir(&root, "/docs").unwrap(), open_dir(&root, "/docs/sub").unwrap());
        assert_eq!(copy(&docs, os("a.txt"), &sub, os("b.txt"), &go()).unwrap(), "b (1).txt");
        assert_eq!(fs::read(path.join("docs/sub/b.txt")).unwrap(), b"world!");
        assert_eq!(fs::read(path.join("docs/sub/b (1).txt")).unwrap(), b"hello");
    }

    /// A full disk is imitated with a limit on the size of files: a write
    /// past it fails too, halfway through the copy. The limit is for a whole
    /// process, so the copy is made in one of its own.
    #[test]
    fn a_copy_cut_off_by_a_full_disk_is_not_left_behind() {
        use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
        const CHILD: &str = "NARWHAL_TEST_FULL_DISK";
        if std::env::var_os(CHILD).is_none() {
            let run = std::process::Command::new("sh")
                // Get an error instead of the signal that ends the process.
                .args(["-c", "trap '' XFSZ; exec \"$0\" \"$@\""])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "fsops::tests::a_copy_cut_off_by_a_full_disk_is_not_left_behind"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success() && out.contains("1 passed"), "{out}");
            return;
        }
        let (_t, path, root) = setup();
        fs::write(path.join("docs/big"), vec![7; 3 << 20]).unwrap();
        fs::create_dir(path.join("to")).unwrap();
        let before = getrlimit(Resource::Fsize);
        setrlimit(Resource::Fsize, Rlimit { current: Some(1 << 20), ..before }).unwrap();
        for what in ["/docs/big", "/docs"] {
            let req = TransferReq { paths: vec![what.into()], dest: "/to".into(), op: TransferOp::Copy };
            assert_eq!(transfer(&root, &req).unwrap().errors.len(), 1, "{what}");
            assert_eq!(fs::read_dir(path.join("to")).unwrap().count(), 0, "{what} left something behind");
        }
        // (Code coverage is written at the end, and may be large.)
        setrlimit(Resource::Fsize, before).unwrap();
        assert_eq!(fs::metadata(path.join("docs/big")).unwrap().len(), 3 << 20);
    }

    #[test]
    fn copies_keep_modification_times() {
        let (_t, path, root) = setup();
        symlink("a.txt", path.join("docs/ln")).unwrap();
        fs::set_permissions(path.join("docs/sub"), fs::Permissions::from_mode(0o555)).unwrap();
        let docs = open_dir(&root, "/docs").unwrap();
        let sub = open_dir(&root, "/docs/sub").unwrap();
        // Older than a day: such temp entries would be taken for leftovers.
        let old = |secs: i64| {
            let mut m = docs.lstat(os("a.txt")).unwrap();
            m.modified = secs;
            m
        };
        sub.set_modified(os("b.txt"), &old(1_000)).unwrap();
        docs.set_modified(os("a.txt"), &old(2_000)).unwrap();
        docs.set_modified(os("ln"), &old(3_000)).unwrap();
        docs.set_modified(os("sub"), &old(4_000)).unwrap();
        root.dir().set_modified(os("docs"), &old(5_000)).unwrap();
        copy(root.dir(), os("docs"), root.dir(), os("copy"), &go()).unwrap();
        copy(&docs, os("a.txt"), root.dir(), os("a.txt"), &go()).unwrap();
        let time = |p: &str| {
            let m = fs::symlink_metadata(path.join(p)).unwrap();
            (std::os::unix::fs::MetadataExt::mtime(&m), std::os::unix::fs::MetadataExt::mtime_nsec(&m))
        };
        assert_eq!(time("copy/sub/b.txt").0, 1_000);
        assert_eq!(time("copy/ln").0, 3_000);
        for p in ["", "/a.txt", "/ln", "/sub", "/sub/b.txt"] {
            assert_eq!(time(&format!("copy{p}")), time(&format!("docs{p}")), "{p:?}");
        }
        assert_eq!(time("a.txt"), time("docs/a.txt"));
        for p in ["docs/sub", "copy/sub"] {
            fs::set_permissions(path.join(p), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn names_that_are_not_text_work_everywhere() {
        let (_t, path, root) = setup();
        let raw = |b: &[u8]| OsStr::from_bytes(b).to_owned();
        // Two names that would look the same if the byte were just replaced,
        // and one with the characters that stand for bytes.
        let odd = raw_char(0xE9).to_string();
        for (name, text) in [(raw(b"x\xe9"), "one"), (raw(b"x\xe8"), "two"), (raw(odd.as_bytes()), "three")] {
            assert_eq!(decode_name(&encode_name(&name)), name);
            fs::create_dir(path.join(&name)).unwrap();
            fs::write(path.join(&name).join(raw(b"\xff.txt")), text).unwrap();
        }
        assert_eq!(encode_name(os("café")), "café");

        let l = list_dir(&root, "/", true).unwrap();
        let mut paths: Vec<String> = l.entries.into_iter().map(|e| e.path).filter(|p| p != "/docs").collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 3);
        for p in &paths {
            let inside = list_dir(&root, p, true).unwrap().entries.remove(0);
            assert_eq!(inside.name, "\u{FFFD}.txt");
            assert!(open_file(&root, &inside.path).is_ok());
            let renamed = rename(&root, &RenameReq { path: inside.path, new_name: "ok.txt".into() }).unwrap();
            assert!(open_file(&root, &renamed).is_ok());
        }
        assert_eq!(fs::read(path.join(raw(b"x\xe8")).join("ok.txt")).unwrap(), b"two");
        assert_eq!(search(&root, "/", "x\u{FFFD}", 10, &GO).unwrap().entries.len(), 2);
        assert!(places(&root, "Root", &[]).iter().any(|p| p.name == "x\u{FFFD}" && open_dir(&root, &p.path).is_ok()));

        let e = encode_name(&raw(b"x\xe9"));
        let req = TransferReq { paths: vec![format!("/{e}")], dest: "/docs".into(), op: TransferOp::Copy };
        assert_eq!(transfer(&root, &req).unwrap().done, 1);
        assert_eq!(fs::read(path.join("docs").join(raw(b"x\xe9")).join("ok.txt")).unwrap(), b"one");
        assert_eq!(delete(&root, &paths, &go()).done, 3);
        // What stands for bytes can't smuggle in a path.
        assert!(components(&format!("/a/..{}", raw_char(0x80))).is_ok());
        assert!(components("/a/..").is_err());
    }

    #[test]
    fn sizes_say_when_they_are_partial() {
        let (_t, _path, root) = setup();
        assert!(!size_up_to(&root, "/", 4, &GO).unwrap().partial);
        let s = size_up_to(&root, "/docs", 2, &GO).unwrap();
        assert!(s.partial && s.files + s.dirs == 2, "{s:?}");
    }

    #[test]
    fn counting_stops_when_time_is_up() {
        let (_t, _path, root) = setup();
        let entry = |secs| {
            let counter = Counter { until: Instant::now() + Duration::from_secs(secs) };
            entry_for(&root, root.dir(), os("docs"), "/docs".into(), &counter).unwrap()
        };
        assert_eq!(entry(60).children, Some(2));
        assert_eq!((entry(0).children, entry(0).kind), (None, EntryKind::Dir));
    }

    #[test]
    fn upload_temp_never_follows_a_planted_symlink() {
        let (_t, path, root) = setup();
        let outside = tempfile::tempdir().unwrap();
        // Plant dangling links outside the root under the next temp names.
        let next = TEMP_SEQ.load(Ordering::Relaxed);
        for seq in next..next + 50 {
            let name = format!(".narwhal-upload-{}-{seq}.part", std::process::id());
            symlink(outside.path().join(&name), path.join("docs").join(&name)).unwrap();
        }
        let (_f, tmp) = create_temp(&open_dir(&root, "/docs").unwrap()).unwrap();
        assert!(fs::symlink_metadata(path.join("docs").join(tmp)).unwrap().file_type().is_file());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "nothing may be written outside the root");
    }

    #[test]
    fn unique_names() {
        let (_t, _path, root) = setup();
        let docs = open_dir(&root, "/docs").unwrap();
        assert_eq!(unique_name(&docs, os("a.txt")), "a (1).txt");
        assert_eq!(unique_name(&docs, os("new.txt")), "new.txt");
        assert_eq!(name_candidates(os(".bashrc")).nth(1).unwrap(), ".bashrc (1)");
        assert_eq!(name_candidates(os("a.tar.gz")).nth(2).unwrap(), "a.tar (2).gz");
        assert!(sanitize_name("..").is_err());
        assert_eq!(sanitize_name("C:\\x\\y.png").unwrap(), "y.png");
    }

    #[test]
    fn upload_paths() {
        let (dirs, name) = split_upload_path("photos//2024/a.jpg").unwrap();
        assert_eq!(dirs, ["photos", "2024"]);
        assert_eq!(name, "a.jpg");
        assert_eq!(split_upload_path("a.jpg").unwrap(), (vec![], "a.jpg".to_string()));
        assert!(split_upload_path("photos/../../etc/passwd").is_err());
        assert!(split_upload_path("a/./b").is_err());
        assert!(split_upload_path("").is_err());
    }

    #[test]
    fn upload_dirs_stay_inside_root() {
        let (_t, path, root) = setup();
        let same =
            |d: &Dir, p: &str| d.stat().unwrap().same_file(&Dir::open_path(&path.join(p)).unwrap().stat().unwrap());
        let d = make_dirs(&root, "/docs", &["new".into(), "deep".into()]).unwrap();
        assert!(same(&d, "docs/new/deep"));
        // Existing folders are reused, also through a link inside the root.
        assert!(same(&make_dirs(&root, "/docs", &["sub".into()]).unwrap(), "docs/sub"));
        symlink("sub", path.join("docs/alias")).unwrap();
        assert!(same(&make_dirs(&root, "/docs", &["alias".into()]).unwrap(), "docs/sub"));
        // A file in the way is refused.
        let err = make_dirs(&root, "/docs", &["a.txt".into()]).err().unwrap();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        // A symlink leading out of the root is refused.
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), path.join("docs/out")).unwrap();
        assert!(make_dirs(&root, "/docs", &["out".into(), "x".into()]).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn renaming_onto_a_hard_link_is_refused() {
        let (_t, path, root) = setup();
        for new_name in ["b.txt", "A.txt"] {
            fs::hard_link(path.join("docs/a.txt"), path.join("docs").join(new_name)).unwrap();
            let r = rename(&root, &RenameReq { path: "/docs/a.txt".into(), new_name: new_name.into() });
            assert_eq!(r.unwrap_err().status, axum::http::StatusCode::CONFLICT, "{new_name}");
        }
        // A case-only rename has just one of the names listed.
        let docs = open_dir(&root, "/docs").unwrap();
        assert!(!both_listed(&docs, os("a.txt"), os("a.TXT")).unwrap());
    }

    #[test]
    fn moving_across_volumes_copies_then_deletes() {
        let (_t, path, root) = setup();
        symlink("a.txt", path.join("docs/ln")).unwrap();
        fs::create_dir(path.join("to")).unwrap();
        // Into a folder that can't be read, and so not synced.
        let mode = |p: &str, m| fs::set_permissions(path.join(p), Permissions::from_mode(m)).unwrap();
        mode("to", 0o300);
        let to = open_dir(&root, "/to").unwrap();
        move_across(root.dir(), os("docs"), &to, &go()).unwrap();
        mode("to", 0o755);
        assert!(!path.join("docs").exists());
        assert_eq!(fs::read(path.join("to/docs/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(path.join("to/docs/sub/b.txt")).unwrap(), b"world!");
        assert_eq!(fs::read_link(path.join("to/docs/ln")).unwrap(), Path::new("a.txt"));
        move_across(&open_dir(&root, "/to/docs").unwrap(), os("a.txt"), root.dir(), &go()).unwrap();
        assert!(path.join("a.txt").exists() && !path.join("to/docs/a.txt").exists());
        // The source stays if it can't be copied as a whole.
        let sub = open_dir(&root, "/to/docs/sub").unwrap();
        rustix::fs::mknodat(&sub, "pipe", FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o644), 0).unwrap();
        // Not into "to" itself: only `transfer_one` refuses that, and the copy
        // could go on copying itself until the disk is full.
        fs::create_dir(path.join("other")).unwrap();
        assert!(move_across(root.dir(), os("to"), &open_dir(&root, "/other").unwrap(), &go()).is_err());
        assert!(path.join("to/docs/sub/b.txt").exists());
        assert_eq!(fs::read_dir(path.join("other")).unwrap().count(), 0);
    }

    #[test]
    fn walks_stop_when_told_to() {
        let (_t, _path, root) = setup();
        let stop = AtomicBool::new(true);
        let s = search(&root, "/", "txt", 10, &stop).unwrap();
        assert!(s.partial && s.entries.is_empty(), "{s:?}");
        let s = size_of(&root, "/", &stop).unwrap();
        assert!(s.partial && s.bytes == 0, "{s:?}");
    }

    #[test]
    fn long_names_are_shortened_to_make_room() {
        let (_t, path, root) = setup();
        let docs = open_dir(&root, "/docs").unwrap();
        let second = |name: &str| name_candidates(os(name)).nth(1).unwrap().into_string().unwrap();
        let long = format!("{}.txt", "n".repeat(251));
        assert_eq!(second(&long), format!("{} (1).txt", "n".repeat(247)));
        assert_eq!(second(&"n".repeat(255)), format!("{} (1)", "n".repeat(251)));
        // Characters stay whole, however they fall.
        for start in ["", "a", "ab", "abc"] {
            let got = second(&format!("{start}{}.txt", "🐋".repeat(62)));
            assert!(got.len() <= NAME_MAX && got.len() > NAME_MAX - 4, "{got}");
            assert!(got.ends_with("🐋 (1).txt"), "{got}");
        }
        // No room for a stem before this "extension".
        assert_eq!(second(&format!("a.{}", "x".repeat(253))), format!("a.{} (1)", "x".repeat(249)));
        let raw = OsString::from_vec(vec![0x80; 255]);
        assert_eq!(name_candidates(&raw).nth(1).unwrap().len(), 255);

        // Uploads, copies and what is restored get their names this way.
        fs::write(path.join("docs").join(&long), b"x").unwrap();
        assert_eq!(copy(&docs, os(&long), &docs, os(&long), &go()).unwrap(), os(&second(&long)));
        assert!(path.join("docs").join(second(&long)).exists());
    }

    #[test]
    fn names_of_unfinished_uploads_are_reserved() {
        let (_t, path, root) = setup();
        let temp = ".narwhal-upload-12-3.part";
        assert!(sanitize_name(temp).is_err() && split_upload_path(&format!("a/{temp}")).is_err());
        assert!(rename(&root, &RenameReq { path: "/docs/a.txt".into(), new_name: temp.into() }).is_err());
        fs::write(path.join(temp), b"x").unwrap();
        let req = TransferReq { paths: vec![format!("/{temp}")], dest: "/docs".into(), op: TransferOp::Move };
        assert_eq!(transfer(&root, &req).unwrap().errors.len(), 1);
        // Others that only look like it are ordinary files.
        for name in [".narwhal-upload-mine.part", ".narwhal-upload-1-x.part", ".narwhal-upload--.part"] {
            assert!(sanitize_name(name).is_ok() && !is_temp(name), "{name}");
        }
    }

    #[test]
    fn searches_say_when_they_are_partial() {
        let (_t, _path, root) = setup();
        let find = |limit, visits| {
            let r = search_up_to(&root, "/", "txt", limit, visits, &GO).unwrap();
            (r.entries.len(), r.partial)
        };
        assert_eq!(find(10, 100), (2, false));
        assert_eq!(find(2, 100), (2, false), "exactly as many as fit");
        assert_eq!(find(1, 100), (1, true));
        assert_eq!(find(10, 1), (0, true));
    }

    #[test]
    fn cancelled_operations_stop_and_clean_up() {
        let (_t, path, root) = setup();
        fs::create_dir(path.join("to")).unwrap();
        let (docs, to) = (open_dir(&root, "/docs").unwrap(), open_dir(&root, "/to").unwrap());
        let stopped = go();
        stopped.stop();
        // Halfway: the temp entry is there already.
        assert!(copy(root.dir(), os("docs"), &to, os("docs"), &stopped).is_err());
        assert!(copy(&docs, os("a.txt"), &to, os("a.txt"), &stopped).is_err());
        assert!(move_across(root.dir(), os("docs"), &to, &stopped).is_err());
        assert_eq!(fs::read_dir(path.join("to")).unwrap().count(), 0);
        assert!(remove(root.dir(), os("docs"), &stopped).is_err());

        let paths = ["/docs/a.txt".to_string(), "/docs/sub".to_string()];
        for r in [super::transfer(&root, &paths, &to, TransferOp::Move, &stopped), delete(&root, &paths, &stopped)] {
            assert_eq!(r, OpReport { cancelled: true, ..Default::default() });
        }
        assert_eq!(fs::read(path.join("docs/sub/b.txt")).unwrap(), b"world!");
    }
}
