//! G-key HID event definitions and parsing

/// Events from the keyboard
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// G-key pressed (1-5 for G815)
    GKey(u8),
    /// G-key released
    GKeyRelease,
    /// Memory/profile key pressed (1-3)
    MKey(u8),
    /// Memory key released
    MKeyRelease,
    /// Memory Record key pressed
    MRKey,
    /// Memory Record key released
    MRKeyRelease,
    /// A wireless keyboard powered back on and needs its setup repeated
    Reconnected,
}

/// Keyboard definition with HID patterns
#[allow(dead_code)]
pub struct KeyboardDef {
    pub name: &'static str,
    pub vendor_id: u16,
    pub product_id: u16,
    /// USB interface of the HID++ hidraw node, or `None` where there is no
    /// such interface to check (a keyboard paired to a receiver).
    pub interface: Option<u8>,
    /// HID++ device indices to try, in order, until one answers a ping.
    pub device_indices: &'static [u8],
    pub num_gkeys: u8,
    pub num_mkeys: u8,
}

/// HID++ 2.0 addressing of the connected keyboard: device index and feature indices.
///
/// The firmware assigns each feature an index, and the indices differ
/// between models (a G815 uses 0x0a for G-keys, a G915 behind a receiver
/// reported 0x11). `Device::open` looks them up with root.getFeatureIndex.
/// `None` means the keyboard does not have the feature, or the lookup has
/// not run yet; no report is ever matched against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hidpp {
    /// Byte 1 of every report: 0xff when the keyboard is on the other end of
    /// the hidraw node, or its pairing slot behind a receiver.
    pub device: u8,
    pub gkeys: Option<u8>,
    pub mkeys: Option<u8>,
    pub mr: Option<u8>,
    /// Lighting features; `None` when the keyboard lacks per-key lighting or RGB effects.
    pub rgb: Option<RgbIdx>,
    /// WIRELESS_DEVICE_STATUS (0x1d4b): a wireless keyboard announces here that it
    /// has powered on and wants its settings sent again. Wired keyboards lack it.
    pub wireless: Option<u8>,
}

/// Feature indices the colour commands are sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbIdx {
    /// DISABLE_KEYS_BY_USAGE (0x4522); only used to reset the key state before direct mode.
    pub disable_keys: Option<u8>,
    /// RGB_EFFECTS (0x8071)
    pub effects: u8,
    /// PER_KEY_LIGHTING_V2 (0x8081)
    pub per_key: u8,
}

/// HID++ device index for a keyboard addressed directly (wired).
pub const DIRECT_INDEX: u8 = 0xff;

impl Default for Hidpp {
    fn default() -> Self {
        Self { device: DIRECT_INDEX, gkeys: None, mkeys: None, mr: None, rgb: None, wireless: None }
    }
}

impl Hidpp {
    /// The indices a G815 reports, which this daemon was first written against.
    #[cfg(test)]
    pub const G815: Self = Self {
        device: DIRECT_INDEX,
        gkeys: Some(0x0a),
        mkeys: Some(0x0b),
        mr: Some(0x0c),
        rgb: Some(RgbIdx { disable_keys: Some(0x08), effects: 0x0f, per_key: 0x10 }),
        wireless: None,
    };
}

