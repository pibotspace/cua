// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX action dispatch — the preferred click/interaction path for indexed elements.

use crate::ax::bindings::*;
use core_foundation::array::CFArray;
use core_foundation::base::{
    CFEqual, CFGetTypeID, CFRelease, CFRetain, CFType, CFTypeRef, TCFType,
};
use core_foundation::string::CFString;

const MAX_SELECTION_ANCESTORS: usize = 8;

fn is_selectable_container_role(role: &str) -> bool {
    matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXImage")
}

/// Select the nearest list-like element at or above `element_ptr` and confirm
/// the write through `AXSelected` read-back.
///
/// Finder and other AppKit collection views commonly expose an item's label as
/// an actionable child (`AXTextField`) while the selectable object is its
/// parent `AXRow`. Neither object necessarily advertises `AXPress`, and Finder
/// can return `kAXErrorCannotComplete` for a press on the row. A pointer click
/// selects that row, so the AX equivalent is to set the row's `AXSelected`
/// attribute rather than treating the failed press as terminal.
///
/// Finder icon views expose each selectable file directly as an `AXImage` with
/// an `AXSelected` attribute, so that role is included alongside the standard
/// row-like containers. The fallback remains bounded and requires a successful
/// `AXSelected=true` read-back, so an arbitrary failed image/button press cannot
/// become a claimed success.
pub fn select_nearest_container(element_ptr: usize) -> Option<String> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role)
            && unsafe { copy_bool_attr(current, "AXSelected") }.is_some()
        {
            let err = unsafe { set_bool_attr_true(current, "AXSelected") };
            if err == kAXErrorSuccess
                && unsafe { copy_bool_attr(current, "AXSelected") } == Some(true)
            {
                if owns_current {
                    unsafe { CFRelease(current as CFTypeRef) };
                }
                return Some(role);
            }
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// Read the selection state of the nearest collection-like element without
/// mutating it. This is used to verify a coordinate fallback when AppKit
/// exposes `AXSelected` but refuses to set it directly (notably Finder icon
/// views).
pub fn nearest_container_selection_state(element_ptr: usize) -> Option<(String, bool)> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role) {
            if let Some(selected) = unsafe { copy_bool_attr(current, "AXSelected") } {
                if owns_current {
                    unsafe { CFRelease(current as CFTypeRef) };
                }
                return Some((role, selected));
            }
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// A retained selection context for proving the settled result of a modified
/// pointer click.
///
/// Reading only the target's `AXSelected` bit is insufficient for multi-select:
/// AppKit can expose a transient target transition while it is still resolving
/// the synthetic gesture, and a modifier-less outcome can replace the prior
/// selection with the target. Keep the target and every selected sibling alive
/// across delivery so callers can require both the intended target transition
/// and preservation of the pre-existing selection.
pub struct SelectionReadback {
    role: String,
    target: AXUIElementRef,
    peer_model_observed: bool,
    previously_selected_peers: Vec<AXUIElementRef>,
}

impl SelectionReadback {
    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn observe(&self) -> Option<(bool, bool)> {
        let target_selected = unsafe { copy_bool_attr(self.target, "AXSelected") }?;
        let peers_preserved = self.peer_model_observed
            && self
                .previously_selected_peers
                .iter()
                .all(|&peer| unsafe { copy_bool_attr(peer, "AXSelected") } == Some(true));
        Some((target_selected, peers_preserved))
    }
}

/// An element this module holds a reference to.
struct Held(AXUIElementRef);

impl Held {
    unsafe fn retain(element: AXUIElementRef) -> Self {
        CFRetain(element as CFTypeRef);
        Self(element)
    }

    fn is(&self, other: &Held) -> bool {
        unsafe { CFEqual(self.0 as CFTypeRef, other.0 as CFTypeRef) != 0 }
    }

    fn attr(&self, name: &str) -> Option<Held> {
        unsafe { copy_element_attr(self.0, name) }.map(Held)
    }

    fn text(&self, name: &str) -> Option<String> {
        unsafe { copy_string_attr(self.0, name) }
    }

    fn elements(&self, name: &str) -> Option<Vec<Held>> {
        use core_foundation::array::{
            CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef,
        };
        let name = CFString::new(name);
        let mut value: CFTypeRef = std::ptr::null();
        unsafe {
            let error =
                AXUIElementCopyAttributeValue(self.0, name.as_concrete_TypeRef(), &mut value);
            if error != kAXErrorSuccess || value.is_null() {
                return None;
            }
            let held = (CFGetTypeID(value) == CFArrayGetTypeID()).then(|| {
                let array = value as CFArrayRef;
                (0..CFArrayGetCount(array))
                    .map(|index| Held::retain(CFArrayGetValueAtIndex(array, index) as _))
                    .collect()
            });
            CFRelease(value);
            held
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) };
    }
}

