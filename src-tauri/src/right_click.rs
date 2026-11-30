//! Double right-click types Tab or Enter (Windows and macOS, off by default).
//!
//! The first click of a pair would already open a context menu, so while this is
//! on the hook swallows every right button event and this module decides what to
//! give back: a second click within WINDOW becomes one Tab; anything else (a
//! single click, a drag, a long press) is replayed. Everything given back goes
//! through one worker thread, so the replayed events keep their order.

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
/// How long a replayed event has to show up in the hook.
const REPLAY_TIMEOUT: Duration = Duration::from_millis(500);

/// What to send to the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Out {
  Press,
  Release,
  /// The double click happened: type the configured key.
  Key,
}

/// What a double right-click types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleClickKey {
  Tab,
  Enter,
}

impl DoubleClickKey {
  /// The saved setting; `None` is off.
  fn from_setting(value: &str) -> Option<Self> {
    match crate::settings::normalize_right_double_click_key(value) {
      crate::settings::RIGHT_DOUBLE_CLICK_TAB => Some(Self::Tab),
      crate::settings::RIGHT_DOUBLE_CLICK_ENTER => Some(Self::Enter),
      _ => None,
    }
  }

  /// As held in the atomic the hook and the worker read; 0 is off.
  fn code(key: Option<Self>) -> u8 {
    match key {
      None => 0,
      Some(Self::Tab) => 1,
      Some(Self::Enter) => 2,
    }
  }

  fn from_code(code: u8) -> Option<Self> {
    match code {
      1 => Some(Self::Tab),
      2 => Some(Self::Enter),
      _ => None,
    }
  }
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
  /// A drag or long press: the system has the press, the release is owed.
  Passing,
}

#[derive(Debug, Default)]
struct Gesture {
  state: State,
}

impl Gesture {
  fn press(&mut self, now: Instant, point: Option<Point>) -> Vec<Out> {
    // The timer may not have run yet.
    let mut out = self.tick(now);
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
    out
  }

  fn release(&mut self, now: Instant) -> Vec<Out> {
    let (state, out) = match self.state {
      State::FirstDown { anchor, .. } => (State::Waiting { released_at: now, anchor }, vec![]),
      State::SecondDown { .. } => (State::Idle, vec![Out::Key]),
      State::Passing => (State::Idle, vec![Out::Release]),
      state => (state, vec![]),
    };
    self.state = state;
    out
  }

  /// The pointer moved. Travel past SLOP ends the wait: the held-back events go
  /// out before the pointer gets far from where they happened.
  fn moved(&mut self, to: Point) -> Vec<Out> {
    let anchor = match &mut self.state {
      State::FirstDown { anchor, .. } | State::Waiting { anchor, .. } | State::SecondDown { anchor, .. } => anchor,
      State::Idle | State::Passing => return vec![],
    };
    let from = *anchor.get_or_insert(to);
    if (to.0 - from.0).hypot(to.1 - from.1) > SLOP {
      self.give_back()
    } else {
      vec![]
    }
  }

  fn deadline(&self) -> Option<Instant> {
    match self.state {
      State::FirstDown { at, .. } | State::SecondDown { at, .. } => Some(at + WINDOW),
      State::Waiting { released_at, .. } => Some(released_at + WINDOW),
      State::Idle | State::Passing => None,
    }
  }

  fn tick(&mut self, now: Instant) -> Vec<Out> {
    if self.deadline().is_some_and(|deadline| now >= deadline) {
      self.give_back()
    } else {
      vec![]
    }
  }

  /// Not a double click after all: replay what was held back.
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
  use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
  use std::sync::mpsc::{self, RecvTimeoutError, Sender};
  use std::sync::OnceLock;
  use std::thread;

  /// `DoubleClickKey::code` of the configured key.
  pub(super) static KEY: AtomicU8 = AtomicU8::new(0);

  fn enabled() -> bool {
    KEY.load(Ordering::Relaxed) != 0
  }

  pub(super) fn key() -> Option<DoubleClickKey> {
    DoubleClickKey::from_code(KEY.load(Ordering::Relaxed))
  }

  /// A press was swallowed and the physical button is still down.
  static HELD: AtomicBool = AtomicBool::new(false);
  static WORKER: OnceLock<Sender<Message>> = OnceLock::new();

  enum Message {
    Press(Option<Point>),
    Release,
    Move(Point),
  }

  // The three calls below come from inside the hook or tap. They only forward to
  // the worker, so the hook never waits.

  /// The right button went down; true means swallow it.
  pub(crate) fn on_press(point: Option<Point>) -> bool {
    let swallow = enabled();
    HELD.store(swallow, Ordering::Relaxed);
    if swallow {
      send(Message::Press(point));
    }
    swallow
  }

