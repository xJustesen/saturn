//! Read-only source: the `K` peek (a float) and the file `gd` opens for a
//! definition outside the notebook (full screen).

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

use crate::inspect::{Location, Peek};
use crate::theme::Theme;
use crate::ui::overlay::{centered, float_block};
use crate::ui::text::{cut_left, highlight, plain};

pub struct SourceView {
    title: String,
    lines: Vec<Line<'static>>,
    scroll: usize,
    /// The definition's line, highlighted.
    mark: Option<usize>,
    /// Fills the screen (a file) instead of floating (a peek).
    pub full: bool,
    /// Where `Enter` goes from a peek.
    location: Option<Location>,
    /// Rows shown at the last draw, for paging.
    view_rows: usize,
}

pub enum SourceAction {
    None,
    Close,
    Goto(Location),
}

impl SourceView {
    /// The definition's source, under its documentation when the source
    /// does not carry it; the signature alone when there is no source.
    pub fn peek(p: Peek, theme: &Theme, tab_width: usize) -> Self {
        let mut lines = Vec::new();
        let code = if p.source.is_empty() { &p.title } else { &p.source };
        let doc_start = p.doc.lines().next().unwrap_or("");
        if !doc_start.is_empty() && !p.source.contains(doc_start) {
            lines.extend(plain(&p.doc, theme.muted()).lines);
            lines.push(Line::default());
        }
        lines.extend(highlight(code, "py", &theme.syntax, tab_width).lines);
        let title = p.location.as_ref().map(Location::label).unwrap_or_default();
        SourceView { title, lines, scroll: 0, mark: None, full: false, location: p.location, view_rows: 0 }
    }

    /// The file at `path`, opened on `row`.
    pub fn file(path: &Path, row: usize, theme: &Theme, tab_width: usize) -> std::io::Result<Self> {
        let source = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        let mut lines = highlight(&source, "py", &theme.syntax, tab_width).lines;
        let width = lines.len().to_string().len();
        let numbers = Style::default().fg(theme.ui.line_numbers);
        for (i, line) in lines.iter_mut().enumerate() {
            line.spans.insert(0, Span::styled(format!("{:>width$} ", i + 1), numbers));
        }
        Ok(SourceView {
            title: path.display().to_string(),
            lines,
            scroll: row.saturating_sub(5),
            mark: Some(row),
            full: true,
            location: None,
            view_rows: 0,
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SourceAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half = (self.view_rows / 2).max(1);
        let page = self.view_rows.saturating_sub(1).max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('K') => return SourceAction::Close,
            KeyCode::Enter => {
                if let Some(loc) = self.location.take() {
                    return SourceAction::Goto(loc);
                }
            }
            KeyCode::Char('d') if ctrl => self.scroll += half,
            KeyCode::Char('u') if ctrl => self.scroll = self.scroll.saturating_sub(half),
            KeyCode::Char('j') | KeyCode::Down => self.scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll += page,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
        SourceAction::None
    }
}

pub fn render(buf: &mut Buffer, area: Rect, v: &mut SourceView, theme: &Theme) {
    let rect = if v.full {
        area
    } else {
        let max = (area.height * 2 / 3).max(3);
        centered(area, 80, (v.lines.len() as u16).saturating_add(2).min(max))
    };
    Clear.render(rect, buf);
    let hint = if v.location.is_some() { " Enter go to definition · q close " } else { " q close " };
    let title = cut_left(&v.title, rect.width.saturating_sub(6) as usize);
    let mut block = float_block(theme, theme.ui.border).title_bottom(hint);
    if !title.is_empty() {
        block = block.title(format!(" {title} "));
    }
    let inner = block.inner(rect);
    block.render(rect, buf);
    v.view_rows = inner.height as usize;
    v.scroll = v.scroll.min(v.lines.len().saturating_sub(v.view_rows));
    for (i, line) in v.lines.iter().enumerate().skip(v.scroll).take(v.view_rows) {
        let y = inner.y + (i - v.scroll) as u16;
        if v.mark == Some(i) {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), Style::default().bg(theme.ui.selection));
        }
        buf.set_line(inner.x, y, line, inner.width);
    }
}
