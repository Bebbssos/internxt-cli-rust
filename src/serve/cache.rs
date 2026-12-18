//! A small TTL cache for folder and file listings, shared by the serve
//! backends.
//!
//! Path resolution walks the folder tree from the root, listing subfolders at
//! every level (see `tree`). Under a burst of requests to the same folder that
//! walk repeats identically for each request and dominates latency. Caching the
//! per-folder subfolder listing for a short TTL collapses those repeated walks.
//!
//! File listings are cached the same way, behind separate opt-in accessors
//! (`get_files`/`put_files`) — callers that need read-your-own-writes
//! visibility (a freshly uploaded file must show up immediately) keep using the
//! always-live `tree::list_files`/`find_folder`-style fetch instead. A miss
//! against a *cached* listing (see `tree::find_folder`/`find_file`) forces one
//! live re-fetch before concluding an entry really isn't there, so another
//! device's concurrent create doesn't look like a false negative for the rest
//! of the TTL. Any mutation (create / move / delete / rename, folder or file)
//! invalidates the affected parent's entry in both maps via `invalidate`.
//!
//! Invalidation alone isn't enough for read-your-own-writes: Internxt's
//! listings lag a write by up to about a second, so the re-fetch that follows
//! an invalidation can come back without the file just uploaded (or still
//! showing the one just trashed). Backends therefore also *record* their own
//! mutations (`record_file`/`record_folder`/`record_gone`) in a short-lived
//! overlay, and every listing — live or cached — is patched with it
//! (`apply_files`/`apply_folders`) until the overlay entry expires. The overlay
//! is independent of the TTL, so it works with caching disabled too.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::tree::{FileItem, FolderItem};

/// How long a recorded mutation overrides what the API lists. Comfortably
/// longer than the listing lag observed in practice (sub-second).
const RECENT_WRITE_WINDOW: Duration = Duration::from_secs(15);

/// The latest state this process gave an item, keyed by the item's uuid.
#[derive(Clone)]
enum Recent {
    File { parent: String, item: FileItem },
    Folder { parent: String, item: FolderItem },
    Gone,
}

struct Entry<T> {
    items: T,
    expires: Instant,
}

/// TTL cache of `folder_uuid -> [subfolders]` and `folder_uuid -> [subfiles]`.
/// A TTL of 0 disables it entirely (every `get` misses and nothing is stored).
pub struct FolderCache {
    ttl: Duration,
    folders: Mutex<HashMap<String, Entry<Vec<FolderItem>>>>,
    files: Mutex<HashMap<String, Entry<Vec<FileItem>>>>,
    recent: Mutex<HashMap<String, Entry<Recent>>>,
}

impl FolderCache {
    pub fn new(ttl_secs: u64) -> Self {
        FolderCache {
            ttl: Duration::from_secs(ttl_secs),
            folders: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
        }
    }

    /// Whether caching is on (TTL > 0).
    pub fn enabled(&self) -> bool {
        !self.ttl.is_zero()
    }

    /// Cached subfolders for `folder_uuid`, if present and unexpired.
    pub fn get(&self, folder_uuid: &str) -> Option<Vec<FolderItem>> {
        if !self.enabled() {
            return None;
        }
        let mut map = self.folders.lock().unwrap();
        match map.get(folder_uuid) {
            Some(e) if e.expires > Instant::now() => Some(e.items.clone()),
            Some(_) => {
                map.remove(folder_uuid);
                None
            }
            None => None,
        }
    }

    /// Store the subfolder listing for `folder_uuid` with a fresh TTL.
    pub fn put(&self, folder_uuid: &str, folders: Vec<FolderItem>) {
        if !self.enabled() {
            return;
        }
        let entry = Entry { items: folders, expires: Instant::now() + self.ttl };
        self.folders.lock().unwrap().insert(folder_uuid.to_string(), entry);
    }

    /// Cached subfiles for `folder_uuid`, if present and unexpired.
    pub fn get_files(&self, folder_uuid: &str) -> Option<Vec<FileItem>> {
        if !self.enabled() {
            return None;
        }
        let mut map = self.files.lock().unwrap();
        match map.get(folder_uuid) {
            Some(e) if e.expires > Instant::now() => Some(e.items.clone()),
            Some(_) => {
                map.remove(folder_uuid);
                None
            }
            None => None,
        }
    }

