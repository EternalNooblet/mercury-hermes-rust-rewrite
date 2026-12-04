//! Reveal motion for floating surfaces (redesign tokens/motion.css and portal-shell.css): a scrim
//! fades in over the slow step; a card or menu rises 6px and fades in over the base step; both on
//! the one quick-settle easing. Navigation, selection and panel folds never animate, and leaving
//! is instant. Iced cannot fade a whole subtree, so a surface arrives under a veil of its own
//! colour that clears.
use iced::{Animation, Color, Element, Length, animation::Easing, widget::{Space, container, stack}};
use std::time::{Duration, Instant};

/// --portal-motion-base: disclosures, popovers and reveals.
const BASE: Duration = Duration::from_millis(180);
/// --portal-motion-slow: drawers and decorative fades (the scrim).
const SLOW: Duration = Duration::from_millis(240);
/// --portal-ease, cubic-bezier(0.2, 0.8, 0.2, 1): a quick settle.
const EASE: Easing = Easing::EaseOutQuart;
/// portal-toast-in / portal-sheet-in travel.
const RISE: f32 = 6.0;

pub(super) struct Reveal {
    key: Option<String>,
    surface: Animation<bool>,
    scrim: Animation<bool>,
    now: Instant,
}

impl Default for Reveal {
    fn default() -> Self {
        Self { key: None, surface: Animation::new(true), scrim: Animation::new(true), now: Instant::now() }
    }
}

impl Reveal {
    /// Moves the clock to `now` and starts the reveal when a different surface (`key`) opens.
    pub(super) fn sync(&mut self, key: Option<String>, now: Instant) {
        self.now = now;
        if key == self.key { return; }
        if key.is_some() {
            self.surface = Animation::new(false).duration(BASE).easing(EASE).go(true, now);
            self.scrim = Animation::new(false).duration(SLOW).easing(EASE).go(true, now);
        }
        self.key = key;
    }

    /// Whether a reveal is in flight, so the app asks for frames only then.
    pub(super) fn animating(&self) -> bool { self.surface.is_animating(self.now) || self.scrim.is_animating(self.now) }

    /// A scrim's alpha on its way to `alpha`.
    pub(super) fn scrim(&self, alpha: f32) -> f32 { self.scrim.interpolate(0.0, alpha, self.now) }

    /// How far below its resting place the surface still is; callers add it to their offset.
    pub(super) fn rise(&self) -> f32 { RISE * (1.0 - self.progress()) }

    /// `surface` under a veil of `ground` (its own fill) that clears as it arrives.
    pub(super) fn surface<'a, M: 'a>(&self, surface: Element<'a, M>, ground: Color, radius: f32) -> Element<'a, M> {
        let t = self.progress();
        if t >= 1.0 { return surface; }
        let veil = container(Space::new().width(Length::Fill).height(Length::Fill)).style(move |_| container::Style {
            background: Some(Color { a: 1.0 - t, ..ground }.into()),
            border: iced::Border { radius: radius.into(), ..Default::default() }, ..Default::default()
        });
        stack![surface, veil].into()
    }

    fn progress(&self) -> f32 { self.surface.interpolate(0.0, 1.0, self.now) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_surface_rises_in_and_settles_within_the_slow_step() {
        let start = Instant::now();
        let mut reveal = Reveal::default();
        reveal.sync(Some("menu".into()), start);
        assert!(reveal.animating());
        assert!((reveal.rise() - RISE).abs() < 0.01 && reveal.scrim(0.22) < 0.01);
        reveal.sync(Some("menu".into()), start + SLOW);
        assert!(!reveal.animating());
        assert!(reveal.rise() < 0.01 && (reveal.scrim(0.22) - 0.22).abs() < 0.001);
    }

    #[test]
    fn the_same_surface_does_not_restart_and_closing_is_instant() {
        let start = Instant::now();
        let mut reveal = Reveal::default();
        reveal.sync(Some("menu".into()), start);
        reveal.sync(Some("menu".into()), start + BASE);
        assert!(reveal.rise() < 0.01);
        reveal.sync(None, start + BASE);
        reveal.sync(None, start + BASE + Duration::from_millis(1));
        assert!(reveal.rise() < 0.01);
    }
}
