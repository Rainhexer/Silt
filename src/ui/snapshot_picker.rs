//! "Delete snapshots older than…" chooser for a snapshot target: preset ages
//! plus a custom date, each with what it would free.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::app::{App, SnapPhase};
use crate::snapshots::{time, PRESET_DAYS};

use super::{centered, ellipsize, overlay_style, spinner};

pub fn render(frame: &mut Frame, app: &App) {
    let t = &app.theme;
    let Some(picker) = &app.snap_picker else { return };
    let Some(st) = app.snap_state(&picker.target_id) else { return };
    let width: u16 = 70;
    let text_w = width as usize - 4;
    let now = time::now();
    let muted = Style::default().fg(t.muted);
    let mut lines: Vec<Line> = vec![Line::default()];

    match &st.phase {
        SnapPhase::Loading => lines.push(Line::from(Span::styled(
            format!("  {} Listing snapshots…", spinner(app)),
            Style::default().fg(t.accent),
        ))),
        SnapPhase::NeedsAuth => {
            lines.push(Line::from(Span::styled(
                "  Only an administrator can list these snapshots.",
                Style::default().fg(t.warn).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(vec![
                Span::styled("  Press ", muted),
                Span::styled("u", Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
                Span::styled(format!(" to {}.", crate::platform::GRANT_HELP), muted),
            ]));
        }
        SnapPhase::Failed(e) => {
            lines.push(Line::from(Span::styled(
                "  Couldn't list snapshots:",
                Style::default().fg(t.danger).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(format!("  {}", ellipsize(e, text_w - 2)), muted)));
        }
        SnapPhase::Ready => {
            let deletable: Vec<_> = st.listing.deletable().collect();
            let mut summary = format!("  {} restore point(s)", deletable.len());
            if let (Some(first), Some(last)) = (deletable.first(), deletable.last()) {
                summary.push_str(&format!(
                    " · oldest {} ({} ago) · newest {} ago",
                    time::fmt_date(first.created),
                    time::age(first.created, now),
                    time::age(last.created, now)
                ));
            }
            lines.push(Line::from(Span::styled(summary, Style::default().fg(t.text))));
        }
    }
    lines.push(Line::default());

    // One row per choice: age, how many snapshots, what it frees.
    let ready = st.phase == SnapPhase::Ready;
    let rows = PRESET_DAYS.len() + 1;
    for row in 0..rows {
        let here = row == picker.cursor;
        let cutoff = app.picker_cutoff(row);
        let label = match PRESET_DAYS.get(row) {
            Some(&d) => format!("older than {d} day{}", if d == 1 { "" } else { "s" }),
            None => {
                let typed = if picker.custom.is_empty() && !here {
                    "date or age…".to_string()
                } else {
                    format!("{}{}", picker.custom, if here { "▏" } else { "" })
                };
                format!("custom: {typed}")
            }
        };
        let (count, size) = match (&cutoff, ready) {
            (Some(c), true) => {
                let e = st.listing.estimate(c.ts);
                let n = if e.count == 0 { "none".to_string() } else { format!("{} snapshot(s)", e.count) };
                (n, e.display())
            }
            (None, true) if row == rows - 1 && !picker.custom.is_empty() => {
                ("not a past date / age".to_string(), String::new())
            }
            _ => (String::new(), String::new()),
        };
        let empty = ready && cutoff.as_ref().is_some_and(|c| st.listing.estimate(c.ts).count == 0);
        let base = if here {
            Style::default().fg(t.on_accent).bg(t.accent).add_modifier(Modifier::BOLD)
        } else if empty {
            Style::default().fg(t.faint)
        } else {
            Style::default().fg(t.text)
        };
        lines.push(Line::from(vec![
            Span::styled(if here { " ▸ " } else { "   " }, Style::default().fg(t.accent)),
            Span::styled(format!("{label:<26}{count:>18}  {size:>12} "), base),
        ]));
    }
    if picker.cursor == rows - 1 {
        lines.push(Line::from(Span::styled(
            "   e.g. 2026-10-01 (snapshots from before that day), 45d, 6w, 3m, 1y",
            Style::default().fg(t.faint),
        )));
    }
    lines.push(Line::default());

    if ready {
        if st.measuring {
            let deletable = st.listing.deletable().count();
            let measured = st.listing.deletable().filter(|s| s.freed.is_some()).count();
            lines.push(Line::from(Span::styled(
                format!("  {} measuring sizes… {measured}/{deletable}", spinner(app)),
                Style::default().fg(t.accent),
            )));
        }
        let kept: Vec<String> = st
            .listing
            .snaps
            .iter()
            .filter_map(|s| Some(format!("{} ({})", s.label, s.keep.as_ref()?)))
            .collect();
        if !kept.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  Always kept: {}", ellipsize(&kept.join(", "), text_w - 15)),
                muted,
            )));
        }
        if let Some(note) = &st.listing.note {
            lines.push(Line::from(Span::styled(format!("  {note}"), Style::default().fg(t.faint))));
        }
        lines.push(Line::default());
    }

    let key = |k: &'static str| Span::styled(k, Style::default().fg(t.accent).add_modifier(Modifier::BOLD));
    let mut keys = vec![
        Span::raw("  "),
        key("j/k"),
        Span::styled(" move  ", muted),
        key("Space"),
        Span::styled(" mark  ", muted),
        key("r"),
        Span::styled(" relist  ", muted),
    ];
    if st.phase == SnapPhase::NeedsAuth {
        keys.extend([key("u"), Span::styled(format!(" {}  ", crate::platform::ADMIN_SHORT), muted)]);
    }
    keys.extend([key("Esc"), Span::styled(" cancel", muted)]);
    lines.push(Line::from(keys));

    // Wrapped lines (the note) need room: estimate generously.
    let extra = st.listing.note.as_ref().map_or(0, |n| n.chars().count() / text_w);
    let area = centered(frame.area(), width, lines.len() as u16 + extra as u16 + 2);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .style(overlay_style(t))
        .border_style(Style::default().fg(t.accent))
        .title(Span::styled(
            format!(" {} snapshots — delete older than… ", st.source.title()),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), area);
}
