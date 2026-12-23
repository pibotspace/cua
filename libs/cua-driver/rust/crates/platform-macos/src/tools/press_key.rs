// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::CFRelease;
use cua_driver_contract::PressKeyInput;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EscalationKind, EvidenceKind, RequestedDelivery,
    },
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use libc;
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_string_attr, focused_element_of_pid, AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct PressKeyTool {
    state: Arc<ToolState>,
}

impl PressKeyTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[derive(Clone, Debug, Eq, PartialEq)]
struct AxKeyState {
    value: Option<String>,
    selected: Option<bool>,
}

#[derive(Debug)]
enum PressKeyDeliveryOutcome {
    Confirmed,
    Unverifiable,
    Failed(anyhow::Error),
}

fn map_delivery_outcome(result: anyhow::Result<bool>) -> PressKeyDeliveryOutcome {
    match result {
        Ok(true) => PressKeyDeliveryOutcome::Confirmed,
        Ok(false) => PressKeyDeliveryOutcome::Unverifiable,
        Err(error) => PressKeyDeliveryOutcome::Failed(error),
    }
}

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    if pid <= 0 {
        anyhow::bail!("target pid {pid} is invalid");
    }
    // Both SLEventPostToPid and CGEventPostToPid are void APIs. A successful
    // call proves only that the request was accepted for posting, not that the
    // target consumed it. Reject the one positive pre-post failure oracle macOS
    // exposes: a process that no longer exists. EPERM still proves liveness.
    let status = unsafe { libc::kill(pid, 0) };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EPERM) {
        Ok(())
    } else {
        anyhow::bail!("target pid {pid} is not available for event posting: {error}")
    }
}

fn read_ax_key_state(pid: i32, window_id: Option<u32>, element_ptr: usize) -> Option<AxKeyState> {
    if super::type_text::target_in_web_area(pid, Some((element_ptr, None)), window_id) {
        return None;
    }
    let element = element_ptr as AXUIElementRef;
    let state = AxKeyState {
        value: unsafe { copy_string_attr(element, "AXValue") },
        selected: unsafe { copy_bool_attr(element, "AXSelected") },
    };
    (state.value.is_some() || state.selected.is_some()).then_some(state)
}

fn dispatch_with_ax_oracle(
    pid: i32,
    window_id: Option<u32>,
    explicit_element_ptr: Option<usize>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let (element_ptr, owns_element) = match explicit_element_ptr {
        Some(ptr) => (Some(ptr), false),
        None => unsafe {
            match window_id {
                Some(wid) => crate::ax::exact_target::focused_element_in_window(pid, wid),
                None => focused_element_of_pid(pid),
            }
        }
        .map(|element| (Some(element as usize), true))
        .unwrap_or((None, false)),
    };
    let before = element_ptr.and_then(|ptr| read_ax_key_state(pid, window_id, ptr));
    let result = dispatch();
    // Native controls normally publish their new value/selection on the next
    // run-loop turn. Read the exact retained element until it changes, so a
    // focus move cannot become false confirmation from a different control,
    // and give up after the bound.
    let changed = match (&before, element_ptr) {
        (Some(before), Some(ptr)) => poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || {
            read_ax_key_state(pid, window_id, ptr)
                .is_some_and(|after| ax_state_changed(before, &after))
        }),
        _ => false,
    };
    if owns_element {
        if let Some(ptr) = element_ptr {
            unsafe { CFRelease(ptr as _) };
        }
    }
    result?;
    Ok(changed)
}

/// Longest the oracle waits for the element to publish the key's effect.
const AX_ORACLE_WAIT: std::time::Duration = std::time::Duration::from_millis(60);
/// Interval between the oracle's reads of the element.
const AX_ORACLE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Read `done` every `poll` until it holds or `wait` passes; whether it held.
fn poll_until(
    wait: std::time::Duration,
    poll: std::time::Duration,
    mut done: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        std::thread::sleep(poll.min(deadline.saturating_duration_since(std::time::Instant::now())));
        if done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
}