    /// Store the subfile listing for `folder_uuid` with a fresh TTL.
    pub fn put_files(&self, folder_uuid: &str, files: Vec<FileItem>) {
        if !self.enabled() {
            return;
        }
        let entry = Entry { items: files, expires: Instant::now() + self.ttl };
        self.files.lock().unwrap().insert(folder_uuid.to_string(), entry);
    }

    /// Drop one folder's cached listings, both kinds (e.g. after creating a
    /// child in it, of either kind).
    pub fn invalidate(&self, folder_uuid: &str) {
        if !self.enabled() {
            return;
        }
        self.folders.lock().unwrap().remove(folder_uuid);
        self.files.lock().unwrap().remove(folder_uuid);
    }

    /// Drop everything (used after a mutation whose affected parent isn't known).
    pub fn clear(&self) {
        if !self.enabled() {
            return;
        }
        self.folders.lock().unwrap().clear();
        self.files.lock().unwrap().clear();
    }

    // ---- recent-writes overlay ----

    fn record(&self, uuid: &str, state: Recent) {
        if uuid.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut map = self.recent.lock().unwrap();
        map.retain(|_, e| e.expires > now);
        map.insert(uuid.to_string(), Entry { items: state, expires: now + RECENT_WRITE_WINDOW });
    }

    /// This process just created, replaced, renamed or moved a file so that it
    /// now sits in `parent` as `item`. Also invalidates `parent`.
    pub fn record_file(&self, parent: &str, item: FileItem) {
        let uuid = item.uuid.clone();
        self.record(&uuid, Recent::File { parent: parent.to_string(), item });
        self.invalidate(parent);
    }

    /// Folder counterpart of [`Self::record_file`].
    pub fn record_folder(&self, parent: &str, item: FolderItem) {
        let uuid = item.uuid.clone();
        self.record(&uuid, Recent::Folder { parent: parent.to_string(), item });
        self.invalidate(parent);
    }

    /// This process just moved and/or renamed `item` so that it now sits in
    /// `parent` under the client-visible name `new_name`.
    pub fn record_renamed(&self, parent: &str, item: &super::tree::DriveItem, new_name: &str) {
        use super::tree::{split_display_name, DriveItem};
        match item {
            DriveItem::Folder(f) => self.record_folder(
                parent,
                FolderItem { plain_name: new_name.to_string(), ..f.clone() },
            ),
            DriveItem::File(f) => {
                let (plain_name, file_type) = split_display_name(new_name);
                self.record_file(parent, FileItem { plain_name, file_type, ..f.clone() });
            }
        }
    }

    /// This process just trashed or deleted the item `uuid` (either kind).
    /// Callers still invalidate (or clear) the affected listing themselves.
    pub fn record_gone(&self, uuid: &str) {
        self.record(uuid, Recent::Gone);
    }

    /// Drop whatever this process recorded about `uuid`, so listings show
    /// it as the API does (for a change it couldn't record precisely).
    #[cfg_attr(not(windows), allow(dead_code))] // used by the WinFSP backend
    pub fn forget(&self, uuid: &str) {
        self.recent.lock().unwrap().remove(uuid);
    }

    /// Give records the listing has confirmed Drive's `updatedAt`. Done
    /// under one lock and only to the record still there (a newer record for
    /// the same uuid, made in between, is left alone if it differs).
    fn adopt_listed_times(&self, confirmed: &[(String, String)]) {
        if confirmed.is_empty() {
            return;
        }
        let mut map = self.recent.lock().unwrap();
        for (uuid, updated_at) in confirmed {
            if let Some(e) = map.get_mut(uuid) {
                match &mut e.items {
                    Recent::File { item, .. } => item.updated_at = updated_at.clone(),
                    Recent::Folder { item, .. } => item.updated_at = updated_at.clone(),
                    Recent::Gone => {}
                }
            }
        }
    }

    fn recent_snapshot(&self) -> Vec<(String, Recent)> {
        let now = Instant::now();
        let map = self.recent.lock().unwrap();
        map.iter()
            .filter(|(_, e)| e.expires > now)
            .map(|(k, e)| (k.clone(), e.items.clone()))
            .collect()
    }

