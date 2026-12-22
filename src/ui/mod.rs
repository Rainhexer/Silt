//! TUI rendering. Tab layout: Directories / Targets / Packages / [Apps] /
//! System / Log (Apps only where the platform supports it).

mod apps_tab;
mod cache_tab;
pub mod farewell;
mod log_tab;
mod overview;
mod packages_tab;
mod snapshot_picker;
pub mod sysinfo_tab;
pub mod theme;

use humansize::{format_size, BINARY};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::{App, StatusKind, Tab};
use crate::targets::RiskTier;
use theme::Theme;

/// Crate version, surfaced in the corner of the TUI and on the farewell screen.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn human(bytes: u64) -> String {
    format_size(bytes, BINARY)
}

pub fn risk_color(theme: &Theme, risk: RiskTier) -> ratatui::style::Color {
    match risk {
        RiskTier::Safe => theme.safe,
        RiskTier::Moderate => theme.warn,
        RiskTier::Caution => theme.danger,
    }
}

/// Risk badge: colored dot + tier name.
pub fn risk_badge(theme: &Theme, risk: RiskTier) -> Span<'static> {
    let (dot, name) = match risk {
        RiskTier::Safe => ("●", "safe    "),
        RiskTier::Moderate => ("●", "moderate"),
        RiskTier::Caution => ("▲", "caution "),
    };
    Span::styled(
        format!("{dot} {name}"),
        Style::default().fg(risk_color(theme, risk)),
    )
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Braille spinner frame, advancing every 100 ms.
pub fn spinner(app: &App) -> &'static str {
    let idx = (app.started.elapsed().as_millis() / 100) as usize % SPINNER.len();
    SPINNER[idx]
}

/// Overlay panels sit on top of a painted retro background; give them the same
/// bg so the `Clear` behind them doesn't punch a hole down to the terminal.
fn overlay_style(theme: &Theme) -> Style {
    match theme.bg {
        Some(bg) => Style::default().bg(bg),
        None => Style::default(),
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    // Retro themes own the whole screen; the default dark/light themes let the
    // terminal's own background show through (bg = None, no-op fill).
    if let Some(bg) = app.theme.bg {
        frame.render_widget(Block::default().style(Style::default().bg(bg)), frame.area());
    }

    // The key guide wraps onto extra rows on narrow terminals rather than
    // silently dropping hints off the right edge.
    let key_rows = key_lines(app, frame.area().width);
    let [header, body, status_line, keys_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(key_rows.len() as u16),
    ])
    .areas(frame.area());

    render_tabs(frame, app, header);

    // Once anything is selected in any tab, a summary box takes the bottom
    // row. Tabs with an explanation box ("What this does") move it to the
    // bottom right so both sit side by side.
    let has_detail = matches!(app.tab, Tab::Targets | Tab::Packages | Tab::Apps);
    let (main, summary_area, detail_slot) = if app.has_selection() {
        let [main, bottom] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(SUMMARY_HEIGHT)]).areas(body);
        if has_detail {
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(bottom);
            (main, Some(left), Some(right))
        } else {
            (main, Some(bottom), None)
        }
    } else {
        (body, None, None)
    };

    match app.tab {
        Tab::Directories => overview::render(frame, app, main),
        Tab::Targets => cache_tab::render(frame, app, main, detail_slot),
        Tab::Packages => packages_tab::render(frame, app, main, detail_slot),
        Tab::Apps => apps_tab::render(frame, app, main, detail_slot),
        Tab::SysInfo => sysinfo_tab::render(frame, app, main),
        Tab::Log => log_tab::render(frame, app, main),
    }
    if let Some(area) = summary_area {
        render_selection_summary(frame, app, area);
    }

    render_status(frame, app, status_line);
    frame.render_widget(Paragraph::new(key_rows), keys_area);

    if app.confirm_pending {
        render_confirm_overlay(frame, app);
    }
    if app.snap_picker.is_some() {
        snapshot_picker::render(frame, app);
    }
    if app.show_help {
        render_help_overlay(frame, app);
    }
    if let Some(issue) = &app.access_issue {
        render_access_overlay(frame, app, issue);
    }
}

/// Height of the bottom selection-summary row (matches the Targets tab's
/// "What this does" box so the two line up).
const SUMMARY_HEIGHT: u16 = 7;

