// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`'s `expected_value`: write only while the field still holds the
//! text the caller last saw.
//!
//! The field is read and compared right before the write, in this process, so
//! what the user typed since the caller's own read is kept. It is not one
//! step for the app: a key it handles between the read and the write, or a
//! change it has not published to accessibility yet, is still written over.
//! Only Chromium pages are asked to publish first. In Safari only another
//! program's compare and write has been tried, on a page in front: 2 of its
//! 57 writes overwrote a character that arrived in between.
//! Neither text ever goes into a result, an error or the log.

use crate::ax::bindings::{
    kAXErrorAttributeUnsupported, kAXErrorNoValue, kAXErrorSuccess, AXError,
    AXUIElementCopyAttributeValue, AXUIElementRef,
};
use cua_driver_core::protocol::ToolResult;

/// Why nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum NotWritten {
    #[error("the field no longer holds the expected text, so the value was not written")]
    Changed,
    #[error(
        "the field's text could not be read to compare it with expected_value, so the value was \
         not written. Password fields and controls without text are never compared"
    )]
    Unreadable,
    #[error(
        "expected_value works on text fields and Calc cells only, not on this control; nothing \
         was written"
    )]
    Unsupported,
}

impl NotWritten {
    pub(super) fn result(self) -> ToolResult {
        let code = match self {
            Self::Changed => "expected_value_mismatch",
            Self::Unreadable => "expected_value_unreadable",
            Self::Unsupported => "expected_value_unsupported",
        };
        ToolResult::error(format!("set_value refused ({code}): {self}.")).with_structured(
            serde_json::json!({
                "code": code,
                "effect": "refused",
                "reason": self.to_string(),
            }),
        )
    }
}

/// `expected_value` from the arguments. Anything but a string is an error: a
/// check that was asked for is never dropped.
pub(super) fn from_args(args: &serde_json::Value) -> Result<Option<String>, ToolResult> {
    match args.get("expected_value") {
        None => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ToolResult::error(
            "set_value: 'expected_value' must be a string; nothing was written.",
        )),
    }
}

/// A string attribute as the app answered it.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Text(String),
    NoValue,
    /// The element has no such attribute.
    Unsupported,
    /// The read failed, or the value is not text.
    Failed,
}

unsafe fn read(element: AXUIElementRef, name: &str) -> Answer {
    use core_foundation::{
        base::{CFGetTypeID, CFRelease, CFTypeRef, TCFType},
        string::CFString,
    };
    let attr = CFString::new(name);
    let mut value: CFTypeRef = std::ptr::null();
    let err: AXError =
        AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    match err {
        _ if err == kAXErrorSuccess && !value.is_null() => {
            if CFGetTypeID(value) == CFString::type_id() {
                Answer::Text(CFString::wrap_under_create_rule(value as _).to_string())
            } else {
                CFRelease(value);
                Answer::Failed
            }
        }
        _ if err == kAXErrorNoValue => Answer::NoValue,
        _ if err == kAXErrorAttributeUnsupported => Answer::Unsupported,
        _ => Answer::Failed,
    }
}

/// Compare the field's text with `expected`, right before a write.
/// `no_value_is_empty` is for Calc, whose empty cells publish no value.
///
/// # Safety
///
/// `element` must be a live `AXUIElementRef`.
pub(super) unsafe fn check(
    element: AXUIElementRef,
    expected: &str,
    no_value_is_empty: bool,
) -> Result<(), NotWritten> {
    if !is_open_field(&read(element, "AXRole"), &read(element, "AXSubrole")) {
        return Err(NotWritten::Unreadable);
    }
    // Read last, so nothing but the comparison is left before the write.
    compare(read(element, "AXValue"), expected, no_value_is_empty)
}

/// Whether the field is known not to hold a password.
fn is_open_field(role: &Answer, subrole: &Answer) -> bool {
    const SECURE: &str = "AXSecureTextField";
    let Answer::Text(role) = role else {
        return false;
    };
    role != SECURE
        && match subrole {
            Answer::Text(subrole) => subrole != SECURE,
            Answer::NoValue | Answer::Unsupported => true,
            Answer::Failed => false,
        }
}

fn compare(value: Answer, expected: &str, no_value_is_empty: bool) -> Result<(), NotWritten> {
    let now = match value {
        Answer::Text(text) => text,
        Answer::NoValue if no_value_is_empty => String::new(),
        _ => return Err(NotWritten::Unreadable),
    };
    if now == expected {
        Ok(())
    } else {
        Err(NotWritten::Changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Answer {
        Answer::Text(text.into())
    }

    #[test]
    fn only_the_same_text_lets_the_write_through() {
        assert_eq!(compare(text("a"), "a", false), Ok(()));
        assert_eq!(compare(text(""), "", false), Ok(()));
        for other in ["", "a ", "A"] {
            assert_eq!(
                compare(text(other), "a", false),
                Err(NotWritten::Changed),
                "{other:?}"
            );
        }
    }

    #[test]
    fn an_unread_value_is_not_an_empty_one() {
        for unread in [Answer::NoValue, Answer::Unsupported, Answer::Failed] {
            assert_eq!(compare(unread, "", false), Err(NotWritten::Unreadable));
        }
        // An empty Calc cell publishes no value; a failed read stays unread.
        assert_eq!(compare(Answer::NoValue, "", true), Ok(()));
        assert_eq!(
            compare(Answer::NoValue, "a", true),
            Err(NotWritten::Changed)
        );
        for unread in [Answer::Unsupported, Answer::Failed] {
            assert_eq!(compare(unread, "", true), Err(NotWritten::Unreadable));
        }
    }

    #[test]
    fn a_possible_password_field_is_never_compared() {
        let field = text("AXTextField");
        assert!(is_open_field(&field, &Answer::NoValue));
        assert!(is_open_field(&field, &text("AXSearchField")));
        assert!(!is_open_field(&field, &text("AXSecureTextField")));
        assert!(!is_open_field(&text("AXSecureTextField"), &Answer::NoValue));
        assert!(!is_open_field(&field, &Answer::Failed));
        assert!(!is_open_field(&Answer::Failed, &Answer::NoValue));
    }

    #[test]
    fn a_check_that_was_asked_for_is_never_dropped() {
        use serde_json::json;
        assert!(matches!(from_args(&json!({})), Ok(None)));
        assert!(matches!(
            from_args(&json!({"expected_value": ""})),
            Ok(Some(text)) if text.is_empty()
        ));
        for wrong in [json!(null), json!(1), json!(["a"])] {
            assert!(from_args(&json!({ "expected_value": wrong })).is_err());
        }
    }
}