/// How [`select_exactly`] ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SetSelection {
    /// Nothing was written.
    Refused(&'static str),
    /// Exactly the wanted items are selected and the window shows the same
    /// place as before.
    Exact { rows: usize },
    /// The write went out and the read-back differs.
    Differs {
        wanted: usize,
        selected: usize,
        others: usize,
        moved: bool,
    },
}

/// One selectable item, the list that directly holds it, and the list whose
/// selection it belongs to with the attribute that carries it.
struct SelectableItem {
    item: Held,
    list: Held,
    owner: Held,
    attribute: &'static str,
}

/// Find the item at or above `element`. A table or outline holds its rows'
/// selection itself. An icon view nests a section inside the list that holds
/// it.
fn selectable_item(element: AXUIElementRef) -> Result<SelectableItem, &'static str> {
    let settable =
        |of: &Held, name: &str| unsafe { crate::ax::bindings::is_attribute_settable(of.0, name) };
    let mut item = unsafe { Held::retain(element) };
    for _ in 0..MAX_SELECTION_ANCESTORS {
        let Some(list) = item.attr("AXParent") else {
            break;
        };
        match list.text("AXRole").as_deref() {
            Some("AXWebArea") => return Err("the element is in a web page"),
            Some("AXOutline" | "AXTable") if item.text("AXRole").as_deref() == Some("AXRow") => {
                if !settable(&list, "AXSelectedRows") {
                    return Err("the list does not let its selection be set");
                }
                let owner = unsafe { Held::retain(list.0) };
                return Ok(SelectableItem {
                    item,
                    list,
                    owner,
                    attribute: "AXSelectedRows",
                });
            }
            Some("AXList") => {
                let attribute = "AXSelectedChildren";
                let owner = if settable(&list, attribute) {
                    unsafe { Held::retain(list.0) }
                } else {
                    list.attr("AXParent")
                        .filter(|outer| {
                            outer.text("AXRole").as_deref() == Some("AXList")
                                && settable(outer, attribute)
                        })
                        .ok_or("the list does not let its selection be set")?
                };
                return Ok(SelectableItem {
                    item,
                    list,
                    owner,
                    attribute,
                });
            }
            _ => item = list,
        }
    }
    Err("no list holds this element")
}

/// Whether `list` is a column of a column view. Selecting there navigates:
/// the columns to its right are replaced.
fn in_column_view(list: &Held) -> bool {
    let mut above = list.attr("AXParent");
    for _ in 0..MAX_SELECTION_ANCESTORS {
        let Some(element) = above else {
            return false;
        };
        if element.text("AXRole").as_deref() == Some("AXBrowser") {
            return true;
        }
        above = element.attr("AXParent");
    }
    false
}

