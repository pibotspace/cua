// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};

use crate::atspi::{
    native::{Contents, Selected},
    TokenElement,
};

use super::impl_::{
    announce_keyboard_target, atspi_text_outcome_unknown, atspi_up, background_keyboard_refusal,
    background_virtual_text, coordinate_frame_is_desktop, coordinate_frame_schema, focus_by_pixel,
    focus_hyprland_foreground, focus_nested_inject_target, foreground_hyprland_refusal,
    foreground_structured, hyprland_foreground, hyprland_input_result, inject_terminal_input,
    input_error_result, invalid_pointer_arguments, is_chromium_embedder, is_popup_keyboard_grab,
    is_terminal_process, is_webkitgtk_embedder, isolated_hyprland_background,
    isolated_hyprland_refusal, isolated_hyprland_result, isolated_hyprland_task_error,
    named_session_cursor_key, position_named_session_keyboard_cursor, prove_token_element,
    refuse_if_disabled, resolve_cursor_key, spawn_blocking_bounded, spawn_isolated_hyprland,
    stale_observed_element, text_typing_budget, unavailable_chromium_background,
    unavailable_wayland_focused_input_background, unavailable_webkit_keyboard_background,
    with_cleanup_warning, KeyRoute, ToolState,
};

/// What the Qt5 synthetic-focus workaround did: the AT-SPI write's own
/// outcome, and the error of the FocusOut sent after it, if any.
struct SyntheticFocusWrite {
    write: anyhow::Result<()>,
    focus_out: Option<anyhow::Error>,
}

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window),
/// write, then FocusOut. A failed FocusOut is kept beside the write's
/// outcome instead of replacing it: the write may already have landed.
fn write_with_synthetic_focus(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<()>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<SyntheticFocusWrite> {
    focus_in()?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    let write = write();
    let focus_out = focus_out().err();
    Ok(SyntheticFocusWrite { write, focus_out })
}

/// The result of a synthetic-focus write, or `None` when nothing was written
/// and the caller may try its next route. A write that landed or may have
/// landed ends the call; a failed FocusOut is a warning on that result.
fn synthetic_focus_write_result(
    written: SyntheticFocusWrite,
    delivery: crate::input::delivery::DeliveryMode,
    delivered: impl FnOnce() -> ToolResult,
) -> Option<ToolResult> {
    let result = match &written.write {
        Ok(()) => delivered(),
        Err(error) if crate::atspi::input_may_have_landed(error) => {
            atspi_text_outcome_unknown(delivery, error)
        }
        Err(_) => return None,
    };
    let warning = written.focus_out.map(|error| {
        format!("the synthetic FocusOut sent after the write failed ({error:#}), so the window may still act as focused")
    });
    Some(with_cleanup_warning(result, warning))
}

#[cfg(test)]
#[test]
fn a_failed_focus_out_never_hides_a_write_that_was_sent() {
    use crate::input::delivery::DeliveryMode;
    let failing_focus_out = || Err(anyhow::anyhow!("X11 connection lost"));
    let attempt = |write: anyhow::Result<()>| {
        let written = write_with_synthetic_focus(|| Ok(()), || write, failing_focus_out)
            .expect("the FocusOut error is kept beside the write, not returned");
        assert!(written.focus_out.is_some());
        synthetic_focus_write_result(written, DeliveryMode::BackgroundPreferred, || {
            ToolResult::text("Typed 5 character(s) (via AT-SPI with focus workaround).")
                .with_structured(type_text_structured("ax", 5, false))
        })
    };
    let warned = |wire: &Value| {
        let text = wire["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Warning: the synthetic FocusOut"), "{text}");
        assert!(wire["structuredContent"]["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("X11 connection lost")));
    };

    // Delivered: still a success, so the caller never writes again.
    let delivered = attempt(Ok(())).expect("a delivered write ends the call");
    assert_ne!(delivered.is_error, Some(true));
    let wire = serde_json::to_value(&delivered).unwrap();
    assert_eq!(wire["structuredContent"]["path"], "ax");
    warned(&wire);

    // Sent and failed: still the unknown outcome, never a plain X11 error.
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "EditableText.InsertText did not answer in time".into(),
    ));
    let unknown = attempt(Err(sent)).expect("input that may have landed ends the call");
    assert_eq!(unknown.is_error, Some(true));
    let wire = serde_json::to_value(&unknown).unwrap();
    assert_eq!(wire["structuredContent"]["effect"], "unverifiable");
    assert_eq!(
        wire["structuredContent"]["delivery"],
        json!({"mode": "unknown"})
    );
    assert!(wire["structuredContent"].get("escalation").is_none());
    warned(&wire);

    // Nothing written: the next route may run.
    assert!(attempt(Err(anyhow::anyhow!("no editable exposed"))).is_none());
}

/// `wayland::type_text_focused`, one call per character when `pacing` is
/// positive. Wayland backends send a whole string in one request, so the
/// default needs no batching here.
fn wayland_focused_paced(text: &str, pacing: crate::input::TypePacing) -> anyhow::Result<()> {
    if pacing.is_batched() {
        return crate::wayland::type_text_focused(text);
    }
    crate::wayland::type_text_focused_paced(text, std::time::Duration::from_millis(pacing.delay_ms))
}

/// Extra call time a paced `type_text` needs on top of [`text_typing_budget`].
fn paced_extra(chars: usize, pacing: crate::input::TypePacing) -> std::time::Duration {
    std::time::Duration::from_millis(pacing.delay_ms.saturating_mul(chars as u64))
}

/// Structured payload for a `type_text` response. Keeps the legacy
/// `path`/`characters`/`verified` fields for back-compat and adds the cross-tool
/// `effect` tri-state. Linux's AT-SPI `insertText` return value acknowledges
/// the method call but does not read the widget value back, so it and every
/// keystroke / XSendEvent / XTest / Wayland rung are `"unverifiable"` (the
/// caller confirms through a separate observation). No escalation is
/// attached to a successful delivery: the public projection renders one as
/// `delivery_failed`, which is wrong for text that landed but was not read
/// back. Mirrors the macOS `type_text` contract.
fn type_text_structured(path: &str, characters: usize, verified: bool) -> Value {
    let s = json!({
        "path": path,
        "characters": characters,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    });
    // No escalation on a successful-but-unverified delivery: the public
    // projection renders a foreground escalation as `delivery_failed`, which
    // made models re-type text that had already landed. Refusals carry their own.
    let _ = verified;
    s
}

/// Structured payload for the Electron/Chromium AX-echo case: the AT-SPI
/// `insertText` rung returned success on a Chromium embedder, but on those
/// surfaces the a11y bridge can accept and echo the write while the renderer
/// never observes it — so a path=="ax" "confirm" is a shim echo, not ground
/// truth. Mirrors the macOS `type_text` `ax_echo_surface` branch: report
/// effect:"unverifiable" + escalation:{recommended:"px"} (a renderer-focus
/// problem — pixel-focus the field, not foreground-activate it).
fn type_text_structured_electron(text_len: usize) -> Value {
    json!({
        "path": "ax",
        "characters": text_len,
        "verified": false,
        "effect": "unverifiable",
        "escalation": {
            "recommended": "px",
            "reason": "Electron/web surface — the AX write was echoed but the \
                       renderer may not have observed it. Confirm via the screenshot; \
                       if it didn't land, re-type with the element px action (pass x,y \
                       to pixel-focus the field, then type)."
        }
    })
}

