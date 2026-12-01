//! What the right button does besides being a right button (Windows and macOS,
//! everything off by default): a double click, or a left or middle click while it
//! is held, types a configured key.
//!
//! A right press would open or arm a context menu, so while anything here is on
//! the hook swallows every right button event and this module decides what to
//! give back. With a double-click key, a second click within WINDOW types it and
//! a single click or a long press is replayed. With a chord key (left or middle
//! click while the right button is down), a still press is held back for as long
//! as it lasts. A drag is always handed over at once. The order is fixed: right
//! first, then the other button, so ordinary left and middle clicks are never
//! delayed. Everything sent goes through one worker thread, so it keeps its
//! order.

// Only the Windows hook and the macOS mouse tap feed this.
#![cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]

use std::time::{Duration, Instant};

/// How long a click waits for a second one, and how long a button may be held
/// before it counts as a long press. Every context menu is this much later, so
/// it is shorter than the system double-click time (500 ms by default).
const WINDOW: Duration = Duration::from_millis(300);
/// Pointer travel that makes a press a drag: physical pixels on Windows,
/// points on macOS.
const SLOP: f64 = 8.0;
/// Travel that ends a chord. It is wider than SLOP, because clicking while the
/// right button is down moves the mouse a little; ending it at all means a lost
/// right release cannot keep catching later clicks.
const CHORD_SLOP: f64 = 40.0;
/// How long a replayed event has to show up in the hook.
const REPLAY_TIMEOUT: Duration = Duration::from_millis(500);

/// What a mouse gesture types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypedKey {
  Tab,
  Enter,
  ShiftEnter,
  /// Empty the text field with the focus: select all, then Backspace.
  Clear,
}

impl TypedKey {
  /// The saved setting; `None` is off.
  fn from_setting(value: &str) -> Option<Self> {
    match crate::settings::normalize_right_click_key(value) {
      crate::settings::RIGHT_CLICK_TAB => Some(Self::Tab),
      crate::settings::RIGHT_CLICK_ENTER => Some(Self::Enter),
      crate::settings::RIGHT_CLICK_SHIFT_ENTER => Some(Self::ShiftEnter),
      crate::settings::RIGHT_CLICK_CLEAR => Some(Self::Clear),
      _ => None,
    }
  }
}

/// The configured keys.
#[derive(Debug, Clone, Copy, Default)]
struct Keys {
  double: Option<TypedKey>,
  /// Left click while the right button is held.
  left: Option<TypedKey>,
  /// Middle click while the right button is held.
  middle: Option<TypedKey>,
}

impl Keys {
  const NONE: Self = Self { double: None, left: None, middle: None };

  fn is_off(&self) -> bool {
    self.double.is_none() && !self.has_chord()
  }

  fn has_chord(&self) -> bool {
    self.left.is_some() || self.middle.is_some()
  }
}

/// A button that makes a chord with the held right button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
  Left,
  Middle,
}

/// What to send to the system: the right button, or a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Out {
  Press,
  Release,
  Type(TypedKey),
}

type Point = (f64, f64);

#[derive(Debug, Clone, Copy, Default)]
enum State {
  #[default]
  Idle,
  /// The first press is held back.
  FirstDown { at: Instant, anchor: Option<Point> },
  /// The first click is held back, waiting for a second press.
  Waiting { released_at: Instant, anchor: Option<Point> },
  /// A second press arrived in time; its release makes the pair.
  SecondDown { at: Instant, anchor: Option<Point> },
  /// A chord was typed: the right button is spent, and more chords may follow.
  Chorded { anchor: Option<Point> },
  /// A drag or long press: the system has the press, the release is owed.
  Passing,
}

#[derive(Debug)]
struct Gesture {
  keys: Keys,
  state: State,
  /// A right press was swallowed and the physical button is still down.
  held: bool,
  /// Left and middle presses swallowed whose release has not come yet.
  side_held: [bool; 2],
  /// What a passing side button made this give back; see `take_handover`.
  handover: Vec<Out>,
}

impl Gesture {
  const fn new(keys: Keys) -> Self {
    Self { keys, state: State::Idle, held: false, side_held: [false; 2], handover: Vec::new() }
  }

