//! Drawing: notebook view, status bar and overlays.

pub mod cell;
pub mod cell_picker;
pub mod chat;
pub mod dashboard;
pub mod diff;
pub mod dashboard_logo;
pub mod file_picker;
pub mod fuzzy;
pub mod icons;
pub mod inline_prompt;
pub mod layout;
pub mod notebook_view;
pub mod overlay;
pub mod popout;
pub mod source_view;
pub mod status_bar;
pub mod text;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};

use crate::app::{App, Focus, Screen};
use crate::ui::overlay::Overlay;

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let (nb_area, chat_area) = split(app, main);
    app.view = nb_area.unwrap_or(main);
    app.edit_cursor = None;
    let buf = frame.buffer_mut();
    buf.set_style(area, app.theme.base());
    // The popout covers the notebook; not drawing it underneath keeps inline
    // graphics (sixel/iTerm2 draw outside the cell grid) from bleeding through.
    if matches!(app.overlay, Some(Overlay::Popout(_))) {
        status_bar::render(buf, status, app);
        let App { nb, images, plotly, cfg, theme, overlay, .. } = app;
        let Some(Overlay::Popout(p)) = overlay else { return };
        let cell = nb.cells.get(p.cell).filter(|c| c.id == p.cell_id);
        popout::render(buf, main, p, cell, popout::PopoutCtx { cfg, theme, images, plotly });
        return;
    }
    // The files picker covers the notebook for the same reason.
    if matches!(app.overlay, Some(Overlay::Files(_))) {
        status_bar::render(buf, status, app);
        let App { theme, overlay, .. } = app;
        let Some(Overlay::Files(p)) = overlay else { return };
        file_picker::render(buf, main, p, theme);
        return;
    }
    // A file opened by `gd` covers the notebook too.
    if matches!(&app.overlay, Some(Overlay::Source(v)) if v.full) {
        status_bar::render(buf, status, app);
        let App { theme, overlay, .. } = app;
        let Some(Overlay::Source(v)) = overlay else { return };
        source_view::render(buf, main, v, theme);
        return;
    }
    if let Screen::Dashboard(d) = &app.screen {
        let info = dashboard::DashInfo {
            version: env!("CARGO_PKG_VERSION"),
            kernels: app.kernelspecs.as_ref().map(Vec::len),
            ready: app.ready_in,
            icons: app.cfg.icons,
        };
        dashboard::render(buf, main, d, &info, &app.theme);
        status_bar::render(buf, status, app);
        if let Some(ov) = &mut app.overlay {
            overlay::render(buf, area, ov, &app.theme);
        }
        return;
    }
    if let Some(a) = nb_area {
        notebook_view::render(buf, a, app);
    }
    let mut chat_cursor = None;
    let chat_focused = app.focus == Focus::Chat;
    if let (Some(a), Some(c)) = (chat_area, &mut app.chat) {
        chat_cursor = chat::render(buf, a, c, &app.theme, chat_focused, app.cfg.tab_width);
    }
    status_bar::render(buf, status, app);
    if let Some(ov) = &mut app.overlay {
        overlay::render(buf, area, ov, &app.theme);
    } else if chat_focused && chat_area.is_some() {
        if let Some(pos) = chat_cursor {
            frame.set_cursor_position(pos);
        }
    } else if let Some(pos) = app.edit_cursor {
        frame.set_cursor_position(pos);
    }
}

/// Where the notebook and the assistant panel go in `main`. The panel docks
/// on the right; when both do not fit it takes the whole area while it has
/// the keys and hides otherwise.
fn split(app: &App, main: Rect) -> (Option<Rect>, Option<Rect>) {
    if !app.chat_open || app.chat.is_none() || !matches!(app.screen, Screen::Notebook) {
        return (Some(main), None);
    }
    match chat::docked_width(main.width) {
        Some(w) => {
            let [nb, panel] = Layout::horizontal([Constraint::Min(1), Constraint::Length(w)]).areas(main);
            (Some(nb), Some(panel))
        }
        None if app.focus == Focus::Chat => (None, Some(main)),
        None => (Some(main), None),
    }
}
