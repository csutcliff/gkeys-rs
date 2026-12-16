//! Dedicated LED control thread for G815 keyboard
//!
//! Handles all LED operations asynchronously to avoid blocking the main event loop
//! and to properly manage flashing patterns.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::events::{self, Hidpp, RgbIdx};

/// Commands that can be sent to the LED controller thread
#[derive(Debug)]
pub enum LedCommand {
    /// Set MR LED on or off
    SetMrLed(bool),
    /// Set profile LED (M1, M2, or M3)
    SetProfileLed(u8),
    /// Set all G-keys to the same color
    SetAllGKeysLed { r: u8, g: u8, b: u8 },
    /// Set G-keys for recording mode (selected key red, others off)
    SetGKeysRecording { selected_gkey: u8 },
    /// Start MR LED slow flashing (500ms on/off)
    StartMrFlashing,
    /// Stop MR LED flashing and turn it off
    StopMrFlashing,
    /// Quick flash MR LED (for successful save)
    QuickFlashMr { count: u8 },
    /// Set entire keyboard to a single color
    SetFullKeyboardColor { r: u8, g: u8, b: u8 },
    /// Restore G-keys to configured color (None: no rgb_color, so nothing is written)
    RestoreGKeysColor { color: Option<(u8, u8, u8)> },
    /// Shutdown the LED controller thread
    Shutdown,
}

/// MR LED flash interval during recording (500ms on, 500ms off)
const MR_FLASH_INTERVAL: Duration = Duration::from_millis(500);

/// MR LED quick flash interval for success (125ms on, 125ms off)
const MR_QUICK_FLASH_INTERVAL: Duration = Duration::from_millis(125);

/// Time window (ms) to ignore MR events after LED write
const MR_LED_DEBOUNCE_MS: u64 = 30;

/// LED controller that runs operations in a dedicated thread
pub struct LedController {
    tx: Sender<LedCommand>,
    thread: Option<JoinHandle<()>>,
    /// Timestamp of last MR LED write (ms since UNIX epoch)
    /// Cleared after consuming one phantom event
    mr_led_write_time: Arc<AtomicU64>,
}

impl LedController {
    /// Create a new LED controller with its own thread. `paint_keys` is whether
    /// the config has an `rgb_color`; without one no key colour is ever written.
    pub fn new(device_path: PathBuf, hidpp: Hidpp, paint_keys: bool) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let mr_led_write_time = Arc::new(AtomicU64::new(0));
        let mr_time_clone = mr_led_write_time.clone();

        let path_clone = device_path.clone();
        let thread = thread::Builder::new()
            .name("led-controller".into())
            .spawn(move || {
                if let Err(e) = led_worker(path_clone, hidpp, paint_keys, rx, mr_time_clone) {
                    log::error!("LED worker error: {}", e);
                }
            })
            .context("Failed to spawn LED controller thread")?;

        log::debug!("LED controller started for {}", device_path.display());

