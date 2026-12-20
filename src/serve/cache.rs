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
//!
//! A listing fetch can also *race* a mutation: started before the write, it
//! returns after the write recorded itself and would `put` a listing that
//! predates it — outliving the overlay for the rest of the TTL (a just-created
//! file vanishing, a deleted one coming back, for minutes). So every recorded
//! mutation, invalidation and clear advances a generation counter; a fetch
//! takes a [`Ticket`] before its request and its `put` is dropped if the
//! generation moved meanwhile.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The cache generation a listing fetch started at (see [`FolderCache::ticket`]).
#[derive(Clone, Copy)]
pub struct Ticket(u64);

/// TTL cache of `folder_uuid -> [subfolders]` and `folder_uuid -> [subfiles]`.
/// A TTL of 0 disables it entirely (every `get` misses and nothing is stored).
pub struct FolderCache {
    ttl: Duration,
    folders: Mutex<HashMap<String, Entry<Vec<FolderItem>>>>,
    files: Mutex<HashMap<String, Entry<Vec<FileItem>>>>,
    recent: Mutex<HashMap<String, Entry<Recent>>>,
    /// Advanced by every mutation this process records (see the module doc).
    /// One counter for all folders: a move's old parent isn't always known,
    /// and only fetches in flight across a mutation lose their store.
    generation: AtomicU64,
}

impl FolderCache {
    pub fn new(ttl_secs: u64) -> Self {
        FolderCache {
            ttl: Duration::from_secs(ttl_secs),
            folders: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
        }
    }

    /// Take before fetching a listing that will be `put`: the store is
    /// dropped if any mutation was recorded between the two.
    pub fn ticket(&self) -> Ticket {
        Ticket(self.generation.load(Ordering::SeqCst))
    }

