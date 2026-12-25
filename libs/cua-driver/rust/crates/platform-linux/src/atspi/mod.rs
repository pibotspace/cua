// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AT-SPI accessibility tree walking for Linux.
//!
//! AT-SPI2 is exposed over D-Bus. We talk to it natively in Rust via the
//! `atspi` crate (zbus) — no Python, `pyatspi`, or GObject-introspection
//! typelibs are required at runtime. The async zbus calls run on a shared
//! background Tokio runtime; the public functions stay synchronous because
//! callers invoke them inside `tokio::task::spawn_blocking`.
//!
//! When the AT-SPI bus is unavailable (or the app exposes no a11y tree) we
//! fall back to a minimal X11 property tree (window title + role) via x11rb.

use self::snapshot as cache;
use anyhow::Result;

pub mod native;
pub mod snapshot;
pub use native::ensure_listener_active;
pub use native::InputMayHaveLanded;
pub use snapshot::Snapshots;

/// Whether `error` reports AT-SPI input that was sent and may have taken
/// effect ([`InputMayHaveLanded`]). Such input must not be sent again by
/// another route, and the result must not say that nothing was delivered.
pub fn input_may_have_landed(error: &anyhow::Error) -> bool {
    error.is::<InputMayHaveLanded>()
}

/// Whether `error` says that the addressed element itself took no text
/// ([`native::InsertDeclined`]), so that nothing was written.
pub fn insert_was_declined(error: &anyhow::Error) -> bool {
    error.is::<native::InsertDeclined>()
}

/// The outcome of an action whose effect the caller reads back from the UI
/// before deciding anything. One that failed after it was sent may have
/// acted, so it counts as sent and the readback decides; a refusal there
/// would hide what it did. Other errors are returned.
pub fn action_sent<T>(result: Result<T>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error) if input_may_have_landed(&error) => {
            tracing::debug!("action may have acted, reading it back: {error:#}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[test]
fn an_action_that_may_have_acted_is_read_back_not_refused() {
    let sent = anyhow::Error::new(InputMayHaveLanded(
        "doAction failed: raised after acting".into(),
    ));
    assert!(action_sent(Err::<(), _>(sent.context("the exact checkbox action"))).is_ok());
    assert!(action_sent(Ok(("click".to_owned(), false, false))).is_ok());
    let unsent = action_sent(Err::<(), _>(anyhow::anyhow!("no Action interface")));
    assert_eq!(unsent.unwrap_err().to_string(), "no Action interface");
}

/// Stable address on one AT-SPI bus connection, including the owning frame.
/// Unique bus names prevent a restarted process from reusing an observed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtspiIdentity {
    pub bus_name: String,
    pub path: String,
    pub frame_bus_name: String,
    pub frame_path: String,
}

#[derive(Clone, Debug)]
pub struct AtspiNode {
    pub element_index: Option<usize>,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    /// A field one can type into whose text could not be read, which is not an
    /// empty one ([`native::VALUE_NOT_READ`]).
    pub value_unread: bool,
    /// Checked state when the accessibility backend exposes one for a toggle.
    pub checked: Option<bool>,
    /// Enabled state when the accessibility backend returned a state set.
    pub enabled: Option<bool>,
    /// Toggle/selection state for selectable controls.
    pub selected: Option<bool>,
    /// Keyboard-focus state when the native AT-SPI state set is available.
    /// Browser consent uses this as structural contradiction evidence; it is
    /// never inferred from a localized accessible name.
    pub focused: Option<bool>,
    pub description: Option<String>,
    /// Exact document URI reported by the AT-SPI Document interface. Unlike a
    /// localized title or accessible name, this identifies the rendered page.
    pub document_uri: Option<String>,
    pub actions: Vec<String>,
    /// For AT-SPI: element_key = element_index as u64.
    /// For X11 fallback: element_key = xid.
    pub element_key: u64,
    pub identity: Option<AtspiIdentity>,
    /// Depth in the markdown tree (0 = top-level window child).
    /// Defaults to 0 when not tracked (e.g. X11 fallback path).
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any.
    /// Mirrors what the markdown indent shows.
    pub parent_element_index: Option<usize>,
    /// True when the native AT-SPI walker observed this node below renderer
    /// web content. Browser-owned consent UI must never match such nodes.
    pub in_web_content: bool,
    /// D-Bus identity of the node (bus name, object path) for a native AT-SPI
    /// walk; `None` for the X11 property fallback and test fixtures. Lets a
    /// later per-index action re-open the exact object from a cached snapshot.
    pub object_ref: Option<native::ObjectRef>,
}

pub struct AtspiTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<AtspiNode>,
    /// Display-only rows of a native walk, unfiltered by `query`. Empty for
    /// the X11 property fallback, which observes none.
    pub observations: Vec<cua_driver_contract::WindowObservation>,
    pub bounds: Vec<(usize, i32, i32, u32, u32)>,
    /// True only for a native AT-SPI walk. The X11 property fallback is a
    /// partial discovery aid and must not prove verification predicates.
    pub trusted: bool,
    /// Machine-readable reason when a native walk failed in a way that is more
    /// specific than ordinary AT-SPI unavailability.
    pub degraded_reason: Option<String>,
    /// True when a caller-supplied `xid` was proven to correspond to exactly one
    /// of the application's top-levels, so these nodes are that window's and no
    /// other's. AT-SPI publishes one tree per process, so an application-scoped
    /// snapshot of a multi-window app carries every window's controls; callers
    /// that act on behalf of an exact native window must require this.
    pub window_scoped: bool,
    /// True when the walk stopped before exhausting the application's tree
    /// (deadline, node budget, unresponsive app, application lookup timeout).
    /// `nodes` is then a pre-order *prefix* of the real tree: every index in it
    /// is valid, but elements after the cut are simply absent.
    pub truncated: bool,
    /// Machine-readable reason when `truncated`: `timeout`, `node_budget`,
    /// `app_unresponsive`, `app_lookup_timeout`, `huge_container`.
    pub truncation_reason: Option<String>,
    /// Nodes fully visited by the native walk (0 for the fallback tree).
    pub nodes_visited: usize,
    /// Nodes discovered but not visited when the walk stopped (lower bound).
    pub nodes_pending: usize,
    /// False when the bounds phase ran out of time; some indexed elements then
    /// carry no frame even though they exist.
    pub bounds_complete: bool,
    /// Wall time the native snapshot took (walk + bounds), in milliseconds.
    pub elapsed_ms: u128,
}

/// Total budget for callers that did not ask for one (browser flows, the
/// page tool, `walk_tree`). Bounds the WHOLE operation including retries —
/// previously the cold-registry retry loop could take 4 × 25 s.
pub const DEFAULT_WALK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

impl AtspiTreeResult {
    fn from_walked(walked: native::WalkedTree, query: Option<&str>) -> Self {
        let md = match query {
            Some(q) => cua_driver_core::element_query::filter_tree(&walked.markdown, q),
            None => walked.markdown,
        };
        let (truncated, truncation_reason, nodes_visited, nodes_pending) = match &walked.truncation
        {
            Some(t) => (true, Some(t.reason.to_owned()), t.visited, t.pending),
            None => (false, None, walked.nodes.len(), 0),
        };
        AtspiTreeResult {
            tree_markdown: md,
            nodes: walked.nodes,
            observations: walked.observations,
            bounds: walked.bounds,
            trusted: true,
            degraded_reason: None,
            window_scoped: walked.window_scoped,
            truncated,
            truncation_reason,
            nodes_visited,
            nodes_pending,
            bounds_complete: walked.bounds_complete,
            elapsed_ms: walked.elapsed.as_millis(),
        }
    }
}

/// Walk the AT-SPI tree for a window identified by (pid, xid).
/// Falls back to a minimal X11 property tree if AT-SPI is unavailable.
pub fn walk_tree(pid: u32, xid: u64, query: Option<&str>) -> AtspiTreeResult {
    walk_tree_bounded(pid, xid, query, None, None)
}

/// Best-effort accessibility snapshot for synchronous trajectory evidence.
///
/// Recording brackets an action with before/after captures, so it must use a
/// smaller budget than the transport's tool-call deadline. Unlike the
/// interactive tree walker, evidence capture makes one attempt and accepts an
/// unavailable tree when the target renderer is blocked.
pub(crate) fn walk_tree_for_recording(
    pid: u32,
    xid: u64,
    timeout: std::time::Duration,
) -> AtspiTreeResult {
    if let Ok(Some(walked)) = native::walk_tree_bounded_with_timeout(pid, xid, None, None, timeout)
    {
        if !walked.markdown.is_empty() {
            return AtspiTreeResult::from_walked(walked, None);
        }
    }
    walk_via_x11_properties(xid, None)
}

