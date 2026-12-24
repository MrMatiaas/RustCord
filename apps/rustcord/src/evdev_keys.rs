//! Linux: the keys and mouse buttons held right now, in any app, read from the
//! kernel's input devices (`/dev/input/event*`) as Windows' GetAsyncKeyState
//! reads them: only their state is asked for (EVIOCGKEY), nothing is grabbed,
//! so every app still gets them. Under Wayland no app is told about keys typed
//! elsewhere, so this is the only way Push to Talk and the toggle keybinds can
//! work everywhere; it needs permission to open the devices (the `input`
//! group). Devices are opened only while a shortcut is set or being recorded.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A bit per kernel key code (`KEY_MAX` is 0x2ff).
type KeyBits = [u8; 96];

/// How often new keyboards and mice are looked for.
const SCAN_EVERY: Duration = Duration::from_secs(3);
/// How long one look at the devices serves (Push to Talk looks every 8 ms;
/// looking for "any key" asks about hundreds of keys at once).
const FRESH: Duration = Duration::from_millis(4);

struct Devices {
    open: Vec<(PathBuf, File)>,
    scanned: Option<Instant>,
    read: Option<Instant>,
    /// Keys down at the last look, as bits by Windows virtual-key code.
    down: [u64; 4],
}

static DEVICES: Mutex<Devices> = Mutex::new(Devices { open: Vec::new(), scanned: None, read: None, down: [0; 4] });

fn devices() -> MutexGuard<'static, Devices> {
    DEVICES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the key or button with this Windows virtual-key code is down.
pub fn pressed(vk: u32) -> bool {
    if vk == 0 || vk > 255 {
        return false;
    }
    let mut d = devices();
    if d.read.is_none_or(|at| at.elapsed() >= FRESH) {
        d.look();
    }
    has(&d.down, vk)
}

/// Whether any keyboard or mouse could be opened.
pub fn readable() -> bool {
    let mut d = devices();
    d.scan();
    !d.open.is_empty()
}

/// Close the devices: nothing is watched any more.
pub fn release() {
    let mut d = devices();
    let open = std::mem::take(&mut d.open);
    (d.scanned, d.read, d.down) = (None, None, [0; 4]);
    drop(d);
    // (The kernel takes tens of milliseconds to close each one: not here,
    // where the window's thread may be.)
    if !open.is_empty() {
        std::thread::spawn(move || drop(open));
    }
}

impl Devices {
    fn scan(&mut self) {
        if self.scanned.is_some_and(|at| at.elapsed() < SCAN_EVERY) {
            return;
        }
        self.scanned = Some(Instant::now());
        let Ok(entries) = std::fs::read_dir("/dev/input") else { return };
        for path in entries.flatten().map(|e| e.path()) {
            let event = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("event"));
            if !event || self.open.iter().any(|(p, _)| *p == path) || !has_our_keys(&path) {
                continue;
            }
            // (One just plugged in may not have its permissions yet: the next
            // scan tries it again.)
            if let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) {
                self.open.push((path, file));
            }
        }
    }

    fn look(&mut self) {
        self.scan();
        self.read = Some(Instant::now());
        let mut down = [0; 4];
        // (A device that went away fails from then on: drop it.)
        self.open.retain(|(_, file)| match bits(file, 0x18) {
            Some(keys) => {
                down.iter_mut().zip(translate(&keys)).for_each(|(all, one)| *all |= one);
                true
            }
            None => false,
        });
        self.down = down;
    }
}

/// Whether this `/dev/input/event*` has any key or button a shortcut can be
/// (sound jacks, lid switches and power buttons don't). Asked of sysfs, so the
/// others are never opened: closing one is slow, and there are dozens.
fn has_our_keys(device: &std::path::Path) -> bool {
    let Some(name) = device.file_name() else { return false };
    let able = PathBuf::from("/sys/class/input").join(name).join("device/capabilities/key");
    std::fs::read_to_string(able).is_ok_and(|words| translate(&sysfs_bits(&words)) != [0; 4])
}

