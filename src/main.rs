//! dulive – a live disk-usage tree. Watches a directory with inotify and shows sizes,
//! growth, moves and deletions as they happen.

mod app;
mod icons;
mod model;
mod ui;

use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use color_eyre::eyre::{Result, WrapErr, eyre};
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, Event as TermEvent, KeyEventKind},
};
use tracing::{debug, info, info_span, instrument};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    app::App,
    icons::IconSet,
    model::{Scope, Tree},
};

/// Live disk-usage tree for a directory.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// Directory to watch.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Directory for log files (default: $XDG_STATE_HOME/dulive). Level via DULIVE_LOG.
    #[arg(long)]
    log_dir: Option<PathBuf>,
    /// File-type icons. `nerd` needs a Nerd Font in the terminal.
    #[arg(long, value_enum, default_value_t = IconSet::Nerd)]
    icons: IconSet,
    /// Descend into other filesystems (by default mount points are skipped, like `du -x`,
    /// which keeps /proc, /sys and WSL's /mnt/c out of a scan of /).
    #[arg(long)]
    cross_filesystems: bool,
    /// Skip a path and everything under it. Repeatable, e.g. `--exclude /nix/store`.
    #[arg(long, value_name = "PATH")]
    exclude: Vec<PathBuf>,
    /// Scan /nix/store too. It is skipped by default: millions of read-only files that
    /// change only on builds and GC, and enough directories to exhaust inotify watches.
    #[arg(long)]
    include_nix_store: bool,
}

/// Most events a single loop iteration applies, so a flood cannot starve key handling.
const MAX_BATCH: usize = 20_000;
const POLL: Duration = Duration::from_millis(50);
/// Time spent scanning per loop iteration before the UI redraws and reads keys.
const SCAN_BUDGET: Duration = Duration::from_millis(40);

fn main() -> Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    let root = cli
        .path
        .canonicalize()
        .wrap_err_with(|| format!("cannot resolve {}", cli.path.display()))?;
    if !root.is_dir() {
        return Err(eyre!("{} is not a directory", root.display()));
    }
    let (_log_guard, log_dir, flow) = init_logging(cli.log_dir.clone())?;

    let session_id = format!(
        "{:x}-{:x}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
    );
    let _session = info_span!("session", %session_id, root = %root.display()).entered();
    info!(log_dir = %log_dir.display(), "starting");

    let scope = build_scope(&root, &cli, &log_dir)?;
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, root, scope, cli.icons, &session_id, flow);
    ratatui::restore();
    if let Err(e) = &result {
        tracing::error!(error = ?e, "exiting with error");
    }
    info!("stopped");
    result
}

fn build_scope(root: &std::path::Path, cli: &Cli, log_dir: &std::path::Path) -> Result<Scope> {
    use std::os::unix::fs::MetadataExt;
    let one_filesystem = if cli.cross_filesystems {
        None
    } else {
        Some(std::fs::metadata(root).wrap_err_with(|| format!("cannot stat {}", root.display()))?.dev())
    };
    // Excludes that do not exist are kept as given, so a path created later is still
    // skipped. Relative ones are taken from the current directory, like any CLI path.
    let mut excludes = cli
        .exclude
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| std::path::absolute(p).unwrap_or_else(|_| p.clone())))
        .collect::<Vec<_>>();
    let store = std::path::Path::new("/nix/store");
    if !cli.include_nix_store && store.starts_with(root) && store != root {
        info!("excluding /nix/store by default because it sits under the root (pass --include-nix-store to scan it)");
        excludes.push(store.to_path_buf());
    }
    // Our own log grows on every batch, and watching it would make each batch cause the
    // next, forever.
    let log_dir = log_dir.canonicalize().unwrap_or_else(|_| log_dir.to_path_buf());
    if log_dir.starts_with(root) {
        info!(log_dir = %log_dir.display(), "excluding our own log directory so writing a log line is not itself a change");
        excludes.push(log_dir);
    }
    info!(one_filesystem = one_filesystem.is_some(), excludes = ?excludes, "scan scope chosen");
    Ok(Scope { one_filesystem, excludes })
}

