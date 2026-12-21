//! Application state: turns raw watcher events into [`Change`]s, keeps the event log and
//! row flashes, and handles keys.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use notify::{
    ErrorKind as NotifyErrorKind, Event, EventKind, PathOp, RecommendedWatcher, Watcher,
    event::{ModifyKind, RenameMode},
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tracing::{debug, error, info, info_span, instrument, warn};

use crate::model::{Change, ChangeKind, Id, ROOT, Tree};

/// How long a changed row stays highlighted.
pub const FLASH: Duration = Duration::from_secs(2);
/// How long a rename source waits for its destination before it counts as a delete.
const RENAME_WAIT: Duration = Duration::from_millis(100);
const LOG_CAP: usize = 1000;
/// Directories watched and read per slice. One `update_paths` round trip covers them all.
const SCAN_SLICE: usize = 256;

#[derive(Debug, Clone, Copy)]
pub struct Flash {
    pub at: Instant,
    pub kind: ChangeKind,
    pub delta: i64,
}

#[derive(Debug)]
pub struct LogLine {
    pub time: String,
    pub change: Change,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Size,
    Name,
}

#[derive(Debug)]
pub struct VisibleRow {
    pub id: Id,
    /// `tree`-style guide lines leading up to this entry, e.g. `│   ├── `.
    pub prefix: String,
    pub is_dir: bool,
    pub expanded: bool,
}

#[derive(Debug)]
struct PendingFrom {
    tracker: Option<usize>,
    path: PathBuf,
    at: Instant,
}

pub struct App {
    pub tree: Tree,
    pub selected: PathBuf,
    /// First tree row on screen. Kept here so scrolling is stable between frames.
    pub scroll: usize,
    pub sort: Sort,
    pub show_log: bool,
    pub icons: crate::icons::IconSet,
    pub log: VecDeque<LogLine>,
    pub flashes: HashMap<PathBuf, Flash>,
    pub status: Option<String>,
    pub events_per_sec: u64,
    pub quit: bool,
    pub dirty: bool,
    /// True while the initial (or post-overflow) scan is still filling the tree. Watcher
    /// events wait in their channel until it finishes, so a half-read tree never
    /// produces bogus "created" lines.
    pub scanning: bool,
    pub scan_started: Instant,
    /// Trace ID of the current scan. Every slice of one scan shares it, so the flow view
    /// shows a scan as one trace. A rescan after overflow gets a new one.
    pub scan_trace: String,
    /// The in-app topology and trace view of dulive's own telemetry, when logging set one up.
    pub flow: Option<flowmap::FlowView>,
    /// Whether the flow view replaces the tree on screen.
    pub show_flow: bool,
    last_flow_draw: Instant,
    /// Directories that have no inotify watch (limit hit, or the add failed).
    pub unwatched: u64,
    watcher: Option<RecommendedWatcher>,
    watch_limit_hit: bool,
    pending: Vec<PendingFrom>,
    /// Paths to reconcile at the end of this batch, kept in first-seen order.
    queued: Vec<PathBuf>,
    queued_set: HashSet<PathBuf>,
    rate_window_start: Instant,
    rate_count: u64,
}

impl App {
    pub fn new(tree: Tree, watcher: Option<RecommendedWatcher>) -> Self {
        let root = tree.root().to_path_buf();
        Self {
            scanning: true,
            scan_started: Instant::now(),
            scan_trace: "scan-initial".into(),
            flow: None,
            show_flow: false,
            last_flow_draw: Instant::now(),
            unwatched: 0,
            watcher,
            watch_limit_hit: false,
            selected: root,
            tree,
            scroll: 0,
            sort: Sort::Size,
            show_log: true,
            icons: crate::icons::IconSet::Nerd,
            log: VecDeque::new(),
            flashes: HashMap::new(),
            status: None,
            events_per_sec: 0,
            quit: false,
            dirty: true,
            pending: Vec::new(),
            queued: Vec::new(),
            queued_set: HashSet::new(),
            rate_window_start: Instant::now(),
            rate_count: 0,
        }
    }

