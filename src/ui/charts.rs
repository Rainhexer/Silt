//! Switchable charts beside the mounts: what the folder on screen is made of,
//! by file kind, by subfolder, and by largest single file.
//!
//! Round charts are drawn on quadrant blocks (2×2 "pixels" per cell). Colors come from `Theme::chart`; a file kind keeps its color in
//! every chart, and every colored mark has a name or legend entry next to it.

use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::scanner::stats::{BigFile, FileKind, TreeStats};

use super::theme::Theme;
use super::{ellipsize, human, spinner, titled_block};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartMode {
    /// File kinds as a ring, the leading kind named in the middle.
    Donut,
    /// Subfolders as a pie.
    Pie,
    /// File kinds as ranked bars.
    Bars,
    /// File kinds as one stacked strip.
    Strip,
    /// Largest files as proportional tiles, colored by kind.
    Tiles,
    /// Largest files as a ranked list.
    Files,
    /// Mounts only.
    Off,
}

impl ChartMode {
    const ALL: [ChartMode; 7] = [
        ChartMode::Donut,
        ChartMode::Pie,
        ChartMode::Bars,
        ChartMode::Strip,
        ChartMode::Tiles,
        ChartMode::Files,
        ChartMode::Off,
    ];

    /// Name used in config.toml.
    pub fn name(self) -> &'static str {
        match self {
            ChartMode::Donut => "donut",
            ChartMode::Pie => "pie",
            ChartMode::Bars => "bars",
            ChartMode::Strip => "strip",
            ChartMode::Tiles => "tiles",
            ChartMode::Files => "files",
            ChartMode::Off => "off",
        }
    }

    /// Unknown names fall back to the first chart.
    pub fn from_name(name: &str) -> ChartMode {
        Self::ALL.into_iter().find(|m| m.name() == name).unwrap_or(ChartMode::Donut)
    }

    pub fn title(self) -> &'static str {
        match self {
            ChartMode::Donut => "File types · donut",
            ChartMode::Pie => "Folders · pie",
            ChartMode::Bars => "File types · bars",
            ChartMode::Strip => "File types · strip",
            ChartMode::Tiles => "Biggest files · tiles",
            ChartMode::Files => "Biggest files · list",
            ChartMode::Off => "off",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn step(self, dir: isize) -> ChartMode {
        let n = Self::ALL.len() as isize;
        Self::ALL[(self.index() as isize + dir).rem_euclid(n) as usize]
    }
}

/// One colored share of a whole.
struct Slice {
    label: String,
    /// Dim extra after the label (the kind's leading extension).
    note: String,
    bytes: u64,
    color: Color,
}

fn kind_color(t: &Theme, kind: FileKind) -> Color {
    // `Other` sits past the end of the palette and stays neutral.
    t.chart.get(kind as usize).copied().unwrap_or(t.faint)
}

/// Black or white, whichever reads better on `bg`.
fn ink_on(bg: Color) -> Color {
    let Color::Rgb(r, g, b) = bg else { return Color::Black };
    let lin = |c: u8| (c as f64 / 255.0).powf(2.2);
    let lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    if (lum + 0.05) / 0.05 >= 1.05 / (lum + 0.05) {
        Color::Rgb(16, 16, 16)
    } else {
        Color::Rgb(255, 255, 255)
    }
}