        Ok(Self {
            tx,
            thread: Some(thread),
            mr_led_write_time,
        })
    }

    /// Check if MR event is from LED write (within debounce window)
    /// Consumes at most one event per LED write by clearing the timestamp
    pub fn is_mr_event_from_led(&self) -> bool {
        let write_time = self.mr_led_write_time.load(Ordering::SeqCst);
        if write_time == 0 {
            return false; // No pending LED write or already consumed
        }
        let now = current_time_ms();
        if now.saturating_sub(write_time) < MR_LED_DEBOUNCE_MS {
            // Within window - consume by clearing timestamp
            self.mr_led_write_time.store(0, Ordering::SeqCst);
            true
        } else {
            false // Outside window, real press
        }
    }

    /// Send a command to the LED controller
    fn send(&self, cmd: LedCommand) {
        if let Err(e) = self.tx.send(cmd) {
            log::warn!("Failed to send LED command: {}", e);
        }
    }

    /// Set MR LED on or off
    pub fn set_mr_led(&self, on: bool) {
        self.send(LedCommand::SetMrLed(on));
    }

    /// Set profile LED (M1, M2, or M3)
    pub fn set_profile_led(&self, profile: u8) {
        self.send(LedCommand::SetProfileLed(profile));
    }

    /// Set all G-keys to the same color
    pub fn set_all_gkeys_led(&self, r: u8, g: u8, b: u8) {
        self.send(LedCommand::SetAllGKeysLed { r, g, b });
    }

    /// Set G-keys for recording mode (selected key red, others off)
    pub fn set_gkeys_recording(&self, selected_gkey: u8) {
        self.send(LedCommand::SetGKeysRecording { selected_gkey });
    }

    /// Start MR LED slow flashing
    pub fn start_mr_flashing(&self) {
        self.send(LedCommand::StartMrFlashing);
    }

    /// Stop MR LED flashing
    pub fn stop_mr_flashing(&self) {
        self.send(LedCommand::StopMrFlashing);
    }

    /// Quick flash MR LED for successful save
    pub fn quick_flash_mr(&self, count: u8) {
        self.send(LedCommand::QuickFlashMr { count });
    }

    /// Set entire keyboard to a single color
    pub fn set_full_keyboard_color(&self, r: u8, g: u8, b: u8) {
        self.send(LedCommand::SetFullKeyboardColor { r, g, b });
    }

    /// Restore G-keys to configured color (None: no rgb_color, so nothing is written)
    pub fn restore_gkeys_color(&self, color: Option<(u8, u8, u8)>) {
        self.send(LedCommand::RestoreGKeysColor { color });
    }

}