fn ax_state_changed(before: &AxKeyState, after: &AxKeyState) -> bool {
    matches!((&before.value, &after.value), (Some(before), Some(after)) if before != after)
        || matches!((before.selected, after.selected), (Some(before), Some(after)) if before != after)
}

/// The legacy payload of a delivered key, with the foreground escalation when an
/// unverifiable background key went to a Chromium or Electron app.
fn delivered_structured(confirmed: bool, foreground: bool, chromium_embedder: bool) -> Value {
    let mut structured = serde_json::json!({
        "path": if foreground { "key_events_fg" } else { "key_events" },
        "verified": confirmed,
        "effect": if confirmed { "confirmed" } else { "unverifiable" },
    });
    if !confirmed {
        if let Some(escalation) =
            super::chromium_background_key_escalation(foreground, chromium_embedder)
        {
            structured["escalation"] = escalation;
        }
    }
    structured
}

fn action_record(
    confirmed: bool,
    foreground: bool,
    chromium_embedder: bool,
) -> ActionExecutionRecord {
    let effect = if confirmed {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let transport = if foreground {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    };
    let requested = if foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let mut record =
        ActionExecutionRecord::builder(effect, transport, requested).actual_delivery(actual);
    if confirmed {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the same native AX element changed value or selection after the key post"
                .into(),
        });
    } else {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: if foreground {
                "the key events were constructed and the foreground HID post was attempted".into()
            } else {
                "the key events were constructed and the PID-routed post was attempted".into()
            },
        });
        if super::chromium_background_key_escalation(foreground, chromium_embedder).is_some() {
            record = record.escalation(ActionEscalation {
                kind: EscalationKind::RetryWithForegroundDelivery,
                detail: Some(super::CHROMIUM_BACKGROUND_KEY_NOTE.into()),
            });
        }
    }
    record.build().expect("press_key record is valid")
}

/// Most presses one call may send: about two seconds of keys.
const MAX_REPEAT: u64 = 100;

/// Why a run of presses stopped before the next key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyStop {
    WindowLostKeyboard,
    FocusMoved,
    FrontAppChanged,
    UserInput,
}

impl KeyStop {
    fn code(self) -> &'static str {
        match self {
            Self::WindowLostKeyboard => "window_lost_keyboard",
            Self::FocusMoved => "focus_moved",
            Self::FrontAppChanged => "front_app_changed",
            Self::UserInput => "user_input",
        }
    }
}

/// What is checked before a key goes out in the background.
struct KeyWatch {
    pid: i32,
    window_id: u32,
    /// Set for a run of several presses: what must stay as it was.
    run: Option<RunStart>,
}

struct RunStart {
    front: Option<i32>,
    hardware_presses: u32,
    focus: crate::input::ax_actions::FocusedElement,
    /// The element the caller addressed, if any: it must keep the focus.
    addressed: Option<usize>,
    /// Tab moves the focus on purpose; the window still has to stay.
    moves_focus: bool,
}

impl RunStart {
    fn focus_held(&self, pid: i32) -> bool {
        self.focus.is_current(pid)
            && self.addressed.is_none_or(|element| {
                crate::input::ax_actions::element_has_keyboard_focus(pid, element)
            })
    }
}

/// What a run reads again before each key.
struct RunNow {
    front_changed: bool,
    target_in_front: bool,
    user_pressed: bool,
}

impl KeyWatch {
    fn begin(pid: i32, window_id: u32, key: &str, several: bool, addressed: Option<usize>) -> Self {
        Self {
            pid,
            window_id,
            run: several.then(|| RunStart {
                front: crate::input::skylight::front_process_pid(),
                hardware_presses: hardware_presses(),
                focus: crate::input::ax_actions::FocusedElement::read(pid),
                addressed,
                moves_focus: key.eq_ignore_ascii_case("tab"),
            }),
        }
    }