fn bold(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// "38%", or "<1%" for something small but present.
fn pct(part: u64, whole: u64) -> String {
    let p = part as f64 / whole.max(1) as f64 * 100.0;
    if part > 0 && p < 0.5 {
        "<1%".into()
    } else {
        format!("{p:.0}%")
    }
}

/// The switch button, set into the top-right of `area`'s border. Its place is
/// recorded so a mouse click can hit it.
pub fn render_button(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let label = if app.chart == ChartMode::Off {
        " v ▸ show charts ".to_string()
    } else {
        format!(" v ▸ switch view {}/{} ", app.chart.index() + 1, ChartMode::ALL.len())
    };
    let w = label.chars().count() as u16;
    if area.width < w + 4 {
        return;
    }
    let rect = Rect { x: area.right() - w - 2, y: area.y, width: w, height: 1 };
    let style = bold(t.on_accent).bg(t.accent);
    frame.render_widget(Paragraph::new(Span::styled(label, style)), rect);
    app.chart_button.set(rect);
}

pub fn render(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let block = titled_block(t, app.chart.title());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    render_button(frame, app, area);
    // One column of air on both sides.
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };

    let message = |frame: &mut Frame, text: String| {
        frame.render_widget(
            Paragraph::new(Span::styled(text, Style::default().fg(t.muted))),
            inner,
        );
    };
    // An empty tally of a folder that does hold bytes is just out of date:
    // the next one is already on its way.
    let level_size = app.scan_stack.last().map_or(0, |l| l.total_size);
    let scanning = app.scan_stack.last().is_some_and(|l| !l.complete);
    let stats = match app.current_stats() {
        Some(stats) if stats.total_bytes > 0 => stats,
        Some(_) if level_size == 0 && !scanning => {
            return message(frame, "No files to chart here.".into());
        }
        _ => return message(frame, format!("{} Sorting files…", spinner(app))),
    };

    match app.chart {
        ChartMode::Tiles => tiles(frame, t, stats, inner),
        ChartMode::Files => files(frame, app, stats, inner),
        ChartMode::Off => {}
        mode => {
            // Every other chart answers "which single file?" in its last row.
            let [body, _, footer] = Layout::vertical([
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            match mode {
                ChartMode::Donut => donut(frame, t, stats, body),
                ChartMode::Pie => pie(frame, app, body),
                ChartMode::Bars => bars(frame, t, stats, body),
                _ => strip(frame, t, stats, body),
            }
            biggest_file(frame, app, stats, footer);
        }
    }
}

fn biggest_file(frame: &mut Frame, app: &App, stats: &TreeStats, area: Rect) {
    let t = &app.theme;
    let Some(f) = stats.top_files.first() else { return };
    let head = "Biggest file ";
    let size = human(f.size);
    let room = (area.width as usize).saturating_sub(head.len() + size.chars().count() + 4);
    // In the pie, colors stand for folders, so a kind color would mislead.
    let swatch = if app.chart == ChartMode::Pie { "" } else { "■ " };
    let line = Line::from(vec![
        Span::styled(head, Style::default().fg(t.muted)),
        Span::styled(swatch, Style::default().fg(kind_color(t, f.kind))),
        Span::styled(size, bold(t.text)),
        Span::styled(format!("  {}", tail_path(&shown_path(app, &f.path), room)), Style::default().fg(t.dir)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Path relative to the folder on screen.
fn shown_path(app: &App, path: &Path) -> String {
    app.scan_stack
        .last()
        .and_then(|l| path.strip_prefix(&l.root).ok())
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Shorten a path from the front: the file name is the part worth keeping.
fn tail_path(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max {
        return path.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let tail: String = path.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

/// Slices for the kinds: the largest few, the rest folded into "Other".
fn kind_slices(t: &Theme, stats: &TreeStats, max: usize) -> Vec<Slice> {
    let mut out: Vec<Slice> = Vec::new();
    let mut other = 0u64;
    for k in &stats.kinds {
        if k.kind == FileKind::Other || out.len() + 1 >= max {
            other += k.bytes;
        } else {
            out.push(Slice {
                label: k.kind.label().into(),
                note: if k.top_ext.is_empty() { String::new() } else { format!(".{}", k.top_ext) },
                bytes: k.bytes,
                color: kind_color(t, k.kind),
            });
        }
    }
    if other > 0 {
        out.push(Slice {
            label: FileKind::Other.label().into(),
            note: String::new(),
            bytes: other,
            color: t.faint,
        });
    }
    out
}

/// More slices than this stop being readable as a circle.
const ROUND_MAX: usize = 6;

fn donut(frame: &mut Frame, t: &Theme, stats: &TreeStats, area: Rect) {
    let slices = kind_slices(t, stats, ROUND_MAX);
    let disc = round_chart(frame, t, &slices, stats.total_bytes, area, 0.58);

    // Name the leader in the hole.
    let lead = slices.iter().filter(|s| s.label != "Other").max_by_key(|s| s.bytes);
    let Some(lead) = lead.or(slices.first()) else { return };
    let hole = (disc.width as f64 * 0.58) as u16;
    if hole < 6 || disc.height < 5 {
        return;
    }
    // A two-word name goes on two rows when it would touch the ring.
    let room = hole as usize - 1;
    let (first, second) = match lead.label.rsplit_once(' ') {
        Some(parts) if lead.label.chars().count() > room => parts,
        _ => (lead.label.as_str(), ""),
    };
    let muted = Style::default().fg(t.muted);
    let mut rows = vec![
        Span::styled(pct(lead.bytes, stats.total_bytes), bold(t.text)),
        Span::styled(ellipsize(first, room), muted),
    ];
    if !second.is_empty() {
        rows.push(Span::styled(ellipsize(second, room), muted));
    }
    // A small ring only has room for the number; the legend names it.
    if disc.height < 8 {
        rows.truncate(1);
    }
    let top = disc.y + (disc.height - rows.len() as u16) / 2;
    for (i, span) in rows.into_iter().enumerate() {
        let w = span.content.chars().count() as u16;
        let rect = Rect { x: disc.x + (disc.width - w) / 2, y: top + i as u16, width: w, height: 1 };
        frame.render_widget(Paragraph::new(span), rect);
    }
}

fn pie(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let Some(level) = app.scan_stack.last() else { return };
    // Remote mounts take no local space, so they are not part of the whole.
    let local: Vec<_> = level.entries.iter().filter(|e| !e.remote && e.size > 0).collect();
    let total: u64 = local.iter().map(|e| e.size).sum();
    if total == 0 {
        return;
    }
    // Fold the tail only when that actually saves entries.
    let shown = if local.len() > ROUND_MAX { ROUND_MAX - 1 } else { local.len() };
    let mut slices: Vec<Slice> = local[..shown]
        .iter()
        .zip(t.chart)
        .map(|(e, color)| {
            let name = e.path.file_name().unwrap_or(e.path.as_os_str()).to_string_lossy();
            Slice {
                label: if e.is_dir { format!("{name}/") } else { name.into_owned() },
                note: String::new(),
                bytes: e.size,
                color,
            }
        })
        .collect();
    let rest = &local[shown..];
    if !rest.is_empty() {
        slices.push(Slice {
            label: format!("{} more", rest.len()),
            note: String::new(),
            bytes: rest.iter().map(|e| e.size).sum(),
            color: t.faint,
        });
    }
    round_chart(frame, t, &slices, total, area, 0.0);
}

/// Disc on the left, legend beside it. Returns the disc's area.
fn round_chart(
    frame: &mut Frame,
    t: &Theme,
    slices: &[Slice],
    total: u64,
    area: Rect,
    hole: f64,
) -> Rect {
    let size = area.height.min(area.width / 3);
    let disc = Rect { x: area.x, y: area.y, width: (size * 2).min(area.width), height: size };
    draw_disc(frame.buffer_mut(), disc, slices, total, hole);
    let x = disc.right() + 3;
    let legend = Rect { x, width: area.right().saturating_sub(x), ..area };
    render_legend(frame, t, slices, total, legend);
    disc
}

/// `■ name .ext   38%   301.20 GiB`, vertically centered. Sizes are dropped
/// when they would leave no room for the names.
fn render_legend(frame: &mut Frame, t: &Theme, slices: &[Slice], total: u64, area: Rect) {
    let rows = slices.len().min(area.height as usize);
    let top = area.y + (area.height - rows as u16) / 2;
    let area = Rect { y: top, height: rows as u16, ..area };
    let sizes = area.width >= 2 + 11 + 5 + 12;
    let numbers = if sizes { 5 + 12 } else { 5 };
    let name_w = (area.width as usize).saturating_sub(2 + numbers).min(24);
    let lines: Vec<Line> = slices
        .iter()
        .take(rows)
        .map(|s| {
            let label = ellipsize(&s.label, name_w);
            let used = label.chars().count();
            let note = if s.note.is_empty() || used + 1 + s.note.chars().count() > name_w {
                String::new()
            } else {
                format!(" {}", s.note)
            };
            let pad = name_w - used - note.chars().count();
            let size = if sizes { format!("{:>12}", human(s.bytes)) } else { String::new() };
            Line::from(vec![
                Span::styled("■ ", Style::default().fg(s.color)),
                Span::styled(label, Style::default().fg(t.text)),
                Span::styled(note, Style::default().fg(t.muted)),
                Span::raw(" ".repeat(pad)),
                Span::styled(format!("{:>5}", pct(s.bytes, total)), bold(t.text)),
                Span::styled(size, Style::default().fg(t.muted)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Quadrant glyphs by filled corner: 1 = upper left, 2 = upper right,
/// 4 = lower left, 8 = lower right.
const QUADRANTS: [&str; 16] =
    [" ", "▘", "▝", "▀", "▖", "▌", "▞", "▛", "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█"];

/// Fill `area` with a disc (`hole` = inner radius as a share of the outer),
/// slices clockwise from 12 o'clock with a hairline gap between them.
fn draw_disc(buf: &mut Buffer, area: Rect, slices: &[Slice], total: u64, hole: f64) {
    if slices.is_empty() {
        return;
    }
    // Unit: one column, which is about half a row. A quadrant is then half a
    // unit wide and one unit tall.
    let (w, h) = (area.width as f64, area.height as f64 * 2.0);
    let radius = w.min(h) / 2.0;
    let total = total.max(1) as f64;
    let turn = std::f64::consts::TAU;
    // End angle of every slice.
    let mut acc = 0.0;
    let ends: Vec<f64> = slices
        .iter()
        .map(|s| {
            acc += s.bytes as f64 / total * turn;
            acc
        })
        .collect();

    // Index of the slice covering a quadrant, None for background.
    let quadrant = |qx: u16, qy: u16| -> Option<usize> {
        let dx = (qx as f64 + 0.5) / 2.0 - w / 2.0;
        let dy = qy as f64 + 0.5 - h / 2.0;
        let r = dx.hypot(dy);
        if r > radius || r < radius * hole {
            return None;
        }
        let angle = dx.atan2(-dy).rem_euclid(turn);
        let i = ends.iter().position(|e| angle < *e).unwrap_or(slices.len() - 1);
        let start = if i == 0 { 0.0 } else { ends[i - 1] };
        // The gap runs along the slice's leading edge, one quadrant thick in
        // whichever direction the edge faces. Thin slices keep every quadrant
        // they have rather than vanish into it.
        let gap = (0.5 * start.cos().abs()).max(start.sin().abs());
        let wide = (ends[i] - start) * radius > 3.0;
        let off = angle - start;
        if slices.len() > 1 && wide && off < turn / 4.0 && r * off.sin() < gap {
            return None;
        }
        Some(i)
    };

    for y in 0..area.height {
        for x in 0..area.width {
            let Some(cell) = buf.cell_mut((area.x + x, area.y + y)) else { continue };
            let q = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(a, b)| quadrant(x * 2 + a, y * 2 + b));
            // A cell holds two colors: the slice covering most of it, and
            // either the background or the runner-up slice.
            let count = |i: usize| q.iter().filter(|v| **v == Some(i)).count();
            let Some(main) = q.iter().flatten().copied().max_by_key(|i| count(*i)) else { continue };
            let has_background = q.contains(&None);
            let second = q.iter().flatten().copied().find(|i| *i != main);
            let mask = q.iter().enumerate().fold(0usize, |m, (bit, v)| {
                let on = if has_background { v.is_some() } else { *v == Some(main) };
                m | (usize::from(on) << bit)
            });
            cell.set_symbol(QUADRANTS[mask]).set_fg(slices[main].color);
            if let (false, Some(second)) = (has_background, second) {
                cell.set_bg(slices[second].color);
            }
        }
    }
}

fn bars(frame: &mut Frame, t: &Theme, stats: &TreeStats, area: Rect) {
    let slices = kind_slices(t, stats, (area.height as usize).min(FileKind::ALL.len()));
    let max = slices.iter().map(|s| s.bytes).max().unwrap_or(1).max(1);
    const NAME: usize = 12;
    const NOTE: usize = 9;
    const NUMBERS: usize = 5 + 12;
    let width = area.width as usize;
    // The extension column is the first thing to go when space is short.
    let note_w = if width >= NAME + NOTE + NUMBERS + 14 { NOTE } else { 0 };
    let bar_w = width.saturating_sub(NAME + note_w + NUMBERS).max(4);
    let lines: Vec<Line> = slices
        .iter()
        .map(|s| {
            let filled = ((s.bytes as f64 / max as f64 * bar_w as f64).round() as usize).max(1);
            let note = if note_w == 0 { String::new() } else { format!(" {}", ellipsize(&s.note, note_w - 1)) };
            Line::from(vec![
                Span::styled(format!("{:<NAME$}", s.label), Style::default().fg(t.text)),
                // Three-quarter blocks leave a sliver of air between rows.
                Span::styled("▆".repeat(filled), Style::default().fg(s.color)),
                Span::raw(" ".repeat(bar_w - filled.min(bar_w))),
                Span::styled(format!("{:>5}", pct(s.bytes, stats.total_bytes)), bold(t.text)),
                Span::styled(format!("{:>12}", human(s.bytes)), Style::default().fg(t.muted)),
                Span::styled(format!("{note:<note_w$}"), Style::default().fg(t.muted)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Split `width` cells between the slices: proportional, at least one cell
/// each, adding up exactly.
fn split_cells(slices: &[Slice], width: usize) -> Vec<usize> {
    if slices.is_empty() || width < slices.len() {
        return vec![0; slices.len()];
    }
    let total: u64 = slices.iter().map(|s| s.bytes).sum::<u64>().max(1);
    let spare = width - slices.len();
    let mut acc = 0u64;
    let mut prev = 0usize;
    slices
        .iter()
        .map(|s| {
            acc += s.bytes;
            let edge = (acc as f64 / total as f64 * spare as f64).round() as usize;
            let w = 1 + edge - prev;
            prev = edge;
            w
        })
        .collect()
}

fn strip(frame: &mut Frame, t: &Theme, stats: &TreeStats, area: Rect) {
    let slices = kind_slices(t, stats, FileKind::ALL.len());
    // Legend in two columns when they fit, the strip takes what's left.
    let cols = if area.width >= 40 { 2 } else { 1 };
    let [bar, _, legend] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);

    let gaps = slices.len().saturating_sub(1);
    let widths = split_cells(&slices, (bar.width as usize).saturating_sub(gaps));
    let mut x = bar.x;
    for (s, w) in slices.iter().zip(widths) {
        let w = w as u16;
        let rect = Rect { x, width: w, ..bar };
        frame.buffer_mut().set_style(rect, Style::default().bg(s.color));
        // Share, and the name under it, where the segment is wide enough.
        let ink = ink_on(s.color);
        let rows = [
            (pct(s.bytes, stats.total_bytes), bold(ink)),
            (s.label.clone(), Style::default().fg(ink)),
        ];
        for (i, (text, style)) in rows.into_iter().enumerate() {
            if (i as u16) < bar.height && w as usize >= text.chars().count() + 2 {
                let rect = Rect { x: x + 1, y: bar.y + i as u16, width: w - 1, height: 1 };
                frame.render_widget(Paragraph::new(Span::styled(text, style.bg(s.color))), rect);
            }
        }
        x += w + 1;
    }

    let per_col = slices.len().div_ceil(cols);
    let areas = Layout::horizontal(vec![Constraint::Ratio(1, cols as u32); cols])
        .spacing(3)
        .split(legend);
    for (chunk, col) in slices.chunks(per_col.max(1)).zip(areas.iter()) {
        // Pin to the top so both columns line up.
        let h = (chunk.len() as u16).min(col.height);
        render_legend(frame, t, chunk, stats.total_bytes, Rect { height: h, ..*col });
    }
}

fn tiles(frame: &mut Frame, t: &Theme, stats: &TreeStats, area: Rect) {
    let [body, legend] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).areas(area);

    // As many files as can still get a tile big enough to see.
    let cells = body.width as f64 * body.height as f64;
    let mut shown: &[BigFile] = &stats.top_files;
    while let Some((last, rest)) = shown.split_last() {
        let sum: u64 = shown.iter().map(|f| f.size).sum();
        if rest.is_empty() || last.size as f64 / sum as f64 * cells >= 14.0 {
            break;
        }
        shown = rest;
    }
    let sum: u64 = shown.iter().map(|f| f.size).sum();
    let sizes: Vec<f64> = shown.iter().map(|f| f.size as f64).collect();
    for (f, tile) in shown.iter().zip(squarify(&sizes, body)) {
        draw_tile(frame, t, f, tile);
    }

    // Legend: the kinds on screen over up to two rows, then what the tiles
    // add up to, right-aligned on the last one.
    let mut rows: Vec<(usize, Vec<Span>)> = vec![(0, Vec::new())];
    for k in FileKind::ALL.into_iter().filter(|k| shown.iter().any(|f| f.kind == *k)) {
        let w = k.label().chars().count() + 4;
        if rows.last().is_some_and(|(used, _)| used + w > legend.width as usize + 2) {
            rows.push((0, Vec::new()));
        }
        let Some((used, row)) = rows.last_mut() else { break };
        *used += w;
        row.push(Span::styled("■ ", Style::default().fg(kind_color(t, k))));
        row.push(Span::styled(format!("{}  ", k.label()), Style::default().fg(t.text)));
    }
    rows.truncate(2);
    rows.resize_with(2, Default::default);
    let share = format!("{} files = {} of total", shown.len(), pct(sum, stats.total_bytes));
    let (used, last) = &mut rows[1];
    if let Some(pad) = (legend.width as usize).checked_sub(*used + share.chars().count()) {
        last.push(Span::raw(" ".repeat(pad)));
        last.push(Span::styled(share, Style::default().fg(t.muted)));
    }
    let lines: Vec<Line> = rows.into_iter().map(|(_, spans)| Line::from(spans)).collect();
    frame.render_widget(Paragraph::new(lines), legend);
}

/// A tile leaves its right column and the lower half of its bottom row empty,
/// so neighbors never touch.
fn draw_tile(frame: &mut Frame, t: &Theme, f: &BigFile, tile: Rect) {
    if tile.is_empty() {
        return;
    }
    let color = kind_color(t, f.kind);
    let w = if tile.width > 1 { tile.width - 1 } else { 1 };
    let fill = Rect { width: w, height: tile.height - 1, ..tile };
    let ink = ink_on(color);
    let buf = frame.buffer_mut();
    buf.set_style(fill, Style::default().bg(color));
    for x in tile.x..tile.x + w {
        if let Some(cell) = buf.cell_mut((x, tile.bottom() - 1)) {
            cell.set_symbol("▀").set_fg(color);
        }
    }
    if w < 5 {
        return;
    }
    let text_w = w as usize - 2;
    let name = f.path.file_name().unwrap_or(f.path.as_os_str()).to_string_lossy();
    let mut rows: Vec<Span> = Vec::new();
    // A long name may run onto a second row when there's one to spare.
    if name.chars().count() > text_w && text_w >= 6 && fill.height >= 3 {
        rows.push(Span::styled(name.chars().take(text_w).collect::<String>(), bold(ink)));
        let rest: String = name.chars().skip(text_w).collect();
        rows.push(Span::styled(ellipsize(&rest, text_w), bold(ink)));
    } else {
        rows.push(Span::styled(ellipsize(&name, text_w), bold(ink)));
    }
    let size = [human(f.size), short_size(f.size)].into_iter().find(|s| s.chars().count() <= text_w);
    rows.extend(size.map(|s| Span::styled(s, Style::default().fg(ink))));
    for (i, span) in rows.into_iter().enumerate().take(fill.height as usize) {
        let rect = Rect { x: fill.x + 1, y: fill.y + i as u16, width: text_w as u16, height: 1 };
        frame.render_widget(Paragraph::new(span), rect);
    }
}

/// "12G": a size for places too narrow for "12.34 GiB".
fn short_size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if n < 1000.0 {
            return format!("{n:.0}{unit}");
        }
        n /= 1024.0;
    }
    format!("{n:.0}P")
}

/// Squarified treemap (Bruls et al.): tiles proportional to `sizes` (sorted
/// descending), as close to visually square as a cell grid allows. The tiles
/// cover `area` exactly.
fn squarify(sizes: &[f64], area: Rect) -> Vec<Rect> {
    // A cell is about twice as tall as it is wide.
    const ASPECT: f64 = 2.0;
    let mut out = Vec::with_capacity(sizes.len());
    let mut rest = area;
    let mut i = 0;
    while i < sizes.len() {
        let left: f64 = sizes[i..].iter().sum();
        if rest.is_empty() || left <= 0.0 {
            out.resize(sizes.len(), Rect::ZERO);
            break;
        }
        let (w, h) = (rest.width as f64, rest.height as f64 * ASPECT);
        // Lay a run of tiles along the shorter side; grow it while the worst
        // tile keeps getting squarer.
        let side = w.min(h);
        let scale = w * h / left;
        let worst = |run: &[f64]| {
            let sum: f64 = run.iter().sum::<f64>() * scale;
            let depth = sum / side;
            run.iter()
                .map(|s| {
                    let len = s * scale / depth;
                    (len / depth).max(depth / len)
                })
                .fold(0.0, f64::max)
        };
        let mut n = 1;
        while i + n < sizes.len() && worst(&sizes[i..i + n + 1]) <= worst(&sizes[i..i + n]) {
            n += 1;
        }
        let run = &sizes[i..i + n];
        let run_sum: f64 = run.iter().sum();
        let vertical = w >= h; // the run is a column at the left edge
        let (span, along) = if vertical { (rest.width, rest.height) } else { (rest.height, rest.width) };
        let last = i + n == sizes.len();
        let depth = if last {
            span
        } else {
            ((run_sum / left * span as f64).round() as u16).clamp(1, span)
        };
        let mut acc = 0.0;
        let mut prev = 0u16;
        for s in run {
            acc += s;
            let edge = (acc / run_sum * along as f64).round() as u16;
            out.push(if vertical {
                Rect { x: rest.x, y: rest.y + prev, width: depth, height: edge - prev }
            } else {
                Rect { x: rest.x + prev, y: rest.y, width: edge - prev, height: depth }
            });
            prev = edge;
        }
        if vertical {
            rest.x += depth;
            rest.width -= depth;
        } else {
            rest.y += depth;
            rest.height -= depth;
        }
        i += n;
    }
    out
}

fn files(frame: &mut Frame, app: &App, stats: &TreeStats, area: Rect) {
    let t = &app.theme;
    let max = stats.top_files.first().map_or(1, |f| f.size).max(1);
    let width = area.width as usize;
    let bar_w = (width / 6).clamp(6, 14);
    let room = width.saturating_sub(3 + 11 + 1 + bar_w + 1);
    let lines: Vec<Line> = stats
        .top_files
        .iter()
        .take(area.height as usize)
        .enumerate()
        .map(|(i, f)| {
            let filled = ((f.size as f64 / max as f64 * bar_w as f64).round() as usize).max(1);
            let name = f.path.file_name().unwrap_or(f.path.as_os_str()).to_string_lossy();
            let name = ellipsize(&name, room);
            let dir = f.path.parent().map(|p| shown_path(app, p)).unwrap_or_default();
            // The folder only shows when a useful part of it fits.
            let left = room.saturating_sub(name.chars().count() + 2);
            let dir = if left < 8 || dir.is_empty() { String::new() } else { format!("  {}", tail_path(&dir, left)) };
            Line::from(vec![
                Span::styled(format!("{:>2} ", i + 1), Style::default().fg(t.muted)),
                Span::styled(format!("{:>11} ", human(f.size)), bold(t.text)),
                Span::styled("▆".repeat(filled), Style::default().fg(kind_color(t, f.kind))),
                Span::raw(" ".repeat(bar_w - filled + 1)),
                Span::styled(name, Style::default().fg(t.text)),
                Span::styled(dir, Style::default().fg(t.muted)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::stats::KindStat;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn slice(bytes: u64, color: Color) -> Slice {
        Slice { label: "x".into(), note: String::new(), bytes, color }
    }

    fn stats() -> TreeStats {
        let kinds = FileKind::ALL
            .iter()
            .enumerate()
            .map(|(i, &kind)| KindStat { kind, bytes: 1 << (40 - i * 3), top_ext: "abc".into() })
            .collect::<Vec<_>>();
        let top_files = (0..24u64)
            .map(|i| BigFile {
                path: format!("/data/some/dir/file-{i}.mkv").into(),
                size: (1 << 40) >> i,
                kind: FileKind::ALL[i as usize % 9],
            })
            .collect();
        TreeStats { total_bytes: kinds.iter().map(|k| k.bytes).sum(), kinds, top_files }
    }

    #[test]
    fn modes_cycle_and_round_trip_through_config() {
        let mut m = ChartMode::Donut;
        for _ in 0..ChartMode::ALL.len() {
            assert_eq!(ChartMode::from_name(m.name()), m);
            assert_eq!(m.step(1).step(-1), m);
            m = m.step(1);
        }
        assert_eq!(m, ChartMode::Donut);
        assert_eq!(ChartMode::from_name("nonsense"), ChartMode::Donut);
    }

    #[test]
    fn disc_area_matches_the_shares() {
        let area = Rect::new(0, 0, 60, 30);
        let mut buf = Buffer::empty(area);
        draw_disc(&mut buf, area, &[slice(75, Color::Red), slice(25, Color::Blue)], 100, 0.0);
        let count = |c| buf.content.iter().filter(|x| x.symbol() != " " && x.fg == c).count() as f64;
        let (red, blue) = (count(Color::Red), count(Color::Blue));
        let share = blue / (red + blue);
        assert!((share - 0.25).abs() < 0.02, "blue share {share}");
        // Clockwise from 12: the last quarter is the upper left.
        assert_eq!(buf[(20, 8)].fg, Color::Blue);
        assert_eq!(buf[(40, 8)].fg, Color::Red);
    }

    #[test]
    fn strip_cells_add_up_and_never_vanish() {
        let s = [slice(1_000_000, Color::Red), slice(1, Color::Blue), slice(500_000, Color::Green)];
        for width in [3, 10, 57] {
            let w = split_cells(&s, width);
            assert_eq!(w.iter().sum::<usize>(), width);
            assert!(w.iter().all(|c| *c >= 1));
        }
        assert_eq!(split_cells(&s, 2), [0, 0, 0]);
    }

    #[test]
    fn treemap_covers_the_area_without_overlap() {
        let area = Rect::new(3, 2, 61, 9);
        let sizes = [50.0, 30.0, 12.0, 9.0, 4.0, 2.0, 1.0];
        let tiles = squarify(&sizes, area);
        assert_eq!(tiles.len(), sizes.len());
        let mut hits = vec![0u8; area.area() as usize];
        for r in &tiles {
            for p in r.positions() {
                hits[((p.y - area.y) * area.width + p.x - area.x) as usize] += 1;
            }
        }
        assert!(hits.iter().all(|h| *h == 1));
        assert!(tiles[0].area() > tiles[1].area());
    }

    #[test]
    fn charts_survive_any_panel_size() {
        let t = Theme::dark();
        let s = stats();
        for (w, h) in [(1, 1), (4, 3), (20, 2), (46, 6), (46, 8), (80, 12), (200, 40)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| donut(f, &t, &s, f.area())).unwrap();
            term.draw(|f| bars(f, &t, &s, f.area())).unwrap();
            term.draw(|f| strip(f, &t, &s, f.area())).unwrap();
            term.draw(|f| tiles(f, &t, &s, f.area())).unwrap();
        }
    }

    #[test]
    fn short_sizes_stay_short() {
        assert_eq!(short_size(0), "0B");
        assert_eq!(short_size(12 << 30), "12G");
        assert_eq!(short_size(1023 << 20), "1G");
    }

    #[test]
    fn long_paths_keep_the_file_name() {
        assert_eq!(tail_path("a/b/movie.mkv", 40), "a/b/movie.mkv");
        assert_eq!(tail_path("very/long/dir/movie.mkv", 10), "…movie.mkv");
        assert_eq!(tail_path("abc", 0), "");
    }
}
