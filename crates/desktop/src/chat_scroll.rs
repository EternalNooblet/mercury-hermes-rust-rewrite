//! Turn-anchored scroll preservation for the conversation transcript.
//!
//! Tracks the currently visible turn and relative offset within that turn so
//! screen switches, pane toggles, HUD transitions, and transcript width reflows
//! restore the reader's exact reading position instead of resetting to 0.0 or
//! drifting to an earlier turn when lines wrap.
use iced::{
    Rectangle, Task, Vector,
    advanced::widget::{
        self, Id, Operation,
        operation::{Outcome, Scrollable},
    },
    widget::scrollable::AbsoluteOffset,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Anchor {
    pub turn: usize,
    /// Relative position (0.0..=1.0) within `turn` where the viewport top sits.
    pub fraction: f32,
}

pub(super) fn scroll_id(hud: bool) -> &'static str {
    if hud { "hud.conversation" } else { "conversation" }
}

pub(super) fn turn_id(hud: bool, turn: usize) -> Id {
    if hud {
        Id::from(format!("hud.conversation.turn.{turn}"))
    } else {
        Id::from(format!("conversation.turn.{turn}"))
    }
}

/// Measure which turn is currently at the top of the active transcript's viewport.
pub(super) fn measure_anchor(hud: bool, turn_count: usize) -> Task<Option<Anchor>> {
    if turn_count == 0 {
        return Task::none();
    }
    let turn_ids = (0..turn_count).map(|i| turn_id(hud, i)).collect();
    widget::operate(MeasureAnchor {
        scroll_id: Id::new(scroll_id(hud)),
        turn_ids,
        viewport: None,
        turns: Vec::new(),
    })
}

/// Compute the post-reflow scroll offset that keeps `anchor` at the viewport top.
pub(super) fn resolve_anchor(
    hud: bool,
    anchor: Anchor,
    fallback: Option<AbsoluteOffset>,
) -> Task<Option<AbsoluteOffset>> {
    widget::operate(ResolveAnchor {
        scroll_id: Id::new(scroll_id(hud)),
        target_id: turn_id(hud, anchor.turn),
        fraction: anchor.fraction,
        fallback,
        viewport: None,
        found: None,
    })
}

struct MeasureAnchor {
    scroll_id: Id,
    turn_ids: Vec<Id>,
    viewport: Option<(f32, f32)>, // (content_top, scroll_y)
    turns: Vec<(usize, f32, f32)>, // (turn_index, bounds.y, bounds.height)
}

impl Operation<Option<Anchor>> for MeasureAnchor {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Option<Anchor>>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        if id == Some(&self.scroll_id) {
            self.viewport = Some((content_bounds.y, translation.y));
        }
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        let Some(id) = id else { return };
        if let Some(index) = self.turn_ids.iter().position(|candidate| candidate == id) {
            self.turns.push((index, bounds.y, bounds.height));
        }
    }

    fn finish(&self) -> Outcome<Option<Anchor>> {
        let Some((content_top, scroll_y)) = self.viewport else {
            return Outcome::Some(None);
        };
        if self.turns.is_empty() {
            return Outcome::Some(None);
        }
        let chosen = self
            .turns
            .iter()
            .find(|&&(_, y, height)| (y - content_top) + height > scroll_y)
            .or_else(|| self.turns.last())
            .copied();
        let anchor = chosen.map(|(turn, y, height)| {
            let turn_top = y - content_top;
            let fraction = ((scroll_y - turn_top) / height.max(1.0)).clamp(0.0, 1.0);
            Anchor { turn, fraction }
        });
        Outcome::Some(anchor)
    }
}

struct ResolveAnchor {
    scroll_id: Id,
    target_id: Id,
    fraction: f32,
    fallback: Option<AbsoluteOffset>,
    viewport: Option<(f32, f32)>, // (content_top, max_scroll)
    found: Option<(f32, f32)>,    // (bounds.y, bounds.height)
}