    fn stop(&self) -> Option<KeyStop> {
        let Some(run) = &self.run else {
            return (!crate::input::skylight::keys_reach_window(self.pid, self.window_id))
                .then_some(KeyStop::WindowLostKeyboard);
        };
        run_stop(
            &RunNow {
                front_changed: crate::input::skylight::front_process_pid() != run.front,
                target_in_front: run.front == Some(self.pid),
                user_pressed: hardware_presses() != run.hardware_presses,
            },
            || crate::input::skylight::window_itself_has_keys(self.pid, self.window_id),
            || run.moves_focus || run.focus_held(self.pid),
        )
    }
}

/// Why a run may not send its next key, if so.
fn run_stop(
    now: &RunNow,
    window_has_keys: impl FnOnce() -> bool,
    same_focus: impl FnOnce() -> bool,
) -> Option<KeyStop> {
    if now.front_changed {
        return Some(KeyStop::FrontAppChanged);
    }
    // While the target is behind another app the user works there; only input
    // that can reach the target is a takeover.
    if now.target_in_front && now.user_pressed {
        return Some(KeyStop::UserInput);
    }
    if !window_has_keys() {
        return Some(KeyStop::WindowLostKeyboard);
    }
    (!same_focus()).then_some(KeyStop::FocusMoved)
}

/// Key and mouse button presses counted on the hardware event source. Keys
/// posted to a pid do not count there.
fn hardware_presses() -> u32 {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn CGEventSourceCounterForEventType(state: i32, event_type: u32) -> u32;
    }
    const HID_SYSTEM_STATE: i32 = 1;
    const LEFT_MOUSE_DOWN: u32 = 1;
    const RIGHT_MOUSE_DOWN: u32 = 3;
    const KEY_DOWN: u32 = 10;
    [LEFT_MOUSE_DOWN, RIGHT_MOUSE_DOWN, KEY_DOWN]
        .into_iter()
        .fold(0u32, |sum, kind| {
            sum.wrapping_add(unsafe { CGEventSourceCounterForEventType(HID_SYSTEM_STATE, kind) })
        })
}

/// How far a background run got.
#[derive(Clone, Copy, Debug, Default)]
struct KeyRun {
    sent: u64,
    stopped: Option<KeyStop>,
}

