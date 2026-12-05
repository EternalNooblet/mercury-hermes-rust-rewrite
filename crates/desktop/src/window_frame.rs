//! The main window's own frame on Linux, where it opens without the desktop's title bar
//! (`window_settings`): Minimize, Maximize and Close in its top right corner, and a grip along
//! each edge to resize by. The shell's header rows move the window, as they do on macOS.
use super::{Message, portal_shell::roles, ui::quiet_button};
use crate::appearance::text;
use iced::{Element, Fill, Font, Length, Padding, Subscription, Task, mouse,
    widget::{button, column, container, mouse_area, row, stack, tooltip, Space}, window};
use std::time::{Duration, Instant};

/// Whether the window draws its own frame in place of the desktop's.
pub(super) const INTEGRATED: bool = cfg!(target_os = "linux");
/// The controls' corner: centred over the portal's developer rail, on the row of the shell's
/// header, which is lower in the portal than in the classic shell.
const CONTROLS_RIGHT: f32 = 6.0;
const PORTAL_TOP: f32 = 18.0;
const CLASSIC_TOP: f32 = 7.0;
const CONTROL: f32 = 20.0;
/// Between a control and its label below it, so the pointer on the control leaves the label readable.
const LABEL_GAP: f32 = 16.0;
/// The room the classic shell's header leaves for the controls after its own.
pub(super) const CLASSIC_HEADER_END: f32 = if INTEGRATED { 60.0 } else { 0.0 };
/// How far a grip reaches in from the window's edge, and along it at a corner.
const GRIP: f32 = 5.0;
const CORNER: f32 = 14.0;
/// Two presses on a drag area this close together maximize the window, as on a title bar.
const DOUBLE_PRESS: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
pub(super) enum Action { Minimize, ToggleMaximize, Resize(window::Direction), Resized(window::Id), Maximized(bool) }

#[derive(Default)]
pub(super) struct State { maximized: bool, pressed: Option<Instant> }

pub(super) fn subscription() -> Subscription<Message> {
    window::resize_events().map(|(id, _)| Message::WindowFrame(Action::Resized(id)))
}

impl State {
    /// `main` is the app's window; the HUD and the overlays keep their own.
    pub(super) fn update(&mut self, main: Option<window::Id>, action: Action) -> Task<Message> {
        let Some(main) = main else { return Task::none() };
        match action {
            Action::Minimize => window::minimize(main, true),
            Action::ToggleMaximize => window::toggle_maximize(main),
            Action::Resize(direction) => window::drag_resize(main, direction),
            // The desktop can maximize the window too, so ask after every change of size.
            Action::Resized(id) if id == main => window::is_maximized(main).map(|maximized| Message::WindowFrame(Action::Maximized(maximized))),
            Action::Resized(_) => Task::none(),
            Action::Maximized(maximized) => { self.maximized = maximized; Task::none() }
        }
    }

    /// A press on one of the shell's drag areas at `now`. It moves the window; with the window's
    /// own frame, a second press soon after the first maximizes or restores it instead.
    pub(super) fn drag(&mut self, main: Option<window::Id>, now: Instant) -> Task<Message> {
        let before = self.pressed.replace(now);
        if INTEGRATED && before.is_some_and(|before| now.duration_since(before) <= DOUBLE_PRESS) {
            self.pressed = None;
            return self.update(main, Action::ToggleMaximize);
        }
        window::oldest().and_then(window::drag)
    }

    /// The frame, for the top of the window's layers: a dialog's scrim never covers it. `portal`
    /// is the shell the window shows.
    pub(super) fn layer<'a>(&self, dark: bool, portal: bool) -> Element<'a, Message> {
        let (glyph, label) = if self.maximized { ('\u{eabb}', "Restore") } else { ('\u{eab9}', "Maximize") };
        let controls = row![
            control('\u{eaba}', "Minimize", Message::WindowFrame(Action::Minimize), dark),
            control(glyph, label, Message::WindowFrame(Action::ToggleMaximize), dark),
            control('\u{eab8}', "Close", Message::Close, dark),
        ];
        let top = if portal { PORTAL_TOP } else { CLASSIC_TOP };
        let controls = container(controls).width(Fill).align_right(Fill).padding(Padding { top, right: CONTROLS_RIGHT, ..Default::default() });
        // A maximized window has no edge to pull, and its edges are where the pointer stops.
        if self.maximized { controls.into() } else { stack![grips(), controls].into() }
    }
}

fn control<'a>(glyph: char, label: &'a str, message: Message, dark: bool) -> Element<'a, Message> {
    let glyph = text(glyph.to_string()).font(Font::with_name("codicon")).size(12).color(roles::ink(dark, 0.4));
    let face = button(container(glyph).center_x(Fill).center_y(Fill)).width(CONTROL).height(CONTROL).padding(0).on_press(message).style(quiet_button);
    tooltip(face, text(label).size(11), tooltip::Position::Bottom).gap(LABEL_GAP).into()
}

