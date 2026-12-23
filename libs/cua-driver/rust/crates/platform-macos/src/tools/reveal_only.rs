// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `scroll` with `reveal_only`: scroll an element into view through
//! accessibility and say where it ended up. No wheel, key or focus change.
//!
//! The answer is what was seen, not what the scroll caused: a page can move
//! by itself, and an app can scroll later than this looks. `in_view` is
//! false or null whenever it is not certain, so the caller reads the window
//! or turns the wheel instead.

use std::time::Duration;

use cua_driver_core::background_input::BackgroundAction;
use cua_driver_core::protocol::ToolResult;
use serde_json::{json, Value};

use crate::ax::bindings::{
    copy_action_names_checked, copy_element_attr, copy_string_attr, element_screen_rect,
    kAXErrorSuccess, perform_action, AXError, AXUIElementRef, AXUIElementSetMessagingTimeout,
};
use crate::ax::reveal_scroll::intersect;
use crate::ax::snapshot::RetainedElement;

const ACTION: &str = "AXScrollToVisible";

/// Starts the evidence detail that carries the readings as one JSON object.
/// The public result of an action is a closed record, so fields of our own
/// beside it would be dropped on the way out.
const READING: &str = "reveal: ";

/// `[x, y, w, h]` in global logical points.
type Rect = [f64; 4];

/// The element is read this often until it stops moving, about 0.6 s at most.
const READ_PAUSE: Duration = Duration::from_millis(40);
const MOST_READS: usize = 15;

/// Chromium reports an element out of view as a strip this thin at the edge.
const SLIVER: f64 = 1.5;

/// Ancestors looked at for one that hides the element.
const MOST_ANCESTORS: usize = 60;

/// Whether the call asks for `reveal_only`, or the refusal of arguments that
/// do not go with it. Nothing has been sent then.
pub(super) fn requested(args: &Value) -> Result<bool, ToolResult> {
    match args.get("reveal_only") {
        None | Some(Value::Bool(false)) => return Ok(false),
        Some(Value::Bool(true)) => {}
        Some(_) => return Err(invalid("scroll.reveal_only must be true or false.")),
    }
    let has = |name: &str| args.get(name).is_some_and(|value| !value.is_null());
    let is = |name: &str, text: &str| args.get(name).and_then(Value::as_str) == Some(text);
    if !has("element_token")
        || has("x")
        || has("y")
        || is("scope", "desktop")
        || is("delivery_mode", "foreground")
    {
        return Err(invalid(
            "scroll.reveal_only needs an element_token and background delivery, without x,y or \
             scope \"desktop\". Nothing was sent.",
        ));
    }
    Ok(true)
}

fn invalid(message: &str) -> ToolResult {
    ToolResult::error(message).with_structured(json!({ "code": "invalid_arguments" }))
}

/// Whether a part of `element` that is worth calling visible lies inside
/// every one of `clips`: at least half of it, or half of what they show.
fn shows(element: Rect, clips: &[Rect]) -> bool {
    if element[2] <= SLIVER || element[3] <= SLIVER {
        return false;
    }
    let Some(view) = clips.iter().copied().try_fold(
        [f64::MIN / 4.0, f64::MIN / 4.0, f64::MAX, f64::MAX],
        intersect,
    ) else {
        return false;
    };
    intersect(element, view).is_some_and(|seen| {
        seen[2] * 2.0 >= element[2].min(view[2]) && seen[3] * 2.0 >= element[3].min(view[3])
    })
}

