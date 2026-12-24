// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unused keycodes lent to characters the keyboard map lacks.
//!
//! The map belongs to the person at the desktop, so a borrowed keycode goes
//! back on every ending: after the text, after an error, and after a call
//! that was cancelled or timed out, whose own X connection is shut by then.
//! A driver that was killed cannot do that itself, so each loan is recorded
//! on the root window, which lives exactly as long as the map, and
//! [`return_orphans`] gives back what a dead driver left. A keycode that no
//! longer holds what the driver bound is somebody else's and is left alone.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::action;

/// How long an ended call waits for a new connection to give keycodes back.
const RETURN_WAIT: Duration = Duration::from_secs(2);

/// The mark on the window that stands for a living borrower. An X id is
/// reused once its client is gone, the number in this mark is not.
const BORROWER: &str = "_CUA_DRIVER_KEYCODE_BORROWER";

/// Whether keycodes of an ended driver may still be out.
static LOOK_FOR_ORPHANS: AtomicBool = AtomicBool::new(true);

fn record_name(keycode: u8) -> String {
    format!("_CUA_DRIVER_BORROWED_KEYCODE_{keycode}")
}

fn atom(conn: &RustConnection, name: &str) -> Result<Atom> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn root(conn: &RustConnection) -> Window {
    conn.setup().roots[0].root
}

/// A number no other loan on this X server has, in this process or another.
fn new_mark() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u32);
    now ^ std::process::id().rotate_left(16) ^ NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One keycode bound to a character of ours.
struct Loan {
    keycode: u8,
    original: Vec<u32>,
    bound: Vec<u32>,
    owner: Window,
    mark: u32,
}

impl Loan {
    /// Whether `now` is still our binding. The server may drop repeated
    /// levels of a key, so only the keysyms themselves count.
    fn is_ours(&self, now: &[u32]) -> bool {
        !self.bound.is_empty()
            && now.first() == self.bound.first()
            && now.iter().all(|sym| *sym == 0 || self.bound.contains(sym))
    }

    fn give_back(&self, conn: &RustConnection) -> Result<()> {
        // The look and the change are one step to every other client, so a
        // layout loaded in between is not overwritten.
        with_server(conn, || {
            let now = conn.get_keyboard_mapping(self.keycode, 1)?.reply()?;
            if self.is_ours(&now.keysyms) {
                conn.change_keyboard_mapping(
                    1,
                    self.keycode,
                    self.original.len() as u8,
                    &self.original,
                )?
                .check()?;
            }
            let record = atom(conn, &record_name(self.keycode))?;
            if read_record(conn, self.keycode, record)?.is_some_and(|loan| loan.mark == self.mark) {
                conn.delete_property(root(conn), record)?.check()?;
            }
            Ok(())
        })
    }
}

/// Run `change` while no other client's requests are handled.
pub(super) fn with_server<T>(
    conn: &RustConnection,
    change: impl FnOnce() -> Result<T>,
) -> Result<T> {
    conn.grab_server()?;
    let changed = change();
    conn.ungrab_server()?;
    conn.get_input_focus()?.reply()?;
    changed
}

/// Mark in `mapping`, which may be older, the keycodes that some other
/// program has put to use since, so that they are not borrowed. Call it
/// [`with_server`] and borrow before that ends.
pub(super) fn note_taken(
    conn: &RustConnection,
    mapping: &mut GetKeyboardMappingReply,
) -> Result<()> {
    /// A keysym that types nothing.
    const VOID: u32 = 0x00ff_ffff;
    let now = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let per = |reply: &GetKeyboardMappingReply| usize::from(reply.keysyms_per_keycode).max(1);
    let (known_per, now_per) = (per(mapping), per(&now));
    for (known, now) in mapping
        .keysyms
        .chunks_mut(known_per)
        .zip(now.keysyms.chunks(now_per))
    {
        if known.iter().all(|&sym| sym == 0) && now.iter().any(|&sym| sym != 0) {
            known[0] = VOID;
        }
    }
    Ok(())
}

fn read_record(conn: &RustConnection, keycode: u8, record: Atom) -> Result<Option<Loan>> {
    let reply = conn
        .get_property(false, root(conn), record, AtomEnum::CARDINAL, 0, 64)?
        .reply()?;
    let values: Vec<u32> = reply.value32().into_iter().flatten().collect();
    let [owner, mark, bound @ ..] = values.as_slice() else {
        return Ok(None);
    };
    Ok((!bound.is_empty()).then(|| Loan {
        keycode,
        // Only keycodes without any keysym are ever borrowed.
        original: vec![0; bound.len()],
        bound: bound.to_vec(),
        owner: *owner,
        mark: *mark,
    }))
}