/// The accessibility write into the token's own element, judged by what the
/// element holds afterwards. `Ok` ends the call: the text arrived, may have
/// arrived, or was accepted and never showed. `Err` when nothing was written.
async fn write_to_token(
    pid: u32,
    token: &TokenElement,
    text: &str,
    delivery: crate::input::delivery::DeliveryMode,
) -> anyhow::Result<ToolResult> {
    let (target, text_at) = (token.clone(), text.to_owned());
    let written = tokio::task::spawn_blocking(move || {
        let before = crate::atspi::read_contents_token(&target);
        crate::atspi::type_into_token(pid, &target, &text_at)?;
        // In the background the person is at work elsewhere all the time.
        let watch = delivery
            .is_foreground()
            .then(crate::input::PersonWatch::start);
        let after = crate::atspi::contents_after_write(&target, before.as_ref(), &text_at, || {
            watch.as_ref().is_some_and(|watch| watch.person_came())
        });
        anyhow::Ok(WriteSeen {
            before,
            after: after.contents,
            still_arriving: after.still_arriving,
            selected: Selected::Nothing,
        })
    })
    .await?;
    match written {
        Ok(seen) => {
            let sent = type_text_ax_result(pid, text.chars().count(), "via targeted AT-SPI");
            // Chromium may show a write its page never got, so there only a
            // text that did not even show says something.
            let echoes = is_chromium_embedder(pid);
            Ok(seen.judge(token, text, sent, echoes))
        }
        // Sent and failed: the text may be in the field. Report that instead
        // of letting a later key route type it twice.
        Err(error) if crate::atspi::input_may_have_landed(&error) => {
            Ok(atspi_text_outcome_unknown(delivery, &error))
        }
        Err(error) => Err(error),
    }
}

/// What the token's element held before and after text was sent to it.
struct WriteSeen {
    before: Option<Contents>,
    after: Option<Contents>,
    still_arriving: bool,
    selected: Selected,
}

impl WriteSeen {
    /// [`Self::compare`], and what became of the text that was selected.
    fn judge(self, token: &TokenElement, text: &str, sent: ToolResult, echoes: bool) -> ToolResult {
        let (selection, note) = match self.selected {
            Selected::Nothing => return self.compare(token, text, sent, echoes),
            Selected::Replaced => ("replaced", "The keys went over the selected text."),
            Selected::Dropped => (
                "dropped",
                "Text was selected, but not by this driver, so the keys went in at the caret \
                 instead of replacing it. Use set_value to replace the whole value.",
            ),
        };
        let mut result = self.compare(token, text, sent, echoes);
        result.structured_content.get_or_insert_with(|| json!({}))["selection"] = json!(selection);
        result
            .content
            .push(cua_driver_core::protocol::Content::text(note.to_owned()));
        result
    }

    /// `sent`, the result of the route that sent `text`, with what the
    /// element shows: confirmed when it holds the text now, an error when its
    /// text is still exactly the old one. Some toolkits answer an
    /// accessibility write with success and drop it, and keys can end up
    /// elsewhere. A password is never quoted.
    fn compare(
        self,
        token: &TokenElement,
        text: &str,
        mut sent: ToolResult,
        echoes: bool,
    ) -> ToolResult {
        let (Some(before), Some(after)) = (self.before, self.after) else {
            return sent;
        };
        if text.is_empty() || sent.is_error == Some(true) {
            return sent;
        }
        if self.still_arriving {
            return text_still_arriving_result(sent);
        }
        let idx = token.index;
        let quote = |held: Option<String>| {
            held.filter(|_| !token.is_password())
                .map(|held| held.chars().take(200).collect::<String>())
        };
        // Without readable text an unchanged element proves nothing: a spin
        // button keeps its number until the text is committed.
        if before.text.is_some() && before == after {
            // Keys can do their work and leave the same text: Return sends a
            // message and empties its field, and a date part is typed over.
            let by_keys = sent
                .structured_content
                .as_ref()
                .is_some_and(|sent| sent["path"] != "ax");
            let may_look_the_same = text.contains(['\n', '\r', '\t']) || after.agrees(text);
            return if by_keys && may_look_the_same {
                sent
            } else {
                text_not_taken_result(idx, sent, quote(token.shown(after)))
            };
        }
        if echoes || token.is_password() {
            return sent;
        }
        let held = after.text.as_ref().map(|(held, _)| held.as_str());
        let has_text = held.is_some_and(|held| held.contains(text));
        let arrived = !text.trim().is_empty()
            && (has_text || after.agrees(text))
            && shows_new_text(&before, &after, text, self.selected);
        let shown = if has_text {
            quote(held.map(str::to_owned))
        } else {
            quote(token.shown(after))
        };
        let Some(shown) = shown else {
            return sent;
        };
        let structured = sent.structured_content.get_or_insert_with(|| json!({}));
        structured["readback"] = json!(shown);
        if !arrived {
            sent.content
                .push(cua_driver_core::protocol::Content::text(format!(
                    "The element reads back '{shown}', which is not its old text with the typed \
                     text added; confirm with get_window_state."
                )));
            return sent;
        }
        structured["verified"] = json!(true);
        structured["effect"] = json!("confirmed");
        let evidence = json!({
            "kind": "value_readback",
            "detail": format!("element [{idx}] reads back the typed text"),
        });
        match structured["evidence"].as_array_mut() {
            Some(items) => items.push(evidence),
            None => structured["evidence"] = json!([evidence]),
        }
        sent.content = vec![cua_driver_core::protocol::Content::text(format!(
            "Typed {} character(s) into element [{idx}]; it reads back '{shown}'.",
            text.chars().count()
        ))];
        sent
    }
}

/// Whether the typed text in `after` is new, and not one that `before` held
/// already beside something else that was typed. An input method can turn the
/// keys of a text it is to compose into other characters, so a text beyond
/// ASCII must be the only change.
fn shows_new_text(before: &Contents, after: &Contents, text: &str, selected: Selected) -> bool {
    // A text that could be read only once says nothing about a change.
    if before.text.is_some() != after.text.is_some() {
        return false;
    }
    let (Some((old, old_len)), Some((new, new_len))) = (&before.text, &after.text) else {
        return true;
    };
    if text.is_ascii() {
        return new.matches(text).count() > old.matches(text).count() || after.agrees(text);
    }
    // Only the start of a long text is read.
    let whole = |text: &str, len: i32| i32::try_from(text.chars().count()) == Ok(len);
    if !whole(old, *old_len) || !whole(new, *new_len) {
        return false;
    }
    // An editor may keep a line break of its own at the end.
    let old = old.trim_end_matches('\n');
    let new = new.trim_end_matches('\n');
    let text = text.trim_end_matches('\n');
    new.char_indices().any(|(at, _)| {
        let Some(end) = new[at..].strip_prefix(text) else {
            return false;
        };
        let start = &new[..at];
        let kept = start.len() + end.len();
        old.starts_with(start)
            && old.ends_with(end)
            && if selected == Selected::Replaced {
                kept < old.len()
            } else {
                kept == old.len()
            }
    })
}

/// The error when all of `sent` went out and the element did not show all of it
/// when the time was up. No refusal, and no success a caller may build on.
fn text_still_arriving_result(sent: ToolResult) -> ToolResult {
    let mut structured = sent.structured_content.unwrap_or_else(|| json!({}));
    structured["code"] = json!("text_still_arriving");
    structured["verified"] = json!(false);
    structured["effect"] = json!("unverifiable");
    ToolResult::error(
        "type_text: all of the text was sent, but the element does not show all of it yet. It may \
         still be coming in, or the element takes only a part. Do not send it again: wait, then \
         read the field.",
    )
    .with_structured(structured)
}

/// The error when the element still holds its old text after `sent`. It may
/// still take the text, so this is no refusal: read before typing again.
fn text_not_taken_result(idx: usize, sent: ToolResult, readback: Option<String>) -> ToolResult {
    let mut structured = sent.structured_content.unwrap_or_else(|| json!({}));
    let by_accessibility = structured["path"] == "ax";
    structured["code"] = json!("delivery_failed");
    structured["verified"] = json!(false);
    structured["effect"] = json!("suspected_noop");
    if let Some(readback) = readback {
        structured["readback"] = json!(readback);
    }
    let mut message = format!(
        "type_text: the text was sent to element [{idx}], but the element still holds what it \
         held before, so the text probably did not arrive. Read the field before typing again."
    );
    if by_accessibility {
        structured["escalation"] = json!({
            "recommended": "foreground",
            "reason": "the element accepted the accessibility write without taking the text; \
                       delivery_mode:\"foreground\" types real keys into it",
        });
        message.push_str(" delivery_mode:\"foreground\" types real keys into it.");
    }
    ToolResult::error(message).with_structured(structured)
}

