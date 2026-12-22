//! System tab: health findings, filesystem usage, machine and software
//! profile, as one scrollable list of collapsible sections.
//!
//! The tab is a list of [`Row`]s with a line cursor. Header rows fold their
//! section; health rows can jump to the place their problem is fixed. The key
//! handler in `app.rs` builds the same rows to know what the cursor is on.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::health::{self, Finding, Jump, Severity};
use crate::platform::InfoRow;
use crate::scanner::mounts::MountInfo;
use crate::ui::theme::Theme;

use super::{human, spinner, titled_block, usage_bar};

/// Section indices into `App::sys_collapsed`.
pub const HEALTH: usize = 0;
pub const STORAGE: usize = 1;
pub const MACHINE: usize = 2;
pub const SOFTWARE: usize = 3;
pub const SECTIONS: usize = 4;

/// What pressing → / Space on a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAction {
    /// Fold / unfold this section.
    Toggle(usize),
    Jump(Jump),
}

pub struct Row {
    /// First span is the row's label: it gets the cursor highlight.
    pub spans: Vec<Span<'static>>,
    pub action: Option<RowAction>,
    /// False for blank spacers and continuation lines: the cursor skips them.
    pub selectable: bool,
}

impl Row {
    fn new(spans: Vec<Span<'static>>) -> Self {
        Row { spans, action: None, selectable: true }
    }

    fn passive(spans: Vec<Span<'static>>) -> Self {
        Row { spans, action: None, selectable: false }
    }

    fn blank() -> Self {
        Row::passive(Vec::new())
    }

    fn action(mut self, action: Option<RowAction>) -> Self {
        self.action = action;
        self
    }
}

/// Every finding currently on the Health list, most severe first.
pub fn findings(app: &App) -> Vec<Finding> {
    health::merge(
        health::from_state(&app.mounts, &app.targets),
        &app.platform_health,
    )
}

pub fn rows(app: &App) -> Vec<Row> {
    let t = &app.theme;
    let findings = findings(app);
    let mut rows = Vec::new();

    let summary = health_summary(t, &findings, app.health_loading, app);
    section(app, &mut rows, HEALTH, "Health", summary, |rows| health_rows(t, &findings, rows));

    let n = app.mounts.len();
    let summary = Span::styled(
        format!("{n} filesystem{}", if n == 1 { "" } else { "s" }),
        Style::default().fg(t.muted),
    );
    section(app, &mut rows, STORAGE, "Storage", summary, |rows| storage_rows(t, &app.mounts, rows));

    let summary = Span::styled(app.profile.hostname.clone(), Style::default().fg(t.muted));
    section(app, &mut rows, MACHINE, "Machine", summary, |rows| machine_rows(app, rows));

    // The backend's first text row (package manager on Linux) says the most.
    let first = crate::platform::info_rows(&app.profile).into_iter().find_map(|r| match r {
        InfoRow::Text(key, value) => Some(format!("{}: {value}", key.to_lowercase())),
        _ => None,
    });
    let summary = Span::styled(first.unwrap_or_default(), Style::default().fg(t.muted));
    section(app, &mut rows, SOFTWARE, "Software", summary, |rows| software_rows(app, rows));

    // Drop the trailing spacer.
    if rows.last().is_some_and(|r| r.spans.is_empty()) {
        rows.pop();
    }
    rows
}

/// A header row, then the body unless the section is folded, then a spacer.
fn section(
    app: &App,
    rows: &mut Vec<Row>,
    idx: usize,
    title: &str,
    summary: Span<'static>,
    body: impl FnOnce(&mut Vec<Row>),
) {
    let t = &app.theme;
    let folded = app.sys_collapsed[idx];
    let arrow = if folded { "▸" } else { "▾" };
    rows.push(
        Row::new(vec![
            Span::styled(
                format!("{arrow} {title}"),
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            summary,
        ])
        .action(Some(RowAction::Toggle(idx))),
    );
    if !folded {
        body(rows);
    }
    rows.push(Row::blank());
}

fn health_summary(t: &Theme, findings: &[Finding], loading: bool, app: &App) -> Span<'static> {
    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    let (crit, warn, info) = (count(Severity::Critical), count(Severity::Warning), count(Severity::Info));
    let mut parts = Vec::new();
    if crit > 0 {
        parts.push(format!("{crit} critical"));
    }
    if warn > 0 {
        parts.push(format!("{warn} warning{}", if warn == 1 { "" } else { "s" }));
    }
    if info > 0 {
        parts.push(format!("{info} note{}", if info == 1 { "" } else { "s" }));
    }
    let color = if crit > 0 {
        t.danger
    } else if warn > 0 {
        t.warn
    } else {
        t.safe
    };
    let mut text = if parts.is_empty() { "all clear".to_string() } else { parts.join(" · ") };
    if loading {
        text.push_str(&format!("  {} checking…", spinner(app)));
    }
    Span::styled(text, Style::default().fg(color))
}