/// Walk the AT-SPI tree with caller-supplied caps. `None` for either cap
/// means "use the walker's built-in default" (5 000 nodes; unlimited depth).
/// These caps protect against Electron / large web apps that
/// produce 10k+ element trees and blow context windows.
pub fn walk_tree_bounded(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> AtspiTreeResult {
    walk_tree_bounded_within(
        pid,
        xid,
        query,
        max_elements,
        max_depth,
        DEFAULT_WALK_TIMEOUT,
    )
}

/// [`walk_tree_bounded`] with an explicit wall-clock budget for the WHOLE
/// operation: the cold-registry retry loop, the tree walk and the bounds
/// phase all share `timeout`. A walk that runs out of budget returns the
/// partial tree with `truncated = true` rather than nothing.
pub fn walk_tree_bounded_within(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: std::time::Duration,
) -> AtspiTreeResult {
    // Native AT-SPI (most complete). On a COLD launch the Qt6 (and some GTK)
    // AT-SPI bridge registers lazily — the first walk against a freshly
    // launched app can come back with just the root window (element_count=1,
    // no children) because `org.a11y.atspi.Registry` hasn't finished
    // enumerating the app's tree yet. Retry a few times with a short backoff
    // while the tree is suspiciously root-only, so the first get_window_state
    // after launch returns the real tree instead of an empty one. See #1927.
    // Every retry runs against what is LEFT of the caller's budget.
    const MAX_ATTEMPTS: usize = 4;
    const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(150);
    let started = std::time::Instant::now();
    let mut native_failure = None;
    let mut last_partial: Option<native::WalkedTree> = None;
    for attempt in 0..MAX_ATTEMPTS {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match native::walk_tree_bounded_with_timeout(pid, xid, max_elements, max_depth, remaining) {
            Ok(Some(walked)) => {
                // `nodes.len() <= 1` == only the root window resolved: the
                // cold-registry symptom. Accept any real tree immediately; only
                // keep waiting on the degenerate case, and accept it anyway on the
                // final attempt rather than discarding a (minimal) valid result.
                // A truncated walk is never the cold-registry symptom — retrying
                // it would only burn the budget again.
                let is_last = attempt == MAX_ATTEMPTS - 1
                    || timeout.saturating_sub(started.elapsed()) <= RETRY_BACKOFF;
                if !walked.markdown.is_empty()
                    && (walked.nodes.len() > 1 || walked.truncation.is_some() || is_last)
                {
                    return AtspiTreeResult::from_walked(walked, query);
                }
                if walked.truncation.is_some() {
                    // Out of time before the application even answered.
                    last_partial = Some(walked);
                    break;
                }
                if !walked.markdown.is_empty() {
                    last_partial = Some(walked);
                }
            }
            Ok(None) => {}
            Err(error) => native_failure = Some(error.to_string()),
        }
        if attempt < MAX_ATTEMPTS - 1 {
            std::thread::sleep(RETRY_BACKOFF);
        }
    }
    if let Some(walked) = last_partial {
        if !walked.markdown.is_empty() || walked.truncation.is_some() {
            let mut result = AtspiTreeResult::from_walked(walked, query);
            if result.nodes.is_empty() {
                // Nothing came back in time: the X11 property tree is the
                // best discovery aid, but say WHY it is all we have.
                let mut fallback = walk_via_x11_properties(xid, query);
                fallback.truncated = true;
                fallback.truncation_reason = result.truncation_reason.take();
                fallback.elapsed_ms = started.elapsed().as_millis();
                fallback.degraded_reason = Some(match fallback.truncation_reason.as_deref() {
                    Some("app_unresponsive") => "atspi_app_unresponsive: the application is \
                        registered with AT-SPI but did not answer GetChildren; its accessibility \
                        bridge may still be initialising (LibreOffice does this on first launch) \
                        - retry after a moment or with a larger timeout_ms"
                        .to_owned(),
                    _ => "atspi_walk_timed_out: the application did not answer AT-SPI within \
                        timeout_ms; retry with a larger timeout_ms"
                        .to_owned(),
                });
                return fallback;
            }
            return result;
        }
    }

    // Fallback: X11 window properties as minimal tree.
    let mut fallback = walk_via_x11_properties(xid, query);
    fallback.elapsed_ms = started.elapsed().as_millis();
    fallback.degraded_reason = empty_walk_reason(native_failure, pid);
    fallback
}

/// Why a walk came back with no tree: the walk's own failure, else what the
/// process's environment can explain.
fn empty_walk_reason(native_failure: Option<String>, pid: u32) -> Option<String> {
    native_failure
        .map(|error| format!("atspi_walk_failed: {error}"))
        .or_else(|| process_bridge_reason(pid))
}

/// `NO_AT_BRIDGE=1` in a process's environment, as a reason. Electron sets it
/// for itself, so anything started from an Electron terminal or agent host
/// inherits it. GTK3 and other apps using at-spi2-atk then stay off the
/// accessibility bus. GTK4 and Qt ignore it (measured on KWin 6.6.6), so this
/// says what the variable does, not that this process stayed off.
fn bridge_disabled_reason(environ: &[u8]) -> Option<String> {
    environ
        .split(|&byte| byte == 0)
        .any(|entry| entry == b"NO_AT_BRIDGE=1")
        .then(|| {
            "atspi_bridge_disabled: the target runs with NO_AT_BRIDGE=1, which keeps GTK3 and \
             other ATK apps off the accessibility bus. Start it with launch_app, or with that \
             variable unset, to get its tree."
                .to_owned()
        })
}

fn process_bridge_reason(pid: u32) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    bridge_disabled_reason(&environ)
}

/// Why no list shows a window for `pid`, when its environment can explain it.
/// Only on Wayland: there a window that stays off the accessibility bus can have
/// no attested pid. An X11 window is listed whatever the variable says.
pub fn unlisted_window_note(pid: u32) -> Option<String> {
    crate::wayland::is_wayland()
        .then(|| process_bridge_reason(pid))
        .flatten()
}

/// The error for a pid with no window to choose. Blocks, so call it off the
/// async runtime.
pub fn no_windows_error(pid: u32) -> String {
    let note = unlisted_window_note(pid)
        .filter(|_| crate::wayland::list_windows_dispatch(Some(pid)).is_empty());
    no_windows_message(pid, note)
}

fn no_windows_message(pid: u32, note: Option<String>) -> String {
    let advice = format!("No windows found for pid {pid}. Provide window_id.");
    match note {
        Some(note) => format!("{advice} {note}"),
        None => advice,
    }
}

/// Perform the first advertised action on element `idx` within pid's app tree.
/// Returns `Ok((action_name, suspected_noop, unacknowledged))` on success —
/// `suspected_noop` is true when the actuated node looked like a silent
/// no-op (a passive display role, or no advertised action), so the caller
/// can surface `effect: "suspected_noop"`. `unacknowledged` is true when the
/// `doAction` D-Bus reply never arrived in time: the toolkit may still be
/// processing the request (e.g. behind a nested dialog loop), so neither
/// acceptance nor effect is known — the caller must report this as
/// `unverifiable` with an explicit note, never as a plain confirmed/dispatched
/// success.
pub fn perform_action(pid: u32, idx: usize) -> Result<(String, bool, bool)> {
    if let Some(observed) = cache::cached_element(pid, None, idx) {
        return TokenElement::new(idx, observed, WindowProof::NotRequired)
            .act(native::perform_action_ref, |idx| {
                native::perform_action(pid, idx)
            });
    }
    native::perform_action(pid, idx)
}

pub fn perform_action_walked(pid: u32, xid: u64, node: &AtspiNode) -> Result<(String, bool, bool)> {
    let (identity, object_ref) = walked_object(node)?;
    require_window_element(pid, xid, WindowElement::Identity(identity))?;
    native::perform_action_ref(object_ref)
}

/// The proven identity and the D-Bus object of a walked node: what an action
/// on that node addresses.
fn walked_object(node: &AtspiNode) -> Result<(AtspiIdentity, &native::ObjectRef)> {
    match (&node.identity, &node.object_ref) {
        (Some(identity), Some(object_ref)) => Ok((identity.clone(), object_ref)),
        _ => Err(anyhow::anyhow!(
            "the walked element has no proven AT-SPI identity"
        )),
    }
}