/// Truncate `s` to at most `max` chars, ending in `…` when cut.
fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Bottom box: everything selected for deletion across all tabs.
fn render_selection_summary(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let title = format!(
        "Selected for deletion — {} item(s) · ~{}",
        app.selection_count(),
        human(app.selection_total())
    );
    let block = titled_block(t, &title).border_style(Style::default().fg(t.danger));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let dir_names: Vec<String> = app
        .marked
        .iter()
        .map(|m| {
            let name = m
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| m.path.display().to_string());
            if m.is_dir { format!("{name}/") } else { name }
        })
        .collect();
    let target_names: Vec<String> =
        app.selected_targets().iter().map(|x| x.label.clone()).collect();
    let pkg_names: Vec<String> = app.marked_pkgs().iter().map(|p| p.name.clone()).collect();
    let app_names: Vec<String> = app.marked_apps().iter().map(|a| a.name.clone()).collect();

    let rows = [
        ("Directories", dir_names, app.marked_total()),
        ("Targets", target_names, app.selected_targets_total()),
        ("Packages", pkg_names, app.marked_pkgs_total()),
        ("Apps", app_names, app.marked_apps_total()),
    ];
    let mut lines: Vec<Line> = Vec::new();
    for (label, names, bytes) in rows {
        if names.is_empty() {
            continue;
        }
        let head = format!(" {label:<12}{:>3}  {:>10}   ", names.len(), human(bytes));
        let room = (inner.width as usize).saturating_sub(head.chars().count());
        lines.push(Line::from(vec![
            Span::styled(format!(" {label:<12}"), Style::default().fg(t.text).add_modifier(Modifier::BOLD)),
            Span::styled(
                format!("{:>3}  {:>10}   ", names.len(), human(bytes)),
                Style::default().fg(t.accent),
            ),
            Span::styled(ellipsize(&names.join(", "), room), Style::default().fg(t.muted)),
        ]));
    }
    // Pin the hint to the last inner row.
    while lines.len() + 1 < inner.height as usize {
        lines.push(Line::default());
    }
    let mut hint = vec![
        Span::raw(" "),
        Span::styled("⏎", Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(" review & clean all", Style::default().fg(t.muted)),
    ];
    if app.selection_needs_root() {
        hint.push(Span::styled("  · needs sudo", Style::default().fg(t.warn)));
    }
    lines.push(Line::from(hint));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// A short block ramp tinted on the active theme's faint→accent gradient. At
/// rest it's a static decoration; while a background job runs a bright pulse
/// marches through it, advancing on the 100 ms render tick.
fn marching_ramp(app: &App) -> Vec<Span<'static>> {
    const WIDTH: usize = 10;
    // Triangular brightness wave; rotating its phase moves the pulse.
    const WAVE: [f64; WIDTH] = [0.12, 0.22, 0.38, 0.58, 0.8, 1.0, 0.8, 0.58, 0.38, 0.22];
    // Freeze the phase when idle so the ramp only moves during real work.
    let phase = if app.is_working() {
        (app.started.elapsed().as_millis() / 110) as usize
    } else {
        0
    };
    (0..WIDTH)
        .map(|i| {
            let level = WAVE[(i + phase) % WIDTH];
            let glyph = if level < 0.3 {
                '░'
            } else if level < 0.55 {
                '▒'
            } else if level < 0.82 {
                '▓'
            } else {
                '█'
            };
            Span::styled(glyph.to_string(), Style::default().fg(app.theme.bar_color(level)))
        })
        .collect()
}

