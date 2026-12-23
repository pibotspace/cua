// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Long lists and tables read by the rows in view.
//!
//! A folder of 300 files costs a depth-first walk about nine nodes per file,
//! most of them for rows nobody can see. The list itself says which rows are
//! in view (`AXVisibleRows`), so a walk can read those and count the rest.
//! A list without that attribute is read as before.

use super::batch::{NodeAttr, NodeAttributes};
use super::bindings::*;
use super::snapshot::RetainedElement;
use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
use cua_driver_core::walk_budget::WalkBudget;
use std::cell::Cell;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

thread_local! {
    static ROWS_IN_VIEW_ONLY: Cell<bool> = const { Cell::new(false) };
}

/// Run `walk` reading only the rows in view of long lists (or every row) on
/// this thread. Only `get_window_state` asks for it.
pub fn with_rows_in_view_only<T>(only: bool, walk: impl FnOnce() -> T) -> T {
    let previous = ROWS_IN_VIEW_ONLY.with(|flag| flag.replace(only));
    let result = walk();
    ROWS_IN_VIEW_ONLY.with(|flag| flag.set(previous));
    result
}

fn enabled() -> bool {
    ROWS_IN_VIEW_ONLY.with(Cell::get)
}

/// A list this short is always read whole.
const SHORT_LIST: usize = 16;

fn is_row_list(role: &str) -> bool {
    matches!(role, "AXTable" | "AXOutline" | "AXList")
}

/// An element compared by its AX identity: two reads of one row can return
/// different pointers.
struct Same(RetainedElement);

impl Hash for Same {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // SAFETY: the element is retained and never null.
        unsafe { core_foundation::base::CFHash(self.0.as_ptr() as CFTypeRef) }.hash(state);
    }
}

impl PartialEq for Same {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both elements are retained and never null.
        unsafe { CFEqual(self.0.as_ptr() as CFTypeRef, other.0.as_ptr() as CFTypeRef) != 0 }
    }
}

impl Eq for Same {}

/// Take over the +1 references of an AX read.
unsafe fn owned(elements: Vec<AXUIElementRef>) -> Vec<RetainedElement> {
    elements
        .into_iter()
        .map(|element| {
            let retained = RetainedElement::retain(element as usize);
            CFRelease(element as CFTypeRef);
            retained
        })
        .collect()
}

unsafe fn rows(element: AXUIElementRef, attribute: &str) -> Option<HashSet<Same>> {
    let rows = copy_elements_attr(element, attribute).ok()?;
    Some(owned(rows).into_iter().map(Same).collect())
}

/// Which children to read, given for each whether it is a row and whether it
/// is in view. Anything that is no row (a header, a column) stays. `None`
/// reads them all: no row is in view, a row in view is missing from the
/// list, or nothing would be left out.
fn children_in_view(children: &[(bool, bool)], in_view: usize) -> Option<Vec<bool>> {
    let found = children.iter().filter(|(row, seen)| *row && *seen).count();
    let rows = children.iter().filter(|(row, _)| *row).count();
    (found > 0 && found == in_view && found < rows)
        .then(|| children.iter().map(|(row, seen)| !row || *seen).collect())
}

/// The rows left out of a list's children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowsLeftOut {
    pub read: usize,
    pub total: usize,
}

impl RowsLeftOut {
    pub fn note(self) -> String {
        format!(
            "({} of {} rows listed, those in view; the other {} exist but were not read: scroll, \
             or pass query to search them all)",
            self.read,
            self.total,
            self.total - self.read
        )
    }
}

/// Drop the rows that are out of view from `children`, releasing them.
///
/// # Safety
///
/// `element` must be live, and `children` its children, one reference each.
pub(super) unsafe fn keep_rows_in_view(
    element: AXUIElementRef,
    role: &str,
    children: &mut Vec<AXUIElementRef>,
) -> Option<RowsLeftOut> {
    if !enabled() || !is_row_list(role) || children.len() <= SHORT_LIST {
        return None;
    }
    let in_view = rows(element, "AXVisibleRows")?;
    let all = rows(element, "AXRows")?;
    let marks: Vec<(bool, bool)> = children
        .iter()
        .map(|&child| {
            let child = Same(RetainedElement::retain(child as usize));
            (all.contains(&child), in_view.contains(&child))
        })
        .collect();
    let keep = children_in_view(&marks, in_view.len())?;
    let total = marks.iter().filter(|(row, _)| *row).count();
    let mut position = 0;
    children.retain(|&child| {
        let kept = keep[position];
        position += 1;
        if !kept {
            CFRelease(child as CFTypeRef);
        }
        kept
    });
    Some(RowsLeftOut {
        read: in_view.len(),
        total,
    })
}

/// How far below a window or split view a pane's list is looked for: at most
/// this many levels and elements.
const LIST_SEARCH_DEPTH: usize = 6;
const LIST_SEARCH_ELEMENTS: usize = 40;