    /// Apply one drained batch of watcher output.
    #[instrument(skip_all, fields(trace_id = %batch_id, events = events.len()))]
    pub fn apply_fs(&mut self, events: Vec<notify::Result<Event>>, batch_id: &str) {
        let started = Instant::now();
        let changes_before = self.log.len();
        self.rate_count += events.len() as u64;

        for res in events {
            let ev = match res {
                Ok(ev) => ev,
                Err(e) => {
                    self.on_watch_error(e);
                    continue;
                }
            };
            if ev.need_rescan() {
                warn!("kernel event queue overflowed, rescanning because incremental state can no longer be trusted");
                self.queued.clear();
                self.queued_set.clear();
                self.pending.clear();
                let change = self.tree.reset();
                self.scanning = true;
                self.scan_started = Instant::now();
                self.scan_trace = format!("{batch_id}-rescan");
                info!(scan_trace = %self.scan_trace, "rescan gets its own trace ID");
                self.record(change);
                // The rest of this batch describes a tree we just threw away.
                break;
            }
            match ev.kind {
                EventKind::Access(_) => {}
                EventKind::Modify(ModifyKind::Name(mode)) => {
                    // Renames are order-sensitive, so settle earlier writes first.
                    self.flush_queued();
                    self.on_rename(mode, ev.tracker(), ev.paths);
                }
                _ => {
                    for p in ev.paths {
                        if self.queued_set.insert(p.clone()) {
                            self.queued.push(p);
                        }
                    }
                }
            }
        }
        self.flush_queued();
        info!(
            changes = self.log.len().saturating_sub(changes_before),
            took_us = started.elapsed().as_micros() as u64,
            "applied batch"
        );
    }

    fn on_rename(&mut self, mode: RenameMode, tracker: Option<usize>, paths: Vec<PathBuf>) {
        let now = Instant::now();
        match (mode, paths.as_slice()) {
            (RenameMode::From, [p]) => {
                debug!(path = %p.display(), ?tracker, "rename source, waiting for its destination");
                self.pending.push(PendingFrom { tracker, path: p.clone(), at: now });
            }
            (RenameMode::To, [p]) => {
                let paired = tracker.is_some() && self.pending.iter().any(|f| f.tracker == tracker);
                if paired {
                    debug!(path = %p.display(), ?tracker, "rename destination, the Both event will carry the move");
                } else {
                    debug!(path = %p.display(), "rename destination with no source in the tree, treating as a create");
                    self.reconcile(p);
                }
            }
            (RenameMode::Both, [from, to]) => {
                self.pending.retain(|f| f.tracker != tracker || tracker.is_none());
                if let Some(c) = self.tree.rename(from, to) {
                    self.settle(c);
                }
            }
            (mode, paths) => {
                debug!(?mode, n = paths.len(), "unpaired rename shape, reconciling each path");
                for p in paths.to_vec() {
                    self.reconcile(&p);
                }
            }
        }
    }

    fn on_watch_error(&mut self, e: notify::Error) {
        error!(error = %e, paths = ?e.paths, "watcher reported an error");
        self.status = Some(match e.kind {
            NotifyErrorKind::MaxFilesWatch => {
                "inotify watch limit reached – raise fs.inotify.max_user_watches".into()
            }
            _ => format!("watch error: {e}"),
        });
        self.dirty = true;
    }

    fn flush_queued(&mut self) {
        let queued = std::mem::take(&mut self.queued);
        self.queued_set.clear();
        for p in queued {
            self.reconcile(&p);
        }
    }

    fn reconcile(&mut self, path: &Path) {
        if let Some(c) = self.tree.reconcile(path) {
            self.settle(c);
        }
    }

    /// Finish off a change before logging it. A new or moved directory only has its own
    /// entry so far, so watch and read its contents now, then report the real size.
    fn settle(&mut self, mut change: Change) {
        if self.tree.pending_len() > 0 {
            self.pump(None);
            if change.kind == ChangeKind::Created && self.tree.is_dir(&change.path) {
                let size = self.tree.size(&change.path).unwrap_or(0);
                change.size = size;
                change.delta += size as i64;
            }
        }
        self.record(change);
    }

