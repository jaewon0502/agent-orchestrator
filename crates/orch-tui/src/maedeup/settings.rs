//! Local presentation choices. The terminal owner decides if and where to persist them.
use super::{Maedeup, layout::Layout, theme::*};
use ratatui::{buffer::Buffer, crossterm::event::KeyCode, layout::Rect, text::Line};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Density {
    Auto,
    Compact,
    Roomy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub character: bool,
    pub goals: bool,
    pub details: bool,
    pub timeline: bool,
    pub memory: bool,
    pub blockers: bool,
    pub legend: bool,
    pub animate: bool,
    pub expanded: bool,
    pub density: Density,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            character: true,
            goals: true,
            details: true,
            timeline: false,
            memory: true,
            blockers: true,
            legend: false,
            animate: true,
            expanded: true,
            density: Density::Auto,
        }
    }
}

// Each switch has one storage key, label and description in display order.
// The last row, spacing, cycles through three values instead.
struct Switch<'a> {
    key: &'static str,
    name: &'static str,
    hint: &'static str,
    value: &'a mut bool,
}

impl Preferences {
    fn switches(&mut self) -> [Switch<'_>; 9] {
        let switch = |key, name, hint, value| Switch {
            key,
            name,
            hint,
            value,
        };
        [
            switch(
                "character",
                "누리",
                "상태를 알려 주는 혼천의",
                &mut self.character,
            ),
            switch(
                "animate",
                "움직임",
                "누리의 고리와 상태별 움직임",
                &mut self.animate,
            ),
            switch(
                "goals",
                "목표",
                "목표별 완료 수와 전체 카드 수",
                &mut self.goals,
            ),
            switch(
                "expanded",
                "결정 상세",
                "선택한 결정의 영향과 주의점",
                &mut self.expanded,
            ),
            switch(
                "details",
                "작업 카드",
                "실행 중이거나 대기 중인 카드",
                &mut self.details,
            ),
            switch(
                "timeline",
                "진행 단계",
                "카드별 계획부터 병합까지 일곱 단계",
                &mut self.timeline,
            ),
            switch(
                "legend",
                "범례",
                "진행 기호와 에이전트 색상 안내",
                &mut self.legend,
            ),
            switch(
                "memory",
                "메모리",
                "홈에서 메모리 정보 보기",
                &mut self.memory,
            ),
            switch(
                "blockers",
                "병목 요약",
                "홈 하단의 주요 대기 원인",
                &mut self.blockers,
            ),
        ]
    }

    fn presets() -> [Self; 4] {
        [
            Self::default(),
            Self {
                character: false,
                goals: false,
                details: false,
                timeline: false,
                memory: false,
                blockers: true,
                legend: false,
                animate: false,
                expanded: true,
                density: Density::Compact,
            },
            Self {
                density: Density::Roomy,
                ..Self::default()
            },
            Self {
                timeline: true,
                legend: true,
                ..Self::default()
            },
        ]
    }

    /// The caller owns opening and dismissing the panel.
    pub fn key(&mut self, selected: &mut usize, code: KeyCode) {
        use KeyCode::*;
        let count = self.switches().len() + 1;
        *selected %= count;
        match code {
            Up => *selected = (*selected + count - 1) % count,
            Down => *selected = (*selected + 1) % count,
            Char(key @ '1'..='4') => *self = Self::presets()[key as usize - '1' as usize],
            Enter | Char(' ') | Left | Right => {
                if let Some(s) = self.switches().get_mut(*selected) {
                    *s.value = match code {
                        Left => false,
                        Right => true,
                        _ => !*s.value,
                    };
                } else {
                    use Density::*;
                    self.density = match (self.density, code == Left) {
                        (Auto, false) | (Roomy, true) => Compact,
                        (Compact, false) | (Auto, true) => Roomy,
                        (Roomy, false) | (Compact, true) => Auto,
                    };
                }
            }
            _ => {}
        }
    }

    /// Encode the complete current layout, independent of the selected row.
    pub fn to_json(mut self) -> String {
        let density = match self.density {
            Density::Auto => "auto",
            Density::Compact => "compact",
            Density::Roomy => "roomy",
        };
        let mut data = json!({"version":1, "density":density});
        for s in self.switches() {
            data[s.key] = Value::Bool(*s.value);
        }
        data.to_string()
    }

