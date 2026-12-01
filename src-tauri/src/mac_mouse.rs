//! The macOS side of the mouse shortcuts: holding the middle button to dictate
//! and the right button gestures. The keyboard tap in `hotkey.rs` only
//! listens, so the mouse gets a tap of its own that can keep a button event from
//! other programs. What it takes away and turns out not to need, it posts again,
//! marked with OWN_EVENT_MARK so that it lets those through.

// Only the macOS tap uses this; the classification is tested everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

/// Stored in the "source user data" field of every event we post ("TAmouse").
const OWN_EVENT_MARK: i64 = 0x5441_6D6F_7573_65;

const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const RIGHT_MOUSE_DRAGGED: u32 = 7;
const OTHER_MOUSE_DOWN: u32 = 25;
const OTHER_MOUSE_UP: u32 = 26;
const OTHER_MOUSE_DRAGGED: u32 = 27;
/// "Other mouse" events carry a button number; 3 and up are the side buttons.
const MIDDLE_BUTTON: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MouseEvent {
  LeftDown,
  LeftUp,
  RightDown,
  RightUp,
  MiddleDown,
  MiddleUp,
  Moved,
}

/// What a tapped event means to us; None passes it on untouched.
fn classify(event_type: u32, button: i64, user_data: i64) -> Option<MouseEvent> {
  if user_data == OWN_EVENT_MARK {
    return None;
  }
  match event_type {
    LEFT_MOUSE_DOWN => Some(MouseEvent::LeftDown),
    LEFT_MOUSE_UP => Some(MouseEvent::LeftUp),
    RIGHT_MOUSE_DOWN => Some(MouseEvent::RightDown),
    RIGHT_MOUSE_UP => Some(MouseEvent::RightUp),
    OTHER_MOUSE_DOWN if button == MIDDLE_BUTTON => Some(MouseEvent::MiddleDown),
    OTHER_MOUSE_UP if button == MIDDLE_BUTTON => Some(MouseEvent::MiddleUp),
    MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => Some(MouseEvent::Moved),
    _ => None,
  }
}

#[cfg(target_os = "macos")]
mod tap {
  use super::*;
  use std::ffi::c_void;
  use std::ptr;
  use std::sync::atomic::{AtomicPtr, Ordering};

  /// Takes a button event and the pointer position; returns whether to keep it.
  pub(crate) type OnButton = Box<dyn Fn(MouseEvent, (f64, f64)) -> bool + Send>;

  /// The tap's port, to switch it back on after macOS disables it.
  static TAP: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

  const SESSION_EVENT_TAP: u32 = 1;
  const HID_EVENT_TAP: u32 = 0;
  const HEAD_INSERT: u32 = 0;
  /// An active tap: returning null removes the event.
  const OPTION_DEFAULT: u32 = 0;
  const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
  const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
  const FIELD_CLICK_STATE: i32 = 1;
  const FIELD_BUTTON_NUMBER: i32 = 3;
  const FIELD_SOURCE_USER_DATA: i32 = 42;
  const BUTTON_RIGHT: u32 = 1;
  const BUTTON_CENTER: u32 = 2;
  pub(crate) const KEYCODE_A: u16 = 0;
  pub(crate) const KEYCODE_RETURN: u16 = 36;
  pub(crate) const KEYCODE_TAB: u16 = 48;
  pub(crate) const KEYCODE_BACKSPACE: u16 = 51;
  pub(crate) const FLAG_SHIFT: u64 = 0x0002_0000;
  pub(crate) const FLAG_COMMAND: u64 = 0x0010_0000;

  type EventRef = *mut c_void;
  type TapCallback = unsafe extern "C" fn(*mut c_void, u32, EventRef, *mut c_void) -> EventRef;

  #[repr(C)]
  #[derive(Clone, Copy)]
  struct CGPoint {
    x: f64,
    y: f64,
  }

  // The keyboard tap declares some of these too, with its own type aliases.
  #[allow(clashing_extern_declarations)]
  #[link(name = "ApplicationServices", kind = "framework")]
  extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;