    /// Watch and read pending directories until the queue is empty or `budget` runs
    /// out. Returns how many directories were newly watched.
    pub fn pump(&mut self, budget: Option<Duration>) -> usize {
        let started = Instant::now();
        let deadline = budget.map(|b| started + b);
        let mut watched = 0;
        loop {
            // Finish reading what is already watched before watching more, so the queue
            // of watched-but-unread directories stays short.
            if !self.tree.read_some(deadline) {
                break;
            }
            let batch = self.tree.take_pending(SCAN_SLICE);
            if batch.is_empty() {
                break;
            }
            // Watch first, then read: anything created after the read is reported by the
            // watch, anything created before it is seen by the read.
            self.watch(&batch);
            watched += batch.len();
            self.tree.mark_ready(batch);
        }
        self.dirty = true;
        debug!(watched, remaining = self.tree.pending_len(), took_us = started.elapsed().as_micros() as u64, "scan slice done");
        watched
    }

    #[instrument(skip_all, fields(peer = "inotify", dirs = dirs.len()))]
    fn watch(&mut self, dirs: &[PathBuf]) {
        let Some(w) = self.watcher.as_mut().filter(|_| !self.watch_limit_hit) else {
            self.unwatched += dirs.len() as u64;
            return;
        };
        let mut ops: Vec<PathOp> = dirs.iter().map(|d| PathOp::watch_non_recursive(d.clone())).collect();
        while let Err(e) = w.update_paths(ops) {
            let failed = e.origin.as_ref().map(|o| o.as_path().display().to_string()).unwrap_or_default();
            if matches!(e.source.kind, NotifyErrorKind::MaxFilesWatch) {
                self.unwatched += 1 + e.remaining.len() as u64;
                self.watch_limit_hit = true;
                error!(path = %failed, "inotify watch limit reached, the rest of the tree is scanned once but not watched");
                self.status = Some(
                    "inotify watch limit reached – some dirs are not live; raise fs.inotify.max_user_watches".into(),
                );
                return;
            }
            // Usually a directory that vanished or that we may not read. Skip just that one.
            debug!(path = %failed, error = %e.source, "could not watch directory, skipping it");
            self.unwatched += 1;
            ops = e.remaining;
            if ops.is_empty() {
                return;
            }
        }
    }

    /// Called every loop iteration while scanning. Returns true once the scan is done.
    pub fn scan_step(&mut self, budget: Duration) -> bool {
        let _slice = info_span!("scan_slice", trace_id = %self.scan_trace).entered();
        self.pump(Some(budget));
        if self.tree.pending_len() == 0 {
            self.scanning = false;
            info!(
                took_ms = self.scan_started.elapsed().as_millis() as u64,
                bytes = self.tree.total_size(),
                files = self.tree.total_files(),
                dirs = self.tree.total_dirs(),
                unwatched = self.unwatched,
                skipped = self.tree.skipped().len(),
                errors = self.tree.scan_errors(),
                "scan finished, applying queued watcher events"
            );
            return true;
        }
        false
    }

    /// Housekeeping run every loop iteration: expire rename sources, flashes and the
    /// events-per-second window.
    pub fn tick(&mut self, now: Instant) {
        let (expired, waiting): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.pending).into_iter().partition(|f| now - f.at >= RENAME_WAIT);
        self.pending = waiting;
        for f in expired {
            debug!(path = %f.path.display(), tracker = ?f.tracker, "rename source never paired, so it left the tree");
            self.reconcile(&f.path);
        }

        let before = self.flashes.len();
        self.flashes.retain(|_, f| now - f.at < FLASH);
        if self.flashes.len() != before || !self.flashes.is_empty() {
            self.dirty = true;
        }

        // The flow view's data changes without any event dulive itself watches, so redraw
        // it on a timer while it is open (4 fps is enough for per-second rates).
        if self.show_flow && now - self.last_flow_draw >= Duration::from_millis(250) {
            self.last_flow_draw = now;
            self.dirty = true;
        }