    /// Allow partial versioned layouts. Invalid input never changes a live view.
    pub fn from_json(input: &str) -> Result<Self, String> {
        let mut fields: serde_json::Map<String, Value> =
            serde_json::from_str(input).map_err(|_| "화면 설정 JSON을 읽지 못했습니다.")?;
        if fields.remove("version").and_then(|v| v.as_u64()) != Some(1) {
            return Err("화면 설정 버전은 1이어야 합니다.".into());
        }
        let mut prefs = Self::default();
        if let Some(value) = fields.remove("density") {
            prefs.density = match value.as_str() {
                Some("auto") => Density::Auto,
                Some("compact") => Density::Compact,
                Some("roomy") => Density::Roomy,
                _ => return Err("density는 auto, compact, roomy 중 하나여야 합니다.".into()),
            };
        }
        for s in prefs.switches() {
            if let Some(value) = fields.remove(s.key) {
                *s.value = value
                    .as_bool()
                    .ok_or_else(|| format!("{}에는 true 또는 false를 지정하세요.", s.key))?;
            }
        }
        if !fields.is_empty() {
            return Err("지원하지 않는 화면 설정 항목이 있습니다.".into());
        }
        Ok(prefs)
    }

    /// Ten rows stay visible at 48 x 14. A narrow view uses the line above the
    /// footer for the selected explanation instead of truncating a third column.
    pub fn draw(&self, bounds: Rect, buf: &mut Buffer, selected: usize) {
        self.draw_settings(bounds, buf, selected, None);
    }

    pub(super) fn draw_home(&self, bounds: Rect, buf: &mut Buffer, selected: usize, ui: &Maedeup) {
        self.draw_settings(bounds, buf, selected, Some(Layout::home(ui, bounds.height)));
    }

