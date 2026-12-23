// SPDX-License-Identifier: GPL-3.0-only

//! An invisible layer over the video that understands fingers: tap, double tap at the sides, and swipes.

use std::time::{Duration, Instant};

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Event, Length, Point, Rectangle, Size,
        core::{
            Clipboard, Layout, Shell, Widget, layout, mouse, renderer, touch,
            widget::{Tree, tree},
        },
        window,
    },
};

/// Movement below this is a tap
const SLOP: f32 = 12.0;
/// Another tap at the same side within this time skips
const DOUBLE: Duration = Duration::from_millis(280);
/// A finger that rests longer does not tap
const LONG: Duration = Duration::from_millis(500);
/// Swipes from the edges belong to the compositor
const EDGE: f32 = 28.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// A finger was put down
    Down,
    Tap,
    /// Tapped twice or more at one side. Sent again for each further tap.
    Skip(Side),
    /// Moved up (positive) or down since the start, as a part of the height
    Vertical(Side, f32),
    /// Moved to the right (positive) or left since the start, as a part of the width
    Horizontal(f32),
    /// The swipe is over
    End,
    /// The swipe was taken away, for example by a gesture of the compositor
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Default)]
struct State {
    finger: Option<(touch::Finger, Point, Instant)>,
    axis: Option<Axis>,
    /// A tap at a side that may become a double tap, and when it happened
    waiting: Option<(Side, Instant)>,
    /// The last tap that skipped
    skipped: Option<(Side, Instant)>,
}

/// The outer thirds are the sides
fn side(x: f32, width: f32) -> Option<Side> {
    if x < width / 3.0 {
        Some(Side::Left)
    } else if x > width * 2.0 / 3.0 {
        Some(Side::Right)
    } else {
        None
    }
}

impl State {
    fn down(&mut self, id: touch::Finger, at: Point, now: Instant, size: Size) -> Option<Gesture> {
        let inside = |x: f32, length: f32| (EDGE..=length - EDGE).contains(&x);
        if self.finger.is_some() || !inside(at.x, size.width) || !inside(at.y, size.height) {
            return None;
        }
        self.finger = Some((id, at, now));
        self.axis = None;
        Some(Gesture::Down)
    }

    fn moved(&mut self, id: touch::Finger, at: Point, size: Size) -> Option<Gesture> {
        let (finger, start, _) = self.finger?;
        if finger != id {
            return None;
        }
        let (x, y) = (at.x - start.x, start.y - at.y);
        if self.axis.is_none() {
            if x.abs().max(y.abs()) < SLOP {
                return None;
            }
            self.axis = Some(if x.abs() > y.abs() {
                Axis::Horizontal
            } else {
                Axis::Vertical
            });
        }
        Some(match self.axis? {
            Axis::Horizontal => Gesture::Horizontal(x / size.width),
            Axis::Vertical => Gesture::Vertical(
                if start.x < size.width / 2.0 {
                    Side::Left
                } else {
                    Side::Right
                },
                y / size.height,
            ),
        })
    }

    fn up(&mut self, id: touch::Finger, now: Instant, size: Size) -> Option<Gesture> {
        let (finger, start, since) = self.finger?;
        if finger != id {
            return None;
        }
        self.finger = None;
        if self.axis.take().is_some() {
            return Some(Gesture::End);
        }
        if now - since > LONG {
            return None;
        }
        let Some(side) = side(start.x, size.width) else {
            self.waiting = None;
            self.skipped = None;
            return Some(Gesture::Tap);
        };
        let recent = |x: Option<(Side, Instant)>, time| {
            x.is_some_and(|(before, at)| before == side && now - at < time)
        };
        if recent(self.waiting, DOUBLE) || recent(self.skipped, DOUBLE * 2) {
            self.waiting = None;
            self.skipped = Some((side, now));
            return Some(Gesture::Skip(side));
        }
        self.waiting = Some((side, now));
        None
    }

    /// A tap that did not become a double tap
    fn expired(&mut self, now: Instant) -> Option<Gesture> {
        let (_, at) = self.waiting?;
        if now < at + DOUBLE {
            return None;
        }
        self.waiting = None;
        Some(Gesture::Tap)
    }
}

pub struct GestureArea<'a, Message> {
    on_gesture: Box<dyn Fn(Gesture) -> Message + 'a>,
}

