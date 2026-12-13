//! Udev-based USB hotplug watcher
//!
//! Watches for add and remove events on the G815's hidraw nodes and wakes the
//! main loop via a pipe fd: a remove breaks a blocking read out immediately
//! instead of waiting for an I/O error on the stale fd, and an add cuts a
//! reconnect backoff short so the keyboard is picked up as soon as it is back.

use std::io::Write;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::io::FromRawFd;
use std::thread;

use anyhow::{Context, Result};
use udev::{EventType, MonitorBuilder};

use crate::events::KEYBOARDS;

/// What the watcher writes to the wake pipe. A remove means the open device
/// is gone; an add only means it is worth trying to open one now.
pub const REMOVED: u8 = 1;
pub const ADDED: u8 = 2;

pub struct UdevWatcher {
    wake_rx: OwnedFd,
    // Thread joins implicitly when the process exits; no explicit join needed.
    _thread: thread::JoinHandle<()>,
}

impl UdevWatcher {
    pub fn new() -> Result<Self> {
        let (rx_fd, tx_fd) = make_pipe()?;

        // Clone for the thread (write end only)
        let thread = thread::Builder::new()
            .name("udev-watcher".into())
            .spawn(move || {
                if let Err(e) = run_watcher(tx_fd) {
                    log::error!("udev watcher failed: {}", e);
                }
            })
            .context("Failed to spawn udev watcher thread")?;

        Ok(Self {
            wake_rx: rx_fd,
            _thread: thread,
        })
    }

    /// Raw fd that becomes readable when a disconnect event is observed.
    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx.as_raw_fd()
    }

    /// Drain any pending wake bytes so subsequent polls only fire on NEW events.
    pub fn drain(&self) {
        drain_wake(self.wake_rx.as_raw_fd());
    }
}

/// Read every pending byte from a wake pipe without blocking. True if any of
/// them was a remove, or the watcher thread has gone (the pipe hung up), which
/// was always treated as a disconnect.
pub fn drain_wake(fd: RawFd) -> bool {
    let mut buf = [0u8; 64];
    let mut removed = false;
    loop {
        // Non-blocking peek via poll(0) then read
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ret <= 0 {
            return removed;
        }
        if pfd.revents & libc::POLLIN == 0 {
            return true; // POLLHUP/POLLERR with nothing left to read
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n == 0 {
            return true;
        }
        if n < 0 {
            return removed;
        }
        removed |= buf[..n as usize].iter().any(|&b| b != ADDED);
    }
}

fn make_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // O_CLOEXEC so we don't leak fds into child processes spawned by macros
    let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error()).context("pipe2 failed");
    }
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((rx, tx))
}

fn run_watcher(tx_fd: OwnedFd) -> Result<()> {
    let monitor = MonitorBuilder::new()
        .context("MonitorBuilder::new failed")?
        .match_subsystem("hidraw")
        .context("match_subsystem hidraw failed")?
        .listen()
        .context("monitor listen failed")?;

    log::info!("udev watcher listening for hidraw events");

    // Convert OwnedFd into a File that now owns the fd (no double-close).
    let mut tx = unsafe { std::fs::File::from_raw_fd(tx_fd.into_raw_fd()) };

    // Any supported keyboard's remove event wakes the main loop
    let targets: Vec<(String, String)> = KEYBOARDS
        .iter()
        .map(|k| (format!("{:04x}", k.vendor_id), format!("{:04x}", k.product_id)))
        .collect();

    // `udev::MonitorSocket::iter()` is NON-blocking: it drains pending events
    // and then returns None. Relying on the iterator alone would make this
    // thread exit immediately on startup, close the pipe, and fire a false
    // "disconnect" in the main loop. Instead, poll() the netlink fd ourselves
    // to block until events are available, then drain them via iter().
    let monitor_fd = monitor.as_raw_fd();
    loop {
        let mut pfd = libc::pollfd {
            fd: monitor_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ret = unsafe { libc::poll(&mut pfd, 1, -1) };
        if ret < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e).context("udev monitor poll failed");
        }

        for event in monitor.iter() {
            let Some(byte) = wake_byte(event.event_type()) else {
                continue;
            };
            if !targets.iter().any(|(vendor, product)| event_matches_keyboard(&event, vendor, product)) {
                continue;
            }

            log::info!(
                "udev: {} event for {} - waking main loop",
                event.event_type(),
                event.sysname().to_string_lossy()
            );
            // A connected device treats only REMOVED as a disconnect; either
            // byte cuts short a reconnect backoff.
            let _ = tx.write_all(&[byte]);
        }
    }
}

fn wake_byte(event_type: EventType) -> Option<u8> {
    match event_type {
        EventType::Add => Some(ADDED),
        EventType::Remove => Some(REMOVED),
        _ => None,
    }
}

fn event_matches_keyboard(event: &udev::Event, vendor: &str, product: &str) -> bool {
    // The HID_ID attribute on the parent HID device is "BUS:VVVV:PPPP" (hex,
    // uppercase, zero-padded to 4). On a remove event the device may already
    // be gone from sysfs, so we also check the hidraw's own device path which
    // the kernel reports in the event regardless.
    let mut node: Option<udev::Device> = Some(event.device());
    while let Some(dev) = node {
        if let Some(hid_id) = dev.property_value("HID_ID") {
            let hid_id = hid_id.to_string_lossy().to_ascii_lowercase();
            // Expected: "0003:0000046d:0000c33f"
            let needle = format!(":{:0>8}:{:0>8}", vendor, product);
            if hid_id.ends_with(&needle) {
                return true;
            }
        }
        node = dev.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_and_removes_get_their_own_byte_and_nothing_else_wakes() {
        assert_eq!(wake_byte(EventType::Add), Some(ADDED));
        assert_eq!(wake_byte(EventType::Remove), Some(REMOVED));
        assert_eq!(wake_byte(EventType::Change), None);
        assert_eq!(wake_byte(EventType::Bind), None);
    }
}
