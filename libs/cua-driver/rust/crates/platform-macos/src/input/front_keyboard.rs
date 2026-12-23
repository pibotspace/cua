// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background clicks into another window of the app that is in front.
//!
//! A routed click makes the clicked window the app's key window. When the
//! user works in another window of that app, what they type next would go into
//! the clicked one. So such a click waits for a pause in the user's input, and
//! the keyboard goes back to their window afterwards. A drag only waits.

use super::skylight::{self, RecordPace};

/// A click or drag is refused when the user pressed a key or button this recently.
const USER_PAUSE_SECONDS: f64 = 2.0;

/// The user is typing or clicking in the app; no button went down.
#[derive(Debug, thiserror::Error)]
#[error(
    "the app is in front, its keyboard is in window {holder}, not in window {target}, and the \
     user pressed a key or button within the last 2 seconds; the pointer input would take the \
     keyboard from them, so none was sent. Use an accessibility action on the element, or try \
     again when the user has paused"
)]
pub struct UserInApp {
    pub holder: u32,
    pub target: u32,
}

/// Where the keyboard ended up after a click that may have moved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardAfter {
    /// The click was not seen to move it.
    Stayed,
    /// In the user's window again, and read back.
    Returned {
        /// Keys were pressed while it was away.
        typed: bool,
        /// The click had put it in a text field, which lost it again.
        field: bool,
    },
    /// Not seen back in the user's window, although it was to go there.
    NotReturned,
    /// The click opened a menu, a sheet or a window that has it now.
    InNewWindow,
    /// The user clicked, or left the app, meanwhile: their choice stands.
    LeftToUser,
}

macro_rules! back {
    () => {
        " The keyboard is back in the window the user had it in."
    };
}
macro_rules! typed {
    () => {
        " They typed during the click, so some keys may have gone to the clicked window."
    };
}
macro_rules! field {
    () => {
        " The click landed in a text field, and that field's focus was given back too: send the \
         text to the field itself with its element_token (type_text or set_value), not to \
         whatever has the focus."
    };
}

impl KeyboardAfter {
    /// Appended to the result of the click.
    pub fn note(self) -> &'static str {
        match self {
            Self::Stayed => "",
            Self::Returned { typed, field } => match (typed, field) {
                (false, false) => back!(),
                (true, false) => concat!(back!(), typed!()),
                (false, true) => concat!(back!(), field!()),
                (true, true) => concat!(back!(), field!(), typed!()),
            },
            Self::NotReturned => {
                " Warning: the keyboard was not confirmed back in the window the user had it \
                 in; what they type now may go to the clicked window."
            }
            Self::InNewWindow => {
                " Another window, sheet or menu of the app appears to have the keyboard since \
                 the click, so it was not given back."
            }
            Self::LeftToUser => {
                " The user clicked or switched apps meanwhile, so the keyboard was left alone."
            }
        }
    }
}

/// The window of the front app that had the keyboard before the click.
pub struct FrontKeyboard {
    pid: i32,
    holder: u32,
    target: u32,
    menus: Vec<u32>,
    mouse_presses: u32,
    key_presses: u32,
}

impl FrontKeyboard {
    /// Look right before a background click on `target`. `Ok(None)` when no
    /// other window of the front app is known to have the keyboard.
    pub fn before_click(pid: i32, target: u32) -> Result<Option<Self>, UserInApp> {
        if skylight::front_process_pid() != Some(pid) {
            return Ok(None);
        }
        let holder = match crate::ax::bindings::focused_window_id_of_pid(pid) {
            Some(window) if !window.is(target) => window.own,
            _ => return Ok(None),
        };
        // Counted before the pause is checked, so a press in between shows up.
        let before = Self {
            pid,
            holder,
            target,
            menus: crate::windows::menu_window_ids(pid).unwrap_or_default(),
            mouse_presses: presses(&MOUSE_DOWNS),
            key_presses: presses(&[KEY_DOWN]),
        };
        if seconds_since_user_input() < USER_PAUSE_SECONDS {
            return Err(UserInApp { holder, target });
        }
        Ok(Some(before))
    }

    /// Give the keyboard back after the click, if the click moved it.
    pub fn after_click(self) -> KeyboardAfter {
        // The app takes the click on its own time: wait for the move.
        let moved = skylight::wait_reported(skylight::QUICK_REPORT, &mut || {
            self.focus() != Some(self.holder)
        });
        if !moved {
            return KeyboardAfter::Stayed;
        }
        // Read while the clicked window still has the keyboard.
        let field = focus_is_in_a_text_field(self.pid);
        for pace in [RecordPace::Quick, RecordPace::Full] {
            // Read again before each try: the user may have acted meanwhile.
            if let Some(settled) = self.settled(field) {
                return settled;
            }
            skylight::post_window_key_records(self.pid, Some(self.target), self.holder, pace);
            if skylight::wait_reported(skylight::QUICK_REPORT, &mut || {
                self.focus() == Some(self.holder)
            }) {
                return self.returned(field);
            }
        }
        KeyboardAfter::NotReturned
    }

    fn returned(&self, field: bool) -> KeyboardAfter {
        KeyboardAfter::Returned {
            typed: presses(&[KEY_DOWN]) != self.key_presses,
            field,
        }
    }

    fn focus(&self) -> Option<u32> {
        crate::ax::bindings::focused_window_id_of_pid(self.pid).map(|window| window.own)
    }