  /// The right button went down. `None` leaves the event to the system.
  fn press(&mut self, now: Instant, point: Option<Point>) -> Option<Vec<Out>> {
    // The timer may not have run yet.
    let mut out = self.tick(now);
    if self.keys.is_off() && out.is_empty() {
      self.state = State::Idle;
      self.held = false;
      return None;
    }
    self.state = match self.state {
      State::Waiting { anchor, .. } => State::SecondDown { at: now, anchor },
      state => {
        // A press while the system still has the last one: its release was lost.
        if matches!(state, State::Passing) {
          out.push(Out::Release);
        }
        State::FirstDown { at: now, anchor: point }
      }
    };
    self.held = true;
    Some(out)
  }

  /// The right button came up. Swallowed (`Some`) exactly when its press was, so
  /// no program sees half a click.
  fn release(&mut self, now: Instant) -> Option<Vec<Out>> {
    if !std::mem::take(&mut self.held) {
      return None;
    }
    let (state, out) = match self.state {
      State::FirstDown { at, anchor } => {
        if self.keys.double.is_some() && now.saturating_duration_since(at) < WINDOW {
          (State::Waiting { released_at: now, anchor }, vec![])
        } else {
          (State::Idle, vec![Out::Press, Out::Release])
        }
      }
      State::SecondDown { .. } => match self.keys.double {
        Some(key) => (State::Idle, vec![Out::Type(key)]),
        // Turned off between the two clicks.
        None => (State::Idle, vec![Out::Press, Out::Release, Out::Press, Out::Release]),
      },
      State::Passing => (State::Idle, vec![Out::Release]),
      State::Chorded { .. } => (State::Idle, vec![]),
      state => (state, vec![]),
    };
    self.state = state;
    Some(out)
  }

  /// The left or middle button went down. `Some` swallows it: the right button
  /// is held back and this button has a chord key. Otherwise it passes, and a
  /// held-back right press is handed over first.
  fn side_press(&mut self, side: Side) -> Option<Vec<Out>> {
    self.side_held[side as usize] = false;
    let anchor = match self.state {
      State::FirstDown { anchor, .. } | State::SecondDown { anchor, .. } | State::Chorded { anchor } => anchor,
      State::Idle | State::Waiting { .. } | State::Passing => return None,
    };
    let key = match side {
      Side::Left => self.keys.left,
      Side::Middle => self.keys.middle,
    };
    let Some(key) = key else {
      self.handover = self.give_back();
      return None;
    };
    self.state = State::Chorded { anchor };
    self.side_held[side as usize] = true;
    Some(vec![Out::Type(key)])
  }

  /// Whether the left or middle release is swallowed: its press was.
  fn side_release(&mut self, side: Side) -> bool {
    std::mem::take(&mut self.side_held[side as usize])
  }

  fn take_handover(&mut self) -> Vec<Out> {
    std::mem::take(&mut self.handover)
  }

  /// The pointer moved. Travel past SLOP ends the wait: the held-back events go
  /// out before the pointer gets far from where they happened.
  fn moved(&mut self, to: Point) -> Vec<Out> {
    let (anchor, slop, chorded) = match &mut self.state {
      State::FirstDown { anchor, .. } | State::Waiting { anchor, .. } | State::SecondDown { anchor, .. } => {
        (anchor, SLOP, false)
      }
      State::Chorded { anchor } => (anchor, CHORD_SLOP, true),
      State::Idle | State::Passing => return vec![],
    };
    let from = *anchor.get_or_insert(to);
    if (to.0 - from.0).hypot(to.1 - from.1) <= slop {
      vec![]
    } else if chorded {
      self.state = State::Idle;
      vec![]
    } else {
      self.give_back()
    }
  }

  fn deadline(&self) -> Option<Instant> {
    match self.state {
      // A chord may follow however long the button is held.
      State::FirstDown { .. } if self.keys.has_chord() => None,
      State::FirstDown { at, .. } | State::SecondDown { at, .. } => Some(at + WINDOW),
      State::Waiting { released_at, .. } => Some(released_at + WINDOW),
      State::Idle | State::Chorded { .. } | State::Passing => None,
    }
  }

