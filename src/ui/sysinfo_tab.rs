//! System tab: OS / kernel / package manager / subsystems.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::platform::InfoRow;

use super::titled_block;

pub fn render(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let p = &app.profile;

    let yes_no = |b: bool| {
        if b {
            Span::styled("● yes", Style::default().fg(t.safe))
        } else {
            Span::styled("○ no", Style::default().fg(t.faint))
        }
    };
    let row = |key: &str, value: Span<'static>| {
        Line::from(vec![
            Span::styled(
                format!("{key:<18}"),
                Style::default().fg(t.dir).add_modifier(Modifier::BOLD),
            ),
            value,
        ])
    };
    let text = |s: String| Span::styled(s, Style::default().fg(t.text));

    let mut lines = vec![
        row("Hostname", text(p.hostname.clone())),
        row("OS", text(format!("{} (id: {})", p.os_name, p.os_id))),
        row(
            "Version",
            text(p.os_version.clone().unwrap_or_else(|| "rolling".into())),
        ),
        row("Kernel", text(p.kernel.clone())),
        row("Architecture", text(p.arch.clone())),
    ];
    // Platform-specific rows (package manager, app stores, dev tooling).
    for info in crate::platform::info_rows(p) {
        lines.push(match info {
            InfoRow::Text(key, value) => row(key, text(value)),
            InfoRow::Flag(key, on) => row(key, yes_no(on)),
            InfoRow::Gap => Line::default(),
        });
    }
    lines.extend([
        Line::default(),
        row("Docker", yes_no(p.has_docker)),
        row("Podman", yes_no(p.has_podman)),
        Line::default(),
        row(crate::platform::ROOT_LABEL, yes_no(crate::targets::is_root())),
        Line::from(Span::styled(
            crate::platform::ROOT_NOTE,
            Style::default().fg(t.muted),
        )),
    ]);

    frame.render_widget(
        Paragraph::new(lines).block(titled_block(t, "System profile")),
        area,
    );
}