/// Supported keyboards, in the order their nodes are tried when more than one
/// is connected: a G915 on its cable still has its receiver node, which no
/// longer answers, so wired comes before the receiver. Only the G815 has been
/// tested; the G915 entries come from a user's report (issue #1) and are
/// experimental.
pub const KEYBOARDS: &[KeyboardDef] = &[
    KeyboardDef {
        name: "Logitech G815",
        vendor_id: 0x046d,
        product_id: 0xc33f,
        interface: Some(1),
        device_indices: &[DIRECT_INDEX],
        num_gkeys: 5,
        num_mkeys: 3,
    },
    // Interface 2 is where OpenRGB finds this keyboard's HID++ reports (the
    // G815's are on 1); not confirmed on hardware.
    KeyboardDef {
        name: "Logitech G915 (wired)",
        vendor_id: 0x046d,
        product_id: 0xc33e,
        interface: Some(2),
        device_indices: &[DIRECT_INDEX],
        num_gkeys: 5,
        num_mkeys: 3,
    },
    // The paired keyboard's own hidraw node (driver logitech-hidpp-device),
    // not the receiver's 046d:c547. The slot is probed because it depends on
    // pairing order; the reporter's was 1.
    KeyboardDef {
        name: "Logitech G915 (Lightspeed receiver)",
        vendor_id: 0x046d,
        product_id: 0x407c,
        interface: None,
        device_indices: &[1, 2, 3, 4, 5, 6],
        num_gkeys: 5,
        num_mkeys: 3,
    },
];

/// Parse a 20-byte HID report into an Event
///
/// Report format, with the feature index at byte 2 taken from `hidpp`
/// (the values shown are a G815's):
/// - G-keys: [0x11, 0xff, 0x0a, 0x00, bitmask, ...]
/// - M-keys: [0x11, 0xff, 0x0b, 0x00, bitmask, ...]
/// - MR key: [0x11, 0xff, 0x0c, 0x00, bitmask, ...]
pub fn parse_report(data: &[u8], hidpp: &Hidpp) -> Option<Event> {
    if data.len() < 5 {
        return None;
    }

    // Check for Logitech vendor prefix and our own device index
    if data[0] != 0x11 || data[1] != hidpp.device {
        return None;
    }

    // Feature indices not yet looked up (or absent) are None, which never equals Some(data[2])
    match Some(data[2]) {
        // G-keys
        i if i == hidpp.gkeys => {
            let mask = data[4];
            match mask {
                0x01 => Some(Event::GKey(1)),
                0x02 => Some(Event::GKey(2)),
                0x04 => Some(Event::GKey(3)),
                0x08 => Some(Event::GKey(4)),
                0x10 => Some(Event::GKey(5)),
                0x00 => Some(Event::GKeyRelease),
                _ => None, // Multiple keys or unknown
            }
        }
        // M-keys (profile select)
        i if i == hidpp.mkeys => {
            let mask = data[4];
            match mask {
                0x01 => Some(Event::MKey(1)),
                0x02 => Some(Event::MKey(2)),
                0x04 => Some(Event::MKey(3)),
                0x00 => Some(Event::MKeyRelease),
                _ => None,
            }
        }
        // Wireless keyboard (re)connected. Event 0 carries [status, request, reason];
        // request 1 means the keyboard wants its settings sent again.
        i if i == hidpp.wireless => {
            if data[3] >> 4 == 0 && data.get(5) == Some(&1) {
                Some(Event::Reconnected)
            } else {
                None
            }
        }
        // MR key (record)
        i if i == hidpp.mr => {
            let mask = data[4];
            match mask {
                0x01 => Some(Event::MRKey),
                0x00 => Some(Event::MRKeyRelease),
                _ => None,
            }
        }
        _ => None,
    }
}

/// LED control command for setting active profile indicator
/// Returns a 20-byte HID report (from g810-led project)
/// Command: [0x11, 0xff, <MKEYS index>, 0x1c, mask]
/// where mask is 0x01=M1, 0x02=M2, 0x04=M3
pub fn led_command(profile: u8, mkeys_idx: u8) -> [u8; 20] {
    let mut cmd = [0u8; 20];
    cmd[0] = 0x11;
    cmd[1] = 0xff;
    cmd[2] = mkeys_idx; // MN key command
    cmd[3] = 0x1c; // LED set subcommand (was incorrectly 0x1a)
    cmd[4] = 1 << (profile.saturating_sub(1)); // Bitmask for M1/M2/M3
    cmd
}