  fn tick(&mut self, now: Instant) -> Vec<Out> {
    if !self.deadline().is_some_and(|deadline| now >= deadline) {
      return vec![];
    }
    match self.state {
      // The second press is held, so the pair is off, but it may still chord.
      State::SecondDown { at, anchor } if self.keys.has_chord() => {
        self.state = State::FirstDown { at, anchor };
        vec![Out::Press, Out::Release]
      }
      _ => self.give_back(),
    }
  }

  /// Nothing of ours after all: replay what was held back.
  fn give_back(&mut self) -> Vec<Out> {
    let (state, out) = match self.state {
      State::FirstDown { .. } => (State::Passing, vec![Out::Press]),
      State::Waiting { .. } => (State::Idle, vec![Out::Press, Out::Release]),
      State::SecondDown { .. } => (State::Passing, vec![Out::Press, Out::Release, Out::Press]),
      state => (state, vec![]),
    };
    self.state = state;
    out
  }
}

/// Windows only (macOS marks its own events): how many replayed events of one
/// kind the hook still has to let through. The
/// count expires, so a replay that never arrives cannot let a real click through
/// later on.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
struct Expected {
  count: u32,
  until: Option<Instant>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Expected {
  const fn new() -> Self {
    Self { count: 0, until: None }
  }

  fn add(&mut self, now: Instant) {
    self.count += 1;
    self.until = Some(now + REPLAY_TIMEOUT);
  }

  fn take(&mut self, now: Instant) -> bool {
    if self.until.is_none_or(|until| now > until) {
      self.count = 0;
    }
    if self.count == 0 {
      return false;
    }
    self.count -= 1;
    true
  }
}

/// The live gesture, shared by the Windows hook and the macOS mouse tap.
#[cfg(any(windows, target_os = "macos"))]
mod worker {
  use super::*;
  use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
  use std::sync::{Mutex, OnceLock};
  use std::thread;

  pub(super) static GESTURE: Mutex<Gesture> = Mutex::new(Gesture::new(Keys::NONE));
  static OUTPUT: OnceLock<Sender<Vec<Out>>> = OnceLock::new();

  // The calls below come from inside the hook or tap. They only decide and queue,
  // so the hook never waits. What to send is queued while the gesture is still
  // locked, which keeps it in the order it was decided.

  /// The right button went down; true means swallow it.
  pub(crate) fn on_press(point: Option<Point>) -> bool {
    let mut gesture = GESTURE.lock().unwrap();
    gesture.press(Instant::now(), point).map(send).is_some()
  }

  /// The right button came up; true means swallow it.
  pub(crate) fn on_release() -> bool {
    let mut gesture = GESTURE.lock().unwrap();
    gesture.release(Instant::now()).map(send).is_some()
  }

  /// The left or middle button went down; true means it made a chord.
  pub(crate) fn on_side_press(side: Side) -> bool {
    let mut gesture = GESTURE.lock().unwrap();
    match gesture.side_press(side) {
      Some(out) => {
        send(out);
        true
      }
      None => {
        let handover = gesture.take_handover();
        if !handover.is_empty() {
          send(handover);
        }
        false
      }
    }
  }

  pub(crate) fn on_side_release(side: Side) -> bool {
    GESTURE.lock().unwrap().side_release(side)
  }

  pub(crate) fn on_move(to: Point) {
    let mut gesture = GESTURE.lock().unwrap();
    let out = gesture.moved(to);
    if !out.is_empty() {
      send(out);
    }
  }

  fn send(out: Vec<Out>) {
    let _ = OUTPUT.get_or_init(spawn_worker).send(out);
  }

  fn spawn_worker() -> Sender<Vec<Out>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
      .name("right-click-gestures".into())
      .spawn(move || run_worker(rx))
      .expect("failed to spawn right-click gesture thread");
    tx
  }

  /// Sends what the gesture decided and runs its timer. The gesture is never
  /// locked while sending: a sent event comes back through the hook.
  fn run_worker(rx: Receiver<Vec<Out>>) {
    loop {
      let deadline = GESTURE.lock().unwrap().deadline();
      let message = match deadline {
        Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
      };
      match message {
        Ok(out) => out.into_iter().for_each(emit),
        // Queue behind anything the hook decided meanwhile.
        Err(RecvTimeoutError::Timeout) => {
          let mut gesture = GESTURE.lock().unwrap();
          let out = gesture.tick(Instant::now());
          send(out);
        }
        Err(RecvTimeoutError::Disconnected) => return,
      }
    }
  }

