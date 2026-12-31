//! Rendering: header, size tree, event log, footer.

use std::{path::Path, time::Instant};

use palette::tui::{self as p, chrome};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Cell, List, ListItem, Row, Table, TableState},
};

use crate::{
    icons::{self, IconSet},
    app::{App, FLASH},
    model::{ChangeKind, ROOT},
};

const BAR_WIDTH: usize = 24;

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn signed(delta: i64) -> String {
    let sign = if delta < 0 { '-' } else { '+' };
    format!("{sign}{}", human(delta.unsigned_abs()))
}

fn color(kind: ChangeKind) -> Color {
    match kind {
        ChangeKind::Created | ChangeKind::Grew => p::ok(),
        ChangeKind::Shrank | ChangeKind::Deleted => p::error(),
        ChangeKind::Moved => p::info(),
        ChangeKind::Rescanned => p::warn(),
    }
}

fn bar(fraction: f64) -> String {
    let filled = ((fraction.clamp(0.0, 1.0)) * BAR_WIDTH as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(BAR_WIDTH - filled))
}

fn rel<'a>(root: &Path, p: &'a Path) -> std::borrow::Cow<'a, str> {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy()
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    if app.show_flow
        && let Some(view) = app.flow.as_mut()
    {
        view.render(f, area);
        return;
    }
    let [header, body, footer] = chrome::frame(f, area);
    let log_h = if app.show_log { Constraint::Percentage(35) } else { Constraint::Length(0) };
    let [tree, log] = Layout::vertical([Constraint::Min(3), log_h]).areas(body);

    let t = &app.tree;
    let mut segs = vec![
        Line::from(Span::raw(t.root().display().to_string()).fg(p::info())),
        Line::from(format!("{}  {} files", human(t.total_size()), t.total_files())),
        Line::from(format!("{} events/s", app.events_per_sec)),
    ];
    let state: Vec<Span> = vec![
            if app.scanning {
                Span::raw(format!(
                    "scanning… {} dirs read, {} queued, {:.0}s  ",
                    t.total_dirs().saturating_sub(t.pending_len()),
                    t.pending_len(),
                    app.scan_started.elapsed().as_secs_f64()
                ))
                .fg(p::info())
            } else {
                Span::raw("")
            },
            if t.scan_errors() > 0 {
                Span::raw(format!("{} unreadable  ", t.scan_errors())).fg(p::warn())
            } else {
                Span::raw("")
            },
            if t.skipped().is_empty() {
                Span::raw("")
            } else {
                Span::raw(format!("{} skipped  ", t.skipped().len())).fg(p::muted())
            },
            if app.unwatched > 0 {
                Span::raw(format!("{} not live", app.unwatched)).fg(p::warn())
            } else {
                Span::raw("")
            },
    ];
    if state.iter().any(|s| !s.content.is_empty()) {
        segs.push(Line::from(state));
    }
    f.render_widget(chrome::bar(chrome::header("dulive", segs)), header);

    draw_tree(f, app, tree);
    if app.show_log {
        draw_log(f, app, log);
    }

    let problem = app
        .flow
        .as_ref()
        .and_then(|v| v.flow().latest_problem(std::time::Duration::from_secs(chrome::PROBLEM_SECS)));
    let foot = if let Some(s) = &app.status {
        Line::from(Span::raw(format!(" {s}")).fg(p::warn()))
    } else if let Some(pr) = problem {
        chrome::problem(&pr.at.format("%H:%M:%S").to_string(), pr.level, pr.text)
    } else {
        chrome::hints("n/e move  h/i fold  s sort  tab log  c clear  t flow  q quit")
    };
    f.render_widget(chrome::bar(foot), footer);
}

