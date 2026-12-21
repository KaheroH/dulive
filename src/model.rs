//! In-memory size tree for everything under the watched root.
//!
//! Files hold their apparent size (`st_size`), directories hold the running sum of
//! everything beneath them. Every mutation walks the ancestor chain once, so a change
//! deep in the tree is O(depth) rather than a rescan.
//!
//! Scanning is incremental: every directory the tree learns about goes on a pending
//! queue, and the caller drains it in slices ([`Tree::take_pending`] then
//! [`Tree::read_dir_shallow`]), registering an inotify watch for each directory before
//! reading it. Watch-then-read means nothing created in between is missed, and slicing
//! keeps the UI alive while a big tree like `/` fills in.

use std::{
    ffi::OsStr,
    fs,
    hash::{BuildHasher, RandomState},
    io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    time::Instant,
};

use hashbrown::HashTable;

use tracing::{debug, info, instrument, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Grew,
    Shrank,
    Deleted,
    Moved,
    Rescanned,
}

/// One user-visible change, the unit the event log and row flashes are built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub path: PathBuf,
    /// Destination, only set for [`ChangeKind::Moved`].
    pub to: Option<PathBuf>,
    /// Net change to the total size of the tree.
    pub delta: i64,
    /// Size of the entry after the change (before it, for deletions).
    pub size: u64,
}

/// Index of a node in the tree's arena. Ids are reused after a node is removed, so
/// hold paths, not ids, across watcher events.
pub type Id = u32;
pub const ROOT: Id = 0;

/// One file or directory. Only the entry's own name is stored, so a deep path costs
/// one short name per level instead of the whole path per entry. On / that is the
/// difference between ~530 and ~110 bytes per file.
struct Node {
    name: Box<OsStr>,
    parent: Id,
    /// Position in the parent's `children`, so unlinking is a swap_remove, not a scan.
    slot: u32,
    /// File size, or the sum of everything beneath a directory.
    size: u64,
    /// Files beneath a directory (unused for files).
    files: u64,
    children: Vec<Id>,
    is_dir: bool,
    /// UI fold state, kept here so it disappears with the node.
    expanded: bool,
}

/// What the scan should leave out.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Device of the root. When set, directories on other filesystems are skipped, the
    /// same as `du -x`.
    pub one_filesystem: Option<u64>,
    /// Absolute paths whose subtrees are skipped entirely.
    pub excludes: Vec<PathBuf>,
}

pub struct Tree {
    root: PathBuf,
    scope: Scope,
    nodes: Vec<Node>,
    free: Vec<Id>,
    /// (parent, name) → id. The table stores bare ids and hashes through the arena, so
    /// names are never duplicated.
    index: HashTable<Id>,
    hasher: RandomState,
    dir_count: usize,
    /// Directories known but not yet watched.
    pending: Vec<PathBuf>,
    /// Watched, waiting to be read.
    ready: Vec<PathBuf>,
    /// The directory being read, with its iterator so a read can pause mid-way.
    reading: Option<(PathBuf, Id, fs::ReadDir)>,
    scan_errors: u64,
    skipped: Vec<PathBuf>,
}