/// sysfs writes a bitmap as hex longs, the highest first.
fn sysfs_bits(words: &str) -> KeyBits {
    let mut out: KeyBits = [0; 96];
    let size = std::mem::size_of::<usize>();
    for (i, word) in words.split_whitespace().rev().enumerate() {
        let word = usize::from_str_radix(word, 16).unwrap_or(0).to_le_bytes();
        for (at, byte) in out.iter_mut().skip(i * size).zip(word) {
            *at = byte;
        }
    }
    out
}

/// An evdev "read a bitmap" request: 0x18 is EVIOCGKEY (keys down now).
fn bits(file: &File, number: u32) -> Option<KeyBits> {
    let mut out: KeyBits = [0; 96];
    // _IOR('E', number, KeyBits)
    let request = (2u32 << 30) | ((out.len() as u32) << 16) | (u32::from(b'E') << 8) | number;
    // SAFETY: the request's size field is the buffer's length, and the
    // descriptor is open for the call.
    let got = unsafe { libc::ioctl(file.as_raw_fd(), request as _, out.as_mut_ptr()) };
    (got >= 0).then_some(out)
}

fn has(set: &[u64; 4], vk: u32) -> bool {
    set[(vk as usize / 64) & 3] & (1 << (vk % 64)) != 0
}

/// Kernel key codes down, as bits by Windows virtual-key code, with the
/// either-side Shift, Ctrl and Alt codes as Windows sets them.
fn translate(keys: &KeyBits) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut set = |vk: u32| out[vk as usize / 64] |= 1 << (vk % 64);
    for (byte, _) in keys.iter().enumerate().filter(|(_, bits)| **bits != 0) {
        for bit in 0..8 {
            let code = (byte * 8 + bit) as u16;
            let Some(vk) = (keys[byte] & (1 << bit) != 0).then(|| virtual_key(code)).flatten() else { continue };
            set(vk);
            match vk {
                0xa0 | 0xa1 => set(0x10),
                0xa2 | 0xa3 => set(0x11),
                0xa4 | 0xa5 => set(0x12),
                _ => {}
            }
        }
    }
    out
}