/// The eight grips around the window's edge. The middle is empty, so the shell under it is used
/// as before.
fn grips<'a>() -> Element<'a, Message> {
    use window::Direction::{East, North, NorthEast, NorthWest, South, SouthEast, SouthWest, West};
    column![
        row![grip(NorthWest, CORNER.into(), GRIP.into()), grip(North, Fill, GRIP.into()), grip(NorthEast, CORNER.into(), GRIP.into())],
        row![grip(West, GRIP.into(), Fill), Space::new().width(Fill).height(Fill), grip(East, GRIP.into(), Fill)].height(Fill),
        row![grip(SouthWest, CORNER.into(), GRIP.into()), grip(South, Fill, GRIP.into()), grip(SouthEast, CORNER.into(), GRIP.into())],
    ].into()
}

fn grip<'a>(direction: window::Direction, width: Length, height: Length) -> Element<'a, Message> {
    use window::Direction::{East, North, NorthEast, NorthWest, South, SouthEast, SouthWest, West};
    let pointer = match direction {
        North | South => mouse::Interaction::ResizingVertically,
        East | West => mouse::Interaction::ResizingHorizontally,
        NorthEast | SouthWest => mouse::Interaction::ResizingDiagonallyUp,
        NorthWest | SouthEast => mouse::Interaction::ResizingDiagonallyDown,
    };
    mouse_area(Space::new().width(width).height(height)).interaction(pointer)
        .on_press(Message::WindowFrame(Action::Resize(direction))).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{Point, Size, futures::{FutureExt, StreamExt}};
    use iced_core::{Event, clipboard, renderer::Headless};
    use iced_runtime::{Action as Effect, UserInterface, user_interface};

    const WINDOW: Size = Size::new(1220.0, 800.0);

    /// What a press at `at` sends, and the pointer shown there.
    fn press(element: Element<'_, Message>, at: Point) -> (Vec<Message>, mouse::Interaction) {
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
        let mut ui = UserInterface::build(element, WINDOW, user_interface::Cache::new(), &mut renderer);
        let mut messages = Vec::new();
        let (state, _) = ui.update(
            &[Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))],
            mouse::Cursor::Available(at), &mut renderer, &mut clipboard::Null, &mut messages,
        );
        let user_interface::State::Updated { mouse_interaction, .. } = state else { panic!("the frame never goes out of date") };
        (messages, mouse_interaction)
    }

    /// The window effect a task starts with, if it starts with one.
    fn effect(task: Task<Message>) -> Option<window::Action> {
        let first = iced_runtime::task::into_stream(task)?.next().now_or_never()??;
        if let Effect::Window(effect) = first { Some(effect) } else { None }
    }

    #[test]
    fn the_controls_close_minimize_and_maximize_the_window() {
        let frame = State::default();
        // From the window's right edge: Close, Maximize, Minimize, then the shell.
        let sent = |from_right, y, portal| press(frame.layer(true, portal), Point::new(WINDOW.width - from_right, y)).0;
        for (y, portal) in [(20.0, true), (36.0, true), (9.0, false), (25.0, false)] {
            assert!(matches!(sent(16.0, y, portal).as_slice(), [Message::Close]));
            assert!(matches!(sent(36.0, y, portal).as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
            assert!(matches!(sent(56.0, y, portal).as_slice(), [Message::WindowFrame(Action::Minimize)]));
            assert!(sent(76.0, y, portal).is_empty(), "the shell under the frame keeps the rest of the window");
        }
        assert!(sent(16.0, 9.0, true).is_empty() && sent(16.0, 36.0, false).is_empty(), "each shell has the controls on its own header's row");
        assert!(matches!(sent(3.0, 28.0, true).as_slice(), [Message::WindowFrame(Action::Resize(_))]), "the edge beside Close still resizes");
    }

    #[test]
    fn a_controls_label_is_shown_below_the_pointer_and_inside_the_window() {
        let close = Point::new(WINDOW.width - 16.0, 28.0);
        let label = crate::interaction_tests::label_shown(State::default().layer(true, true), WINDOW, close);
        assert_eq!(label.y, PORTAL_TOP + CONTROL + LABEL_GAP);
        assert!(label.x < close.x && close.x < label.x + label.width && label.x + label.width <= WINDOW.width);
    }

    #[test]
    fn the_frame_lies_over_an_open_dialog_and_clear_of_the_developer_rail() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = crate::Hermes::new();
            assert!(app.onboarding.open, "a first launch opens on the welcome dialog");
            let closes = matches!(press(app.view(), Point::new(WINDOW.width - 16.0, 28.0)).0.as_slice(), [Message::Close]);
            assert_eq!(closes, INTEGRATED);
            // The developer rail's first pane, clear of the controls above it.
            let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
            let files = if INTEGRATED { Point::new(WINDOW.width - 36.0, 85.0) } else { Point::new(WINDOW.width - 23.0, 43.0) };
            assert!(matches!(press(app.view(), files).0.as_slice(), [Message::Navigate(crate::Screen::Files)]));
        });
    }

    #[test]
    fn every_edge_and_corner_resizes_the_window_in_its_direction() {
        use mouse::Interaction::{ResizingDiagonallyDown, ResizingDiagonallyUp, ResizingHorizontally, ResizingVertically};
        let frame = State::default();
        let (right, bottom) = (WINDOW.width - 2.0, WINDOW.height - 2.0);
        for (x, y, pointer, direction) in [
            (2.0, 2.0, ResizingDiagonallyDown, "NorthWest"), (600.0, 2.0, ResizingVertically, "North"), (right, 2.0, ResizingDiagonallyUp, "NorthEast"),
            (2.0, 400.0, ResizingHorizontally, "West"), (right, 400.0, ResizingHorizontally, "East"),
            (2.0, bottom, ResizingDiagonallyUp, "SouthWest"), (600.0, bottom, ResizingVertically, "South"), (right, bottom, ResizingDiagonallyDown, "SouthEast"),
        ] {
            let (sent, shown) = press(frame.layer(false, true), Point::new(x, y));
            let [Message::WindowFrame(Action::Resize(pulled))] = sent.as_slice() else { panic!("no grip at {x},{y}") };
            assert_eq!(format!("{pulled:?}"), direction);
            assert_eq!(shown, pointer, "{direction}");
            // Each grip names itself to the desktop.
            let dragged = effect(State::default().update(Some(window::Id::unique()), Action::Resize(*pulled)));
            assert!(matches!(dragged, Some(window::Action::DragResize(_, towards)) if format!("{towards:?}") == direction));
        }
        let (sent, shown) = press(frame.layer(false, true), Point::new(600.0, 400.0));
        assert!(sent.is_empty() && shown == mouse::Interaction::None, "the grips leave the middle of the window alone");
    }

    #[test]
    fn a_maximized_window_has_no_grips_and_offers_to_restore() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(effect(frame.update(Some(main), Action::Maximized(true))).is_none());
        let (sent, shown) = press(frame.layer(true, true), Point::new(2.0, 400.0));
        assert!(sent.is_empty() && shown == mouse::Interaction::None);
        assert!(matches!(press(frame.layer(true, true), Point::new(WINDOW.width - 36.0, 28.0)).0.as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
        let _ = frame.update(Some(main), Action::Maximized(false));
        assert!(!press(frame.layer(true, true), Point::new(2.0, 400.0)).0.is_empty(), "restored, it can be resized again");
    }

    #[test]
    fn the_controls_act_on_the_main_window() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(matches!(effect(frame.update(Some(main), Action::Minimize)), Some(window::Action::Minimize(id, true)) if id == main));
        assert!(matches!(effect(frame.update(Some(main), Action::ToggleMaximize)), Some(window::Action::ToggleMaximize(id)) if id == main));
        assert!(effect(frame.update(None, Action::Minimize)).is_none(), "nothing to act on before the window opens");
    }

    #[test]
    fn a_resize_of_the_main_window_asks_whether_it_is_now_maximized() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(effect(frame.update(Some(main), Action::Resized(window::Id::unique()))).is_none(), "another window's size is its own");
        let mut asked = iced_runtime::task::into_stream(frame.update(Some(main), Action::Resized(main))).unwrap();
        let Some(Some(Effect::Window(window::Action::GetMaximized(id, answer)))) = asked.next().now_or_never() else { panic!("the window is not asked") };
        assert_eq!(id, main);
        answer.send(true).unwrap();
        let answered = iced::futures::executor::block_on(asked.next());
        assert!(matches!(answered, Some(Effect::Output(Message::WindowFrame(Action::Maximized(true))))));
    }

    #[test]
    fn a_second_press_on_a_drag_area_maximizes_only_when_it_follows_the_first_closely() {
        let main = Some(window::Id::unique());
        let moves = |task| matches!(effect(task), Some(window::Action::GetOldest(_)));
        let maximizes = |task| matches!(effect(task), Some(window::Action::ToggleMaximize(_)));
        let start = Instant::now();
        let mut frame = State::default();
        assert!(moves(frame.drag(main, start)), "one press moves the window");
        let second = frame.drag(main, start + Duration::from_millis(300));
        if INTEGRATED { assert!(maximizes(second)); } else { assert!(moves(second), "the desktop's own title bar maximizes"); }
        assert!(moves(frame.drag(main, start + Duration::from_millis(350))), "a third press starts over");
        assert!(moves(frame.drag(main, start + Duration::from_millis(900))), "two slow presses are two moves");
    }
}
