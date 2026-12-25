// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where a GTK 4 window's elements are on an X11 screen.
//!
//! GTK 4 answers `GetExtents(Screen)` with `(0, 0)` for every element, so the
//! place has to come from its `Window` coordinates: they start at the window's
//! content, inside the client-side shadow, and count in GTK's own units, of
//! which one is two pixels in a window drawn at 200 %. A window with an
//! ordinary title bar, or under a window manager that draws no client-side
//! shadow, has no `_GTK_FRAME_EXTENTS` and needs the same treatment.
//!
//! GTK adds an element's window coordinates up from its place in each parent
//! and leaves out the padding and border of every one of them. The window's
//! own is known, since the top-level gives its place as minus that, and is put
//! back here. A header bar's, a box's or a popover's is not, and a margin has
//! been seen counted twice, so places inside those may be some pixels off.
//! GTK's own answer to what is at a point comes from the same sums, so it is
//! no check on that; before a press at a point, [`places_around`] it have to
//! lead to the same element.
//!
//! The window read, the bounds of one element, the hit test and the click at a
//! point all go through [`WindowSpace`], one way or the other.

use super::*;

/// The part of a GTK 4 process's X11 window its elements are measured from:
/// the window less its shadow, in pixels, and the window's title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Gtk4Window {
    /// x, y, width, height on the screen.
    content: (i32, i32, i32, i32),
    title: String,
}

/// Whether the process draws on X11 and has GTK 4 loaded. Blocking.
pub(super) fn has_gtk4(pid: u32) -> bool {
    !crate::wayland::is_wayland()
        && crate::input::targeted::synthetic_input_ignored_by(pid) == Some("GTK4")
}

/// The window, when its process has GTK 4 loaded. `None` for every other
/// process, on Wayland, and when the window cannot be found. A browser may
/// load GTK 4 as well: [`gtk4_places`] asks who draws. Reads the X server, so
/// blocking.
pub(super) fn gtk4_window(pid: u32, xid: u64) -> Option<Gtk4Window> {
    if !has_gtk4(pid) {
        return None;
    }
    let xid = if xid != 0 {
        xid
    } else {
        crate::x11::list_windows(Some(pid)).first()?.xid
    };
    let outer = x11_window_geometry(xid)?;
    let shadow = gtk_shadow(xid).unwrap_or_default();
    let title = crate::x11::window_info(xid)
        .map(|window| window.title)
        .unwrap_or_default();
    Some(Gtk4Window {
        content: without_shadow(outer, shadow),
        title,
    })
}

fn without_shadow(
    (x, y, w, h): (i32, i32, i32, i32),
    [left, right, top, bottom]: [i32; 4],
) -> (i32, i32, i32, i32) {
    (x + left, y + top, w - left - right, h - top - bottom)
}

/// How a window's own coordinates map onto the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowSpace {
    /// Where the elements' `(0, 0)` is on the screen, in pixels.
    origin: (i32, i32),
    /// Pixels per unit of the window's coordinates.
    scale: i32,
    /// The top-level's own extents and where they are.
    top: ((i32, i32, i32, i32), (i32, i32, i32, i32)),
}

/// The widest edge of its own a window is believed to have.
const MAX_EDGE: i32 = 16;

/// The largest scale GTK 4 draws at on X11 that is worth telling apart.
const MAX_SCALE: i32 = 4;

impl WindowSpace {
    /// The space of the window whose content is `content`, when the top-level
    /// that calls itself `frame` in window coordinates is that window: its
    /// size must be the content's at one whole scale. `None` when it is not,
    /// as for another window or one being resized.
    fn of(content: (i32, i32, i32, i32), frame: (i32, i32, i32, i32)) -> Option<Self> {
        let edges = -MAX_EDGE..=0;
        if !crate::snapshot_queries::plausible_raw_extents(frame)
            || !edges.contains(&frame.0)
            || !edges.contains(&frame.1)
        {
            return None;
        }
        let fits = |scale: i32| {
            // Less than one unit is rounding. More would leave open on which
            // side it is, and move every element by as much.
            let off = |own: i32, real: i32| own.saturating_mul(scale).abs_diff(real);
            off(frame.2, content.2) <= scale as u32 && off(frame.3, content.3) <= scale as u32
        };
        let mut scales = (1..=MAX_SCALE).filter(|scale| fits(*scale));
        let scale = scales.next()?;
        // A window so small that two scales fit says nothing.
        if scales.next().is_some() {
            return None;
        }
        // The edge is missing twice: the top-level's own place is minus it,
        // and its children are counted from inside it.
        Some(Self {
            origin: (
                content.0 - 2 * frame.0 * scale,
                content.1 - 2 * frame.1 * scale,
            ),
            scale,
            top: (frame, content),
        })
    }

