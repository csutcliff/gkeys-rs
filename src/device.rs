//! hidraw device discovery and I/O

use std::fs::{read_dir, read_to_string, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::events::{parse_report, Event, Hidpp, KeyboardDef, RgbIdx, KEYBOARDS};

/// How long to wait for a HID++ response before retrying
const HIDPP_RESPONSE_TIMEOUT: Duration = Duration::from_millis(200);

/// Maximum time to spend waiting for the keyboard firmware to respond to
/// its first HID++ query after the hidraw node appears. On a KVM-mediated
/// re-enumeration the firmware can take a second or two before it answers.
const HIDPP_READY_TIMEOUT: Duration = Duration::from_secs(3);

/// How many times to retry the full init sequence before giving up
const INIT_MAX_ATTEMPTS: u32 = 3;

pub struct Device {
    file: File,
    path: PathBuf,
    /// Which entry of `KEYBOARDS` this is
    def: &'static KeyboardDef,
    /// Optional external fd (e.g. udev watcher pipe) that breaks blocking
    /// reads when it becomes readable, signalling a disconnect.
    wake_fd: Option<std::os::fd::RawFd>,
    /// Optional external fd (control-socket listener pipe) that breaks
    /// blocking reads when a control request has been queued. Unlike
    /// `wake_fd`, this does not signal a disconnect.
    control_fd: Option<std::os::fd::RawFd>,
    /// Feature indices looked up by `initialize_gkeys`
    hidpp: Hidpp,
    /// Nodes tried before this one at open that did not answer. A udev wake
    /// does not send the daemon back to them; one that goes away is forgotten,
    /// so it is tried again if it returns.
    skipped: Vec<PathBuf>,
}

impl Device {
    /// Open the first supported keyboard that answers
    pub fn open(wake_fd: Option<std::os::fd::RawFd>, control_fd: Option<std::os::fd::RawFd>) -> Result<Self> {
        let mut candidates = find_hidraw_devices(Path::new(HIDRAW_CLASS))?;
        let Some((last_path, last_def)) = candidates.pop() else {
            bail!(
                "No supported keyboard found ({}). Is it connected and not claimed by another program?",
                KEYBOARDS.iter().map(|d| d.name).collect::<Vec<_>>().join(", ")
            );
        };
        // A node being there does not mean its keyboard answers: a G915's
        // receiver node stays while the keyboard is on its cable.
        let mut skipped = Vec::new();
        for (path, def) in candidates {
            match Self::open_node(path.clone(), def, wake_fd, control_fd) {
                Ok(dev) => return Ok(Self { skipped, ..dev }),
                Err(e) => {
                    log::warn!("{} ({}) not usable: {:#} - trying the next node", path.display(), def.name, e);
                    skipped.push(path);
                }
            }
        }
        Ok(Self { skipped, ..Self::open_node(last_path, last_def, wake_fd, control_fd)? })
    }

    /// Open one hidraw node and set its keyboard up
    fn open_node(
        path: PathBuf,
        def: &'static KeyboardDef,
        wake_fd: Option<std::os::fd::RawFd>,
        control_fd: Option<std::os::fd::RawFd>,
    ) -> Result<Self> {
        // Open with read+write for both receiving events and sending commands
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        log::info!("Opened device: {} ({})", path.display(), def.name);

        let mut dev = Self { file, path, def, wake_fd, control_fd, hidpp: Hidpp::default(), skipped: Vec::new() };

        // Retry the full init sequence. On a KVM-mediated reconnect the
        // keyboard firmware is sometimes not yet responsive to HID++, and
        // an earlier failed exchange can leave stale reports in the queue.
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=INIT_MAX_ATTEMPTS {
            match dev.initialize_gkeys() {
                Ok(()) => {
                    if attempt > 1 {
                        log::info!("HID++ init succeeded on attempt {}", attempt);
                    }
                    return Ok(dev);
                }
                Err(e) => {
                    log::warn!("HID++ init attempt {}/{} failed: {}", attempt, INIT_MAX_ATTEMPTS, e);
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("HID++ init failed with no error recorded")))
    }

    /// Initialize G-key software mode via HID++ 2.0.
    ///
    /// Disables onboard profiles and enables G-key diversion so presses arrive
    /// as vendor reports on interface 1 instead of being handled by the
    /// keyboard's onboard macro engine. Each HID++ exchange verifies that the
    /// response actually matches the query — the previous implementation
    /// blindly consumed whatever byte was next in the hidraw queue, which on
    /// a KVM re-enumeration was often a stale buffered report.
    fn initialize_gkeys(&mut self) -> Result<()> {
        // Discard anything left in the hidraw queue from the previous session
        // before we start trying to match request/response pairs.
        self.drain_buffer();

        // Wait until the keyboard responds to a trivial HID++ ping. This
        // handles the race where the hidraw node exists but the firmware is
        // still booting after a USB reset.
        self.wait_for_hidpp_ready()?;

        // Query ONBOARD_PROFILES feature index (0x8100)
        let onboard_idx = self.query_feature_index(0x8100)
            .context("querying ONBOARD_PROFILES feature index")?;

        if onboard_idx != 0 {
            log::debug!("ONBOARD_PROFILES feature at index 0x{:02x}", onboard_idx);
            // Set onboard mode to DISABLED (0x02) - disables onboard key bindings
            self.hidpp_call(onboard_idx, 0x10, &[0x02, 0x00])
                .context("setMode(disabled) for ONBOARD_PROFILES")?;
            log::info!("Onboard profiles disabled");
        } else {
            log::warn!("ONBOARD_PROFILES feature not found");
        }

        // Query GKEYS feature index (0x8010)
        let gkeys_idx = self.query_feature_index(0x8010)
            .context("querying GKEYS feature index")?;

        if gkeys_idx == 0 {
            bail!("GKEYS feature not found - keyboard won't deliver G-key events");
        }
        log::debug!("GKEYS feature at index 0x{:02x}", gkeys_idx);

        // The M-key and MR events and LEDs live on their own hidpp, whose
        // indices also differ between models (MKEYS 0x8020, MR 0x8030).
        let mkeys = self.optional_feature_index(0x8020).context("querying MKEYS feature index")?;
        let mr = self.optional_feature_index(0x8030).context("querying MR feature index")?;
        // Lighting (what the colour commands target) and the wireless power-on
        // notification are looked up the same way; the G815 has no wireless one.
        let disable_keys = self.optional_feature_index(0x4522).context("querying DISABLE_KEYS_BY_USAGE feature index")?;
        let effects = self.optional_feature_index(0x8071).context("querying RGB_EFFECTS feature index")?;
        let per_key = self.optional_feature_index(0x8081).context("querying PER_KEY_LIGHTING_V2 feature index")?;
        let wireless = self.optional_feature_index(0x1d4b).context("querying WIRELESS_DEVICE_STATUS feature index")?;
        let rgb = match (effects, per_key) {
            (Some(effects), Some(per_key)) => Some(RgbIdx { disable_keys, effects, per_key }),
            _ => None,
        };
        self.hidpp = Hidpp { gkeys: Some(gkeys_idx), mkeys, mr, rgb, wireless, ..self.hidpp };
        log::info!(
            "HID++ device index 0x{:02x}, feature indices: GKEYS 0x{:02x}, MKEYS {}, MR {}, per-key lighting {}, wireless status {}",
            self.hidpp.device,
            gkeys_idx,
            fmt_index(mkeys),
            fmt_index(mr),
            fmt_index(rgb.map(|r| r.per_key)),
            fmt_index(wireless)
        );

        // Enable G-key diversion so G-key presses generate HID++ vendor
        // reports instead of their default onboard behavior.
        self.hidpp_call(gkeys_idx, 0x20, &[0x01, 0x00])
            .context("enableDiversion for GKEYS")?;
        log::info!("G-key diversion enabled");

        log::info!("G-key software mode initialized");
        Ok(())
    }

    /// Poll the root feature (index 0, function getProtocolVersion = 0x10)
    /// until it answers, confirming the firmware is awake. Each round tries
    /// the keyboard's candidate device indices in order, and the one that
    /// answers is kept in `self.hidpp.device` for every later request.
    fn wait_for_hidpp_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + HIDPP_READY_TIMEOUT;
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            let mut last_err = None;
            for &index in self.def.device_indices {
                self.hidpp.device = index;
                match self.hidpp_call(0x00, 0x10, &[0x00, 0x00, 0x00]) {
                    Ok(_) => {
                        if attempts > 1 {
                            log::debug!("HID++ ready after {} ping(s)", attempts);
                        }
                        return Ok(());
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if Instant::now() >= deadline {
                return Err(last_err.unwrap_or_else(|| anyhow!("no HID++ device index to try")))
                    .context("keyboard firmware never responded to HID++ ping");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// HID++ root.getFeatureIndex(feature_id): returns the feature's index,
    /// or 0 if the feature isn't supported.
    fn query_feature_index(&mut self, feature_id: u16) -> Result<u8> {
        let hi = (feature_id >> 8) as u8;
        let lo = feature_id as u8;
        let resp = self.hidpp_call(0x00, 0x00, &[hi, lo])?;
        Ok(resp[4])
    }

    /// Like `query_feature_index`, but `None` when the feature isn't supported.
    fn optional_feature_index(&mut self, feature_id: u16) -> Result<Option<u8>> {
        Ok(Some(self.query_feature_index(feature_id)?).filter(|&idx| idx != 0))
    }

    /// Send a HID++ 2.0 short request and return the matching response.
    /// `feature_idx` is byte 2 of the report; `function` is byte 3 (high
    /// nibble = function id, low nibble = software id which we leave at 0).
    /// `params` fills bytes 4..20, zero-padded.
    fn hidpp_call(&mut self, feature_idx: u8, function: u8, params: &[u8]) -> Result<[u8; 20]> {
        // Drain any unrelated reports first so the response we match is
        // genuinely ours, not a stale notification still in the queue.
        self.drain_buffer();

        let mut cmd = [0u8; 20];
        cmd[0] = 0x11;
        cmd[1] = self.hidpp.device;
        cmd[2] = feature_idx;
        cmd[3] = function;
        let n = params.len().min(16);
        cmd[4..4 + n].copy_from_slice(&params[..n]);

        self.file.write_all(&cmd).context("write HID++ request")?;

        // Poll for a response that actually matches what we asked for. If
        // the keyboard interleaves an unrelated notification we want to skip
        // it, not mistake it for our reply.
        let deadline = Instant::now() + HIDPP_RESPONSE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("HID++ response timeout for feature 0x{:02x} fn 0x{:02x}", feature_idx, function);
            }
            let mut resp = [0u8; 20];
            if !poll_read(self.file.as_raw_fd(), None, None, &mut resp, remaining, &mut || true)? {
                continue;
            }
            let dev_idx = self.hidpp.device;
            if resp[0] == 0x11 && resp[1] == dev_idx && resp[2] == feature_idx && resp[3] == function {
                return Ok(resp);
            }
            // An error answer to our request, which echoes its feature index
            // and function before the code. Two forms: HID++ 1.0 (0x8f, in a
            // short report), which is how a receiver answers for a keyboard it
            // cannot reach, and HID++ 2.0 (0xff) from the keyboard itself.
            if matches!(resp[0], 0x10 | 0x11) && resp[1] == dev_idx && matches!(resp[2], 0x8f | 0xff)
                && resp[3] == feature_idx && resp[4] == function
            {
                bail!(
                    "HID++ error for feature 0x{:02x} fn 0x{:02x}: err=0x{:02x}",
                    feature_idx, function, resp[5]
                );
            }
            // Unrelated report (e.g. buffered G-key notification). Ignore
            // and keep waiting for our reply.
            log::trace!("HID++ ignoring unrelated report while waiting: {:02x?}", &resp[..8]);
        }
    }

    /// Get the device path
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Device and feature indices found at init, for the LED controller
    pub fn hidpp(&self) -> Hidpp {
        self.hidpp
    }

    /// Drain any buffered HID reports from the device
    ///
    /// After initialization and LED setup, the keyboard may have queued
    /// response/notification reports that would be misinterpreted as key
    /// events. This reads and discards all pending reports.
    pub fn drain_buffer(&mut self) {
        let fd = self.file.as_raw_fd();
        let mut buf = [0u8; 20];
        let mut count = 0;

        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };

            // poll with 0 timeout = non-blocking check
            let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ret <= 0 {
                break;
            }

            match self.file.read(&mut buf) {
                Ok(n) if n > 0 => {
                    count += 1;
                    log::debug!(
                        "Drained buffered report #{}: {:02x?}",
                        count,
                        &buf[..n]
                    );
                }
                _ => break,
            }
        }

        if count > 0 {
            log::info!("Drained {} buffered report(s)", count);
        }
    }

    /// Read and parse a HID event with a short timeout (for recording-mode
    /// poll loop).
    pub fn read_event(&mut self) -> Result<Option<Event>> {
        self.read_event_timeout(Duration::from_millis(100))
    }

    /// Read and parse a HID event, blocking until one arrives, the wake fd
    /// becomes readable, the control fd becomes readable, or an I/O error
    /// occurs.
    ///
    /// - Wake fd fires -> returns a disconnect error so the caller
    ///   reconnects.
    /// - Control fd fires -> returns `Ok(None)`; there's no HID event to
    ///   report, but a control request is now waiting on the channel for
    ///   the caller to pick up. The caller should re-check that channel and
    ///   then call this again.
    pub fn read_event_blocking(&mut self) -> Result<Option<Event>> {
        self.read_event_timeout(Duration::MAX)
    }

    /// Read and parse a HID event with specified timeout
    pub fn read_event_timeout(&mut self, timeout: Duration) -> Result<Option<Event>> {
        let mut buf = [0u8; 20];
        let (path, skipped) = (&self.path, &mut self.skipped);
        let mut still_preferred = || is_preferred(path, skipped, &present_nodes());
        if !poll_read(self.file.as_raw_fd(), self.wake_fd, self.control_fd, &mut buf, timeout, &mut still_preferred)? {
            return Ok(None);
        }
        Ok(parse_report(&buf, &self.hidpp))
    }

}

fn fmt_index(idx: Option<u8>) -> String {
    idx.map_or("absent".to_string(), |i| format!("0x{:02x}", i))
}

/// Poll the device fd (and optional wake/control fds) for readability, then
/// read one report. Returns:
/// - `Ok(true)` if `buf` was filled from the device fd
/// - `Ok(false)` if the timeout expired, or the control fd fired (there is
///   no HID data to report either way; on an infinite timeout, reaching
///   `Ok(false)` means the control fd fired, since the timeout itself can't
///   expire)
/// - `Err(_)` if the wake fd fired and `still_preferred` says the open node is
///   no longer the one to use (disconnect), the device EOFed, or a real I/O
///   error occurred
fn poll_read(
    dev_fd: std::os::fd::RawFd,
    wake_fd: Option<std::os::fd::RawFd>,
    control_fd: Option<std::os::fd::RawFd>,
    buf: &mut [u8; 20],
    timeout: Duration,
    still_preferred: &mut dyn FnMut() -> bool,
) -> Result<bool> {
    let mut pfds = [
        libc::pollfd { fd: dev_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd {
            fd: wake_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: control_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // Only ask poll() to look at as many entries as are actually in use;
    // entries beyond that stay at fd -1 and are never touched.
    let nfds = if control_fd.is_some() {
        3
    } else if wake_fd.is_some() {
        2
    } else {
        1
    };

    // poll() takes milliseconds as int. Duration::MAX would overflow, so
    // cap to -1 (infinite wait) for effectively-infinite timeouts.
    let timeout_ms: i32 = if timeout == Duration::MAX {
        -1
    } else {
        timeout.as_millis().min(i32::MAX as u128) as i32
    };

    let ret = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            return Ok(false);
        }
        return Err(e.into());
    }
    if ret == 0 {
        return Ok(false);
    }

    // Wake fd fired: one of a supported keyboard's hidraw nodes came or went.
    // The caller reconnects only if that changed which node to be on: this one
    // has gone, or one that is tried before it has appeared (a G915 put on its
    // cable). Otherwise it was another node of the same keyboard, such as the
    // G815's second one arriving after this one opened, or a cable's other
    // nodes going after the receiver's was reopened; consume it and carry on.
    if wake_fd.is_some()
        && pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
        && (crate::udev_watcher::drain_wake(pfds[1].fd) || !still_preferred())
    {
        bail!("wake fd signalled disconnect");
    }

    // Control fd fired - a request is waiting on the control channel. This
    // is not a disconnect, so just report "no data" and let the caller
    // check the channel.
    if control_fd.is_some() && pfds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        return Ok(false);
    }

    // Device fd error/hangup - stale fd after USB removal
    if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        bail!("device fd hangup/error (revents=0x{:x})", pfds[0].revents);
    }

    if pfds[0].revents & libc::POLLIN == 0 {
        return Ok(false);
    }

    // SAFETY: valid fd, valid buffer, len fits in size_t.
    let n = unsafe { libc::read(dev_fd, buf.as_mut_ptr() as *mut _, buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if n == 0 {
        // EOF on a hidraw fd means the device was unplugged - this used to
        // silently return Ok(None) and the main loop would busy-spin.
        bail!("device returned EOF");
    }
    Ok(true)
}

/// Where the kernel lists the hidraw nodes
const HIDRAW_CLASS: &str = "/sys/class/hidraw";

/// The nodes `Device::open` would try now, in order; none if they cannot be listed.
fn present_nodes() -> Vec<PathBuf> {
    find_hidraw_devices(Path::new(HIDRAW_CLASS))
        .map(|found| found.into_iter().map(|(path, _)| path).collect())
        .unwrap_or_default()
}

/// True while `open` is still the node to be on, given the nodes `present`
/// now: the first of them that has not already failed to answer.
fn is_preferred(open: &Path, skipped: &mut Vec<PathBuf>, present: &[PathBuf]) -> bool {
    // A skipped node that has gone is forgotten: back again it is a fresh
    // connection and worth another try.
    skipped.retain(|p| present.contains(p));
    present.iter().find(|p| !skipped.contains(p)).is_some_and(|p| p == open)
}

/// The hidraw node of every supported keyboard that is connected, in the order
/// to try them (`KEYBOARDS` order), checking the USB interface where a
/// definition names one.
fn find_hidraw_devices(class_dir: &Path) -> Result<Vec<(PathBuf, &'static KeyboardDef)>> {
    let mut found = Vec::new();
    for entry in read_dir(class_dir)? {
        let entry = entry?;
        let hidraw_name = entry.file_name();
        let device_path = entry.path().join("device");

        // Read uevent to get HID_ID, e.g. HID_ID=0003:0000046D:0000C33F
        let Ok(uevent) = read_to_string(device_path.join("uevent")) else { continue };
        for line in uevent.lines() {
            let Some(id) = line.strip_prefix("HID_ID=") else { continue };
            let parts: Vec<&str> = id.split(':').collect();
            if parts.len() < 3 {
                continue;
            }
            let (Ok(vendor), Ok(product)) =
                (u32::from_str_radix(parts[1], 16), u32::from_str_radix(parts[2], 16))
            else {
                continue;
            };
            for (rank, def) in KEYBOARDS.iter().enumerate() {
                if vendor != def.vendor_id as u32 || product != def.product_id as u32 {
                    continue;
                }
                // Interface 1 has :1.1/ in the full device path
                if let Some(n) = def.interface {
                    let real_path = std::fs::canonicalize(&device_path)?;
                    if !real_path.to_string_lossy().contains(&format!(":1.{}/", n)) {
                        continue;
                    }
                }
                found.push((rank, PathBuf::from(format!("/dev/{}", hidraw_name.to_string_lossy())), def));
            }
        }
    }
    found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(found.into_iter().map(|(_, path, def)| (path, def)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd};

    fn pipe() -> (File, File) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe() failed");
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    /// Poll with udev wakes pending. `still_preferred` is what a fresh look at
    /// the hidraw nodes would say about the open one.
    fn poll_with_wake(still_preferred: bool) -> (Result<bool>, File) {
        let (dev_r, _dev_w) = pipe();
        let (wake_r, mut wake_w) = pipe();
        wake_w.write_all(&[1, 1]).unwrap();
        let mut buf = [0u8; 20];
        let got = poll_read(dev_r.as_raw_fd(), Some(wake_r.as_raw_fd()), None, &mut buf, Duration::from_millis(100), &mut || still_preferred);
        (got, wake_r)
    }

    fn pending(fd: &File) -> bool {
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // POLLIN only: the writer has gone by now, so the pipe also reports POLLHUP.
        unsafe { libc::poll(&mut pfd, 1, 0) > 0 && pfd.revents & libc::POLLIN != 0 }
    }

    // The G815's second hidraw node arrives after the daemon has opened the
    // first. Issue #1: a G915 coming off its cable takes three nodes with it,
    // the last two after the daemon is already back on the receiver's node,
    // and each of those used to start the whole setup again.
    #[test]
    fn a_wake_that_leaves_the_open_node_preferred_is_not_a_disconnect() {
        let (got, wake_r) = poll_with_wake(true);
        assert!(matches!(got, Ok(false)), "got {got:?}");
        assert!(!pending(&wake_r), "the wake bytes were left in the pipe, so a blocking read would spin");
    }

    // The open node has gone, or (issue #1) a G915 on its receiver was put on
    // its cable, where it stops answering the receiver.
    #[test]
    fn a_wake_after_which_another_node_is_preferred_is_a_disconnect() {
        assert!(poll_with_wake(false).0.is_err());
    }

    #[test]
    fn a_dead_udev_watcher_is_a_disconnect() {
        let (dev_r, _dev_w) = pipe();
        let (wake_r, wake_w) = pipe();
        drop(wake_w);
        let mut buf = [0u8; 20];
        let got = poll_read(dev_r.as_raw_fd(), Some(wake_r.as_raw_fd()), None, &mut buf, Duration::from_millis(100), &mut || true);
        assert!(got.is_err(), "got {got:?}");
    }

    fn nodes(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|n| PathBuf::from(format!("/dev/{n}"))).collect()
    }

    // A node opened because an earlier one did not answer was never the first
    // candidate, so every later hotplug of a keyboard node reopened it, after
    // ten seconds of pinging the dead one again.
    #[test]
    fn a_node_that_did_not_answer_does_not_pull_the_daemon_back() {
        let mut skipped = nodes(&["hidraw16"]);
        assert!(is_preferred(Path::new("/dev/hidraw8"), &mut skipped, &nodes(&["hidraw16", "hidraw8"])));
    }

    #[test]
    fn a_skipped_node_that_went_away_is_tried_again_when_it_returns() {
        let mut skipped = nodes(&["hidraw16"]);
        let open = Path::new("/dev/hidraw8");
        assert!(is_preferred(open, &mut skipped, &nodes(&["hidraw8"])));
        assert!(!is_preferred(open, &mut skipped, &nodes(&["hidraw16", "hidraw8"])));
    }

    #[test]
    fn the_open_node_going_or_an_earlier_one_arriving_is_a_change() {
        let open = Path::new("/dev/hidraw8");
        assert!(is_preferred(open, &mut Vec::new(), &nodes(&["hidraw8"])));
        assert!(!is_preferred(open, &mut Vec::new(), &nodes(&[])));
        assert!(!is_preferred(open, &mut nodes(&["hidraw16"]), &nodes(&["hidraw16"])));
        assert!(!is_preferred(open, &mut Vec::new(), &nodes(&["hidraw16", "hidraw8"])));
    }

    /// A Device whose hidraw node is one end of a datagram socket pair; the
    /// other end plays the keyboard or its receiver.
    fn fake_device(device_index: u8) -> (Device, std::os::unix::net::UnixDatagram) {
        let (ours, theirs) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let dev = Device {
            file: File::from(std::os::fd::OwnedFd::from(ours)),
            path: PathBuf::from("/dev/null"),
            def: &KEYBOARDS[0],
            wake_fd: None,
            control_fd: None,
            hidpp: Hidpp { device: device_index, ..Hidpp::default() },
            skipped: Vec::new(),
        };
        (dev, theirs)
    }

    // Issue #1: with the keyboard on its cable the receiver answers for its
    // slot with a short HID++ 1.0 error (10 01 8f 00 11 08 00 in the log).
    // That is an answer, not silence to sit out the timeout on, slot by slot.
    #[test]
    fn a_receiver_error_for_our_request_fails_the_call_at_once() {
        let err = call_answered_with(0x01, |req| vec![0x10, req[1], 0x8f, req[2], req[3], 0x08, 0x00]);
        assert!(err.contains("err=0x08"), "{err}");
    }

    // The keyboard's own refusal (HID++ 2.0) puts 0xff where the feature index goes
    #[test]
    fn a_keyboard_error_for_our_request_fails_the_call_at_once() {
        let err = call_answered_with(0xff, |req| {
            let mut r = vec![0u8; 20];
            r[..6].copy_from_slice(&[0x11, req[1], 0xff, req[2], req[3], 0x02]);
            r
        });
        assert!(err.contains("err=0x02"), "{err}");
    }

    /// The error from a ping that the other end answers with `reply(request)`.
    fn call_answered_with(device_index: u8, reply: fn(&[u8; 20]) -> Vec<u8>) -> String {
        let (mut dev, other_end) = fake_device(device_index);
        let answering = std::thread::spawn(move || {
            let mut req = [0u8; 20];
            other_end.recv(&mut req).unwrap();
            other_end.send(&reply(&req)).unwrap();
            other_end // stays open until the call has returned
        });
        let err = dev.hidpp_call(0x00, 0x10, &[0, 0, 0]).unwrap_err();
        drop(answering.join().unwrap());
        err.to_string()
    }

    /// A stand-in for /sys/class/hidraw: each node's `device` is a symlink to
    /// its HID device, whose path names the USB interface as sysfs does.
    fn fake_class(test: &str, nodes: &[(&str, &str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gkeys-rs-test-{}-{}", std::process::id(), test));
        let _ = std::fs::remove_dir_all(&root);
        for (hidraw, hid_device, hid_id) in nodes {
            let device = root.join("devices").join(hid_device);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("uevent"), format!("DRIVER=hid-generic\nHID_ID={hid_id}\n")).unwrap();
            let node = root.join("class").join(hidraw);
            std::fs::create_dir_all(&node).unwrap();
            std::os::unix::fs::symlink(&device, node.join("device")).unwrap();
        }
        root.join("class")
    }

    // Issue #1: with a G915 on its cable the receiver's node for it is still
    // there but no longer answers, and the daemon kept opening that one. The
    // wired keyboard's HID++ interface is 2 (the G815's is 1).
    #[test]
    fn a_g915_on_its_cable_is_tried_before_its_receiver_node() {
        let class = fake_class("cable", &[
            ("hidraw8", "usb1/1-3/1-3:1.2/0003:046D:C547.0003/0003:046D:407C.0004", "0003:0000046D:0000407C"),
            ("hidraw7", "usb1/1-3/1-3:1.2/0003:046D:C547.0003", "0003:0000046D:0000C547"),
            ("hidraw14", "usb1/1-2/1-2:1.0/0003:046D:C33E.0005", "0003:0000046D:0000C33E"),
            ("hidraw15", "usb1/1-2/1-2:1.1/0003:046D:C33E.0006", "0003:0000046D:0000C33E"),
            ("hidraw16", "usb1/1-2/1-2:1.2/0003:046D:C33E.0007", "0003:0000046D:0000C33E"),
        ]);
        let found: Vec<(PathBuf, &str)> =
            find_hidraw_devices(&class).unwrap().into_iter().map(|(path, def)| (path, def.name)).collect();
        assert_eq!(
            found,
            [
                (PathBuf::from("/dev/hidraw16"), "Logitech G915 (wired)"),
                (PathBuf::from("/dev/hidraw8"), "Logitech G915 (Lightspeed receiver)"),
            ]
        );
        std::fs::remove_dir_all(class.parent().unwrap()).unwrap();
    }
}
