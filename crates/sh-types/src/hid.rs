//! USB HID Usage Page 0x07 -> Linux evdev keycode translation table
//! (aligned with `gegenbild/stream-host-niri` EIS mapping).

pub fn hid_to_evdev(page: u16, usage: u16) -> Option<u32> {
    if page != 0x07 {
        return None;
    }
    #[rustfmt::skip]
    const KEYS: [u8; 130] = [
          0,   0,   0,   0,  30,  48,  46,  32,  18,  33,  34,  35,  23,  36,  37,  38,
         50,  49,  24,  25,  16,  19,  31,  20,  22,  47,  17,  45,  21,  44,   2,   3,
          4,   5,   6,   7,   8,   9,  10,  11,  28,   1,  14,  15,  57,  12,  13,  26,
         27,  43,  43,  39,  40,  41,  51,  52,  53,  58,  59,  60,  61,  62,  63,  64,
         65,  66,  67,  68,  87,  88,  99,  70, 119, 110, 102, 104, 111, 107, 109, 106,
        105, 108, 103,  69,  98,  55,  74,  78,  96,  79,  80,  81,  75,  76,  77,  71,
         72,  73,  82,  83,  86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190,
        191, 192, 193, 194, 134, 138, 130, 132, 128, 129, 131, 137, 133, 135, 136, 113,
        115, 114,
    ];
    let code = match usage {
        0xe0..=0xe7 => [29, 42, 56, 125, 97, 54, 100, 126][(usage - 0xe0) as usize],
        0x85 => 121,
        _ => *KEYS.get(usize::from(usage))?,
    };
    (code != 0).then_some(u32::from(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_keys_and_modifiers() {
        assert_eq!(hid_to_evdev(0x07, 0x04), Some(30));  // A -> KEY_A
        assert_eq!(hid_to_evdev(0x07, 0x28), Some(28));  // Enter -> KEY_ENTER
        assert_eq!(hid_to_evdev(0x07, 0x29), Some(1));   // Esc -> KEY_ESC
        assert_eq!(hid_to_evdev(0x07, 0xe0), Some(29));  // LCtrl -> KEY_LEFTCTRL
        assert_eq!(hid_to_evdev(0x07, 0xe3), Some(125)); // LMeta -> KEY_LEFTMETA
        assert_eq!(hid_to_evdev(0x01, 0x04), None);      // Non-keyboard page ignored
    }
}
