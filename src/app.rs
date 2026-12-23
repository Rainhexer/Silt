//! Central application state and the TUI event loop.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::DefaultTerminal;

use crate::apps::{AppSort, InstalledApp};
use crate::config::Config;
use crate::platform::SystemProfile;
use crate::packages::{list_installed, Package, PkgSort};
use crate::scanner::mounts::{list_mounts, MountInfo};
use crate::scanner::stats::{self, TreeStats};
use crate::scanner::{rescan, start_scan, tree, DirNode, ScanEntry, ScanEvent, ScanHandle, ScanOptions};
use crate::snapshots::{self, Cutoff, Listing, RunErr, Source, PRESET_DAYS};
use crate::targets::{build_registry, Category, CleanupTarget, RiskTier};
use crate::ui;
use crate::ui::charts::ChartMode;
use crate::ui::theme::{self, Theme};

const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Directories,
    Targets,
    Packages,
    /// Installed applications with deep uninstall. Only on platforms whose
    /// backend sets `Platform::HAS_APPS`.
    Apps,
    SysInfo,
    Log,
}

impl Tab {
    const WITH_APPS: [Tab; 6] = [
        Tab::Directories,
        Tab::Targets,
        Tab::Packages,
        Tab::Apps,
        Tab::SysInfo,
        Tab::Log,
    ];
    const WITHOUT_APPS: [Tab; 5] =
        [Tab::Directories, Tab::Targets, Tab::Packages, Tab::SysInfo, Tab::Log];

    /// Tabs shown on this platform, in order (number keys index into this).
    pub fn all() -> &'static [Tab] {
        if crate::platform::has_apps() {
            &Self::WITH_APPS
        } else {
            &Self::WITHOUT_APPS
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tab::Directories => "Directories",
            Tab::Targets => "Targets",
            Tab::Packages => "Packages",
            Tab::Apps => "Apps",
            Tab::SysInfo => "System",
            Tab::Log => "Log",
        }
    }

    fn step(self, by: isize) -> Tab {
        let all = Self::all();
        let n = all.len() as isize;
        let i = all.iter().position(|t| *t == self).unwrap_or(0) as isize;
        all[((i + by) % n + n) as usize % all.len()]
    }

    fn next(self) -> Tab {
        self.step(1)
    }

    fn prev(self) -> Tab {
        self.step(-1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanState {
    Idle,
    Running,
    Done,
}

/// Colors the status line in the footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Busy,
    Success,
    Warn,
    Error,
}

/// One level of drill-down: the directory being viewed and its entries.
pub struct ScanLevel {
    pub root: PathBuf,
    pub entries: Vec<ScanEntry>,
    pub total_size: u64,
    pub cursor: usize,
    /// False while scanning, or if the user drilled away before the scan
    /// finished (the level then holds partial results).
    pub complete: bool,
    /// The scanned tree node behind this level; entries are read from it
    /// live, so viewing a level never touches the disk.
    node: Option<Arc<DirNode>>,
    /// `node.version()` the entries were last built from.
    seen_version: u64,
}

/// A folder or file the user flagged in the Directories tab for bulk deletion.
/// Marks persist across drill-down levels until deleted or unmarked.
#[derive(Debug, Clone)]
pub struct Mark {
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
}

/// A chart tally running in the background.
struct StatsJob {
    root: PathBuf,
    rx: Receiver<TreeStats>,
    started: Instant,
}

/// (target id, computed size). Id "\0done" marks end of sizing.
type SizingMsg = (String, u64);

pub enum CleanupMsg {
    Line(String),
    /// `reclaimed` = bytes actually freed (measured for path-based targets,
    /// estimated for pure-command ones). `new_size` = remeasured size after
    /// deletion, or None when the target has no walkable paths.
    TargetDone { id: String, ok: bool, reclaimed: u64, new_size: Option<u64> },
    AllDone,
}

/// Where a snapshot set's listing stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapPhase {
    Loading,
    /// Listing needs root and sudo has no cached credentials.
    NeedsAuth,
    Failed(String),
    Ready,
}

/// One snapshot set (Snapper config, Timeshift, ZFS, LVM) and the age cutoff
/// the user picked for it.
pub struct SnapState {
    pub source: Source,
    pub phase: SnapPhase,
    pub listing: Listing,
    /// Sizes are still being measured in the background.
    pub measuring: bool,
    pub cutoff: Option<Cutoff>,
    /// Bumped per (re)load so results from a superseded load are dropped.
    gen: u64,
}

/// The "delete snapshots older than…" chooser.
pub struct SnapPicker {
    pub target_id: String,
    /// Row: an index into `PRESET_DAYS`, or `PRESET_DAYS.len()` for custom.
    pub cursor: usize,
    /// Custom row input: a date (`2026-10-01`) or an age (`45d`, `6w`).
    pub custom: String,
}

enum SnapMsg {
    Listed { id: String, gen: u64, result: Result<Listing, RunErr> },
    Measured { id: String, gen: u64, idx: usize, bytes: u64 },
    MeasureDone { id: String, gen: u64, exact: bool },
}

pub struct App {
    pub profile: SystemProfile,
    pub config: Config,
    pub theme: Theme,
    /// Index into [`theme::ORDER`] for the `t` / `T` live theme switch.
    pub theme_idx: usize,
    pub tab: Tab,
    pub mounts: Vec<MountInfo>,
    pub started: Instant,

    // Scanning / drill-down navigation stack. Last element = current view.
    pub scan_stack: Vec<ScanLevel>,
    pub scan_state: ScanState,
    pub entries_visited: u64,
    /// Walks in progress: the initial scan and any in-place rescans.
    scans: Vec<ScanHandle>,
    /// Root of the scanned tree. Every drill-down level is a node of it, so
    /// navigating never rescans anything.
    scan_tree: Option<Arc<DirNode>>,
    /// Chart shown beside the mounts, switched with `v` / `V` or its button.
    pub chart: ChartMode,
    /// Where the chart switch button was last drawn (empty = not on screen),
    /// so a click can find it.
    pub chart_button: Cell<Rect>,
    /// File-kind totals and largest files of the folder they were tallied for.
    stats: Option<(PathBuf, TreeStats)>,
    stats_job: Option<StatsJob>,
    /// Folder, size and finished-state the last tally covered; a mismatch
    /// means it's stale.
    stats_key: Option<(PathBuf, u64, bool)>,
    /// Earliest moment to tally again while a scan keeps changing the sizes.
    stats_next: Instant,
    /// Paths changed by cleanup, patched into the tree once no walk is
    /// running.
    dirty_paths: Vec<PathBuf>,
    /// Paths the running cleanup may change.
    cleanup_touched: Vec<PathBuf>,

    // Cleanup targets.
    pub targets: Vec<CleanupTarget>,
    pub selected: HashSet<String>,
    pub target_cursor: usize,
    pub target_sort: TargetSort,
    sizing_rx: Option<Receiver<(String, u64)>>,

    // System snapshots: listing state per snapshot set, and the age picker.
    pub snaps: Vec<SnapState>,
    snap_tx: Sender<SnapMsg>,
    snap_rx: Receiver<SnapMsg>,
    /// Stops background snapshot measuring on quit.
    snap_cancel: Arc<AtomicBool>,
    pub snap_picker: Option<SnapPicker>,
    pending_snap_auth: bool,

    // Plan / confirm / execution. One confirm dialog covers every selection
    // across all tabs (marked directories, targets, packages).
    pub confirm_pending: bool,
    pending_root_auth: bool,

    // Packages tab: installed-package inventory, loaded lazily on first view.
    pub packages: Vec<Package>,
    /// Indices into `packages` after filter + sort; the list the tab renders.
    pub pkg_view: Vec<usize>,
    /// Cursor position within `pkg_view`.
    pub pkg_cursor: usize,
    pub pkg_sort: PkgSort,
    pub pkg_filter: String,
    /// True while `/` filter typing captures the keyboard.
    pub pkg_filter_input: bool,
    /// Package ids marked for uninstall.
    pub pkg_marked: HashSet<String>,
    pub pkg_loading: bool,
    pkg_rx: Option<Receiver<(Vec<Package>, Vec<String>)>>,

    // Apps tab (macOS): application bundles + leftovers, loaded lazily.
    pub apps: Vec<InstalledApp>,
    /// Indices into `apps` after filter + sort.
    pub app_view: Vec<usize>,
    pub app_cursor: usize,
    pub app_sort: AppSort,
    pub app_filter: String,
    pub app_filter_input: bool,
    /// App ids (bundle paths) marked for deep uninstall.
    pub app_marked: HashSet<String>,
    pub app_loading: bool,
    app_rx: Option<Receiver<(Vec<InstalledApp>, Vec<String>)>>,

    // Directories mark-and-delete: arbitrary paths flagged for bulk deletion,
    // separate from the curated Targets-tab targets.
    pub marked: Vec<Mark>,
    pub log: Vec<String>,
    pub log_scroll: usize,
    /// Wall-clock timestamp captured at session start, used for the log file
    /// name so the file reflects when the session ran.
    session_label: String,
    cleanup_rx: Option<Receiver<CleanupMsg>>,
    pub cleanup_running: bool,
    /// Set by the cancel key (`x`); the cleanup worker checks it between
    /// items and between individual file deletions. Fresh per run.
    cleanup_cancel: Arc<AtomicBool>,
    reclaimed_this_run: u64,
    /// Targets that reported at least one error in the current run.
    cleanup_failures: usize,
    /// Bytes reclaimed across every cleanup run this session (survives past
    /// `reclaimed_this_run`, which resets per run) — feeds the farewell screen.
    pub session_reclaimed: u64,
    /// (category, label, bytes) for every target actually cleared this
    /// session, in completion order.
    pub session_freed: Vec<(Category, String, u64)>,

    pub show_help: bool,
    /// Startup popup: the OS withholds a permission (macOS Full Disk Access).
    pub access_issue: Option<crate::platform::AccessIssue>,
    pub status: String,
    pub status_kind: StatusKind,
    should_quit: bool,
    /// Active drag/finished text selection: (anchor, cursor) as (col, row).
    selection: Option<crate::selection::Sel>,
    dragging: bool,
}