fn severity_style(t: &Theme, s: Severity) -> (&'static str, Style) {
    match s {
        Severity::Critical => ("▲", Style::default().fg(t.danger).add_modifier(Modifier::BOLD)),
        Severity::Warning => ("●", Style::default().fg(t.warn)),
        Severity::Info => ("○", Style::default().fg(t.dir)),
    }
}

fn health_rows(t: &Theme, findings: &[Finding], rows: &mut Vec<Row>) {
    if findings.is_empty() {
        rows.push(Row::passive(vec![Span::styled(
            "  ● Nothing needs attention.",
            Style::default().fg(t.safe),
        )]));
        return;
    }
    for f in findings {
        let (icon, style) = severity_style(t, f.severity);
        let mut spans = vec![
            Span::styled(format!("{icon} {}", f.title), style),
        ];
        if f.jump.is_some() {
            spans.push(Span::styled("  → fix in Targets", Style::default().fg(t.faint)));
        }
        rows.push(Row::new(spans).action(f.jump.clone().map(RowAction::Jump)));
        if let Some(hint) = &f.hint {
            rows.push(Row::passive(vec![Span::styled(
                format!("    {hint}"),
                Style::default().fg(t.muted),
            )]));
        }
    }
}

fn storage_rows(t: &Theme, mounts: &[MountInfo], rows: &mut Vec<Row>) {
    if mounts.is_empty() {
        rows.push(Row::passive(vec![Span::styled(
            "  No filesystems found.",
            Style::default().fg(t.muted),
        )]));
        return;
    }
    let width = mounts
        .iter()
        .map(|m| m.mount_point.display().to_string().chars().count())
        .max()
        .unwrap_or(0)
        .clamp(8, 28);
    for m in mounts {
        let icon = if m.is_remote() { "☁" } else { " " };
        let mut spans = vec![Span::styled(
            format!("{icon} {:<width$}", m.mount_point.display().to_string()),
            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
        )];
        if m.total_is_synthetic() {
            spans.push(Span::styled(
                format!("  {} stored · no size limit reported", human(m.used_bytes)),
                Style::default().fg(t.muted),
            ));
        } else {
            let frac = m.used_fraction();
            let color = fill_color(t, frac);
            spans.extend([
                Span::raw("  "),
                Span::styled(usage_bar(frac, 16), Style::default().fg(color)),
                Span::styled(
                    format!(" {:>3.0}%", frac * 100.0),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {:>10} free of {}", human(m.available_bytes), human(m.total_bytes)),
                    Style::default().fg(t.muted),
                ),
            ]);
        }
        spans.push(Span::styled(format!("  {}", m.fs_type), Style::default().fg(t.faint)));
        if let Some(ifrac) = m.inode_fraction().filter(|_| !m.is_remote()) {
            spans.push(Span::styled(
                format!("  inodes {:.0}%", ifrac * 100.0),
                Style::default().fg(if ifrac >= 0.85 { fill_color(t, ifrac) } else { t.faint }),
            ));
        }
        rows.push(Row::new(spans));

        let mut detail = vec![m.device.clone()];
        if m.is_remote() {
            detail.push(format!("{} mount, never scanned", m.kind.label()));
        }
        if !m.aliases.is_empty() {
            let names: Vec<String> = m.aliases.iter().map(|a| a.display().to_string()).collect();
            detail.push(format!("also {}", names.join(", ")));
        }
        rows.push(Row::passive(vec![Span::styled(
            format!("    {}", detail.join(" · ")),
            Style::default().fg(t.faint),
        )]));
    }
}