/// [`perform_action`] on the exact object a snapshot observed. Never re-walks
/// or retargets by index: when the object is gone the error downcasts to
/// [`native::CachedElementGone`] so the caller can refuse as stale.
pub fn perform_action_observed(element: &cache::CachedElement) -> Result<(String, bool, bool)> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::perform_action_ref(object_ref)
}

/// Whether the exact object a snapshot observed is on screen right now
/// (its own state set carries `Showing`). Never re-walks.
pub fn element_showing_observed(element: &cache::CachedElement) -> Result<bool> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::element_showing_ref(object_ref)
}

/// Whether the element a snapshot observed is in a web page its window no
/// longer shows. False when that cannot be told. Never re-walks.
pub fn is_on_a_page_left(element: &cache::CachedElement) -> bool {
    element.in_web_content
        && element
            .object_ref
            .as_ref()
            .is_some_and(native::is_on_a_page_left_ref)
}

/// Whether the exact object a snapshot observed is enabled right now. `None`
/// when it exposes no state set. Never re-walks.
pub fn element_enabled_observed(element: &cache::CachedElement) -> Result<Option<bool>> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::element_enabled_ref(object_ref)
}

/// Give an indexed AT-SPI element keyboard focus without activating its window.
pub fn focus_element(pid: u32, idx: usize) -> Result<bool> {
    if let Some(observed) = cache::cached_element(pid, None, idx) {
        return focus_token(
            pid,
            &TokenElement::new(idx, observed, WindowProof::NotRequired),
        );
    }
    native::focus_element(pid, idx)
}

pub use native::ScrollProgress;

pub fn scroll_element(
    pid: u32,
    idx: usize,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    native::scroll_element(pid, &WindowElement::Index(idx), direction, amount, by)
}

/// Enumerate top-level windows from the AT-SPI registry. The window-listing
/// fallback for Wayland compositors without `zwlr_foreign_toplevel_management`
/// (GNOME Mutter / KDE KWin), where native apps have no X11 XID. Returns one
/// entry per application top-level frame with a synthetic, stable `xid` that
/// round-trips into the by-pid AT-SPI element flow. See [`native::list_windows`].
pub fn list_windows(filter_pid: Option<u32>) -> Vec<crate::x11::WindowInfo> {
    native::list_windows(filter_pid)
}

/// Resolve a window-local pixel to the actionable AT-SPI element at that point
/// and perform its primary action — the no-focus-steal way to land a *pixel*
/// click on toolkits (GTK) that drop synthetic X11 pointer events. Returns
/// `Ok(Some(action))` when an element was actuated, `Ok(None)` when no
/// actionable element covers the point (caller falls back to the X11 path).
pub fn perform_action_at_point(pid: u32, win_x: i32, win_y: i32) -> Result<Option<AtPointHit>> {
    perform_action_at_point_in(pid, 0, win_x, win_y, false)
}

pub use native::is_focus_taking_role;
pub use native::AtPointHit;

/// [`perform_action_at_point`] for a known window, in three rungs that never
/// re-walk the tree first:
/// 1. the frames cached by the last `get_window_state` snapshot of (pid, xid);
/// 2. the toolkit's own `Component.GetAccessibleAtPoint` descent (O(depth));
/// 3. the historical bounded full-walk hit-test (last resort, short budget).
///
/// `skip_focus_roles`: the caller has a real pointer route to fall back to, so
/// an entry / spin button / table cell under the point (whose `doAction` does
/// not give it the keyboard focus a following `type_text` needs) is left
/// alone and `Ok(None)` is returned; see [`is_focus_taking_role`].
pub fn perform_action_at_point_in(
    pid: u32,
    xid: u64,
    win_x: i32,
    win_y: i32,
    skip_focus_roles: bool,
) -> Result<Option<AtPointHit>> {
    if native::may_be_a_neighbour(pid, xid, win_x, win_y) {
        // Every rung below would go by the same places.
        tracing::debug!("({win_x}, {win_y}) may be another element's; no AT-SPI press there");
        return Ok(None);
    }
    if xid != 0 {
        if let Some((ox, oy)) = native::x11_window_origin(xid) {
            if let Some(popup) = crate::input::popup_under_screen_point(win_x + ox, win_y + oy) {
                if popup.window != xid {
                    // A popup menu / popover covers the point. The window's
                    // own accessibles under it are not what the caller sees;
                    // the real pointer press reaches the popup item (or the
                    // caller names the popup as window_id and lands here
                    // with popup.window == xid).
                    tracing::debug!(
                        "point ({}, {}) is under {}; skipping the AT-SPI at-point tier for window {xid}",
                        win_x + ox,
                        win_y + oy,
                        popup.describe()
                    );
                    return Ok(None);
                }
            }
            if let Some((idx, element)) = cache::hit_test(pid, xid, win_x + ox, win_y + oy) {
                if skip_focus_roles && is_focus_taking_role(&element.role) {
                    return Ok(None);
                }
                if native::is_container_role(&element.role)
                    || native::is_web_document_role(&element.role)
                {
                    // The cached snapshot's smallest covering element is a
                    // container (list / icon view / pane): its activation
                    // opens the current selection, not the item under the
                    // point. Let the live hit-test find the item.
                    tracing::debug!(
                        "cached hit-test element {idx} (pid {pid}) is a {} container; skipping",
                        element.role
                    );
                } else if is_on_a_page_left(&element) {
                    tracing::debug!(
                        "cached hit-test element {idx} (pid {pid}) is in a page its window no \
                         longer shows; skipping"
                    );
                } else if let Some(object_ref) = element.object_ref {
                    match native::perform_action_ref(&object_ref) {
                        Ok((action, _, _)) => {
                            return Ok(Some(AtPointHit::fired(
                                action,
                                element.role.clone(),
                                String::new(),
                                object_ref.path.clone(),
                            )))
                        }
                        Err(error) if input_may_have_landed(&error) => return Err(error),
                        Err(error) => tracing::debug!(
                            "cached hit-test element {idx} (pid {pid}) failed: {error:#}"
                        ),
                    }
                }
            }
        }
    }
    walk_unless_fired(
        native::perform_action_at_point_in(pid, xid, win_x, win_y, skip_focus_roles),
        || native::perform_action_at_point(pid, xid, win_x, win_y, skip_focus_roles),
    )
}

/// The `GetAccessibleAtPoint` tier's outcome decides whether the full-walk
/// tier runs. Only a miss (or a failure before anything was sent) walks: a
/// hit, which includes a `doAction` that did not answer, or input that may
/// have landed ends the click, since walking would send the action again.
fn walk_unless_fired(
    live: Result<Option<AtPointHit>>,
    walk: impl FnOnce() -> Result<Option<AtPointHit>>,
) -> Result<Option<AtPointHit>> {
    match live {
        Ok(Some(hit)) => return Ok(Some(hit)),
        Ok(None) => {}
        Err(error) if input_may_have_landed(&error) => return Err(error),
        Err(error) => tracing::debug!("GetAccessibleAtPoint hit-test failed: {error:#}"),
    }
    walk()
}

/// Resolve a *screen* pixel to the indexable element whose reconstructed screen
/// frame covers it and fire its primary action by `element_index` — the
/// vision/pixel click that lands on Wayland (no pointer injection) and on GTK4
/// generally (no `CoordType::Screen`, which reports (0,0)). See
/// [`native::perform_action_at_screen_point`].
pub fn perform_action_at_screen_point(
    pid: u32,
    xid: u64,
    screen_x: i32,
    screen_y: i32,
) -> Result<Option<String>> {
    native::perform_action_at_screen_point(pid, xid, screen_x, screen_y)
}

/// Try to type text into any editable field in the window via AT-SPI EditableText.
/// This works for unfocused windows if the toolkit exposes EditableText (Qt6, some GTK).
/// For Qt5, which doesn't expose widgets when unfocused, this will return Err.
/// Returns Ok if an editable was found and text was set, Err otherwise.
pub fn type_into_editable(pid: u32, text: &str) -> Result<()> {
    native::type_into_editable(pid, text)
}

/// Set the text value of element `idx` within pid's app tree via AT-SPI.
/// Tries `EditableText.set_text_contents(value)` first, then
/// `Value.set_current_value(float)`.
pub fn set_value(pid: u32, idx: usize, value: &str) -> Result<()> {
    native::set_value(pid, idx, value)
}