fn render_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let mut spans: Vec<Span> = vec![Span::styled(
        " ~silt ",
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    )];
    spans.extend(marching_ramp(app));
    spans.push(Span::raw("  "));

    for (i, tab) in Tab::all().iter().enumerate() {
        let label = format!(" {} {} ", i + 1, tab.title());
        if *tab == app.tab {
            spans.push(Span::styled(
                label,
                Style::default()
                    .fg(t.on_accent)
                    .bg(t.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(label, Style::default().fg(t.muted)));
        }
        spans.push(Span::raw(" "));
    }

    // Right-aligned theme badge: keeps the current palette named and the switch
    // key discoverable. All glyphs here are width-1, so char counts suffice.
    let name = theme::label(theme::ORDER[app.theme_idx]);
    let badge = [
        Span::styled("t", Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {name} "), Style::default().fg(t.muted)),
    ];
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let badge_w: usize = badge.iter().map(|s| s.content.chars().count()).sum();
    if let Some(pad) = (area.width as usize).checked_sub(used + badge_w + 2) {
        spans.push(Span::styled(
            format!("{}│ ", " ".repeat(pad)),
            Style::default().fg(t.faint),
        ));
        spans.extend(badge);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    if app.status.is_empty() {
        return;
    }
    let (color, prefix) = match app.status_kind {
        StatusKind::Info => (t.muted, String::new()),
        StatusKind::Busy => (t.accent, format!("{} ", spinner(app))),
        StatusKind::Success => (t.safe, String::new()),
        StatusKind::Warn => (t.warn, String::new()),
        StatusKind::Error => (t.danger, String::new()),
    };
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("{prefix}{}", app.status),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Every key that does something in the current context, in display order.
fn key_pairs(app: &App) -> Vec<(&'static str, &'static str)> {
    if app.access_issue.is_some() {
        return vec![("o", "open Full Disk Access settings"), ("⏎", "got it, continue")];
    }
    if app.confirm_pending {
        return vec![("y", "clean everything listed"), ("n/Esc", "cancel")];
    }
    if app.show_help {
        return vec![("any key", "close help")];
    }
    if app.snap_picker.is_some() {
        return vec![
            ("j/k", "pick an age"),
            ("type", "custom date / age"),
            ("Space", "mark those snapshots"),
            ("Esc", "cancel"),
        ];
    }
    if app.tab == Tab::Packages && app.pkg_filter_input {
        return vec![("type", "filter"), ("⌫", "delete char"), ("⏎", "keep filter"), ("Esc", "clear")];
    }
    if app.tab == Tab::Apps && app.app_filter_input {
        return vec![("type", "filter"), ("⌫", "delete char"), ("⏎", "keep filter"), ("Esc", "clear")];
    }
    let mut pairs: Vec<(&'static str, &'static str)> = match app.tab {
        Tab::Directories => vec![
            ("j/k", "move"),
            ("g/G", "top/bottom"),
            ("l/→", "open dir"),
            ("h/←", "back"),
            ("Space", "mark"),
            ("o", "file manager"),
            ("r", "rescan"),
        ],
        Tab::Targets => vec![
            ("j/k", "move"),
            ("Space", "mark"),
            ("a", "mark all safe"),
            ("A", "unmark all targets"),
            ("s", "sort"),
        ],
        Tab::Packages => {
            let mut v = vec![
                ("j/k", "move"),
                ("g/G", "top/bottom"),
                ("PgUp/PgDn", "page"),
                ("Space", "mark"),
                ("s", "sort"),
                ("/", "filter"),
            ];
            if !app.pkg_filter.is_empty() {
                v.push(("Esc", "clear filter"));
            }
            v.push(("r", "reload"));
            v
        }
        Tab::Apps => {
            let mut v = vec![
                ("j/k", "move"),
                ("g/G", "top/bottom"),
                ("Space", "mark"),
                ("s", "sort size/least used/name"),
                ("/", "filter"),
            ];
            if !app.app_filter.is_empty() {
                v.push(("Esc", "clear filter"));
            }
            v.extend([("o", "reveal"), ("r", "reload")]);
            v
        }
        Tab::Log => vec![("j/k", "scroll"), ("g/G", "top/bottom")],
        Tab::SysInfo => vec![
            ("j/k", "move"),
            ("g/G", "top/bottom"),
            ("Space/→", "fold section · go fix"),
            ("r", "refresh"),
        ],
    };
    if app.snaps_need_auth() {
        pairs.push(("u", "grant sudo (snapshots)"));
    }
    pairs.extend([
        ("⏎", "clean selected"),
        (tab_keys_label(), "switch tab"),
        ("t/T", "theme"),
        ("?", "help"),
        ("q", "quit"),
    ]);
    pairs
}

/// "Tab/1-5" or "Tab/1-6", depending on whether the Apps tab exists here.
fn tab_keys_label() -> &'static str {
    if Tab::all().len() == 6 { "Tab/1-6" } else { "Tab/1-5" }
}

/// Key guide laid out into as many rows as `width` needs, with the version
/// stamp right-aligned on the last row when it fits. Width-1 glyphs only, so
/// char counts suffice.
fn key_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let t = &app.theme;
    let width = width as usize;
    const SEP: &str = "  ·  ";
    let mut rows: Vec<Vec<Span<'static>>> = vec![vec![Span::raw(" ")]];
    let mut used = 1usize;
    for (key, action) in key_pairs(app) {
        let item_w = key.chars().count() + 1 + action.chars().count();
        let row_has_items = rows.last().map(|r| r.len() > 1).unwrap_or(false);
        if row_has_items && used + SEP.len() + item_w > width {
            rows.push(vec![Span::raw(" ")]);
            used = 1;
        }
        let row = rows.last_mut().expect("at least one row");
        if row.len() > 1 {
            row.push(Span::styled(SEP, Style::default().fg(t.faint)));
            used += SEP.chars().count();
        }
        row.push(Span::styled(key, Style::default().fg(t.accent).add_modifier(Modifier::BOLD)));
        row.push(Span::styled(format!(" {action}"), Style::default().fg(t.muted)));
        used += item_w;
    }

    // Right-aligned version stamp in the bottom corner, dropped silently when
    // the last row is already full.
    let stamp = format!("v{VERSION} ");
    if let Some(pad) = width.checked_sub(used + stamp.chars().count() + 2) {
        let row = rows.last_mut().expect("at least one row");
        row.push(Span::raw(" ".repeat(pad + 2)));
        row.push(Span::styled(stamp, Style::default().fg(t.faint)));
    }
    rows.into_iter().map(Line::from).collect()
}

pub fn titled_block<'a>(theme: &Theme, title: &'a str) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.faint))
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
}

