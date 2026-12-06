//! A self-contained HSV colour picker for the "Make it yours" accent and background slots.
//! A saturation/value square, a hue slider and a hex field; the chosen colour is applied to
//! `shell_art` on Apply and restored to the default preset on Reset. Colours are applied
//! literally, including combinations that read poorly.
use super::{Hermes, shell_art, ui};
use iced::{
    Alignment, Border, Color, Element, Fill, Length, Point, Rectangle, Theme, mouse,
    widget::{
        Space, button, canvas, column, container, row, slider, text, text_input,
    },
};

/// Which slot the open picker edits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Which { Accent, Background }

/// Hue in degrees [0, 360), saturation and value in [0, 1].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Hsv { pub h: f32, pub s: f32, pub v: f32 }

impl Hsv {
    pub fn to_color(self) -> Color {
        let c = self.v * self.s;
        let h = self.h.rem_euclid(360.0) / 60.0;
        let x = c * (1.0 - (h % 2.0 - 1.0).abs());
        let (r, g, b) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = self.v - c;
        Color { r: r + m, g: g + m, b: b + m, a: 1.0 }
    }
    pub fn from_color(color: Color) -> Self {
        let (r, g, b) = (color.r, color.g, color.b);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d == 0.0 {
            0.0
        } else if max == r {
            60.0 * (((g - b) / d) % 6.0)
        } else if max == g {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        Self { h: h.rem_euclid(360.0), s: if max == 0.0 { 0.0 } else { d / max }, v: max }
    }
}

#[derive(Default)]
pub(super) struct State {
    /// The slot being edited, if the picker is open.
    open: Option<Which>,
    hsv: Hsv,
    hex: String,
    /// Set while the hex field holds an unparseable value, so Apply can refuse it.
    hex_error: bool,
}
impl Default for Hsv { fn default() -> Self { Hsv { h: 220.0, s: 0.85, v: 0.95 } } }

#[derive(Clone, Debug)]
pub(super) enum Action {
    /// Open the picker on a slot, seeded from its current colour.
    Open(Which),
    /// The saturation/value square was dragged: (s, v).
    Sv(f32, f32),
    Hue(f32),
    Hex(String),
    Apply,
    Reset,
    Close,
}

impl State {
    pub(super) fn is_open(&self, which: Which) -> bool { self.open == Some(which) }
    fn seed(&mut self, which: Which, color: Color) {
        self.hsv = Hsv::from_color(color);
        self.hex = shell_art::hex(color);
        self.hex_error = false;
        self.open = Some(which);
    }
}

pub(super) fn update(app: &mut Hermes, action: Action) -> iced::Task<super::Message> {
    match action {
        Action::Open(which) => {
            let color = match which {
                Which::Accent => shell_art::accent().fill(),
                Which::Background => shell_art::ground(app.dark).base,
            };
            app.color_picker.seed(which, color);
        }
        Action::Sv(s, v) => {
            app.color_picker.hsv.s = s.clamp(0.0, 1.0);
            app.color_picker.hsv.v = v.clamp(0.0, 1.0);
            app.color_picker.hex = shell_art::hex(app.color_picker.hsv.to_color());
            app.color_picker.hex_error = false;
        }
        Action::Hue(h) => {
            app.color_picker.hsv.h = h.rem_euclid(360.0);
            app.color_picker.hex = shell_art::hex(app.color_picker.hsv.to_color());
            app.color_picker.hex_error = false;
        }
        Action::Hex(value) => {
            app.color_picker.hex = value.clone();
            match shell_art::parse_hex(&value) {
                Some(color) => {
                    app.color_picker.hsv = Hsv::from_color(color);
                    app.color_picker.hex_error = false;
                }
                None => app.color_picker.hex_error = !value.trim().is_empty(),
            }
        }
        Action::Reset => {
            let choice = match app.color_picker.open {
                Some(Which::Accent) | None => shell_art::Choice { accent: Some(shell_art::Accent::Blue), ..Default::default() },
                Some(Which::Background) => shell_art::Choice { background: Some(shell_art::Ground::Navy), ..Default::default() },
            };
            if let Some(library) = &app.library && let Err(e) = shell_art::choose(library.root(), choice) {
                app.error(format!("Could not save the color: {e}"));
            }
            app.color_picker.open = None;
        }
        Action::Apply => {
            if app.color_picker.hex_error {
                return iced::Task::none();
            }
            let color = app.color_picker.hsv.to_color();
            let choice = match app.color_picker.open {
                Some(Which::Accent) | None => shell_art::Choice { accent: Some(shell_art::Accent::Custom(color)), ..Default::default() },
                Some(Which::Background) => shell_art::Choice { background: Some(shell_art::Ground::Custom(color)), ..Default::default() },
            };
            if let Some(library) = &app.library && let Err(e) = shell_art::choose(library.root(), choice) {
                app.error(format!("Could not save the color: {e}"));
            }
            app.color_picker.open = None;
        }
        Action::Close => app.color_picker.open = None,
    }
    iced::Task::none()
}

/// The inline picker panel, shown under the "Make it yours" card when a Custom swatch opens it.
pub(super) fn view(app: &Hermes, which: Which) -> Element<'_, super::Message> {
    let p = ui::palette(app.dark);
    let state = &app.color_picker;
    let title = match which { Which::Accent => "Custom accent", Which::Background => "Custom background" };
    let preview = state.hsv.to_color();
    let swatch = container(Space::new().width(40).height(40))
        .style(move |_| container::Style { background: Some(preview.into()), border: Border { color: p.ink(0.2), width: 1.0, radius: 6.0.into() }, ..Default::default() });
    let square: Element<'_, super::Message> = canvas(SvSquare { hsv: state.hsv }).width(Length::Fixed(220.0)).height(Length::Fixed(150.0)).into();
    let act = super::Message::ColorPicker;
    let hue = slider(0.0..=360.0, state.hsv.h, move |h| act(Action::Hue(h))).step(1.0_f32).width(220);
    let hex_field = text_input("#rrggbb", &state.hex).on_input(move |v| act(Action::Hex(v))).padding([6, 8]).size(12);
    let mut warns = column![].spacing(4);
    if state.hex_error { warns = warns.push(text("Not a colour. Use #rgb or #rrggbb.").size(11).color(Color::from_rgb8(0xc4, 0x0d, 0x0d))); }
    let apply = button(text("Apply").size(12)).padding([6, 12]).on_press(act(Action::Apply))
        .style(move |theme, status| { let mut s = button::text(theme, status); s.background = Some(shell_art::accent().fill().into()); s.text_color = shell_art::accent().on(); s.border.radius = 4.0.into(); s });
    let reset = button(text("Reset").size(12)).padding([6, 12]).on_press(act(Action::Reset)).style(ui::quiet_button);
    let close = button(text("Close").size(12)).padding([6, 12]).on_press(act(Action::Close)).style(ui::quiet_button);
    let body = container(column![
        row![text(title).size(13).font(ui::medium()).color(p.foreground), Space::new().width(Fill), swatch].spacing(12).align_y(Alignment::Center),
        row![square, column![text("Hue").size(11).color(p.muted), hue, hex_field, warns].spacing(8).width(Fill)].spacing(14),
        row![Space::new().width(Fill), reset, close, apply].spacing(6),
    ].spacing(12)).padding(12).width(Fill);
    // Reuse the settings card role so the panel sits on the ground like the row above it.
    crate::settings::card(vec![body.into()], app.dark)
}