/// A combo box or list without an editable value: pick the option `value`
/// names through the element's `Selection`. `None` when it lists no
/// selectable options (the caller keeps its no-value-route error).
fn select_option(object_ref: &native::ObjectRef, value: &str) -> Option<Result<()>> {
    match native::select_option_ref(object_ref, value) {
        Ok(native::OptionPick::Picked { .. }) => Some(Ok(())),
        Ok(native::OptionPick::NoMatch { options }) => Some(Err(no_such_option(value, &options))),
        Ok(native::OptionPick::NoOptions | native::OptionPick::Unavailable) => None,
        Err(error) => Some(Err(error)),
    }
}

pub(crate) fn no_such_option(value: &str, options: &[String]) -> anyhow::Error {
    if options.is_empty() {
        return anyhow::anyhow!(
            "{}: no option {value:?}; it lists no options",
            native::NO_SUCH_OPTION
        );
    }
    anyhow::anyhow!(
        "{}: no option {value:?}; options: {options:?}",
        native::NO_SUCH_OPTION
    )
}

/// Insert `text` into a GUI app's editable field via AT-SPI EditableText —
/// focus-free and toolkit-agnostic, unlike X11 key injection which only reaches
/// the *focused* toplevel's focused widget. Targets the focused editable element
/// if the toolkit exposes one, else the first editable element in the tree.
/// Returns Ok(true) if text was inserted, Ok(false) if the app exposes no
/// editable element (so the caller can fall back), Err on an AT-SPI failure.
pub fn insert_text(pid: u32, text: &str) -> Result<bool> {
    native::insert_text(pid, text)
}

/// Classify what holds keyboard focus so `type_text` can target the focused
/// widget (the thing just clicked) instead of the first editable anywhere:
/// `Some(true)` = focused editable, `Some(false)` = focused non-editable input
/// (spreadsheet cell, terminal, canvas), `None` = nothing focused / unreachable.
pub fn focused_is_editable(pid: u32) -> Result<Option<bool>> {
    native::focused_is_editable(pid)
}

/// `(role, name)` of the accessible holding the widget focus, from the
/// focus-event log only (no tree walk). See `native::focused_control`.
pub fn focused_control(pid: u32) -> Option<(String, String)> {
    native::focused_control(pid)
}

pub fn get_element_bounds(pid: u32, idx: usize) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = cached_bounds(pid, None, idx) {
        return Ok(bounds);
    }
    native::get_element_bounds(pid, idx)
}

pub fn get_element_bounds_for_window(
    pid: u32,
    xid: u64,
    idx: usize,
) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = cached_bounds(pid, Some(xid), idx) {
        return Ok(bounds);
    }
    native::get_element_bounds_for_window(pid, xid, idx)
}

/// Bounds for element `idx` from the last snapshot of (pid, xid): the frame
/// the snapshot recorded, or — when the snapshot ran out of bounds budget —
/// one `GetExtents` on the cached object identity. `None` only when the
/// snapshot never saw the element (or the object is gone), in which case the
/// caller re-walks.
fn cached_bounds(pid: u32, xid: Option<u64>, idx: usize) -> Option<(i32, i32, u32, u32)> {
    let element = cache::cached_element(pid, xid, idx)?;
    if let Some(bounds) = element.bounds {
        return Some(bounds);
    }
    let object_ref = element.object_ref.as_ref()?;
    match native::element_bounds_ref(object_ref, pid, xid.unwrap_or(0), element.in_web_content) {
        Ok(bounds) => Some(bounds),
        Err(error) => {
            tracing::debug!(
                "cached element {idx} (pid {pid}) bounds lookup failed, re-resolving: {error:#}"
            );
            None
        }
    }
}

pub use native::{is_window_membership_unproven, WindowElement, WindowProof};

/// Whether `get_window_state` may bind this snapshot's elements to window
/// `xid` as element tokens. See [`native::snapshot_binds_window_for`].
pub fn snapshot_binds_window(pid: u32, xid: u64, window_scoped: bool, trusted: bool) -> bool {
    native::snapshot_binds_window_for(pid, xid, window_scoped, trusted)
}

/// Prove from a fresh walk that `element` still belongs to window `xid`
/// before acting for that window. See [`native::require_window_element`].
pub fn require_window_element(pid: u32, xid: u64, element: WindowElement) -> Result<WindowProof> {
    native::require_window_element(pid, xid, element)
}

/// The element an element token names, carried from token resolution to the
/// action. Every action addresses `observed`, the object the token's own
/// snapshot saw, never the index in another snapshot of the process.
#[derive(Clone, Debug)]
pub struct TokenElement {
    /// Position in the token's snapshot, for messages and re-resolution.
    pub index: usize,
    pub observed: cache::CachedElement,
    /// Where no window proof applies (X11, Hyprland, compositors without a
    /// GNOME Shell), an action whose observed object fails re-resolves
    /// `index` in a fresh application walk, as before. After a window proof
    /// it never does, so a gone object is a stale token.
    pub may_reresolve: bool,
}

impl TokenElement {
    pub fn new(index: usize, observed: cache::CachedElement, proof: WindowProof) -> Self {
        Self {
            index,
            observed,
            may_reresolve: proof == WindowProof::NotRequired,
        }
    }

    /// What `contents` shows to the caller.
    pub fn shown(&self, contents: native::Contents) -> Option<String> {
        let web_spin =
            self.observed.in_web_content && self.observed.role.eq_ignore_ascii_case("spin button");
        contents.shown(web_spin)
    }

    /// Whether the element holds a secret that no result may quote.
    pub fn is_password(&self) -> bool {
        self.observed.role.to_ascii_lowercase().contains("password")
    }

    /// The D-Bus object every token action addresses first.
    pub fn object(&self) -> Result<&native::ObjectRef> {
        self.observed.object_ref.as_ref().ok_or_else(|| {
            native::CachedElementGone("observed element has no D-Bus address".into()).into()
        })
    }

    /// Act on the observed object. When that fails, re-resolve the index with
    /// `by_index` only if `may_reresolve` allows it.
    fn act<T>(
        &self,
        on_object: impl FnOnce(&native::ObjectRef) -> Result<T>,
        by_index: impl FnOnce(usize) -> Result<T>,
    ) -> Result<T> {
        let error = match self.object().and_then(on_object) {
            Ok(done) => return Ok(done),
            Err(error) => error,
        };
        // Input that may have landed is never sent again by index.
        if !self.may_reresolve || input_may_have_landed(&error) {
            return Err(error);
        }
        tracing::debug!(
            "observed element {} action failed, re-resolving: {error:#}",
            self.index
        );
        by_index(self.index)
    }
}

/// Give the token's element keyboard focus without activating its window.
pub fn focus_token(pid: u32, token: &TokenElement) -> Result<bool> {
    token.act(native::focus_element_ref, |idx| {
        native::focus_element(pid, idx)
    })
}

/// See [`native::require_gtk4_click_focus`].
pub fn require_click_focus(pid: u32, token: &TokenElement) -> Result<()> {
    native::require_gtk4_click_focus(pid, token.object().ok())
}

/// The addressed element does not show the keyboard focus, so nothing was sent.
#[derive(Debug)]
pub struct FocusUnconfirmed {
    index: usize,
    detail: Option<String>,
}

impl FocusUnconfirmed {
    pub const CODE: &'static str = "target_focus_unconfirmed";

    pub fn new(index: usize, detail: Option<String>) -> Self {
        Self { index, detail }
    }
}

impl std::fmt::Display for FocusUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "element {} does not show the keyboard focus, so nothing was sent",
            self.index
        )?;
        self.detail
            .as_ref()
            .map_or(Ok(()), |detail| write!(f, " ({detail})"))
    }
}

impl std::error::Error for FocusUnconfirmed {}

/// Turn what a focus request came to into leave to send keys.
fn require_focus(index: usize, focused: Result<bool>) -> Result<()> {
    let detail = match focused {
        Ok(true) => return Ok(()),
        Ok(false) => None,
        Err(error) if error.is::<native::CachedElementGone>() => return Err(error),
        Err(error) => Some(format!("{error:#}")),
    };
    Err(FocusUnconfirmed::new(index, detail).into())
}