  fn emit(out: Out) {
    // Select-all and Backspace outside a text field could act on files or
    // messages, so clearing is skipped when the focus clearly takes no text.
    if out == Out::Type(TypedKey::Clear) && !crate::platform::focus_takes_text() {
      log::info!("right_click: nothing to clear, the focus takes no text");
      return;
    }
    #[cfg(windows)]
    super::hook::emit(out);
    #[cfg(target_os = "macos")]
    emit_mac(out);
  }

  #[cfg(target_os = "macos")]
  fn emit_mac(out: Out) {
    use crate::mac_mouse::{post_key, post_right_button, FLAG_COMMAND, FLAG_SHIFT, KEYCODE_A, KEYCODE_BACKSPACE};
    use crate::mac_mouse::{KEYCODE_RETURN, KEYCODE_TAB};
    let sent = match out {
      Out::Press => post_right_button(true),
      Out::Release => post_right_button(false),
      Out::Type(TypedKey::Tab) => post_key(KEYCODE_TAB, 0),
      Out::Type(TypedKey::Enter) => post_key(KEYCODE_RETURN, 0),
      Out::Type(TypedKey::ShiftEnter) => post_key(KEYCODE_RETURN, FLAG_SHIFT),
      Out::Type(TypedKey::Clear) => {
        let selected = post_key(KEYCODE_A, FLAG_COMMAND);
        thread::sleep(SELECT_ALL_SETTLE);
        selected && post_key(KEYCODE_BACKSPACE, 0)
      }
    };
    if !sent {
      log::warn!("right_click: could not send {out:?}");
    }
  }
}

/// Between select-all and Backspace, for editors that apply a selection late.
#[cfg(any(windows, target_os = "macos"))]
const SELECT_ALL_SETTLE: Duration = Duration::from_millis(30);

#[cfg(any(windows, target_os = "macos"))]
pub(crate) use worker::{on_press, on_release, on_side_press, on_side_release};
#[cfg(target_os = "macos")]
pub(crate) use worker::on_move;

/// What only Windows needs: rdev events carry no mark and button events no
/// position.
#[cfg(windows)]
mod hook {
  use super::*;
  use std::sync::Mutex;

  /// Last pointer position the hook saw.
  static POINTER: Mutex<Option<Point>> = Mutex::new(None);
  static REPLAYED_PRESS: Mutex<Expected> = Mutex::new(Expected::new());
  static REPLAYED_RELEASE: Mutex<Expected> = Mutex::new(Expected::new());

  /// The hook saw the pointer move.
  pub(crate) fn pointer_moved(to: Point) {
    *POINTER.lock().unwrap() = Some(to);
    worker::on_move(to);
  }

  pub(crate) fn pointer() -> Option<Point> {
    *POINTER.lock().unwrap()
  }

  /// Whether this right button event is one we sent, which the hook passes on.
  pub(crate) fn is_replay(press: bool) -> bool {
    let expected = if press { &REPLAYED_PRESS } else { &REPLAYED_RELEASE };
    expected.lock().unwrap().take(Instant::now())
  }

  pub(super) fn emit(out: Out) {
    use rdev::{Button, EventType, Key};
    let tap = |key| [EventType::KeyPress(key), EventType::KeyRelease(key)];
    let with = |modifier, key| {
      [EventType::KeyPress(modifier), EventType::KeyPress(key), EventType::KeyRelease(key), EventType::KeyRelease(modifier)]
    };
    let send = |events: &[EventType]| {
      for event in events {
        if rdev::simulate(event).is_err() {
          log::warn!("right_click: could not send {out:?}");
        }
      }
    };
    match out {
      Out::Press => {
        REPLAYED_PRESS.lock().unwrap().add(Instant::now());
        send(&[EventType::ButtonPress(Button::Right)]);
      }
      Out::Release => {
        REPLAYED_RELEASE.lock().unwrap().add(Instant::now());
        send(&[EventType::ButtonRelease(Button::Right)]);
      }
      Out::Type(TypedKey::Tab) => send(&tap(Key::Tab)),
      Out::Type(TypedKey::Enter) => send(&tap(Key::Return)),
      Out::Type(TypedKey::ShiftEnter) => send(&with(Key::ShiftLeft, Key::Return)),
      // Backspace, never Delete: Delete would remove selected files.
      Out::Type(TypedKey::Clear) => {
        send(&with(Key::ControlLeft, Key::KeyA));
        std::thread::sleep(SELECT_ALL_SETTLE);
        send(&tap(Key::Backspace));
      }
    }
  }
}

