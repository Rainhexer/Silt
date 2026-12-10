//! Log tab: cleanup plans and execution log.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::ui::theme::Theme;

use super::{spinner, titled_block};

pub fn render(frame: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let title = if app.cleanup_running {
        format!("Log {} cleanup running… (x to cancel)", spinner(app))
    } else {
        format!("Log — {} lines", app.log.len())
    };
    let block = titled_block(t, &title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible = inner.height as usize;
    let width = (inner.width as usize).max(1);
    if app.log.is_empty() || visible == 0 {
        return;
    }
    // Show a window ending at (or scrolled to) line `last`. Long lines wrap,
    // so walk back from it until the wrapped rows fill the panel.
    let last = app.log_scroll.min(app.log.len() - 1);
    let mut rows: Vec<Line> = Vec::new();
    for line in app.log[..=last].iter().rev() {
        let style = line_style(t, line);
        let wrapped = wrap(line, width);
        for row in wrapped.into_iter().rev() {
            rows.push(Line::from(Span::styled(row, style)));
        }
        if rows.len() >= visible {
            break;
        }
    }
    rows.truncate(visible);
    rows.reverse();
    frame.render_widget(Paragraph::new(rows), inner);
}

/// Indent of a wrapped line's continuation rows.
const CONTINUATION: &str = "    ";

/// Split a log line into rows of at most `width` columns, breaking at a
/// space when there's one in the second half of the row (paths with no
/// spaces break anywhere). Continuation rows are indented.
fn wrap(line: &str, width: usize) -> Vec<String> {
    let char_width = |c: char| Span::raw(c.to_string()).width();
    let mut rows = Vec::new();
    let mut rest: Vec<char> = line.chars().collect();
    let mut indent = "";
    loop {
        let room = width.saturating_sub(indent.len()).max(1);
        let (mut cols, mut cut) = (0, 0);
        while cut < rest.len() && cols + char_width(rest[cut]) <= room {
            cols += char_width(rest[cut]);
            cut += 1;
        }
        if cut >= rest.len() {
            rows.push(format!("{indent}{}", rest.iter().collect::<String>()));
            return rows;
        }
        let cut = match rest[..cut].iter().rposition(|c| *c == ' ') {
            Some(space) if space > cut / 2 => space + 1,
            _ => cut.max(1),
        };
        let row: String = rest[..cut].iter().collect();
        rows.push(format!("{indent}{}", row.trim_end()));
        rest.drain(..cut);
        indent = CONTINUATION;
    }
}

fn line_style(t: &Theme, line: &str) -> Style {
    if line.starts_with("ERROR") || line.contains("ERROR:") {
        Style::default().fg(t.danger).add_modifier(Modifier::BOLD)
    } else if line.starts_with("WARNING") {
        Style::default().fg(t.warn).add_modifier(Modifier::BOLD)
    } else if line.starts_with("===") || line.starts_with("---") {
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
    } else if line.starts_with(">>") {
        Style::default().fg(t.text).add_modifier(Modifier::BOLD)
    } else if line.starts_with('✦') {
        Style::default().fg(t.safe).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(t.muted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_long_lines_to_width() {
        assert_eq!(wrap("short", 20), ["short"]);
        assert_eq!(wrap("", 20), [""]);
        let rows = wrap(r"   ! skipped C:\Users\me\AppData\Local\Temp\x.dll: Access is denied.", 24);
        assert!(rows.iter().all(|r| Span::raw(r.as_str()).width() <= 24), "{rows:?}");
        assert!(rows[1..].iter().all(|r| r.starts_with(CONTINUATION)));
        let joined: String = rows.iter().map(|r| r.trim()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("Access") && joined.contains("x.dll"));
        // Narrower than the indent still makes progress.
        assert!(wrap("abcdef", 2).len() >= 3);
    }
}