/// The saturation (x) / value (y) square for the current hue.
struct SvSquare { hsv: Hsv }

/// Whether the pointer is dragging inside the square, so a held move keeps sampling.
#[derive(Default)]
struct Drag { holding: bool }

impl canvas::Program<super::Message> for SvSquare {
    type State = Drag;

    fn update(&self, state: &mut Drag, event: &canvas::Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<super::Message>> {
        let sample = |position: Point| {
            let s = ((position.x - bounds.x) / bounds.width).clamp(0.0, 1.0);
            let v = 1.0 - ((position.y - bounds.y) / bounds.height).clamp(0.0, 1.0);
            canvas::Action::publish(super::Message::ColorPicker(Action::Sv(s, v))).and_capture()
        };
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(position) = cursor.position_in(bounds) { state.holding = true; Some(sample(position)) } else { None }
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => { state.holding = false; None }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.holding => {
                // Keep sampling while held, even past the edge (the sample clamps).
                let position = cursor.position().unwrap_or(Point::ORIGIN);
                Some(sample(position))
            }
            _ => None,
        }
    }

    fn draw(&self, _state: &Drag, renderer: &iced::Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let steps = 24u32;
        // Value falls as thin horizontal bands; saturation sweeps left→right across each.
        for row in 0..steps {
            let v = 1.0 - row as f32 / (steps - 1) as f32;
            let y = bounds.height * row as f32 / steps as f32;
            let h = bounds.height / steps as f32 + 1.0;
            for col in 0..steps {
                let s = col as f32 / (steps - 1) as f32;
                let color = Hsv { h: self.hsv.h, s, v }.to_color();
                let x = bounds.width * col as f32 / steps as f32;
                let w = bounds.width / steps as f32 + 1.0;
                frame.fill(&canvas::Path::rectangle(Point::new(x, y), iced::Size::new(w, h)), color);
            }
        }
        // A ring marking the current sat/value.
        let marker = Point::new(self.hsv.s * bounds.width, (1.0 - self.hsv.v) * bounds.height);
        frame.stroke(&canvas::Path::circle(marker, 6.0), canvas::Stroke::default().with_color(Color::WHITE).with_width(2.0));
        frame.stroke(&canvas::Path::circle(marker, 7.0), canvas::Stroke::default().with_color(Color::BLACK).with_width(1.0));
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, _state: &Drag, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if cursor.is_over(bounds) { mouse::Interaction::Crosshair } else { mouse::Interaction::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Color, b: Color) -> bool { (a.r - b.r).abs() < 0.01 && (a.g - b.g).abs() < 0.01 && (a.b - b.b).abs() < 0.01 }

    #[test]
    fn hsv_round_trips_through_rgb() {
        for color in [Color::from_rgb8(0, 0, 242), Color::from_rgb8(0xf2, 0xf2, 0x00), Color::from_rgb8(0x6d, 0x28, 0xd9), Color::from_rgb8(0x1e, 0x12, 0x30)] {
            assert!(close(Hsv::from_color(color).to_color(), color), "round trip failed for {color:?}");
        }
    }

    #[test]
    fn hex_parses_six_and_three_digit_forms() {
        assert_eq!(shell_art::parse_hex("#0000f2"), Some(Color::from_rgb8(0, 0, 242)));
        assert_eq!(shell_art::parse_hex("#fff"), Some(Color::from_rgb8(255, 255, 255)));
        assert_eq!(shell_art::parse_hex("not a colour"), None);
        assert_eq!(shell_art::parse_hex("#12345"), None);
    }

    #[test]
    fn hex_formats_back_to_the_same_value() {
        for color in [Color::from_rgb8(13, 13, 35), Color::from_rgb8(250, 250, 250)] {
            assert_eq!(shell_art::parse_hex(&shell_art::hex(color)), Some(color));
        }
    }
}