impl Drop for LedController {
    fn drop(&mut self) {
        self.send(LedCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Get current time in milliseconds since UNIX epoch
fn current_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// LED worker thread function
fn led_worker(
    device_path: PathBuf,
    hidpp: Hidpp,
    paint_keys: bool,
    rx: Receiver<LedCommand>,
    mr_led_write_time: Arc<AtomicU64>,
) -> Result<()> {
    // Open device for writing (separate handle from the reader)
    let mut file = OpenOptions::new()
        .write(true)
        .open(&device_path)
        .with_context(|| format!("LED worker failed to open {}", device_path.display()))?;

    log::debug!("LED worker opened {}", device_path.display());

    // The command builders write the direct device index (0xff); patch in
    // this keyboard's own.
    let write_report = |file: &mut std::fs::File, data: &[u8; 20], out: &mut WriteState| {
        let mut data = *data;
        data[1] = hidpp.device;
        write_raw(file, &data, out);
    };
    // A keyboard without the lighting features gets no colour commands, rather
    // than a report that lands on whatever feature has that index. Nor does one
    // with no rgb_color in the config: a key's colour cannot be read back, so
    // once painted there would be nothing to restore it to but black.
    let rgb = hidpp.rgb.filter(|_| paint_keys);
    let write_rgb = |file: &mut std::fs::File, cmds: &dyn Fn(&RgbIdx) -> Vec<[u8; 20]>, out: &mut WriteState| {
        if let Some(rgb) = rgb {
            for cmd in cmds(&rgb) {
                write_report(file, &cmd, out);
            }
        }
    };
    // A keyboard without the MKEYS or MR feature has no such LED: write nothing
    // rather than a report that lands on whatever feature has that index.
    let write_mr = |file: &mut std::fs::File, on: bool, out: &mut WriteState| {
        if let Some(idx) = hidpp.mr {
            write_report(file, &events::mr_led_command(on, idx), out);
        }
    };

    let mut flashing = false;
    let mut flash_on = false;
    let mut last_flash = Instant::now();
    // Set once a write errors out (USB removed). Skip subsequent writes
    // including the Shutdown sequence so we don't spam ENODEV warnings
    // every time a LedController is dropped after a disconnect.
    let mut out = WriteState::default();

    loop {
        // Use timeout to handle flashing
        let timeout = if flashing {
            MR_FLASH_INTERVAL.saturating_sub(last_flash.elapsed())
        } else {
            Duration::from_secs(3600) // Long timeout when not flashing
        };

        match rx.recv_timeout(timeout) {
            Ok(cmd) => {
                log::trace!("LED command: {:?}", cmd);
                match cmd {
                    LedCommand::SetMrLed(on) => {
                        // Set flag before writing MR LED command
                        mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                        write_mr(&mut file, on, &mut out);
                    }

                    LedCommand::SetProfileLed(profile) => {
                        if let Some(idx) = hidpp.mkeys {
                            write_report(&mut file, &events::led_command(profile, idx), &mut out);
                        }
                    }

                    LedCommand::SetAllGKeysLed { r, g, b } => {
                        write_rgb(&mut file, &|i| vec![events::all_gkeys_led_command(r, g, b, i.per_key), events::led_commit_command(i.per_key)], &mut out);
                    }

                    LedCommand::SetGKeysRecording { selected_gkey } => {
                        for g in 1..=5u8 {
                            let (r, gv, b) = if g == selected_gkey {
                                (255, 0, 0) // Red for selected
                            } else {
                                (0, 0, 0) // Off for others
                            };
                            write_rgb(&mut file, &|i| vec![events::gkey_led_command(g, r, gv, b, i.per_key)], &mut out);
                        }
                        write_rgb(&mut file, &|i| vec![events::led_commit_command(i.per_key)], &mut out);
                    }

                    LedCommand::StartMrFlashing => {
                        flashing = true;
                        flash_on = true;
                        last_flash = Instant::now();
                        // Set flag before writing MR LED command
                        mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                        write_mr(&mut file, true, &mut out);
                    }

                    LedCommand::StopMrFlashing => {
                        flashing = false;
                        // Set flag before writing MR LED command
                        mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                        write_mr(&mut file, false, &mut out);
                    }

                    LedCommand::QuickFlashMr { count } => {
                        flashing = false;
                        for _ in 0..count {
                            // Set flag before each MR LED command
                            mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                            write_mr(&mut file, true, &mut out);
                            thread::sleep(MR_QUICK_FLASH_INTERVAL);
                            mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                            write_mr(&mut file, false, &mut out);
                            thread::sleep(MR_QUICK_FLASH_INTERVAL);
                        }
                    }

                    LedCommand::SetFullKeyboardColor { r, g, b } => {
                        // Send initialization sequence first (required for direct mode)
                        write_rgb(
                            &mut file,
                            &|i| {
                                let mut cmds = events::direct_mode_init_commands(i);
                                // Set all keys to the specified color
                                cmds.extend(events::full_keyboard_color_commands(r, g, b, i.per_key));
                                cmds.push(events::led_commit_command(i.per_key));
                                cmds
                            },
                            &mut out,
                        );
                    }

                    LedCommand::RestoreGKeysColor { color } => {
                        let (r, g, b) = color.unwrap_or((0, 0, 0));
                        write_rgb(&mut file, &|i| vec![events::all_gkeys_led_command(r, g, b, i.per_key), events::led_commit_command(i.per_key)], &mut out);
                    }

                    LedCommand::Shutdown => {
                        if !out.dead {
                            // Turn off LEDs before exiting. On a reconnect this
                            // is the previous keyboard's handle, whose device has
                            // gone, so a failed write here is expected.
                            out.quiet = true;
                            mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                            write_mr(&mut file, false, &mut out);
                            write_rgb(&mut file, &|i| vec![events::all_gkeys_led_command(0, 0, 0, i.per_key), events::led_commit_command(i.per_key)], &mut out);
                        }
                        log::debug!("LED worker shutting down");
                        break;
                    }
                }
            }

            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Handle flash toggle on timeout
                if flashing && last_flash.elapsed() >= MR_FLASH_INTERVAL {
                    flash_on = !flash_on;
                    last_flash = Instant::now();
                    // Set flag before writing MR LED command
                    mr_led_write_time.store(current_time_ms(), Ordering::SeqCst);
                    write_mr(&mut file, flash_on, &mut out);
                }
            }

            Err(mpsc::RecvTimeoutError::Disconnected) => {
                log::debug!("LED worker channel disconnected");
                break;
            }
        }
    }

    Ok(())
}

/// One LED handle's write state. `dead` latches on the first failed write.
/// `quiet` is set while shutting down, where a failure is expected: after a
/// reconnect the handle being shut down belongs to the unplugged keyboard.
#[derive(Default)]
struct WriteState {
    dead: bool,
    quiet: bool,
}

/// Write a HID report to the device. Once a write fails (typically ENODEV
/// after the USB node vanished) the `dead` flag latches and subsequent
/// writes are skipped silently, so a dropped LedController or a burst of
/// queued commands doesn't spam the log with repeated errors.
fn write_raw(file: &mut std::fs::File, data: &[u8; 20], out: &mut WriteState) {
    if out.dead {
        return;
    }
    if let Err(e) = file.write_all(data) {
        if out.quiet {
            log::debug!("LED shutdown write failed ({}); device already gone", e);
        } else {
            log::warn!("LED write failed ({}); suppressing further writes on this handle", e);
        }
        out.dead = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    // Records this thread's warnings. led_worker runs on the test's own thread
    // below, so tests running in parallel do not see each other's records.
    struct Capture;
    thread_local!(static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool { true }
        fn log(&self, record: &log::Record) {
            if record.level() <= log::Level::Warn {
                WARNINGS.with(|w| w.borrow_mut().push(record.args().to_string()));
            }
        }
        fn flush(&self) {}
    }

    /// Run the worker over /dev/full, where every write fails, as it does on a
    /// keyboard that has been unplugged, and return the warnings it logged.
    fn warnings_from(commands: Vec<LedCommand>) -> Vec<String> {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
        });
        WARNINGS.with(|w| w.borrow_mut().clear());
        let (tx, rx) = mpsc::channel();
        for c in commands {
            tx.send(c).unwrap();
        }
        led_worker(PathBuf::from("/dev/full"), Hidpp::G815, true, rx, Arc::new(AtomicU64::new(0))).unwrap();
        WARNINGS.with(|w| w.borrow().clone())
    }

    // Dropping the previous keyboard's controller on reconnect shuts down a
    // handle whose device is gone; that failing is expected, not a warning.
    #[test]
    fn a_failed_write_while_shutting_down_is_not_a_warning() {
        assert_eq!(warnings_from(vec![LedCommand::Shutdown]), Vec::<String>::new());
    }

    /// Run the worker over a plain file and return the reports it wrote.
    fn reports_from(paint_keys: bool, commands: Vec<LedCommand>) -> Vec<Vec<u8>> {
        let path = std::env::temp_dir().join(format!("gkeys-rs-led-{}-{paint_keys}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let (tx, rx) = mpsc::channel();
        for c in commands {
            tx.send(c).unwrap();
        }
        led_worker(path.clone(), Hidpp::G815, paint_keys, rx, Arc::new(AtomicU64::new(0))).unwrap();
        let written = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        written.chunks(20).map(<[u8]>::to_vec).collect()
    }

    // Issue #1: a G915 lit from elsewhere (no rgb_color) lost its G-key lights,
    // because the daemon painted them and then wrote black. The keyboard cannot
    // be asked what colour a key has, so there is nothing to put back.
    #[test]
    fn without_rgb_color_no_key_colour_is_written() {
        let per_key = Hidpp::G815.rgb.unwrap().per_key;
        let recording_then_exit = || {
            vec![
                LedCommand::SetAllGKeysLed { r: 255, g: 255, b: 255 },
                LedCommand::SetGKeysRecording { selected_gkey: 2 },
                LedCommand::RestoreGKeysColor { color: None },
                LedCommand::SetMrLed(true),
                LedCommand::Shutdown,
            ]
        };
        let written = reports_from(false, recording_then_exit());
        assert!(written.iter().all(|r| r[2] != per_key), "{written:02x?}");
        // The MR LED is not a key colour: it still shows the recording state
        assert!(written.iter().any(|r| r[2] == Hidpp::G815.mr.unwrap()), "{written:02x?}");
        // With rgb_color the same commands paint the G-keys as before
        assert!(reports_from(true, recording_then_exit()).iter().any(|r| r[2] == per_key));
    }

    #[test]
    fn a_failed_write_to_a_live_handle_still_warns_once() {
        let w = warnings_from(vec![LedCommand::SetProfileLed(1), LedCommand::SetMrLed(true), LedCommand::Shutdown]);
        assert_eq!(w.len(), 1, "{w:?}");
    }
}