    /// Patch a file listing of `parent` with this process's recent writes:
    /// drop files recorded as gone or as now living elsewhere, refresh ones
    /// recorded here, and add recorded ones the API doesn't list yet.
    pub fn apply_files(&self, parent: &str, files: &mut Vec<FileItem>) {
        let recent = self.recent_snapshot();
        if recent.is_empty() {
            return;
        }
        let state: HashMap<&str, &Recent> = recent.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let mut confirmed: Vec<(String, String)> = Vec::new();
        files.retain_mut(|f| match state.get(f.uuid.as_str()) {
            None => true,
            Some(Recent::File { parent: p, item }) if p == parent => {
                if f.plain_name == item.plain_name
                    && f.file_type == item.file_type
                    && f.size == item.size
                    && f.file_id == item.file_id
                {
                    // The listing has caught up: from now on the record
                    // carries Drive's own updatedAt (clients' ETags derive
                    // from it), and still covers a listing that lags again.
                    confirmed.push((f.uuid.clone(), f.updated_at.clone()));
                } else {
                    *f = item.clone();
                }
                true
            }
            Some(_) => false,
        });
        self.adopt_listed_times(&confirmed);
        for (uuid, r) in &recent {
            if let Recent::File { parent: p, item } = r
                && p == parent
                && !files.iter().any(|f| &f.uuid == uuid)
            {
                files.push(item.clone());
            }
        }
    }

    /// Folder counterpart of [`Self::apply_files`].
    pub fn apply_folders(&self, parent: &str, folders: &mut Vec<FolderItem>) {
        let recent = self.recent_snapshot();
        if recent.is_empty() {
            return;
        }
        let state: HashMap<&str, &Recent> = recent.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let mut confirmed: Vec<(String, String)> = Vec::new();
        folders.retain_mut(|f| match state.get(f.uuid.as_str()) {
            None => true,
            Some(Recent::Folder { parent: p, item }) if p == parent => {
                if f.plain_name == item.plain_name {
                    confirmed.push((f.uuid.clone(), f.updated_at.clone()));
                } else {
                    *f = item.clone();
                }
                true
            }
            Some(_) => false,
        });
        self.adopt_listed_times(&confirmed);
        for (uuid, r) in &recent {
            if let Recent::Folder { parent: p, item } = r
                && p == parent
                && !folders.iter().any(|f| &f.uuid == uuid)
            {
                folders.push(item.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(uuid: &str, name: &str, size: u64) -> FileItem {
        FileItem {
            uuid: uuid.into(),
            plain_name: name.into(),
            file_type: "txt".into(),
            size,
            bucket: String::new(),
            file_id: None,
            updated_at: String::new(),
            created_at: String::new(),
            creation_time: String::new(),
            modification_time: String::new(),
        }
    }

    #[test]
    fn overlay_adds_replaces_and_hides() {
        let cache = FolderCache::new(0);
        cache.record_file("p", file("new", "fresh", 1));
        cache.record_file("p", file("ren", "renamed", 2));
        cache.record_file("q", file("moved", "m", 3));
        cache.record_gone("old");
        // Lagging listing: still has the old, moved-away and pre-rename files.
        let mut listed = vec![file("old", "old", 0), file("ren", "before", 2), file("moved", "m", 3), file("keep", "k", 4)];
        cache.apply_files("p", &mut listed);
        let names: Vec<_> = listed.iter().map(|f| f.plain_name.as_str()).collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"renamed") && names.contains(&"k") && names.contains(&"fresh"));
        let mut other = vec![];
        cache.apply_files("q", &mut other);
        assert_eq!(other.len(), 1);
    }

    #[test]
    fn overlay_yields_once_the_listing_matches() {
        let cache = FolderCache::new(0);
        let mut mine = file("u", "f", 5);
        mine.updated_at = "local".into();
        cache.record_file("p", mine);
        let mut drive = file("u", "f", 5);
        drive.updated_at = "drive".into();
        let mut listed = vec![drive.clone()];
        cache.apply_files("p", &mut listed);
        assert_eq!(listed[0].updated_at, "drive");
        // A listing that lags again is still covered — with Drive's time.
        let mut later: Vec<FileItem> = vec![];
        cache.apply_files("p", &mut later);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].updated_at, "drive");
    }
}