pub fn gesture_area<'a, Message>(
    on_gesture: impl Fn(Gesture) -> Message + 'a,
) -> GestureArea<'a, Message> {
    GestureArea {
        on_gesture: Box::new(on_gesture),
    }
}

impl<Message> Widget<Message, Theme, Renderer> for GestureArea<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let size = bounds.size();
        let local = |x: Point| Point::new(x.x - bounds.x, x.y - bounds.y);
        let now = Instant::now();
        let gesture = match *event {
            Event::Touch(touch::Event::FingerPressed { id, position }) => {
                if shell.is_event_captured() || !bounds.contains(position) {
                    return;
                }
                state.down(id, local(position), now, size)
            }
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                state.moved(id, local(position), size)
            }
            Event::Touch(touch::Event::FingerLifted { id, .. }) => state.up(id, now, size),
            Event::Touch(touch::Event::FingerLost { id, .. }) => {
                if state.finger.is_none_or(|x| x.0 != id) {
                    return;
                }
                state.finger = None;
                state.axis.take().map(|_| Gesture::Cancel)
            }
            // A mouse at the tablet
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if shell.is_event_captured() || !cursor.is_over(bounds) {
                    return;
                }
                Some(Gesture::Tap)
            }
            Event::Window(window::Event::RedrawRequested(_)) => state.expired(now),
            _ => return,
        };
        if let Some((_, at)) = state.waiting {
            shell.request_redraw_at(window::RedrawRequest::At(at + DOUBLE));
        }
        if let Some(gesture) = gesture {
            shell.publish((self.on_gesture)(gesture));
        }
        if matches!(event, Event::Touch(_)) && (state.finger.is_some() || gesture.is_some()) {
            shell.capture_event();
        }
    }

    fn draw(
        &self,
        _tree: &Tree,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }
}

impl<'a, Message: 'a> From<GestureArea<'a, Message>> for Element<'a, Message> {
    fn from(area: GestureArea<'a, Message>) -> Self {
        Element::new(area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size::new(1280.0, 800.0);
    const ID: touch::Finger = touch::Finger(0);

    fn tap(state: &mut State, x: f32, at: Instant) -> Option<Gesture> {
        state.down(ID, Point::new(x, 400.0), at, SIZE);
        state.up(ID, at + Duration::from_millis(50), SIZE)
    }

    #[test]
    fn single_taps() {
        let mut state = State::default();
        let now = Instant::now();
        // The middle answers at once, the sides wait for a second tap
        assert_eq!(tap(&mut state, 640.0, now), Some(Gesture::Tap));
        assert_eq!(tap(&mut state, 100.0, now), None);
        assert_eq!(state.expired(now + Duration::from_millis(100)), None);
        assert_eq!(
            state.expired(now + Duration::from_millis(400)),
            Some(Gesture::Tap)
        );
        assert_eq!(state.expired(now + Duration::from_secs(1)), None);
    }

    #[test]
    fn double_taps_skip_again_and_again() {
        let mut state = State::default();
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(tap(&mut state, 1200.0, at(0)), None);
        for ms in [150, 400, 800] {
            assert_eq!(
                tap(&mut state, 1200.0, at(ms)),
                Some(Gesture::Skip(Side::Right))
            );
        }
        // The other side starts anew
        assert_eq!(tap(&mut state, 100.0, at(900)), None);
    }

    #[test]
    fn swipes() {
        let mut state = State::default();
        let now = Instant::now();
        state.down(ID, Point::new(200.0, 600.0), now, SIZE);
        assert_eq!(state.moved(ID, Point::new(203.0, 595.0), SIZE), None);
        assert_eq!(
            state.moved(ID, Point::new(210.0, 400.0), SIZE),
            Some(Gesture::Vertical(Side::Left, 0.25))
        );
        // It stays vertical
        assert_eq!(
            state.moved(ID, Point::new(900.0, 400.0), SIZE),
            Some(Gesture::Vertical(Side::Left, 0.25))
        );
        assert_eq!(state.up(ID, now, SIZE), Some(Gesture::End));
        state.down(ID, Point::new(640.0, 400.0), now, SIZE);
        assert_eq!(
            state.moved(ID, Point::new(320.0, 410.0), SIZE),
            Some(Gesture::Horizontal(-0.25))
        );
        // The edges are for the compositor
        state.finger = None;
        assert_eq!(state.down(ID, Point::new(640.0, 795.0), now, SIZE), None);
    }
}