    fn CGEventTapCreate(
      tap: u32,
      place: u32,
      options: u32,
      events_of_interest: u64,
      callback: TapCallback,
      user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: *mut c_void, order: isize) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CGEventGetIntegerValueField(event: EventRef, field: i32) -> i64;
    fn CGEventSetIntegerValueField(event: EventRef, field: i32, value: i64);
    fn CGEventGetLocation(event: EventRef) -> CGPoint;
    fn CGEventSetFlags(event: EventRef, flags: u64);
    fn CGEventCreate(source: *const c_void) -> EventRef;
    fn CGEventCreateMouseEvent(source: *const c_void, mouse_type: u32, position: CGPoint, button: u32) -> EventRef;
    fn CGEventCreateKeyboardEvent(source: *const c_void, keycode: u16, key_down: bool) -> EventRef;
    fn CGEventPost(tap: u32, event: EventRef);
    fn CFRelease(object: *const c_void);
  }

  /// Add the mouse tap to this thread's run loop; the caller then runs it. The
  /// tap stays installed with every feature off, so a button release is always
  /// kept or passed on the same way as its press.
  pub(crate) fn add_to_current_run_loop(on_button: OnButton) -> Result<(), String> {
    let mask = [
      LEFT_MOUSE_DOWN,
      LEFT_MOUSE_UP,
      RIGHT_MOUSE_DOWN,
      RIGHT_MOUSE_UP,
      MOUSE_MOVED,
      LEFT_MOUSE_DRAGGED,
      RIGHT_MOUSE_DRAGGED,
      OTHER_MOUSE_DOWN,
      OTHER_MOUSE_UP,
      OTHER_MOUSE_DRAGGED,
    ]
    .iter()
    .fold(0_u64, |mask, event_type| mask | (1_u64 << event_type));

    let context = Box::into_raw(Box::new(on_button));
    let tap = unsafe {
      CGEventTapCreate(SESSION_EVENT_TAP, HEAD_INSERT, OPTION_DEFAULT, mask, callback, context.cast())
    };
    if tap.is_null() {
      unsafe { drop(Box::from_raw(context)) };
      return Err("failed to create the macOS mouse event tap".into());
    }

    let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
    if source.is_null() {
      // The tap exists but nothing would serve it; switch it off.
      unsafe { CGEventTapEnable(tap, false) };
      return Err("failed to create the macOS run loop source for the mouse".into());
    }

    TAP.store(tap, Ordering::SeqCst);
    unsafe { CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode) };
    Ok(())
  }

  unsafe extern "C" fn callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
  ) -> EventRef {
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
      log::warn!("mouse tap was disabled by macOS; switching it back on");
      let tap = TAP.load(Ordering::SeqCst);
      if !tap.is_null() {
        CGEventTapEnable(tap, true);
      }
      return event;
    }
    if user_info.is_null() || event.is_null() {
      return event;
    }

    let on_button = &*(user_info as *const OnButton);
    let button = CGEventGetIntegerValueField(event, FIELD_BUTTON_NUMBER);
    let user_data = CGEventGetIntegerValueField(event, FIELD_SOURCE_USER_DATA);
    let keep = match classify(event_type, button, user_data) {
      Some(MouseEvent::Moved) => {
        let at = CGEventGetLocation(event);
        crate::right_click::on_move((at.x, at.y));
        false
      }
      Some(kind) => {
        let at = CGEventGetLocation(event);
        on_button(kind, (at.x, at.y))
      }
      None => false,
    };

    if keep {
      ptr::null_mut()
    } else {
      event
    }
  }

  unsafe fn post(event: EventRef) -> bool {
    if event.is_null() {
      return false;
    }
    CGEventSetIntegerValueField(event, FIELD_SOURCE_USER_DATA, OWN_EVENT_MARK);
    CGEventPost(HID_EVENT_TAP, event);
    CFRelease(event);
    true
  }

  fn post_button(event_type: u32, button: u32) -> bool {
    unsafe {
      // An empty event carries the pointer's current position.
      let probe = CGEventCreate(ptr::null());
      if probe.is_null() {
        return false;
      }
      let at = CGEventGetLocation(probe);
      CFRelease(probe);
      let event = CGEventCreateMouseEvent(ptr::null(), event_type, at, button);
      if !event.is_null() {
        CGEventSetIntegerValueField(event, FIELD_CLICK_STATE, 1);
      }
      post(event)
    }
  }

  /// Press or release the right button at the pointer.
  pub(crate) fn post_right_button(press: bool) -> bool {
    post_button(if press { RIGHT_MOUSE_DOWN } else { RIGHT_MOUSE_UP }, BUTTON_RIGHT)
  }

  /// A whole middle click at the pointer.
  pub(crate) fn post_middle_click() -> bool {
    post_button(OTHER_MOUSE_DOWN, BUTTON_CENTER) && post_button(OTHER_MOUSE_UP, BUTTON_CENTER)
  }

  /// A key press with exactly these modifier flags, whatever is held.
  pub(crate) fn post_key(keycode: u16, flags: u64) -> bool {
    [true, false].into_iter().all(|down| unsafe {
      let event = CGEventCreateKeyboardEvent(ptr::null(), keycode, down);
      if !event.is_null() {
        CGEventSetFlags(event, flags);
      }
      post(event)
    })
  }
}

#[cfg(target_os = "macos")]
pub(crate) use tap::{
  add_to_current_run_loop, post_key, post_middle_click, post_right_button, FLAG_COMMAND, FLAG_SHIFT, KEYCODE_A,
  KEYCODE_BACKSPACE, KEYCODE_RETURN, KEYCODE_TAB,
};

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn right_and_middle_buttons_are_told_apart_from_side_buttons() {
    assert_eq!(classify(1, 0, 0), Some(MouseEvent::LeftDown));
    assert_eq!(classify(2, 0, 0), Some(MouseEvent::LeftUp));
    assert_eq!(classify(3, 1, 0), Some(MouseEvent::RightDown));
    assert_eq!(classify(4, 1, 0), Some(MouseEvent::RightUp));
    assert_eq!(classify(25, 2, 0), Some(MouseEvent::MiddleDown));
    assert_eq!(classify(26, 2, 0), Some(MouseEvent::MiddleUp));
    // "Other mouse" also covers the side buttons; they are not ours.
    assert_eq!(classify(25, 3, 0), None);
    assert_eq!(classify(26, 4, 0), None);
  }

  #[test]
  fn every_kind_of_pointer_movement_counts_as_a_move() {
    // Moved, and dragged with the left, right or another button.
    for event_type in [5, 6, 7, 27] {
      assert_eq!(classify(event_type, 0, 0), Some(MouseEvent::Moved), "type {event_type}");
    }
  }

  #[test]
  fn our_own_replayed_events_are_left_alone() {
    for (event_type, button) in [(1, 0), (2, 0), (3, 1), (4, 1), (25, 2), (26, 2), (5, 0)] {
      assert_eq!(classify(event_type, button, OWN_EVENT_MARK), None);
    }
  }

  #[test]
  fn clicks_posted_by_other_software_are_still_handled() {
    assert_eq!(classify(3, 1, 12345), Some(MouseEvent::RightDown));
  }

  #[test]
  fn keys_and_scrolling_are_not_ours() {
    for event_type in [10, 12, 22] {
      assert_eq!(classify(event_type, 0, 0), None);
    }
  }
}