    fn draw_settings(&self, bounds: Rect, buf: &mut Buffer, selected: usize, plan: Option<Layout>) {
        if bounds.width < 48 || bounds.height < 5 {
            return;
        }
        let wide = bounds.width >= 68;
        let w = bounds.width.min(86);
        let h = bounds.height.min(if bounds.height >= 24 { 27 } else { 19 });
        let frame = area(
            bounds,
            (bounds.width - w) / 2,
            (bounds.height - h) / 2,
            w,
            h,
        );
        let mut heading = brand();
        heading.push_span(span("   /   화면 설정", WHITE));
        bar(buf, frame, 0, heading);
        if wide {
            row(
                buf,
                frame,
                0,
                Line::from(span("작은 창에서는 일부 항목이 접힙니다.  ", MUTED)).right_aligned(),
            );
        }
        let mut choices = Line::default();
        let current = Self::presets().iter().position(|p| p == self);
        for (i, name) in ["1 기본", "2 집중", "3 여유", "4 전체"].iter().enumerate() {
            choices.push_span(span("  ", MUTED));
            choices.push_span(if Some(i) == current {
                badge(name, GOLD)
            } else {
                span(*name, TEXT)
            });
        }
        let top = if h >= 16 { 2 } else { 1 };
        row(buf, frame, top, choices);
        if current.is_none() {
            row(
                buf,
                frame,
                top,
                Line::from(span("직접 설정  ", GOLD)).right_aligned(),
            );
        }
        let step = if h >= 24 { 2 } else { 1 };
        let mut copy = *self;
        let switches = copy.switches();
        let selected = selected % (switches.len() + 1);
        // With fewer rows than options, the ones up to the selected option are shown.
        let room = usize::from(h - 4);
        let (start, first) = if h < 14 {
            (2, (selected + 1).saturating_sub(room))
        } else {
            ((h - switches.len() as u16 * step) / 2, 0)
        };
        let shown = if h < 14 { room } else { switches.len() + 1 };
        for i in (0..=switches.len()).skip(first).take(shown) {
            let (name, value, hint, color) = if let Some(s) = switches.get(i) {
                let folded = plan.is_some_and(|layout| match s.key {
                    "character" => layout.hero < 6,
                    "animate" => !self.character || layout.hero < 6,
                    "goals" => bounds.width < 77 && layout.hero < 3,
                    "timeline" => layout.timeline_width(bounds.width, *self) == 0,
                    "legend" => !layout.legend,
                    _ => false,
                }) && *s.value;
                let (value, color) = if folded {
                    ("켬·접힘", GOLD)
                } else if *s.value {
                    ("● 켬", WHITE)
                } else {
                    ("○ 끔", MUTED)
                };
                let hint = match s.key {
                    "timeline" | "legend" if !self.details => "작업 카드가 꺼져 있습니다.",
                    "animate" if !self.character => "누리가 꺼져 있습니다.",
                    _ if folded => "홈에 공간이 생기면 다시 표시합니다.",
                    _ => s.hint,
                };
                (s.name, value, hint, color)
            } else {
                let (value, hint) = match self.density {
                    Density::Auto => ("자동", "창 크기에 맞춰 간격을 조절합니다."),
                    Density::Compact => ("좁게", "간격을 좁혀 더 많은 정보를 봅니다."),
                    Density::Roomy => ("넓게", "정보 사이에 여백을 더 둡니다."),
                };
                let hint = if plan.is_some() && bounds.height <= 15 && self.details {
                    "작은 창에서는 필수 정보가 우선입니다."
                } else {
                    hint
                };
                ("간격", value, hint, WHITE)
            };
            let y = start + step * (i - first) as u16;
            let focus = selected == i;
            if focus {
                bar(buf, frame, y, Line::from(span("  ›", GOLD)));
                if !wide {
                    line(buf, frame, h - 2, format!("  {hint}"), MUTED);
                }
            }
            line(
                buf,
                area(frame, 5, y, 14, 1),
                0,
                name,
                if focus { GOLD } else { TEXT },
            );
            let x = if wide { 19 } else { w - 10 };
            line(
                buf,
                area(frame, x, y, 8, 1),
                0,
                value,
                if focus { GOLD } else { color },
            );
            if wide {
                line(buf, area(frame, 27, y, w - 27, 1), 0, hint, MUTED);
            }
        }
        let footer = if wide {
            "↑↓ 이동    ←→ 변경    Enter / Space 전환    o / Esc 닫기"
        } else {
            "↑↓ 이동  ←→ 변경  Enter 전환  o / Esc 닫기"
        };
        bar(buf, frame, h - 1, Line::from(span(footer, TEXT)).centered());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::*;

    #[test]
    fn switches_are_independent_and_spacing_wraps_both_ways() {
        let original = Preferences::default();
        let mut prefs = original;
        let mut selected = 0;
        let switch_count = prefs.switches().len();
        for i in 0..switch_count {
            assert_eq!(selected, i);
            let mut initial = original;
            let before = initial.switches();
            prefs.key(&mut selected, Enter);
            for (j, switch) in prefs.switches().iter().enumerate() {
                assert_eq!(*switch.value, *before[j].value ^ (i == j));
            }
            prefs.key(&mut selected, Left);
            assert!(!*prefs.switches()[i].value);
            prefs.key(&mut selected, Right);
            assert!(*prefs.switches()[i].value);
            prefs = original;
            prefs.key(&mut selected, Down);
        }
        for (key, expected) in [
            (Left, Density::Roomy),
            (Right, Density::Auto),
            (Char(' '), Density::Compact),
        ] {
            prefs.key(&mut selected, key);
            assert_eq!(prefs.density, expected);
        }
        prefs.key(&mut selected, Down);
        assert_eq!(selected, 0);
        prefs.key(&mut selected, Up);
        assert_eq!(selected, switch_count);
    }

    #[test]
    fn presets_and_custom_layouts_round_trip_and_invalid_values_fail_closed() {
        let mut selected = 0;
        let mut prefs = Preferences::default();
        for key in ['2', '3', '4', '1'] {
            prefs.key(&mut selected, Char(key));
            if key == '2' {
                assert!(!prefs.details && prefs.blockers && prefs.expanded);
            }
            assert_eq!(Preferences::from_json(&prefs.to_json()), Ok(prefs));
        }
        assert_eq!(prefs, Preferences::default());
        let custom = Preferences {
            memory: false,
            ..prefs
        };
        assert_eq!(
            Preferences::from_json(r#"{"version":1,"memory":false}"#),
            Ok(custom)
        );
        for bad in [
            "{}",
            r#"{"version":2}"#,
            r#"{"version":1,"character":"false"}"#,
            r#"{"version":1,"density":"small"}"#,
            r#"{"version":1,"unrecognized":true}"#,
        ] {
            assert!(Preferences::from_json(bad).is_err());
        }
    }

    #[test]
    fn selected_row_and_hints_fit_each_breakpoint() {
        let mut prefs = Preferences::default();
        for (w, h) in [(48, 14), (48, 15), (67, 16), (68, 19), (80, 24), (100, 30)] {
            let a = Rect::new(2, 1, w, h);
            let mut buf = Buffer::empty(Rect::new(0, 0, w + 4, h + 2));
            for i in 0..=prefs.switches().len() {
                background(a, &mut buf);
                prefs.draw(a, &mut buf, i);
                // A double-width Hangul glyph has a blank continuation cell.
                let drawn: String = buf
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .filter(|&s| s != " ")
                    .collect();
                assert_eq!(drawn.matches('›').count(), 1);
                assert!(drawn.contains("닫기"));
                let switches = prefs.switches();
                if let Some(sel) = switches.get(i) {
                    assert!(drawn.contains(&sel.hint.replace(' ', "")));
                }
                for s in switches {
                    assert!(drawn.contains(&s.name.replace(' ', "")));
                }
                assert!(drawn.contains("간격"));
                assert!(
                    buf.area
                        .positions()
                        .filter(|&p| !a.contains(p))
                        .all(|p| buf[p] == ratatui::buffer::Cell::EMPTY)
                );
            }
        }
    }
}
