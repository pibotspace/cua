// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether the driver's own last input to a process made a text selection.
//!
//! A toolkit selects all of a field's text when the field gets the focus, and
//! typed keys would replace it. That looks the same as text selected on
//! purpose, so `type_text` asks here before it types over all of it.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::ArgsExt,
};
use serde_json::Value;

use super::impl_::{is_modifier, split_key_combo};

/// How long a selection counts as the driver's own.
const FRESH: Duration = Duration::from_secs(60);

static MADE: Mutex<Option<(u32, Instant)>> = Mutex::new(None);

/// Whether the last input the driver sent to `pid` made a selection.
pub(crate) fn made_in(pid: u32) -> bool {
    let made = MADE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    made.is_some_and(|(owner, at)| owner == pid && at.elapsed() < FRESH)
}

/// An input tool that notes whether it made a selection.
pub(crate) struct NotesSelection<T>(pub T);

#[async_trait]
impl<T: Tool> Tool for NotesSelection<T> {
    fn def(&self) -> &ToolDef {
        self.0.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.0.has_independent_input_lane(args)
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let selects = makes_selection(&self.def().name, &args);
        let pid = args.opt_u64("pid").and_then(|pid| u32::try_from(pid).ok());
        let result = self.0.invoke(args).await;
        if let Some(selects) = selects {
            let made = pid
                .filter(|_| selects && result.is_error != Some(true))
                .map(|pid| (pid, Instant::now()));
            *MADE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = made;
        }
        result
    }
}

/// Whether a call selects text. `None` for one that leaves a selection alone.
fn makes_selection(tool: &str, args: &Value) -> Option<bool> {
    let strings = |name: &str| args.str_array(name);
    match tool {
        "click" => {
            let extends = strings("modifiers")
                .iter()
                .any(|modifier| modifier.eq_ignore_ascii_case("shift"));
            Some(args.u64_or("count", 1) > 1 || extends)
        }
        "double_click" | "drag" | "mouse_drag" => Some(true),
        "press_key" => {
            let (mut modifiers, key) = split_key_combo(&args.str_or("key", ""));
            modifiers.extend(strings("modifiers"));
            Some(key_selects(&key, &modifiers))
        }
        "hotkey" => {
            let (modifiers, keys): (Vec<_>, Vec<_>) = strings("keys")
                .into_iter()
                .partition(|key| is_modifier(key));
            Some(keys.last().is_some_and(|key| key_selects(key, &modifiers)))
        }
        "type_text" | "set_value" | "right_click" => Some(false),
        _ => None,
    }
}

/// Select all, extend a selection, or open a rename box with its name selected.
fn key_selects(key: &str, modifiers: &[String]) -> bool {
    let key = key.to_ascii_lowercase().replace(['_', '-', ' '], "");
    let holds = |names: &[&str]| {
        modifiers
            .iter()
            .any(|modifier| names.contains(&modifier.to_ascii_lowercase().as_str()))
    };
    match key.as_str() {
        "a" => holds(&["ctrl", "control"]) && !holds(&["alt"]),
        "f2" => modifiers.is_empty(),
        "left" | "right" | "up" | "down" | "arrowleft" | "arrowright" | "arrowup" | "arrowdown"
        | "home" | "end" | "pageup" | "pagedown" => holds(&["shift"]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_input_that_selects_counts_as_a_selection() {
        for (tool, args) in [
            ("hotkey", json!({ "keys": ["ctrl", "a"] })),
            ("hotkey", json!({ "keys": ["Ctrl", "Shift", "Left"] })),
            ("press_key", json!({ "key": "ctrl+a" })),
            ("press_key", json!({ "key": "End", "modifiers": ["shift"] })),
            ("press_key", json!({ "key": "F2" })),
            ("click", json!({ "count": 3 })),
            ("click", json!({ "modifiers": ["shift"] })),
            ("double_click", json!({})),
        ] {
            assert_eq!(makes_selection(tool, &args), Some(true), "{tool} {args}");
        }
        for (tool, args) in [
            ("hotkey", json!({ "keys": ["ctrl", "s"] })),
            ("press_key", json!({ "key": "a" })),
            ("press_key", json!({ "key": "Tab" })),
            ("press_key", json!({ "key": "End" })),
            ("click", json!({})),
            ("type_text", json!({ "text": "a" })),
        ] {
            assert_eq!(makes_selection(tool, &args), Some(false), "{tool} {args}");
        }
        assert_eq!(makes_selection("scroll", &json!({})), None);
        assert_eq!(makes_selection("bring_to_front", &json!({})), None);
    }
}
