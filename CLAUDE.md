# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Run

Build on neo; the daemon runs on the desktop. `scp target/release/gkeys-rs
desktop:`, then run the deploy and service lines below via `ssh desktop`.

```bash
cargo build --release

# Deploy to system path (service runs /usr/bin/gkeys-rs)
systemctl --user stop gkeys-rs.service
sudo cp target/release/gkeys-rs /usr/bin/gkeys-rs
systemctl --user start gkeys-rs.service

# Test manually with debug logging (without service)
systemctl --user stop gkeys-rs.service
RUST_LOG=debug /usr/bin/gkeys-rs

# Service management
systemctl --user status gkeys-rs.service
systemctl --user restart gkeys-rs.service
journalctl --user -u gkeys-rs.service -f
```

## Release Process

1. Bump version in `Cargo.toml`
2. Run `cargo update --workspace` to update `Cargo.lock` (the AUR package uses `--locked` and will fail if Cargo.lock is stale)
3. Commit and push

The AUR package repo is at `~/claude/gkeys-rs-aur/` (separate git, `ssh://aur@aur.archlinux.org/gkeys-rs-git.git`). It contains only `PKGBUILD` and `.SRCINFO`.

## Architecture

Rust 2024 edition, MSRV 1.85. Single-binary daemon using hidraw directly (not libusb - libusb detaches the kernel HID driver, breaking keyboard detection for other software).

### Key Design Points

- **HID report format**: 20 bytes, prefix `11 <device index>`, byte 2 is the feature index of the event type. The device index is `ff` for a wired keyboard or the pairing slot behind a receiver (probed per keyboard, see `KEYBOARDS` in `events.rs`). The feature indices for GKEYS (0x8010), MKEYS (0x8020) and MR (0x8030) are looked up at init (`Hidpp` in `events.rs`); a G815 gives `0a`/`0b`/`0c`, a G915 behind a receiver `11`/`12`/`13`. Lighting (RGB_EFFECTS 0x8071, PER_KEY_LIGHTING_V2 0x8081, DISABLE_KEYS_BY_USAGE 0x4522) and WIRELESS_DEVICE_STATUS (0x1d4b) are looked up the same way. Only the G815 is tested. A wireless keyboard announcing a power-on that needs reconfiguring produces `Event::Reconnected`, which makes the main loop reopen and re-init the device (a G815 is wired and has no such feature).
- **LED control**: Direct write to hidraw device (command `11 <device index> <MKEYS index> 1c <mask>`)
- **RGB color**: Applied to all keyboard zones on startup and reconnect via `rgb_color` config field. Without `rgb_color` no key colour is ever written, G-key recording feedback included (`paint_keys` in `led.rs`): PER_KEY_LIGHTING_V2 has no getter, so a painted key could not be put back (issue #1, a G915 lit by OpenRGB lost its G-key lights).
- **Node choice**: `Device::open` tries every connected `KEYBOARDS` match in table order (`find_hidraw_devices`) and keeps the first that answers; a G915 on its cable still has its receiver node, which no longer answers. A udev wake is a disconnect only when the open node is no longer the first candidate that has not already failed to answer (`is_preferred`; `Device::skipped` holds the failed ones until they go away), so another node of the same keyboard coming or going does not restart setup. `hidpp_call` fails at once on an error reply, in the HID++ 1.0 form a receiver gives for a keyboard it cannot reach (`10 <slot> 8f ...`) or the 2.0 form (`11 <index> ff ...`), instead of waiting out the timeout.
- **Typeout**: `typeout` sends key codes, so what appears depends on the desktop layout. `keyboard_mapping` in the config picks the table (`Layout` in `uinput.rs`: US default, `gb`); letters come from `KEY_MAP` because key codes follow the QWERTY rows, not the alphabet (they were once built as `KEY_A + i`, which typed the wrong key for every letter after `a`).
- **Profile switching**: M1/M2/M3 keys switch between `MEMORY_1`/`MEMORY_2`/`MEMORY_3` config sections
- **Auto-reconnection**: Survives KVM switches, monitor standby, USB resets
- **HID buffer drain**: After initialization and LED setup, the keyboard queues HID response reports in the hidraw buffer. These are drained before entering the event loop to prevent phantom G-key events (e.g., G1 firing on every boot). The MR LED has separate debounce logic (`is_mr_event_from_led`) for phantom events caused by LED writes during normal operation.
- **Control socket** (`control.rs`): path from single shared `socket_path()`, used by daemon and client. Order: `$XDG_RUNTIME_DIR`, then `/run/user/<euid>`, then `/tmp`. Client: `gkeys-rs --set-profile <n>`.
  Detail in `docs/control-socket.md`: read before changing `control.rs`.

### Configuration Notes

- **Full paths required** in macro commands: systemd user services don't have `~/.local/bin` in PATH
- **GUI apps need systemd-run**: Use `systemd-run --user --scope /usr/bin/alacritty` for apps that should survive service restarts
- **hass-cli**: Requires `HASS_SERVER` and `HASS_TOKEN` env vars from `~/.config/environment.d/envvars.conf`
