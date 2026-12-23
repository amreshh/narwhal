//! Types shared between the Axum server and the Leptos (WASM) frontend.
//!
//! All paths exchanged over the API are *virtual* paths: they always start
//! with `/` and are relative to the server's configured root directory.
//! Names on disk need not be valid UTF-8; see `raw_char` for how those travel.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Dir,
    File,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// The name to show. `path` is what identifies the entry.
    pub name: String,
    /// Virtual path, e.g. `/photos/2024/beach.jpg`.
    pub path: String,
    pub kind: EntryKind,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Number of entries inside a directory, counted up to `MAX_CHILDREN`.
    /// None for files, and for folders there was no time to count.
    pub children: Option<u32>,
    /// Last modification time, seconds since the Unix epoch.
    pub modified: Option<i64>,
    pub symlink: bool,
    pub hidden: bool,
    /// Unix permission bits (e.g. 0o644), if available.
    pub mode: Option<u32>,
}

/// Folders with more entries than this are shown as having "10000+".
pub const MAX_CHILDREN: u32 = 10_000;

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct DiskInfo {
    pub total: u64,
    pub available: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Place {
    pub name: String,
    pub path: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Info {
    /// Display name of the root volume.
    pub name: String,
    pub read_only: bool,
    pub disk: Option<DiskInfo>,
    pub places: Vec<Place>,
    /// Deleting moves items to the Trash (instead of removing them).
    #[serde(default)]
    pub trash: bool,
    /// Number of items in the Trash.
    #[serde(default)]
    pub trash_items: u32,
    /// Default number of files uploaded at the same time.
    #[serde(default)]
    pub upload_parallel: u32,
    /// Largest file that can be uploaded, in bytes; 0 = no limit.
    #[serde(default)]
    pub max_upload: u64,
    /// The release this server is (e.g. `1.2.3`); none for other builds.
    #[serde(default)]
    pub version: Option<String>,
    /// The git commit it was built from, in full.
    #[serde(default)]
    pub commit: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CreateReq {
    /// Parent directory.
    pub path: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RenameReq {
    pub path: String,
    pub new_name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DeleteReq {
    pub paths: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransferOp {
    Copy,
    Move,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TransferReq {
    pub paths: Vec<String>,
    /// Destination directory.
    pub dest: String,
    pub op: TransferOp,
}

/// Result of a batch operation; `errors` lists per-item failures.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct OpReport {
    pub done: u32,
    pub errors: Vec<String>,
    /// What the operation produced, where useful: Trash ids for a move to
    /// the Trash, restored paths for a restore.
    #[serde(default)]
    pub ids: Vec<String>,
    /// It was cancelled before everything was done.
    #[serde(default)]
    pub cancelled: bool,
}

/// An operation that runs in the background (copy, move, delete).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Job {
    pub id: String,
    /// The items the request named, and how many of them are done.
    pub items: u32,
    pub items_done: u32,
    /// Files copied, or files and folders deleted, so far (at any depth).
    pub entries: u64,
    /// Bytes copied so far.
    pub bytes: u64,
    /// The outcome, once it has ended.
    pub report: Option<OpReport>,
}

/// What a search found.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SearchReport {
    pub entries: Vec<Entry>,
    /// There may be more: the search stopped at its limit of results, or of
    /// entries to look at.
    pub partial: bool,
}

/// One item in the Trash.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TrashItem {
    pub id: String,
    /// The item as it is now, with its original name and path.
    pub entry: Entry,
    /// When it was deleted, seconds since the Unix epoch.
    pub deleted: i64,
    /// Deleting it for good was cut off: only a part is left, which can't be
    /// restored.
    #[serde(default)]
    pub partial: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TrashReq {
    pub ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub struct SizeReport {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// The folder has too many entries to visit: these are lower bounds.
    #[serde(default)]
    pub partial: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ErrorBody {
    pub error: String,
}

/// Join a virtual directory path and a child name.
pub fn vjoin(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Parent of a virtual path (`/a/b` -> `/a`, `/a` -> `/`, `/` -> `/`).
pub fn vparent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
    }
}

/// Last component of a virtual path.
pub fn vname(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("")
}

/// Private-use characters that stand for raw bytes: `RAW + 0x80..=0xFF`.
const RAW: u32 = 0x10_FE00;

/// The character that stands for `byte` (0x80 or higher) in a virtual path,
/// where the name on disk is not valid UTF-8. JSON and URLs can only carry
/// text, and replacing the byte would lose which file is meant.
pub fn raw_char(byte: u8) -> char {
    debug_assert!(byte >= 0x80, "ASCII is always valid");
    char::from_u32(RAW + u32::from(byte)).unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// The byte `c` stands for, if it is one of `raw_char`'s. Never ASCII, so
/// never a `/` or a `.`.
pub fn raw_byte(c: char) -> Option<u8> {
    u8::try_from(u32::from(c).checked_sub(RAW)?).ok().filter(|b| *b >= 0x80)
}

/// A virtual path or name as people should see it: bytes that are not text
/// become the replacement character.
pub fn shown(path: &str) -> String {
    path.chars().map(|c| if raw_byte(c).is_some() { char::REPLACEMENT_CHARACTER } else { c }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(vjoin("/", "a"), "/a");
        assert_eq!(vjoin("/a", "b"), "/a/b");
        assert_eq!(vparent("/a/b"), "/a");
        assert_eq!(vparent("/a"), "/");
        assert_eq!(vparent("/"), "/");
        assert_eq!(vname("/a/b.txt"), "b.txt");
        assert_eq!(vname("/"), "");
    }

    #[test]
    fn raw_bytes() {
        for b in 0x80..=0xFF {
            assert_eq!(raw_byte(raw_char(b)), Some(b));
        }
        for c in ['/', '.', 'é', '\u{FFFD}', '\u{10FE7F}', '\u{10FF00}', char::MAX] {
            assert_eq!(raw_byte(c), None, "{c:?}");
        }
        assert_eq!(shown(&format!("/é/x{}.txt", raw_char(0xE9))), "/é/x\u{FFFD}.txt");
    }
}