/// Inside a foreground transaction: focus the token's element, when there is
/// one, and type real keys with `type_keys`. `keys_started` tells a failure
/// before the first key from one after it.
fn type_keys_into(
    pid: u32,
    token: Option<&TokenElement>,
    text: &str,
    keys_started: &std::sync::atomic::AtomicBool,
    person_came: impl Fn() -> bool,
    type_keys: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<WriteSeen> {
    let selected = match token {
        Some(token) => {
            let ours = super::made_selection::made_in(pid);
            crate::atspi::focus_token_for_keys(pid, token, ours)?
        }
        None => Selected::Nothing,
    };
    let before = token.and_then(crate::atspi::read_contents_token);
    keys_started.store(true, std::sync::atomic::Ordering::SeqCst);
    type_keys()?;
    let after = token.map_or_else(Default::default, |token| {
        let replaces = selected == Selected::Replaced;
        crate::atspi::contents_after_keys(token, before.as_ref(), text, replaces, person_came)
    });
    Ok(WriteSeen {
        before,
        after: after.contents,
        still_arriving: after.still_arriving,
        selected,
    })
}

#[cfg(test)]
mod type_text_readback_tests {
    use super::*;
    use crate::atspi::{snapshot::CachedElement, AtspiIdentity, WindowProof};

    fn token(role: &str) -> TokenElement {
        let observed = CachedElement {
            key: 1,
            identity: AtspiIdentity {
                bus_name: ":1.7".into(),
                path: "/text".into(),
                frame_bus_name: ":1.7".into(),
                frame_path: "/window".into(),
            },
            object_ref: None,
            role: role.into(),
            disabled: false,
            in_web_content: false,
            bounds: None,
        };
        TokenElement::new(3, observed, WindowProof::NotRequired)
    }

    fn holds(text: &str) -> Option<Contents> {
        Some(Contents {
            text: Some((text.into(), text.len() as i32)),
            ..Default::default()
        })
    }

    fn judged(
        role: &str,
        text: &str,
        before: Option<Contents>,
        after: Option<Contents>,
    ) -> ToolResult {
        let sent = ToolResult::text("Typed.").with_structured(type_text_structured("ax", 2, false));
        let selected = Selected::Nothing;
        WriteSeen {
            before,
            after,
            still_arriving: false,
            selected,
        }
        .judge(&token(role), text, sent, false)
    }

    #[test]
    fn a_text_still_coming_in_is_neither_confirmed_nor_lost() {
        let sent = ToolResult::text("Typed.").with_structured(type_text_structured("k", 2, false));
        let result = WriteSeen {
            before: holds(""),
            after: holds("hel"),
            still_arriving: true,
            selected: Selected::Nothing,
        }
        .judge(&token("entry"), "hello", sent, false);
        assert_eq!(result.is_error, Some(true));
        let s = result.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert_eq!(s["code"], "text_still_arriving");
    }

    #[test]
    fn typed_text_is_confirmed_only_when_it_shows_after_the_write() {
        let confirmed = judged("entry", "ab", holds("xxyy"), holds("xxabyy"));
        assert_ne!(confirmed.is_error, Some(true));
        let s = confirmed.structured_content.unwrap();
        assert_eq!(s["effect"], "confirmed");
        assert_eq!(s["verified"], true);
        assert_eq!(s["evidence"][0]["kind"], "value_readback");

        let other = judged("entry", "ab", holds("xx"), holds("zz"));
        assert_ne!(other.is_error, Some(true));
        let s = other.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert_eq!(s["readback"], "zz");

        for blind in [
            judged("entry", "ab", None, holds("ab")),
            judged("entry", "ab", holds("x"), None),
        ] {
            assert_eq!(blind.structured_content.unwrap()["effect"], "unverifiable");
        }
    }

    #[test]
    fn a_text_read_only_once_never_confirms_what_was_there_already() {
        let three = |text: Option<&str>| {
            Some(Contents {
                number: Some("3.0".into()),
                text: text.map(|text| (text.into(), text.len() as i32)),
                ..Default::default()
            })
        };
        for (before, after) in [(None, Some("3")), (Some("3"), None)] {
            let result = judged("spin button", "3", three(before), three(after));
            assert_ne!(result.is_error, Some(true));
            assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
        }
    }

    #[test]
    fn a_write_that_leaves_the_old_text_is_an_error_even_if_it_was_there_already() {
        for old in ["", "zz", "ab"] {
            let dropped = judged("entry", "ab", holds(old), holds(old));
            assert_eq!(dropped.is_error, Some(true), "{old}");
            let s = dropped.structured_content.unwrap();
            assert_eq!(s["code"], "delivery_failed");
            assert_eq!(s["effect"], "suspected_noop");
            assert_eq!(s["escalation"]["recommended"], "foreground");
        }
    }

    #[test]
    fn keys_that_leave_the_same_text_are_a_failure_only_when_it_should_differ() {
        let typed = |text: &str, held: &str| {
            let sent = ToolResult::text("Typed.").with_structured(type_text_structured(
                "key_events_fg",
                2,
                false,
            ));
            let (before, after) = (holds(held), holds(held));
            let selected = Selected::Nothing;
            WriteSeen {
                before,
                after,
                still_arriving: false,
                selected,
            }
            .judge(&token("entry"), text, sent, false)
        };
        for (text, held) in [("hello\n", ""), ("\t", "ab"), ("05", "05")] {
            let same = typed(text, held);
            assert_ne!(same.is_error, Some(true), "{text:?}");
            let s = same.structured_content.unwrap();
            assert_eq!(s["effect"], "unverifiable", "{text:?}");
        }
        let lost = typed("hello", "");
        assert_eq!(lost.is_error, Some(true));
        let s = lost.structured_content.unwrap();
        assert_eq!(s["code"], "delivery_failed");
        // The keys were the foreground already.
        assert!(s.get("escalation").is_none(), "{s}");
    }

    #[test]
    fn a_spin_button_that_waits_for_the_commit_is_no_failure() {
        let number = |number: &str, text: Option<&str>| {
            Some(Contents {
                number: Some(number.into()),
                text: text.map(|text| (text.into(), text.len() as i32)),
                ..Default::default()
            })
        };
        let waiting = judged(
            "spin button",
            "-40",
            number("0.0", Some("0")),
            number("0.0", Some("-40")),
        );
        assert_eq!(waiting.structured_content.unwrap()["effect"], "confirmed");
        // Its text cannot be read: the old number proves nothing.
        let unread = judged(
            "spin button",
            "-40",
            number("0.0", None),
            number("0.0", None),
        );
        assert_ne!(unread.is_error, Some(true));
        assert_eq!(unread.structured_content.unwrap()["effect"], "unverifiable");
    }

    #[test]
    fn a_selection_that_was_there_before_is_accounted_for() {
        for (selected, says) in [
            (Selected::Replaced, "replaced"),
            (Selected::Dropped, "dropped"),
        ] {
            let sent =
                ToolResult::text("Typed.").with_structured(json!({ "path": "key_events_fg" }));
            let (before, after) = (holds("old"), holds("old new"));
            let seen = WriteSeen {
                before,
                after,
                still_arriving: false,
                selected,
            };
            let s = seen
                .judge(&token("entry"), " new", sent, false)
                .structured_content
                .unwrap();
            assert_eq!(
                (&s["selection"], &s["effect"]),
                (&json!(says), &json!("confirmed"))
            );
        }
    }

    #[test]
    fn other_characters_than_the_typed_ones_are_never_confirmed() {
        let effect = |text: &str, old: &str, new: &str, selected| {
            let sent =
                ToolResult::text("Typed.").with_structured(type_text_structured("k", 2, false));
            let count = |held: &str| {
                Some(Contents {
                    text: Some((held.into(), held.chars().count() as i32)),
                    ..Default::default()
                })
            };
            WriteSeen {
                before: count(old),
                after: count(new),
                still_arriving: false,
                selected,
            }
            .judge(&token("entry"), text, sent, false)
            .structured_content
            .unwrap()["effect"]
                .clone()
        };
        use Selected::{Dropped, Nothing, Replaced};
        for (text, old, new, selected) in [
            ("\u{4f60}\u{597d}", "", "\u{4f60}\u{597d}", Nothing),
            ("\u{4f60}\u{597d}", "ab", "a\u{4f60}\u{597d}b", Nothing),
            ("\u{4f60}", "\u{4f60}", "\u{4f60}\u{4f60}", Dropped),
            ("\u{e9}", "abc", "\u{e9}c", Replaced),
            ("\u{4f60}", "", "\u{4f60}\n", Nothing),
            ("ab", "ab", "abab", Nothing),
        ] {
            assert_eq!(effect(text, old, new, selected), "confirmed", "{old} {new}");
        }
        for (text, old, new, selected) in [
            // It was there before, and the keys became something else.
            ("\u{4f60}", "\u{4f60}", "\u{4f60}ni", Nothing),
            ("ab", "ab", "abx", Nothing),
            // Something came with it, or went.
            ("\u{4f60}", "", "\u{4f60}x", Nothing),
            ("\u{4f60}", "abc", "\u{4f60}", Nothing),
            ("\u{4f60}\u{597d}", "", "\u{4f60}", Nothing),
        ] {
            assert_eq!(
                effect(text, old, new, selected),
                "unverifiable",
                "{old} {new}"
            );
        }
    }

    #[tokio::test]
    async fn keys_only_is_listed_and_refused_in_the_background() {
        let tool = TypeTextTool {
            state: ToolState::new(),
        };
        assert!(tool.def().input_schema["properties"]["keys_only"].is_object());
        let args = json!({ "pid": 1, "text": "a", "keys_only": true });
        let refused = tool.invoke(args).await;
        assert_eq!(
            refused.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
    }

    #[test]
    fn a_password_is_never_quoted() {
        for (before, after) in [("", "secret"), ("secret", "secret")] {
            let result = judged("password text", "secret", holds(before), holds(after));
            let wire = serde_json::to_string(&result).unwrap();
            assert!(!wire.contains("secret"), "{wire}");
        }
    }
}

/// Build the success `ToolResult` for an AT-SPI insert. The EditableText
/// method's boolean is a delivery acknowledgement, not a fresh value readback,
/// so native widgets remain `unverifiable`. Chromium embedders additionally
/// recommend the pixel rung because their accessibility bridge can acknowledge
/// a write the renderer never observes.
fn type_text_ax_result(pid: u32, text_len: usize, route: &str) -> ToolResult {
    if is_chromium_embedder(pid) {
        return ToolResult::text(format!(
            "📨 Sent (unverified) {text_len} character(s) ({route}). — Electron/web \
             surface: the AX layer accepts and echoes the write but the renderer may \
             not have observed it, so the driver cannot confirm via AX. Verify via the \
             screenshot; if it didn't land, re-type with the px form (pass x,y to \
             pixel-focus the field)."
        ))
        .with_structured(type_text_structured_electron(text_len));
    }
    ToolResult::text(format!("Typed {text_len} character(s) ({route})."))
        .with_structured(type_text_structured("ax", text_len, false))
}

/// Whether a foreground attempt failed before its first key: it never got to
/// them, or the error itself says that nothing was typed.
fn no_key_was_sent(keys_started: &std::sync::atomic::AtomicBool, error: &anyhow::Error) -> bool {
    !keys_started.load(std::sync::atomic::Ordering::SeqCst)
        || format!("{error:#}").ends_with(crate::wayland::NOTHING_TYPED)
        || format!("{error:#}").contains("typed 0 of ")
}

/// How [`crate::input`] says that a character found no keycode to borrow.
const NO_SPARE_KEYCODE: &str = "no spare keycode";

/// A text refused before its first key, for want of a free keycode.
fn no_spare_keycode_result(error: &anyhow::Error) -> ToolResult {
    let detail = format!("{error:#}");
    ToolResult::error(format!("{detail}. No key was sent.")).with_structured(json!({
        "code": "no_spare_keycode",
        "detail": detail,
        "effect": "none",
    }))
}

/// The error of a text whose keys had started: part of it may be there, so
/// this never says that nothing happened, whatever the error itself is about.
fn keys_failed_result(error: anyhow::Error) -> ToolResult {
    if let Some(stopped) = error.downcast_ref::<crate::input::StoppedForPerson>() {
        return super::impl_::stopped_for_person_result(stopped);
    }
    let text = format!(
        "{error:#}. Part of the text may be typed. Read the field back (get_window_state) \
         before typing again."
    );
    let structured = json!({
        "code": crate::input::foreground::error_code(&error).unwrap_or("delivery_failed"),
        "detail": format!("{error:#}"),
        "effect": "unverifiable",
        "dispatched": true,
    });
    ToolResult::error(text).with_structured(structured)
}

#[cfg(test)]
#[test]
fn a_text_that_stopped_halfway_never_counts_as_not_sent() {
    let started = std::sync::atomic::AtomicBool::new(true);
    for (error, sent) in [
        ("typed 3 of 9 characters: the keyboard layout changed", true),
        (
            "typed 10 of 10 characters: the app did not confirm reading the last keys",
            true,
        ),
        (
            "foreground_timeout: the call ran out of time, so no further input was sent",
            true,
        ),
        ("typed 0 of 9 characters: no spare keycode available", false),
    ] {
        let error = anyhow::anyhow!(error);
        assert_eq!(no_key_was_sent(&started, &error), !sent, "{error}");
        if sent {
            let result = keys_failed_result(error);
            assert_eq!(result.is_error, Some(true));
            assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
        }
    }
}

/// Firefox and its relatives map the Gecko library.
fn is_gecko_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps")).is_ok_and(|maps| maps.contains("libxul.so"))
}

/// Qt5 maps its own GUI library; only then is the synthetic-FocusIn bridge
/// workaround in `type_text` worth two extra AT-SPI walks.
fn is_qt5_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|maps| maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"))
        .unwrap_or(false)
}