/// MR (Memory Record) key LED control command
/// Returns a 20-byte HID report
/// Command: [0x11, 0xff, <MR index>, 0x0c, value]
/// where value is 0x00=off, 0x01=on
pub fn mr_led_command(on: bool, mr_idx: u8) -> [u8; 20] {
    let mut cmd = [0u8; 20];
    cmd[0] = 0x11;
    cmd[1] = 0xff;
    cmd[2] = mr_idx;
    cmd[3] = 0x0c;
    cmd[4] = if on { 0x01 } else { 0x00 };
    cmd
}

/// G-key LED color command
/// Sets the RGB color for a single G-key (1-5)
/// Command: [0x11, 0xff, 0x10, 0x6c, r, g, b, key_addr, 0xff, ...]
/// G-key addresses: G1=0xb4, G2=0xb5, G3=0xb6, G4=0xb7, G5=0xb8
pub fn gkey_led_command(gkey: u8, r: u8, g: u8, b: u8, per_key: u8) -> [u8; 20] {
    let mut cmd = [0u8; 20];
    cmd[0] = 0x11;
    cmd[1] = 0xff;
    cmd[2] = per_key;
    cmd[3] = 0x6c;
    cmd[4] = r;
    cmd[5] = g;
    cmd[6] = b;
    // G-key address = gkey + 0xb3 (so G1=0xb4, G2=0xb5, etc.)
    cmd[7] = gkey.saturating_add(0xb3);
    cmd[8] = 0xff; // Terminator
    cmd
}

/// Set all G-keys (1-5) to the same color in a single command
/// Command: [0x11, 0xff, 0x10, 0x6c, r, g, b, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xff, ...]
pub fn all_gkeys_led_command(r: u8, g: u8, b: u8, per_key: u8) -> [u8; 20] {
    let mut cmd = [0u8; 20];
    cmd[0] = 0x11;
    cmd[1] = 0xff;
    cmd[2] = per_key;
    cmd[3] = 0x6c;
    cmd[4] = r;
    cmd[5] = g;
    cmd[6] = b;
    // All 5 G-key addresses
    cmd[7] = 0xb4;  // G1
    cmd[8] = 0xb5;  // G2
    cmd[9] = 0xb6;  // G3
    cmd[10] = 0xb7; // G4
    cmd[11] = 0xb8; // G5
    cmd[12] = 0xff; // Terminator
    cmd
}

/// Commit LED changes
/// Must be sent after setting key colors for changes to take effect
/// Command: [0x11, 0xff, 0x10, 0x7f, ...]
pub fn led_commit_command(per_key: u8) -> [u8; 20] {
    let mut cmd = [0u8; 20];
    cmd[0] = 0x11;
    cmd[1] = 0xff;
    cmd[2] = per_key;
    cmd[3] = 0x7f;
    cmd
}

/// G815 direct mode initialization sequence
/// Must be called before setting per-key colors for full keyboard control
/// Based on OpenRGB's InitializeDirect() method
pub fn direct_mode_init_commands(rgb: &RgbIdx) -> Vec<[u8; 20]> {
    let cmd = |idx: u8, function: u8| {
        let mut c = [0u8; 20];
        c[0] = 0x11;
        c[1] = 0xff;
        c[2] = idx;
        c[3] = function;
        c
    };
    let mut cmds = Vec::new();
    if let Some(disable_keys) = rgb.disable_keys {
        cmds.push(cmd(disable_keys, 0x3e));
        cmds.push(cmd(disable_keys, 0x1e));
    }
    let mut cmd3 = cmd(rgb.effects, 0x1e);
    cmd3[0x10] = 0x01;
    let mut cmd4 = cmd(rgb.effects, 0x1e);
    cmd4[4] = 0x01;
    cmds.push(cmd3);
    cmds.push(cmd4);
    cmds
}