/// Replace the selection of the list that directly holds all `elements` with
/// exactly those items, in one write, and read it back. Writes nothing when
/// they are not items of one list or the list is a column view.
pub fn select_exactly(elements: &[usize]) -> SetSelection {
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(200);
    let mut wanted: Vec<SelectableItem> = Vec::new();
    for &element in elements {
        let found = match selectable_item(element as AXUIElementRef) {
            Ok(found) => found,
            Err(reason) => return SetSelection::Refused(reason),
        };
        if let Some(first) = wanted.first() {
            if !found.list.is(&first.list) || !found.owner.is(&first.owner) {
                return SetSelection::Refused("the elements are not in the same list");
            }
        }
        if !wanted.iter().any(|other| other.item.is(&found.item)) {
            wanted.push(found);
        }
    }
    let Some(first) = wanted.first() else {
        return SetSelection::Refused("no element was given");
    };
    if in_column_view(&first.owner) {
        return SetSelection::Refused("selecting in a column view changes the folder it shows");
    }
    let place = |item: &SelectableItem| {
        let window = item.owner.attr("AXWindow");
        ["AXTitle", "AXDocument"].map(|name| window.as_ref().and_then(|w| w.text(name)))
    };
    let before = place(first);
    let array = CFArray::from_CFTypes(
        &wanted
            .iter()
            .map(|w| unsafe { CFType::wrap_under_get_rule(w.item.0 as CFTypeRef) })
            .collect::<Vec<_>>(),
    );
    let name = CFString::new(first.attribute);
    let _ = unsafe {
        AXUIElementSetAttributeValue(
            first.owner.0,
            name.as_concrete_TypeRef(),
            array.as_CFTypeRef(),
        )
    };
    let deadline = std::time::Instant::now() + SETTLE;
    loop {
        let now = first.owner.elements(first.attribute).unwrap_or_default();
        let selected = wanted
            .iter()
            .filter(|w| now.iter().any(|item| item.is(&w.item)))
            .count();
        let moved = place(first) != before
            || wanted.iter().any(|w| {
                !w.item
                    .attr("AXParent")
                    .is_some_and(|parent| parent.is(&w.list))
            });
        if selected == wanted.len() && now.len() == selected && !moved {
            return SetSelection::Exact { rows: selected };
        }
        if std::time::Instant::now() >= deadline {
            return SetSelection::Differs {
                wanted: wanted.len(),
                selected,
                others: now.len() - selected,
                moved,
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Whether an item offers opening as an action of its own, as a file in a
/// Finder window does: on the item (icon view) or on its name field (list
/// view). A single click on it only selects it. Any other item may act on a
/// click, so selecting it is no stand-in for one. A cell that opens is not
/// enough: the rows of Finder's sidebar have one, and a click there navigates.
fn opens_separately(item: &Held) -> bool {
    const MOST_CHILDREN: usize = 12;
    let opens = |element: &Held| {
        unsafe { copy_action_names(element.0) }
            .iter()
            .any(|action| action == "AXOpen")
    };
    if opens(item) {
        return true;
    }
    let children = |of: &Held| {
        let mut children = of.elements("AXChildren").unwrap_or_default();
        children.truncate(MOST_CHILDREN);
        children
    };
    let name_opens =
        |element: &Held| element.text("AXRole").as_deref() == Some("AXTextField") && opens(element);
    children(item)
        .iter()
        .any(|child| name_opens(child) || children(child).iter().any(name_opens))
}

/// Select the file at or above `element_ptr` alone, as a plain click on it
/// would. False when it is no such item, or the read-back does not show
/// exactly that item selected; the caller then still has to deliver a click.
pub fn select_only_file_item(element_ptr: usize) -> bool {
    let Ok(found) = selectable_item(element_ptr as AXUIElementRef) else {
        return false;
    };
    opens_separately(&found.item)
        && matches!(select_exactly(&[element_ptr]), SetSelection::Exact { .. })
}

/// The element that held an app's keyboard focus at one moment.
pub struct FocusedElement(Option<Held>);

impl FocusedElement {
    pub fn read(pid: i32) -> Self {
        Self(unsafe { focused_element_of_pid(pid) }.map(Held))
    }

    /// Whether the focus is where it was: on the same element, or still on
    /// none that the app names.
    pub fn is_current(&self, pid: i32) -> bool {
        match (&self.0, Self::read(pid).0) {
            (Some(before), Some(now)) => before.is(&now),
            (None, None) => true,
            _ => false,
        }
    }
}

impl Drop for SelectionReadback {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.target as CFTypeRef);
            for peer in self.previously_selected_peers.drain(..) {
                CFRelease(peer as CFTypeRef);
            }
        }
    }
}

/// Capture the nearest selectable container and its currently-selected peers.
/// Returns `None` when the platform does not expose a readable selection model;
/// callers must then leave the action unverifiable instead of inventing proof.
pub fn capture_nearest_container_selection(element_ptr: usize) -> Option<SelectionReadback> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role)
            && unsafe { copy_bool_attr(current, "AXSelected") }.is_some()
        {
            if !owns_current {
                unsafe { CFRetain(current as CFTypeRef) };
            }
            let target = current;
            let parent = unsafe { copy_element_attr(target, "AXParent") };
            let mut peers = Vec::new();
            let mut peer_model_observed = false;
            if let Some(parent) = parent {
                for child in unsafe { copy_children(parent) } {
                    let is_target =
                        unsafe { CFEqual(child as CFTypeRef, target as CFTypeRef) != 0 };
                    peer_model_observed |= is_target;
                    if !is_target && unsafe { copy_bool_attr(child, "AXSelected") } == Some(true) {
                        peers.push(child);
                    } else {
                        unsafe { CFRelease(child as CFTypeRef) };
                    }
                }
                unsafe { CFRelease(parent as CFTypeRef) };
            }
            return Some(SelectionReadback {
                role,
                target,
                peer_model_observed,
                previously_selected_peers: peers,
            });
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// The live `AXEnabled` read said the target is disabled, so nothing was sent.
/// Tools turn this into a structured `element_disabled` refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "refusing {action}: the target reports AXEnabled=false, so the app would ignore it. \
     Nothing was sent. Snapshot again and act once the element reports enabled"
)]
pub struct ElementDisabled {
    pub action: String,
}