    /// Mark a mutation. Callers advance the generation *before* taking a map
    /// lock to drop entries, and `put` compares it under that lock, so a
    /// stale store either sees the new generation or lands before the drop.
    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn is_current(&self, ticket: Ticket) -> bool {
        self.generation.load(Ordering::SeqCst) == ticket.0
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

    /// Store the subfolder listing for `folder_uuid` with a fresh TTL, unless
    /// a mutation was recorded since `ticket` (the listing may predate it).
    pub fn put(&self, folder_uuid: &str, folders: Vec<FolderItem>, ticket: Ticket) {
        if !self.enabled() {
            return;
        }
        let entry = Entry { items: folders, expires: Instant::now() + self.ttl };
        let mut map = self.folders.lock().unwrap();
        if self.is_current(ticket) {
            map.insert(folder_uuid.to_string(), entry);
        }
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

    /// File counterpart of [`Self::put`].
    pub fn put_files(&self, folder_uuid: &str, files: Vec<FileItem>, ticket: Ticket) {
        if !self.enabled() {
            return;
        }
        let entry = Entry { items: files, expires: Instant::now() + self.ttl };
        let mut map = self.files.lock().unwrap();
        if self.is_current(ticket) {
            map.insert(folder_uuid.to_string(), entry);
        }
    }

    /// Drop one folder's cached listings, both kinds (e.g. after creating a
    /// child in it, of either kind).
    pub fn invalidate(&self, folder_uuid: &str) {
        if !self.enabled() {
            return;
        }
        self.bump();
        self.folders.lock().unwrap().remove(folder_uuid);
        self.files.lock().unwrap().remove(folder_uuid);
    }

    /// Drop everything (used after a mutation whose affected parent isn't known).
    pub fn clear(&self) {
        if !self.enabled() {
            return;
        }
        self.bump();
        self.folders.lock().unwrap().clear();
        self.files.lock().unwrap().clear();
    }

    // ---- recent-writes overlay ----

    fn record(&self, uuid: &str, state: Recent) {
        if uuid.is_empty() {
            return;
        }
        // The item may have left a folder this call doesn't name (a move, a
        // delete): no listing fetched before now may be stored.
        self.bump();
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
        self.bump();
        self.recent.lock().unwrap().remove(uuid);
    }

    /// Give records the listing has confirmed Drive's own timestamps — all
    /// four the WebDAV ETag hashes (see `webdav::etag`), so a record made from
    /// what a backend wrote reports the same ETag as the listing it now
    /// matches. Done under one lock and only to the record still there (a
    /// newer record for the same uuid, made in between, is left alone if it
    /// differs).
    fn adopt_listed_times(&self, confirmed: &[(String, ListedTimes)]) {
        if confirmed.is_empty() {
            return;
        }
        let mut map = self.recent.lock().unwrap();
        for (uuid, t) in confirmed {
            if let Some(e) = map.get_mut(uuid) {
                match &mut e.items {
                    Recent::File { item, .. } if t.record == record_key_file(item) => {
                        item.updated_at = t.updated_at.clone();
                        item.created_at = t.created_at.clone();
                        item.creation_time = t.creation_time.clone();
                        item.modification_time = t.modification_time.clone();
                    }
                    Recent::Folder { item, .. } if t.record == record_key_folder(item) => {
                        item.updated_at = t.updated_at.clone();
                        item.created_at = t.created_at.clone();
                        item.creation_time = t.creation_time.clone();
                        item.modification_time = t.modification_time.clone();
                    }
                    // Gone, or a newer record made since the listing was
                    // matched: the listing's times aren't its times.
                    _ => {}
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
        let mut confirmed: Vec<(String, ListedTimes)> = Vec::new();
        files.retain_mut(|f| match state.get(f.uuid.as_str()) {
            None => true,
            Some(Recent::File { parent: p, item }) if p == parent => {
                if f.plain_name == item.plain_name
                    && f.file_type == item.file_type
                    && f.size == item.size
                    && f.file_id == item.file_id
                {
                    // The listing has caught up: from now on the record
                    // carries Drive's own timestamps (clients' ETags derive
                    // from them), and still covers a listing that lags again.
                    confirmed.push((f.uuid.clone(), ListedTimes::of_file(f)));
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
        let mut confirmed: Vec<(String, ListedTimes)> = Vec::new();
        folders.retain_mut(|f| match state.get(f.uuid.as_str()) {
            None => true,
            Some(Recent::Folder { parent: p, item }) if p == parent => {
                if f.plain_name == item.plain_name {
                    confirmed.push((f.uuid.clone(), ListedTimes::of_folder(f)));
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

/// The timestamps a listing confirmed for a recorded item.
struct ListedTimes {
    /// The matched record's identity (see `record_key_*`), so the times only
    /// land on that record and not on a newer one written in between.
    record: String,
    updated_at: String,
    created_at: String,
    creation_time: String,
    modification_time: String,
}

impl ListedTimes {
    fn of_file(f: &FileItem) -> Self {
        ListedTimes {
            record: record_key_file(f),
            updated_at: f.updated_at.clone(),
            created_at: f.created_at.clone(),
            creation_time: f.creation_time.clone(),
            modification_time: f.modification_time.clone(),
        }
    }

    fn of_folder(f: &FolderItem) -> Self {
        ListedTimes {
            record: record_key_folder(f),
            updated_at: f.updated_at.clone(),
            created_at: f.created_at.clone(),
            creation_time: f.creation_time.clone(),
            modification_time: f.modification_time.clone(),
        }
    }
}

/// The fields `apply_files` matches a listed file against its record on.
fn record_key_file(f: &FileItem) -> String {
    format!(
        "{}\0{}\0{}\0{}",
        f.plain_name,
        f.file_type,
        f.size,
        f.file_id.as_deref().unwrap_or("")
    )
}

/// The field `apply_folders` matches a listed folder against its record on.
fn record_key_folder(f: &FolderItem) -> String {
    f.plain_name.clone()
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
    fn a_fetch_racing_a_mutation_is_not_stored() {
        let cache = FolderCache::new(300);
        // Fetch begins, a delete is recorded while it is in flight, then the
        // (pre-delete) listing comes back.
        let ticket = cache.ticket();
        cache.record_gone("gone");
        cache.put_files("p", vec![file("gone", "g", 1)], ticket);
        assert!(cache.get_files("p").is_none());
        // Same for a create into the folder, and for folder listings.
        let ticket = cache.ticket();
        cache.record_file("p", file("new", "n", 1));
        cache.put_files("p", vec![], ticket);
        assert!(cache.get_files("p").is_none());
        let ticket = cache.ticket();
        cache.invalidate("p");
        cache.put("p", vec![], ticket);
        assert!(cache.get("p").is_none());
        // A fetch that started after the mutation is stored normally.
        let ticket = cache.ticket();
        cache.put_files("p", vec![file("new", "n", 1)], ticket);
        assert_eq!(cache.get_files("p").map(|v| v.len()), Some(1));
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
        drive.created_at = "created".into();
        drive.creation_time = "ctime".into();
        drive.modification_time = "mtime".into();
        let mut listed = vec![drive.clone()];
        cache.apply_files("p", &mut listed);
        assert_eq!(listed[0].updated_at, "drive");
        // A listing that lags again is still covered — with Drive's time.
        let mut later: Vec<FileItem> = vec![];
        cache.apply_files("p", &mut later);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].updated_at, "drive");
        // Every timestamp the WebDAV ETag hashes is adopted, not only
        // updatedAt, so the lagging listing's ETag matches the caught-up one.
        assert_eq!(later[0].created_at, "created");
        assert_eq!(later[0].creation_time, "ctime");
        assert_eq!(later[0].modification_time, "mtime");
    }

    #[test]
    fn folder_overlay_adopts_every_listed_time() {
        let cache = FolderCache::new(0);
        let mine = FolderItem {
            uuid: "d".into(),
            plain_name: "dir".into(),
            updated_at: "local".into(),
            created_at: String::new(),
            creation_time: String::new(),
            modification_time: String::new(),
        };
        cache.record_folder("p", mine.clone());
        let drive = FolderItem {
            updated_at: "drive".into(),
            created_at: "created".into(),
            creation_time: "ctime".into(),
            modification_time: "mtime".into(),
            ..mine
        };
        let mut listed = vec![drive.clone()];
        cache.apply_folders("p", &mut listed);
        let mut later: Vec<FolderItem> = vec![];
        cache.apply_folders("p", &mut later);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].updated_at, "drive");
        assert_eq!(later[0].created_at, "created");
        assert_eq!(later[0].creation_time, "ctime");
        assert_eq!(later[0].modification_time, "mtime");
    }

    #[test]
    fn listed_times_skip_a_record_rewritten_in_between() {
        let cache = FolderCache::new(0);
        let first = file("u", "f", 5);
        let mut listed = first.clone();
        listed.updated_at = "drive".into();
        let times = ListedTimes::of_file(&listed);
        // A second write to the same uuid lands after the listing was matched.
        let mut newer = file("u", "f", 9);
        newer.updated_at = "newer".into();
        cache.record_file("p", newer);
        cache.adopt_listed_times(&[("u".into(), times)]);
        let mut later: Vec<FileItem> = vec![];
        cache.apply_files("p", &mut later);
        assert_eq!(later[0].size, 9);
        assert_eq!(later[0].updated_at, "newer");
    }
}