/// All G815 key addresses for per-key LED control
/// Addresses need offset transformation per g810-led:
/// - Standard keys: HID code - 0x03
/// - Modifiers: HID code - 0x78
/// - G-keys: HID code + 0xB3
/// - Logo: HID code + 0xD1
const G815_ALL_KEYS: &[u8] = &[
    // Letters A-Z: HID 0x04-0x1D, offset -0x03 = 0x01-0x1A
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
    0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16,
    0x17, 0x18, 0x19, 0x1A,
    // Numbers 1-0: HID 0x1E-0x27, offset -0x03 = 0x1B-0x24
    0x1B, 0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24,
    // Enter through symbols: HID 0x28-0x38, offset -0x03 = 0x25-0x35
    0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C,
    0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
    // Caps + F1-F12: HID 0x39-0x45, offset -0x03 = 0x36-0x42
    0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42,
    // Print/Scroll/Pause + Navigation + Arrows: HID 0x46-0x52, offset -0x03 = 0x43-0x4F
    0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F,
    // Numpad: HID 0x53-0x63, offset -0x03 = 0x50-0x60
    0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C,
    0x5D, 0x5E, 0x5F, 0x60,
    // ISO + Menu: HID 0x64-0x65, offset -0x03 = 0x61-0x62
    0x61, 0x62,
    // Modifiers left + right: HID 0xE0-0xE7, offset -0x78 = 0x68-0x6F
    0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F,
    // Media keys: raw HID addresses (no offset, like G-keys)
    0x9B, 0x9C, 0x9D, 0x9E,
    // Lighting indicator: raw HID address
    0x99,
    // Logo: HID 0x01 + 0xD1 = 0xD2
    0xD2,
    // G-keys: raw HID addresses 0xB4-0xB8
    0xB4, 0xB5, 0xB6, 0xB7, 0xB8,
];