/// Press the key `repeat` times, checking `may_send` before each one.
fn press_run(
    repeat: u64,
    run: &std::sync::Mutex<KeyRun>,
    mut press: impl FnMut(&mut dyn FnMut() -> Option<KeyStop>) -> anyhow::Result<bool>,
    mut stop: impl FnMut() -> Option<KeyStop>,
) -> anyhow::Result<()> {
    let update = |change: &dyn Fn(&mut KeyRun)| {
        change(
            &mut run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    };
    for index in 0..repeat {
        if index > 0 {
            std::thread::sleep(crate::input::keyboard::DEFAULT_KEY_GAP);
        }
        let mut why = None;
        let sent = press(&mut || {
            why = stop();
            why
        })?;
        if !sent {
            update(&|run| run.stopped = why);
            break;
        }
        update(&|run| run.sent += 1);
    }
    Ok(())
}

fn incomplete_run(pid: i32, window_id: u32, key: &str, repeat: u64, run: KeyRun) -> ToolResult {
    let stopped = run.stopped.map_or("send_failed", KeyStop::code);
    if run.sent == 0 && run.stopped.is_some() {
        return super::background_refusal_result(
            pid,
            window_id,
            &cua_driver_core::background_input::BackgroundRefusal {
                code: super::WINDOW_NOT_KEY,
                reason: format!("{stopped} before the first key, so no key was sent"),
                advice: Some("foreground"),
            },
        );
    }
    ToolResult::error(format!(
        "press_key incomplete: sent {} of {repeat} presses of {key}, then stopped ({stopped}). \
         Read the window before sending the rest.",
        run.sent
    ))
    .with_structured(serde_json::json!({
        "code": "press_key_incomplete",
        "path": "key_events",
        "effect": "partial",
        "requested_presses": repeat,
        "sent_presses": run.sent,
        // The action record publishes this as the delivered count.
        "delivered_chars": run.sent,
        "stopped": stopped,
    }))
}

fn delivery_failed(error: anyhow::Error) -> ToolResult {
    if let Some(refusal) = crate::security_prompt::tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = super::key_focus_unconfirmed_error(&error) {
        return refusal;
    }
    let message = format!("press_key delivery failed: {error}");
    ToolResult::error(&message).with_structured(serde_json::json!({
        "code": "delivery_failed",
        "message": message,
    }))
}

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "press_key".into(),
        description: "Press and release one key. `delivery_mode` as in click/type_text.\n\
            - `background` (default): posts to the pid without raising the window; with `element_token` it focuses that element first.\n\
            - `foreground`: fronts the exact window (needs `window_id`), sends a real HID key transition (Chromium content, inline editors, menu equivalents), then restores the prior app.\n\
            \n\
            An element target whose focus cannot be confirmed is refused with `target_focus_unconfirmed`, effect \"refused\", and no key dispatched.\n\
            Confirmed only when a native AX value/selection read-back changes; otherwise `effect:\"unverifiable\"` (not a delivery failure). Keys: return, tab, escape, up/down/left/right, space, delete, home, end, pageup, pagedown, f1-f12, any letter or digit.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["key"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID." },
                "key": { "type": "string", "description": "Key name." },
                "modifiers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "cmd, shift, option/alt, ctrl, fn."
                },
                "window_id": { "type": "integer", "description": "Target window; required for foreground. Does not raise by itself." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Screenshot-pixel X: pixel-click to focus, then send the key. With y, no element_token." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with no pid/window_id sends to the frontmost app." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Default \"background\": no fronting or focus steal. \"foreground\": briefly front the window, act, restore the prior app; last resort when background did not land."),
                "repeat": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_REPEAT,
                    "description": "Press the key this many times in one call (default 1). Background with window_id only. Stops at once when the front app changes, a sheet or another window takes the keyboard, the focused element changes (except with tab), or the user types or clicks in the front target, and reports how many presses were sent."
                },
                "locked_input": super::locked_input_schema()
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
}