    /// Screen rectangle of an element, or `None` when it has no real one.
    pub(super) fn to_screen(self, raw: (i32, i32, i32, i32)) -> Option<(i32, i32, u32, u32)> {
        if raw == self.top.0 {
            return project_screen_extents(self.top.1, (0, 0), None);
        }
        let (x, y, w, h) = raw;
        let (x, y, w, h) = (
            x.checked_mul(self.scale)?,
            y.checked_mul(self.scale)?,
            w.checked_mul(self.scale)?,
            h.checked_mul(self.scale)?,
        );
        project_screen_extents((x, y, w, h), self.origin, None)
    }

    /// The screen point in the window's own coordinates.
    pub(super) fn to_window(self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            x.saturating_sub(self.origin.0).div_euclid(self.scale),
            y.saturating_sub(self.origin.1).div_euclid(self.scale),
        )
    }
}

/// The farthest an element was seen beside the place told for it, in the
/// window's units, either way: title bars and popovers 6 to 9 before it, a
/// calculator's keys 12 behind it.
const PLACE_ERROR: i32 = 12;

/// The places around `(x, y)` that the element drawn there may be told at.
pub(super) fn places_around((x, y): (i32, i32)) -> impl Iterator<Item = (i32, i32)> {
    let steps = [-PLACE_ERROR, 0, PLACE_ERROR];
    steps
        .into_iter()
        .flat_map(move |dx| {
            steps
                .into_iter()
                .map(move |dy| (x.saturating_add(dx), y.saturating_add(dy)))
        })
        .filter(move |place| *place != (x, y))
}

#[cfg(test)]
#[test]
fn a_point_near_an_edge_has_the_neighbour_around_it() {
    // Two title bar buttons as told; the first is drawn 6 to the right of it.
    let one = |(x, y): (i32, i32)| (-6..63).contains(&x) && (0..34).contains(&y);
    assert!(places_around((28, 17)).all(one));
    // 3 inside the first one's drawn right edge.
    assert!(!places_around((66, 17)).all(one));
    assert!(places_around((66, 17)).any(one));
    assert_eq!(places_around((0, 0)).count(), 8);
}

/// How to place the elements of a GTK 4 window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Gtk4Places {
    /// Another toolkit draws the window, or the screen answers are true
    /// (GTK 4.6): nothing to do here.
    AsReported,
    /// Elements of this top-level, by its position among the application's,
    /// are placed through the space; those of other top-levels have no place.
    In(usize, WindowSpace),
    /// Which top-level is the window cannot be told: nothing has a place.
    Unknown,
}

/// What a top-level says about itself.
struct TopLevel {
    ordinal: usize,
    title: String,
    /// Its window extents.
    own: (i32, i32, i32, i32),
}

/// `window`'s top-level among `tops`: the one of its size, and where several
/// have it, the only one of its title. A single one of its size is not it when
/// another carries the title, as while the window is being resized.
fn choose_top_level(window: &Gtk4Window, tops: &[TopLevel]) -> Gtk4Places {
    let fitting: Vec<(&TopLevel, WindowSpace)> = tops
        .iter()
        .filter_map(|top| Some((top, WindowSpace::of(window.content, top.own)?)))
        .collect();
    let same_title: Vec<_> = fitting
        .iter()
        .filter(|(top, _)| !window.title.is_empty() && top.title == window.title)
        .collect();
    let titled = !window.title.is_empty() && tops.iter().any(|top| top.title == window.title);
    match (fitting.as_slice(), same_title.as_slice()) {
        (_, [(top, space)]) => Gtk4Places::In(top.ordinal, *space),
        ([(top, space)], []) if !titled => Gtk4Places::In(top.ordinal, *space),
        _ => Gtk4Places::Unknown,
    }
}