/// Nodes the rows in view of the first long list inside `pane` need: each
/// row, its cells, and one text or icon per cell. 0 without such a list.
unsafe fn nodes_for_rows_in_view(pane: AXUIElementRef) -> usize {
    let mut queue = std::collections::VecDeque::from([(RetainedElement::retain(pane as usize), 0)]);
    let mut looked_at = 0;
    while let Some((element, depth)) = queue.pop_front() {
        looked_at += 1;
        if looked_at > LIST_SEARCH_ELEMENTS {
            return 0;
        }
        let element = element.as_ptr() as AXUIElementRef;
        AXUIElementSetMessagingTimeout(element, super::tree::AX_MESSAGING_TIMEOUT_SECONDS);
        let attrs = NodeAttributes::read(element);
        // An app that does not answer is not asked again and again.
        let Some(role) = attrs.string(NodeAttr::Role) else {
            return 0;
        };
        let children = owned(attrs.children());
        if is_row_list(&role) {
            if children.len() <= SHORT_LIST {
                continue;
            }
            let in_view = owned(copy_elements_attr(element, "AXVisibleRows").unwrap_or_default());
            let Some(first) = in_view.first() else {
                continue;
            };
            let cells = owned(copy_children(first.as_ptr() as AXUIElementRef)).len();
            return in_view.len() * (1 + 2 * cells);
        }
        let may_hold_a_list = matches!(
            role.as_str(),
            "AXWindow" | "AXSheet" | "AXSplitGroup" | "AXGroup" | "AXScrollArea" | "AXBrowser"
        );
        if may_hold_a_list && depth < LIST_SEARCH_DEPTH {
            queue.extend(children.into_iter().map(|child| (child, depth + 1)));
        }
    }
    0
}

/// Split `free` nodes over panes that need `needs`, the largest need first:
/// a file list comes before the sidebar beside it. A quarter stays free for
/// everything around the lists.
fn claims(needs: &[usize], free: usize) -> Vec<usize> {
    let mut left = free - free / 4;
    let mut order: Vec<usize> = (0..needs.len()).collect();
    order.sort_by_key(|&pane| std::cmp::Reverse(needs[pane]));
    let mut held = vec![0; needs.len()];
    for pane in order {
        held[pane] = needs[pane].min(left);
        left -= held[pane];
    }
    held
}

/// Hold nodes for the rows in view of the long lists under a window or split
/// view, so a sidebar or toolbar walked first cannot use them up. One entry
/// per child; the walker releases each just before walking that child.
///
/// # Safety
///
/// Every child must be a live element.
pub(super) unsafe fn hold_for_rows_in_view(
    budget: &mut WalkBudget,
    role: &str,
    in_web_content: bool,
    children: &[AXUIElementRef],
) -> Vec<usize> {
    let divides_panes = matches!(role, "AXWindow" | "AXSheet" | "AXSplitGroup");
    if !enabled() || in_web_content || !divides_panes || children.len() < 2 {
        return Vec::new();
    }
    let needs: Vec<usize> = children
        .iter()
        .map(|&child| {
            if budget.expired() {
                0
            } else {
                nodes_for_rows_in_view(child)
            }
        })
        .collect();
    claims(&needs, budget.free())
        .into_iter()
        .map(|nodes| budget.reserve(nodes))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_out_of_view_are_left_out_and_the_header_stays() {
        let children = [(true, false), (true, true), (true, false), (false, false)];
        assert_eq!(
            children_in_view(&children, 1),
            Some(vec![false, true, false, true])
        );
    }

    #[test]
    fn an_unusable_answer_reads_every_row() {
        let rows = [(true, true), (true, false)];
        // A row in view that is not among the children.
        assert_eq!(children_in_view(&rows, 2), None);
        assert_eq!(children_in_view(&[(true, false); 3], 0), None);
        assert_eq!(children_in_view(&[(true, true); 3], 3), None);
    }

    #[test]
    fn the_note_never_says_the_other_rows_are_missing() {
        let note = RowsLeftOut {
            read: 21,
            total: 300,
        }
        .note();
        assert!(note.contains("21 of 300 rows"), "{note}");
        assert!(note.contains("279 exist but were not read"), "{note}");
    }

    #[test]
    fn the_largest_list_is_served_first_and_a_quarter_stays_free() {
        assert_eq!(claims(&[90, 189], 200), [0, 150]);
        assert_eq!(claims(&[90, 189], 600), [90, 189]);
        assert_eq!(claims(&[0, 0], 200), [0, 0]);
    }

    #[test]
    fn the_switch_holds_for_the_wrapped_walk_only() {
        assert!(!enabled());
        assert!(with_rows_in_view_only(true, enabled));
        assert!(!enabled());
    }
}