/// A keycode we have *temporarily* rebound to host a keysym that is absent
/// from the current X keyboard map (sparse/headless keymaps such as a minimal
/// Xwayland). It goes back when this drops.
pub(crate) struct RemappedKeycode<'a> {
    conn: &'a RustConnection,
    keycode: u8,
    loan: Option<Loan>,
}

impl<'a> RemappedKeycode<'a> {
    pub(super) fn bind(
        conn: &'a RustConnection,
        keycode: u8,
        original: &[u32],
        keysyms: &[u32],
    ) -> Result<Self> {
        let mark = new_mark();
        let owner = conn.generate_id()?;
        conn.create_window(
            0,
            owner,
            root(conn),
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        let record: Vec<u32> = [owner, mark].into_iter().chain(keysyms.to_vec()).collect();
        for (window, name, values) in [
            (owner, BORROWER.to_owned(), vec![mark]),
            (root(conn), record_name(keycode), record),
        ] {
            let name = atom(conn, &name)?;
            conn.change_property32(PropMode::REPLACE, window, name, AtomEnum::CARDINAL, &values)?
                .check()?;
        }
        let guard = Self {
            conn,
            keycode,
            loan: Some(Loan {
                keycode,
                original: original.to_vec(),
                bound: keysyms.to_vec(),
                owner,
                mark,
            }),
        };
        conn.change_keyboard_mapping(1, keycode, keysyms.len() as u8, keysyms)?
            .check()?;
        Ok(guard)
    }

    pub(super) fn keycode(&self) -> u8 {
        self.keycode
    }

    /// Whether the keycode still types the character it was borrowed for.
    pub(super) fn is_bound(&self) -> Result<bool> {
        let now = self.conn.get_keyboard_mapping(self.keycode, 1)?.reply()?;
        Ok(self
            .loan
            .as_ref()
            .is_some_and(|loan| loan.is_ours(&now.keysyms)))
    }
}

impl Drop for RemappedKeycode<'_> {
    fn drop(&mut self) {
        give_back_all(self.conn, self.loan.take().into_iter().collect());
    }
}

/// Give back every keycode of `guards`, as their drop would one by one.
pub(super) fn give_back(guards: &mut Vec<RemappedKeycode<'_>>) {
    let Some(conn) = guards.first().map(|guard| guard.conn) else {
        return;
    };
    let loans = guards.iter_mut().filter_map(|guard| guard.loan.take());
    give_back_all(conn, loans.collect());
    guards.clear();
}

fn give_back_all(conn: &RustConnection, loans: Vec<Loan>) {
    let abandoned = action::current().is_some_and(|action| action.is_abandoned());
    let left: Vec<Loan> = loans
        .into_iter()
        .filter(|loan| {
            if !abandoned && loan.give_back(conn).is_ok() {
                let _ = conn.destroy_window(loan.owner);
                return false;
            }
            true
        })
        .collect();
    if left.is_empty() {
        let _ = conn.flush();
        return;
    }
    if let Err(error) = give_back_on_a_new_connection(left) {
        LOOK_FOR_ORPHANS.store(true, Ordering::SeqCst);
        tracing::warn!("borrowed keycodes were not given back: {error:#}");
    }
}

/// The call is over and its connection shut. The thread holds the call's
/// [`action::Action`], and with it the desktop, until the map is restored.
fn give_back_on_a_new_connection(loans: Vec<Loan>) -> Result<()> {
    let desktop = action::current();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _desktop = desktop;
        let given = (|| -> Result<()> {
            let (conn, _) = RustConnection::connect(None)?;
            let failed = loans
                .iter()
                .filter_map(|loan| loan.give_back(&conn).err())
                .last();
            failed.map_or(Ok(()), Err)
        })();
        let _ = done.send(given);
    });
    finished
        .recv_timeout(RETURN_WAIT)
        .map_err(|_| anyhow!("the X server did not take them within {RETURN_WAIT:?}"))?
}

/// Before the first input of this process, and again after a failed return.
pub(super) fn return_orphans_once() {
    if !LOOK_FOR_ORPHANS.swap(false, Ordering::SeqCst) {
        return;
    }
    let returned = RustConnection::connect(None)
        .map_err(anyhow::Error::from)
        .and_then(|(conn, _)| return_orphans(&conn));
    match returned {
        Ok(0) => {}
        Ok(count) => tracing::info!("gave back {count} keycodes an ended driver had borrowed"),
        Err(error) => {
            LOOK_FOR_ORPHANS.store(true, Ordering::SeqCst);
            tracing::warn!("borrowed keycodes of an ended driver were not checked: {error:#}");
        }
    }
}