impl Tree {
    pub fn new(root: PathBuf, scope: Scope) -> Self {
        let root_node = Node {
            name: OsStr::new("").into(),
            parent: ROOT,
            slot: 0,
            size: 0,
            files: 0,
            children: Vec::new(),
            is_dir: true,
            expanded: true,
        };
        Self {
            pending: vec![root.clone()],
            root,
            scope,
            nodes: vec![root_node],
            free: Vec::new(),
            index: HashTable::new(),
            hasher: RandomState::new(),
            dir_count: 1,
            ready: Vec::new(),
            reading: None,
            scan_errors: 0,
            skipped: Vec::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // ---- node-level access, for the UI ------------------------------------------------

    pub fn name(&self, id: Id) -> &OsStr {
        &self.nodes[id as usize].name
    }

    pub fn node_size(&self, id: Id) -> u64 {
        self.nodes[id as usize].size
    }

    pub fn node_is_dir(&self, id: Id) -> bool {
        self.nodes[id as usize].is_dir
    }

    pub fn parent(&self, id: Id) -> Option<Id> {
        (id != ROOT).then(|| self.nodes[id as usize].parent)
    }

    pub fn kids(&self, id: Id) -> &[Id] {
        &self.nodes[id as usize].children
    }

    pub fn expanded(&self, id: Id) -> bool {
        self.nodes[id as usize].expanded
    }

    pub fn set_expanded(&mut self, id: Id, expanded: bool) {
        self.nodes[id as usize].expanded = expanded;
    }

    /// Resolve a path to its node by walking one name per level from the root.
    pub fn lookup(&self, path: &Path) -> Option<Id> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let mut cur = ROOT;
        for comp in rel.components() {
            match comp {
                Component::Normal(name) => cur = self.find_child(cur, name)?,
                _ => return None,
            }
        }
        Some(cur)
    }

    pub fn path_of(&self, id: Id) -> PathBuf {
        let mut names = Vec::new();
        let mut cur = id;
        while cur != ROOT {
            let n = &self.nodes[cur as usize];
            names.push(&*n.name);
            cur = n.parent;
        }
        let mut p = self.root.clone();
        p.extend(names.into_iter().rev());
        p
    }

    // ---- path-level access ------------------------------------------------------------

    pub fn size(&self, path: &Path) -> Option<u64> {
        self.lookup(path).map(|id| self.node_size(id))
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.lookup(path).is_some_and(|id| self.node_is_dir(id))
    }

    #[cfg(test)]
    pub fn contains(&self, path: &Path) -> bool {
        self.lookup(path).is_some()
    }

    pub fn total_size(&self) -> u64 {
        self.nodes[ROOT as usize].size
    }

    pub fn total_files(&self) -> u64 {
        self.nodes[ROOT as usize].files
    }

    pub fn total_dirs(&self) -> usize {
        self.dir_count
    }

    pub fn scan_errors(&self) -> u64 {
        self.scan_errors
    }

    /// Mount points and excluded paths left out of the tree.
    pub fn skipped(&self) -> &[PathBuf] {
        &self.skipped
    }

    /// Scan work left: directories not yet watched, watched but not yet read, and the
    /// one being read right now.
    pub fn pending_len(&self) -> usize {
        self.pending.len() + self.ready.len() + usize::from(self.reading.is_some())
    }

    pub fn in_scope(&self, path: &Path) -> bool {
        path.starts_with(&self.root) && !self.scope.excludes.iter().any(|e| path.starts_with(e))
    }

    /// Take up to `max` directories that still need a watch. Hand them back through
    /// [`Tree::mark_ready`] once they are watched.
    pub fn take_pending(&mut self, max: usize) -> Vec<PathBuf> {
        let n = self.pending.len().min(max);
        self.pending.split_off(self.pending.len() - n)
    }

    /// Queue watched directories for reading.
    pub fn mark_ready(&mut self, dirs: Vec<PathBuf>) {
        self.ready.extend(dirs);
    }

    /// Read watched directories until they are all done (true) or `deadline` passes
    /// (false). A directory can be left half-read and resumed on the next call, because
    /// one directory alone can be huge: /nix/store holds ~100k entries.
    #[instrument(skip_all, fields(peer = "filesystem"))]
    pub fn read_some(&mut self, deadline: Option<Instant>) -> bool {
        const CHECK_EVERY: usize = 64;
        loop {
            if let Some((dir, id, mut entries)) = self.reading.take() {
                let mut n = 0usize;
                loop {
                    // Ids are reused, so confirm the path still names the same directory
                    // before adding to it (it may have been deleted or moved meanwhile).
                    if n % CHECK_EVERY == 0 {
                        if self.lookup(&dir) != Some(id) {
                            debug!(dir = %dir.display(), "directory removed or replaced mid-read, abandoning it");
                            break;
                        }
                        if n > 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                            self.reading = Some((dir, id, entries));
                            return false;
                        }
                    }
                    let Some(entry) = entries.next() else { break };
                    self.add_entry(id, &dir, entry);
                    n += 1;
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return false;
            }
            let Some(dir) = self.ready.pop() else { return true };
            let Some(id) = self.lookup(&dir).filter(|&id| self.node_is_dir(id)) else {
                debug!(dir = %dir.display(), "directory was removed before it was read, skipping");
                continue;
            };
            match fs::read_dir(&dir) {
                Ok(rd) => self.reading = Some((dir, id, rd)),
                Err(e) => {
                    self.scan_errors += 1;
                    warn!(dir = %dir.display(), error = %e, "skipping unreadable directory");
                }
            }
        }
    }

    /// Count one directory entry. Files are added, subdirectories are queued for their
    /// own watch and read.
    fn add_entry(&mut self, dir_id: Id, dir: &Path, entry: io::Result<fs::DirEntry>) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                self.scan_errors += 1;
                warn!(dir = %dir.display(), error = %e, "skipping unreadable entry");
                return;
            }
        };
        let name = entry.file_name();
        // DirEntry::metadata does not follow symlinks, so a link counts as its own
        // few bytes, never as its target (which may be outside the root, or a loop).
        match entry.metadata() {
            Ok(m) if m.is_dir() => {
                let path = entry.path();
                if self.admit_dir(&path, &m) {
                    self.ensure_child_dir(dir_id, &name, path);
                }
            }
            Ok(m) => self.set_child_file(dir_id, &name, m.len()),
            Err(e) => {
                self.scan_errors += 1;
                warn!(path = %entry.path().display(), error = %e, "skipping entry that vanished or cannot be stat'd");
            }
        }
    }

    /// Whether a directory found on disk belongs in the tree.
    fn admit_dir(&mut self, path: &Path, meta: &fs::Metadata) -> bool {
        if let Some(dev) = self.scope.one_filesystem
            && meta.dev() != dev
        {
            info!(path = %path.display(), "skipping mount point because it is on another filesystem (pass --cross-filesystems to include it)");
            self.skipped.push(path.to_path_buf());
            return false;
        }
        if !self.in_scope(path) {
            info!(path = %path.display(), "skipping excluded path");
            self.skipped.push(path.to_path_buf());
            return false;
        }
        true
    }

    /// Throw the tree away and queue the root again, used when the kernel's event queue
    /// overflowed and incremental updates can no longer be trusted.
    #[instrument(skip(self), fields(root = %self.root.display()))]
    pub fn reset(&mut self) -> Change {
        let before = self.total_size();
        *self = Tree::new(self.root.clone(), self.scope.clone());
        Change {
            kind: ChangeKind::Rescanned,
            path: self.root.clone(),
            to: None,
            delta: -(before as i64),
            size: 0,
        }
    }

    /// Bring one path in line with what is on disk and describe what changed, if anything.
    ///
    /// This is idempotent, which is what lets the event loop coalesce bursts of events for
    /// the same path. A new directory comes back as `Created` with only its own entry
    /// added: its contents are queued, and the caller fills in the size once they are read.
    #[instrument(level = "debug", skip(self), fields(path = %path.display()), ret)]
    pub fn reconcile(&mut self, path: &Path) -> Option<Change> {
        if !self.in_scope(path) {
            debug!("ignoring path outside root or excluded");
            return None;
        }
        let old = self.size(path);
        let was_dir = self.is_dir(path);

        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let (bytes, _) = self.remove_path(path)?;
                Some(Change { kind: ChangeKind::Deleted, path: path.into(), to: None, delta: -(bytes as i64), size: bytes })
            }
            Err(e) => {
                warn!(error = %e, "could not stat path, leaving tree unchanged for it");
                None
            }
            Ok(meta) if meta.is_dir() => {
                if was_dir {
                    // A directory's own metadata changed. Its children report their own
                    // events, so there is nothing to recount here.
                    debug!("known directory touched, children report themselves");
                    return None;
                }
                if !self.admit_dir(path, &meta) {
                    return None;
                }
                if old.is_some() {
                    debug!("file was replaced by a directory");
                    self.remove_path(path);
                }
                self.ensure_dir(path);
                Some(Change {
                    kind: ChangeKind::Created,
                    path: path.into(),
                    to: None,
                    delta: -(old.unwrap_or(0) as i64),
                    size: 0,
                })
            }
            Ok(meta) => {
                let new = meta.len();
                if was_dir {
                    debug!("directory was replaced by a file");
                    self.remove_path(path);
                }
                self.set_file(path, new);
                let old_bytes = if was_dir { None } else { old };
                let kind = match old_bytes {
                    None => ChangeKind::Created,
                    Some(o) if new > o => ChangeKind::Grew,
                    Some(o) if new < o => ChangeKind::Shrank,
                    Some(_) => return None,
                };
                Some(Change {
                    kind,
                    path: path.into(),
                    to: None,
                    delta: new as i64 - old.unwrap_or(0) as i64,
                    size: new,
                })
            }
        }
    }

    /// Apply a rename the watcher paired up. Ends of the move outside the root degrade to
    /// a plain create or delete. A moved directory is queued for re-reading (and
    /// re-watching, since inotify drops the watches of a moved subtree's old paths).
    #[instrument(level = "debug", skip(self), fields(from = %from.display(), to = %to.display()), ret)]
    pub fn rename(&mut self, from: &Path, to: &Path) -> Option<Change> {
        if !self.in_scope(from) {
            debug!("source outside root, treating as a create");
            return self.reconcile(to);
        }
        if !self.in_scope(to) {
            debug!("destination outside root, treating as a delete");
            return self.reconcile(from);
        }
        let Some((moved_bytes, _)) = self.remove_path(from) else {
            debug!("source was never seen, treating as a create");
            return self.reconcile(to);
        };

        // A rename over an existing file (the usual atomic-save pattern) drops the old
        // file's bytes from the total.
        let replaced = self.remove_path(to).map(|(b, _)| b).unwrap_or(0);
        match fs::symlink_metadata(to) {
            Ok(meta) if meta.is_dir() => {
                self.ensure_dir(to);
            }
            Ok(meta) => self.set_file(to, meta.len()),
            Err(e) => debug!(error = %e, "destination already gone again, the next event will settle it"),
        }
        Some(Change {
            kind: ChangeKind::Moved,
            path: from.into(),
            to: Some(to.into()),
            delta: -(replaced as i64),
            size: moved_bytes,
        })
    }

    /// Read everything pending without watching it. Tests and one-shot use only.
    #[cfg(test)]
    pub fn scan_all(&mut self) {
        while self.pending_len() > 0 {
            let batch = self.take_pending(usize::MAX);
            self.mark_ready(batch);
            self.read_some(None);
        }
    }

    // ---- arena plumbing ---------------------------------------------------------------

    fn key(hasher: &RandomState, parent: Id, name: &OsStr) -> u64 {
        hasher.hash_one((parent, name))
    }

    fn find_child(&self, parent: Id, name: &OsStr) -> Option<Id> {
        let h = Self::key(&self.hasher, parent, name);
        self.index
            .find(h, |&id| {
                let n = &self.nodes[id as usize];
                n.parent == parent && &*n.name == name
            })
            .copied()
    }

    fn insert_child(&mut self, parent: Id, name: &OsStr, is_dir: bool, size: u64) -> Id {
        let node = Node {
            name: name.into(),
            parent,
            slot: self.nodes[parent as usize].children.len() as u32,
            size,
            files: 0,
            children: Vec::new(),
            is_dir,
            expanded: false,
        };
        let id = match self.free.pop() {
            Some(id) => {
                self.nodes[id as usize] = node;
                id
            }
            None => {
                self.nodes.push(node);
                (self.nodes.len() - 1) as Id
            }
        };
        self.nodes[parent as usize].children.push(id);
        let h = Self::key(&self.hasher, parent, name);
        let Tree { index, nodes, hasher, .. } = self;
        index.insert_unique(h, id, |&i| {
            let n = &nodes[i as usize];
            Self::key(hasher, n.parent, &n.name)
        });
        if is_dir {
            self.dir_count += 1;
        }
        id
    }

    fn unindex(&mut self, id: Id) {
        let n = &self.nodes[id as usize];
        let h = Self::key(&self.hasher, n.parent, &n.name);
        if let Ok(entry) = self.index.find_entry(h, |&i| i == id) {
            entry.remove();
        }
    }

    /// Detach a node from its parent and free it and everything below it. Returns the
    /// bytes and file count that went with it. Ancestors are not adjusted.
    fn free_subtree(&mut self, id: Id) -> (u64, u64) {
        let n = &self.nodes[id as usize];
        let totals = if n.is_dir { (n.size, n.files) } else { (n.size, 1) };
        let (parent, slot) = (n.parent, n.slot as usize);

        self.unindex(id);
        let siblings = &mut self.nodes[parent as usize].children;
        siblings.swap_remove(slot);
        if let Some(&moved) = siblings.get(slot) {
            self.nodes[moved as usize].slot = slot as u32;
        }

        let mut stack = vec![id];
        while let Some(x) = stack.pop() {
            let children = std::mem::take(&mut self.nodes[x as usize].children);
            for c in children {
                self.unindex(c);
                stack.push(c);
            }
            let node = &mut self.nodes[x as usize];
            if node.is_dir {
                self.dir_count -= 1;
            }
            node.name = OsStr::new("").into();
            node.size = 0;
            node.files = 0;
            self.free.push(x);
        }
        totals
    }

    fn adjust_ancestors(&mut self, start: Id, dsize: i64, dfiles: i64) {
        let mut cur = start;
        loop {
            let n = &mut self.nodes[cur as usize];
            n.size = n.size.saturating_add_signed(dsize);
            n.files = n.files.saturating_add_signed(dfiles);
            if cur == ROOT {
                break;
            }
            cur = n.parent;
        }
    }

    fn remove_id(&mut self, id: Id) -> (u64, u64) {
        let parent = self.nodes[id as usize].parent;
        let (bytes, files) = self.free_subtree(id);
        self.adjust_ancestors(parent, -(bytes as i64), -(files as i64));
        (bytes, files)
    }

    fn ensure_child_dir(&mut self, parent: Id, name: &OsStr, path: PathBuf) -> Id {
        match self.find_child(parent, name) {
            Some(id) if self.node_is_dir(id) => id,
            existing => {
                if let Some(file) = existing {
                    debug!(path = %path.display(), "file was replaced by a directory");
                    self.remove_id(file);
                }
                let id = self.insert_child(parent, name, true, 0);
                self.pending.push(path);
                id
            }
        }
    }

    fn ensure_dir(&mut self, path: &Path) -> Option<Id> {
        if path == self.root {
            return Some(ROOT);
        }
        if !path.starts_with(&self.root) {
            return None;
        }
        let parent = self.ensure_dir(path.parent()?)?;
        Some(self.ensure_child_dir(parent, path.file_name()?, path.to_path_buf()))
    }

    fn set_child_file(&mut self, parent: Id, name: &OsStr, size: u64) {
        match self.find_child(parent, name) {
            Some(id) if !self.node_is_dir(id) => {
                let old = std::mem::replace(&mut self.nodes[id as usize].size, size);
                self.adjust_ancestors(parent, size as i64 - old as i64, 0);
            }
            existing => {
                if let Some(dir) = existing {
                    debug!(name = ?name, "directory was replaced by a file");
                    self.remove_id(dir);
                }
                self.insert_child(parent, name, false, size);
                self.adjust_ancestors(parent, size as i64, 1);
            }
        }
    }

    fn set_file(&mut self, path: &Path, size: u64) {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return };
        if let Some(pid) = self.ensure_dir(parent) {
            self.set_child_file(pid, name, size);
        }
    }

    /// Drop a file or a whole subtree. Returns the bytes and file count removed.
    fn remove_path(&mut self, path: &Path) -> Option<(u64, u64)> {
        let id = self.lookup(path)?;
        if id == ROOT {
            warn!("refusing to remove the watched root itself");
            return None;
        }
        Some(self.remove_id(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn write(p: &Path, n: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; n]).unwrap();
    }

    fn scanned(root: &Path) -> Tree {
        let mut t = Tree::new(root.to_path_buf(), Scope::default());
        t.scan_all();
        t
    }

    #[test]
    fn scan_aggregates_sizes_and_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        write(&r.join("a/b/one"), 100);
        write(&r.join("a/two"), 50);
        write(&r.join("three"), 7);
        let t = scanned(r);
        assert_eq!(t.total_size(), 157);
        assert_eq!(t.total_files(), 3);
        assert_eq!(t.size(&r.join("a")), Some(150));
        assert_eq!(t.size(&r.join("a/b")), Some(100));
        assert_eq!(t.pending_len(), 0);
    }

    #[test]
    fn scan_slices_hand_out_every_directory_once() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        for i in 0..10 {
            write(&r.join(format!("d{i}/sub/f")), 1);
        }
        let mut t = Tree::new(r.to_path_buf(), Scope::default());
        let mut seen = Vec::new();
        loop {
            let batch = t.take_pending(3);
            if batch.is_empty() {
                break;
            }
            seen.extend(batch.iter().cloned());
            t.mark_ready(batch);
            assert!(t.read_some(None));
        }
        let unique: HashSet<_> = seen.iter().collect();
        assert_eq!(seen.len(), 21, "root + 10 dirs + 10 subdirs");
        assert_eq!(unique.len(), seen.len());
        assert_eq!(t.total_files(), 10);
    }

    #[test]
    fn a_read_can_pause_inside_a_large_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        for i in 0..1000 {
            write(&r.join(format!("f{i}")), 1);
        }
        let mut t = Tree::new(r.to_path_buf(), Scope::default());
        let batch = t.take_pending(10);
        t.mark_ready(batch);
        // An already-passed deadline stops after the first check, mid-directory.
        assert!(!t.read_some(Some(Instant::now())));
        assert!(t.total_files() < 1000);
        assert_eq!(t.pending_len(), 1, "the half-read directory still counts as work");
        assert!(t.read_some(None));
        assert_eq!(t.total_files(), 1000);
    }

    #[test]
    fn arena_stays_consistent_through_removal_and_id_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        for i in 0..50 {
            write(&r.join(format!("d/f{i}")), i + 1);
        }
        write(&r.join("d/sub/deep/x"), 1000);
        let mut t = scanned(r);
        let dirs_before = t.total_dirs();

        // Remove every third file and the nested dir, so swap_remove moves siblings
        // around and the freed ids pile up.
        for i in (0..50).step_by(3) {
            fs::remove_file(r.join(format!("d/f{i}"))).unwrap();
            t.reconcile(&r.join(format!("d/f{i}")));
        }
        fs::remove_dir_all(r.join("d/sub")).unwrap();
        t.reconcile(&r.join("d/sub"));
        assert_eq!(t.total_dirs(), dirs_before - 2);
        assert!(t.lookup(&r.join("d/sub/deep/x")).is_none());

        // New entries reuse freed ids and must not be confused with the old ones.
        for i in 0..10 {
            write(&r.join(format!("d/new{i}")), 7);
            t.reconcile(&r.join(format!("d/new{i}")));
        }

        let d = t.lookup(&r.join("d")).unwrap();
        for (slot, &kid) in t.kids(d).iter().enumerate() {
            assert_eq!(t.nodes[kid as usize].slot as usize, slot, "slot out of sync");
            assert_eq!(t.lookup(&t.path_of(kid)), Some(kid), "index out of sync");
        }
        let expected: u64 = (0..50).filter(|i| i % 3 != 0).map(|i| i + 1).sum::<u64>() + 70;
        assert_eq!(t.total_size(), expected);
        assert_eq!(t.size(&r.join("d")), Some(expected));
        assert_eq!(t.total_files(), (50 - 17) + 10);
    }

    #[test]
    fn excluded_paths_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        write(&r.join("keep/f"), 5);
        write(&r.join("skip/deep/f"), 500);
        let scope = Scope { one_filesystem: None, excludes: vec![r.join("skip")] };
        let mut t = Tree::new(r.to_path_buf(), scope);
        t.scan_all();
        assert_eq!(t.total_size(), 5);
        assert_eq!(t.skipped(), &[r.join("skip")]);
        assert_eq!(t.reconcile(&r.join("skip/deep/f")), None);
    }

    #[test]
    fn reconcile_reports_create_grow_shrink_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        let mut t = scanned(r);
        let f = r.join("d/f");

        write(&f, 10);
        let c = t.reconcile(&f).unwrap();
        assert_eq!((c.kind, c.delta), (ChangeKind::Created, 10));
        assert_eq!(t.size(&r.join("d")), Some(10));

        write(&f, 30);
        assert_eq!(t.reconcile(&f).unwrap().kind, ChangeKind::Grew);
        write(&f, 5);
        let c = t.reconcile(&f).unwrap();
        assert_eq!((c.kind, c.delta), (ChangeKind::Shrank, -25));
        assert_eq!(t.reconcile(&f), None, "unchanged size is not a change");

        fs::remove_file(&f).unwrap();
        let c = t.reconcile(&f).unwrap();
        assert_eq!((c.kind, c.delta), (ChangeKind::Deleted, -5));
        assert_eq!(t.total_size(), 0);
        assert_eq!(t.total_files(), 0);
    }

    #[test]
    fn new_directory_is_queued_then_read_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        let mut t = scanned(r);
        write(&r.join("new/x/1"), 4);
        write(&r.join("new/2"), 6);
        let c = t.reconcile(&r.join("new")).unwrap();
        assert_eq!(c.kind, ChangeKind::Created);
        assert_eq!(t.pending_len(), 1);
        t.scan_all();
        assert_eq!(t.size(&r.join("new")), Some(10));
        assert_eq!(t.total_files(), 2);
        // A later event for a file the scan already counted must not double it.
        assert_eq!(t.reconcile(&r.join("new/2")), None);
        assert_eq!(t.total_size(), 10);
    }

    #[test]
    fn deleting_a_directory_removes_its_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        write(&r.join("gone/a/1"), 4);
        write(&r.join("gone/2"), 6);
        write(&r.join("keep"), 1);
        let mut t = scanned(r);
        fs::remove_dir_all(r.join("gone")).unwrap();
        let c = t.reconcile(&r.join("gone")).unwrap();
        assert_eq!((c.kind, c.delta), (ChangeKind::Deleted, -10));
        assert_eq!((t.total_size(), t.total_files()), (1, 1));
        assert!(!t.contains(&r.join("gone/a/1")));
    }

    #[test]
    fn rename_moves_bytes_between_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        write(&r.join("src/sub/f"), 40);
        fs::create_dir(r.join("dst")).unwrap();
        let mut t = scanned(r);

        fs::rename(r.join("src/sub"), r.join("dst/sub")).unwrap();
        let c = t.rename(&r.join("src/sub"), &r.join("dst/sub")).unwrap();
        assert_eq!((c.kind, c.delta, c.size), (ChangeKind::Moved, 0, 40));
        t.scan_all();
        assert_eq!(t.size(&r.join("src")), Some(0));
        assert_eq!(t.size(&r.join("dst")), Some(40));
        assert!(t.contains(&r.join("dst/sub/f")));
        assert_eq!(t.total_files(), 1);
    }

    #[test]
    fn rename_over_existing_file_drops_replaced_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        write(&r.join(".tmp"), 12);
        write(&r.join("target"), 100);
        let mut t = scanned(r);
        fs::rename(r.join(".tmp"), r.join("target")).unwrap();
        let c = t.rename(&r.join(".tmp"), &r.join("target")).unwrap();
        assert_eq!(c.delta, -100);
        assert_eq!((t.total_size(), t.total_files()), (12, 1));
    }
}

#[cfg(test)]
mod mem {
    use super::*;

    fn rss_kb() -> u64 {
        let s = fs::read_to_string("/proc/self/status").unwrap();
        s.lines().find(|l| l.starts_with("VmRSS:")).unwrap().split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Bytes per entry for a big real tree, without watches. Run with
    /// `DULIVE_MEM_ROOT=/nix/store cargo test --release mem -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bytes_per_entry() {
        let root = PathBuf::from(std::env::var("DULIVE_MEM_ROOT").unwrap_or("/nix/store".into()));
        let before = rss_kb();
        let mut t = Tree::new(root, Scope::default());
        t.scan_all();
        let after = rss_kb();
        let entries = t.total_files() + t.total_dirs() as u64;
        println!(
            "entries={entries} files={} dirs={} rss_delta_mb={} bytes_per_entry={}",
            t.total_files(),
            t.total_dirs(),
            (after - before) / 1024,
            (after - before) * 1024 / entries
        );
    }
}