/// Generate HID commands to set the entire keyboard to one color
/// Uses per-key format (0x1F frame type) for maximum compatibility
/// Returns a Vec of 20-byte commands that should be sent followed by led_commit_command()
pub fn full_keyboard_color_commands(r: u8, g: u8, b: u8, per_key: u8) -> Vec<[u8; 20]> {
    G815_ALL_KEYS
        .iter()
        .map(|&key| {
            let mut cmd = [0u8; 20];
            cmd[0] = 0x11;
            cmd[1] = 0xff;
            cmd[2] = per_key;
            cmd[3] = 0x1f; // Single-key frame type (LOGITECH_G815_ZONE_FRAME_TYPE_LITTLE)
            cmd[4] = key;
            cmd[5] = r;
            cmd[6] = g;
            cmd[7] = b;
            cmd
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_gkeys() {
        let f = Hidpp::G815;
        let g1 = [0x11, 0xff, 0x0a, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&g1, &f), Some(Event::GKey(1)));

        let g5 = [0x11, 0xff, 0x0a, 0x00, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&g5, &f), Some(Event::GKey(5)));

        let release = [0x11, 0xff, 0x0a, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&release, &f), Some(Event::GKeyRelease));
    }

    #[test]
    fn test_parse_mkeys() {
        let f = Hidpp::G815;
        let m1 = [0x11, 0xff, 0x0b, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&m1, &f), Some(Event::MKey(1)));

        let m3 = [0x11, 0xff, 0x0b, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&m3, &f), Some(Event::MKey(3)));
    }

    #[test]
    fn test_parse_mr() {
        let f = Hidpp::G815;
        let mr = [0x11, 0xff, 0x0c, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&mr, &f), Some(Event::MRKey));
    }

    #[test]
    fn parsing_follows_the_keyboards_own_indices() {
        // A G915 behind a receiver reported 0x11/0x12/0x13 (issue #1)
        let f = Hidpp { gkeys: Some(0x11), mkeys: Some(0x12), mr: Some(0x13), ..Hidpp::default() };
        let report = |idx: u8, mask: u8| {
            let mut r = [0u8; 20];
            r[..5].copy_from_slice(&[0x11, 0xff, idx, 0x00, mask]);
            r
        };
        assert_eq!(parse_report(&report(0x11, 0x01), &f), Some(Event::GKey(1)));
        assert_eq!(parse_report(&report(0x12, 0x02), &f), Some(Event::MKey(2)));
        assert_eq!(parse_report(&report(0x13, 0x01), &f), Some(Event::MRKey));
        // The G815 indices mean nothing on this keyboard
        assert_eq!(parse_report(&report(0x0a, 0x01), &f), None);
    }

    #[test]
    fn reports_for_another_device_index_are_ignored() {
        let f = Hidpp { device: 0x01, ..Hidpp::G815 };
        let mut r = [0x11, 0x01, 0x0a, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_report(&r, &f), Some(Event::GKey(1)));
        r[1] = 0xff;
        assert_eq!(parse_report(&r, &f), None);
    }

    #[test]
    fn nothing_matches_before_the_indices_are_known() {
        // Index 0 is the HID++ root feature; replies to our own lookups use it
        let f = Hidpp::default();
        for idx in [0x00, 0x0a, 0x0b, 0x0c] {
            let r = [0x11, 0xff, idx, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            assert_eq!(parse_report(&r, &f), None);
        }
    }

    #[test]
    fn led_commands_use_the_given_index() {
        assert_eq!(led_command(2, 0x12)[2], 0x12);
        assert_eq!(mr_led_command(true, 0x13)[2], 0x13);
    }

    #[test]
    fn colour_commands_use_the_given_indices() {
        assert_eq!(all_gkeys_led_command(1, 2, 3, 0x17)[2], 0x17);
        assert_eq!(gkey_led_command(2, 1, 2, 3, 0x17)[2], 0x17);
        assert_eq!(led_commit_command(0x17)[2], 0x17);
        assert!(full_keyboard_color_commands(1, 2, 3, 0x17).iter().all(|c| c[2] == 0x17));

        let init = direct_mode_init_commands(&RgbIdx { disable_keys: Some(0x0f), effects: 0x16, per_key: 0x17 });
        let idx: Vec<u8> = init.iter().map(|c| c[2]).collect();
        assert_eq!(idx, [0x0f, 0x0f, 0x16, 0x16]);
        // Without DISABLE_KEYS_BY_USAGE only the effect commands remain
        let init = direct_mode_init_commands(&RgbIdx { disable_keys: None, effects: 0x16, per_key: 0x17 });
        assert_eq!(init.len(), 2);
    }

    #[test]
    fn g815_colour_commands_are_unchanged() {
        // The indices a G815 gets from the lookup must reproduce what was hardcoded before
        let rgb = Hidpp::G815.rgb.unwrap();
        let idx: Vec<u8> = direct_mode_init_commands(&rgb).iter().map(|c| c[2]).collect();
        assert_eq!(idx, [0x08, 0x08, 0x0f, 0x0f]);
        assert_eq!(led_commit_command(rgb.per_key)[2], 0x10);
        assert_eq!(all_gkeys_led_command(1, 2, 3, rgb.per_key)[..4], [0x11, 0xff, 0x10, 0x6c]);
    }

    #[test]
    fn a_wireless_keyboard_asking_for_setup_is_a_reconnect() {
        let f = Hidpp { wireless: Some(0x1a), ..Hidpp::G815 };
        // [status: reconnection, request: reconfigure, reason: power switch]
        let mut r = [0u8; 20];
        r[..8].copy_from_slice(&[0x11, 0xff, 0x1a, 0x00, 0x01, 0x01, 0x01, 0x00]);
        assert_eq!(parse_report(&r, &f), Some(Event::Reconnected));
        // No reconfigure request
        r[5] = 0x00;
        assert_eq!(parse_report(&r, &f), None);
        // A wired keyboard has no such feature, so its index 0x1a means nothing
        r[5] = 0x01;
        assert_eq!(parse_report(&r, &Hidpp::G815), None);
    }
}