#[cfg(test)]
#[test]
fn keys_need_an_element_that_shows_the_focus() {
    assert!(require_focus(4, Ok(true)).is_ok());
    for (focused, detail) in [
        (Ok(false), None),
        (Err(anyhow::anyhow!("not supported")), Some("not supported")),
    ] {
        let error = require_focus(4, focused).unwrap_err();
        let unconfirmed = error.downcast_ref::<FocusUnconfirmed>().unwrap();
        assert_eq!(unconfirmed.detail.as_deref(), detail);
        assert!(error.to_string().contains("nothing was sent"));
    }
    assert!(is_window_role("Frame") && is_window_role("window"));
    assert!(!is_window_role("text box") && !is_window_role("internal frame"));
    // A page may hold these too, so they have to show the focus.
    assert!(!is_window_role("dialog") && !is_window_role("alert"));
}

/// Whether the element is surely a window of its own. Dialogs and alerts are
/// left out: a web page has them inside its window.
fn is_window_role(role: &str) -> bool {
    role.eq_ignore_ascii_case("frame") || role.eq_ignore_ascii_case("window")
}

/// Inside a foreground transaction, which has brought the token's window to
/// the front: give the token's element the focus for a key or shortcut. A
/// window has it then; anything else must show it.
pub fn focus_token_in_front(pid: u32, token: &TokenElement) -> Result<()> {
    if is_window_role(&token.observed.role) {
        return Ok(());
    }
    require_focus(token.index, focus_token(pid, token))
}

/// [`focus_token`] for real keys that insert at the caret; see
/// [`native::focus_for_keys_ref`].
pub fn focus_token_for_keys(
    pid: u32,
    token: &TokenElement,
    selection_made_by_driver: bool,
) -> Result<native::Selected> {
    let ready = token.act(
        |object| native::focus_for_keys_ref(object, selection_made_by_driver),
        |idx| Ok(native::focus_element(pid, idx)?.then_some(native::Selected::Nothing)),
    );
    let selected = ready.as_ref().ok().copied().flatten();
    require_focus(token.index, ready.map(|ready| ready.is_some()))?;
    Ok(selected.unwrap_or(native::Selected::Nothing))
}

/// GTK 4 has names of its own for its text fields.
fn is_text_field_role(role: &str) -> bool {
    [
        "entry",
        "text",
        "password text",
        "text box",
        "textbox",
        "search box",
    ]
    .contains(&role.to_ascii_lowercase().as_str())
}

#[cfg(test)]
#[test]
fn text_fields_of_gtk_3_and_4_are_known() {
    for role in ["text", "Entry", "password text", "text box", "search box"] {
        assert!(is_text_field_role(role), "{role}");
    }
    for role in ["spin button", "combo box", "terminal", "table cell", ""] {
        assert!(!is_text_field_role(role), "{role}");
    }
}

/// Whether the token's element is a plain text field that takes a text in one
/// write; `false` when that cannot be told. See [`native::takes_text_at_once_ref`].
pub fn takes_text_at_once(
    token: &TokenElement,
    text: &str,
    selection_made_by_driver: bool,
) -> bool {
    !token.observed.in_web_content
        && is_text_field_role(&token.observed.role)
        && token
            .object()
            .and_then(|object| {
                native::takes_text_at_once_ref(object, text, selection_made_by_driver)
            })
            .unwrap_or(false)
}

/// Type into the token's editable.
pub fn type_into_token(pid: u32, token: &TokenElement, text: &str) -> Result<()> {
    token.act(
        |object| native::type_into_editable_ref(object, text),
        |idx| native::type_into_editable_at(pid, idx, text),
    )
}

/// [`set_value`] on the token's element. `Err` messages starting with
/// [`native::NO_VALUE_ROUTE`] mean the element has no accessibility write
/// route at all.
pub fn set_value_token(pid: u32, token: &TokenElement, value: &str) -> Result<()> {
    token
        .act(
            |object| match native::set_value_ref(object, value) {
                // A missing value route is the element's own answer, not a
                // failure to reach it, so it is never re-resolved.
                Err(error) if native::is_no_value_route(&error) => {
                    Ok(select_option(object, value).unwrap_or(Err(error)))
                }
                done => done.map(Ok),
            },
            |idx| Ok(native::set_value(pid, idx, value)),
        )
        .and_then(|done| done)
}

/// The open popup of the token's combo box: activate the option `value`
/// names.
pub fn activate_option_token(token: &TokenElement, value: &str) -> Result<native::OptionPick> {
    native::activate_option_ref(token.object()?, value)
}

/// Whether the popup of the token's combo box is open.
pub fn options_showing_token(token: &TokenElement) -> bool {
    token.object().is_ok_and(native::options_showing_ref)
}

/// Read the token element's current value/text (for the read-back after a
/// write). `None` when its object is gone or exposes neither `Value` nor
/// `Text`.
pub fn read_value_token(token: &TokenElement) -> Option<String> {
    token.shown(read_contents_token(token)?)
}

/// Everything the token's element says it holds.
pub fn read_contents_token(token: &TokenElement) -> Option<native::Contents> {
    native::read_contents_ref(token.object().ok()?)
        .ok()
        .flatten()
}

/// How long a write may take to show in the element. A browser passes it to
/// its page first and publishes the new text afterwards.
const WRITE_SETTLE: std::time::Duration = std::time::Duration::from_millis(600);

/// How long changed contents must stay as they are to count as final: keys
/// arrive one by one, and a read can fall between two of them.
const WRITE_QUIET: std::time::Duration = std::time::Duration::from_millis(200);

/// [`WRITE_QUIET`] for a long text, which an app may show in larger steps.
const LONG_WRITE_QUIET: std::time::Duration = std::time::Duration::from_millis(400);

/// Up to this many characters a text is a short one.
const SHORT_WRITE: usize = 100;

/// What every further character adds while the text still grows: keys wait in
/// the app's queue after the last one is sent.
const WRITE_PER_CHARACTER: std::time::Duration = std::time::Duration::from_millis(3);

/// Most of it all: a caller may give up on a call after 15 s.
const WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(9);

/// How long to look for a text of so many characters.
struct Patience {
    settle: std::time::Duration,
    quiet: std::time::Duration,
    limit: std::time::Duration,
    /// What the length says about the end, where it says something.
    growth: Option<Growth>,
}

impl Patience {
    fn for_text(characters: usize) -> Self {
        let more = u32::try_from(characters.saturating_sub(SHORT_WRITE)).unwrap_or(u32::MAX);
        Self {
            settle: WRITE_SETTLE,
            quiet: if more == 0 {
                WRITE_QUIET
            } else {
                LONG_WRITE_QUIET
            },
            limit: WRITE_LIMIT.min(WRITE_SETTLE + WRITE_PER_CHARACTER.saturating_mul(more)),
            growth: None,
        }
    }
}

/// Stands in an element's text for a child element, whose own text it hides.
const EMBEDDED_OBJECT: char = '\u{fffc}';

/// How long a text field gets when text is typed into it by keys. Until it is
/// that long, a pause is not the end: Firefox shows the first letters of typed
/// text and then nothing until its page took them all.
struct Growth {
    least: usize,
    /// The length before. `None` when a selection was typed over, as how much
    /// of the old text it held is not known here.
    from: Option<usize>,
}

impl Growth {
    /// `None` for a short text and where the length says nothing: an editor
    /// that keeps its paragraphs in child elements, a terminal.
    fn of(
        role: &str,
        before: Option<&native::Contents>,
        text: &str,
        replaces: bool,
    ) -> Option<Self> {
        let (held, length) = before?.text.as_ref()?;
        if text.chars().count() <= SHORT_WRITE
            || !is_text_field_role(role)
            || held.contains(EMBEDDED_OBJECT)
        {
            return None;
        }
        // A field may drop line breaks, and Tab may leave it. It may also make
        // two hyphens one dash, so a tenth of the text may be missing.
        let typed = text.chars().filter(|c| !c.is_control()).count();
        let from = usize::try_from(*length).ok().filter(|_| !replaces);
        Some(Self {
            least: from.unwrap_or(0) + typed * 9 / 10,
            from,
        })
    }

    /// Whether text is still missing in `now`. `filled` when the element held
    /// some of the new text before. A field that got shorter sent its text off
    /// and is through with it; one that puts lines into child elements stays
    /// short.
    fn is_short(&self, now: &native::Contents, filled: bool) -> bool {
        let Some((held, length)) = &now.text else {
            return false;
        };
        let Ok(length) = usize::try_from(*length) else {
            return false;
        };
        let emptied = match self.from {
            Some(from) => length < from,
            None => filled && length == 0,
        };
        length < self.least && !emptied && !held.contains(EMBEDDED_OBJECT)
    }
}