#[cfg(windows)]
pub(crate) use hook::{is_replay, pointer, pointer_moved};

/// Choose the keys, each a setting value with "" for off: a double right-click,
/// and a left or middle click while the right button is held. Does nothing on
/// Linux.
pub fn set_keys(double: &str, left: &str, middle: &str) {
  let keys = Keys {
    double: TypedKey::from_setting(double),
    left: TypedKey::from_setting(left),
    middle: TypedKey::from_setting(middle),
  };
  #[cfg(any(windows, target_os = "macos"))]
  {
    worker::GESTURE.lock().unwrap().keys = keys;
  }
  #[cfg(not(any(windows, target_os = "macos")))]
  let _ = keys;
}

#[cfg(test)]
mod tests {
  use super::*;

  const AT: Option<(f64, f64)> = Some((100.0, 100.0));

  fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
  }

  fn double_only() -> Gesture {
    Gesture::new(Keys { double: Some(TypedKey::Tab), ..Keys::default() })
  }

  /// Both chords, no double click.
  fn chords() -> Gesture {
    Gesture::new(Keys { left: Some(TypedKey::Enter), middle: Some(TypedKey::Clear), ..Keys::default() })
  }

  fn everything() -> Gesture {
    Gesture::new(Keys {
      double: Some(TypedKey::Tab),
      left: Some(TypedKey::Enter),
      middle: Some(TypedKey::ShiftEnter),
    })
  }

  fn none() -> Option<Vec<Out>> {
    Some(vec![])
  }

  const CLICK: [Out; 2] = [Out::Press, Out::Release];

  #[test]
  fn the_setting_names_the_key_to_type() {
    assert_eq!(TypedKey::from_setting("tab"), Some(TypedKey::Tab));
    assert_eq!(TypedKey::from_setting("enter"), Some(TypedKey::Enter));
    assert_eq!(TypedKey::from_setting("shift_enter"), Some(TypedKey::ShiftEnter));
    assert_eq!(TypedKey::from_setting("clear"), Some(TypedKey::Clear));
    assert_eq!(TypedKey::from_setting(""), None);
  }

  #[test]
  fn with_nothing_chosen_the_buttons_are_left_alone() {
    let t0 = Instant::now();
    let mut gesture = Gesture::new(Keys::default());
    assert_eq!(gesture.press(t0, AT), None);
    assert_eq!(gesture.side_press(Side::Left), None);
    assert_eq!(gesture.release(t0 + ms(50)), None);
  }

  #[test]
  fn a_single_click_is_given_back_once_no_second_click_follows() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    assert_eq!(gesture.press(t0, AT), none());
    assert_eq!(gesture.release(t0 + ms(80)), none());
    assert_eq!(gesture.deadline(), Some(t0 + ms(80) + WINDOW));
    assert_eq!(gesture.tick(t0 + ms(80) + WINDOW - ms(1)), vec![]);
    assert_eq!(gesture.tick(t0 + ms(80) + WINDOW), CLICK);
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn a_double_click_types_one_key_and_gives_no_click_back() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(80));
    assert_eq!(gesture.press(t0 + ms(200), AT), none());
    assert_eq!(gesture.release(t0 + ms(260)), Some(vec![Out::Type(TypedKey::Tab)]));
    assert_eq!(gesture.deadline(), None);
    assert_eq!(gesture.tick(t0 + ms(5000)), vec![]);
  }

  #[test]
  fn a_third_click_starts_over() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(50));
    gesture.press(t0 + ms(150), AT);
    gesture.release(t0 + ms(200));
    assert_eq!(gesture.press(t0 + ms(300), AT), none());
    assert_eq!(gesture.release(t0 + ms(350)), none());
    assert_eq!(gesture.tick(t0 + ms(350) + WINDOW), CLICK);
  }

  #[test]
  fn a_late_second_click_does_not_pair_even_before_the_timer_ran() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(50));
    assert_eq!(gesture.press(t0 + ms(50) + WINDOW, AT), Some(CLICK.to_vec()));
  }

  #[test]
  fn holding_the_button_hands_the_press_over_then_the_release() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    assert_eq!(gesture.tick(t0 + WINDOW), vec![Out::Press]);
    assert_eq!(gesture.deadline(), None);
    assert_eq!(gesture.release(t0 + ms(900)), Some(vec![Out::Release]));
  }

  #[test]
  fn dragging_hands_the_press_over_at_once() {
    for mut gesture in [double_only(), chords(), everything()] {
      let t0 = Instant::now();
      gesture.press(t0, AT);
      assert_eq!(gesture.moved((104.0, 103.0)), vec![], "hand jitter is not a drag");
      assert_eq!(gesture.moved((100.0 + SLOP + 1.0, 100.0)), vec![Out::Press]);
      assert_eq!(gesture.moved((300.0, 300.0)), vec![]);
      // The drag is the system's: the other buttons are no longer ours.
      assert_eq!(gesture.side_press(Side::Left), None);
      assert_eq!(gesture.release(t0 + ms(100)), Some(vec![Out::Release]));
    }
  }

  #[test]
  fn moving_away_after_a_click_gives_it_back_at_once() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(60));
    assert_eq!(gesture.moved((100.0, 140.0)), CLICK);
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn a_second_press_that_is_held_or_dragged_is_a_click_then_a_drag() {
    let t0 = Instant::now();
    let mut held = double_only();
    held.press(t0, AT);
    held.release(t0 + ms(60));
    held.press(t0 + ms(150), AT);
    assert_eq!(held.tick(t0 + ms(150) + WINDOW), vec![Out::Press, Out::Release, Out::Press]);
    assert_eq!(held.release(t0 + ms(900)), Some(vec![Out::Release]));

    let mut dragged = double_only();
    dragged.press(t0, AT);
    dragged.release(t0 + ms(60));
    dragged.press(t0 + ms(150), AT);
    assert_eq!(dragged.moved((160.0, 100.0)), vec![Out::Press, Out::Release, Out::Press]);
    assert_eq!(dragged.release(t0 + ms(400)), Some(vec![Out::Release]));
  }

  #[test]
  fn clicking_another_button_while_the_right_one_is_held_types_its_key() {
    for (side, key) in [(Side::Left, TypedKey::Enter), (Side::Middle, TypedKey::Clear)] {
      let t0 = Instant::now();
      let mut gesture = chords();
      assert_eq!(gesture.press(t0, AT), none());
      assert_eq!(gesture.side_press(side), Some(vec![Out::Type(key)]));
      assert!(gesture.side_release(side), "its release is swallowed too");
      assert_eq!(gesture.release(t0 + ms(900)), none(), "no right click follows");
      assert_eq!(gesture.deadline(), None);
    }
  }

  #[test]
  fn the_chord_repeats_while_the_right_button_stays_down() {
    let t0 = Instant::now();
    let mut gesture = chords();
    gesture.press(t0, AT);
    for _ in 0..3 {
      assert_eq!(gesture.side_press(Side::Left), Some(vec![Out::Type(TypedKey::Enter)]));
      assert!(gesture.side_release(Side::Left));
    }
    assert_eq!(gesture.release(t0 + ms(2000)), none());
    assert_eq!(gesture.side_press(Side::Left), None, "an ordinary click again");
    assert!(!gesture.side_release(Side::Left));
  }

  #[test]
  fn the_right_button_is_held_back_as_long_as_the_pointer_is_still() {
    for mut gesture in [chords(), everything()] {
      let t0 = Instant::now();
      gesture.press(t0, AT);
      assert_eq!(gesture.deadline(), None);
      assert_eq!(gesture.tick(t0 + ms(5000)), vec![]);
      assert!(gesture.side_press(Side::Left).is_some());
    }
  }

  #[test]
  fn without_a_double_click_key_a_right_click_is_not_delayed() {
    let t0 = Instant::now();
    let mut gesture = chords();
    gesture.press(t0, AT);
    assert_eq!(gesture.release(t0 + ms(80)), Some(CLICK.to_vec()));
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn with_everything_on_a_slow_click_is_given_back_on_release() {
    let t0 = Instant::now();
    let mut gesture = everything();
    gesture.press(t0, AT);
    assert_eq!(gesture.release(t0 + WINDOW + ms(500)), Some(CLICK.to_vec()));
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn with_everything_on_the_double_click_still_works() {
    let t0 = Instant::now();
    let mut gesture = everything();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(80));
    gesture.press(t0 + ms(200), AT);
    assert_eq!(gesture.release(t0 + ms(260)), Some(vec![Out::Type(TypedKey::Tab)]));
  }

  #[test]
  fn a_held_second_press_gives_the_first_click_back_and_can_still_chord() {
    let t0 = Instant::now();
    let mut gesture = everything();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(60));
    gesture.press(t0 + ms(150), AT);
    assert_eq!(gesture.tick(t0 + ms(150) + WINDOW), CLICK);
    assert_eq!(gesture.side_press(Side::Middle), Some(vec![Out::Type(TypedKey::ShiftEnter)]));
    assert_eq!(gesture.release(t0 + ms(2000)), none());
  }

  #[test]
  fn a_chord_right_after_a_click_types_only_the_chord_key() {
    let t0 = Instant::now();
    let mut gesture = everything();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(60));
    gesture.press(t0 + ms(150), AT);
    assert_eq!(gesture.side_press(Side::Left), Some(vec![Out::Type(TypedKey::Enter)]));
    assert_eq!(gesture.release(t0 + ms(250)), none());
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn a_button_without_a_key_hands_the_right_press_over_and_passes() {
    let t0 = Instant::now();
    let mut gesture = Gesture::new(Keys { middle: Some(TypedKey::Tab), ..Keys::default() });
    gesture.press(t0, AT);
    assert_eq!(gesture.side_press(Side::Left), None);
    assert_eq!(gesture.take_handover(), vec![Out::Press]);
    assert_eq!(gesture.release(t0 + ms(300)), Some(vec![Out::Release]));
  }

  #[test]
  fn moving_after_a_chord_ends_it_so_a_lost_release_cannot_catch_later_clicks() {
    let t0 = Instant::now();
    let mut gesture = chords();
    gesture.press(t0, AT);
    gesture.side_press(Side::Left);
    gesture.side_release(Side::Left);
    assert_eq!(gesture.moved((400.0, 100.0)), vec![], "no drag is handed over after a chord");
    assert_eq!(gesture.side_press(Side::Left), None);
    assert_eq!(gesture.release(t0 + ms(900)), none());
  }

  #[test]
  fn a_side_button_released_after_the_right_one_stays_swallowed() {
    let t0 = Instant::now();
    let mut gesture = chords();
    gesture.press(t0, AT);
    gesture.side_press(Side::Left);
    gesture.release(t0 + ms(100));
    assert!(gesture.side_release(Side::Left));
    assert!(!gesture.side_release(Side::Left));
  }

  #[test]
  fn without_a_known_position_the_first_move_sets_it() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, None);
    assert_eq!(gesture.moved((500.0, 500.0)), vec![]);
    assert_eq!(gesture.moved((540.0, 500.0)), vec![Out::Press]);
  }

  #[test]
  fn a_lost_release_does_not_leave_the_button_stuck_down() {
    let t0 = Instant::now();
    let mut gesture = double_only();
    gesture.press(t0, AT);
    gesture.tick(t0 + WINDOW);
    assert_eq!(gesture.press(t0 + ms(2000), AT), Some(vec![Out::Release]));
    assert_eq!(gesture.release(t0 + ms(2050)), none());
  }

  #[test]
  fn only_the_replayed_events_pass_and_only_for_a_while() {
    let t0 = Instant::now();
    let mut expected = Expected::default();
    assert!(!expected.take(t0));
    expected.add(t0);
    expected.add(t0 + ms(10));
    assert!(expected.take(t0 + ms(20)));
    assert!(expected.take(t0 + ms(20)));
    assert!(!expected.take(t0 + ms(20)));
    // A replay the hook never saw must not let a later real click through.
    expected.add(t0);
    assert!(!expected.take(t0 + REPLAY_TIMEOUT + ms(1)));
    assert!(!expected.take(t0 + ms(30)), "an expired count is dropped, not kept");
  }
}