fn fill_color(t: &Theme, frac: f64) -> ratatui::style::Color {
    if frac >= 0.95 {
        t.danger
    } else if frac >= 0.85 {
        t.warn
    } else {
        t.safe
    }
}

fn key_span(t: &Theme, key: &str) -> Span<'static> {
    Span::styled(
        format!("  {key:<18}"),
        Style::default().fg(t.dir).add_modifier(Modifier::BOLD),
    )
}

fn yes_no(t: &Theme, b: bool) -> Span<'static> {
    if b {
        Span::styled("● yes", Style::default().fg(t.safe))
    } else {
        Span::styled("○ no", Style::default().fg(t.faint))
    }
}

fn text(t: &Theme, s: String) -> Span<'static> {
    Span::styled(s, Style::default().fg(t.text))
}

fn machine_rows(app: &App, rows: &mut Vec<Row>) {
    let t = &app.theme;
    let p = &app.profile;
    let kv = |k: &str, v: Span<'static>| Row::new(vec![key_span(t, k), v]);
    rows.extend([
        kv("Hostname", text(t, p.hostname.clone())),
        kv("OS", text(t, format!("{} (id: {})", p.os_name, p.os_id))),
        kv("Version", text(t, p.os_version.clone().unwrap_or_else(|| "rolling".into()))),
        kv("Kernel", text(t, p.kernel.clone())),
        kv("Architecture", text(t, p.arch.clone())),
        kv("Uptime", text(t, format_uptime(sysinfo::System::uptime()))),
        kv("Running as root", yes_no(t, crate::targets::is_root())),
    ]);
    if !crate::targets::is_root() {
        rows.push(Row::passive(vec![Span::styled(
            "    Targets that need root prompt for sudo per run.",
            Style::default().fg(t.muted),
        )]));
    }
}

fn software_rows(app: &App, rows: &mut Vec<Row>) {
    let t = &app.theme;
    let p = &app.profile;
    let kv = |k: &str, v: Span<'static>| Row::new(vec![key_span(t, k), v]);
    for info in crate::platform::info_rows(p) {
        rows.push(match info {
            InfoRow::Text(key, value) => kv(key, text(t, value)),
            InfoRow::Flag(key, on) => kv(key, yes_no(t, on)),
            InfoRow::Gap => Row::blank(),
        });
    }
    rows.push(Row::blank());
    rows.push(kv("Docker", yes_no(t, p.has_docker)));
    rows.push(kv("Podman", yes_no(t, p.has_podman)));
}

/// "3d 4h", "5h 12m", "42m".
fn format_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

pub fn render(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let rows = rows(app);
    // Same snapping as the key handler: the first selectable row at or after
    // the stored cursor (rows can shift as findings come and go).
    let cursor = (app.sys_cursor..rows.len())
        .find(|&i| rows[i].selectable)
        .or_else(|| rows.iter().rposition(|r| r.selectable))
        .unwrap_or(0);

    let title = if rows.len() > area.height.saturating_sub(2) as usize {
        format!("System — {}/{}", cursor + 1, rows.len())
    } else {
        "System".to_string()
    };
    let block = titled_block(t, &title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible = inner.height as usize;
    // Keep the cursor in view; when it sits on a row with a continuation line
    // below (a hint, a device line), keep that in view too.
    let mut bottom = cursor;
    if rows.get(cursor + 1).is_some_and(|r| !r.selectable && !r.spans.is_empty()) {
        bottom += 1;
    }
    let offset = (bottom + 1).saturating_sub(visible);

    let lines: Vec<Line> = rows
        .into_iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(i, row)| {
            let here = i == cursor;
            let marker = Span::styled(
                if here { "▸ " } else { "  " },
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            );
            let mut spans = row.spans;
            if here {
                if let Some(first) = spans.first_mut() {
                    first.style = Style::default()
                        .fg(t.on_accent)
                        .bg(t.accent)
                        .add_modifier(Modifier::BOLD);
                }
            }
            spans.insert(0, marker);
            Line::from(spans)
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::format_uptime;

    #[test]
    fn uptime_format() {
        assert_eq!(format_uptime(59), "0m");
        assert_eq!(format_uptime(3 * 3600 + 5 * 60), "3h 5m");
        assert_eq!(format_uptime(2 * 86_400 + 7 * 3600), "2d 7h");
    }
}