#[cfg(test)]
#[test]
fn type_text_routes_isolated_background_before_generic_wayland_refusal() {
    let source = include_str!("type_text.rs");
    let invoke = source
        .rsplit_once("impl Tool for TypeTextTool {")
        .unwrap()
        .1
        .split_once("async fn invoke")
        .unwrap()
        .1;
    let isolated = invoke
        .find("isolated_hyprland_background(delivery)")
        .expect("type_text must select isolated Hyprland background delivery");
    let generic = invoke
        .find("unavailable_wayland_focused_input_background")
        .expect("type_text must retain the generic Wayland refusal");
    assert!(
        isolated < generic,
        "the plugin route must run before the generic focused-input refusal"
    );
    assert!(invoke.contains("execute_background_text"));
}

// ── type_text ─────────────────────────────────────────────────────────────────

pub struct TypeTextTool {
    pub(crate) state: Arc<ToolState>,
}
static TYPE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for TypeTextTool {
    fn def(&self) -> &ToolDef {
        TYPE_DEF.get_or_init(|| ToolDef {
            name: "type_text".into(),
            description: "Type text to a window via XSendEvent (KeyPress/KeyRelease). No focus steal.".into(),
            input_schema: json!({
                "type":"object","required":["text"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Omit with scope \"desktop\" to type into the focused application."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y; optional with element_token (the token carries it)."},
                    "text":{"type":"string","description":"Text to type."},
                    "delay_ms":{"type":"integer","minimum":0,"maximum":200,"description":"Milliseconds between characters. Default 0 sends batched key events (up to 16 per batch; Return and Tab stay real key presses). A positive value sends one key per character with this pause, for debounced search boxes and autocomplete."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Pixel X of the field to type into — the element px action form. Pass x,y (no element_token) and the tool pixel-clicks there to establish real renderer focus, then types. Use for Chromium/Electron inputs the AX path can't reach. Window-local pixels of the target window's own get_window_state screenshot by default (same convention as click); for get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\") — a bare pid+x/y is otherwise misinterpreted as window-local and can focus the wrong widget."},
                    "y":{"type":"number","description":"Pixel Y of the field (see x)."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Use \"desktop\" with no pid to type into the focused application. Default \"window\"."},
                    "coordinate_frame": coordinate_frame_schema(),
                    "keys_only":{"type":"boolean","description":"Send the text as real key events or not at all, never as an accessibility write, which some applications accept and drop. Needs delivery_mode \"foreground\". Characters the keyboard map lacks borrow unused keycodes, which go back when the call ends, also when it is cancelled or times out. Default false."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pacing = crate::input::TypePacing::from_args(&args);
        if (args.opt_str("scope").as_deref() == Some("desktop")
            || coordinate_frame_is_desktop(&args))
            && args.get("pid").is_none()
        {
            let input = match parse_typed_projection::<TypeTextInput>("type_text", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let text =
                cua_driver_core::text_sanitize::strip_trailing_agent_protocol_tags(&input.text)
                    .into_owned();
            position_named_session_keyboard_cursor(&self.state, &args, 0, 0, None, None, false)
                .await;
            let wayland = crate::wayland::is_wayland();
            let path = if wayland { "wayland_focused" } else { "xtest" };
            let result = spawn_blocking_bounded(
                "desktop type_text",
                text_typing_budget(&text) + paced_extra(text.chars().count(), pacing),
                move || {
                    if wayland {
                        wayland_focused_paced(&text, pacing)
                    } else {
                        let watch = crate::input::PersonWatch::start();
                        crate::input::send_type_text_in_front(&text, pacing, &watch)
                    }
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text("Typed text into the focused desktop application.")
                    .with_structured(
                        json!({"scope":"desktop","path":path,"effect":"unverifiable"}),
                    ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let mut pid = args.u64_or("pid", 0) as u32;
        let text_raw = match args.require_str("text") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Strip trailing agent-protocol closing tags — see
        // cua_driver_core::text_sanitize docs for rationale.
        let text = cua_driver_core::text_sanitize::strip_trailing_agent_protocol_tags(&text_raw)
            .into_owned();
        let keys_only = args.bool_or("keys_only", false);
        if keys_only && !crate::input::delivery::DeliveryMode::from_args(&args).is_foreground() {
            return ToolResult::error(
                "type_text: keys_only needs delivery_mode \"foreground\". No input was sent.",
            )
            .with_structured(json!({ "code": "invalid_arguments", "effect": "none" }));
        }
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let token = match prove_token_element(pid, &resolved, "type_text").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = refuse_if_disabled(pid, &resolved, "type_text").await {
            return refusal;
        }
        let (resolved_elem_idx, resolved_window_id) = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element {
                element_index,
                window_id,
                ..
            } => (Some(*element_index), Some(*window_id)),
            cua_driver_core::element_token::ResolvedElement::None => (None, None),
        };
        let xid_opt = resolved_window_id.or(args.opt_u64("window_id"));

        // Resolve XID: use window_id if given, else first window for pid.
        let xid = match xid_opt {
            Some(x) => x,
            None => {
                let windows = tokio::task::spawn_blocking(move || {
                    crate::x11::list_windows(if pid == 0 { None } else { Some(pid) })
                })
                .await
                .unwrap_or_default();
                // pid omitted: the keys go to the active window, like a
                // physical keyboard would, and the action adopts its pid.
                let chosen = if pid == 0 {
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active && w.pid.is_some())
                        .or_else(|| windows.iter().find(|w| w.is_on_screen && w.pid.is_some()))
                } else {
                    // The pid's active window, else its largest on-screen
                    // toplevel: LibreOffice and GIMP own hidden/utility
                    // toplevels that a plain `first()` could pick, and an
                    // unmapped window cannot take the virtual keyboard focus.
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active)
                        .or_else(|| {
                            windows
                                .iter()
                                .filter(|w| w.is_on_screen)
                                .max_by_key(|w| u64::from(w.width) * u64::from(w.height))
                        })
                        .or_else(|| windows.first())
                };
                match chosen {
                    Some(w) => {
                        if pid == 0 {
                            pid = w.pid.unwrap_or(0);
                        }
                        w.xid
                    }
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };
        let delivery = crate::input::delivery::DeliveryMode::from_args(&args);
        if isolated_hyprland_background(delivery)
            && resolved_elem_idx.is_none()
            && args.get("x").is_none()
            && args.get("y").is_none()
        {
            if xid_opt.is_none() {
                return isolated_hyprland_refusal(
                    "an exact window_id is required for isolated text",
                );
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return isolated_hyprland_refusal("background text must not be empty"),
                Err(error) => return isolated_hyprland_refusal(error.to_string()),
            }
            position_named_session_keyboard_cursor(&self.state, &args, pid, xid, None, None, true)
                .await;
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_background_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(refusal) => return refusal,
                };
            return match dispatch.await {
                Ok(result) => isolated_hyprland_result(result),
                Err(error) => isolated_hyprland_task_error(error, false),
            };
        }
        if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
            return refusal;
        }
        if resolved_elem_idx.is_none() {
            if let Some(refusal) = unavailable_wayland_focused_input_background(delivery, true) {
                return refusal;
            }
        }

        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() != py.is_some() {
            return invalid_pointer_arguments(
                "type_text",
                "x and y must be passed together (a pixel focus point), or neither",
            );
        }
        if px.is_some() && resolved_elem_idx.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to type_text, not both.",
            );
        }

        if hyprland_foreground(delivery) {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            // Native editables retain their verifiable, addressed AT-SPI route.
            if !is_chromium_embedder(pid) && !is_webkitgtk_embedder(pid) {
                if let Some(element) = token.clone().filter(|_| !keys_only) {
                    if let Ok(result) = write_to_token(pid, &element, &text, delivery).await {
                        position_named_session_keyboard_cursor(
                            &self.state,
                            &args,
                            pid,
                            xid,
                            token.clone(),
                            None,
                            true,
                        )
                        .await;
                        return result;
                    }
                }
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return foreground_hyprland_refusal("foreground text must not be empty"),
                Err(error) => return foreground_hyprland_refusal(error.to_string()),
            }
            if let Err(error) =
                focus_hyprland_foreground(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            if named_session_cursor_key(&args).is_some() {
                if px.is_none() {
                    position_named_session_keyboard_cursor(
                        &self.state,
                        &args,
                        pid,
                        xid,
                        token.clone(),
                        None,
                        true,
                    )
                    .await;
                }
            } else {
                announce_keyboard_target(&args, pid, xid, token.clone(), px.zip(py)).await;
            }
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_foreground_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(_) => {
                        return foreground_hyprland_refusal(
                            "authenticated admitted lifecycle required",
                        )
                    }
                };
            return hyprland_input_result(
                match dispatch.await {
                    Ok(result) => result,
                    Err(error) => Err(crate::wayland::hyprland_input::unknown_dispatch(
                        error.into(),
                        0,
                    )),
                },
                true,
            );
        }

        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            px.zip(py),
            true,
        )
        .await;

        let text_len = text.chars().count();
        // Native toolkit editables have a stronger focus-free route than raw
        // compositor keyboard injection. Keep Chromium/WebKit on real key events
        // because their accessibility bridges may echo a write that never reaches
        // renderer-owned state.
        if let Some(element) = token.clone().filter(|_| {
            crate::wayland::is_inject_mode()
                && !keys_only
                && !is_chromium_embedder(pid)
                && !is_webkitgtk_embedder(pid)
        }) {
            if let Ok(result) = write_to_token(pid, &element, &text, delivery).await {
                return result;
            }
        }
        // The private nested compositor can target the owning Wayland client
        // directly. Establish widget-local focus first, without changing the
        // compositor's focused toplevel, so keys reach the addressed control.
        if crate::wayland::is_inject_mode() {
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            let text_w = text.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::wayland::inject_type_text(pid, xid, &text_w)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (focus-free via cua-compositor)."
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // ── px form: focus by pixel-click, then type into the now-focused element ──
        // Pass x,y (no element_token) for an *element px action*: pixel-click
        // the field to give the renderer the real keyboard focus the AT-SPI path
        // can't, then fall through to the focused-element type path below (it
        // escalates AT-SPI → key events and lands once focused). Reuses ClickTool's
        // exact coordinate translation + delivery_mode.
        if let (Some(cx), Some(cy)) = (px, py) {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
            let from_zoom = args.bool_or("from_zoom", false);
            if let Err(e) = focus_by_pixel(
                &self.state,
                pid,
                Some(xid),
                (cx, cy),
                delivery.is_foreground(),
                &args,
                from_zoom,
            )
            .await
            {
                return e;
            }
            // resolved_elem_idx stays None → the type path below writes to the now-
            // focused element via the background key / AT-SPI rung.
        }

        if resolved_elem_idx.is_some() {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
        }

        // Renderer EditableText writes can update the accessible value without
        // emitting the DOM input event. For an explicit foreground request on
        // native Wayland, focus the named field and send real keyboard input so
        // Chromium/WebKit observe the same event sequence as a user.
        if delivery.is_foreground()
            && crate::wayland::is_wayland()
            && (is_chromium_embedder(pid) || is_webkitgtk_embedder(pid))
        {
            if let Some(element) = token.clone() {
                let idx = element.index;
                let text_w = text.clone();
                let result = spawn_blocking_bounded(
                    "type_text",
                    text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                    move || {
                        crate::interaction::with_target_foreground(
                            pid,
                            xid,
                            crate::interaction::session_policy().typing,
                            || {
                                if !crate::atspi::focus_token(pid, &element)? {
                                    anyhow::bail!(
                                    "AT-SPI Component.GrabFocus returned false for element {idx}"
                                );
                                }
                                wayland_focused_paced(&text_w, pacing)
                            },
                        )
                    },
                )
                .await;
                return match result {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "Typed {text_len} character(s) (via Wayland virtual-keyboard)."
                    ))
                    .with_structured(type_text_structured(
                        "key_events",
                        text_len,
                        false,
                    )),
                    Ok(Err(error)) => stale_observed_element("type_text", idx, &error)
                        .unwrap_or_else(|| ToolResult::error(error.to_string())),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }
        }

        // The foreground is for what the focus-free write below cannot do:
        // Firefox answers that write with success and keeps its old text. On
        // Wayland real keys can need the user's consent, so there the native
        // toolkits, which do take the write, keep it.
        let keys_first = delivery.is_foreground()
            && (keys_only || !crate::wayland::is_wayland() || is_gecko_process(pid));

        // AX addressing names one exact editable. Try this focus-free route
        // before native Wayland keyboard injection, which can only target the
        // compositor's globally focused surface.
        if let Some(element) = token.as_ref().filter(|_| !keys_first) {
            match write_to_token(pid, element, &text, delivery).await {
                Ok(result) => return result,
                Err(error) => {
                    // The observed object is gone: nothing was written to it.
                    if let Some(stale) = stale_observed_element("type_text", element.index, &error)
                    {
                        return stale;
                    }
                    // A field that declined the text gets no second write: the
                    // routes below look for a field of their own. A terminal
                    // still takes it without any field.
                    if !delivery.is_foreground()
                        && (crate::wayland::is_wayland()
                            || crate::atspi::insert_was_declined(&error)
                                && !is_terminal_process(pid))
                    {
                        return crate::input::delivery::background_unavailable_error(
                            crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                        );
                    }
                }
            }
        }

        // Native Wayland: keys go to the *focused* surface (no pid/window
        // targeting in the protocol). Type via the virtual-keyboard tool; pair
        // with a prior `click`/`activate` to focus the intended window.
        if crate::wayland::is_wayland() {
            if !delivery.is_foreground() {
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            }
            let text_w = text.clone();
            let element = token.clone();
            let keys_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let started = keys_started.clone();
            let result = spawn_blocking_bounded(
                "type_text",
                text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                move || {
                    crate::interaction::with_target_foreground(
                        pid,
                        xid,
                        crate::interaction::session_policy().typing,
                        || {
                            type_keys_into(
                                pid,
                                element.as_ref(),
                                &text_w,
                                &started,
                                || false,
                                || wayland_focused_paced(&text_w, pacing),
                            )
                        },
                    )
                },
            )
            .await;
            if let (Some(element), Ok(Err(error))) = (&token, &result) {
                if keys_first && !keys_only && no_key_was_sent(&keys_started, error) {
                    if let Ok(written) = write_to_token(pid, element, &text, delivery).await {
                        return written;
                    }
                }
            }
            return match result {
                Ok(Ok(seen)) => {
                    let sent = ToolResult::text(format!(
                        "Typed {text_len} character(s) (via Wayland virtual-keyboard)."
                    ))
                    .with_structured(type_text_structured(
                        "key_events",
                        text_len,
                        false,
                    ));
                    match &token {
                        Some(token) => seen.judge(token, &text, sent, false),
                        None => sent,
                    }
                }
                Ok(Err(e)) if !no_key_was_sent(&keys_started, &e) => keys_failed_result(e),
                Ok(Err(e)) => resolved_elem_idx
                    .and_then(|idx| stale_observed_element("type_text", idx, &e))
                    .unwrap_or_else(|| ToolResult::error(e.to_string())),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Terminal short-circuit: when the target window's WM_CLASS marks it
        // as a terminal emulator (Ghostty / Alacritty / kitty / …), skip the
        // AT-SPI path entirely. Terminals expose an editable text area that
        // AT-SPI `insertText` would aim at, but the write never reaches the
        // pty, so the user sees "type acknowledged but nothing appeared".
        // Try pty-master injection first (most reliable), then XTest key
        // synthesis. Either way the structured response reports
        // `path: "key_events"` so callers can verify the route taken.
        let pid_is_terminal = is_terminal_process(pid);
        let wm_class_is_terminal =
            tokio::task::spawn_blocking(move || crate::terminal::is_terminal_window(xid))
                .await
                .unwrap_or(false);
        if pid_is_terminal || wm_class_is_terminal {
            let text_len = text.chars().count();
            let text_t = text.clone();
            let foreground = delivery.is_foreground();
            let cursor_id = resolve_cursor_key(&args);
            let result = spawn_blocking_bounded(
                "type_text terminal",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || -> anyhow::Result<(&'static str, Option<crate::input::KeyboardDeliveryReport>)> {
                // pty-master injection is preferred — it skips the X event
                // queue entirely. Falls through to key events if the terminal
                // isn't reachable that way (descendant pty unresolvable).
                if inject_terminal_input(pid, xid, &text_t)? {
                    return Ok(("pty", None));
                }
                if foreground {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::pointer().typing(&text_t),
                        crate::interaction::session_policy().typing,
                        || {
                            let watch = crate::input::PersonWatch::start();
                            crate::input::send_type_text_in_front(&text_t, pacing, &watch)
                        },
                    )
                    .map(|(value, _report)| value)?;
                    return Ok(("key_events_fg", None));
                }
                // Background: real key events through the XI2 virtual master
                // keyboard (xterm/gnome-terminal accept them like physical input).
                match background_text_route(&cursor_id, pid, xid, &text_t, pacing)? {
                    Some(KeyRoute::Mpx(report)) => Ok((crate::input::MPX_UINPUT_PATH, Some(report))),
                    _ => Ok(("background_unavailable", None)),
                }
            })
            .await;
            return match result {
                Ok(Ok(("background_unavailable", _))) => background_keyboard_refusal(atspi_up()),
                Ok(Ok((_, Some(report)))) => type_text_mpx_result(text_len, report),
                Ok(Ok((path, None))) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (terminal emulator: pty/XTest key events)."
                ))
                .with_structured(type_text_structured(path, text_len, false)),
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        // A plain GTK or Qt field takes the whole text in one write, addressed
        // to it. Keys go one by one to whatever has the focus: when the person
        // presses Tab between two of them, one more can reach the next field.
        // Web pages, Firefox and terminals do not take such a write, and it
        // does not replace what is selected, so those get keys.
        if delivery.is_foreground() && !keys_only {
            if let Some(element) = token.clone() {
                let text_at = text.clone();
                let at_once = tokio::task::spawn_blocking(move || {
                    let made = super::made_selection::made_in(pid);
                    !is_gecko_process(pid)
                        && !is_chromium_embedder(pid)
                        && !is_webkitgtk_embedder(pid)
                        && crate::atspi::takes_text_at_once(&element, &text_at, made)
                })
                .await
                .unwrap_or(false);
                if let (true, Some(element)) = (at_once, &token) {
                    // An error says that nothing was written: the keys are left.
                    if let Ok(written) = write_to_token(pid, element, &text, delivery).await {
                        return written;
                    }
                }
            }
        }
        // Foreground means the caller explicitly permits activation: behave like
        // a user. Activate the window and confirm it holds the input focus,
        // GrabFocus the indexed element when one was given, then type REAL key
        // events via XTest. The AT-SPI EditableText probes below are skipped on
        // purpose: on large trees (LibreOffice) they stall for the full bus
        // timeout, Chromium/WebKitGTK echo them without the renderer seeing the
        // input, and for a spreadsheet cell / canvas they would target the
        // wrong widget anyway. The whole transaction is deadline-bounded.
        if delivery.is_foreground() {
            let text_f = text.clone();
            let element = token.clone();
            let keys_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let started = keys_started.clone();
            let result = spawn_blocking_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard().typing(&text_f),
                        crate::interaction::session_policy().typing,
                        || {
                            // From before the element gets the focus: a Tab
                            // right after that counts too.
                            let watch = crate::input::PersonWatch::start();
                            type_keys_into(
                                pid,
                                element.as_ref(),
                                &text_f,
                                &started,
                                || watch.person_came(),
                                || crate::input::send_type_text_in_front(&text_f, pacing, &watch),
                            )
                        },
                    )
                },
            )
            .await;
            // The window or the element did not take the focus: the element
            // can still take the text through accessibility. Not when the
            // person came: the text waits for them, whichever way it goes.
            if let (Some(element), Ok(Err(error))) = (&token, &result) {
                if !keys_only
                    && !error.is::<crate::input::StoppedForPerson>()
                    && no_key_was_sent(&keys_started, error)
                {
                    if let Ok(written) = write_to_token(pid, element, &text, delivery).await {
                        return written;
                    }
                }
            }
            return match result {
                Ok(Ok((seen, report))) => {
                    let mut extra = serde_json::Map::new();
                    extra.insert("characters".into(), json!(text_len));
                    let sent = ToolResult::text(format!(
                        "Typed {text_len} character(s) as real key events \
                         (delivery_mode=foreground, focus_after={}); not verified — \
                         confirm with a screenshot.{}",
                        report.focus_after.as_str(),
                        report.focus_note()
                    ))
                    .with_structured(foreground_structured(
                        "key_events_fg",
                        report,
                        extra,
                    ));
                    match &token {
                        Some(token) => seen.judge(token, &text, sent, is_chromium_embedder(pid)),
                        None => sent,
                    }
                }
                Ok(Err(e)) if !no_key_was_sent(&keys_started, &e) => keys_failed_result(e),
                Ok(Err(e)) if format!("{e:#}").contains(NO_SPARE_KEYCODE) => {
                    no_spare_keycode_result(&e)
                }
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // With a focus-free real keyboard available, type where the widget
        // focus is — exactly what a physical keyboard does after the click that
        // focused the field. The blind AT-SPI editable search below can pick a
        // different editable of the app (it "succeeded" into GIMP's wrong entry
        // and VS Code's search box); it stays as the fallback for hosts without
        // the MPX route and for explicit element targets.
        if !delivery.is_foreground()
            && resolved_elem_idx.is_none()
            && crate::input::real_keyboard_input_available()
        {
            let text_b = text.clone();
            let cursor_id = resolve_cursor_key(&args);
            let result = spawn_blocking_bounded(
                "background type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || background_text_route(&cursor_id, pid, xid, &text_b, pacing),
            )
            .await;
            match result {
                Ok(Ok(Some(KeyRoute::Mpx(report)))) => {
                    return type_text_mpx_result(text_len, report)
                }
                Ok(Err(e)) => return input_error_result(e),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
                Ok(Ok(_)) => {}
            }
        }

        // Prefer the focused widget — the element the user just clicked. If a
        // NON-editable input holds keyboard focus (a spreadsheet cell, a
        // terminal, a canvas), the focus-free AT-SPI editable search below would
        // grab the wrong field (e.g. gnumeric's name box instead of the selected
        // cell, or skip a terminal entirely), so synth-type into the focused
        // widget instead: terminals via pty injection, everything else via
        // XSendEvent to the focused window. A focused *editable* (Some(true)) or
        // nothing focused (None) falls through to the existing AT-SPI-first flow.
        let focus_kind = tokio::task::spawn_blocking(move || {
            crate::atspi::focused_is_editable(pid).ok().flatten()
        })
        .await
        .ok()
        .flatten();
        if focus_kind == Some(false) {
            if !delivery.is_foreground() {
                // A spreadsheet cell / canvas / terminal holds the widget focus:
                // real key events aimed at this window are the only thing that
                // types there. The XI2 virtual master keyboard delivers them
                // without touching the user's focus; terminals take the pty.
                let text_b = text.clone();
                let cursor_id = resolve_cursor_key(&args);
                let result = spawn_blocking_bounded(
                    "background type_text",
                    text_typing_budget(&text) + paced_extra(text_len, pacing),
                    move || -> anyhow::Result<Option<KeyRoute>> {
                        if inject_terminal_input(pid, xid, &text_b)? {
                            return Ok(Some(KeyRoute::Terminal));
                        }
                        background_text_route(&cursor_id, pid, xid, &text_b, pacing)
                    },
                )
                .await;
                return match result {
                    Ok(Ok(Some(KeyRoute::Terminal))) => ToolResult::text(format!(
                        "Typed {text_len} character(s) into the focused terminal (pty)."
                    ))
                    .with_structured(type_text_structured("key_events", text_len, false)),
                    Ok(Ok(Some(KeyRoute::Mpx(report)))) => type_text_mpx_result(text_len, report),
                    Ok(Ok(_)) => background_keyboard_refusal(atspi_up()),
                    Ok(Err(e)) => input_error_result(e),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }
            let text_f = text.clone();
            let result = spawn_blocking_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                move || {
                    if inject_terminal_input(pid, xid, &text_f)? {
                        return Ok(());
                    }
                    // XTest (real input to the focused window), NOT XSendEvent: GTK/Qt
                    // drop synthetic key events, so a spreadsheet cell / canvas would
                    // stay empty. The click that gave this widget focus already put it
                    // under the X input focus, so XTest-to-focus lands correctly.
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::pointer().typing(&text_f),
                        crate::interaction::session_policy().typing,
                        || {
                            let watch = crate::input::PersonWatch::start();
                            crate::input::send_type_text_in_front(&text_f, pacing, &watch)
                        },
                    )
                    .map(|(value, _report)| value)
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Typed {text_len} character(s) into the focused widget."
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => input_error_result(e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Try AT-SPI EditableText first (focus-free, works for Qt6/GTK4).
        let text_clone = text.clone();
        let atspi_result =
            tokio::task::spawn_blocking(move || crate::atspi::type_into_editable(pid, &text_clone))
                .await;

        match atspi_result {
            Ok(Ok(())) => {
                // AT-SPI succeeded — focus-free typing worked (Qt6, GTK4, etc.)!
                // Electron/Chromium can echo this write without the renderer
                // observing it, so the confirm is suppressed there (mirrors macOS).
                return type_text_ax_result(pid, text_len, "via AT-SPI");
            }
            Ok(Err(error)) if crate::atspi::input_may_have_landed(&error) => {
                return atspi_text_outcome_unknown(delivery, &error);
            }
            _ => {
                // AT-SPI failed (no editable exposed). Qt5 doesn't expose widgets
                // when unfocused, so try the synthetic-focus workaround.
            }
        }

        // Qt5 workaround: send synthetic FocusIn to make Qt5's AT-SPI bridge
        // expose the widget tree, type via AT-SPI, then send FocusOut.
        // This doesn't change the X11 active window, so the test's focus check passes.
        let text_clone2 = text.clone();
        let qt5_result = spawn_blocking_bounded(
            "Qt5 type_text",
            text_typing_budget(&text) + paced_extra(text_len, pacing),
            move || {
                if !is_qt5_process(pid) {
                    anyhow::bail!("not a Qt5 process; synthetic-FocusIn bridge workaround skipped");
                }
                write_with_synthetic_focus(
                    || crate::input::send_focus_in(xid),
                    // Try AT-SPI again now that widgets should be exposed
                    || crate::atspi::type_into_editable(pid, &text_clone2),
                    || crate::input::send_focus_out(xid),
                )
            },
        )
        .await;

        if let Ok(Ok(written)) = qt5_result {
            if let Some(result) = synthetic_focus_write_result(written, delivery, || {
                type_text_ax_result(pid, text_len, "via AT-SPI with focus workaround")
            }) {
                return result;
            }
            // AT-SPI still didn't work. Fall back to X11 XSendEvent.
        }

        // Track which path the final fallback chain took, so the
        // structured response stays honest. The closure can't borrow
        // a local mutably across `spawn_blocking`, so funnel the
        // decision through the success type instead.
        // delivery_mode: background (default) = focus-free AT-SPI / XSendEvent;
        // foreground = activate the window (EWMH), then synthesize REAL key
        // events to it via XTest — the escalation when background didn't land
        // (e.g. a GTK dialog whose widget ignores synthetic XSendEvent keys).
        let cursor_id = resolve_cursor_key(&args);
        let result = spawn_blocking_bounded(
            "type_text",
            text_typing_budget(&text) + paced_extra(text_len, pacing),
            move || -> anyhow::Result<(&'static str, Option<crate::input::KeyboardDeliveryReport>)> {
            // Terminals: write to the pty master (focus-free, below the toolkit).
            if inject_terminal_input(pid, xid, &text)? {
                return Ok(("key_events", None));
            }
            // GUI apps: X11 only routes keystrokes to the *focused* toplevel's
            // focused widget, so background XSendEvent typing doesn't land. Fill
            // the editable field via AT-SPI instead — focus-free and toolkit-
            // agnostic. Fall back to Tk send or XSendEvent when no a11y field is exposed.
            match crate::atspi::insert_text(pid, &text) {
                Ok(true) => return Ok(("ax", None)),
                // Sent and failed: Tk send or key events would type it twice.
                Err(error) if crate::atspi::input_may_have_landed(&error) => return Err(error),
                _ => {}
            }
            // Tk apps: use Tk's `send` command (no AT-SPI bridge, so AT-SPI above
            // returned false). This is the Tk-specific override, like CDP for Chromium.
            if crate::input::inject_tk_send(&text).unwrap_or(false) {
                return Ok(("key_events", None));
            }
            if delivery.is_foreground() {
                crate::interaction::with_x11_foreground(
                    xid,
                    crate::input::ForegroundOptions::pointer().typing(&text),
                    crate::interaction::session_policy().typing,
                    || {
                        let watch = crate::input::PersonWatch::start();
                        crate::input::send_type_text_in_front(&text, pacing, &watch)
                    },
                )
                .map(|(value, _report)| value)?;
                return Ok(("key_events_fg", None));
            }
            // No a11y editable, no pty: real key events through the XI2 virtual
            // master keyboard are the last focus-free route.
            match background_text_route(&cursor_id, pid, xid, &text, pacing)? {
                Some(KeyRoute::Mpx(report)) => Ok((crate::input::MPX_UINPUT_PATH, Some(report))),
                _ => Ok(("background_unavailable", None)),
            }
        })
        .await;
        let mode_label = if delivery.is_foreground() {
            "foreground"
        } else {
            "background"
        };
        match result {
            // AT-SPI's boolean acknowledges the EditableText call; it is not a
            // fresh value readback. Keep the result unverifiable and apply the
            // stricter Chromium escalation where appropriate.
            Ok(Ok(("ax", _))) => type_text_ax_result(
                pid,
                text_len,
                &format!("via X11, delivery_mode={mode_label}"),
            ),
            Ok(Ok(("background_unavailable", _))) => background_keyboard_refusal(atspi_up()),
            Ok(Ok((_, Some(report)))) => type_text_mpx_result(text_len, report),
            Ok(Ok((path, None))) => ToolResult::text(format!(
                "Typed {text_len} character(s) (via X11, delivery_mode={mode_label})."
            ))
            .with_structured(type_text_structured(path, text_len, false)),
            Ok(Err(e)) if crate::atspi::input_may_have_landed(&e) => {
                atspi_text_outcome_unknown(delivery, &e)
            }
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Background text delivery through the XI2 virtual master keyboard. `None`
/// when the host has no such route (Xvfb, no `/dev/uinput`); a uinput
/// permission error propagates so the tool can attach the operator hint.
fn background_text_route(
    cursor_id: &str,
    pid: u32,
    xid: u64,
    text: &str,
    pacing: crate::input::TypePacing,
) -> anyhow::Result<Option<KeyRoute>> {
    if !crate::input::real_keyboard_input_available() {
        return Ok(None);
    }
    match crate::input::focus_guard::guarded(Some(pid), || {
        background_virtual_text(cursor_id, pid, xid, text, pacing)
    }) {
        Ok((mut report, guard)) => {
            report.focus_guard = guard;
            Ok(Some(KeyRoute::Mpx(report)))
        }
        Err(error) if crate::input::is_uinput_unavailable(&error) => Err(error),
        Err(error) if is_popup_keyboard_grab(&error) => Err(error),
        Err(error) => {
            tracing::warn!(pid, "MPX keyboard text delivery failed: {error}");
            Err(error.context("virtual master keyboard delivery failed"))
        }
    }
}

/// `type_text` result for a delivery through the virtual master keyboard.
fn type_text_mpx_result(
    text_len: usize,
    report: crate::input::KeyboardDeliveryReport,
) -> ToolResult {
    let mut structured = type_text_structured(report.path, text_len, false);
    for (key, value) in report.to_json().as_object().into_iter().flatten() {
        structured[key] = value.clone();
    }
    structured["delivery_mode"] = json!("background");
    let outcome = if report.skipped_characters.is_empty() {
        format!("Typed {text_len} character(s)")
    } else {
        "Partial typing result".to_owned()
    };
    let mut text = format!(
        "{outcome} as real key events {} (delivery_mode=background); \
         not verified — confirm with a screenshot.",
        report.route_phrase()
    );
    if !report.skipped_characters.is_empty() {
        text.push_str(&format!(
            " {} character(s) had no keycode in the current keymap and were skipped: {:?}.",
            report.skipped_characters.len(),
            report.skipped_characters.iter().collect::<String>()
        ));
    }
    if !report.virtual_focus_held || !report.delivery_confirmed {
        structured["effect"] = json!("suspected_noop");
        text.push_str(
            " Warning: the target lost the virtual keyboard's focus or the server did \
             not confirm the last key; the text may not have landed.",
        );
    }
    text.push_str(&report.delivery_notes());
    let result = if report.skipped_characters.is_empty() {
        ToolResult::text(text)
    } else {
        ToolResult::error(text)
    };
    result.with_structured(structured)
}

#[cfg(test)]
#[test]
fn mpx_type_text_with_skipped_characters_is_an_error() {
    let report = |skipped_characters: Vec<char>| crate::input::KeyboardDeliveryReport {
        virtual_focus_held: true,
        core_focus_unchanged: true,
        delivery_confirmed: true,
        key_events: 2,
        skipped_characters,
        focus_guard: None,
        released_stuck: Vec::new(),
        path: crate::input::MPX_UINPUT_PATH,
        grab_popup: None,
    };
    assert_eq!(type_text_mpx_result(2, report(Vec::new())).is_error, None);
    let skipped = type_text_mpx_result(2, report(vec!['約']));
    assert_eq!(skipped.is_error, Some(true));
    assert!(!format!("{:?}", skipped.content).contains("Typed 2 character(s)"));
    assert_eq!(
        skipped.structured_content.unwrap()["skipped_characters"],
        "約"
    );
}