  /// The right button came up; true means swallow it. Swallowed exactly when the
  /// press was, so no program sees half a click.
  pub(crate) fn on_release() -> bool {
    let swallow = HELD.swap(false, Ordering::Relaxed);
    if swallow {
      send(Message::Release);
    }
    swallow
  }

  pub(crate) fn on_move(to: Point) {
    if enabled() || HELD.load(Ordering::Relaxed) {
      send(Message::Move(to));
    }
  }

  fn send(message: Message) {
    let _ = WORKER.get_or_init(spawn_worker).send(message);
  }

  fn spawn_worker() -> Sender<Message> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
      .name("right-double-click".into())
      .spawn(move || {
        let mut gesture = Gesture::default();
        loop {
          let message = match gesture.deadline() {
            Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
          };
          let now = Instant::now();
          let out = match message {
            Ok(Message::Press(point)) => gesture.press(now, point),
            Ok(Message::Release) => gesture.release(now),
            Ok(Message::Move(point)) => gesture.moved(point),
            Err(RecvTimeoutError::Timeout) => gesture.tick(now),
            Err(RecvTimeoutError::Disconnected) => return,
          };
          out.into_iter().for_each(emit);
        }
      })
      .expect("failed to spawn right-double-click thread");
    tx
  }

  #[cfg(windows)]
  fn emit(out: Out) {
    super::hook::emit(out);
  }

  #[cfg(target_os = "macos")]
  fn emit(out: Out) {
    let sent = match out {
      Out::Press => crate::mac_mouse::post_right_button(true),
      Out::Release => crate::mac_mouse::post_right_button(false),
      Out::Key => match key() {
        Some(DoubleClickKey::Tab) => crate::mac_mouse::post_key(crate::mac_mouse::KEYCODE_TAB),
        Some(DoubleClickKey::Enter) => crate::mac_mouse::post_key(crate::mac_mouse::KEYCODE_RETURN),
        // Turned off between the two clicks.
        None => true,
      },
    };
    if !sent {
      log::warn!("right_click: could not send {out:?}");
    }
  }
}

#[cfg(target_os = "macos")]
pub(crate) use worker::{on_move, on_press, on_release};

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

  /// Called by the low-level hook for every event; true means swallow it.
  pub(crate) fn swallows(event: &rdev::EventType) -> bool {
    match *event {
      rdev::EventType::MouseMove { x, y } => {
        *POINTER.lock().unwrap() = Some((x, y));
        worker::on_move((x, y));
        false
      }
      rdev::EventType::ButtonPress(rdev::Button::Right) => {
        if REPLAYED_PRESS.lock().unwrap().take(Instant::now()) {
          return false;
        }
        let point = *POINTER.lock().unwrap();
        worker::on_press(point)
      }
      rdev::EventType::ButtonRelease(rdev::Button::Right) => {
        if REPLAYED_RELEASE.lock().unwrap().take(Instant::now()) {
          return false;
        }
        worker::on_release()
      }
      _ => false,
    }
  }

  pub(super) fn emit(out: Out) {
    use rdev::{Button, EventType, Key};
    let events: &[EventType] = match out {
      Out::Press => {
        REPLAYED_PRESS.lock().unwrap().add(Instant::now());
        &[EventType::ButtonPress(Button::Right)]
      }
      Out::Release => {
        REPLAYED_RELEASE.lock().unwrap().add(Instant::now());
        &[EventType::ButtonRelease(Button::Right)]
      }
      Out::Key => match worker::key() {
        Some(DoubleClickKey::Tab) => &[EventType::KeyPress(Key::Tab), EventType::KeyRelease(Key::Tab)],
        Some(DoubleClickKey::Enter) => &[EventType::KeyPress(Key::Return), EventType::KeyRelease(Key::Return)],
        // Turned off between the two clicks.
        None => &[],
      },
    };
    for event in events {
      if rdev::simulate(event).is_err() {
        log::warn!("right_click: could not send {out:?}");
      }
    }
  }
}

#[cfg(windows)]
pub(crate) use hook::swallows;

/// Choose the key a double right-click types, or "" to turn the feature off.
/// Does nothing on Linux.
pub fn set_key(setting: &str) {
  let code = DoubleClickKey::code(DoubleClickKey::from_setting(setting));
  #[cfg(any(windows, target_os = "macos"))]
  worker::KEY.store(code, std::sync::atomic::Ordering::Relaxed);
  #[cfg(not(any(windows, target_os = "macos")))]
  let _ = code;
}

#[cfg(test)]
mod tests {
  use super::*;

  const AT: Option<(f64, f64)> = Some((100.0, 100.0));

  fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
  }

  #[test]
  fn a_single_click_is_given_back_once_no_second_click_follows() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    assert_eq!(gesture.press(t0, AT), vec![]);
    assert_eq!(gesture.release(t0 + ms(80)), vec![]);
    assert_eq!(gesture.deadline(), Some(t0 + ms(80) + WINDOW));
    assert_eq!(gesture.tick(t0 + ms(80) + WINDOW - ms(1)), vec![]);
    assert_eq!(gesture.tick(t0 + ms(80) + WINDOW), vec![Out::Press, Out::Release]);
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn a_double_click_types_one_key_and_gives_no_click_back() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(80));
    assert_eq!(gesture.press(t0 + ms(200), AT), vec![]);
    assert_eq!(gesture.release(t0 + ms(260)), vec![Out::Key]);
    assert_eq!(gesture.deadline(), None);
    assert_eq!(gesture.tick(t0 + ms(5000)), vec![]);
  }

  #[test]
  fn the_setting_names_the_key_to_type() {
    assert_eq!(DoubleClickKey::from_setting("tab"), Some(DoubleClickKey::Tab));
    assert_eq!(DoubleClickKey::from_setting("enter"), Some(DoubleClickKey::Enter));
    assert_eq!(DoubleClickKey::from_setting(""), None);
    // What the hook thread reads back is what was set.
    for key in [None, Some(DoubleClickKey::Tab), Some(DoubleClickKey::Enter)] {
      assert_eq!(DoubleClickKey::from_code(DoubleClickKey::code(key)), key);
    }
  }

  #[test]
  fn a_third_click_starts_over() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(50));
    gesture.press(t0 + ms(150), AT);
    gesture.release(t0 + ms(200));
    assert_eq!(gesture.press(t0 + ms(300), AT), vec![]);
    assert_eq!(gesture.release(t0 + ms(350)), vec![]);
    assert_eq!(gesture.tick(t0 + ms(350) + WINDOW), vec![Out::Press, Out::Release]);
  }

  #[test]
  fn a_late_second_click_does_not_pair_even_before_the_timer_ran() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(50));
    assert_eq!(gesture.press(t0 + ms(50) + WINDOW, AT), vec![Out::Press, Out::Release]);
    assert_eq!(gesture.release(t0 + ms(100) + WINDOW), vec![]);
  }

  #[test]
  fn holding_the_button_hands_the_press_over_then_the_release() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    assert_eq!(gesture.tick(t0 + WINDOW), vec![Out::Press]);
    assert_eq!(gesture.deadline(), None);
    assert_eq!(gesture.release(t0 + ms(900)), vec![Out::Release]);
  }

  #[test]
  fn dragging_hands_the_press_over_at_once() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    assert_eq!(gesture.moved((104.0, 103.0)), vec![], "hand jitter is not a drag");
    assert_eq!(gesture.moved((100.0 + SLOP + 1.0, 100.0)), vec![Out::Press]);
    assert_eq!(gesture.moved((300.0, 300.0)), vec![]);
    assert_eq!(gesture.release(t0 + ms(100)), vec![Out::Release]);
  }

  #[test]
  fn moving_away_after_a_click_gives_it_back_at_once() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    gesture.release(t0 + ms(60));
    assert_eq!(gesture.moved((100.0, 140.0)), vec![Out::Press, Out::Release]);
    assert_eq!(gesture.deadline(), None);
  }

  #[test]
  fn a_second_press_that_is_held_or_dragged_is_a_click_then_a_drag() {
    let t0 = Instant::now();
    let mut held = Gesture::default();
    held.press(t0, AT);
    held.release(t0 + ms(60));
    held.press(t0 + ms(150), AT);
    assert_eq!(held.tick(t0 + ms(150) + WINDOW), vec![Out::Press, Out::Release, Out::Press]);
    assert_eq!(held.release(t0 + ms(900)), vec![Out::Release]);

    let mut dragged = Gesture::default();
    dragged.press(t0, AT);
    dragged.release(t0 + ms(60));
    dragged.press(t0 + ms(150), AT);
    assert_eq!(dragged.moved((160.0, 100.0)), vec![Out::Press, Out::Release, Out::Press]);
    assert_eq!(dragged.release(t0 + ms(400)), vec![Out::Release]);
  }

  #[test]
  fn without_a_known_position_the_first_move_sets_it() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, None);
    assert_eq!(gesture.moved((500.0, 500.0)), vec![]);
    assert_eq!(gesture.moved((540.0, 500.0)), vec![Out::Press]);
  }

  #[test]
  fn a_lost_release_does_not_leave_the_button_stuck_down() {
    let t0 = Instant::now();
    let mut gesture = Gesture::default();
    gesture.press(t0, AT);
    gesture.tick(t0 + WINDOW);
    assert_eq!(gesture.press(t0 + ms(2000), AT), vec![Out::Release]);
    assert_eq!(gesture.release(t0 + ms(2050)), vec![]);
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