impl App {
    pub fn new(profile: SystemProfile, config: Config) -> Self {
        let mounts = list_mounts();
        let targets = build_registry(&profile, &config);
        let theme = Theme::from_name(&config.ui.theme);
        let theme_idx = crate::ui::theme::index_of(&config.ui.theme);
        let chart = ChartMode::from_name(&config.ui.chart);
        let (snap_tx, snap_rx) = std::sync::mpsc::channel();
        let snaps = snapshots::sources()
            .iter()
            .map(|source| SnapState {
                source: source.clone(),
                phase: SnapPhase::Loading,
                listing: Listing::default(),
                measuring: false,
                cutoff: None,
                gen: 0,
            })
            .collect();
        let mut app = App {
            profile,
            config,
            theme,
            theme_idx,
            tab: Tab::Directories,
            mounts,
            started: Instant::now(),
            session_label: session_timestamp(),
            scan_stack: Vec::new(),
            scan_state: ScanState::Idle,
            entries_visited: 0,
            scans: Vec::new(),
            scan_tree: None,
            chart,
            chart_button: Cell::new(Rect::ZERO),
            stats: None,
            stats_job: None,
            stats_key: None,
            stats_next: Instant::now(),
            dirty_paths: Vec::new(),
            cleanup_touched: Vec::new(),
            targets,
            selected: HashSet::new(),
            target_cursor: 0,
            target_sort: TargetSort::Size,
            sizing_rx: None,
            snaps,
            snap_tx,
            snap_rx,
            snap_cancel: Arc::new(AtomicBool::new(false)),
            snap_picker: None,
            pending_snap_auth: false,
            confirm_pending: false,
            pending_root_auth: false,
            packages: Vec::new(),
            pkg_view: Vec::new(),
            pkg_cursor: 0,
            pkg_sort: PkgSort::Size,
            pkg_filter: String::new(),
            pkg_filter_input: false,
            pkg_marked: HashSet::new(),
            pkg_loading: false,
            pkg_rx: None,
            apps: Vec::new(),
            app_view: Vec::new(),
            app_cursor: 0,
            app_sort: AppSort::Size,
            app_filter: String::new(),
            app_filter_input: false,
            app_marked: HashSet::new(),
            app_loading: false,
            app_rx: None,
            marked: Vec::new(),
            log: vec!["Silt started — nothing gets deleted without your say-so.".into()],
            log_scroll: 0,
            cleanup_rx: None,
            cleanup_running: false,
            cleanup_cancel: Arc::new(AtomicBool::new(false)),
            reclaimed_this_run: 0,
            cleanup_failures: 0,
            session_reclaimed: 0,
            session_freed: Vec::new(),
            show_help: false,
            access_issue: crate::platform::access_issue(),
            status: String::new(),
            status_kind: StatusKind::Info,
            should_quit: false,
            selection: None,
            dragging: false,
        };
        app.start_target_sizing();
        for i in 0..app.snaps.len() {
            app.load_snapshots(i);
        }
        let root = app.config.default_root();
        app.begin_scan(root);
        app
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut last_render = Instant::now() - TICK;
        loop {
            self.drain_channels();

            if self.pending_root_auth {
                self.pending_root_auth = false;
                self.sudo_gate_and_execute(terminal)?;
            }
            if self.pending_snap_auth {
                self.pending_snap_auth = false;
                self.snapshot_sudo(terminal)?;
            }

            if last_render.elapsed() >= TICK {
                self.draw(terminal, false)?;
                last_render = Instant::now();
            }

            if event::poll(TICK)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        self.selection = None;
                        self.dragging = false;
                        self.handle_key(key.code, key.modifiers);
                        self.draw(terminal, false)?;
                        last_render = Instant::now();
                    }
                    Event::Mouse(m) => {
                        let pos = (m.column, m.row);
                        let mut copy = false;
                        match m.kind {
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                self.selection = None;
                                let code = if m.kind == MouseEventKind::ScrollUp {
                                    KeyCode::Up
                                } else {
                                    KeyCode::Down
                                };
                                self.handle_key(code, KeyModifiers::NONE);
                            }
                            MouseEventKind::Down(MouseButton::Left) => {
                                self.selection = Some((pos, pos));
                                self.dragging = true;
                            }
                            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                                if let Some((anchor, _)) = self.selection {
                                    self.selection = Some((anchor, pos));
                                }
                            }
                            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                                self.dragging = false;
                                match self.selection {
                                    Some((a, b)) if a != b => copy = true,
                                    _ => {
                                        self.selection = None;
                                        self.handle_click(pos);
                                    }
                                }
                            }
                            _ => continue,
                        }
                        self.draw(terminal, copy)?;
                        last_render = Instant::now();
                    }
                    _ => {}
                }
            }

            if self.should_quit {
                for handle in &self.scans {
                    handle.cancel();
                }
                self.snap_cancel.store(true, Ordering::Relaxed);
                self.save_log();
                return Ok(());
            }
        }
    }

    /// Render a frame, overlay the selection highlight, and optionally copy
    /// the selected text to the clipboard.
    fn draw(&mut self, terminal: &mut DefaultTerminal, copy: bool) -> Result<()> {
        let sel = self.selection;
        let mut text = None;
        terminal.draw(|frame| {
            ui::render(frame, &*self);
            if let Some(sel) = sel {
                if copy {
                    text = Some(crate::selection::extract(frame.buffer_mut(), sel));
                }
                crate::selection::highlight(frame.buffer_mut(), sel);
            }
        })?;
        if let Some(text) = text {
            let n = text.chars().count();
            crate::selection::copy(&text);
            self.set_status(StatusKind::Info, format!("Copied {n} characters"));
        }
        Ok(())
    }

    fn set_status(&mut self, kind: StatusKind, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_kind = kind;
    }

    /// Append to the log; if the view was following the tail, keep following.
    fn push_log(&mut self, line: impl Into<String>) {
        let at_bottom = self.log_scroll + 1 >= self.log.len();
        self.log.push(line.into());
        if at_bottom {
            self.log_scroll = self.log.len() - 1;
        }
    }

    // ---- scanning ----

    fn scan_options(&self, root: &Path) -> ScanOptions {
        // Remote (cloud/network) mounts are never walked: sizing a FUSE
        // cloud mount forces every file to download. Exception: scanning the
        // mount point itself (explicit user choice).
        let mut exclude = self.config.scan.exclude_paths.clone();
        if !self.config.scan.include_remote_mounts {
            exclude.extend(
                self.mounts
                    .iter()
                    .filter(|m| m.is_remote() && m.mount_point != root)
                    .map(|m| m.mount_point.clone()),
            );
        }
        ScanOptions { exclude, follow_symlinks: self.config.scan.follow_symlinks }
    }

    /// Remote mounts directly inside `dir`, shown as entries but never
    /// walked. The mount reports its remote usage, so surface that instead.
    fn remote_seed(&self, dir: &Path) -> Vec<ScanEntry> {
        if self.config.scan.include_remote_mounts {
            return Vec::new();
        }
        self.mounts
            .iter()
            .filter(|m| m.is_remote() && m.mount_point.parent() == Some(dir))
            .map(|m| ScanEntry {
                path: m.mount_point.clone(),
                size: m.used_bytes,
                is_dir: true,
                remote: true,
                node: None,
            })
            .collect()
    }

    /// Scan `root` into a fresh tree and show it as the only level.
    fn begin_scan(&mut self, root: PathBuf) {
        for handle in self.scans.drain(..) {
            handle.cancel();
        }
        let handle = start_scan(root.clone(), self.scan_options(&root));
        self.scan_tree = Some(Arc::clone(&handle.node));
        self.scan_stack.clear();
        self.push_node_level(Arc::clone(&handle.node));
        self.scans.push(handle);
        self.entries_visited = 0;
        self.scan_state = ScanState::Running;
        self.set_status(StatusKind::Busy, format!("Sifting through {}…", root.display()));
    }

    /// Show a node of the scanned tree as a new drill-down level. Instant:
    /// the node is read live, finished or still being walked.
    fn push_node_level(&mut self, node: Arc<DirNode>) {
        self.scan_stack.push(ScanLevel {
            root: node.path().to_path_buf(),
            entries: Vec::new(),
            total_size: node.size(),
            cursor: 0,
            complete: node.is_complete(),
            node: Some(node),
            seen_version: u64::MAX,
        });
        self.sync_level();
    }

    /// Walk `node` again in place; parent levels pick up the new size.
    fn start_rescan(&mut self, node: Arc<DirNode>) {
        let Some(tree_root) = self.scan_tree.as_ref().map(|n| n.path().to_path_buf()) else {
            return;
        };
        let opts = self.scan_options(&tree_root);
        self.scans.push(rescan(&node, opts));
        self.scan_state = ScanState::Running;
    }

    /// Refresh the visible level from its tree node: rebuild the entry list
    /// when the directory's listing changed, otherwise pick up live size
    /// changes. The cursor stays on the same entry across re-sorts.
    fn sync_level(&mut self) {
        let Some((node, dir, seen)) = self
            .scan_stack
            .last()
            .and_then(|l| Some((l.node.clone()?, l.root.clone(), l.seen_version)))
        else {
            return;
        };
        let version = node.version();
        let rebuild = version != seen;
        let seed = if rebuild { self.remote_seed(&dir) } else { Vec::new() };
        let Some(level) = self.scan_stack.last_mut() else { return };
        level.total_size = node.size();
        level.complete = node.is_complete();
        let mut changed = false;
        if rebuild {
            let mut entries = seed;
            entries.extend(node.snapshot());
            level.entries = entries;
            level.seen_version = version;
            changed = true;
        } else {
            for e in &mut level.entries {
                if let Some(n) = &e.node {
                    let size = n.size();
                    if size != e.size {
                        e.size = size;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            let at = level.entries.get(level.cursor).map(|e| e.path.clone());
            level
                .entries
                .sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
            let pos = at.and_then(|p| level.entries.iter().position(|e| e.path == p));
            level.cursor = pos
                .unwrap_or(level.cursor)
                .min(level.entries.len().saturating_sub(1));
        }
    }

    /// Patch cleanup changes into the scanned tree: deleted entries are
    /// dropped (sizes subtracted up the chain), folders that still exist are
    /// re-walked in place. Nothing else is touched.
    fn apply_dirty_paths(&mut self) {
        let mut paths = std::mem::take(&mut self.dirty_paths);
        let Some(tree_root) = self.scan_tree.clone() else { return };
        // Sorted, an ancestor precedes its descendants; a re-walked or
        // removed folder covers everything inside it.
        paths.sort();
        paths.dedup();
        let mut kept: Vec<PathBuf> = Vec::new();
        for p in paths {
            if !kept.iter().any(|k| p.starts_with(k)) {
                kept.push(p);
            }
        }
        let mut rescans: Vec<Arc<DirNode>> = Vec::new();
        for p in &kept {
            if let tree::Invalidation::Rescan(node) = tree::invalidate(&tree_root, p) {
                rescans.push(node);
            }
        }
        // Levels inside a removed or re-walked folder point at stale nodes:
        // step back out to the nearest level that is still current.
        if let Some(cut) = self.scan_stack.iter().skip(1).position(|l| {
            !l.root.exists()
                || rescans.iter().any(|n| l.root.starts_with(n.path()) && l.root != n.path())
        }) {
            self.scan_stack.truncate(cut + 1);
        }
        for node in rescans {
            self.start_rescan(node);
        }
        self.sync_level();
    }

    /// Kind totals / largest files of the folder on screen, once tallied.
    pub fn current_stats(&self) -> Option<&TreeStats> {
        let level = self.scan_stack.last()?;
        self.stats.as_ref().filter(|(root, _)| *root == level.root).map(|(_, s)| s)
    }

    /// Keep the chart data in step with the folder on screen. Tallying a full
    /// disk's tree takes a noticeable fraction of a second, so it runs on its
    /// own thread, one at a time, and is spaced out while a scan is running.
    fn sync_stats(&mut self) {
        if let Some(job) = &self.stats_job {
            match job.rx.try_recv() {
                Ok(stats) => {
                    // Spend at most ~10% of the time tallying mid-scan, but
                    // don't sit on an empty first result.
                    let pause = if stats.total_bytes == 0 {
                        Duration::ZERO
                    } else {
                        (job.started.elapsed() * 10).max(Duration::from_millis(500))
                    };
                    self.stats_next = Instant::now() + pause;
                    self.stats = Some((job.root.clone(), stats));
                    self.stats_job = None;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => self.stats_job = None,
            }
        }
        if self.tab != Tab::Directories || self.chart == ChartMode::Off {
            return;
        }
        let Some(level) = self.scan_stack.last() else { return };
        let Some(node) = level.node.clone() else { return };
        let key = (level.root.clone(), node.size(), node.is_complete());
        if self.stats_key.as_ref() == Some(&key) {
            return;
        }
        // Same folder, still filling: wait for the next slot. A different
        // folder, or one that just finished, is tallied right away.
        let still_filling = !key.2 && self.stats_key.as_ref().is_some_and(|k| k.0 == key.0);
        if still_filling && Instant::now() < self.stats_next {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.stats_job = Some(StatsJob { root: key.0.clone(), rx, started: Instant::now() });
        self.stats_key = Some(key);
        std::thread::spawn(move || {
            let _ = tx.send(stats::collect(&node));
        });
    }

    fn drain_channels(&mut self) {
        // Scan events. Sizes and listings are read straight from the tree in
        // `sync_level`; the channels only carry warnings and completion.
        if !self.scans.is_empty() {
            self.entries_visited = self.scans.iter().map(|h| h.entries_visited()).sum();
            let mut warnings: Vec<String> = Vec::new();
            let mut finished = false;
            self.scans.retain(|h| {
                let mut done = false;
                while let Ok(event) = h.receiver.try_recv() {
                    match event {
                        ScanEvent::Warning(w) => warnings.push(w),
                        ScanEvent::Done => done = true,
                    }
                }
                finished |= done;
                !done
            });
            // Keep only a few warnings in the log; permission noise is common.
            for w in warnings.into_iter().take(3) {
                self.push_log(format!("scan: {w}"));
            }
            if finished && self.scans.is_empty() {
                self.scan_state = ScanState::Done;
                if !self.dirty_paths.is_empty() {
                    self.apply_dirty_paths();
                }
                if self.scans.is_empty() {
                    self.sync_level();
                    if let Some(level) = self.scan_stack.last() {
                        self.set_status(
                            StatusKind::Success,
                            format!(
                                "Settled: {} holds {}.",
                                level.root.display(),
                                crate::ui::human(level.total_size)
                            ),
                        );
                    }
                }
            }
        }
        self.sync_level();
        self.sync_stats();

        // Target sizing results.
        if let Some(rx) = &self.sizing_rx {
            let mut finished = false;
            let mut resort = false;
            while let Ok(msg) = rx.try_recv() {
                let (id, size) = msg;
                if id == "\0done" {
                    finished = true;
                    continue;
                }
                if let Some(t) = self.targets.iter_mut().find(|t| t.id == id) {
                    t.size_bytes = Some(size);
                    resort = true;
                }
            }
            if resort {
                self.sort_targets();
            }
            if finished {
                self.sizing_rx = None;
            }
        }

        self.drain_snapshots();

        // Package inventory results.
        if let Some(rx) = &self.pkg_rx {
            let mut loaded: Option<(Vec<Package>, Vec<String>)> = None;
            if let Ok(msg) = rx.try_recv() {
                loaded = Some(msg);
            }
            if let Some((pkgs, warnings)) = loaded {
                for w in warnings {
                    self.push_log(format!("packages: {w}"));
                }
                self.packages = pkgs;
                self.pkg_loading = false;
                self.pkg_rx = None;
                self.recompute_pkg_view();
                let total: u64 = self.packages.iter().map(|p| p.size).sum();
                self.set_status(
                    StatusKind::Success,
                    format!(
                        "Found {} installed packages ({} on disk).",
                        self.packages.len(),
                        crate::ui::human(total)
                    ),
                );
            }
        }

        // App inventory results.
        if let Some(rx) = &self.app_rx {
            if let Ok((apps, warnings)) = rx.try_recv() {
                for w in warnings {
                    self.push_log(format!("apps: {w}"));
                }
                self.apps = apps;
                self.app_loading = false;
                self.app_rx = None;
                self.recompute_app_view();
                let total: u64 = self.apps.iter().map(|a| a.total_size()).sum();
                self.set_status(
                    StatusKind::Success,
                    format!(
                        "Found {} apps ({} including their leftovers).",
                        self.apps.len(),
                        crate::ui::human(total)
                    ),
                );
            }
        }

        // Cleanup execution log.
        if let Some(rx) = &self.cleanup_rx {
            let mut all_done = false;
            let mut done_ids: Vec<(String, bool, u64, Option<u64>)> = Vec::new();
            let mut lines: Vec<String> = Vec::new();
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    CleanupMsg::Line(l) => lines.push(l),
                    CleanupMsg::TargetDone { id, ok, reclaimed, new_size } => {
                        done_ids.push((id, ok, reclaimed, new_size))
                    }
                    CleanupMsg::AllDone => all_done = true,
                }
            }
            for l in lines {
                self.push_log(l);
            }
            let mut snaps_done: Vec<String> = Vec::new();
            for (id, ok, reclaimed, new_size) in done_ids {
                // A target that failed part-way still freed whatever it got
                // through, so credit the measured bytes either way; only a
                // clean run clears the selection.
                if ok {
                    self.selected.remove(&id);
                } else {
                    self.cleanup_failures += 1;
                }
                self.reclaimed_this_run += reclaimed;
                self.session_reclaimed += reclaimed;
                if let Some(pkg_id) = id.strip_prefix("\0pkg:") {
                    // Package uninstall: drop it from the inventory and credit
                    // the freed bytes to its own category. Only on success — a
                    // failed uninstall leaves the package installed.
                    if ok {
                        if let Some(pos) = self.packages.iter().position(|p| p.id == pkg_id) {
                            let p = self.packages.remove(pos);
                            if reclaimed > 0 {
                                self.session_freed.push((
                                    Category::Packages,
                                    p.name.clone(),
                                    reclaimed,
                                ));
                            }
                            self.recompute_pkg_view();
                        }
                    }
                } else if let Some(app_id) = id.strip_prefix("\0app:") {
                    // Deep uninstall: drop the app once its bundle is gone,
                    // even if a leftover failed (the app is uninstalled; the
                    // log names what's left).
                    if ok || !std::path::Path::new(app_id).exists() {
                        if let Some(pos) = self.apps.iter().position(|a| a.id == app_id) {
                            let a = self.apps.remove(pos);
                            if reclaimed > 0 {
                                self.session_freed.push((Category::Apps, a.name, reclaimed));
                            }
                            self.recompute_app_view();
                        }
                    }
                } else if let Some(display) = id.strip_prefix("\0mark:") {
                    // Directories mark-and-delete: a hand-picked path, not a
                    // registry target, so there's no CleanupTarget to look up —
                    // file it under its own category instead.
                    if reclaimed > 0 {
                        self.session_freed.push((
                            Category::Marked,
                            display.to_string(),
                            reclaimed,
                        ));
                    }
                } else if let Some(t) = self.targets.iter_mut().find(|t| t.id == id) {
                    // Size was remeasured after deletion. With no walkable
                    // paths a clean run means fully cleared; a failed one keeps
                    // the old estimate rather than claiming zero.
                    match new_size {
                        Some(n) => t.size_bytes = Some(n),
                        None if ok => t.size_bytes = Some(0),
                        None => {}
                    }
                    if reclaimed > 0 {
                        self.session_freed.push((t.category, t.label.clone(), reclaimed));
                    }
                    if t.category == Category::Snapshots {
                        snaps_done.push(id.clone());
                    }
                }
            }
            // The snapshot list changed under the chosen cutoff: start over
            // from a fresh listing.
            for id in snaps_done {
                self.selected.remove(&id);
                if let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) {
                    self.snaps[i].cutoff = None;
                    self.load_snapshots(i);
                }
            }
            if all_done {
                self.sort_targets();
                self.cleanup_running = false;
                self.cleanup_rx = None;
                // Deletions changed on-disk sizes: patch the scanned tree
                // (deleted entries vanish, emptied folders are re-walked in
                // place). Deferred while a walk is still filling the tree.
                self.dirty_paths.append(&mut self.cleanup_touched);
                if self.scans.is_empty() {
                    self.apply_dirty_paths();
                }
                let reclaimed = self.reclaimed_this_run;
                let failures = std::mem::take(&mut self.cleanup_failures);
                // Don't report a tidy success when part of the selection never
                // got deleted — the shortfall is the whole story.
                if self.cleanup_cancel.load(Ordering::Relaxed) {
                    let msg = format!(
                        "Cleanup cancelled — reclaimed {} before stopping.",
                        crate::ui::human(reclaimed)
                    );
                    self.push_log(msg.clone());
                    self.set_status(StatusKind::Warn, msg);
                } else if failures > 0 {
                    let msg = format!(
                        "Reclaimed {} — {failures} item(s) failed, see Log tab.",
                        crate::ui::human(reclaimed)
                    );
                    self.push_log(msg.clone());
                    self.set_status(StatusKind::Error, msg);
                } else if reclaimed > 0 {
                    let msg = format!("✦ Reclaimed {}. Nice and tidy.", crate::ui::human(reclaimed));
                    self.push_log(msg.clone());
                    self.set_status(StatusKind::Success, msg);
                } else {
                    self.set_status(StatusKind::Warn, "Cleanup finished — see Log tab for details.");
                }
                self.push_log(if self.cleanup_cancel.load(Ordering::Relaxed) {
                    "--- cleanup cancelled ---"
                } else {
                    "--- cleanup finished ---"
                });
            }
        }
    }

    fn start_target_sizing(&mut self) {
        let (tx, rx): (Sender<SizingMsg>, Receiver<SizingMsg>) = std::sync::mpsc::channel();
        let work: Vec<(String, Vec<PathBuf>)> = self
            .targets
            .iter()
            .filter(|t| t.size_bytes.is_none() && !t.paths.is_empty())
            .map(|t| (t.id.clone(), t.paths.clone()))
            .collect();
        std::thread::Builder::new()
            .name("silt-sizer".into())
            .spawn(move || {
                for (id, paths) in work {
                    let size: u64 = paths
                        .iter()
                        .map(|p| crate::scanner::walker::path_size(p))
                        .sum();
                    if tx.send((id, size)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(("\0done".into(), 0));
            })
            .expect("failed to spawn sizer thread");
        self.sizing_rx = Some(rx);
    }

    // ---- input ----

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }

        // The permission popup is modal: open settings, or acknowledge.
        if self.access_issue.is_some() {
            match code {
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    match crate::platform::open_access_settings() {
                        Ok(()) => self.set_status(
                            StatusKind::Info,
                            "Opened System Settings — after enabling, quit and reopen your terminal.",
                        ),
                        Err(e) => self.set_status(
                            StatusKind::Error,
                            format!("Couldn't open System Settings: {e}"),
                        ),
                    }
                }
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('a') | KeyCode::Char('A') => {
                    self.access_issue = None;
                    self.push_log(
                        "Running without Full Disk Access: protected folders may be skipped or undercounted.",
                    );
                }
                _ => {}
            }
            return;
        }

        // The confirm overlay owns the keyboard: no tab switching, no quit,
        // nothing but an explicit yes/no.
        if self.confirm_pending {
            self.handle_confirm_key(code);
            return;
        }

        if self.show_help {
            self.show_help = false;
            return;
        }

        if self.snap_picker.is_some() {
            self.handle_snap_picker_key(code);
            return;
        }

        // Filter typing captures everything (including q / Tab / digits).
        if self.tab == Tab::Packages && self.pkg_filter_input {
            self.handle_pkg_filter_key(code);
            return;
        }
        if self.tab == Tab::Apps && self.app_filter_input {
            self.handle_app_filter_key(code);
            return;
        }

        match code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                return;
            }
            KeyCode::Char('x') | KeyCode::Char('X') if self.cleanup_running => {
                self.cancel_cleanup();
                return;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return;
            }
            KeyCode::Tab => {
                self.switch_tab(self.tab.next());
                return;
            }
            KeyCode::BackTab => {
                self.switch_tab(self.tab.prev());
                return;
            }
            KeyCode::Char(c @ '1'..='9') => {
                if let Some(&tab) = Tab::all().get(c as usize - '1' as usize) {
                    self.switch_tab(tab);
                }
                return;
            }
            // Grant sudo so root-only snapshot lists can load — any time.
            KeyCode::Char('u') => { self.request_snap_auth(); return; }
            KeyCode::Char('t') => { self.cycle_theme(1); return; }
            KeyCode::Char('T') => { self.cycle_theme(-1); return; }
            // Global clean: one confirm dialog for everything marked in
            // every tab.
            KeyCode::Enter => { self.request_clean(); return; }
            _ => {}
        }

        match self.tab {
            Tab::Directories => self.handle_overview_key(code),
            Tab::Targets => self.handle_cache_key(code),
            Tab::Packages => self.handle_pkg_key(code),
            Tab::Apps => self.handle_app_key(code),
            Tab::Log => self.handle_log_key(code),
            Tab::SysInfo => {}
        }
    }

    /// Step the live theme by `dir` (+1 next, -1 previous), wrapping around the
    /// gallery, and announce it in the status line so the switch is legible even
    /// on a color no one recognizes.
    fn cycle_theme(&mut self, dir: i32) {
        let n = theme::ORDER.len() as i32;
        self.theme_idx = (((self.theme_idx as i32 + dir) % n + n) % n) as usize;
        let name = theme::ORDER[self.theme_idx];
        self.theme = Theme::from_name(name);
        self.config.ui.theme = name.to_string();
        match Config::save_ui("theme", name) {
            Ok(()) => self.set_status(
                StatusKind::Info,
                format!("Theme: {}  (saved · t / T to keep browsing)", theme::label(name)),
            ),
            Err(e) => self.set_status(
                StatusKind::Warn,
                format!("Theme: {} — couldn't save: {e}", theme::label(name)),
            ),
        }
    }

    /// Step the Directories chart by `dir`, remember it, and name it in the
    /// status line.
    fn cycle_chart(&mut self, dir: isize) {
        if self.chart != ChartMode::Off && self.chart_button.get().is_empty() {
            self.set_status(
                StatusKind::Warn,
                "No room for charts — enlarge the terminal window to see them.",
            );
            return;
        }
        self.chart = self.chart.step(dir);
        self.config.ui.chart = self.chart.name().to_string();
        let title = self.chart.title();
        match Config::save_ui("chart", self.chart.name()) {
            Ok(()) => self.set_status(
                StatusKind::Info,
                format!("Chart: {title}  (saved · v / V to keep browsing)"),
            ),
            Err(e) => {
                self.set_status(StatusKind::Warn, format!("Chart: {title} — couldn't save: {e}"))
            }
        }
    }

    /// A click without a drag: only the chart switch button reacts. Overlays
    /// sit on top of it, so it's dead while one is open.
    fn handle_click(&mut self, (x, y): (u16, u16)) {
        let covered = self.confirm_pending
            || self.show_help
            || self.snap_picker.is_some()
            || self.access_issue.is_some();
        if self.tab == Tab::Directories
            && !covered
            && self.chart_button.get().contains(Position::new(x, y))
        {
            self.cycle_chart(1);
        }
    }

    /// Switch tab; entering Packages for the first time kicks off the
    /// (potentially slow) inventory in the background.
    fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        if tab == Tab::Packages && self.packages.is_empty() && !self.pkg_loading {
            self.start_pkg_load();
        }
        if tab == Tab::Apps && self.apps.is_empty() && !self.app_loading {
            self.start_app_load();
        }
    }

    fn handle_overview_key(&mut self, code: KeyCode) {
        // Mark / delete / reveal act on the current entry and touch `self`
        // beyond the level, so handle them before the `last_mut` borrow.
        match code {
            KeyCode::Char(' ') => {
                self.toggle_mark_current();
                return;
            }
            KeyCode::Char('o') => {
                self.reveal_current();
                return;
            }
            KeyCode::Char('v') => {
                self.cycle_chart(1);
                return;
            }
            KeyCode::Char('V') => {
                self.cycle_chart(-1);
                return;
            }
            _ => {}
        }

        let Some(level) = self.scan_stack.last_mut() else {
            return;
        };
        match code {
            KeyCode::Down | KeyCode::Char('j')
                if level.cursor + 1 < level.entries.len() => {
                    level.cursor += 1;
                }
            KeyCode::Up | KeyCode::Char('k') => {
                level.cursor = level.cursor.saturating_sub(1);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                level.cursor = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                level.cursor = level.entries.len().saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                // Drilling is allowed mid-scan, ncdu-style: the running scan
                // is cancelled (the level keeps its partial results) and the
                // chosen directory is scanned instead.
                let entry = level.entries.get(level.cursor).cloned();
                match entry {
                    Some(entry) if entry.remote => self.set_status(
                        StatusKind::Warn,
                        format!(
                            "☁ {} is cloud storage — scanning it would download every file. o opens it instead.",
                            entry.path.display()
                        ),
                    ),
                    // Every scanned folder is already in the tree, finished
                    // or still filling: drilling in is instant, nothing is
                    // re-walked and the running scan keeps going.
                    Some(ScanEntry { node: Some(node), .. }) => {
                        let note = if node.is_complete() { "" } else { " (still sifting)" };
                        self.set_status(
                            StatusKind::Info,
                            format!(
                                "{} holds {}{note}",
                                node.path().display(),
                                crate::ui::human(node.size())
                            ),
                        );
                        self.push_node_level(node);
                    }
                    Some(entry) if entry.is_dir => self.set_status(
                        StatusKind::Info,
                        format!("{} wasn't scanned.", entry.path.display()),
                    ),
                    Some(_) => {
                        self.set_status(StatusKind::Info, "That's a file — only directories open.")
                    }
                    None => {}
                }
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h')
                if self.scan_stack.len() > 1 => {
                    self.scan_stack.pop();
                    self.sync_level();
                    if let Some(level) = self.scan_stack.last() {
                        let note = if level.complete || !self.scans.is_empty() {
                            ""
                        } else {
                            " (partial — r rescans)"
                        };
                        self.set_status(
                            StatusKind::Info,
                            format!("Back in {}{note}", level.root.display()),
                        );
                    }
                }
            KeyCode::Char('r') => {
                if !self.scans.is_empty() {
                    self.set_status(
                        StatusKind::Info,
                        "Still sifting — r rescans once this scan settles.",
                    );
                    return;
                }
                match self.scan_stack.last().and_then(|l| l.node.clone()) {
                    // Re-walk just this folder, in place: parent levels
                    // pick up the new size, siblings stay as they are.
                    Some(node) => {
                        self.set_status(
                            StatusKind::Busy,
                            format!("Re-sifting {}…", node.path().display()),
                        );
                        self.start_rescan(node);
                        self.sync_level();
                    }
                    None => self.begin_scan(self.config.default_root()),
                }
            }
            _ => {}
        }
    }

    /// Toggle the mark on the entry under the Directories tab cursor.
    fn toggle_mark_current(&mut self) {
        let Some(entry) = self
            .scan_stack
            .last()
            .and_then(|l| l.entries.get(l.cursor).cloned())
        else {
            return;
        };
        if entry.remote {
            self.set_status(
                StatusKind::Warn,
                "☁ That's cloud storage — Silt won't bulk-delete a remote mount.",
            );
            return;
        }
        if let Some(pos) = self.marked.iter().position(|m| m.path == entry.path) {
            self.marked.remove(pos);
            self.set_status(StatusKind::Info, format!("Unmarked {}", entry.path.display()));
        } else {
            self.set_status(
                StatusKind::Info,
                format!("Marked {} ({})", entry.path.display(), crate::ui::human(entry.size)),
            );
            self.marked.push(Mark {
                path: entry.path,
                size: entry.size,
                is_dir: entry.is_dir,
            });
        }
    }

    /// Open the current entry in the system file manager (`xdg-open`). Files
    /// reveal their parent directory.
    fn reveal_current(&mut self) {
        let Some(entry) = self
            .scan_stack
            .last()
            .and_then(|l| l.entries.get(l.cursor).cloned())
        else {
            return;
        };
        let target = if entry.is_dir {
            entry.path.clone()
        } else {
            entry
                .path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| entry.path.clone())
        };
        match crate::platform::open_in_file_manager(&target) {
            Ok(_) => self.set_status(
                StatusKind::Info,
                format!("Opening {} in file manager…", target.display()),
            ),
            Err(e) => self.set_status(
                StatusKind::Error,
                format!("Couldn't open file manager: {e}"),
            ),
        }
    }

    /// Total size of every marked directory/file.
    pub fn marked_total(&self) -> u64 {
        self.marked.iter().map(|m| m.size).sum()
    }

    /// Estimated size of the selected cleanup targets (unsized ones count 0).
    pub fn selected_targets_total(&self) -> u64 {
        self.selected_targets().iter().filter_map(|t| t.size_bytes).sum()
    }

    /// Total size of the packages marked for uninstall.
    pub fn marked_pkgs_total(&self) -> u64 {
        self.marked_pkgs().iter().map(|p| p.size).sum()
    }

    /// True when anything is selected for deletion in any tab.
    pub fn has_selection(&self) -> bool {
        !self.marked.is_empty()
            || !self.selected.is_empty()
            || !self.pkg_marked.is_empty()
            || !self.app_marked.is_empty()
    }

    /// Number of selected items across all tabs.
    pub fn selection_count(&self) -> usize {
        self.marked.len() + self.selected.len() + self.pkg_marked.len() + self.app_marked.len()
    }

    /// Estimated bytes freed if everything selected is cleaned.
    pub fn selection_total(&self) -> u64 {
        self.marked_total()
            + self.selected_targets_total()
            + self.marked_pkgs_total()
            + self.marked_apps_total()
    }

    /// True when cleaning the current selection needs sudo somewhere.
    pub fn selection_needs_root(&self) -> bool {
        self.marked_needs_root()
            || self.selected_targets().iter().any(|t| t.needs_sudo())
            || self.pkg_marked_needs_root()
            || self.app_marked_needs_root()
    }

    /// Global cancel key: ask the running cleanup to stop. The worker stops
    /// within one file deletion; a package-manager command already running is
    /// allowed to finish its step so its database is never left half-written.
    fn cancel_cleanup(&mut self) {
        if self.cleanup_cancel.swap(true, Ordering::Relaxed) {
            return; // already cancelling
        }
        self.push_log("!! cancel requested — stopping after the current step…");
        self.set_status(StatusKind::Busy, "Cancelling cleanup…");
    }

    /// Global clean key: open the confirm dialog covering every selection.
    fn request_clean(&mut self) {
        if self.cleanup_running {
            self.set_status(StatusKind::Busy, "Cleanup in progress — see Log tab.");
            return;
        }
        if !self.has_selection() {
            self.set_status(
                StatusKind::Warn,
                "Nothing selected. Space marks items in any list tab.",
            );
            return;
        }
        self.show_cleanup_plan();
        self.confirm_pending = true;
    }

    /// True while any background job is running: a scan, target sizing, package
    /// inventory, or a cleanup/uninstall. Drives the header ramp animation.
    pub fn is_working(&self) -> bool {
        self.scan_state == ScanState::Running
            || self.cleanup_running
            || self.pkg_loading
            || self.app_loading
            || self.sizing_rx.is_some()
            || self.snaps.iter().any(|s| s.measuring || s.phase == SnapPhase::Loading)
    }

    pub fn is_marked(&self, path: &std::path::Path) -> bool {
        self.marked.iter().any(|m| m.path == path)
    }

    /// True when any marked path is owned by another user (deletion needs sudo).
    pub fn marked_needs_root(&self) -> bool {
        !crate::targets::is_root() && self.marked.iter().any(|m| path_needs_root(&m.path))
    }

    fn handle_cache_key(&mut self, code: KeyCode) {
        if self.cleanup_running {
            self.set_status(StatusKind::Busy, "Cleanup in progress — see Log tab.");
            return;
        }
        match code {
            KeyCode::Down | KeyCode::Char('j')
                if self.target_cursor + 1 < self.targets.len() => {
                    self.target_cursor += 1;
                }
            KeyCode::Up | KeyCode::Char('k') => {
                self.target_cursor = self.target_cursor.saturating_sub(1);
            }
            KeyCode::Char('s') => {
                self.target_sort = self.target_sort.next();
                self.sort_targets();
                self.set_status(
                    StatusKind::Info,
                    format!("Sorted by {}.", self.target_sort.label()),
                );
            }
            KeyCode::Char(' ') => {
                if let Some(t) = self.targets.get(self.target_cursor) {
                    let id = t.id.clone();
                    if t.category == Category::Snapshots {
                        self.toggle_snapshot_target(&id);
                    } else if self.selected.contains(&id) {
                        self.selected.remove(&id);
                    } else {
                        self.selected.insert(id);
                    }
                }
            }
            KeyCode::Char('a') => {
                // Select all Safe targets (never bulk-select Caution).
                let mut added = 0;
                for t in &self.targets {
                    if t.risk == RiskTier::Safe && self.selected.insert(t.id.clone()) {
                        added += 1;
                    }
                }
                self.set_status(
                    StatusKind::Info,
                    format!("Grabbed every Safe target ({added} new)."),
                );
            }
            KeyCode::Char('A') => {
                self.selected.clear();
                for i in 0..self.snaps.len() {
                    if self.snaps[i].cutoff.take().is_some() {
                        self.sync_snapshot_target(i);
                    }
                }
                self.set_status(StatusKind::Info, "Target selection cleared.");
            }
            _ => {}
        }
    }

    // ---- system snapshots ----

    pub fn snap_state(&self, target_id: &str) -> Option<&SnapState> {
        self.snaps.iter().find(|s| s.source.target_id() == target_id)
    }

    /// (Re)list snapshot set `i` in the background, then measure what each
    /// snapshot frees. Listing uses `sudo -n`, so it never blocks on a
    /// password; `NeedsAuth` waits for the global `u` key.
    fn load_snapshots(&mut self, i: usize) {
        let st = &mut self.snaps[i];
        st.gen += 1;
        st.phase = SnapPhase::Loading;
        st.measuring = false;
        let (gen, source, tx, cancel) =
            (st.gen, st.source.clone(), self.snap_tx.clone(), self.snap_cancel.clone());
        self.sync_snapshot_target(i);
        let id = source.target_id();
        let _ = std::thread::Builder::new().name("silt-snapshots".into()).spawn(move || {
            let result = source.list();
            let listing = result.as_ref().ok().cloned();
            if tx.send(SnapMsg::Listed { id: id.clone(), gen, result }).is_err() {
                return;
            }
            let Some(listing) = listing else { return };
            let exact = source.measure(&listing, &cancel, &mut |idx, bytes| {
                let _ = tx.send(SnapMsg::Measured { id: id.clone(), gen, idx, bytes });
            });
            let _ = tx.send(SnapMsg::MeasureDone { id, gen, exact });
        });
    }

    fn drain_snapshots(&mut self) {
        let mut touched: Vec<usize> = Vec::new();
        while let Ok(msg) = self.snap_rx.try_recv() {
            let (id, gen) = match &msg {
                SnapMsg::Listed { id, gen, .. }
                | SnapMsg::Measured { id, gen, .. }
                | SnapMsg::MeasureDone { id, gen, .. } => (id.clone(), *gen),
            };
            let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) else {
                continue;
            };
            if self.snaps[i].gen != gen {
                continue;
            }
            let st = &mut self.snaps[i];
            match msg {
                SnapMsg::Listed { result, .. } => match result {
                    Ok(listing) => {
                        st.phase = SnapPhase::Ready;
                        st.measuring = true;
                        st.listing = listing;
                    }
                    Err(RunErr::NeedsAuth) => st.phase = SnapPhase::NeedsAuth,
                    Err(RunErr::Failed(e)) => {
                        let line = format!("snapshots: {}: {e}", st.source.title());
                        st.phase = SnapPhase::Failed(e);
                        self.push_log(line);
                    }
                },
                SnapMsg::Measured { idx, bytes, .. } => {
                    if let Some(s) = st.listing.snaps.get_mut(idx) {
                        s.freed = Some(bytes);
                    }
                }
                SnapMsg::MeasureDone { exact, .. } => {
                    st.measuring = false;
                    st.listing.exact |= exact;
                }
            }
            if !touched.contains(&i) {
                touched.push(i);
            }
        }
        for i in touched {
            self.sync_snapshot_target(i);
        }
    }

    /// Make set `i`'s registry entry match its state: hidden once listed
    /// with nothing deletable, a placeholder until a cutoff is chosen, and
    /// exactly the chosen snapshots after.
    fn sync_snapshot_target(&mut self, i: usize) {
        let st = &self.snaps[i];
        let id = st.source.target_id();
        let pos = self.targets.iter().position(|t| t.id == id);
        let ready = st.phase == SnapPhase::Ready;
        if ready && st.listing.deletable().next().is_none() {
            if let Some(p) = pos {
                self.targets.remove(p);
                self.target_cursor = self.target_cursor.min(self.targets.len().saturating_sub(1));
            }
            self.selected.remove(&id);
            return;
        }
        let target = match &st.cutoff {
            Some(c) if ready => snapshots::chosen_target(&st.source, &st.listing, c),
            _ => {
                let mut t = snapshots::placeholder(&st.source);
                if ready {
                    // Unchosen: show (and sort by) everything the set holds.
                    let all = st.listing.estimate(i64::MAX);
                    t.label = format!("{} snapshots — {} restore points", st.source.title(), all.count);
                    t.size_bytes = Some(all.bytes);
                }
                t
            }
        };
        match pos {
            Some(p) => self.targets[p] = target,
            None => {
                self.targets.push(target);
                self.sort_targets();
            }
        }
    }

    /// Space on a snapshot target: unmark it, or open the age picker.
    fn toggle_snapshot_target(&mut self, id: &str) {
        if self.selected.remove(id) {
            if let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) {
                self.snaps[i].cutoff = None;
                self.sync_snapshot_target(i);
            }
            self.set_status(StatusKind::Info, "Snapshot selection cleared.");
            return;
        }
        let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) else { return };
        if matches!(self.snaps[i].phase, SnapPhase::Failed(_)) {
            self.load_snapshots(i);
        }
        let default_row = PRESET_DAYS.iter().position(|&d| d == 7).unwrap_or(0);
        self.snap_picker =
            Some(SnapPicker { target_id: id.to_string(), cursor: default_row, custom: String::new() });
    }

    /// True while some snapshot set can't be listed without sudo.
    pub fn snaps_need_auth(&self) -> bool {
        self.snaps.iter().any(|s| s.phase == SnapPhase::NeedsAuth)
    }

    /// `u`: leave the TUI so sudo can ask for a password, then re-list.
    fn request_snap_auth(&mut self) {
        if self.cleanup_running {
            self.set_status(StatusKind::Busy, "Cleanup in progress — try again when it finishes.");
        } else if self.snaps_need_auth() {
            self.pending_snap_auth = true;
        } else {
            self.set_status(StatusKind::Info, "Nothing is waiting on sudo right now.");
        }
    }

    /// The cutoff the picker's current row stands for, if it's valid.
    pub fn picker_cutoff(&self, row: usize) -> Option<Cutoff> {
        let p = self.snap_picker.as_ref()?;
        let now = snapshots::time::now();
        match PRESET_DAYS.get(row) {
            Some(&d) => Some(Cutoff::days(d, now)),
            None => Cutoff::parse(&p.custom, now),
        }
    }

    fn handle_snap_picker_key(&mut self, code: KeyCode) {
        let Some(p) = self.snap_picker.as_mut() else { return };
        let rows = PRESET_DAYS.len() + 1;
        let on_custom = p.cursor == rows - 1;
        match code {
            KeyCode::Esc => {
                self.snap_picker = None;
            }
            KeyCode::Up | KeyCode::Char('k') => p.cursor = p.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                p.cursor = (p.cursor + 1).min(rows - 1)
            }
            KeyCode::Char(c)
                if on_custom
                    && (c.is_ascii_digit() || "-dwmyDWMY".contains(c))
                    && p.custom.len() < 10 =>
            {
                p.custom.push(c)
            }
            KeyCode::Backspace if on_custom => {
                p.custom.pop();
            }
            KeyCode::Char('u') => self.request_snap_auth(),
            KeyCode::Char('r') => {
                let id = p.target_id.clone();
                if let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) {
                    self.load_snapshots(i);
                }
            }
            // Space marks, as everywhere else; Enter does the same here.
            KeyCode::Char(' ') | KeyCode::Enter => self.choose_snapshot_cutoff(),
            _ => {}
        }
    }

    fn choose_snapshot_cutoff(&mut self) {
        let Some(p) = &self.snap_picker else { return };
        let id = p.target_id.clone();
        let Some(i) = self.snaps.iter().position(|s| s.source.target_id() == id) else { return };
        let phase = self.snaps[i].phase.clone();
        if phase != SnapPhase::Ready {
            let msg = match phase {
                SnapPhase::NeedsAuth => "Listing snapshots needs sudo — press u to authenticate.",
                SnapPhase::Loading => "Still listing snapshots…",
                _ => "Couldn't list snapshots — press r to retry (details in the Log tab).",
            };
            self.set_status(StatusKind::Warn, msg);
            return;
        }
        let Some(cutoff) = self.picker_cutoff(p.cursor) else {
            self.set_status(
                StatusKind::Warn,
                "Type a past date (2026-10-01) or an age (45d, 6w, 3m, 1y).",
            );
            return;
        };
        let est = self.snaps[i].listing.estimate(cutoff.ts);
        if est.count == 0 {
            self.set_status(StatusKind::Warn, format!("No snapshots {}.", cutoff.label));
            return;
        }
        let msg = format!(
            "Marked {} snapshot(s) {} (frees {}). ⏎ to review.",
            est.count,
            cutoff.label,
            est.display()
        );
        self.snaps[i].cutoff = Some(cutoff);
        self.sync_snapshot_target(i);
        self.selected.insert(id);
        self.snap_picker = None;
        self.set_status(StatusKind::Info, msg);
    }

    /// Leave the TUI so sudo can ask for a password, then re-list every
    /// snapshot set that was waiting on it.
    fn snapshot_sudo(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        crate::restore_terminal();
        println!("Silt needs sudo to list your system snapshots (the tools only show them to root).");
        println!("(your password goes directly to sudo; Silt never sees it)\n");
        let ok = std::process::Command::new("sudo")
            .arg("-v")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        *terminal = crate::init_terminal();
        terminal.clear()?;
        if !ok {
            self.set_status(StatusKind::Error, "sudo authentication failed — snapshots stay unlisted.");
            return Ok(());
        }
        for i in 0..self.snaps.len() {
            if self.snaps[i].phase == SnapPhase::NeedsAuth {
                self.load_snapshots(i);
            }
        }
        self.set_status(StatusKind::Busy, "Listing snapshots…");
        Ok(())
    }

    fn handle_log_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Down | KeyCode::Char('j')
                if self.log_scroll + 1 < self.log.len() => {
                    self.log_scroll += 1;
                }
            KeyCode::Up | KeyCode::Char('k') => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.log_scroll = self.log.len().saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.log_scroll = 0;
            }
            _ => {}
        }
    }

    // ---- packages tab ----

    /// Take package inventory on a background thread (listing a few thousand
    /// packages can take a second or two).
    fn start_pkg_load(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        let profile = self.profile.clone();
        self.pkg_loading = true;
        self.pkg_rx = Some(rx);
        self.set_status(StatusKind::Busy, "Taking inventory of installed packages…");
        std::thread::Builder::new()
            .name("silt-packages".into())
            .spawn(move || {
                let _ = tx.send(list_installed(&profile));
            })
            .expect("failed to spawn package inventory thread");
    }

    /// Rebuild the filtered + sorted view over `packages`.
    pub fn recompute_pkg_view(&mut self) {
        let filter = self.pkg_filter.to_lowercase();
        let mut view: Vec<usize> = self
            .packages
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                filter.is_empty()
                    || p.name.to_lowercase().contains(&filter)
                    || p.uninstall_ref.to_lowercase().contains(&filter)
            })
            .map(|(i, _)| i)
            .collect();
        match self.pkg_sort {
            PkgSort::Size => {
                view.sort_by_key(|&i| std::cmp::Reverse(self.packages[i].size));
            }
            PkgSort::Name => {
                view.sort_by(|&a, &b| self.packages[a].name.cmp(&self.packages[b].name));
            }
            PkgSort::Source => {
                // Group by source, biggest first within each group.
                view.sort_by(|&a, &b| {
                    let (pa, pb) = (&self.packages[a], &self.packages[b]);
                    pa.source
                        .to_string()
                        .cmp(&pb.source.to_string())
                        .then(pb.size.cmp(&pa.size))
                });
            }
        }
        self.pkg_view = view;
        self.pkg_cursor = self.pkg_cursor.min(self.pkg_view.len().saturating_sub(1));
    }

    /// Re-sort `targets` per `target_sort`, keeping the cursor on the same
    /// target. Unsized targets sink to the bottom of the size order.
    pub fn sort_targets(&mut self) {
        let cursor_id = self.targets.get(self.target_cursor).map(|t| t.id.clone());
        let size = |t: &CleanupTarget| std::cmp::Reverse(t.size_bytes);
        match self.target_sort {
            TargetSort::Size => self.targets.sort_by_key(size),
            // Safest first, biggest first within a tier.
            TargetSort::Caution => self.targets.sort_by_key(|t| {
                let rank = match t.risk {
                    RiskTier::Safe => 0,
                    RiskTier::Moderate => 1,
                    RiskTier::Caution => 2,
                };
                (rank, size(t))
            }),
        }
        if let Some(id) = cursor_id {
            if let Some(pos) = self.targets.iter().position(|t| t.id == id) {
                self.target_cursor = pos;
            }
        }
    }

    /// Package under the Packages-tab cursor, honoring filter + sort.
    pub fn pkg_at_cursor(&self) -> Option<&Package> {
        self.pkg_view
            .get(self.pkg_cursor)
            .map(|&i| &self.packages[i])
    }

    /// All packages currently marked for uninstall.
    pub fn marked_pkgs(&self) -> Vec<&Package> {
        self.packages
            .iter()
            .filter(|p| self.pkg_marked.contains(&p.id))
            .collect()
    }

    /// True when any marked package's uninstall would invoke sudo.
    pub fn pkg_marked_needs_root(&self) -> bool {
        !crate::targets::is_root() && self.marked_pkgs().iter().any(|p| p.needs_root())
    }

    fn handle_pkg_key(&mut self, code: KeyCode) {
        if self.cleanup_running {
            self.set_status(StatusKind::Busy, "Uninstall in progress — see Log tab.");
            return;
        }
        match code {
            KeyCode::Down | KeyCode::Char('j')
                if self.pkg_cursor + 1 < self.pkg_view.len() => {
                    self.pkg_cursor += 1;
                }
            KeyCode::Up | KeyCode::Char('k') => {
                self.pkg_cursor = self.pkg_cursor.saturating_sub(1);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.pkg_cursor = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.pkg_cursor = self.pkg_view.len().saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.pkg_cursor =
                    (self.pkg_cursor + 20).min(self.pkg_view.len().saturating_sub(1));
            }
            KeyCode::PageUp => {
                self.pkg_cursor = self.pkg_cursor.saturating_sub(20);
            }
            KeyCode::Char(' ') => self.toggle_mark_pkg(),
            KeyCode::Char('s') => {
                self.pkg_sort = self.pkg_sort.next();
                self.recompute_pkg_view();
                self.set_status(
                    StatusKind::Info,
                    format!("Sorted by {}.", self.pkg_sort.label()),
                );
            }
            KeyCode::Char('/') => {
                self.pkg_filter_input = true;
                self.set_status(
                    StatusKind::Info,
                    "Filter: type to narrow, Enter keeps it, Esc clears it.",
                );
            }
            KeyCode::Esc if !self.pkg_filter.is_empty() => {
                self.pkg_filter.clear();
                self.recompute_pkg_view();
                self.set_status(StatusKind::Info, "Filter cleared.");
            }
            KeyCode::Char('r') if !self.pkg_loading => {
                self.pkg_marked.clear();
                self.packages.clear();
                self.pkg_view.clear();
                self.start_pkg_load();
            }
            _ => {}
        }
    }

    fn handle_pkg_filter_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => {
                self.pkg_filter_input = false;
                self.set_status(
                    StatusKind::Info,
                    format!("{} packages match.", self.pkg_view.len()),
                );
            }
            KeyCode::Esc => {
                self.pkg_filter_input = false;
                self.pkg_filter.clear();
                self.recompute_pkg_view();
                self.set_status(StatusKind::Info, "Filter cleared.");
            }
            KeyCode::Backspace => {
                self.pkg_filter.pop();
                self.recompute_pkg_view();
            }
            KeyCode::Char(c) => {
                self.pkg_filter.push(c);
                self.pkg_cursor = 0;
                self.recompute_pkg_view();
            }
            _ => {}
        }
    }

    /// Toggle the uninstall mark on the package under the cursor.
    fn toggle_mark_pkg(&mut self) {
        let Some(p) = self.pkg_at_cursor() else {
            return;
        };
        if p.essential {
            self.set_status(
                StatusKind::Warn,
                format!("▲ {} is a core system package — Silt won't remove it.", p.name),
            );
            return;
        }
        if p.uninstall_command().is_none() {
            self.set_status(
                StatusKind::Warn,
                format!("Silt can't uninstall {} (unsupported source).", p.name),
            );
            return;
        }
        let (id, name, size) = (p.id.clone(), p.name.clone(), p.size);
        if self.pkg_marked.remove(&id) {
            self.set_status(StatusKind::Info, format!("Unmarked {name}"));
        } else {
            self.pkg_marked.insert(id);
            self.set_status(
                StatusKind::Info,
                format!("Marked {name} ({}) for uninstall", crate::ui::human(size)),
            );
        }
    }

    // ---- apps tab ----

    /// Inventory apps on a background thread (sizing every bundle and its
    /// leftovers takes a few seconds).
    fn start_app_load(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.app_loading = true;
        self.app_rx = Some(rx);
        self.set_status(StatusKind::Busy, "Taking inventory of apps and their leftovers…");
        std::thread::Builder::new()
            .name("silt-apps".into())
            .spawn(move || {
                let _ = tx.send(crate::apps::list_installed());
            })
            .expect("failed to spawn app inventory thread");
    }

    /// Rebuild the filtered + sorted view over `apps`.
    pub fn recompute_app_view(&mut self) {
        let filter = self.app_filter.to_lowercase();
        let mut view: Vec<usize> = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                filter.is_empty()
                    || a.name.to_lowercase().contains(&filter)
                    || a.bundle_id.as_ref().is_some_and(|b| b.to_lowercase().contains(&filter))
            })
            .map(|(i, _)| i)
            .collect();
        let apps = &self.apps;
        match self.app_sort {
            AppSort::Size => view.sort_by_key(|&i| std::cmp::Reverse(apps[i].total_size())),
            AppSort::LeastUsed => view.sort_by(|&a, &b| {
                // Oldest launch first; unknown counts as never (top).
                let (x, y) = (&apps[a], &apps[b]);
                x.last_used
                    .unwrap_or(0)
                    .cmp(&y.last_used.unwrap_or(0))
                    .then(y.total_size().cmp(&x.total_size()))
            }),
            AppSort::Name => view.sort_by(|&a, &b| {
                apps[a].name.to_lowercase().cmp(&apps[b].name.to_lowercase())
            }),
        }
        self.app_view = view;
        self.app_cursor = self.app_cursor.min(self.app_view.len().saturating_sub(1));
    }

    pub fn app_at_cursor(&self) -> Option<&InstalledApp> {
        self.app_view.get(self.app_cursor).map(|&i| &self.apps[i])
    }

    pub fn marked_apps(&self) -> Vec<&InstalledApp> {
        self.apps
            .iter()
            .filter(|a| self.app_marked.contains(&a.id))
            .collect()
    }

    /// Bundle + leftover bytes of every app marked for deep uninstall.
    pub fn marked_apps_total(&self) -> u64 {
        self.marked_apps().iter().map(|a| a.total_size()).sum()
    }

    pub fn app_marked_needs_root(&self) -> bool {
        !crate::targets::is_root() && self.marked_apps().iter().any(|a| a.needs_root)
    }

    fn handle_app_key(&mut self, code: KeyCode) {
        if self.cleanup_running {
            self.set_status(StatusKind::Busy, "Uninstall in progress — see Log tab.");
            return;
        }
        let last = self.app_view.len().saturating_sub(1);
        match code {
            KeyCode::Down | KeyCode::Char('j') if self.app_cursor < last => {
                self.app_cursor += 1;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.app_cursor = self.app_cursor.saturating_sub(1);
            }
            KeyCode::Home | KeyCode::Char('g') => self.app_cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.app_cursor = last,
            KeyCode::PageDown => self.app_cursor = (self.app_cursor + 20).min(last),
            KeyCode::PageUp => self.app_cursor = self.app_cursor.saturating_sub(20),
            KeyCode::Char(' ') => self.toggle_mark_app(),
            KeyCode::Char('s') => {
                self.app_sort = self.app_sort.next();
                self.app_cursor = 0;
                self.recompute_app_view();
                self.set_status(StatusKind::Info, format!("Sorted by {}.", self.app_sort.label()));
            }
            KeyCode::Char('o') => {
                if let Some(path) = self.app_at_cursor().and_then(|a| a.path.parent()) {
                    let path = path.to_path_buf();
                    match crate::platform::open_in_file_manager(&path) {
                        Ok(_) => self.set_status(
                            StatusKind::Info,
                            format!("Opening {} in file manager…", path.display()),
                        ),
                        Err(e) => self.set_status(
                            StatusKind::Error,
                            format!("Couldn't open file manager: {e}"),
                        ),
                    }
                }
            }
            KeyCode::Char('/') => {
                self.app_filter_input = true;
                self.set_status(
                    StatusKind::Info,
                    "Filter: type to narrow, Enter keeps it, Esc clears it.",
                );
            }
            KeyCode::Esc if !self.app_filter.is_empty() => {
                self.app_filter.clear();
                self.recompute_app_view();
                self.set_status(StatusKind::Info, "Filter cleared.");
            }
            KeyCode::Char('r') if !self.app_loading => {
                self.app_marked.clear();
                self.apps.clear();
                self.app_view.clear();
                self.start_app_load();
            }
            _ => {}
        }
    }

    fn handle_app_filter_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => {
                self.app_filter_input = false;
                self.set_status(StatusKind::Info, format!("{} apps match.", self.app_view.len()));
            }
            KeyCode::Esc => {
                self.app_filter_input = false;
                self.app_filter.clear();
                self.recompute_app_view();
                self.set_status(StatusKind::Info, "Filter cleared.");
            }
            KeyCode::Backspace => {
                self.app_filter.pop();
                self.recompute_app_view();
            }
            KeyCode::Char(c) => {
                self.app_filter.push(c);
                self.app_cursor = 0;
                self.recompute_app_view();
            }
            _ => {}
        }
    }

    /// Toggle the deep-uninstall mark on the app under the cursor.
    fn toggle_mark_app(&mut self) {
        let Some(a) = self.app_at_cursor() else {
            return;
        };
        if let Some(why) = a.protected {
            self.set_status(
                StatusKind::Warn,
                format!("▲ {} is {why} — Silt won't remove it.", a.name),
            );
            return;
        }
        let (id, name, size, n) = (a.id.clone(), a.name.clone(), a.total_size(), a.removable_leftovers().count());
        if self.app_marked.remove(&id) {
            self.set_status(StatusKind::Info, format!("Unmarked {name}"));
        } else {
            self.app_marked.insert(id);
            self.set_status(
                StatusKind::Info,
                format!(
                    "Marked {name} for deep uninstall ({}, app + {n} leftover item(s))",
                    crate::ui::human(size)
                ),
            );
        }
    }

    fn handle_confirm_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                self.confirm_pending = false;
                if self.selection_needs_root() {
                    // Sudo must prompt on a real terminal, not inside raw
                    // mode; the run loop suspends the TUI first.
                    self.pending_root_auth = true;
                } else {
                    self.execute_all(false);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.confirm_pending = false;
                self.push_log("Cancelled. Nothing was deleted.");
                self.set_status(StatusKind::Info, "Cancelled — everything stays put.");
            }
            _ => {}
        }
    }

    // ---- plan + execution ----

    pub fn selected_targets(&self) -> Vec<&CleanupTarget> {
        self.targets
            .iter()
            .filter(|t| self.selected.contains(&t.id))
            .collect()
    }

    /// Write the full plan (every selection across all tabs) to the log.
    fn show_cleanup_plan(&mut self) {
        let mut lines = vec![String::new(), "=== CLEANUP PLAN ===".to_string()];
        let mut has_caution = false;
        if !self.marked.is_empty() {
            lines.push(format!("Directories ({}):", self.marked.len()));
            for m in &self.marked {
                lines.push(format!(
                    "  {} — {}",
                    m.path.display(),
                    crate::ui::human(m.size)
                ));
            }
        }
        let targets = self.selected_targets();
        if !targets.is_empty() {
            lines.push(format!("Targets ({}):", targets.len()));
            for t in targets {
                lines.push(format!(
                    "  [{}] {} — {}",
                    t.risk,
                    t.label,
                    t.size_bytes.map(crate::ui::human).unwrap_or_else(|| "size unknown".into())
                ));
                lines.extend(t.plan_preview().into_iter().map(|l| format!("  {l}")));
                if t.risk == RiskTier::Caution {
                    has_caution = true;
                }
            }
        }
        let pkgs = self.marked_pkgs();
        if !pkgs.is_empty() {
            lines.push(format!("Packages to uninstall ({}):", pkgs.len()));
            for p in pkgs {
                lines.push(format!(
                    "  {} ({}, {})",
                    p.name,
                    p.source,
                    crate::ui::human(p.size)
                ));
            }
        }
        let apps = self.marked_apps();
        if !apps.is_empty() {
            lines.push(format!("Apps to deep-uninstall ({}):", apps.len()));
            for a in apps {
                lines.push(format!(
                    "  {} — app {} + {} leftover item(s) {}",
                    a.name,
                    crate::ui::human(a.app_size),
                    a.removable_leftovers().count(),
                    crate::ui::human(a.leftover_size())
                ));
                lines.push(format!("    {}", a.path.display()));
                for l in &a.leftovers {
                    match l.blocked {
                        None => lines.push(format!("    {}", l.path.display())),
                        Some(why) => {
                            lines.push(format!("    (skipped, {why}) {}", l.path.display()))
                        }
                    }
                }
            }
        }
        lines.push(format!(
            "Estimated reclaim: {}",
            crate::ui::human(self.selection_total())
        ));
        lines.push("This deletes for real — there is no undo.".into());
        if has_caution {
            lines.push(
                "WARNING: selection includes Caution-tier targets that may contain real data."
                    .into(),
            );
        }
        for l in lines {
            self.push_log(l);
        }
        self.set_status(StatusKind::Warn, "Confirm cleanup: y executes, n/Esc cancels.");
    }

    /// Leave the TUI, let sudo prompt for a password on the real terminal,
    /// then come back and run the cleanup. Keystrokes go straight to sudo;
    /// the event loop never sees them.
    fn sudo_gate_and_execute(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        // Cached credentials (or NOPASSWD)? Then no prompt is needed and the
        // screen doesn't have to blink at all.
        let cached = std::process::Command::new("sudo")
            .args(["-n", "-v"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if cached {
            self.execute_all(false);
            return Ok(());
        }

        let mut reasons: Vec<String> = Vec::new();
        if self.marked_needs_root() {
            reasons.push("root-owned folders you marked".into());
        }
        reasons.extend(
            self.selected_targets()
                .iter()
                .filter(|t| t.needs_sudo())
                .map(|t| t.label.clone()),
        );
        if self.pkg_marked_needs_root() {
            reasons.push("uninstalling packages".into());
        }
        if self.app_marked_needs_root() {
            reasons.push("removing root-owned app files".into());
        }

        crate::restore_terminal();
        println!("Silt needs sudo for: {}", reasons.join(", "));
        println!("(your password goes directly to sudo; Silt never sees it)\n");
        let authed = std::process::Command::new("sudo")
            .arg("-v")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if !authed {
            *terminal = crate::init_terminal();
            terminal.clear()?;
            self.push_log("ERROR: sudo authentication failed; nothing was run.");
            self.set_status(StatusKind::Error, "sudo authentication failed — nothing was run.");
            return Ok(());
        }

        // Did the credentials actually cache? On systems with
        // `timestamp_timeout=0` sudo authenticates but stores no timestamp, so
        // the threaded `sudo -n` path can never work. Detect that and run the
        // cleanup inline instead, letting each sudo command prompt on the
        // terminal that's still suspended below us.
        let caches = std::process::Command::new("sudo")
            .args(["-n", "-v"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if caches {
            *terminal = crate::init_terminal();
            terminal.clear()?;
            self.execute_all(false);
        } else {
            println!("(sudo won't cache credentials here — you may be prompted per step)\n");
            let handle = self.execute_all(true);
            let _ = handle.join();
            *terminal = crate::init_terminal();
            terminal.clear()?;
        }
        Ok(())
    }

    /// Spawn one worker that cleans everything selected across all tabs:
    /// marked directories, then cleanup targets, then package uninstalls.
    /// Directory and package marks are drained up front; targets leave the
    /// selection as each one succeeds. `interactive` picks the sudo mode:
    /// `false` uses `sudo -n` (needs cached credentials — the normal path);
    /// `true` lets sudo prompt on the terminal, for systems that refuse to
    /// cache. The join handle lets the interactive caller block while the TUI
    /// is suspended so the prompt is visible.
    fn execute_all(&mut self, interactive: bool) -> std::thread::JoinHandle<()> {
        let marks = std::mem::take(&mut self.marked);
        let targets: Vec<CleanupTarget> =
            self.selected_targets().into_iter().cloned().collect();
        let pkgs: Vec<Package> = self.marked_pkgs().into_iter().cloned().collect();
        self.pkg_marked.clear();
        let apps: Vec<InstalledApp> = self.marked_apps().into_iter().cloned().collect();
        self.app_marked.clear();

        // Everything this run may change on disk, so the Directories tree
        // can be patched (not rescanned wholesale) once it finishes.
        let mut touched: Vec<PathBuf> = marks.iter().map(|m| m.path.clone()).collect();
        touched.extend(targets.iter().flat_map(|t| t.paths.iter().cloned()));
        if !pkgs.is_empty() {
            touched.extend(pkgs.iter().flat_map(|p| p.leftover_dirs()));
            touched.extend(
                ["/usr", "/opt", "/var/lib/flatpak", "/var/lib/snapd"].map(PathBuf::from),
            );
            if let Some(home) = dirs::home_dir() {
                touched.push(home.join(".local/share/flatpak"));
            }
        }
        self.cleanup_touched = touched;

        let (tx, rx) = std::sync::mpsc::channel();
        self.cleanup_rx = Some(rx);
        self.cleanup_running = true;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cleanup_cancel = cancel.clone();
        self.reclaimed_this_run = 0;
        self.cleanup_failures = 0;
        self.push_log("--- executing cleanup ---");
        self.set_status(StatusKind::Busy, "Executing cleanup… (x to cancel)");
        self.tab = Tab::Log;
        std::thread::Builder::new()
            .name("silt-cleanup".into())
            .spawn(move || {
                // Keep the sudo timestamp fresh: a multi-gigabyte cleanup can
                // easily outlast the 15-minute default and would otherwise
                // start failing partway through.
                let _keepalive = crate::targets::SudoKeepalive::start();
                let stop = || cancel.load(Ordering::Relaxed);
                if !marks.is_empty() && !stop() {
                    let _ = tx.send(CleanupMsg::Line("-- directories --".into()));
                    delete_marked_worker(&tx, marks, interactive, &cancel);
                }
                if !targets.is_empty() && !stop() {
                    let _ = tx.send(CleanupMsg::Line("-- targets --".into()));
                    clean_targets_worker(&tx, targets, interactive, &cancel);
                }
                if !pkgs.is_empty() && !stop() {
                    let _ = tx.send(CleanupMsg::Line("-- packages --".into()));
                    uninstall_pkgs_worker(&tx, pkgs, interactive, &cancel);
                }
                if !apps.is_empty() && !stop() {
                    let _ = tx.send(CleanupMsg::Line("-- apps --".into()));
                    uninstall_apps_worker(&tx, apps, interactive, &cancel);
                }
                let _ = tx.send(CleanupMsg::AllDone);
            })
            .expect("failed to spawn cleanup thread")
    }
}

// ---- cleanup workers (run on the cleanup thread) ----

/// Run every selected registry target, measuring real reclaim per target.
fn clean_targets_worker(
    tx: &Sender<CleanupMsg>,
    targets: Vec<CleanupTarget>,
    interactive: bool,
    cancel: &AtomicBool,
) {
    let mut failures = 0usize;
    for target in targets {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let _ = tx.send(CleanupMsg::Line(format!(">> {}", target.label)));
        // Measure real occupancy before deleting so the reported reclaim
        // reflects what actually got freed, not the pre-run estimate.
        // Pure-command targets (no walkable paths) fall back to the estimate.
        let has_paths = !target.paths.is_empty();
        let sized = |t: &CleanupTarget| -> u64 {
            t.paths
                .iter()
                .map(|p| crate::scanner::walker::path_size(p))
                .sum()
        };
        let before = if has_paths {
            sized(&target)
        } else {
            target.size_bytes.unwrap_or(0)
        };
        // The log is emitted whether or not the target failed — the command
        // line and its stderr are the only way to see why something didn't
        // get deleted.
        let outcome = target.execute_cancellable(interactive, cancel);
        for l in &outcome.log {
            let _ = tx.send(CleanupMsg::Line(format!("   {l}")));
        }
        for e in &outcome.errors {
            let _ = tx.send(CleanupMsg::Line(format!("   ERROR: {e}")));
        }
        // Partial success still frees bytes, so measure regardless of errors
        // rather than crediting zero.
        let (reclaimed, new_size) = if has_paths {
            let after = sized(&target);
            (before.saturating_sub(after), Some(after))
        } else if outcome.ok() {
            (before, None)
        } else {
            (0, None)
        };
        if !outcome.ok() {
            failures += 1;
        }
        let _ = tx.send(CleanupMsg::TargetDone {
            id: target.id.clone(),
            ok: outcome.ok(),
            reclaimed,
            new_size,
        });
    }
    if failures > 0 {
        let _ = tx.send(CleanupMsg::Line(format!(
            "--- {failures} target(s) had failures; nothing above was a preview ---"
        )));
    }
}

/// Delete every hand-marked path from the Directories tab.
fn delete_marked_worker(
    tx: &Sender<CleanupMsg>,
    marks: Vec<Mark>,
    interactive: bool,
    cancel: &AtomicBool,
) {
    let am_root = crate::targets::is_root();
    for m in marks {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let display = m.path.display().to_string();
        let _ = tx.send(CleanupMsg::Line(format!(">> {display}")));
        // `remove_marked` tries the direct filesystem removal and escalates
        // to `sudo rm -rf` when that fails and the path is still there —
        // root-owned files nested inside an otherwise-ours directory would
        // otherwise strand it. `interactive` picks the sudo mode, mirroring
        // the target cleanup path.
        let result = crate::targets::remove_marked(
            &m.path,
            am_root || !path_needs_root(&m.path),
            interactive,
            cancel,
        );
        match result {
            Ok(()) => {
                let _ = tx.send(CleanupMsg::Line(format!("   removed {display}")));
                let _ = tx.send(CleanupMsg::TargetDone {
                    id: format!("\0mark:{display}"),
                    ok: true,
                    reclaimed: m.size,
                    new_size: Some(0),
                });
            }
            Err(e) => {
                let _ = tx.send(CleanupMsg::Line(format!("   ERROR: {e:#}")));
                let _ = tx.send(CleanupMsg::TargetDone {
                    id: format!("\0mark:{display}"),
                    // A user cancel isn't a failure to report.
                    ok: cancel.load(Ordering::Relaxed),
                    reclaimed: 0,
                    new_size: None,
                });
            }
        }
    }
}

/// Uninstall every marked package. After a successful uninstall of a system
/// package, exact-name per-user leftovers (`platform::leftover_dirs`)
/// are purged too.
fn uninstall_pkgs_worker(
    tx: &Sender<CleanupMsg>,
    pkgs: Vec<Package>,
    interactive: bool,
    cancel: &AtomicBool,
) {
    let am_root = crate::targets::is_root();
    for pkg in pkgs {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let _ = tx.send(CleanupMsg::Line(format!(
            ">> {} ({}, {})",
            pkg.name,
            pkg.source,
            crate::ui::human(pkg.size)
        )));
        let Some((cmd, args, needs_root)) = pkg.uninstall_command() else {
            let _ = tx.send(CleanupMsg::Line("   ERROR: unsupported source".into()));
            continue;
        };
        let (program, full_args) = if needs_root && !am_root {
            let mut a = if interactive {
                vec![cmd]
            } else {
                vec!["-n".to_string(), cmd]
            };
            a.extend(args);
            ("sudo".to_string(), a)
        } else {
            (cmd, args)
        };
        let _ = tx.send(CleanupMsg::Line(format!(
            "   $ {program} {}",
            full_args.join(" ")
        )));
        let output = std::process::Command::new(&program).args(&full_args).output();
        let ok = match output {
            Ok(out) => {
                for line in String::from_utf8_lossy(&out.stdout).lines().take(20) {
                    let _ = tx.send(CleanupMsg::Line(format!("   {line}")));
                }
                for line in String::from_utf8_lossy(&out.stderr).lines().take(10) {
                    let _ = tx.send(CleanupMsg::Line(format!("   ! {line}")));
                }
                if !out.status.success() {
                    let _ = tx.send(CleanupMsg::Line(format!(
                        "   ERROR: {program} exited with {}",
                        out.status
                    )));
                }
                out.status.success()
            }
            Err(e) => {
                let _ = tx.send(CleanupMsg::Line(format!("   ERROR: running {program}: {e}")));
                false
            }
        };
        let mut reclaimed = if ok { pkg.size } else { 0 };
        if ok {
            // Purge leftover per-user data (only for sources that opt in;
            // flatpak/snap purge their own via their uninstall flags).
            for dir in pkg.leftover_dirs() {
                let bytes = crate::scanner::walker::path_size(&dir);
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => {
                        reclaimed += bytes;
                        let _ = tx.send(CleanupMsg::Line(format!(
                            "   purged leftover data {} ({})",
                            dir.display(),
                            crate::ui::human(bytes)
                        )));
                    }
                    Err(e) => {
                        let _ = tx.send(CleanupMsg::Line(format!(
                            "   ! couldn't purge {}: {e}",
                            dir.display()
                        )));
                    }
                }
            }
        }
        let _ = tx.send(CleanupMsg::TargetDone {
            id: format!("\0pkg:{}", pkg.id),
            ok,
            reclaimed,
            new_size: None,
        });
    }
}

/// Deep-uninstall every marked app: quit it if running, delete the bundle,
/// then every leftover. Leftovers are only touched once the bundle is gone,
/// so a failed uninstall never strips a still-installed app of its data.
fn uninstall_apps_worker(
    tx: &Sender<CleanupMsg>,
    apps: Vec<InstalledApp>,
    interactive: bool,
    cancel: &AtomicBool,
) {
    let am_root = crate::targets::is_root();
    let send = |l: String| {
        let _ = tx.send(CleanupMsg::Line(l));
    };
    let remove = |p: &std::path::Path| {
        crate::targets::remove_marked(p, am_root || !path_needs_root(p), interactive, cancel)
    };
    let app_roots: Vec<PathBuf> = std::iter::once(PathBuf::from("/Applications"))
        .chain(dirs::home_dir().map(|h| h.join("Applications")))
        .collect();
    for app in apps {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        send(format!(
            ">> {} ({}, {} leftover item(s))",
            app.name,
            crate::ui::human(app.total_size()),
            app.removable_leftovers().count()
        ));
        let done = |ok: bool, reclaimed: u64| {
            let _ = tx.send(CleanupMsg::TargetDone {
                id: format!("\0app:{}", app.id),
                ok,
                reclaimed,
                new_size: None,
            });
        };
        // A removable app is a `.app` bundle, or a bundle-less install folder
        // that sits directly in an Applications folder (/Applications/Factorio).
        let removable_shape = app.path.extension().is_some_and(|e| e == "app")
            || app.path.parent().is_some_and(|p| app_roots.iter().any(|r| r == p));
        if app.protected.is_some() || !removable_shape {
            send(format!("   ERROR: refusing to remove {}", app.path.display()));
            done(false, 0);
            continue;
        }
        if let Some(line) = crate::platform::quit_app(&app) {
            send(format!("   {line}"));
        }
        if let Err(e) = remove(&app.path) {
            send(format!("   ERROR: {}: {e:#}", app.path.display()));
            send("   app left in place; leftovers untouched".into());
            done(false, 0);
            continue;
        }
        send(format!("   removed {}", app.path.display()));
        let mut reclaimed = app.app_size;
        let mut ok = true;
        let mut skipped = 0usize;
        for l in &app.leftovers {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(why) = l.blocked {
                send(format!("   skipped {} ({why})", l.path.display()));
                skipped += 1;
                continue;
            }
            match remove(&l.path) {
                Ok(()) => {
                    reclaimed += l.size;
                    send(format!(
                        "   removed {} ({})",
                        l.path.display(),
                        crate::ui::human(l.size)
                    ));
                }
                Err(e) => {
                    ok = false;
                    send(format!("   ERROR: {}: {e:#}", l.path.display()));
                }
            }
        }
        // Vendor folders ("/Applications/Adobe Foo/") go too once empty.
        if let Some(parent) = app.path.parent() {
            if !app_roots.iter().any(|r| r == parent) && std::fs::remove_dir(parent).is_ok() {
                send(format!("   removed empty folder {}", parent.display()));
            }
        }
        if skipped > 0 {
            send(format!(
                "   {skipped} protected container(s) left — grant your terminal Full Disk Access \
                 (System Settings › Privacy & Security), restart Silt and delete them from the Directories tab"
            ));
        }
        done(ok, reclaimed);
    }
}

use crate::targets::path_needs_root;

/// Sort order for the Targets tab. `s` cycles through these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSort {
    Size,
    Caution,
}

impl TargetSort {
    pub fn next(self) -> TargetSort {
        match self {
            TargetSort::Size => TargetSort::Caution,
            TargetSort::Caution => TargetSort::Size,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TargetSort::Size => "size",
            TargetSort::Caution => "caution level",
        }
    }
}

// ---- session log persistence ----

/// Format the current wall-clock time as a safe filename component.
fn session_timestamp() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = d / 86400;
    let t = d % 86400;
    let h = t / 3600;
    let m = (t % 3600) / 60;
    let s = t % 60;

    // Civil date from a day count (Rata Die algorithm, Howard Hinnant).
    let z = days as i64 + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    let day = doy - (153 * mp + 2) / 5 + 1;

    format!("{:04}-{:02}-{:02}T{h:02}-{m:02}-{s:02}", year, month, day)
}

/// Log directory inside the XDG data home.
fn log_dir() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|d| d.join("silt").join("logs"))
}

impl App {
    /// Write the current in-memory log to a dated file under
    /// `~/.local/share/silt/logs/`. Silently ignore failures (the log is a
    /// convenience, not critical).
    pub fn save_log(&self) {
        let Some(dir) = log_dir() else { return };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("silt: failed to create log dir {}: {e}", dir.display());
            return;
        }
        let path = dir.join(format!("silt-{}.log", self.session_label));
        let content = self.log.join("\n") + "\n";
        if let Err(e) = std::fs::write(&path, &content) {
            eprintln!("silt: failed to write session log {}: {e}", path.display());
        }
    }
}