/// A kernel key code (`linux/input-event-codes.h`) as the Windows virtual key
/// shortcuts are saved as: by where the key is, as on a US keyboard.
fn virtual_key(code: u16) -> Option<u32> {
    let row = |first: u16, keys: &[u8]| u32::from(keys[usize::from(code - first)]);
    Some(match code {
        1 => 0x1b,
        2..=11 => row(2, b"1234567890"),
        12 => 0xbd,
        13 => 0xbb,
        14 => 0x08,
        15 => 0x09,
        16..=25 => row(16, b"QWERTYUIOP"),
        26 => 0xdb,
        27 => 0xdd,
        28 | 96 => 0x0d,
        29 => 0xa2,
        30..=38 => row(30, b"ASDFGHJKL"),
        39 => 0xba,
        40 => 0xde,
        41 => 0xc0,
        42 => 0xa0,
        43 => 0xdc,
        44..=50 => row(44, b"ZXCVBNM"),
        51 => 0xbc,
        52 => 0xbe,
        53 => 0xbf,
        54 => 0xa1,
        55 => 0x6a,
        56 => 0xa4,
        57 => 0x20,
        58 => 0x14,
        59..=68 => 0x70 + u32::from(code - 59),
        69 => 0x90,
        70 => 0x91,
        71..=73 => 0x67 + u32::from(code - 71),
        74 => 0x6d,
        75..=77 => 0x64 + u32::from(code - 75),
        78 => 0x6b,
        79..=81 => 0x61 + u32::from(code - 79),
        82 => 0x60,
        83 => 0x6e,
        86 => 0xe2,
        87 => 0x7a,
        88 => 0x7b,
        97 => 0xa3,
        98 => 0x6f,
        99 => 0x2c,
        100 => 0xa5,
        102 => 0x24,
        103 => 0x26,
        104 => 0x21,
        105 => 0x25,
        106 => 0x27,
        107 => 0x23,
        108 => 0x28,
        109 => 0x22,
        110 => 0x2d,
        111 => 0x2e,
        119 => 0x13,
        125 => 0x5b,
        126 => 0x5c,
        127 => 0x5d,
        183..=194 => 0x7c + u32::from(code - 183),
        // Mouse: middle, the two side buttons (and their other names).
        0x112 => 4,
        0x113 | 0x116 => 5,
        0x114 | 0x115 => 6,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down(codes: &[u16]) -> Vec<u32> {
        let mut keys: KeyBits = [0; 96];
        for c in codes {
            keys[usize::from(c / 8)] |= 1 << (c % 8);
        }
        let set = translate(&keys);
        (0..256).filter(|vk| has(&set, *vk)).collect()
    }

    #[test]
    fn sysfs_capabilities_read_as_key_bits() {
        if usize::BITS != 64 {
            return;
        }
        // Key 30 (A) and key 0x113 (Mouse 4).
        let bits = sysfs_bits("80000 0 0 0 40000000\n");
        let set = translate(&bits);
        assert_eq!((0..256).filter(|vk| has(&set, *vk)).collect::<Vec<_>>(), [5, u32::from(b'A')]);
        assert!(translate(&sysfs_bits("0\n")) == [0; 4]);
    }

    /// Push to Talk looks every 8 ms: looking for devices again must not
    /// stall it. `cargo test -p rustcord --release evdev -- --ignored --nocapture`
    #[test]
    #[ignore = "reads this PC's input devices"]
    fn looking_for_devices_again_is_quick() {
        assert!(readable(), "no input device can be opened (input group?)");
        let mut d = devices();
        d.scanned = None;
        let started = Instant::now();
        d.look();
        println!("ok: rescan took {:?} with {} devices open", started.elapsed(), d.open.len());
        assert!(started.elapsed() < Duration::from_millis(20), "{:?}", started.elapsed());
    }

    #[test]
    fn kernel_keys_read_as_windows_keys() {
        let vk = |c: char| u32::from(c);
        // Right Ctrl + M, with the either-side Ctrl as Windows reports it.
        assert_eq!(down(&[50, 97]), [0x11, vk('M'), 0xa3]);
        assert_eq!(down(&[16, 38, 44, 2, 11]), [vk('0'), vk('1'), vk('L'), vk('Q'), vk('Z')]);
        // F1, F10, F11, F13, F24; keypad 0, 5, 9.
        assert_eq!(down(&[59, 68, 87, 183, 194]), [0x70, 0x79, 0x7a, 0x7c, 0x87]);
        assert_eq!(down(&[82, 76, 73]), [0x60, 0x65, 0x69]);
        // Mouse 4 and Mouse 5; the left and right buttons aren't shortcuts.
        assert_eq!(down(&[0x113, 0x114]), [5, 6]);
        assert!(down(&[0x110, 0x111, 0x130]).is_empty());
    }

    fn within(what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "{what}: F24 never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("ok: {what}");
    }

    /// The whole path, with real keys: run alone, while F24 is pressed again
    /// and again (a virtual keyboard will do).
    /// `cargo test -p rustcord --release evdev -- --ignored --nocapture`
    #[test]
    #[ignore = "needs key presses"]
    fn real_key_presses_record_and_fire_shortcuts() {
        use crate::hotkey::{self, Toggle};
        const F24: u32 = 0x87;
        assert!(readable(), "no input device can be opened (input group?)");

        let mut before = hotkey::Before::default();
        within("the Push to Talk recorder", || hotkey::any_pressed(&mut before) == Some(F24));
        let (mut before, mut best) = (hotkey::Before::default(), None);
        within("the toggle recorder", || hotkey::record_step(&mut best, hotkey::toggle_combo_pressed(&mut before)) == Some((F24, 0)));

        hotkey::set_push_to_talk(Some(F24));
        within("Push to Talk held", || hotkey::take_push_to_talk_changes().into_iter().any(|on| on));
        within("Push to Talk let go", || hotkey::take_push_to_talk_changes().into_iter().any(|on| !on));
        hotkey::set_push_to_talk(None);

        hotkey::set_toggle_keys([Some((F24, 0)), None, None, None]);
        within("Toggle Mute", || hotkey::take_toggles().has(Toggle::Mute));
        hotkey::set_toggle_keys([None; 4]);
    }
}
