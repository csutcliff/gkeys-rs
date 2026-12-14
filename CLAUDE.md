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

- **HID report format**: 20 bytes, prefix `11 ff`, byte 2 identifies event type (`0a`=G-key, `0b`=M-key, `0c`=MR)
- **LED control**: Direct write to hidraw device (command `11 ff 0b 1c <mask>`)
- **RGB color**: Applied to all keyboard zones on startup and reconnect via `rgb_color` config field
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