/// How `window`'s elements are placed, asked of the application's top-levels.
pub(super) async fn gtk4_places(
    conn: &AccessibilityConnection,
    window: &Gtk4Window,
    app: &AccessibleProxy<'_>,
    top_levels: impl IntoIterator<Item = (usize, RawObjectRef)>,
) -> Gtk4Places {
    match toolkit_of(app).await {
        Some(name) if is_gtk(&name) => {}
        Some(_) => return Gtk4Places::AsReported,
        None => return Gtk4Places::Unknown,
    }
    let display = bounded_blocking(x11_display_size).await.flatten();
    let mut tops = Vec::new();
    for (ordinal, oref) in top_levels {
        let Some(Ok(acc)) = call(accessible_for(conn, &oref)).await else {
            return Gtk4Places::Unknown;
        };
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            return Gtk4Places::Unknown;
        };
        let Some(Ok(component)) = call(proxies.component()).await else {
            continue;
        };
        let (screen, own, title) = tokio::join!(
            call(component.get_extents(CoordType::Screen)),
            call(component.get_extents(CoordType::Window)),
            call(acc.name())
        );
        if let Some(Ok(screen)) = screen {
            if screen_extents_trusted(screen, display) {
                return Gtk4Places::AsReported;
            }
        }
        let Some(Ok(own)) = own else {
            return Gtk4Places::Unknown;
        };
        tops.push(TopLevel {
            ordinal,
            title: title.and_then(Result::ok).unwrap_or_default(),
            own,
        });
    }
    choose_top_level(window, &tops)
}

/// The name GTK gives itself on the accessibility bus.
pub(super) fn is_gtk(toolkit: &str) -> bool {
    toolkit.trim().eq_ignore_ascii_case("gtk")
}

/// [`gtk4_places`] over all top-levels of `app`, with their references.
pub(super) async fn gtk4_places_in_app(
    conn: &AccessibilityConnection,
    window: &Gtk4Window,
    app: &AccessibleProxy<'_>,
) -> (Gtk4Places, Vec<RawObjectRef>) {
    let tops: Vec<RawObjectRef> = match call(app.get_children()).await {
        Some(Ok(children)) => children
            .iter()
            .filter_map(RawObjectRef::from_atspi)
            .collect(),
        _ => return (Gtk4Places::Unknown, Vec::new()),
    };
    let places = gtk4_places(conn, window, app, tops.iter().cloned().enumerate()).await;
    (places, tops)
}

/// Screen bounds of one element of `window`. `Ok(None)` when the toolkit's
/// screen answers are true and the caller should use them.
pub(super) async fn gtk4_element_bounds(
    conn: &AccessibilityConnection,
    window: &Gtk4Window,
    pid: u32,
    node: &RawObjectRef,
) -> Result<Option<(i32, i32, u32, u32)>> {
    let no_place = || anyhow!("the toolkit does not say where on the screen this element is");
    let app = app_for_pid(conn, pid).await?.ok_or_else(no_place)?;
    let (ordinal, space, tops) = match gtk4_places_in_app(conn, window, &app).await {
        (Gtk4Places::AsReported, _) => return Ok(None),
        (Gtk4Places::Unknown, _) => return Err(no_place()),
        (Gtk4Places::In(ordinal, space), tops) => (ordinal, space, tops),
    };
    let top = top_level_of(conn, node).await.ok_or_else(no_place)?;
    if tops.get(ordinal) != Some(&top) {
        return Err(no_place());
    }
    let acc = accessible_for(conn, node).await?;
    let raw = async {
        let proxies = call(acc.proxies()).await?.ok()?;
        let component = call(proxies.component()).await?.ok()?;
        call(component.get_extents(CoordType::Window)).await?.ok()
    }
    .await
    .ok_or_else(no_place)?;
    space.to_screen(raw).map(Some).ok_or_else(no_place)
}

/// The top-level `node` hangs in (itself, if it is one).
async fn top_level_of(conn: &AccessibilityConnection, node: &RawObjectRef) -> Option<RawObjectRef> {
    /// Far more than any window nests.
    const LEVELS: usize = 256;
    let mut at = node.clone();
    for _ in 0..LEVELS {
        let acc = call(accessible_for(conn, &at)).await?.ok()?;
        let parent = RawObjectRef::from_atspi(&call(acc.parent()).await?.ok()?)?;
        let above = call(accessible_for(conn, &parent)).await?.ok()?;
        if call(above.get_role_name()).await?.ok()? == "application" {
            return Some(at);
        }
        at = parent;
    }
    None
}