fn draw_tree(f: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    let block = chrome::block(chrome::title("Tree"), true);
    let area = {
        let inner = block.inner(area);
        f.render_widget(block, area);
        inner
    };
    let rows = app.visible_rows();
    let selected = app.selected_index(&rows);
    let now = Instant::now();

    // Scroll so the selection stays in view, then build only the rows on screen: paths
    // (needed for flashes) are resolved for at most one screenful.
    let height = area.height.max(1) as usize;
    if selected < app.scroll {
        app.scroll = selected;
    } else if selected >= app.scroll + height {
        app.scroll = selected + 1 - height;
    }
    app.scroll = app.scroll.min(rows.len().saturating_sub(height));
    let window = &rows[app.scroll..rows.len().min(app.scroll + height)];
    let t = &app.tree;

    let table_rows: Vec<Row> = window
        .iter()
        .map(|r| {
            let path = t.path_of(r.id);
            let size = t.node_size(r.id);
            let parent_size = t.parent(r.id).map(|p| t.node_size(p));
            let fraction = match parent_size {
                Some(ps) if ps > 0 => size as f64 / ps as f64,
                Some(_) => 0.0,
                None => 1.0,
            };
            let label = if r.id == ROOT { ".".to_string() } else { t.name(r.id).to_string_lossy().into_owned() };
            // Only the icon carries its own colour, so a flashing row still tints the
            // guides and the name.
            let icon = match (app.icons, r.is_dir) {
                (IconSet::Nerd, true) => {
                    let (g, c) = icons::folder(r.expanded);
                    Span::styled(format!("{g} "), Style::new().fg(c))
                }
                (IconSet::Nerd, false) => {
                    let (g, c) = icons::file(&path);
                    Span::styled(format!("{g} "), Style::new().fg(c))
                }
                (IconSet::None, true) => Span::raw(if r.expanded { "▾ " } else { "▸ " }),
                (IconSet::None, false) => Span::raw(""),
            };
            let name = Line::from(vec![
                Span::raw(r.prefix.clone()).fg(p::muted()),
                icon,
                if r.is_dir { Span::raw(label).bold() } else { Span::raw(label) },
            ]);

            let (change, style) = match app.flashes.get(&path) {
                Some(fl) if now - fl.at < FLASH => {
                    let text = match fl.kind {
                        ChangeKind::Created => "✚ new".to_string(),
                        ChangeKind::Moved => "⇄ moved".to_string(),
                        ChangeKind::Grew => format!("▲ {}", signed(fl.delta)),
                        ChangeKind::Shrank => format!("▼ {}", signed(fl.delta)),
                        _ => String::new(),
                    };
                    let mut st = Style::new().fg(color(fl.kind));
                    // Bold for the first quarter of the window so fresh changes pop.
                    if now - fl.at < FLASH / 4 {
                        st = st.add_modifier(Modifier::BOLD);
                    }
                    (text, st)
                }
                _ => (String::new(), Style::new()),
            };

            Row::new(vec![
                Cell::from(name),
                Cell::from(bar(fraction)).fg(p::muted()),
                Cell::from(format!("{:>10}", human(size))),
                Cell::from(change),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        table_rows,
        [Constraint::Min(20), Constraint::Length(BAR_WIDTH as u16), Constraint::Length(10), Constraint::Length(16)],
    )
    .column_spacing(2)
    .row_highlight_style(chrome::selected(true));
    let mut state = TableState::default().with_selected(Some(selected - app.scroll));
    f.render_stateful_widget(table, area, &mut state);
}

fn draw_log(f: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let root = app.tree.root();
    let items: Vec<ListItem> = app
        .log
        .iter()
        .take(area.height.saturating_sub(2) as usize)
        .map(|l| {
            let c = &l.change;
            let (label, sym) = match c.kind {
                ChangeKind::Created => ("create", "✚"),
                ChangeKind::Grew => ("grow", "▲"),
                ChangeKind::Shrank => ("shrink", "▼"),
                ChangeKind::Deleted => ("delete", "✖"),
                ChangeKind::Moved => ("move", "⇄"),
                ChangeKind::Rescanned => ("rescan", "↻"),
            };
            let what = match &c.to {
                Some(to) => format!("{} → {}", rel(root, &c.path), rel(root, to)),
                None => rel(root, &c.path).into_owned(),
            };
            let amount = match c.kind {
                ChangeKind::Grew | ChangeKind::Shrank | ChangeKind::Deleted => signed(c.delta),
                _ => human(c.size),
            };
            ListItem::new(Line::from(vec![
                Span::raw(format!("{}  ", l.time)).fg(p::muted()),
                Span::raw(format!("{sym} {label:<7}")).fg(color(c.kind)),
                Span::raw(format!("{what:<50}  ")),
                Span::raw(format!("{amount:>12}")),
            ]))
        })
        .collect();
    f.render_widget(List::new(items).block(chrome::block(chrome::title("Events"), false)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(signed(-2 * 1024 * 1024), "-2.0 MiB");
    }
}