        if now - self.rate_window_start >= Duration::from_secs(1) {
            if self.events_per_sec != self.rate_count {
                self.dirty = true;
            }
            self.events_per_sec = self.rate_count;
            self.rate_count = 0;
            self.rate_window_start = now;
        }
    }

    fn record(&mut self, change: Change) {
        let now = Instant::now();
        match change.kind {
            ChangeKind::Moved => {
                let to = change.to.clone().unwrap_or_else(|| change.path.clone());
                self.flash(&to, ChangeKind::Moved, change.delta, now);
                // Shared ancestors net out to `delta` (non-zero only when the move
                // overwrote something).
                self.flash_ancestors(&change.path, -(change.size as i64), now);
                self.flash_ancestors(&to, change.size as i64 + change.delta, now);
            }
            ChangeKind::Deleted => {
                self.flashes.remove(&change.path);
                self.flash_ancestors(&change.path, change.delta, now);
            }
            ChangeKind::Rescanned => {}
            kind => {
                self.flash(&change.path, kind, change.delta, now);
                self.flash_ancestors(&change.path, change.delta, now);
            }
        }
        let time = jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string();
        self.log.push_front(LogLine { time, change });
        self.log.truncate(LOG_CAP);
        self.dirty = true;
    }

    fn flash(&mut self, path: &Path, kind: ChangeKind, delta: i64, now: Instant) {
        let f = self.flashes.entry(path.to_path_buf()).or_insert(Flash { at: now, kind, delta: 0 });
        f.delta += delta;
        f.kind = kind;
        f.at = now;
    }

    /// Directories flash by the net size change beneath them within the flash window.
    fn flash_ancestors(&mut self, path: &Path, delta: i64, now: Instant) {
        let root = self.tree.root().to_path_buf();
        let mut cur = path.parent();
        while let Some(d) = cur {
            if !d.starts_with(&root) {
                break;
            }
            let f = self.flashes.entry(d.to_path_buf()).or_insert(Flash { at: now, kind: ChangeKind::Moved, delta: 0 });
            f.delta += delta;
            f.kind = match f.delta {
                d if d > 0 => ChangeKind::Grew,
                d if d < 0 => ChangeKind::Shrank,
                _ => ChangeKind::Moved,
            };
            f.at = now;
            cur = d.parent();
        }
    }

    /// The tree flattened to the rows currently on screen. Works on ids so expanding a
    /// 100k-entry directory does not build 100k paths per frame.
    pub fn visible_rows(&self) -> Vec<VisibleRow> {
        let t = &self.tree;
        let mut rows = Vec::new();
        // Each entry carries its own guide prefix and the one its children inherit, the
        // same way `tree` draws: `├── ` / `│   ` for middle children, `└── ` / `    ` for
        // the last.
        let mut stack = vec![(ROOT, String::new(), String::new())];
        while let Some((id, prefix, child_prefix)) = stack.pop() {
            let is_dir = t.node_is_dir(id);
            let expanded = is_dir && t.expanded(id);
            if expanded {
                let mut kids = t.kids(id).to_vec();
                match self.sort {
                    Sort::Size => kids.sort_unstable_by(|&a, &b| {
                        t.node_size(b).cmp(&t.node_size(a)).then_with(|| t.name(a).cmp(t.name(b)))
                    }),
                    Sort::Name => kids.sort_unstable_by(|&a, &b| t.name(a).cmp(t.name(b))),
                }
                let last = kids.len().saturating_sub(1);
                // Reverse so the first child is popped first.
                for (i, k) in kids.into_iter().enumerate().rev() {
                    let (branch, carry) = if i == last { ("└── ", "    ") } else { ("├── ", "│   ") };
                    stack.push((k, format!("{child_prefix}{branch}"), format!("{child_prefix}{carry}")));
                }
            }
            rows.push(VisibleRow { id, prefix, is_dir, expanded });
        }
        rows
    }

    /// Index of the selected row, falling back to the nearest surviving ancestor when the
    /// selected entry was deleted or folded away.
    pub fn selected_index(&mut self, rows: &[VisibleRow]) -> usize {
        let mut cur = Some(self.selected.clone());
        while let Some(p) = cur.filter(|p| p.starts_with(self.tree.root())) {
            if let Some(id) = self.tree.lookup(&p)
                && let Some(i) = rows.iter().position(|r| r.id == id)
            {
                if p != self.selected {
                    debug!(from = %self.selected.display(), to = %p.display(), "selection vanished, moving to nearest ancestor");
                    self.selected = p;
                }
                return i;
            }
            cur = p.parent().map(Path::to_path_buf);
        }
        self.selected = self.tree.root().to_path_buf();
        0
    }

    #[instrument(skip(self, key), fields(trace_id = %action_id, key = ?key.code, mods = ?key.modifiers))]
    pub fn on_key(&mut self, key: KeyEvent, action_id: &str) {
        // Raw mode delivers Ctrl+C as a plain 'c' with a modifier, which would otherwise
        // hit the clear-log binding.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            info!("quit requested via ctrl+c");
            self.quit = true;
            return;
        }
        self.dirty = true;
        if self.show_flow {
            let used = self.flow.as_mut().is_some_and(|v| v.handle_key(key));
            if !used && matches!(key.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('t')) {
                self.show_flow = false;
                info!(key = ?key.code, "flow view closed because the view did not use the key");
            }
            return;
        }
        let rows = self.visible_rows();
        let idx = self.selected_index(&rows);
        let row = &rows[idx];
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                info!("quit requested");
                self.quit = true;
            }
            // Colemak h/n/e/i first, arrows always, qwerty-vim j/k/l as a courtesy.
            KeyCode::Down | KeyCode::Char('n') | KeyCode::Char('j') => self.select(&rows, idx.saturating_add(1)),
            KeyCode::Up | KeyCode::Char('e') | KeyCode::Char('k') => self.select(&rows, idx.saturating_sub(1)),
            KeyCode::PageDown => self.select(&rows, idx.saturating_add(20)),
            KeyCode::PageUp => self.select(&rows, idx.saturating_sub(20)),
            KeyCode::Home | KeyCode::Char('g') => self.select(&rows, 0),
            KeyCode::End | KeyCode::Char('G') => self.select(&rows, usize::MAX),
            KeyCode::Right | KeyCode::Char('i') | KeyCode::Char('l') | KeyCode::Enter if row.is_dir => {
                self.tree.set_expanded(row.id, true);
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if row.expanded && row.id != ROOT {
                    self.tree.set_expanded(row.id, false);
                } else if let Some(parent) = self.tree.parent(row.id) {
                    self.selected = self.tree.path_of(parent);
                }
            }
            KeyCode::Char('s') => {
                self.sort = match self.sort {
                    Sort::Size => Sort::Name,
                    Sort::Name => Sort::Size,
                };
                info!(sort = ?self.sort, "sort order changed");
            }
            KeyCode::Tab => {
                self.show_log = !self.show_log;
                info!(show_log = self.show_log, "event log toggled");
            }
            KeyCode::Char('c') => {
                self.log.clear();
                self.status = None;
            }
            KeyCode::Char('t') if self.flow.is_some() => {
                self.show_flow = true;
                info!("flow view opened");
            }
            _ => self.dirty = false,
        }
    }

    fn select(&mut self, rows: &[VisibleRow], idx: usize) {
        if let Some(r) = rows.get(idx.min(rows.len().saturating_sub(1))) {
            self.selected = self.tree.path_of(r.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Scope;
    use std::fs;

    fn rename_events(from: &Path, to: &Path, tracker: usize) -> Vec<notify::Result<Event>> {
        let mk = |mode, paths: Vec<&Path>| {
            let mut e = Event::new(EventKind::Modify(ModifyKind::Name(mode))).set_tracker(tracker);
            for p in paths {
                e = e.add_path(p.to_path_buf());
            }
            Ok(e)
        };
        vec![
            mk(RenameMode::From, vec![from]),
            mk(RenameMode::To, vec![to]),
            mk(RenameMode::Both, vec![from, to]),
        ]
    }

    #[test]
    fn rename_triplet_logs_one_move() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        fs::write(r.join("a"), [0u8; 9]).unwrap();
        let mut t = Tree::new(r.to_path_buf(), Scope::default());
        t.scan_all();
        let mut app = App::new(t, None);
        app.scanning = false;

        fs::rename(r.join("a"), r.join("b")).unwrap();
        app.apply_fs(rename_events(&r.join("a"), &r.join("b"), 7), "t");
        app.tick(Instant::now() + RENAME_WAIT * 2);

        assert_eq!(app.log.len(), 1, "{:?}", app.log);
        assert_eq!(app.log[0].change.kind, ChangeKind::Moved);
        assert_eq!(app.tree.size(&r.join("b")), Some(9));
    }

    #[test]
    fn unpaired_rename_source_becomes_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        fs::write(r.join("a"), [0u8; 9]).unwrap();
        let mut t = Tree::new(r.to_path_buf(), Scope::default());
        t.scan_all();
        let mut app = App::new(t, None);
        app.scanning = false;

        fs::remove_file(r.join("a")).unwrap();
        let ev = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .set_tracker(3)
            .add_path(r.join("a"));
        app.apply_fs(vec![Ok(ev)], "t");
        assert!(app.log.is_empty(), "should wait for a destination first");
        app.tick(Instant::now() + RENAME_WAIT * 2);
        assert_eq!(app.log[0].change.kind, ChangeKind::Deleted);
        assert_eq!(app.tree.total_size(), 0);
    }

    #[test]
    fn visible_rows_sorted_by_size_and_selection_survives_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        fs::create_dir(r.join("d")).unwrap();
        fs::write(r.join("d/x"), [0u8; 5]).unwrap();
        fs::write(r.join("big"), [0u8; 50]).unwrap();
        let mut t = Tree::new(r.to_path_buf(), Scope::default());
        t.scan_all();
        let mut app = App::new(t, None);
        app.scanning = false;
        let d = app.tree.lookup(&r.join("d")).unwrap();
        app.tree.set_expanded(d, true);

        let rows = app.visible_rows();
        let names: Vec<_> = rows.iter().map(|row| app.tree.path_of(row.id)).collect();
        assert_eq!(names, vec![r.to_path_buf(), r.join("big"), r.join("d"), r.join("d/x")]);
        let prefixes: Vec<_> = rows.iter().map(|r| r.prefix.as_str()).collect();
        assert_eq!(prefixes, vec!["", "├── ", "└── ", "    └── "]);

        app.selected = r.join("d/x");
        fs::remove_file(r.join("d/x")).unwrap();
        app.reconcile(&r.join("d/x"));
        let rows = app.visible_rows();
        let i = app.selected_index(&rows);
        assert_eq!(app.tree.path_of(rows[i].id), r.join("d"));
    }

    /// A real scan of a temp dir with a watcher, then the flow view rendered headlessly.
    #[test]
    fn flow_view_shows_scan_topology() {
        use ratatui::{Terminal, backend::TestBackend};
        use tracing_subscriber::layer::SubscriberExt;

        let tmp = tempfile::tempdir().unwrap();
        for d in ["a", "a/b", "c"] {
            fs::create_dir_all(tmp.path().join(d)).unwrap();
            fs::write(tmp.path().join(d).join("f.bin"), vec![0u8; 4096]).unwrap();
        }
        let (layer, flow) = flowmap::layer(&crate::topology());
        let sub = tracing_subscriber::registry().with(layer);
        let mut app = tracing::subscriber::with_default(sub, || {
            let watcher = notify::recommended_watcher(|_| {}).unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let mut app = App::new(Tree::new(root, Scope::default()), Some(watcher));
            app.scan_trace = "test-scan".into();
            let _run = tracing::info_span!("run").entered();
            while !app.scan_step(Duration::from_millis(40)) {}
            app.flow = Some(flowmap::FlowView::new(flow.clone()));
            app.on_key(KeyEvent::from(KeyCode::Char('t')), "test-key-1");
            app.on_key(KeyEvent::from(KeyCode::Char('i')), "test-key-2");
            app
        });
        assert!(app.show_flow);
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        println!("{screen}");
        for want in ["Event loop", "App state", "Size tree", "inotify", "filesystem"] {
            assert!(screen.contains(want), "missing {want}");
        }
        app.on_key(KeyEvent::from(KeyCode::Esc), "test-key-3");
        assert!(!app.show_flow, "Esc on the graph closes the flow view");
        app.on_key(KeyEvent::from(KeyCode::Char('t')), "test-key-4");
        assert!(app.show_flow, "t opens it again");
        app.on_key(KeyEvent::from(KeyCode::Char('t')), "test-key-5");
        assert!(!app.show_flow, "t closes it: flowmap does not bind t");
    }
}