/// Whether `element` is in view: inside the window and every element around
/// it. A list in a page can be a plain group, so all of them count, not only
/// scroll areas. `None` when that could not be read. An element drawn outside
/// its parent counts as not in view, and one under a fixed header as in view.
///
/// # Safety
///
/// `element` must be live.
unsafe fn in_view(element: &RetainedElement, window: Option<Rect>) -> Option<bool> {
    let rect = element_screen_rect(element.as_ptr() as AXUIElementRef)?;
    let mut clips = vec![window?];
    let mut current = element.clone();
    for _ in 0..MOST_ANCESTORS {
        let parent = copy_element_attr(current.as_ptr() as AXUIElementRef, "AXParent")?;
        current = RetainedElement::retain(parent as usize);
        core_foundation::base::CFRelease(parent as _);
        AXUIElementSetMessagingTimeout(parent, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
        if matches!(
            copy_string_attr(parent, "AXRole")?.as_str(),
            "AXWindow" | "AXSheet" | "AXApplication"
        ) {
            return Some(shows(rect, &clips));
        }
        // A wrapper without a size of its own hides nothing.
        clips.extend(
            element_screen_rect(parent).filter(|clip| clip[2] > SLIVER && clip[3] > SLIVER),
        );
    }
    None
}

/// Read the element until two readings in a row agree. Agreeing on where it
/// was before counts only when it was in view: a smooth scroll can start
/// late. Returns the last reading and whether it had settled.
fn settle(
    before: Option<Rect>,
    was_in_view: bool,
    mut read: impl FnMut() -> Option<Rect>,
) -> (Option<Rect>, bool) {
    let mut last = None;
    for reading in 0..MOST_READS {
        let now = read();
        let agrees = reading > 0 && now.is_some() && now == last;
        if agrees && (was_in_view || now != before) {
            return (now, true);
        }
        last = now;
    }
    (last, false)
}

enum Outcome {
    Stale,
    /// The element does not offer the action, or did not say; nothing sent.
    NotOffered,
    /// The app answered with an error; it may have scrolled.
    Failed(AXError),
    Done {
        before: Option<Rect>,
        after: Option<Rect>,
        settled: bool,
        in_view: Option<bool>,
    },
}

fn reveal(element: &RetainedElement, window_id: u32) -> Outcome {
    if !element.observed_identity_is_current() {
        return Outcome::Stale;
    }
    let window =
        || crate::windows::window_bounds_by_id(window_id).map(|b| [b.x, b.y, b.width, b.height]);
    let ptr = element.as_ptr() as AXUIElementRef;
    // SAFETY: `element` holds a reference for the whole call.
    unsafe {
        if !copy_action_names_checked(ptr).is_ok_and(|names| names.iter().any(|n| n == ACTION)) {
            return Outcome::NotOffered;
        }
        let was_in_view = in_view(element, window()) == Some(true);
        let before = element_screen_rect(ptr);
        let error = perform_action(ptr, ACTION);
        if error != kAXErrorSuccess {
            return Outcome::Failed(error);
        }
        let (after, settled) = settle(before, was_in_view, || {
            std::thread::sleep(READ_PAUSE);
            element_screen_rect(ptr)
        });
        Outcome::Done {
            before,
            after,
            settled,
            in_view: in_view(element, window()),
        }
    }
}

/// Run `reveal_only` on `element`, which the caller resolved from its token.
pub(super) async fn invoke(
    pid: i32,
    window_id: Option<u32>,
    element: Option<RetainedElement>,
) -> ToolResult {
    let (Some(window_id), Some(element)) = (window_id, element) else {
        return invalid(
            "scroll.reveal_only needs an element_token and its window_id. Nothing was sent.",
        );
    };
    let _lease = match super::gate_background_window_action(
        pid,
        window_id,
        Some(element.as_ptr()),
        BackgroundAction::AxSemantic,
    )
    .await
    {
        Ok(lease) => lease,
        Err(refusal) => return refusal,
    };
    match tokio::task::spawn_blocking(move || reveal(&element, window_id)).await {
        Ok(outcome) => answer(outcome),
        Err(error) => ToolResult::error(format!("Task error: {error}")),
    }
}

fn answer(outcome: Outcome) -> ToolResult {
    match outcome {
        Outcome::Stale => {
            let message = cua_driver_core::element_token::STALE_TOKEN_ERROR;
            ToolResult::error(message).with_structured(json!({
                "status": "refused",
                "refusal": { "code": "stale_element_token", "message": message }
            }))
        }
        Outcome::NotOffered => ToolResult::error(
            "This element does not offer to scroll itself into view, so nothing was sent. Turn \
             the wheel over its list or page instead (scroll with x,y).",
        )
        .with_structured(json!({ "code": "reveal_unavailable", "effect": "refused" })),
        Outcome::Failed(error) => ToolResult::error(format!(
            "The app returned AX error {error} for {ACTION}; it may have scrolled all the same. \
             Read the window before you scroll again."
        ))
        .with_structured(json!({
            "code": "delivery_failed", "effect": "unverifiable", "path": "ax", "verified": false
        })),
        Outcome::Done {
            before,
            after,
            settled,
            in_view,
        } => {
            let seen = match (in_view, settled) {
                (Some(true), true) => "it is in view now",
                (Some(true), false) => "it is in view, but was still moving or could still move",
                (Some(false), _) => {
                    "it is NOT in view; read the window, then turn the wheel if needed"
                }
                (None, _) => "whether it is in view could not be read; read the window",
            };
            ToolResult::text(format!(
                "Asked the app to scroll the element into view: {seen}. No wheel or key was sent."
            ))
            .with_structured(json!({
                "path": "ax",
                "verified": false,
                "effect": "unverifiable",
                "evidence": [{
                    "kind": "accessibility_readback",
                    "detail": format!("{READING}{}", json!({
                        "rect_before": before,
                        "rect": after,
                        "settled": settled,
                        "in_view": in_view,
                    })),
                }],
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Rect = [0.0, 0.0, 800.0, 600.0];
    const FAR: Option<Rect> = Some([10.0, 19_400.0, 200.0, 20.0]);
    const HERE: Option<Rect> = Some([10.0, 290.0, 200.0, 20.0]);

    fn settled_over(
        before: Option<Rect>,
        was_in_view: bool,
        readings: &[Option<Rect>],
    ) -> (Option<Rect>, bool, usize) {
        let mut used = 0;
        let (rect, settled) = settle(before, was_in_view, || {
            let now = readings[used.min(readings.len() - 1)];
            used += 1;
            now
        });
        (rect, settled, used)
    }

    #[test]
    fn a_jump_settles_after_two_equal_readings() {
        assert_eq!(settled_over(FAR, false, &[HERE, HERE]), (HERE, true, 2));
    }

    #[test]
    fn a_smooth_scroll_that_starts_late_is_waited_for() {
        let halfway = Some([10.0, 9_000.0, 200.0, 20.0]);
        assert_eq!(
            settled_over(FAR, false, &[FAR, FAR, FAR, halfway, HERE, HERE]),
            (HERE, true, 6)
        );
    }

    #[test]
    fn an_element_that_never_moved_into_view_is_not_settled() {
        assert_eq!(settled_over(FAR, false, &[FAR]), (FAR, false, MOST_READS));
        // Already in view: nothing to wait for.
        assert_eq!(settled_over(HERE, true, &[HERE]), (HERE, true, 2));
    }

    #[test]
    fn a_page_that_keeps_moving_or_a_lost_element_is_not_settled() {
        let mut y = 0.0;
        let (_, settled) = settle(FAR, false, || {
            y += 7.0;
            Some([10.0, y, 200.0, 20.0])
        });
        assert!(!settled);
        assert_eq!(settled_over(FAR, false, &[None]), (None, false, MOST_READS));
    }

    #[test]
    fn an_element_hidden_by_an_inner_list_is_not_in_view() {
        let list = [100.0, 100.0, 300.0, 200.0];
        assert!(shows([110.0, 150.0, 200.0, 20.0], &[WINDOW, list]));
        // Inside the window, below the list's edge.
        assert!(!shows([110.0, 400.0, 200.0, 20.0], &[WINDOW, list]));
        // Only its first line peeks in.
        assert!(!shows([110.0, 295.0, 200.0, 40.0], &[WINDOW, list]));
        // Two regions that share nothing show nothing.
        assert!(!shows(
            [110.0, 150.0, 200.0, 20.0],
            &[WINDOW, list, [500.0, 500.0, 50.0, 50.0]]
        ));
    }

    #[test]
    fn a_sliver_is_not_in_view_and_a_tall_element_can_be() {
        assert!(!shows([0.0, 599.0, 800.0, 1.0], &[WINDOW]));
        assert!(shows([0.0, -200.0, 800.0, 3000.0], &[WINDOW]));
    }

    #[test]
    fn other_targets_are_refused_and_the_option_is_off_by_default() {
        assert!(!requested(&json!({ "direction": "down" })).unwrap());
        assert!(!requested(&json!({ "reveal_only": false, "x": 1, "y": 2 })).unwrap());
        assert!(requested(&json!({ "reveal_only": true, "element_token": "t" })).unwrap());
        for extra in [
            json!({ "x": 1, "y": 2 }),
            json!({ "scope": "desktop" }),
            json!({ "delivery_mode": "foreground" }),
            json!({ "element_token": null }),
            json!({ "reveal_only": "yes" }),
        ] {
            let mut args = json!({ "reveal_only": true, "element_token": "t" });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let refused = requested(&args).unwrap_err();
            assert_eq!(
                refused.structured_content.unwrap()["code"],
                "invalid_arguments",
                "{args}"
            );
        }
    }

    #[test]
    fn the_answer_never_claims_what_was_not_seen() {
        use cua_driver_core::action_record::ActionExecutionRecord;
        // As the caller gets it, after the driver has closed the record.
        let done = |in_view, settled| {
            let structured = answer(Outcome::Done {
                before: FAR,
                after: None,
                settled,
                in_view,
            })
            .structured_content
            .unwrap();
            let public = ActionExecutionRecord::from_legacy("scroll", &json!({}), &structured)
                .unwrap()
                .public_result()
                .unwrap();
            let public = serde_json::to_value(public).unwrap();
            assert_eq!(public["effect"], "unverifiable");
            let detail = public["evidence"][0]["detail"].as_str().unwrap();
            serde_json::from_str::<Value>(detail.strip_prefix(READING).unwrap()).unwrap()
        };
        let missed = done(Some(false), false);
        assert_eq!(missed["in_view"], false);
        assert_eq!(missed["settled"], false);
        assert_eq!(missed["rect_before"][1], 19_400.0);
        assert_eq!(missed["rect"], Value::Null);
        assert_eq!(done(None, false)["in_view"], Value::Null);
        let not_offered = answer(Outcome::NotOffered).structured_content.unwrap();
        assert_eq!(not_offered["code"], "reveal_unavailable");
        let failed = answer(Outcome::Failed(-25204)).structured_content.unwrap();
        assert_eq!(failed["code"], "delivery_failed");
    }
}
