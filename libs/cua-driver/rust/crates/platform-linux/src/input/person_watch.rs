// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether the person presses a key or a mouse button while text is typed
//! into the front window.
//!
//! XTEST keys go wherever the focus is. One Tab or click of the person's in
//! the middle of a text sends the rest to another field, over whatever is
//! selected there. The X server tells the two apart: a raw event names the
//! device it came from, and ours come from the XTEST devices.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// `XIAllDevices` and `XIAllMasterDevices`.
const ALL_DEVICES: u16 = 0;
const ALL_MASTERS: u16 = 1;

/// Text whose typing stopped because the person came.
#[derive(Debug)]
pub(crate) struct StoppedForPerson {
    pub typed: usize,
    pub requested: usize,
}

impl std::fmt::Display for StoppedForPerson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "typed {} of {} characters: the person used the keyboard or mouse, so the rest was not sent",
            self.typed, self.requested
        )
    }
}

impl std::error::Error for StoppedForPerson {}

/// Listens from its start until it is dropped, on a connection of its own.
pub(crate) struct PersonWatch {
    listener: Option<Listener>,
    came: Cell<bool>,
}

struct Listener {
    conn: RustConnection,
    devices: RefCell<Devices>,
}

/// The input devices as they matter here.
#[derive(Default)]
struct Devices {
    /// The XTEST devices of every master.
    xtest: HashSet<u16>,
    /// The master pointer and keyboard the front window listens to; another
    /// pair (this driver's own for background input) moves no focus here.
    core: HashSet<u16>,
}

impl Devices {
    fn is_person(&self, master: u16, source: u16) -> bool {
        self.core.contains(&master) && !self.xtest.contains(&source)
    }
}

impl PersonWatch {
    /// Where the X server cannot tell, the watch never says that the person
    /// came, and text is typed as if there were none.
    pub(crate) fn start() -> Self {
        let listener = if crate::wayland::is_wayland() {
            None
        } else {
            Listener::connect(None)
                .map_err(|error| tracing::warn!("no watch for the person's input: {error:#}"))
                .ok()
        };
        Self {
            listener,
            came: Cell::new(false),
        }
    }

    /// Whether the person has pressed a key or a mouse button since the start.
    /// Includes everything the server had handled when it was asked.
    pub(crate) fn person_came(&self) -> bool {
        if !self.came.get() {
            if let Some(listener) = &self.listener {
                self.came.set(listener.person_came().unwrap_or(false));
            }
        }
        self.came.get()
    }
}

impl Listener {
    fn connect(display: Option<&str>) -> anyhow::Result<Self> {
        let (conn, screen) = RustConnection::connect(display)?;
        let root = conn.setup().roots[screen].root;
        // Raw events also come during another client's grab from 2.1 on.
        let version = conn.xinput_xi_query_version(2, 2)?.reply()?;
        anyhow::ensure!(
            (version.major_version, version.minor_version) >= (2, 1),
            "XInput 2.1 is missing"
        );
        let wanted = |deviceid, mask| xinput::EventMask {
            deviceid,
            mask: vec![mask],
        };
        // The server takes the hierarchy only for all devices at once.
        let masks = [
            wanted(
                ALL_MASTERS,
                XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS,
            ),
            wanted(ALL_DEVICES, XIEventMask::HIERARCHY),
        ];
        conn.xinput_xi_select_events(root, &masks)?.check()?;
        let devices = RefCell::new(read_devices(&conn)?);
        Ok(Self { conn, devices })
    }

    fn person_came(&self) -> anyhow::Result<bool> {
        // The answer comes after the events of everything before it.
        self.conn.get_input_focus()?.reply()?;
        let mut came = false;
        while let Some(event) = self.conn.poll_for_event()? {
            let (master, source) = match event {
                Event::XinputRawKeyPress(e) => (e.deviceid, e.sourceid),
                // 4 to 7 are the wheel, which moves no focus.
                Event::XinputRawButtonPress(e) if !(4..=7).contains(&e.detail) => {
                    (e.deviceid, e.sourceid)
                }
                Event::XinputHierarchy(_) => {
                    *self.devices.borrow_mut() = read_devices(&self.conn)?;
                    continue;
                }
                _ => continue,
            };
            came |= self.devices.borrow().is_person(master, source);
        }
        Ok(came)
    }
}

fn read_devices(conn: &RustConnection) -> anyhow::Result<Devices> {
    let pointer = conn
        .xinput_xi_get_client_pointer(x11rb::NONE)?
        .reply()?
        .deviceid;
    let mut devices = Devices {
        core: HashSet::from([pointer]),
        ..Devices::default()
    };
    for device in conn.xinput_xi_query_device(ALL_DEVICES)?.reply()?.infos {
        if String::from_utf8_lossy(&device.name).contains("XTEST") {
            devices.xtest.insert(device.deviceid);
        }
        if device.type_ == xinput::DeviceType::MASTER_KEYBOARD && device.attachment == pointer {
            devices.core.insert(device.deviceid);
        }
    }
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;

    #[test]
    fn only_another_device_of_the_core_pair_is_the_person() {
        let devices = Devices {
            xtest: HashSet::from([4, 5, 14, 15]),
            core: HashSet::from([2, 3]),
        };
        assert!(devices.is_person(3, 9));
        assert!(devices.is_person(2, 8));
        assert!(!devices.is_person(3, 5), "our own key");
        assert!(!devices.is_person(13, 12), "a key for the background");
    }

    #[test]
    fn a_watch_without_a_server_never_stops_a_text() {
        let watch = PersonWatch {
            listener: None,
            came: Cell::new(false),
        };
        assert!(!watch.person_came());
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn our_own_keys_and_buttons_are_not_the_person() {
        let (_server, display) = super::super::spawn_test_server();
        let listener = Listener::connect(Some(&display)).unwrap();
        assert_eq!(listener.devices.borrow().core.len(), 2);
        assert!(listener.devices.borrow().xtest.len() >= 2);
        let (ours, _) = RustConnection::connect(Some(&display)).unwrap();
        for (kind, detail) in [
            (KEY_PRESS_EVENT, 38),
            (KEY_RELEASE_EVENT, 38),
            (BUTTON_PRESS_EVENT, 1),
        ] {
            ours.xtest_fake_input(kind, detail, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
        }
        ours.get_input_focus().unwrap().reply().unwrap();
        // The events were there, so that this proves something.
        listener.conn.get_input_focus().unwrap().reply().unwrap();
        let mut seen = 0;
        while let Some(event) = listener.conn.poll_for_event().unwrap() {
            let (master, source) = match event {
                Event::XinputRawKeyPress(e) => (e.deviceid, e.sourceid),
                Event::XinputRawButtonPress(e) => (e.deviceid, e.sourceid),
                _ => continue,
            };
            seen += 1;
            let devices = listener.devices.borrow();
            assert!(devices.core.contains(&master));
            assert!(!devices.is_person(master, source));
        }
        assert_eq!(seen, 2);
        assert!(!listener.person_came().unwrap());
    }
}