impl ElementDisabled {
    pub const CODE: &'static str = "element_disabled";
}

fn ensure_ax_enabled(enabled: Option<bool>, action: &str) -> anyhow::Result<()> {
    if enabled == Some(false) {
        return Err(ElementDisabled {
            action: action.to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Refuse AX actions that macOS reports as disabled.
///
/// This must be checked immediately before dispatch rather than trusting the
/// cached snapshot value: foreground delivery can make a menu item live after
/// it was resolved, while backgrounding can disable it in the other direction.
pub fn ensure_ax_action_enabled(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
    ensure_ax_enabled(enabled, action)
}

/// How long a read made right after a foreground activation waits for a
/// control that reports disabled to become enabled.
const ACTIVATION_ENABLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(750);
const ACTIVATION_ENABLE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Like [`ensure_ax_action_enabled`], for a read made right after a foreground
/// activation. The window reports focus before the app has handled its
/// activation, so a control that is enabled only while the app is active can
/// still read `AXEnabled=false` for a moment. Re-read until it reports enabled
/// or the settle window ends, then refuse. A control that stays disabled costs
/// one settle window before the refusal.
pub fn ensure_ax_action_enabled_after_activation(
    element_ptr: usize,
    action: &str,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + ACTIVATION_ENABLE_SETTLE;
    loop {
        let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
        if enabled != Some(false) || std::time::Instant::now() >= deadline {
            return ensure_ax_enabled(enabled, action);
        }
        std::thread::sleep(ACTIVATION_ENABLE_POLL);
    }
}

/// Perform an AX action on a cached element.
pub fn perform_ax_action(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let advertised = unsafe { copy_action_names(element_ptr as AXUIElementRef) };
    let ax_action = crate::ax::actions::wire_name(&advertised, action)?;
    ensure_ax_action_enabled(element_ptr, ax_action)?;
    let err = unsafe { perform_action(element_ptr as AXUIElementRef, ax_action) };

    if err == kAXErrorSuccess {
        Ok(())
    } else {
        anyhow::bail!("AXUIElementPerformAction({action}) failed with error {err}")
    }
}

/// The AX action named by a tool's `action` argument. Accepts the short
/// names (`press`, `show_menu`, ...) and the tree's spelling (`showalternateui`,
/// `AXShowAlternateUI`). An unknown name is an error: falling back to AXPress
/// would press a control the caller meant only to reveal.
pub fn map_action(action: &str) -> anyhow::Result<&'static str> {
    let key: String = action
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_lowercase();
    let key = key.strip_prefix("ax").unwrap_or(&key);
    Ok(match key {
        "press" | "click" => "AXPress",
        "showmenu" | "rightclick" => "AXShowMenu",
        "pick" => "AXPick",
        "confirm" => "AXConfirm",
        "cancel" => "AXCancel",
        "open" => "AXOpen",
        "showalternateui" => "AXShowAlternateUI",
        "showdefaultui" => "AXShowDefaultUI",
        _ => anyhow::bail!(
            "unknown action \"{action}\": use press, show_menu, pick, confirm, cancel, open, \
             show_alternate_ui or show_default_ui"
        ),
    })
}

/// Set AXFocused=true on an element (for pre-focusing before key press).
pub fn focus_element(element_ptr: usize) -> anyhow::Result<()> {
    let err = unsafe { set_bool_attr_true(element_ptr as AXUIElementRef, "AXFocused") };
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        // Focus errors are often benign (element doesn't support focus).
        tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
        Ok(())
    }
}

/// Report whether `element_ptr` is the application's currently focused element.
///
/// This is a read-only confirmation for the foreground typing rung: an
/// `AXFocused` write can be accepted by the element and then immediately
/// clobbered when AppKit installs the window's remembered first responder, so
/// "the write returned success" is not evidence that focus stuck. Identity is
/// compared with `CFEqual` because the app hands back a fresh `AXUIElementRef`
/// for the same underlying element.
///
/// A `false` return is deliberately conservative: an app whose
/// `AXFocusedUIElement` is unreadable reports not-focused, which at worst costs
/// one extra re-apply.
pub fn is_element_focused(pid: i32, element_ptr: usize) -> bool {
    unsafe {
        let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
            return false;
        };
        let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        same
    }
}

/// Report whether `element_ptr` holds keyboard focus, by either readback.
///
/// The application's `AXFocusedUIElement` is the stronger signal, but for
/// web content (the Tauri fixture) in a background window it does not name
/// the DOM control even after the control took focus, so a targeted
/// background `press_key` was refused although the key would have landed.
/// Accept the control's own `AXFocused = true` too. A write that AppKit
/// clobbered reads back `false` either way.
pub fn element_has_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    is_element_focused(pid, element_ptr)
        || unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXFocused") } == Some(true)
}