/// What an element holds after a write.
#[derive(Debug, Default, PartialEq)]
pub struct AfterWrite {
    /// `None` when it cannot be read, or the look ended early.
    pub contents: Option<native::Contents>,
    /// The time ran out while the contents still changed, or were still
    /// shorter than they had to become.
    pub still_arriving: bool,
}

/// The token element's contents after `text` was written: at once when they
/// changed and hold it, else once they stayed as they are for a moment. While
/// a long text still grows it is waited for, up to a limit. `stopped` ends the
/// wait early, and then the contents say nothing.
pub fn contents_after_write(
    token: &TokenElement,
    before: Option<&native::Contents>,
    text: &str,
    stopped: impl Fn() -> bool,
) -> AfterWrite {
    let patience = Patience::for_text(text.chars().count());
    contents_in_time(token, before, text, patience, stopped)
}

/// [`contents_after_write`] for text sent as keys, which the app may still be
/// working through. `replaces` when they went over a selection.
pub fn contents_after_keys(
    token: &TokenElement,
    before: Option<&native::Contents>,
    text: &str,
    replaces: bool,
    stopped: impl Fn() -> bool,
) -> AfterWrite {
    let patience = Patience {
        growth: Growth::of(&token.observed.role, before, text, replaces),
        ..Patience::for_text(text.chars().count())
    };
    contents_in_time(token, before, text, patience, stopped)
}

fn contents_in_time(
    token: &TokenElement,
    before: Option<&native::Contents>,
    text: &str,
    patience: Patience,
    stopped: impl Fn() -> bool,
) -> AfterWrite {
    let characters = text.chars().count();
    let arrived = |now: &native::Contents| {
        now.agrees(text)
            || times_held(Some(now), text) > times_held(before, text)
            || grew_by(before, now, characters)
    };
    settled_contents(before, patience, arrived, stopped, || {
        read_contents_token(token)
    })
}

/// The same text may have been there before.
fn times_held(contents: Option<&native::Contents>, text: &str) -> usize {
    contents
        .and_then(|contents| contents.text.as_ref())
        .map_or(0, |(held, _)| held.matches(text).count())
}

/// Whether a text of which only the start is read got so many characters longer.
fn grew_by(before: Option<&native::Contents>, now: &native::Contents, characters: usize) -> bool {
    let (Some((_, old)), Some((held, new))) = (before.and_then(|b| b.text.as_ref()), &now.text)
    else {
        return false;
    };
    usize::try_from(*new).is_ok_and(|new| {
        new > held.chars().count() && new >= characters.saturating_add((*old).max(0) as usize)
    })
}