/// Give back the keycodes whose borrower is provably gone, unless they hold
/// something else by now. Returns how many records were settled.
fn return_orphans(conn: &RustConnection) -> Result<usize> {
    let records = (9..=u8::MAX)
        .map(|keycode| {
            Ok((
                keycode,
                conn.intern_atom(true, record_name(keycode).as_bytes())?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut returned = 0;
    for (keycode, cookie) in records {
        let record = cookie.reply()?.atom;
        if record == x11rb::NONE {
            continue;
        }
        let Some(loan) = read_record(conn, keycode, record)? else {
            continue;
        };
        if borrower_lives(conn, &loan)? {
            continue;
        }
        loan.give_back(conn)?;
        returned += 1;
    }
    Ok(returned)
}

fn borrower_lives(conn: &RustConnection, loan: &Loan) -> Result<bool> {
    let mark = conn
        .get_property(
            false,
            loan.owner,
            atom(conn, BORROWER)?,
            AtomEnum::CARDINAL,
            0,
            1,
        )?
        .reply();
    match mark {
        Ok(reply) => Ok(reply.value32().and_then(|mut values| values.next()) == Some(loan.mark)),
        Err(ReplyError::X11Error(_)) => Ok(false),
        Err(ReplyError::ConnectionError(error)) => bail!(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::action::Action;
    use crate::input::{keycode_for_keysym, send_type_text_xtest, spawn_test_server, TestServer};
    use std::sync::Arc;
    use std::thread::sleep;
    use std::time::Instant;

    const NI: u32 = 0x0100_4f60;

    struct Desk {
        // The server resets its map when its last client leaves.
        person: RustConnection,
        before: Vec<Vec<u32>>,
        _display: crate::test_env::DisplayOverride,
        _server: TestServer,
    }

    impl Desk {
        fn new() -> Self {
            let (server, display) = spawn_test_server();
            let (person, _) = RustConnection::connect(Some(&display)).unwrap();
            let before = map(&person);
            Self {
                person,
                before,
                _display: crate::test_env::x11_display(&display),
                _server: server,
            }
        }

        fn is_as_before(&self) -> bool {
            map(&self.person) == self.before && self.records() == 0
        }

        fn records(&self) -> usize {
            let listed = self.person.list_properties(root(&self.person)).unwrap();
            let atoms = listed.reply().unwrap().atoms;
            atoms
                .into_iter()
                .filter(|&atom| {
                    let name = self.person.get_atom_name(atom).unwrap().reply().unwrap();
                    name.name.starts_with(b"_CUA_DRIVER_BORROWED_KEYCODE_")
                })
                .count()
        }

        fn wait_for_a_loan(&self) {
            let until = Instant::now() + Duration::from_secs(5);
            while self.records() == 0 {
                assert!(Instant::now() < until, "nothing was borrowed");
                sleep(Duration::from_millis(2));
            }
        }

        fn set(&self, keycode: u8, keysym: u32) {
            self.person
                .change_keyboard_mapping(1, keycode, 2, &[keysym, keysym])
                .unwrap()
                .check()
                .unwrap();
        }
    }

    /// Every keycode's keysyms, without the unused levels at the end.
    fn map(conn: &RustConnection) -> Vec<Vec<u32>> {
        let reply = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        reply
            .keysyms
            .chunks(usize::from(reply.keysyms_per_keycode))
            .map(|syms| {
                let used = syms
                    .iter()
                    .rposition(|&sym| sym != 0)
                    .map_or(0, |at| at + 1);
                syms[..used].to_vec()
            })
            .collect()
    }

    fn borrow_one(conn: &RustConnection) -> RemappedKeycode<'_> {
        let mut mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let (_, guard) = keycode_for_keysym(conn, &mut mapping, NI, "ni").unwrap();
        guard.expect("the test map has no such character")
    }

    /// Different characters of the text need this many keys, so it is still
    /// being typed when a test ends the call.
    fn long_text() -> String {
        ('\u{4e00}'..'\u{4e78}').collect()
    }

    fn type_under(action: Arc<Action>) -> std::thread::JoinHandle<Result<()>> {
        std::thread::spawn(move || {
            let _bound = action::bind(action);
            send_type_text_xtest(&long_text())
        })
    }

    #[test]
    fn typed_text_leaves_the_map_as_it_was() {
        let desk = Desk::new();
        send_type_text_xtest("a\u{4f60}\u{597d}").unwrap();
        assert!(desk.is_as_before());
    }

    #[test]
    fn an_error_after_borrowing_leaves_the_map_as_it_was() {
        let desk = Desk::new();
        let (conn, _) = RustConnection::connect(None).unwrap();
        let failed = (|| -> Result<()> {
            let _guard = borrow_one(&conn);
            assert!(!desk.is_as_before());
            bail!("the text could not be sent")
        })();
        failed.unwrap_err();
        assert!(desk.is_as_before());
    }

    #[test]
    fn a_cancelled_call_leaves_the_map_as_it_was() {
        let desk = Desk::new();
        let action = Action::new(Duration::from_secs(60));
        let typing = type_under(action.clone());
        desk.wait_for_a_loan();
        action.abandon();
        typing.join().unwrap().unwrap_err();
        assert!(desk.is_as_before());
    }

    #[test]
    fn a_call_that_ran_out_of_time_leaves_the_map_as_it_was() {
        let desk = Desk::new();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let typed = runtime.block_on(action::spawn_blocking_bounded(
            "typing",
            Duration::from_millis(400),
            || send_type_text_xtest(&long_text()),
        ));
        typed.unwrap().unwrap_err();
        // Waits for the worker, which outlives the call.
        drop(runtime);
        assert!(desk.is_as_before());
    }

    #[test]
    fn a_connection_that_breaks_leaves_the_map_as_it_was() {
        let desk = Desk::new();
        let (conn, _) = RustConnection::connect(None).unwrap();
        let guard = borrow_one(&conn);
        let action = Action::new(Duration::from_secs(60));
        action.fence(conn.stream()).unwrap();
        action.abandon();
        drop(guard);
        assert!(desk.is_as_before());
    }

    #[test]
    fn the_next_start_gives_back_what_a_killed_driver_left() {
        let desk = Desk::new();
        let (conn, _) = RustConnection::connect(None).unwrap();
        let mut guard = borrow_one(&conn);
        // Still in use by a living driver.
        assert_eq!(return_orphans(&desk.person).unwrap(), 0);
        assert!(guard.is_bound().unwrap());
        // Killed: nothing of it runs, and the server drops its windows.
        guard.loan.take();
        drop(guard);
        drop(conn);
        let until = Instant::now() + Duration::from_secs(5);
        while return_orphans(&desk.person).unwrap() == 0 {
            assert!(Instant::now() < until, "the loan was never given back");
            sleep(Duration::from_millis(5));
        }
        assert!(desk.is_as_before());
    }

    #[test]
    fn a_key_the_person_assigned_meanwhile_is_kept() {
        for killed in [false, true] {
            let desk = Desk::new();
            let (conn, _) = RustConnection::connect(None).unwrap();
            let mut guard = borrow_one(&conn);
            let keycode = guard.keycode();
            desk.set(keycode, 0x7e1);
            assert!(!guard.is_bound().unwrap());
            if killed {
                guard.loan.take();
            }
            drop(guard);
            drop(conn);
            let until = Instant::now() + Duration::from_secs(5);
            while desk.records() > 0 {
                assert!(Instant::now() < until, "the record stayed");
                return_orphans(&desk.person).unwrap();
            }
            assert_eq!(map(&desk.person)[usize::from(keycode) - 8][0], 0x7e1);
        }
    }

    #[test]
    fn a_key_taken_since_the_map_was_read_is_not_borrowed() {
        let desk = Desk::new();
        let (conn, _) = RustConnection::connect(None).unwrap();
        let mut mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let first = borrow_one(&conn).keycode();
        desk.set(first, 0x7e1);
        let (keycode, guard) = keycode_for_keysym(&conn, &mut mapping, NI, "ni").unwrap();
        assert!(guard.is_some());
        assert_ne!(keycode, first);
        drop(guard);
        assert_eq!(map(&desk.person)[usize::from(first) - 8][0], 0x7e1);
    }

    #[test]
    fn typing_stops_when_the_layout_is_loaded_anew() {
        let desk = Desk::new();
        let typing = type_under(Action::new(Duration::from_secs(60)));
        desk.wait_for_a_loan();
        // What loading a layout does to keycodes it does not use.
        sleep(Duration::from_millis(100));
        for (at, syms) in desk.before.iter().enumerate() {
            if syms.is_empty() {
                desk.set((8 + at) as u8, 0);
            }
        }
        let error = format!("{:#}", typing.join().unwrap().unwrap_err());
        assert!(error.contains("keyboard layout changed"), "{error}");
        assert!(desk.is_as_before());
    }
}