impl Operation<Option<AbsoluteOffset>> for ResolveAnchor {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Option<AbsoluteOffset>>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        if id == Some(&self.scroll_id) {
            let max_scroll = (content_bounds.height - bounds.height).max(0.0);
            self.viewport = Some((content_bounds.y, max_scroll));
        }
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&self.target_id) {
            self.found = Some((bounds.y, bounds.height));
        }
    }

    fn finish(&self) -> Outcome<Option<AbsoluteOffset>> {
        let resolved = match (self.viewport, self.found) {
            (Some((content_top, max_scroll)), Some((y, height))) => {
                let target_y = ((y - content_top) + self.fraction * height).clamp(0.0, max_scroll);
                Some(AbsoluteOffset { x: 0.0, y: target_y })
            }
            _ => self.fallback,
        };
        Outcome::Some(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Point;

    struct DummyScrollable;
    impl Scrollable for DummyScrollable {
        fn snap_to(&mut self, _: iced::widget::scrollable::RelativeOffset<Option<f32>>) {}
        fn scroll_to(&mut self, _: iced::widget::scrollable::AbsoluteOffset<Option<f32>>) {}
        fn scroll_by(&mut self, _: AbsoluteOffset, _: Rectangle, _: Rectangle) {}
    }

    #[test]
    fn anchor_tracks_visible_turn_across_width_reflow() {
        // Wide layout: 20 turns, each 200 px tall starting at content_top = 40.0.
        // Viewport top is at scroll_y = 2450.0 -> turn 12 (2400..2600), fraction = 0.25.
        let main_scroll = Id::new(scroll_id(false));
        let mut measure = MeasureAnchor {
            scroll_id: main_scroll.clone(),
            turn_ids: (0..20).map(|i| turn_id(false, i)).collect(),
            viewport: None,
            turns: Vec::new(),
        };
        let mut dummy = DummyScrollable;
        measure.scrollable(
            Some(&main_scroll),
            Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(719.0, 600.0)),
            Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(719.0, 4000.0)),
            Vector::new(0.0, 2450.0),
            &mut dummy,
        );
        for i in 0..20 {
            let id = turn_id(false, i);
            measure.container(
                Some(&id),
                Rectangle::new(Point::new(0.0, 40.0 + i as f32 * 200.0), iced::Size::new(719.0, 200.0)),
            );
        }
        let Outcome::Some(Some(anchor)) = measure.finish() else {
            panic!("expected anchor");
        };
        assert_eq!(anchor.turn, 12);
        assert!((anchor.fraction - 0.25).abs() < 1e-4, "{anchor:?}");

        // Narrow layout (e.g. Files pane opened): earlier turns wrap to 300 px tall each.
        // Turn 12 now starts at 12 * 300 = 3600 px; 25% into turn 12 is 3675 px (not 2450 px!).
        let mut resolve = ResolveAnchor {
            scroll_id: main_scroll.clone(),
            target_id: turn_id(false, anchor.turn),
            fraction: anchor.fraction,
            fallback: Some(AbsoluteOffset { x: 0.0, y: 2450.0 }),
            viewport: None,
            found: None,
        };
        resolve.scrollable(
            Some(&main_scroll),
            Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(481.0, 600.0)),
            Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(481.0, 6000.0)),
            Vector::new(0.0, 0.0),
            &mut dummy,
        );
        for i in 0..20 {
            let id = turn_id(false, i);
            resolve.container(
                Some(&id),
                Rectangle::new(Point::new(0.0, 40.0 + i as f32 * 300.0), iced::Size::new(481.0, 300.0)),
            );
        }
        let Outcome::Some(Some(offset)) = resolve.finish() else {
            panic!("expected resolved offset");
        };
        assert!((offset.y - 3675.0).abs() < 1e-3, "{offset:?}");
    }

    #[test]
    fn dual_window_hud_and_main_transcripts_do_not_mix_bounds() {
        let mut dummy = DummyScrollable;
        let feed = |op: &mut dyn Operation<Option<AbsoluteOffset>>, hud_first: bool, dummy: &mut DummyScrollable| {
            let main_pass = |op: &mut dyn Operation<Option<AbsoluteOffset>>, dummy: &mut DummyScrollable| {
                let id = Id::new(scroll_id(false));
                op.scrollable(
                    Some(&id),
                    Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(719.0, 600.0)),
                    Rectangle::new(Point::new(0.0, 40.0), iced::Size::new(719.0, 5000.0)),
                    Vector::new(0.0, 0.0),
                    dummy,
                );
                for i in 0..25 {
                    let tid = turn_id(false, i);
                    op.container(Some(&tid), Rectangle::new(Point::new(0.0, 40.0 + i as f32 * 200.0), iced::Size::new(719.0, 200.0)));
                }
            };
            let hud_pass = |op: &mut dyn Operation<Option<AbsoluteOffset>>, dummy: &mut DummyScrollable| {
                let id = Id::new(scroll_id(true));
                op.scrollable(
                    Some(&id),
                    Rectangle::new(Point::new(0.0, 10.0), iced::Size::new(480.0, 400.0)),
                    Rectangle::new(Point::new(0.0, 10.0), iced::Size::new(480.0, 8000.0)),
                    Vector::new(0.0, 0.0),
                    dummy,
                );
                for i in 0..25 {
                    let tid = turn_id(true, i);
                    op.container(Some(&tid), Rectangle::new(Point::new(0.0, 10.0 + i as f32 * 320.0), iced::Size::new(480.0, 320.0)));
                }
            };
            if hud_first {
                hud_pass(op, dummy);
                main_pass(op, dummy);
            } else {
                main_pass(op, dummy);
                hud_pass(op, dummy);
            }
        };

        // Opening HUD from turn 12 (fraction 0.5) resolves HUD's turn 12 (12*320 + 160 = 4000) in both orders.
        for hud_first in [false, true] {
            let mut resolve_hud = ResolveAnchor {
                scroll_id: Id::new(scroll_id(true)),
                target_id: turn_id(true, 12),
                fraction: 0.5,
                fallback: None,
                viewport: None,
                found: None,
            };
            feed(&mut resolve_hud, hud_first, &mut dummy);
            let Outcome::Some(Some(offset)) = resolve_hud.finish() else { panic!("expected hud offset") };
            assert!((offset.y - 4000.0).abs() < 1e-3, "hud_first={hud_first}: {offset:?}");
        }

        // Closing HUD from turn 16 (fraction 0.25) resolves main's turn 16 (16*200 + 50 = 3250) in both orders.
        for hud_first in [false, true] {
            let mut resolve_main = ResolveAnchor {
                scroll_id: Id::new(scroll_id(false)),
                target_id: turn_id(false, 16),
                fraction: 0.25,
                fallback: None,
                viewport: None,
                found: None,
            };
            feed(&mut resolve_main, hud_first, &mut dummy);
            let Outcome::Some(Some(offset)) = resolve_main.finish() else { panic!("expected main offset") };
            assert!((offset.y - 3250.0).abs() < 1e-3, "hud_first={hud_first}: {offset:?}");
        }
    }
}