/// dulive's components for the flow view, left to right in the direction data moves: keys and
/// the loop drive the app, the app drives the tree, and both touch the kernel.
pub fn topology() -> flowmap::Topology {
    flowmap::Topology::new("dulive")
        .column("Input")
        .node("loop", "Event loop", &["dulive"])
        .node("ui", "Render", &["dulive::ui"])
        .column("App")
        .node("app", "App state", &["dulive::app"])
        // Loads ~/.config/theme/palette.toml and reloads it on change; spans carry peer = "theme_file".
        .node("palette", "Theme", &["palette"])
        .column("Tree")
        .node("tree", "Size tree", &["dulive::model"])
        .column("Kernel")
        .node("inotify", "inotify", &[])
        .node("filesystem", "filesystem", &[])
        .node("theme_file", "Theme file", &[])
}

fn init_logging(dir: Option<PathBuf>) -> Result<(tracing_appender::non_blocking::WorkerGuard, PathBuf, flowmap::Flow)> {
    let dir = match dir {
        Some(d) => d,
        None => std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .ok_or_else(|| eyre!("neither XDG_STATE_HOME nor HOME is set, pass --log-dir"))?
            .join("dulive"),
    };
    std::fs::create_dir_all(&dir).wrap_err_with(|| format!("cannot create log dir {}", dir.display()))?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("dulive")
        .filename_suffix("log")
        .max_log_files(7)
        .build(&dir)
        .wrap_err("cannot open log file")?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let (flow_layer, flow) = flowmap::layer(&topology());
    // The EnvFilter is a global layer, so the file log and the flow view see the same events.
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_env("DULIVE_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
        .with(tracing_subscriber::fmt::layer().with_writer(writer).with_ansi(false))
        .with(flow_layer)
        .with(tracing_error::ErrorLayer::default())
        .init();
    Ok((guard, dir, flow))
}

#[instrument(skip_all)]
fn run(
    terminal: &mut DefaultTerminal,
    root: PathBuf,
    scope: Scope,
    icons: IconSet,
    session_id: &str,
    flow: flowmap::Flow,
) -> Result<()> {
    // Directories are watched one by one as the scan reaches them (see Tree), rather
    // than with one recursive watch on the root, which would walk the whole tree up front
    // with no way to skip mounts or excludes.
    let (tx, rx) = mpsc::channel();
    let watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .wrap_err("cannot create inotify watcher")?;

    let mut app = App::new(Tree::new(root, scope), Some(watcher));
    app.icons = icons;
    app.scan_trace = format!("{session_id}-scan");
    app.flow = Some(flowmap::FlowView::new(flow));
    info!(?icons, scan_trace = %app.scan_trace, "icon set chosen");

    // Live theme reload; palette logs why if it cannot watch, and the theme stays as loaded.
    let _theme_watch = palette::watch().ok();
    let mut theme_generation = palette::generation();

    let mut seq: u64 = 0;
    let mut next_id = || {
        seq += 1;
        format!("{session_id}-{seq}")
    };

    while !app.quit {
        // The loop only draws when something changed, so a theme reload has to say so.
        let generation = palette::generation();
        if generation != theme_generation {
            debug!(generation, "theme reloaded; redrawing with the new colours");
            theme_generation = generation;
            app.dirty = true;
        }
        if app.dirty {
            terminal.draw(|f| ui::draw(f, &mut app))?;
            app.dirty = false;
        }
        if app.scanning {
            // Events stay queued in the channel until the tree is complete.
            app.scan_step(SCAN_BUDGET);
        } else {
            let batch: Vec<_> = rx.try_iter().take(MAX_BATCH).collect();
            if !batch.is_empty() {
                let id = next_id();
                app.apply_fs(batch, &id);
            }
        }
        app.tick(Instant::now());

        // Don't sleep between scan slices, only check for keys.
        let wait = if app.scanning { Duration::ZERO } else { POLL };
        if event::poll(wait)? {
            match event::read()? {
                TermEvent::Key(k) if k.kind == KeyEventKind::Press => {
                    let id = next_id();
                    app.on_key(k, &id);
                }
                TermEvent::Resize(w, h) => {
                    debug!(w, h, "terminal resized");
                    app.dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(())
}