    /// Why the keyboard is not to be moved now, if so.
    fn settled(&self, field: bool) -> Option<KeyboardAfter> {
        let now = Now {
            app_in_front: skylight::front_process_pid() == Some(self.pid),
            user_clicked: presses(&MOUSE_DOWNS) != self.mouse_presses,
            menu_opened: crate::windows::new_menu_windows(self.pid, &self.menus) != Some(0),
            focus: self.focus(),
        };
        if now.is_back(self.holder) {
            return Some(self.returned(field));
        }
        settled_without_us(&now, self.target)
    }
}

struct Now {
    app_in_front: bool,
    user_clicked: bool,
    /// Also when the menus could not be read.
    menu_opened: bool,
    focus: Option<u32>,
}

impl Now {
    /// The user's window has the keyboard again, without our doing.
    fn is_back(&self, holder: u32) -> bool {
        self.app_in_front && !self.user_clicked && self.focus == Some(holder)
    }
}

/// Whether the app's focused element takes text.
fn focus_is_in_a_text_field(pid: i32) -> bool {
    let role = unsafe {
        crate::ax::bindings::focused_element_of_pid(pid).and_then(|element| {
            let role = crate::ax::bindings::copy_string_attr(element, "AXRole");
            core_foundation::base::CFRelease(element as _);
            role
        })
    };
    role.is_some_and(|role| {
        matches!(
            role.as_str(),
            "AXTextField" | "AXTextArea" | "AXSecureTextField" | "AXSearchField" | "AXComboBox"
        )
    })
}

fn settled_without_us(now: &Now, target: u32) -> Option<KeyboardAfter> {
    if !now.app_in_front || now.user_clicked {
        return Some(KeyboardAfter::LeftToUser);
    }
    match now.focus {
        Some(focus) if focus == target && !now.menu_opened => None,
        Some(_) => Some(KeyboardAfter::InNewWindow),
        None => Some(KeyboardAfter::NotReturned),
    }
}

/// Run a routed background click with the keyboard given back afterwards. In
/// the foreground the click is meant to take it.
pub fn keeping_keyboard<T>(
    pid: i32,
    target: u32,
    foreground: bool,
    click: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<(T, KeyboardAfter)> {
    let keyboard = if foreground {
        None
    } else {
        FrontKeyboard::before_click(pid, target)?
    };
    let result = click();
    let after = keyboard.map_or(KeyboardAfter::Stayed, FrontKeyboard::after_click);
    match result {
        Ok(done) => Ok((done, after)),
        Err(error) if after == KeyboardAfter::Stayed => Err(error),
        Err(error) => Err(anyhow::anyhow!("{error}.{}", after.note())),
    }
}

const HID_SYSTEM_STATE: i32 = 1;
/// Left, right and other mouse button.
const MOUSE_DOWNS: [u32; 3] = [1, 3, 25];
const KEY_DOWN: u32 = 10;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceCounterForEventType(state: i32, event_type: u32) -> u32;
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

/// Events the driver posts to a pid do not count on this source.
fn presses(kinds: &[u32]) -> u32 {
    kinds.iter().fold(0, |sum: u32, &kind| {
        sum.wrapping_add(unsafe { CGEventSourceCounterForEventType(HID_SYSTEM_STATE, kind) })
    })
}

fn seconds_since_user_input() -> f64 {
    MOUSE_DOWNS
        .into_iter()
        .chain([KEY_DOWN])
        .map(|kind| unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) })
        .filter(|seconds| seconds.is_finite())
        .fold(f64::INFINITY, f64::min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_back_only_when_the_user_did_not_choose_otherwise() {
        let back = |app_in_front, user_clicked, focus| {
            Now {
                app_in_front,
                user_clicked,
                menu_opened: false,
                focus,
            }
            .is_back(1)
        };
        assert!(back(true, false, Some(1)));
        assert!(!back(true, false, Some(2)));
        assert!(!back(true, false, None));
        assert!(!back(false, false, Some(1)));
        assert!(!back(true, true, Some(1)));
    }

    #[test]
    fn a_field_that_lost_its_focus_is_named_in_the_result() {
        for typed in [false, true] {
            let note = |field| KeyboardAfter::Returned { typed, field }.note();
            assert!(note(true).contains("element_token"));
            assert!(!note(false).contains("text field"));
            assert_eq!(note(false).contains("They typed"), typed);
            assert_eq!(note(true).contains("They typed"), typed);
        }
    }

    #[test]
    fn the_keyboard_goes_back_only_from_the_clicked_window() {
        let settled = |app_in_front, user_clicked, menu_opened, focus| {
            let now = Now {
                app_in_front,
                user_clicked,
                menu_opened,
                focus,
            };
            assert!(!now.is_back(1), "read as back: {focus:?}");
            settled_without_us(&now, 2)
        };
        // The clicked window has it: hand it back.
        assert_eq!(settled(true, false, false, Some(2)), None);
        for (menu, focus) in [(true, 2), (false, 3)] {
            assert_eq!(
                settled(true, false, menu, Some(focus)),
                Some(KeyboardAfter::InNewWindow)
            );
        }
        // Unknown is not claimed as anything better.
        assert_eq!(
            settled(true, false, false, None),
            Some(KeyboardAfter::NotReturned)
        );
        for (in_front, clicked) in [(false, false), (true, true)] {
            assert_eq!(
                settled(in_front, clicked, false, Some(2)),
                Some(KeyboardAfter::LeftToUser)
            );
        }
    }
}