/// Fixed-width usage bar: `████████░░░░░░░░`.
pub fn usage_bar(fraction: f64, width: usize) -> String {
    let filled = ((fraction.clamp(0.0, 1.0)) * width as f64).round() as usize;
    let mut bar = String::with_capacity(width * 3);
    for i in 0..width {
        bar.push(if i < filled { '█' } else { '░' });
    }
    bar
}

/// Centered rect of `width` x `height`, clamped to the frame.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2));
    let h = height.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

/// The single confirm dialog for the global clean: every selection from every
/// tab, grouped by where it was marked.
fn render_confirm_overlay(frame: &mut Frame, app: &App) {
    let t = &app.theme;
    let targets = app.selected_targets();
    let pkgs = app.marked_pkgs();
    let apps = app.marked_apps();
    let has_caution = targets.iter().any(|x| x.risk == RiskTier::Caution);
    let purges_data = pkgs.iter().any(|p| !p.leftover_dirs().is_empty());

    // Cap each section so a huge selection doesn't overflow the screen.
    const SHOWN: usize = 6;
    let width: u16 = 72;
    let text_w = width as usize - 4;
    let section = |name: &str, n: usize, bytes: u64| {
        Line::from(vec![
            Span::styled(
                format!(" {name} "),
                Style::default().fg(t.dir).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({n} · {})", human(bytes)), Style::default().fg(t.muted)),
        ])
    };
    let more = |n: usize| {
        Line::from(Span::styled(
            format!("    … and {} more", n - SHOWN),
            Style::default().fg(t.faint),
        ))
    };

    let mut lines: Vec<Line> = vec![Line::default()];
    if !app.marked.is_empty() {
        lines.push(section("Directories", app.marked.len(), app.marked_total()));
        for m in app.marked.iter().take(SHOWN) {
            let size = format!("{:>10}  ", human(m.size));
            lines.push(Line::from(vec![
                Span::styled("  ✓ ", Style::default().fg(t.danger).add_modifier(Modifier::BOLD)),
                Span::styled(size.clone(), Style::default().fg(t.muted)),
                Span::styled(
                    ellipsize(&m.path.display().to_string(), text_w.saturating_sub(4 + size.len())),
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if app.marked.len() > SHOWN {
            lines.push(more(app.marked.len()));
        }
        lines.push(Line::default());
    }
    if !targets.is_empty() {
        lines.push(section("Targets", targets.len(), app.selected_targets_total()));
        for tg in targets.iter().take(SHOWN) {
            lines.push(Line::from(vec![
                Span::raw("  "),
                risk_badge(t, tg.risk),
                Span::styled(
                    format!("  {}", tg.label),
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "  {}",
                        tg.size_bytes.map(human).unwrap_or_else(|| "size unknown".into())
                    ),
                    Style::default().fg(t.muted),
                ),
            ]));
        }
        if targets.len() > SHOWN {
            lines.push(more(targets.len()));
        }
        lines.push(Line::default());
    }
    if !pkgs.is_empty() {
        lines.push(section("Packages to uninstall", pkgs.len(), app.marked_pkgs_total()));
        for p in pkgs.iter().take(SHOWN) {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  ● {:<8}", p.source.to_string()),
                    Style::default().fg(t.muted),
                ),
                Span::styled(
                    format!(" {}", p.name),
                    Style::default().fg(t.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {}", human(p.size)), Style::default().fg(t.muted)),
            ]));
        }
        if pkgs.len() > SHOWN {
            lines.push(more(pkgs.len()));
        }
        lines.push(Line::default());
    }

    if !apps.is_empty() {
        lines.push(section("Apps to deep-uninstall", apps.len(), app.marked_apps_total()));
        for a in apps.iter().take(SHOWN) {
            lines.push(Line::from(vec![
                Span::styled("  ✓ ", Style::default().fg(t.danger).add_modifier(Modifier::BOLD)),
                Span::styled(a.name.clone(), Style::default().fg(t.text).add_modifier(Modifier::BOLD)),
                Span::styled(
                    if a.removable_leftovers().next().is_none() {
                        format!("  {} · no leftovers found", human(a.app_size))
                    } else {
                        format!(
                            "  {} + {} leftover item(s) {}",
                            human(a.app_size),
                            a.removable_leftovers().count(),
                            human(a.leftover_size())
                        )
                    },
                    Style::default().fg(t.muted),
                ),
            ]));
        }
        if apps.len() > SHOWN {
            lines.push(more(apps.len()));
        }
        lines.push(Line::default());
    }

    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("Estimated reclaim: ", Style::default().fg(t.muted)),
        Span::styled(
            human(app.selection_total()),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
    ]));
    if app.selection_needs_root() {
        lines.push(Line::from(Span::styled(
            "  Needs sudo — the password prompt appears outside the TUI.",
            Style::default().fg(t.muted),
        )));
    }
    if purges_data {
        lines.push(Line::from(Span::styled(
            "  ▲ Leftover config/data folders of removed packages are purged.",
            Style::default().fg(t.warn),
        )));
    }
    let blocked: usize = apps.iter().map(|a| a.blocked_leftovers().count()).sum();
    if blocked > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ⊘ {blocked} protected container(s) skipped — needs Full Disk Access."),
            Style::default().fg(t.muted),
        )));
    }
    if apps.iter().any(|a| a.removable_leftovers().next().is_some()) {
        lines.push(Line::from(Span::styled(
            "  ▲ Deep uninstall also deletes each app's data, settings and caches.",
            Style::default().fg(t.warn),
        )));
    }
    if has_caution {
        lines.push(Line::from(Span::styled(
            "  ▲ Includes Caution-tier targets that may hold real data.",
            Style::default().fg(t.danger).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(Span::styled(
        "  This deletes for real — there is no undo.",
        Style::default().fg(t.muted),
    )));
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("y", Style::default().fg(t.safe).add_modifier(Modifier::BOLD)),
        Span::styled(" clean it all up      ", Style::default().fg(t.text)),
        Span::styled("n", Style::default().fg(t.danger).add_modifier(Modifier::BOLD)),
        Span::styled(" keep everything", Style::default().fg(t.text)),
    ]));

    let height = lines.len() as u16 + 2;
    let area = centered(frame.area(), width, height);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .style(overlay_style(t))
        .border_style(Style::default().fg(t.accent))
        .title(Span::styled(
            format!(
                " Confirm cleanup — {} item(s), nothing deleted yet ",
                app.selection_count()
            ),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_help_overlay(frame: &mut Frame, app: &App) {
    let t = &app.theme;
    let key = |k: &str, d: &str| {
        Line::from(vec![
            Span::styled(
                format!("  {k:<12}"),
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(d.to_string(), Style::default().fg(t.text)),
        ])
    };
    let section = |s: &str| {
        Line::from(Span::styled(
            format!(" {s}"),
            Style::default().fg(t.dir).add_modifier(Modifier::BOLD),
        ))
    };
    let mut lines = vec![
        Line::default(),
        section("Everywhere"),
        key(if Tab::all().len() == 6 { "Tab / 1-6" } else { "Tab / 1-5" }, "switch tabs (Shift-Tab goes back)"),
        key("Space", "mark / unmark in any list tab"),
        key("⏎", "review & clean everything marked, all tabs"),
        key("x", "cancel a running cleanup (Silt keeps running)"),
        key("u", "grant sudo so system snapshots can be listed"),
        key("?", "this help"),
        key("q / Ctrl-c", "quit"),
        Line::default(),
        section("Directories (drill like ncdu)"),
        key("j k / ↑↓", "move"),
        key("l / →", "open directory (works mid-scan)"),
        key("h / ← / ⌫", "back up one level"),
        key("g / G", "jump to top / bottom"),
        key("o", "open in file manager"),
        key("r", "rescan this directory"),
        Line::default(),
        section("Targets"),
        key("j k / ↑↓", "move"),
        key("a / A", "mark all Safe / unmark all targets"),
        key("Space", "on Snapshots: choose an \"older than\" age or date"),
        key("s", "cycle sort (size / caution level)"),
        Line::default(),
        section("Packages"),
        key("j k / g G", "move / jump to top, bottom"),
        key("PgUp / PgDn", "page"),
        key("s", "cycle sort (size / name / source)"),
        key("/ · Esc", "filter by name · clear filter"),
        key("r", "reload package list"),
        Line::default(),
    ];
    if Tab::all().contains(&Tab::Apps) {
        lines.extend([
            section("Apps (deep uninstall: app + its leftover files)"),
            key("s", "cycle sort (size / least used / name)"),
            key("/ · Esc", "filter by name · clear filter"),
            key("o", "reveal in Finder"),
            key("r", "reload app list"),
            Line::default(),
        ]);
    }
    lines.extend([
        section("System"),
        key("j k / g G", "move / jump to top, bottom"),
        key("Space / →", "fold a section · jump to a finding's fix"),
        key("r", "refresh filesystems and health checks"),
        Line::default(),
        section("Log"),
        key("j k / g G", "scroll / jump to top, bottom"),
        Line::default(),
        section("Look"),
        key("t / T", "next / previous color theme"),
        Line::default(),
        Line::from(Span::styled(
            "  Any key closes this.",
            Style::default().fg(t.muted),
        )),
    ]);
    let area = centered(frame.area(), 64, lines.len() as u16 + 2);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(overlay_style(t))
        .border_style(Style::default().fg(t.accent))
        .title(Span::styled(
            " Keys ",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Startup popup shown when the OS withholds Full Disk Access.
fn render_access_overlay(frame: &mut Frame, app: &App, issue: &crate::platform::AccessIssue) {
    let t = &app.theme;
    let body = |s: String| Line::from(Span::styled(s, Style::default().fg(t.text)));
    let bullet = |s: &str| {
        Line::from(vec![
            Span::styled("   • ", Style::default().fg(t.muted)),
            Span::styled(s.to_string(), Style::default().fg(t.text)),
        ])
    };
    let step = |n: u8, s: String| {
        Line::from(vec![
            Span::styled(format!("   {n}. "), Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
            Span::styled(s, Style::default().fg(t.text)),
        ])
    };
    let button = |k: &str, label: &str| {
        vec![
            Span::styled(
                format!(" {k} "),
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::styled(format!(" {label}"), Style::default().fg(t.text).add_modifier(Modifier::BOLD)),
        ]
    };
    let mut buttons = vec![Span::raw("   ")];
    buttons.extend(button("o", "Open settings"));
    buttons.push(Span::raw("      "));
    buttons.extend(button("⏎", "Got it"));

    let lines = vec![
        Line::default(),
        body(format!(" {} has no Full Disk Access, so macOS hides", issue.app)),
        body(" protected folders from Silt. This limits it:".into()),
        Line::default(),
        bullet("Sizes of Mail, Messages, Safari and Photos data are missed"),
        bullet("Directory scans skip protected folders (undercounted)"),
        bullet("Some caches and logs can't be measured or cleaned"),
        bullet("Cleanups may fail with \"Operation not permitted\""),
        Line::default(),
        Line::from(Span::styled(" To enable it:", Style::default().fg(t.dir).add_modifier(Modifier::BOLD))),
        step(1, "Press o to open System Settings → Full Disk Access".into()),
        step(2, format!("Switch on {} (use + to add it if missing)", issue.app)),
        step(3, "Quit the terminal completely (⌘Q) and reopen it".into()),
        step(4, "Start Silt again".into()),
        Line::default(),
        Line::from(buttons),
        Line::default(),
    ];
    let area = centered(frame.area(), 66, lines.len() as u16 + 2);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(overlay_style(t))
        .border_style(Style::default().fg(t.warn))
        .title(Span::styled(
            " ⚠ Limited access — Full Disk Access is off ",
            Style::default().fg(t.warn).add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
