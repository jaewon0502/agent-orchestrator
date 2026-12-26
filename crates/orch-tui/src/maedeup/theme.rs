//! Cell-based drawing helpers shared by the home view and the full-screen panels.
use super::Source;
use crate::i18n::ScreenText as T;
use orch_contract::Locale;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Widget},
};

pub(super) const BG: Color = Color::from_u32(0x0b0f17);
pub(super) const PANEL: Color = Color::from_u32(0x111724);
/// Behind the one row that the keys act on.
pub(super) const SELECTED: Color = Color::from_u32(0x211e16);
pub(super) const EDGE: Color = Color::from_u32(0x384359);
pub(super) const MUTED: Color = Color::from_u32(0x9aa6ba);
pub(super) const TEXT: Color = Color::from_u32(0xd7dce5);
pub(super) const WHITE: Color = Color::from_u32(0xf4f6f9);
pub(super) const GOLD: Color = Color::from_u32(0xffd75f);
pub(super) const RED: Color = Color::from_u32(0xff6675);
pub(super) const GREEN: Color = Color::from_u32(0x7fd4a0);
pub(super) const CLAUDE: Color = Color::from_u32(0xe08a62);
pub(super) const CODEX: Color = Color::from_u32(0xd5b8ff);
pub(super) const GEMINI: Color = Color::from_u32(0x4c8df6);

pub(super) fn agent_color(agent: &str) -> Color {
    match agent.chars().next() {
        Some('C') => CLAUDE,
        Some('X') => CODEX,
        Some('G') => GEMINI,
        _ => TEXT,
    }
}

pub(super) fn background(a: Rect, b: &mut Buffer) {
    for y in a.top()..a.bottom() {
        // A wide letter that starts before this area would be drawn over its first column.
        if a.left() > b.area.left() {
            let before = &mut b[(a.left() - 1, y)];
            if Span::raw(before.symbol()).width() > 1 {
                before.set_symbol(" ");
            }
        }
        for x in a.left()..a.right() {
            let cell = &mut b[(x, y)];
            cell.reset();
            cell.set_fg(TEXT).set_bg(BG);
        }
    }
}

pub(super) fn area(a: Rect, x: u16, y: u16, w: u16, h: u16) -> Rect {
    Rect::new(
        a.x + x.min(a.width),
        a.y + y.min(a.height),
        w.min(a.width.saturating_sub(x)),
        h.min(a.height.saturating_sub(y)),
    )
}

pub(super) fn span<'a>(s: impl Into<std::borrow::Cow<'a, str>>, color: Color) -> Span<'a> {
    Span::styled(s, Style::new().fg(color))
}

pub(super) fn badge<'a>(s: &'a str, color: Color) -> Span<'a> {
    Span::styled(s, Style::new().fg(BG).bg(color).bold())
}

/// A badge of a text from the catalog, with its space on both sides.
pub(super) fn chip(text: &str, color: Color) -> Span<'static> {
    badge("", color).content(format!(" {text} "))
}

pub(super) fn row<'a>(b: &mut Buffer, a: Rect, y: u16, s: impl Into<Line<'a>>) {
    s.into().render(area(a, 0, y, a.width, 1), b);
}

pub(super) fn line<'a>(
    b: &mut Buffer,
    a: Rect,
    y: u16,
    s: impl Into<std::borrow::Cow<'a, str>>,
    color: Color,
) {
    row(b, a, y, span(s, color));
}

/// Clip on a terminal cell boundary and mark a shortened field.
pub(super) fn clipped(b: &mut Buffer, a: Rect, y: u16, s: &str, color: Color) {
    if s.len() <= usize::from(a.width) || Line::from(s).width() <= usize::from(a.width) {
        line(b, a, y, s, color);
    } else if a.width > 0 {
        let end = a.width - 1;
        line(b, area(a, 0, y, end, 1), 0, s, color);
        line(b, area(a, end, y, 1, 1), 0, "…", color);
    }
}

pub(super) fn panel<'a>(b: &mut Buffer, a: Rect, label: impl Into<Line<'a>>, color: Color) -> Rect {
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(color))
        .title(label);
    let inner = block.inner(a);
    block.render(a, b);
    area(inner, 1, 0, inner.width.saturating_sub(2), inner.height)
}

pub(super) fn brand() -> Line<'static> {
    Line::from(vec![
        span("▰", CLAUDE),
        span("▰", CODEX),
        span("▰ ", GEMINI),
        span("orch", WHITE),
    ])
}

pub(super) fn tag(l: Locale, source: Source) -> Span<'static> {
    match source {
        Source::Demo => badge(" 시연 ", CODEX),
        Source::Snapshot => chip(T::ReadOnly.text(l), WHITE),
        Source::Offline => chip(T::TagOffline.text(l), RED),
    }
}

pub(super) fn bar(b: &mut Buffer, a: Rect, y: u16, content: Line<'_>) {
    let r = area(a, 0, y, a.width, 1);
    b.set_style(r, Style::new().bg(PANEL));
    content.render(r, b);
}
