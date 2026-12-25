//! Local presentation choices. The terminal owner decides if and where to persist them.
use super::{Maedeup, layout::Layout, theme::*};
use crate::i18n::ScreenText as T;
use orch_contract::Locale;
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
    name: T,
    hint: T,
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
                T::LookCharacter,
                T::LookCharacterHint,
                &mut self.character,
            ),
            switch(
                "animate",
                T::LookAnimate,
                T::LookAnimateHint,
                &mut self.animate,
            ),
            switch("goals", T::LookGoals, T::LookGoalsHint, &mut self.goals),
            switch(
                "expanded",
                T::LookExpanded,
                T::LookExpandedHint,
                &mut self.expanded,
            ),
            switch(
                "details",
                T::LookDetails,
                T::LookDetailsHint,
                &mut self.details,
            ),
            switch(
                "timeline",
                T::LookTimeline,
                T::LookTimelineHint,
                &mut self.timeline,
            ),
            switch("legend", T::LookLegend, T::LookLegendHint, &mut self.legend),
            switch("memory", T::LookMemory, T::LookMemoryHint, &mut self.memory),
            switch(
                "blockers",
                T::LookBlockers,
                T::LookBlockersHint,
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

    /// Allow partial versioned layouts. Invalid input never changes a live view. The error is what
    /// is wrong and, for its `{key}`, the entry it is about.
    pub fn from_json(input: &str) -> Result<Self, (T, &'static str)> {
        let mut fields: serde_json::Map<String, Value> =
            serde_json::from_str(input).map_err(|_| (T::LookBadJson, ""))?;
        if fields.remove("version").and_then(|v| v.as_u64()) != Some(1) {
            return Err((T::LookBadVersion, ""));
        }
        let mut prefs = Self::default();
        if let Some(value) = fields.remove("density") {
            prefs.density = match value.as_str() {
                Some("auto") => Density::Auto,
                Some("compact") => Density::Compact,
                Some("roomy") => Density::Roomy,
                _ => return Err((T::LookBadDensity, "")),
            };
        }
        for s in prefs.switches() {
            if let Some(value) = fields.remove(s.key) {
                *s.value = value.as_bool().ok_or((T::LookBadSwitch, s.key))?;
            }
        }
        if !fields.is_empty() {
            return Err((T::LookBadField, ""));
        }
        Ok(prefs)
    }

    /// Ten rows stay visible at 48 x 14. A narrow view uses the line above the
    /// footer for the selected explanation instead of truncating a third column.
    pub fn draw(&self, bounds: Rect, buf: &mut Buffer, selected: usize) {
        self.draw_settings(bounds, buf, selected, None, Locale::Ko);
    }

    pub(super) fn draw_home(&self, bounds: Rect, buf: &mut Buffer, selected: usize, ui: &Maedeup) {
        let plan = Layout::home(ui, bounds.height);
        self.draw_settings(bounds, buf, selected, Some(plan), ui.locale);
    }

    fn draw_settings(
        &self,
        bounds: Rect,
        buf: &mut Buffer,
        selected: usize,
        plan: Option<Layout>,
        l: Locale,
    ) {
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
        heading.push_span(span(format!("   /   {}", T::LookTitle.text(l)), WHITE));
        bar(buf, frame, 0, heading);
        if wide {
            row(
                buf,
                frame,
                0,
                Line::from(span(format!("{}  ", T::LookFolds.text(l)), MUTED)).right_aligned(),
            );
        }
        let mut choices = Line::default();
        let current = Self::presets().iter().position(|p| p == self);
        for (i, name) in [T::LookDefault, T::LookFocus, T::LookRoomy, T::LookAll]
            .iter()
            .enumerate()
        {
            let name = name.text(l);
            choices.push_span(span("  ", MUTED));
            choices.push_span(if Some(i) == current {
                badge(name, GOLD)
            } else {
                span(name, TEXT)
            });
        }
        let top = if h >= 16 { 2 } else { 1 };
        row(buf, frame, top, choices);
        if current.is_none() {
            row(
                buf,
                frame,
                top,
                Line::from(span(format!("{}  ", T::LookOwn.text(l)), GOLD)).right_aligned(),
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
                    (T::LookFolded, GOLD)
                } else if *s.value {
                    (T::LookOn, WHITE)
                } else {
                    (T::LookOff, MUTED)
                };
                let hint = match s.key {
                    "timeline" | "legend" if !self.details => T::LookNoCards,
                    "animate" if !self.character => T::LookNoCharacter,
                    _ if folded => T::LookWhenRoom,
                    _ => s.hint,
                };
                (s.name, value, hint, color)
            } else {
                let (value, hint) = match self.density {
                    Density::Auto => (T::LookAuto, T::LookAutoHint),
                    Density::Compact => (T::LookCompact, T::LookCompactHint),
                    Density::Roomy => (T::LookWide, T::LookWideHint),
                };
                let hint = if plan.is_some() && bounds.height <= 15 && self.details {
                    T::LookSpacingSmall
                } else {
                    hint
                };
                (T::LookSpacing, value, hint, WHITE)
            };
            let y = start + step * (i - first) as u16;
            let focus = selected == i;
            if focus {
                bar(buf, frame, y, Line::from(span("  ›", GOLD)));
                if !wide {
                    line(buf, frame, h - 2, format!("  {}", hint.text(l)), MUTED);
                }
            }
            line(
                buf,
                area(frame, 5, y, 14, 1),
                0,
                name.text(l),
                if focus { GOLD } else { TEXT },
            );
            let x = if wide { 19 } else { w - 10 };
            line(
                buf,
                area(frame, x, y, 8, 1),
                0,
                value.text(l),
                if focus { GOLD } else { color },
            );
            if wide {
                line(buf, area(frame, 27, y, w - 27, 1), 0, hint.text(l), MUTED);
            }
        }
        let footer = if wide { T::LookKeys } else { T::LookKeysSmall };
        bar(
            buf,
            frame,
            h - 1,
            Line::from(span(footer.text(l), TEXT)).centered(),
        );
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
        assert_eq!(
            Preferences::from_json(r#"{"version":1,"legend":"on"}"#),
            Err((T::LookBadSwitch, "legend"))
        );
    }

    #[test]
    fn selected_row_and_hints_fit_each_breakpoint() {
        let mut prefs = Preferences::default();
        let sizes = [(48, 14), (48, 15), (67, 16), (68, 19), (80, 24), (100, 30)];
        let both = |size| [(size, Locale::Ko), (size, Locale::En)];
        for ((w, h), l) in sizes.into_iter().flat_map(both) {
            let bare = |text: T| text.text(l).replace(' ', "");
            let a = Rect::new(2, 1, w, h);
            let mut buf = Buffer::empty(Rect::new(0, 0, w + 4, h + 2));
            for i in 0..=prefs.switches().len() {
                background(a, &mut buf);
                prefs.draw_settings(a, &mut buf, i, None, l);
                // A double-width Hangul glyph has a blank continuation cell.
                let drawn: String = buf
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .filter(|&s| s != " ")
                    .collect();
                assert_eq!(drawn.matches('›').count(), 1);
                let keys = if w >= 68 {
                    T::LookKeys
                } else {
                    T::LookKeysSmall
                };
                assert!(drawn.contains(&bare(keys)));
                let switches = prefs.switches();
                if let Some(sel) = switches.get(i) {
                    assert!(drawn.contains(&bare(sel.hint)));
                }
                for s in switches {
                    assert!(drawn.contains(&bare(s.name)));
                }
                assert!(drawn.contains(&bare(T::LookSpacing)));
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