fn settled_contents(
    before: Option<&native::Contents>,
    patience: Patience,
    arrived: impl Fn(&native::Contents) -> bool,
    stopped: impl Fn() -> bool,
    mut read: impl FnMut() -> Option<native::Contents>,
) -> AfterWrite {
    let start = std::time::Instant::now();
    let mut last = None;
    let mut last_change = start;
    let mut ever_changed = false;
    let mut filled = false;
    loop {
        let now = read();
        if now != last {
            last_change = std::time::Instant::now();
        }
        let changed = now.as_ref() != before;
        ever_changed |= changed;
        filled |= changed
            && now
                .as_ref()
                .is_some_and(|now| now.text.as_ref().is_some_and(|(_, length)| *length > 0));
        // Back to the old contents, as after a message was sent, is the end too.
        let short = (changed || !ever_changed)
            && patience
                .growth
                .as_ref()
                .zip(now.as_ref())
                .is_some_and(|(growth, now)| growth.is_short(now, filled));
        let quiet = !short && last_change.elapsed() >= patience.quiet;
        let waited = start.elapsed();
        if before.is_none()
            || changed && (quiet || now.as_ref().is_some_and(&arrived))
            || !changed && !short && waited >= patience.settle
            || waited >= patience.limit
        {
            return AfterWrite {
                still_arriving: before.is_some()
                    && changed
                    && !quiet
                    && !now.as_ref().is_some_and(&arrived),
                contents: now,
            };
        }
        if stopped() {
            return AfterWrite::default();
        }
        last = now;
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

#[cfg(test)]
#[test]
fn a_write_that_shows_late_is_waited_for_and_one_that_never_does_is_not_forever() {
    let holds = |text: &str| {
        Some(native::Contents {
            text: Some((text.to_owned(), text.len() as i32)),
            ..Default::default()
        })
    };
    let before = holds("old");
    let mut reads = 0;
    let arrived = |now: &native::Contents| now.agrees("old new");
    let short = || Patience::for_text(4);
    let nobody = || false;
    let late = settled_contents(before.as_ref(), short(), arrived, nobody, || {
        reads += 1;
        // Half of it shows first.
        holds(["old", "old", "old n", "old new"][reads.min(4) - 1])
    });
    assert_eq!((late.contents, reads), (holds("old new"), 4));
    let zero = Patience {
        settle: std::time::Duration::ZERO,
        ..short()
    };
    let never = settled_contents(before.as_ref(), zero, arrived, nobody, || holds("old"));
    assert_eq!(
        (never.contents, never.still_arriving),
        (before.clone(), false)
    );
    let other = settled_contents(before.as_ref(), short(), arrived, nobody, || {
        holds("OLD NEW")
    });
    assert_eq!(
        (other.contents, other.still_arriving),
        (holds("OLD NEW"), false)
    );
}

#[cfg(test)]
#[test]
fn a_text_that_still_grows_is_waited_for_up_to_a_limit_or_until_the_person_comes() {
    let of = |length: usize| {
        Some(native::Contents {
            text: Some(("a".repeat(length.min(50)), length as i32)),
            ..Default::default()
        })
    };
    let nobody = || false;
    let growing = |step: usize, most: usize| {
        let mut length = 0;
        move || {
            length = most.min(length + step);
            of(length)
        }
    };
    let before = of(0);
    // Longer than a short text is waited for, and whole in the end.
    let whole = |now: &native::Contents| grew_by(before.as_ref(), now, 3000);
    let start = std::time::Instant::now();
    let read = growing(150, 3000);
    let seen = settled_contents(
        before.as_ref(),
        Patience::for_text(3000),
        whole,
        nobody,
        read,
    );
    assert_eq!((seen.contents, seen.still_arriving), (of(3000), false));
    assert!(start.elapsed() > WRITE_SETTLE);
    // The time runs out while it still grows.
    let soon = Patience {
        limit: WRITE_QUIET,
        ..Patience::for_text(3000)
    };
    let seen = settled_contents(before.as_ref(), soon, whole, nobody, growing(1, 3000));
    assert!(seen.still_arriving);
    // The person comes: nothing is said about the contents.
    let long = Patience::for_text(3000);
    let seen = settled_contents(before.as_ref(), long, whole, || true, growing(1, 3000));
    assert_eq!(seen, AfterWrite::default());
    // Firefox: a few letters, a long pause, then all of it.
    let whole = |now: &native::Contents| grew_by(before.as_ref(), now, 3000);
    let in_bursts = |pause: usize| {
        let mut reads = 0;
        move || {
            reads += 1;
            of(if reads < pause { 4 } else { 3000 })
        }
    };
    let typed_over = |from: Option<usize>| Patience {
        growth: Some(Growth {
            least: from.unwrap_or(0) + 2700,
            from,
        }),
        ..Patience::for_text(3000)
    };
    let typed = || typed_over(Some(0));
    let pause = 2 * (LONG_WRITE_QUIET.as_millis() / 40) as usize;
    let seen = settled_contents(before.as_ref(), typed(), whole, nobody, in_bursts(pause));
    assert_eq!((seen.contents, seen.still_arriving), (of(3000), false));
    // It never gets there in time: that is said, not taken for the end.
    let soon = Patience {
        limit: LONG_WRITE_QUIET + WRITE_QUIET,
        ..typed()
    };
    let seen = settled_contents(before.as_ref(), soon, whole, nobody, in_bursts(usize::MAX));
    assert_eq!((seen.contents, seen.still_arriving), (of(4), true));
    // A field that sent its text off is not waited for: an empty one, one with
    // a draft in it, one whose selected text was typed over.
    for (old, patience) in [
        (0, typed_over(Some(0))),
        (3, typed_over(Some(3))),
        (3, typed_over(None)),
    ] {
        let start = std::time::Instant::now();
        let mut reads = 0;
        let seen = settled_contents(
            of(old).as_ref(),
            patience,
            |_| false,
            nobody,
            || {
                reads += 1;
                of(match reads {
                    1 => old,
                    2 => old + 4,
                    _ => 0,
                })
            },
        );
        assert_eq!((seen.contents, seen.still_arriving), (of(0), false));
        assert!(start.elapsed() < 3 * WRITE_SETTLE, "{old}");
    }
    // Typing over a selection empties the field before the first letter.
    let mut reads = 0;
    let all = |now: &native::Contents| Some(now) == of(3000).as_ref();
    let seen = settled_contents(of(3).as_ref(), typed_over(None), all, nobody, || {
        reads += 1;
        of(if reads < pause { 0 } else { 3000 })
    });
    assert_eq!((seen.contents, seen.still_arriving), (of(3000), false));
    // Where the length says something, and how much.
    let holding = |held: &str| native::Contents {
        text: Some((held.to_owned(), held.chars().count() as i32)),
        ..Default::default()
    };
    let long = "a".repeat(200) + "\n";
    let growth = |role, held: &str, text: &str, replaces| {
        Growth::of(role, Some(&holding(held)), text, replaces)
    };
    let least = |replaces| growth("entry", "old", &long, replaces).unwrap().least;
    assert_eq!((least(false), least(true)), (183, 180));
    assert!(growth("entry", "old", "short", false).is_none());
    assert!(growth("terminal", "old", &long, false).is_none());
    assert!(growth("entry", "\u{fffc}\u{fffc}", &long, false).is_none());
    let empty = growth("entry", "", &long, false).unwrap();
    assert!(empty.is_short(&holding("aaaa"), true));
    // Hyphens became dashes: a few letters are gone for good.
    assert!(!empty.is_short(&holding(&"a".repeat(190)), true));
    // The page put the further lines into child elements.
    assert!(!empty.is_short(&holding("aaaa\u{fffc}\u{fffc}"), true));
    // Text that was there before is not the new one.
    assert_eq!(times_held(of(3).as_ref(), "aaa"), 1);
    assert_eq!(times_held(of(4).as_ref(), "aaa"), 1);
    assert_eq!(times_held(of(6).as_ref(), "aaa"), 2);
    // The limit grows with the text, not for a short one, and ends.
    let limit = |characters| Patience::for_text(characters).limit;
    assert_eq!(limit(SHORT_WRITE), WRITE_SETTLE);
    assert!(limit(351) < limit(3000));
    assert_eq!(limit(usize::MAX), WRITE_LIMIT);
}

/// Screen bounds of the token's element: the frame its snapshot recorded, or
/// one `GetExtents` on the observed object.
pub fn token_bounds(
    pid: u32,
    xid: Option<u64>,
    token: &TokenElement,
) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = token.observed.bounds {
        return Ok(bounds);
    }
    token.act(
        |object| {
            native::element_bounds_ref(object, pid, xid.unwrap_or(0), token.observed.in_web_content)
        },
        |idx| match xid {
            Some(xid) => native::get_element_bounds_for_window(pid, xid, idx),
            None => native::get_element_bounds(pid, idx),
        },
    )
}

/// Scroll the token's element. A fresh walk finds it by its observed
/// identity; only where `may_reresolve` allows it does a gone identity fall
/// back to the index.
pub fn scroll_token(
    pid: u32,
    token: &TokenElement,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    let observed = WindowElement::Identity(token.observed.identity.clone());
    match native::scroll_element(pid, &observed, direction, amount, by) {
        Err(error) if token.may_reresolve && error.is::<native::CachedElementGone>() => {
            let index = WindowElement::Index(token.index);
            native::scroll_element(pid, &index, direction, amount, by)
        }
        result => result,
    }
}

// ── Internal helpers ─────────────────────────────────────────────────────────

/// Minimal X11 property-based tree (fallback when AT-SPI is unavailable).
fn walk_via_x11_properties(xid: u64, query: Option<&str>) -> AtspiTreeResult {
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = match RustConnection::connect(None) {
        Ok(r) => r,
        Err(_) => {
            return AtspiTreeResult {
                tree_markdown: String::new(),
                nodes: vec![],
                observations: vec![],
                bounds: vec![],
                trusted: false,
                degraded_reason: None,
                window_scoped: false,
                truncated: false,
                truncation_reason: None,
                nodes_visited: 0,
                nodes_pending: 0,
                bounds_complete: true,
                elapsed_ms: 0,
            }
        }
    };

    let window = xid as u32;

    // Read window title.
    let title = get_x11_title(&conn, window).unwrap_or_default();

    // Read WM_CLASS.
    let wm_class = get_x11_wm_class(&conn, window).unwrap_or_default();

    let mut md = String::new();
    let mut nodes = vec![];

    let root_node = AtspiNode {
        value_unread: false,
        element_index: Some(0),
        role: "window".into(),
        name: if title.is_empty() {
            None
        } else {
            Some(title.clone())
        },
        value: None,
        checked: None,
        enabled: None,
        selected: None,
        focused: None,
        description: if wm_class.is_empty() {
            None
        } else {
            Some(wm_class.clone())
        },
        document_uri: None,
        actions: vec!["activate".into()],
        element_key: xid,
        identity: None,
        depth: 0,
        parent_element_index: None,
        in_web_content: false,
        object_ref: None,
    };
    md.push_str(&format!(
        "- [0] window \"{}\" [actions=[activate]]\n",
        title
    ));
    nodes.push(root_node);

    let raw_md = md;
    let tree_markdown = if let Some(q) = query {
        cua_driver_core::element_query::filter_tree(&raw_md, q)
    } else {
        raw_md
    };

    AtspiTreeResult {
        tree_markdown,
        nodes,
        observations: vec![],
        bounds: vec![],
        trusted: false,
        // Built by reading this exact window's X11 properties, so it describes
        // one window by construction — but `trusted: false` still bars it from
        // proving anything a caller acts on.
        window_scoped: true,
        degraded_reason: None,
        truncated: false,
        truncation_reason: None,
        nodes_visited: 0,
        nodes_pending: 0,
        bounds_complete: true,
        elapsed_ms: 0,
    }
}

fn get_x11_title(conn: &x11rb::rust_connection::RustConnection, window: u32) -> Option<String> {
    use x11rb::protocol::xproto::*;
    // Try _NET_WM_NAME first.
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let utf8_string = conn
        .intern_atom(false, b"UTF8_STRING")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if let Ok(reply) = conn
        .get_property(false, window, net_wm_name, utf8_string, 0, 1024)
        .ok()?
        .reply()
    {
        if !reply.value.is_empty() {
            return Some(String::from_utf8_lossy(&reply.value).into_owned());
        }
    }
    let reply = conn
        .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

fn get_x11_wm_class(conn: &x11rb::rust_connection::RustConnection, window: u32) -> Option<String> {
    use x11rb::protocol::xproto::*;
    let reply = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 512)
        .ok()?
        .reply()
        .ok()?;
    let s = String::from_utf8_lossy(&reply.value);
    // WM_CLASS is two NUL-separated strings: instance_name\0class_name\0
    Some(s.trim_end_matches('\0').replace('\0', "."))
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn walked(truncation: Option<native::Truncation>) -> native::WalkedTree {
        let node =
            |idx: usize, role: &str, name: &str, depth: usize, actions: Vec<String>| AtspiNode {
                value_unread: false,
                element_index: Some(idx),
                role: role.into(),
                name: Some(name.into()),
                value: None,
                checked: None,
                enabled: Some(true),
                selected: None,
                focused: None,
                description: None,
                document_uri: None,
                actions,
                element_key: idx as u64,
                depth,
                parent_element_index: (depth > 0).then_some(0),
                in_web_content: false,
                identity: None,
                object_ref: None,
            };
        native::WalkedTree {
            markdown: "- [0] frame \"Untitled\"\n  - [1] push button \"OK\"\n".into(),
            nodes: vec![
                node(0, "frame", "Untitled", 0, vec![]),
                node(1, "push button", "OK", 1, vec!["click".into()]),
            ],
            observations: Vec::new(),
            bounds: vec![(1, 10, 10, 50, 20)],
            window_scoped: true,
            truncation,
            bounds_complete: false,
            elapsed: std::time::Duration::from_millis(1234),
        }
    }

    #[test]
    fn complete_walk_reports_no_truncation_and_counts_nodes() {
        let result = AtspiTreeResult::from_walked(walked(None), None);
        assert!(result.trusted);
        assert!(!result.truncated);
        assert_eq!(result.truncation_reason, None);
        assert_eq!(result.nodes_visited, 2);
        assert_eq!(result.nodes_pending, 0);
        assert!(!result.bounds_complete);
        assert_eq!(result.elapsed_ms, 1234);
        assert_eq!(result.bounds, vec![(1, 10, 10, 50, 20)]);
    }

    #[test]
    fn truncated_walk_carries_reason_and_pending_count_through_query_projection() {
        let result = AtspiTreeResult::from_walked(
            walked(Some(native::Truncation {
                reason: "timeout",
                visited: 2,
                pending: 17,
            })),
            Some("ok"),
        );
        assert!(result.truncated);
        assert_eq!(result.truncation_reason.as_deref(), Some("timeout"));
        assert_eq!(result.nodes_visited, 2);
        assert_eq!(result.nodes_pending, 17);
        // The query projection keeps the matching row plus its ancestor.
        assert!(result.tree_markdown.contains("push button \"OK\""));
        assert!(result.tree_markdown.contains("frame \"Untitled\""));
        // Nodes are the unfiltered prefix: indices stay valid for actuation.
        assert_eq!(result.nodes.len(), 2);
    }

    #[test]
    fn x11_fallback_is_never_truncated_or_trusted() {
        let result = walk_via_x11_properties(0, None);
        assert!(!result.trusted);
        assert!(!result.truncated);
        assert_eq!(result.nodes_visited, 0);
        assert!(result.bounds_complete);
    }
}

#[cfg(test)]
mod token_dispatch_tests {
    use super::*;

    fn token(proof: WindowProof) -> TokenElement {
        let path = "/window_b/text";
        TokenElement::new(
            3,
            cache::CachedElement {
                key: 0,
                identity: AtspiIdentity {
                    bus_name: ":1.42".into(),
                    path: path.into(),
                    frame_bus_name: ":1.42".into(),
                    frame_path: "/frame".into(),
                },
                object_ref: Some(native::ObjectRef {
                    bus: ":1.42".into(),
                    path: path.into(),
                }),
                role: "text".into(),
                disabled: false,
                in_web_content: false,
                bounds: None,
            },
            proof,
        )
    }

    fn gone(_: &native::ObjectRef) -> Result<String> {
        Err(native::CachedElementGone("cached element is gone".into()).into())
    }

    #[test]
    fn a_proven_token_never_re_resolves_its_index() {
        let error = token(WindowProof::Proven)
            .act(gone, |_| {
                panic!("re-resolved the index after a window proof")
            })
            .unwrap_err();
        assert!(error.is::<native::CachedElementGone>());
    }

    #[test]
    fn input_that_may_have_landed_is_never_re_sent_by_index() {
        let sent = |_: &native::ObjectRef| -> Result<String> {
            Err(InputMayHaveLanded("EditableText.InsertText did not answer in time".into()).into())
        };
        let error = token(WindowProof::NotRequired)
            .act(sent, |_| panic!("re-sent input that may have landed"))
            .unwrap_err();
        assert!(input_may_have_landed(&error));
        // A failure before anything was sent still re-resolves.
        let retried = token(WindowProof::NotRequired).act(gone, |_| Ok("by index".to_owned()));
        assert_eq!(retried.unwrap(), "by index");
    }

    #[test]
    fn a_walked_action_addresses_the_node_it_walked_not_another_window_at_its_index() {
        // Window A's snapshot is retained with an element at the same index
        // as the consent control a walk of window B found.
        let pid = 515_252;
        let node = |path: &str| AtspiNode {
            value_unread: false,
            element_index: Some(3),
            role: "push button".into(),
            name: Some("Cancel".into()),
            value: None,
            checked: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: vec!["click".into()],
            element_key: 0,
            identity: Some(AtspiIdentity {
                bus_name: ":1.42".into(),
                path: path.into(),
                frame_bus_name: ":1.42".into(),
                frame_path: "/frame".into(),
            }),
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: Some(native::ObjectRef {
                bus: ":1.42".into(),
                path: path.into(),
            }),
        };
        cache::update_snapshot(pid, 1, &[node("/window_a/button")], &[]);
        let walked = node("/window_b/button");
        let (identity, object) = walked_object(&walked).expect("walked node is addressable");
        assert_eq!(identity.path, "/window_b/button");
        assert_eq!(object.path, "/window_b/button");
        // The PID-only lookup the earlier dispatch used names window A's node.
        let pid_only = cache::cached_element(pid, None, 3).and_then(|element| element.object_ref);
        assert_eq!(
            pid_only.map(|object| object.path).as_deref(),
            Some("/window_a/button")
        );
        cache::forget_window(pid, 1);

        let mut unproven = node("/window_b/button");
        unproven.identity = None;
        assert!(walked_object(&unproven).is_err());
    }

    #[test]
    fn an_unproven_session_re_resolves_only_after_the_observed_object_fails() {
        let unproven = token(WindowProof::NotRequired);
        let reresolved = unproven.act(gone, |idx| Ok(format!("index {idx}")));
        assert_eq!(reresolved.unwrap(), "index 3");
        let observed = unproven.act(
            |object| Ok(object.path.clone()),
            |_| panic!("re-resolved after the observed object answered"),
        );
        assert_eq!(observed.unwrap(), "/window_b/text");
    }
}

#[cfg(test)]
mod bridge_disabled_reason_tests {
    use super::{bridge_disabled_reason, empty_walk_reason, no_windows_message};
    use std::process::{Child, Command, Stdio};

    const REASON: &str = "atspi_bridge_disabled: the target runs with NO_AT_BRIDGE=1, which \
        keeps GTK3 and other ATK apps off the accessibility bus. Start it with launch_app, or \
        with that variable unset, to get its tree.";

    struct Sleeper(Child);

    impl Sleeper {
        fn with_bridge(value: &str) -> Self {
            let child = Command::new("sleep")
                .arg("30")
                .env("NO_AT_BRIDGE", value)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            // Built before polling so a timed-out wait still kills and reaps the child.
            let sleeper = Self(child);
            // `spawn` can return before the kernel has finished the child's exec,
            // and until then its environ doesn't hold what it was given.
            let expected = format!("NO_AT_BRIDGE={value}").into_bytes();
            let environ = format!("/proc/{}/environ", sleeper.0.id());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !std::fs::read(&environ)
                .unwrap_or_default()
                .split(|&byte| byte == 0)
                .any(|entry| entry == expected.as_slice())
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "sleep never finished exec"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            sleeper
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn an_empty_walk_reads_the_reason_from_the_real_process() {
        let off = Sleeper::with_bridge("1");
        let on = Sleeper::with_bridge("0");

        assert_eq!(empty_walk_reason(None, off.0.id()).as_deref(), Some(REASON));
        assert_eq!(empty_walk_reason(None, on.0.id()), None);
        assert_eq!(empty_walk_reason(None, u32::MAX), None);
    }

    #[test]
    fn the_walk_s_own_failure_wins_over_the_environment() {
        let off = Sleeper::with_bridge("1");

        assert_eq!(
            empty_walk_reason(Some("no bus".to_owned()), off.0.id()).as_deref(),
            Some("atspi_walk_failed: no bus")
        );
    }

    #[test]
    fn no_windows_keeps_its_advice_with_or_without_a_note() {
        assert_eq!(
            no_windows_message(7, None),
            "No windows found for pid 7. Provide window_id."
        );
        assert_eq!(
            no_windows_message(7, Some("why".to_owned())),
            "No windows found for pid 7. Provide window_id. why"
        );
    }

    #[test]
    fn only_the_exact_variable_counts() {
        assert_eq!(
            bridge_disabled_reason(b"HOME=/home/test\0NO_AT_BRIDGE=1\0LANG=C\0").as_deref(),
            Some(REASON)
        );
        for environ in [
            &b"HOME=/home/test\0"[..],
            b"NO_AT_BRIDGE=0\0",
            b"NO_AT_BRIDGE=\0",
            b"XNO_AT_BRIDGE=1\0",
            b"",
        ] {
            assert_eq!(bridge_disabled_reason(environ), None);
        }
    }
}
