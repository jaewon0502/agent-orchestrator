//! Spend vertical space in a fixed order. An extra row buys an enhancement
//! or more cards, never replaces cards already in view. No measurements or
//! terminal operations here: Settings uses the very same allocation as Home.
use super::{Density, Maedeup, Preferences};

#[derive(Clone, Copy, Debug)]
pub(super) struct Layout {
    pub banners: u16,
    /// The badges, then the line that says who works.
    pub facts: u16,
    pub hero: u16,
    pub decision: u16,
    pub memory: u16,
    pub gaps: [u16; 3],
    pub frame: bool,
    pub legend: bool,
    pub visible: u16,
    pub stride: u16,
}

impl Layout {
    pub fn home(ui: &Maedeup, height: u16) -> Self {
        Self::new(
            ui.prefs,
            height,
            ui.board.stopped,
            [
                ui.board.decisions.len(),
                ui.board.jobs.len(),
                ui.banners().count(),
            ],
            ui.board.facts.is_some(),
            ui.memory_unfolded(),
        )
    }

    fn new(
        p: Preferences,
        height: u16,
        stopped: bool,
        [decisions, jobs, banners]: [usize; 3],
        facts: bool,
        unfolded: bool,
    ) -> Self {
        let compact = p.density == Density::Compact;
        let roomy = p.density == Density::Roomy;
        let jobs = if p.details {
            u16::try_from(jobs).unwrap_or(u16::MAX)
        } else {
            0
        };
        let mut plan = Self {
            // Below the smallest window the rows go to what a key acts on.
            banners: banners.min(match height {
                24.. => 2,
                12.. => 1,
                _ => 0,
            }) as u16,
            facts: 0,
            hero: 2,
            decision: if decisions == 0 { 0 } else { 4 },
            memory: u16::from(p.memory),
            gaps: [0; 3],
            frame: false,
            legend: false,
            visible: jobs.min(3),
            stride: 1,
        };
        // Header, commands, optional blocker, one title row for the card table.
        let mut fixed = 2 + plan.banners + u16::from(p.blockers || stopped) + u16::from(jobs > 0);
        // Below the smallest window something else needs the rows. Resources go first, then
        // cards; the summary, the selected decision and a full stop stay.
        let full = fixed + plan.hero + plan.decision + plan.memory + plan.visible;
        if height < full {
            let mut lack = full - height;
            let freed = lack.min(plan.memory);
            plan.memory -= freed;
            lack -= freed;
            if lack >= plan.visible && plan.visible > 0 {
                // A title without cards says nothing.
                plan.visible = 0;
                fixed -= 1;
            } else {
                plan.visible -= lack.min(plan.visible);
            }
            if plan.visible == 0 {
                return plan;
            }
        }
        let mut spare =
            height.saturating_sub(fixed + plan.hero + plan.decision + plan.memory + plan.visible);
        // Reserve any partial payment for a multi-line element as whitespace.
        // Otherwise, at e.g. 26 -> 27 rows, both decisions and metrics can
        // accidentally take space from previously visible cards.
        let mut padding = 0;
        let mut take = |want: u16| {
            let n = want.min(spare);
            spare -= n;
            n
        };
        plan.facts += take(facts.into());
        plan.visible += take(jobs.min(if compact { 7 } else { 4 }) - plan.visible);
        plan.facts += take(facts.into());
        if p.expanded && decisions != 0 {
            plan.decision += take(1);
        }
        if p.character {
            let n = take(4);
            if n == 4 {
                plan.hero = 6;
            } else {
                plan.hero += n.min(1);
                padding += n.saturating_sub(1);
            }
        } else if p.goals && !compact {
            plan.hero += take(1);
        }
        if roomy {
            for gap in &mut plan.gaps {
                *gap = take(1);
            }
        }
        if jobs > 0 {
            if !compact {
                let n = take(2);
                plan.frame = n == 2;
                if !plan.frame {
                    padding += n;
                }
            }
            plan.legend = p.legend && take(1) > 0;
            plan.visible += take(jobs.min(7) - plan.visible);
        }
        if !compact && p.expanded && decisions > 1 {
            plan.decision += take((decisions - 1).min(2) as u16);
        }
        if p.memory && unfolded {
            let n = take(2);
            if n == 2 {
                plan.memory = 3;
            } else {
                padding += n;
            }
        }
        plan.visible += take(jobs - plan.visible);
        if !compact && p.expanded && decisions > 3 {
            // The other rows of the list, once every card is in view.
            plan.decision += take((decisions - 3).min(6) as u16);
        }
        if roomy && jobs > 1 && spare >= jobs - 1 {
            plan.stride = 2;
            spare -= jobs - 1;
        }
        // Keep excess height available for the focused decision if cards are off.
        // With short lists use it to separate summary, actions and resources.
        if jobs > 0 && !compact {
            padding += spare.min(3);
        }
        for i in 0..padding {
            plan.gaps[usize::from(i % 3)] += 1;
        }
        plan
    }

    pub fn timeline_width(&self, width: u16, p: Preferences) -> u16 {
        if !p.timeline || self.visible == 0 {
            return 0;
        }
        let inner = width.saturating_sub(if self.frame { 6 } else { 2 });
        if inner >= 87 {
            35
        } else if inner >= 63 {
            14
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_layout_preserves_or_gains_rows_as_height_grows() {
        for bits in 0u16..256 {
            for density in [Density::Auto, Density::Compact, Density::Roomy] {
                let p = Preferences {
                    character: bits & 1 != 0,
                    goals: bits & 2 != 0,
                    expanded: bits & 4 != 0,
                    details: true,
                    legend: bits & 8 != 0,
                    memory: bits & 16 != 0,
                    blockers: bits & 32 != 0,
                    density,
                    ..Preferences::default()
                };
                let stopped = bits & 64 != 0;
                let unfolded = bits & 128 != 0;
                for jobs in [1, 3, 7, 10, 50, 200] {
                    for (decisions, banners, facts) in [
                        (0, 0, true),
                        (1, 0, false),
                        (3, 1, true),
                        (7, 0, false),
                        (7, 3, true),
                    ] {
                        let mut previous = 0;
                        for h in 9..14 {
                            let q = Layout::new(
                                p,
                                h,
                                stopped,
                                [decisions, jobs, banners],
                                facts,
                                unfolded,
                            );
                            assert!(q.visible >= previous, "{p:?} at {h}");
                            let table = q.visible + u16::from(q.visible > 0);
                            let fixed = 2 + q.banners + u16::from(p.blockers || stopped);
                            let used = fixed + q.hero + q.decision + q.memory + table;
                            assert!(used <= h, "{p:?} at {h} needs {used} rows");
                            assert!(q.hero >= 2 && (q.decision >= 4) == (decisions > 0));
                            previous = q.visible;
                        }
                        for h in 14..=70 {
                            let q = Layout::new(
                                p,
                                h,
                                stopped,
                                [decisions, jobs, banners],
                                facts,
                                unfolded,
                            );
                            assert!(
                                q.visible >= previous && usize::from(q.visible) <= jobs,
                                "{p:?} at {h}"
                            );
                            let used = 3
                                + q.banners
                                + q.facts
                                + u16::from(p.blockers || stopped)
                                + q.hero
                                + q.memory
                                + q.decision
                                + q.gaps.iter().sum::<u16>()
                                + u16::from(q.frame) * 2
                                + u16::from(q.legend)
                                + (q.visible - 1) * q.stride
                                + 1;
                            assert!(used <= h, "{p:?} at {h} needs {used} rows");
                            previous = q.visible;
                        }
                    }
                }
            }
        }
    }
}