#[async_trait]
impl Tool for PressKeyTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<PressKeyInput>("press_key", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let key = input.key;
            let modifiers = input.modifiers.unwrap_or_default();
            let key_for_input = key.clone();
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args).await;
            let prompt = PromptInput::from_args(&args);
            let result = tokio::task::spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::keyboard::press_key_global(prompt, &key_for_input, &modifier_refs)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Pressed '{key}' on the desktop."))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "path": "hid",
                        "effect": "unverifiable"
                    })),
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop press_key failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop press_key task failed: {error}")),
            };
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let key_raw = match args.require_str("key") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mut modifiers: Vec<String> = args.str_array("modifiers");
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (element_index, window_id, pre_focus_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };

        if let Err(error) = validate_post_target(pid) {
            return delivery_failed(error);
        }

        // Remap "+" / "plus" → "=" + Shift (same physical key on US layout).
        let key = if key_raw == "+" || key_raw == "plus" {
            if !modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift")) {
                modifiers.push("shift".to_string());
            }
            "=".to_string()
        } else {
            key_raw.clone()
        };
        let display_key = key_raw.clone();
        // delivery_mode gates the raise: background (default) never fronts the
        // window (auth-envelope post, even with window_id); foreground is the
        // explicit NSMenu-activation rung. Matches click/type_text/hotkey.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let fg = delivery_mode.is_foreground();

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        let px = args.get("x").and_then(|v| v.as_f64());
        let py = args.get("y").and_then(|v| v.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to press_key, not both.",
            );
        }

        let repeat = match args.get("repeat") {
            None => 1,
            Some(value) => match value.as_u64().filter(|n| (1..=MAX_REPEAT).contains(n)) {
                Some(n) => n,
                None => {
                    return ToolResult::error(format!(
                        "press_key.repeat must be an integer from 1 to {MAX_REPEAT}."
                    ))
                    .with_structured(serde_json::json!({ "code": "invalid_arguments" }))
                }
            },
        };
        if repeat > 1
            && (fg
                || window_id.is_none()
                || px.is_some()
                || py.is_some()
                || args.get("locked_input").and_then(Value::as_bool) == Some(true))
        {
            return ToolResult::error(
                "press_key.repeat needs background delivery to a window_id, without x,y or \
                 locked_input. No key was sent.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }

        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background key is process-scoped transport: it
        // must prove exact delivery to the requested window (fresh AXWindows
        // membership, not minimized/hidden, no competing same-pid keyboard
        // destination, proven element ancestry) BEFORE anything is sent —
        // including the px focus click. delivery_mode:"foreground" stays the
        // caller's explicit last resort and is not gated here.
        let locked_input = args.get("locked_input").and_then(Value::as_bool) == Some(true);
        let (_mutation_lease, under_lock) = if !fg {
            if let Some(wid) = window_id {
                match super::gate_background_keys(
                    pid,
                    wid,
                    pre_focus_ptr,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                    locked_input,
                )
                .await
                {
                    Ok((lease, under_lock)) => (Some(lease), under_lock),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };

        // The addressed window must be the app's confirmed key window before
        // any key (or focus click) goes out; otherwise refuse (window_not_key).
        // Under a lock it cannot be confirmed, and the caller accepted that.
        let key_scope = match super::acquire_key_scope(pid, window_id, fg || under_lock).await {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };

        if let (true, Some(wid), Some(_), Some(_)) = (under_lock, window_id, px, py) {
            return super::locked_pixel_refusal(pid, wid);
        }

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background path (the focus-click already handled fronting if fg).
        let px_focus = {
            if let (Some(cx), Some(cy)) = (px, py) {
                let from_zoom = args
                    .get("from_zoom")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Err(e) = super::focus_by_pixel(
                    &self.state,
                    pid,
                    window_id,
                    cx,
                    cy,
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
                    _mutation_lease.as_ref(),
                )
                .await
                {
                    return e;
                }
                true
            } else {
                false
            }
        };

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor on the element, or its remembered position,
        // or the window centre, so a keyboard-first session stays visible.
        if !px_focus {
            let element_center = match pre_focus_guard.clone() {
                Some(guard) => tokio::task::spawn_blocking(move || unsafe {
                    crate::ax::bindings::element_screen_center(
                        guard.as_ptr() as crate::ax::bindings::AXUIElementRef
                    )
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            super::cursor_tools::position_keyboard_cursor(
                &self.state,
                &args,
                window_id,
                element_center,
            )
            .await;
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Single-key presses can fire autocomplete (Return on a search
        // box opens a results popover) or trigger menu shortcuts that
        // open windows. Wrapping mirrors the hotkey path.
        //
        // The AX focus_element() pre-write also runs inside the closure
        // so any reflex activations it triggers are caught by both the
        // wildcard snapshot suppressor and the targeted FocusGuard lease.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let prompt = PromptInput::from_args(&args);
        // An inline editor can close at any key and a run can be taken over,
        // so both are checked again right before each key.
        let watched_window = window_id.filter(|_| {
            !fg && !under_lock
                && (repeat > 1 || key_scope.as_ref().is_some_and(|s| s.is_inline_editor()))
        });
        let run = Arc::new(std::sync::Mutex::new(KeyRun::default()));
        let run_in_task = run.clone();

        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "press_key.CGEvent",
            || async move {
                tokio::task::spawn_blocking(move || {
                    let pre_focus_ptr = pre_focus_guard.as_ref().map(|guard| guard.as_ptr());
                    let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    // Foreground rung: keep the exact target frontmost through a genuine
                    // physical HID key down/up pair, then restore. PID-routed events without the
                    // authentication envelope reach NSMenu, but Chromium/Electron may
                    // silently discard them even while frontmost; the guarded HID route
                    // is accepted by both. Skipped when px-focus already handled the
                    // target-specific foreground transition.
                    if fg && !px_focus {
                        let wid = window_id.ok_or_else(|| {
                            anyhow::anyhow!(
                                "delivery_mode=foreground requires window_id for press_key"
                            )
                        })?;
                        return dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    // Activation may replace the first responder; confirm inside the HID guard.
                                    crate::input::ax_actions::with_confirmed_key_focus(
                                        pre_focus_ptr,
                                        crate::input::ax_actions::focus_element,
                                        |target| {
                                            crate::input::ax_actions::element_has_keyboard_focus(
                                                pid, target,
                                            )
                                        },
                                        || {
                                            crate::input::keyboard::press_key_bare_global(
                                                prompt, pid, &key, &m,
                                            )
                                        },
                                    )
                                },
                            )
                        });
                    }
                    // locked_input under a lock: the key alone, only while the
                    // gate still holds, with nothing read back.
                    if let Some(wid) = window_id.filter(|_| under_lock) {
                        if !crate::input::keyboard::press_key_while(pid, &key, &m, || {
                            super::locked_keys_may_send(pid, wid)
                        })? {
                            anyhow::bail!("{}", super::LOCKED_KEYS_STOPPED);
                        }
                        return Ok(false);
                    }
                    // background (default): auth-envelope post, no raise.
                    dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                        crate::input::ax_actions::with_confirmed_key_focus(
                            pre_focus_ptr,
                            crate::input::ax_actions::focus_element,
                            |target| {
                                crate::input::ax_actions::element_has_keyboard_focus(pid, target)
                            },
                            || {
                                let Some(wid) = watched_window else {
                                    return crate::input::keyboard::press_key(pid, &key, &m);
                                };
                                let watch =
                                    KeyWatch::begin(pid, wid, &key, repeat > 1, pre_focus_ptr);
                                press_run(
                                    repeat,
                                    &run_in_task,
                                    |stop| {
                                        crate::input::keyboard::press_key_while(
                                            pid,
                                            &key,
                                            &m,
                                            || stop().is_none(),
                                        )
                                    },
                                    || watch.stop(),
                                )
                            },
                        )
                    })
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        let run = *run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let not_sent = matches!(result, Ok(Err(_))) && run.sent == 0;
        if let Some(wid) = watched_window.filter(|_| run.sent < repeat && !not_sent) {
            return incomplete_run(pid, wid, &display_key, repeat, run);
        }

        let delivery_outcome = match result {
            // A change after several presses proves some of them, not all.
            Ok(Ok(true)) if repeat > 1 => PressKeyDeliveryOutcome::Unverifiable,
            Ok(result) => map_delivery_outcome(result),
            Err(error) => {
                PressKeyDeliveryOutcome::Failed(anyhow::anyhow!("posting task failed: {error}"))
            }
        };

        match delivery_outcome {
            outcome @ (PressKeyDeliveryOutcome::Confirmed
            | PressKeyDeliveryOutcome::Unverifiable) => {
                let confirmed = matches!(outcome, PressKeyDeliveryOutcome::Confirmed);
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = !fg
                    && !confirmed
                    && !under_lock
                    && tokio::task::spawn_blocking(move || {
                        super::type_text::is_chromium_embedder(pid)
                    })
                    .await
                    .unwrap_or(false);
                let mut structured = delivered_structured(confirmed, fg, chromium_embedder);
                changes.add_window_identity(&mut structured);
                let note = if under_lock {
                    structured["locked_input"] = true.into();
                    super::UNDER_LOCK_NOTE.to_owned()
                } else if structured.get("escalation").is_some() {
                    format!(" {}", super::CHROMIUM_BACKGROUND_KEY_NOTE)
                } else {
                    String::new()
                };
                let times = if repeat > 1 {
                    structured["sent_presses"] = repeat.into();
                    // Published as the action's delivered count.
                    structured["delivered_chars"] = repeat.into();
                    format!(" {repeat} times")
                } else {
                    String::new()
                };
                ToolResult::text(format!(
                    "✅ Pressed {display_key}{times} on pid {pid}{label}.{note}{}",
                    changes.result_suffix()
                ))
                .with_structured(structured)
                .with_action_record(action_record(
                    confirmed,
                    fg,
                    chromium_embedder,
                ))
            }
            PressKeyDeliveryOutcome::Failed(error) => delivery_failed(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oracle_returns_on_the_first_changed_read() {
        let mut reads = 0;
        assert!(poll_until(
            std::time::Duration::from_secs(5),
            AX_ORACLE_POLL,
            || {
                reads += 1;
                reads == 2
            }
        ));
        assert_eq!(reads, 2, "no read after the change");
    }

    #[test]
    fn the_oracle_gives_up_at_its_bound() {
        let started = std::time::Instant::now();
        assert!(!poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || false));
        assert!(started.elapsed() >= AX_ORACLE_WAIT);
    }

    #[test]
    fn locked_input_is_an_advertised_boolean() {
        assert_eq!(
            def().input_schema["properties"]["locked_input"]["type"],
            "boolean"
        );
    }

    #[test]
    fn targeted_key_requires_focus_readback_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let result = crate::input::ax_actions::with_confirmed_key_focus(
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                false
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        );
        let failure = delivery_failed(result.unwrap_err());
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["code"],
            "target_focus_unconfirmed"
        );
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["effect"],
            "refused"
        );
        let events = events.borrow();
        assert!(events.len() >= 4);
        for pair in events.chunks(2) {
            assert_eq!(pair, &[("focus", 42), ("verify", 42)]);
        }
    }

    #[test]
    fn targeted_key_retries_focus_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let mut checks = 0;
        crate::input::ax_actions::with_confirmed_key_focus(
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                checks += 1;
                checks == 2
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec![
                ("focus", 42),
                ("verify", 42),
                ("focus", 42),
                ("verify", 42),
                ("dispatch", 0)
            ]
        );
    }

    #[test]
    fn confirmed_target_dispatches_once_and_window_keys_do_not_focus() {
        use std::cell::Cell;
        let sent = Cell::new(0);
        for target in [Some(42), None] {
            crate::input::ax_actions::with_confirmed_key_focus(
                target,
                |_| Ok(()),
                |_| true,
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(sent.get(), 2);
        let failed = crate::input::ax_actions::with_confirmed_key_focus(
            Some(42),
            |_| anyhow::bail!("focus unavailable"),
            |_| panic!("must not confirm failed focus"),
            || -> anyhow::Result<()> { panic!("must not dispatch") },
        );
        assert_eq!(failed.unwrap_err().to_string(), "focus unavailable");
        crate::input::ax_actions::with_confirmed_key_focus(
            None,
            |_| panic!("window key has no element"),
            |_| panic!("window key has no element"),
            || Ok(()),
        )
        .unwrap();
    }

    #[test]
    fn delivery_outcome_mapper_distinguishes_confirmed_unverifiable_and_failed() {
        assert!(matches!(
            map_delivery_outcome(Ok(true)),
            PressKeyDeliveryOutcome::Confirmed
        ));
        assert!(matches!(
            map_delivery_outcome(Ok(false)),
            PressKeyDeliveryOutcome::Unverifiable
        ));
        let failed = map_delivery_outcome(Err(anyhow::anyhow!("post rejected")));
        assert!(matches!(failed, PressKeyDeliveryOutcome::Failed(_)));
    }

    #[test]
    fn accepted_without_oracle_has_no_escalation_but_ax_change_confirms() {
        let unverifiable = action_record(false, false, false).public_result().unwrap();
        assert_eq!(
            unverifiable.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(
            unverifiable.delivery.unwrap().mode,
            cua_driver_contract::ActionDeliveryMode::Background
        );
        assert!(unverifiable.escalation.is_none());

        let confirmed = action_record(true, false, false).public_result().unwrap();
        assert_eq!(
            confirmed.effect,
            cua_driver_contract::ActionEffect::Confirmed
        );
        assert_eq!(confirmed.evidence.unwrap().len(), 1);
        assert!(confirmed.escalation.is_none());
    }

    #[test]
    fn a_background_key_to_a_chromium_app_recommends_foreground() {
        assert_eq!(
            delivered_structured(false, false, true),
            serde_json::json!({
                "path": "key_events",
                "verified": false,
                "effect": "unverifiable",
                "escalation": {
                    "recommended": "foreground",
                    "reason": super::super::CHROMIUM_BACKGROUND_KEY_NOTE,
                    "requires": ["window_id"]
                }
            })
        );
        let public = action_record(false, false, true).public_result().unwrap();
        assert_eq!(
            public.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(
            public.escalation.unwrap().target,
            cua_driver_contract::ActionEscalationTarget::Foreground
        );
    }

    #[test]
    fn other_key_results_carry_no_escalation() {
        for (confirmed, foreground, chromium_embedder, expected) in [
            (
                false,
                false,
                false,
                serde_json::json!({"path": "key_events", "verified": false, "effect": "unverifiable"}),
            ),
            (
                false,
                true,
                true,
                serde_json::json!({"path": "key_events_fg", "verified": false, "effect": "unverifiable"}),
            ),
            (
                true,
                false,
                true,
                serde_json::json!({"path": "key_events", "verified": true, "effect": "confirmed"}),
            ),
        ] {
            assert_eq!(
                delivered_structured(confirmed, foreground, chromium_embedder),
                expected
            );
            let public = action_record(confirmed, foreground, chromium_embedder)
                .public_result()
                .unwrap();
            assert!(public.escalation.is_none());
        }
    }

    #[test]
    fn definitely_dead_pid_is_a_typed_delivery_failure() {
        let child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id() as i32;
        let mut child = child;
        child.wait().expect("wait for child exit");
        let failure = delivery_failed(validate_post_target(pid).unwrap_err());
        assert_eq!(failure.is_error, Some(true));
        assert_eq!(
            failure.structured_content.unwrap()["code"],
            "delivery_failed"
        );
    }
}

#[cfg(test)]
mod key_run_tests {
    use super::{press_run, run_stop, KeyRun, KeyStop, RunNow};
    use std::sync::Mutex;

    #[test]
    fn a_run_stops_before_the_key_that_may_not_go_out() {
        let run = Mutex::new(KeyRun::default());
        let mut pressed = 0;
        let mut checks = 0;
        press_run(
            5,
            &run,
            |stop| {
                if stop().is_some() {
                    return Ok(false);
                }
                pressed += 1;
                Ok(true)
            },
            || {
                checks += 1;
                (checks > 3).then_some(KeyStop::UserInput)
            },
        )
        .unwrap();
        let run = *run.lock().unwrap();
        assert_eq!((pressed, run.sent), (3, 3));
        assert_eq!(run.stopped, Some(KeyStop::UserInput));
    }

    #[test]
    fn a_failed_post_keeps_the_count_already_sent() {
        let run = Mutex::new(KeyRun::default());
        let mut calls = 0;
        let result = press_run(
            4,
            &run,
            |_| {
                calls += 1;
                anyhow::ensure!(calls < 3, "post failed");
                Ok(true)
            },
            || None,
        );
        assert!(result.is_err());
        assert_eq!(run.lock().unwrap().sent, 2);
    }

    #[test]
    fn a_run_stops_on_a_takeover_a_lost_window_or_a_moved_focus() {
        let now = |front_changed, target_in_front, user_pressed| RunNow {
            front_changed,
            target_in_front,
            user_pressed,
        };
        let quiet = now(false, false, false);
        assert_eq!(run_stop(&quiet, || true, || true), None);
        assert_eq!(
            run_stop(&quiet, || false, || true),
            Some(KeyStop::WindowLostKeyboard)
        );
        assert_eq!(
            run_stop(&quiet, || true, || false),
            Some(KeyStop::FocusMoved)
        );
        assert_eq!(
            run_stop(&now(false, true, true), || true, || true),
            Some(KeyStop::UserInput)
        );
        // The user typing in another app is no takeover of the target.
        assert_eq!(run_stop(&now(false, false, true), || true, || true), None);
        assert_eq!(
            run_stop(&now(true, true, false), || true, || true),
            Some(KeyStop::FrontAppChanged)
        );
    }
}