#[derive(Debug, thiserror::Error)]
#[error("the addressed element did not acquire keyboard focus; no key was dispatched")]
pub struct KeyFocusUnconfirmed;

/// Focus `target` and confirm it holds keyboard focus before `dispatch` runs.
/// A target whose focus is not confirmed within 200ms fails with
/// [`KeyFocusUnconfirmed`] and nothing is dispatched; `None` dispatches as is.
pub fn with_confirmed_key_focus<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if let Some(target) = target {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            focus(target)?;
            if is_focused(target) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(KeyFocusUnconfirmed.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    dispatch()
}

#[cfg(test)]
mod tests {
    #[test]
    fn action_names_accept_the_tree_spelling_and_refuse_unknown_ones() {
        use super::map_action;
        assert_eq!(map_action("press").unwrap(), "AXPress");
        assert_eq!(
            map_action("show_alternate_ui").unwrap(),
            "AXShowAlternateUI"
        );
        assert_eq!(map_action("showalternateui").unwrap(), "AXShowAlternateUI");
        assert_eq!(map_action("AXShowDefaultUI").unwrap(), "AXShowDefaultUI");
        assert_eq!(map_action("right_click").unwrap(), "AXShowMenu");
        // An unknown name must not fall back to pressing the control.
        assert!(map_action("hover").is_err());
    }

    use super::*;

    #[test]
    fn disabled_elements_are_refused_before_dispatch() {
        let error = ensure_ax_enabled(Some(false), "AXPick").unwrap_err();
        let disabled = error
            .downcast_ref::<ElementDisabled>()
            .expect("a disabled target is a typed refusal");
        assert_eq!(disabled.action, "AXPick");
        let message = error.to_string();
        assert!(message.contains("AXEnabled=false"));
        // A foreground retry does not enable a disabled control.
        assert!(!message.contains("foreground"));
        assert!(!message.contains("bring_to_front"));
    }

    #[test]
    fn enabled_or_unreported_state_is_allowed() {
        assert!(ensure_ax_enabled(Some(true), "AXPress").is_ok());
        assert!(ensure_ax_enabled(None, "AXPress").is_ok());
    }

    #[test]
    fn selection_fallback_is_limited_to_collection_item_roles() {
        for role in ["AXRow", "AXCell", "AXListItem", "AXImage"] {
            assert!(is_selectable_container_role(role), "{role}");
        }
        for role in ["AXButton", "AXTextField", "AXWindow", "AXOutline"] {
            assert!(!is_selectable_container_role(role), "{role}");
        }
    }
}