/// Whether a toolkit put every element into one corner: all of `placed`
/// (tree position, x, y; in tree order) are at `corner`, though they do not
/// all lie inside one another. Such answers say nothing about any of them.
pub(super) fn all_in_one_corner(
    placed: &[(usize, i32, i32)],
    corner: (i32, i32),
    depth_at: impl Fn(usize) -> usize,
) -> bool {
    let contains = |outer: usize, inner: usize| {
        (outer + 1..=inner).all(|position| depth_at(position) > depth_at(outer))
    };
    placed.iter().all(|&(_, x, y)| (x, y) == corner)
        && placed
            .windows(2)
            .any(|pair| !contains(pair[0].0, pair[1].0))
}

/// Whether a screen answer of exactly `(0, 0)` cannot be true, because the
/// element's window is nowhere near that corner.
pub(super) fn corner_is_impossible(
    raw: (i32, i32, i32, i32),
    window_origin: Option<(i32, i32)>,
) -> bool {
    (raw.0, raw.1) == (0, 0)
        && window_origin
            .is_some_and(|(x, y)| x.abs() > FRAME_DELTA_MAX_PX || y.abs() > FRAME_DELTA_MAX_PX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(content: (i32, i32, i32, i32), title: &str) -> Gtk4Window {
        Gtk4Window {
            content,
            title: title.into(),
        }
    }

    fn top(ordinal: usize, title: &str, own: (i32, i32, i32, i32)) -> TopLevel {
        TopLevel {
            ordinal,
            title: title.into(),
            own,
        }
    }

    #[test]
    fn fields_of_a_window_with_an_ordinary_title_bar_keep_their_own_places() {
        // No shadow property: the X window at (500, 408) is the content.
        let content = without_shadow((500, 408, 600, 200), [0; 4]);
        let space = WindowSpace::of(content, (0, 0, 600, 200)).unwrap();
        let place = |y| space.to_screen((0, y, 600, 34)).unwrap();
        assert_eq!(place(0), (500, 408, 600, 34));
        assert_eq!(place(34), (500, 442, 600, 34));
        assert_eq!(place(68), (500, 476, 600, 34));
    }

    #[test]
    fn the_shadow_and_the_scale_go_on_once_and_come_off_once() {
        // Shadow left 61, right 61, top 55, bottom 67 around 400 x 300.
        let one = without_shadow((400, 40, 522, 422), [61, 61, 55, 67]);
        assert_eq!(one, (461, 95, 400, 300));
        // The same window at 200 %: the server counts pixels, GTK its units.
        let two = without_shadow((400, 40, 1044, 844), [122, 122, 110, 134]);
        for (content, scale) in [(one, 1), (two, 2)] {
            let space = WindowSpace::of(content, (0, 0, 400, 300)).unwrap();
            assert_eq!(space.scale, scale);
            let (x, y, w, h) = space.to_screen((43, 211, 64, 44)).unwrap();
            assert_eq!((w, h), (64 * scale as u32, 44 * scale as u32));
            let centre = (x + w as i32 / 2, y + h as i32 / 2);
            assert_eq!(space.to_window(centre), (43 + 32, 211 + 22));
            assert_eq!(space.to_window((x, y)), (43, 211));
        }
    }

    #[test]
    fn a_window_with_a_shadow_is_where_it_was_measured() {
        // X window, shadow, a button's window place and where it is drawn in
        // the X window; the top-level answers (0, 0) of 600 x 300 both times.
        for (outer, shadow, drawn) in [
            ((486, 354, 628, 329), [14, 14, 12, 17], (73, 155)),
            ((172, 192, 1256, 658), [28, 28, 24, 34], (146, 310)),
        ] {
            let content = without_shadow(outer, shadow);
            let space = WindowSpace::of(content, (0, 0, 600, 300)).unwrap();
            let (x, y, ..) = space.to_screen((59, 143, 60, 34)).unwrap();
            assert_eq!((x - outer.0, y - outer.1), drawn);
        }
        // Maximised, and the application has not drawn itself anew yet.
        assert_eq!(WindowSpace::of((0, 32, 1600, 968), (0, 0, 600, 300)), None);
    }

    #[test]
    fn a_top_level_of_another_size_or_none_is_not_this_window() {
        let content = (500, 408, 600, 200);
        assert_eq!(WindowSpace::of(content, (0, 0, 600, 420)), None);
        assert_eq!(WindowSpace::of(content, (0, 0, 0, 0)), None);
        // 1.5 is no scale GTK 4 has on X11.
        assert_eq!(WindowSpace::of(content, (0, 0, 400, 133)), None);
        // An edge of its own would move every element by an unknown amount.
        assert_eq!(WindowSpace::of(content, (0, 0, 592, 192)), None);
        // An odd number of pixels at 200 % is rounding.
        assert!(WindowSpace::of((500, 408, 1201, 601), (0, 0, 600, 300)).is_some());
    }

    #[test]
    fn the_edge_a_window_draws_itself_is_put_back() {
        // Measured: X window (450, 240) of 700 x 520 whose top-level answers
        // (-5, -5); its text area says (-5, 42) and is drawn at (5, 52).
        let own = (-5, -5, 700, 520);
        let space = WindowSpace::of((450, 240, 700, 520), own).unwrap();
        assert_eq!(space.to_screen(own), Some((450, 240, 700, 520)));
        assert_eq!(
            space.to_screen((-5, 42, 690, 463)),
            Some((455, 292, 690, 463))
        );
        assert_eq!(space.to_window((455, 292)), (-5, 42));
        // The same edge at 200 %: a field at (-5, 41) is drawn at (10, 102).
        let space = WindowSpace::of((200, 200, 1200, 600), (-5, -5, 600, 300)).unwrap();
        let (x, y, ..) = space.to_screen((-5, 41, 590, 34)).unwrap();
        assert_eq!((x - 200, y - 200), (10, 102));
        assert_eq!(
            WindowSpace::of((450, 240, 700, 520), (30, 0, 700, 520)),
            None
        );
    }

    #[test]
    fn an_element_without_a_size_gets_no_place() {
        let space = WindowSpace::of((500, 408, 600, 200), (0, 0, 600, 200)).unwrap();
        assert_eq!(space.to_screen((0, 0, 0, 0)), None);
    }

    #[test]
    fn of_two_windows_of_one_size_the_title_decides_or_nothing_does() {
        let this = window((500, 408, 600, 200), "b");
        let own = (0, 0, 600, 200);
        assert!(matches!(
            choose_top_level(&this, &[top(0, "a", own), top(1, "b", own)]),
            Gtk4Places::In(1, _)
        ));
        assert_eq!(
            choose_top_level(&this, &[top(0, "b", own), top(1, "b", own)]),
            Gtk4Places::Unknown
        );
        assert!(matches!(
            choose_top_level(&this, &[top(0, "a", (0, 0, 300, 900)), top(1, "c", own)]),
            Gtk4Places::In(1, _)
        ));
        // The titled one is being resized: the other is not the window.
        assert_eq!(
            choose_top_level(&this, &[top(0, "b", (0, 0, 640, 200)), top(1, "c", own)]),
            Gtk4Places::Unknown
        );
        assert_eq!(choose_top_level(&this, &[]), Gtk4Places::Unknown);
    }

    #[test]
    fn a_browser_with_gtk4_loaded_is_not_gtk() {
        assert!(is_gtk("GTK"));
        assert!(is_gtk("gtk"));
        assert!(!is_gtk("Chromium"));
        assert!(!is_gtk("Electron"));
        assert!(!is_gtk("Gecko"));
        assert!(!is_gtk(""));
    }

    #[test]
    fn side_by_side_in_one_corner_is_no_place_but_nested_is() {
        // window > box > (field, field)
        let depth = |position: usize| [0, 1, 2, 2][position];
        let at = |position| (position, 500, 408);
        let corner = (500, 408);
        assert!(all_in_one_corner(
            &[at(0), at(1), at(2), at(3)],
            corner,
            depth
        ));
        assert!(!all_in_one_corner(&[at(0), at(1), at(2)], corner, depth));
        assert!(!all_in_one_corner(
            &[at(0), at(2), (3, 500, 442)],
            corner,
            depth
        ));
        assert!(!all_in_one_corner(&[], corner, depth));
    }

    #[test]
    fn the_screen_corner_is_only_believed_near_it() {
        let raw = (0, 0, 80, 20);
        assert!(corner_is_impossible(raw, Some((500, 408))));
        assert!(!corner_is_impossible(raw, Some((0, 37))));
        assert!(!corner_is_impossible(raw, None));
        assert!(!corner_is_impossible((510, 450, 80, 20), Some((500, 408))));
    }
}
