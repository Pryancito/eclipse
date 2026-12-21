//! The path from a keycode to a character, and the three gates in front of
//! it: the VT-switch chord, the raw keyboard an X server holds, and the
//! graphics mode a compositor leaves the console in.
//!
//! Nothing here fails loudly either. A gate that answers the wrong way is a
//! console that types into the compositor's shell, a cursor key that comes
//! out as the wrong letter, or a keyboard that goes dead on one VT -- and
//! the machine is running perfectly well behind all three.
//!
//! The modifier latches, the active VT's keyboard mode and
//! `VT_SWITCH_PENDING` are one per process, so every test takes
//! [`vt_test_lock`].
//!
//! Without the `graphic` feature `active_vt()` is 0 and `num_vts()` is 1, so
//! the only chord that reaches the switch at all is Ctrl+Alt+F1 -- which is
//! what makes the pending switch the thing to assert on: the chord either
//! reaches `request_vt_switch` or it does not.

use super::vt_test_sync::vt_test_lock;
use super::*;
use zcore_drivers::input::input_event_codes::key::*;

/// The VT a keystroke actually lands on here: `active_vt()` is 0 without a
/// graphic console.
const VT: usize = 0;

fn key(code: u16, value: i32) -> InputEvent {
    InputEvent {
        event_type: InputEventType::Key,
        code,
        value,
    }
}

/// Every latch this file touches, back to rest, plus an empty queue on
/// [`VT`] and a cooked keyboard.
fn quiet() {
    for latch in [
        &CTRL_DOWN,
        &SHIFT_DOWN,
        &ALTGR_DOWN,
        &LEFT_ALT_DOWN,
        &CAPSLOCK_ON,
        &APP_CURSOR_KEYS,
    ] {
        latch.store(false, Ordering::SeqCst);
    }
    TTY_STATES[VT].kbd_mode.store(K_XLATE, Ordering::Relaxed);
    kernel_hal::console::set_kd_mode_vt(VT, kernel_hal::console::KD_TEXT);
    // Raw (`-icanon`), so one key is one readable byte: a cooked line would
    // sit in `canon_buf` until its newline, and what a keystroke becomes is
    // the question here, not when a line is committed.
    *tty_termios(VT).lock() = {
        let mut t = Termios::default_tty();
        t.c_lflag &= !ICANON;
        t
    };
    let sin = vt_stdin(VT);
    sin.buf.lock().clear();
    sin.canon_buf.lock().clear();
    sin.eof_pending.store(false, Ordering::Release);
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
}

/// Everything that reached [`VT`]'s queue, leaving it empty.
fn typed() -> Vec<u8> {
    let sin = vt_stdin(VT);
    let mut buf = sin.buf.lock();
    buf.drain(..).collect()
}

fn pending() -> i32 {
    VT_SWITCH_PENDING.load(Ordering::Relaxed)
}

// ---- the chord in front of everything else -----------------------------

/// Ctrl alone is not the chord: it still types.
///
/// Ctrl+F1 on a text console is a key combination like any other, and the
/// switch has to let it through -- the chord is Ctrl AND Alt. Reading only
/// the Ctrl latch makes every Ctrl+Fn a VT switch, so a program that binds
/// them never sees one.
#[test]
fn ctrl_without_alt_is_not_a_vt_switch() {
    let _alone = vt_test_lock();
    quiet();
    // A release pending stands in for "the switch was reached": an F1 that
    // got there clears it, because F1 is the VT already on screen.
    VT_SWITCH_PENDING.store(5, Ordering::Relaxed);
    CTRL_DOWN.store(true, Ordering::SeqCst);
    console_key(&key(KEY_F1, 1));
    assert_eq!(pending(), 5, "Ctrl+F1 alone was taken for a VT switch");
    quiet();
}

/// The chord IS Ctrl+Alt+Fn, and it reaches the switch.
///
/// The other half of the test above: with both latches down the same key
/// goes to `request_vt_switch`, which -- asked for the VT already on screen
/// -- drops any release it was waiting for.
#[test]
fn ctrl_and_alt_together_reach_the_vt_switch() {
    let _alone = vt_test_lock();
    quiet();
    VT_SWITCH_PENDING.store(5, Ordering::Relaxed);
    CTRL_DOWN.store(true, Ordering::SeqCst);
    LEFT_ALT_DOWN.store(true, Ordering::SeqCst);
    console_key(&key(KEY_F1, 1));
    assert_eq!(pending(), -1, "the chord did not reach the switch");
    assert!(typed().is_empty(), "the chord was typed as well");
    quiet();
}

/// A chord naming a VT this machine does not have is dropped, not switched
/// to.
///
/// `num_vts()` is what exists, and it is not `NUM_VTS`: the graphic console
/// may not be up yet, or may never be. A switch to a VT that is not there
/// lands the display on nothing.
#[test]
fn a_chord_for_a_vt_that_is_not_there_is_dropped() {
    let _alone = vt_test_lock();
    quiet();
    assert_eq!(
        kernel_hal::console::num_vts(),
        1,
        "this build has one VT, which is what makes F2 out of range"
    );
    VT_SWITCH_PENDING.store(5, Ordering::Relaxed);
    CTRL_DOWN.store(true, Ordering::SeqCst);
    LEFT_ALT_DOWN.store(true, Ordering::SeqCst);
    console_key(&key(KEY_F2, 1));
    assert_eq!(
        pending(),
        5,
        "a switch to a VT that does not exist was made"
    );
    quiet();
}

// ---- the raw keyboard an X server holds --------------------------------

/// `K_UNICODE` is a cooked keyboard too.
///
/// `kbd_mode` has five values and two of them translate. Reading only
/// `K_XLATE` leaves a console whose keyboard was put in Unicode mode -- which
/// is what a modern `loadkeys`/`kbd_mode -u` does -- with a keyboard that
/// types nothing at all.
#[test]
fn a_unicode_keyboard_still_types() {
    let _alone = vt_test_lock();
    quiet();
    TTY_STATES[VT].kbd_mode.store(K_UNICODE, Ordering::Relaxed);
    assert!(tty_kbd_cooked(VT), "K_UNICODE is a translating mode");
    console_key(&key(KEY_A, 1));
    assert_eq!(typed(), b"a", "a Unicode keyboard stopped typing");

    for raw in [K_RAW, K_MEDIUMRAW, K_OFF] {
        TTY_STATES[VT].kbd_mode.store(raw, Ordering::Relaxed);
        assert!(!tty_kbd_cooked(VT), "{:#x} does not translate", raw);
    }
    quiet();
}

/// The medium-raw VT is the ACTIVE one, and only while it is active.
///
/// The fallback this replaced -- "the first VT in medium-raw" -- swallowed
/// every keystroke into X's tty after the user had switched away with
/// Ctrl+Alt+Fn, so the text console could never be typed into again.
#[test]
fn the_medium_raw_vt_is_the_active_one() {
    let _alone = vt_test_lock();
    quiet();
    assert_eq!(medium_raw_vt(), None, "a cooked console is not medium-raw");
    TTY_STATES[VT]
        .kbd_mode
        .store(K_MEDIUMRAW, Ordering::Relaxed);
    assert_eq!(medium_raw_vt(), Some(VT));
    // Any other mode, X included, is not medium-raw.
    for other in [K_RAW, K_XLATE, K_UNICODE, K_OFF] {
        TTY_STATES[VT].kbd_mode.store(other, Ordering::Relaxed);
        assert_eq!(medium_raw_vt(), None, "{:#x} is not medium-raw", other);
    }
    quiet();
}

/// Medium-raw is one byte per event, the keycode, with bit 7 set on RELEASE.
///
/// kdrive reads it a byte at a time and tells a press from a release by that
/// bit alone, so setting it on the press instead leaves every key stuck
/// down. An autorepeat (value 2) is not an event here: kdrive makes its own
/// repeat, and a second press it never saw a release for is a stuck key too.
#[test]
fn medium_raw_sends_the_keycode_with_bit_seven_for_a_release() {
    let _alone = vt_test_lock();
    quiet();
    TTY_STATES[VT]
        .kbd_mode
        .store(K_MEDIUMRAW, Ordering::Relaxed);
    console_key(&key(KEY_A, 1));
    assert_eq!(typed(), [KEY_A as u8], "a press is the bare keycode");
    console_key(&key(KEY_A, 0));
    assert_eq!(
        typed(),
        [KEY_A as u8 | 0x80],
        "a release is the keycode with bit 7"
    );
    console_key(&key(KEY_A, 2));
    assert!(
        typed().is_empty(),
        "an autorepeat is not an event in raw mode"
    );
    quiet();
}

// ---- the compositor's graphics mode ------------------------------------

/// A console in `KD_GRAPHICS` does not cook, whatever its keyboard mode is.
///
/// labwc reads the keyboard through evdev and never changes the tty's
/// keyboard mode, so the mode says "cooked" for as long as the desktop is
/// up. Without this gate the kernel cooks every keystroke into the login
/// shell that shares the VT with the compositor, and a `vkcube` typed into a
/// terminal runs TWICE -- once from the compositor, once from the shell.
#[test]
fn a_console_in_graphics_mode_does_not_cook_a_key() {
    let _alone = vt_test_lock();
    quiet();
    kernel_hal::console::set_kd_mode_vt(VT, kernel_hal::console::KD_GRAPHICS);
    assert!(tty_kbd_cooked(VT), "the keyboard mode still says cooked");
    console_key(&key(KEY_A, 1));
    assert!(
        typed().is_empty(),
        "a key was cooked into the shell behind the compositor"
    );
    kernel_hal::console::set_kd_mode_vt(VT, kernel_hal::console::KD_TEXT);
    console_key(&key(KEY_A, 1));
    assert_eq!(typed(), b"a", "and a text console still types");
    quiet();
}

// ---- which events are typed at all -------------------------------------

/// An autorepeat types, and a release does not.
///
/// A key held down is a key typing: value 2 is the keyboard's own repeat and
/// it has to reach the terminal, or holding a key types one character. A
/// release is not a keystroke at all.
#[test]
fn a_held_key_repeats_and_a_release_types_nothing() {
    let _alone = vt_test_lock();
    quiet();
    console_key(&key(KEY_A, 1));
    console_key(&key(KEY_A, 2));
    console_key(&key(KEY_A, 2));
    assert_eq!(typed(), b"aaa", "a held key stopped repeating");
    console_key(&key(KEY_A, 0));
    assert!(typed().is_empty(), "a release typed a character");
    quiet();
}

/// CapsLock toggles on the PRESS, once.
///
/// Toggling on anything that is not a release -- press and autorepeat alike
/// -- turns the lock on and straight off again while the key is held, and a
/// key held past the repeat delay is a lock that lands wherever the repeats
/// stopped.
#[test]
fn caps_lock_toggles_once_per_press() {
    let _alone = vt_test_lock();
    quiet();
    console_key(&key(KEY_CAPSLOCK, 1));
    assert!(CAPSLOCK_ON.load(Ordering::SeqCst), "the press turns it on");
    console_key(&key(KEY_CAPSLOCK, 0));
    assert!(
        CAPSLOCK_ON.load(Ordering::SeqCst),
        "the release turned it back off"
    );
    console_key(&key(KEY_CAPSLOCK, 2));
    assert!(
        CAPSLOCK_ON.load(Ordering::SeqCst),
        "an autorepeat turned it back off"
    );
    console_key(&key(KEY_CAPSLOCK, 1));
    assert!(
        !CAPSLOCK_ON.load(Ordering::SeqCst),
        "the next press turns it off"
    );
    quiet();
}

// ---- the cursor keys ---------------------------------------------------

/// The cursor keys carry `ESC O x` in application mode and `ESC [ x` in
/// normal mode, and that way round.
///
/// `smkx`/`rmkx` is ncurses asking for the first; the shell's line editor
/// expects the second. The two swapped is every arrow key in a `nano` (or in
/// `bash`) arriving as a character nobody is listening for.
#[test]
fn the_cursor_keys_change_prefix_with_the_application_mode() {
    let _alone = vt_test_lock();
    quiet();
    console_key(&key(KEY_UP, 1));
    assert_eq!(typed(), b"\x1b[A", "normal mode is CSI");
    APP_CURSOR_KEYS.store(true, Ordering::SeqCst);
    console_key(&key(KEY_UP, 1));
    assert_eq!(typed(), b"\x1bOA", "application mode is SS3");
    quiet();
}

/// Each cursor key its own final letter, and `Home` and `End` are not the
/// same key.
///
/// They are the letters `terminfo` names in `kcuu1`/`kcud1`/`kcuf1`/`kcub1`,
/// `khome` and `kend`. Two of them sharing a letter is two keys a program
/// cannot tell apart.
#[test]
fn every_cursor_key_has_its_own_final_letter() {
    let plain = KeyMods {
        shift: false,
        altgr: false,
        caps: false,
        ctrl: false,
    };
    let letter = |code| match translate_key(code, plain) {
        Some(KeySym::Cursor(b)) => b,
        _ => panic!("{} is not a cursor key", code),
    };
    assert_eq!(letter(KEY_UP), b'A');
    assert_eq!(letter(KEY_DOWN), b'B');
    assert_eq!(letter(KEY_RIGHT), b'C');
    assert_eq!(letter(KEY_LEFT), b'D');
    assert_eq!(letter(KEY_HOME), b'H');
    assert_eq!(letter(KEY_END), b'F');
    let all = [
        letter(KEY_UP),
        letter(KEY_DOWN),
        letter(KEY_RIGHT),
        letter(KEY_LEFT),
        letter(KEY_HOME),
        letter(KEY_END),
    ];
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(a, b, "two cursor keys share a letter");
        }
    }
}

/// The fixed-string keys carry the sequence `terminfo` names for each.
///
/// `PageUp` and `PageDown` differ by one digit, so swapping them is a
/// pager that scrolls the wrong way and nothing that looks broken.
#[test]
fn the_navigation_keys_carry_their_own_sequences() {
    let plain = KeyMods {
        shift: false,
        altgr: false,
        caps: false,
        ctrl: false,
    };
    let seq = |code| match translate_key(code, plain) {
        Some(KeySym::Func(s)) => s,
        _ => panic!("{} has no fixed string", code),
    };
    assert_eq!(seq(KEY_PAGEUP), b"\x1b[5~");
    assert_eq!(seq(KEY_PAGEDOWN), b"\x1b[6~");
    assert_eq!(seq(KEY_INSERT), b"\x1b[2~");
    assert_eq!(seq(KEY_DELETE), b"\x1b[3~");
    assert_eq!(seq(KEY_ESC), b"\x1b");
}

// ---- the control column ------------------------------------------------

/// Ctrl+letter is the UPPER-case letter's bottom five bits.
///
/// `& 0x1f` of the lower case gives the same answer for every letter, which
/// is why nothing caught it: `'c' & 0x1f` and `'C' & 0x1f` are both 3. They
/// part company at the characters that are not letters, and on a terminal
/// what breaks is nothing -- until a layout puts a letter outside ASCII
/// where `to_ascii_lowercase` moves it and `to_ascii_uppercase` does not.
/// The rule Linux's keymap states is the upper-case column.
#[test]
fn ctrl_and_a_letter_is_the_upper_case_letters_low_five_bits() {
    let ctrl = KeyMods {
        shift: false,
        altgr: false,
        caps: false,
        ctrl: true,
    };
    let ch = |code| match translate_key(code, ctrl) {
        Some(KeySym::Char(c)) => c,
        other => panic!("{} gave {:?}", code, other.is_some()),
    };
    assert_eq!(ch(KEY_C), '\u{3}', "Ctrl+C is the interrupt character");
    assert_eq!(ch(KEY_D), '\u{4}');
    assert_eq!(ch(KEY_A), '\u{1}');
    assert_eq!(ch(KEY_Z), '\u{1a}');
    // The same letter with CapsLock on: still the control character, not a
    // different one.
    let ctrl_caps = KeyMods { caps: true, ..ctrl };
    assert_eq!(
        match translate_key(KEY_C, ctrl_caps) {
            Some(KeySym::Char(c)) => c,
            _ => panic!("no char"),
        },
        '\u{3}'
    );
}

/// `Ctrl+?` is DEL, which is the one of the seven that is not an escape
/// code.
///
/// `@ [ \ ] ^ _` run 0x00..0x1f in order and `?` breaks the pattern: it is
/// 0x7f, the one Linux's keymap spells `Delete`. Answering 0x1f for it hands
/// back `Ctrl+_` instead -- two keys arriving as one.
#[test]
fn ctrl_and_question_mark_is_delete_and_not_unit_separator() {
    // On this layout `?` is Shift and the key left of Enter's row, and `_`
    // is Shift and the slash key -- so both ends of the pair are reachable.
    // `Ctrl+?` is the one of the seven that is not an escape code: 0x7f,
    // which Linux's keymap spells `Delete`. Answering 0x1f hands back
    // `Ctrl+_` instead, so two keys arrive as one.
    let shifted = KeyMods {
        shift: true,
        altgr: false,
        caps: false,
        ctrl: false,
    };
    assert_eq!(
        super::kbd_layout::to_char(KEY_MINUS, shifted),
        Some('?'),
        "arrange: this is the question mark key"
    );
    assert_eq!(
        super::kbd_layout::to_char(KEY_SLASH, shifted),
        Some('_'),
        "arrange: and this is the underscore"
    );
    let ctrl_shifted = KeyMods {
        ctrl: true,
        ..shifted
    };
    let ctrl_of = |code| match translate_key(code, ctrl_shifted) {
        Some(KeySym::Char(c)) => c,
        _ => panic!("{} gave no character", code),
    };
    assert_eq!(
        ctrl_of(KEY_MINUS),
        '\u{7f}',
        "Ctrl+? came out as something other than Delete"
    );
    assert_eq!(ctrl_of(KEY_SLASH), '\u{1f}', "Ctrl+_ is the unit separator");
    assert_ne!(
        ctrl_of(KEY_MINUS),
        ctrl_of(KEY_SLASH),
        "Ctrl+? and Ctrl+_ arrived as the same character"
    );
    // And the space bar is NUL, the other one of the seven that is not a
    // letter's control code.
    let plain_ctrl = KeyMods {
        shift: false,
        altgr: false,
        caps: false,
        ctrl: true,
    };
    assert_eq!(
        match translate_key(KEY_SPACE, plain_ctrl) {
            Some(KeySym::Char(c)) => c,
            _ => panic!("Ctrl+space gave no character"),
        },
        '\u{0}'
    );
}

// ---- TIOCLINUX's modifier word ------------------------------------------

/// `TIOCL_GETSHIFTSTATE` reports Linux's `shift_state` bits: Shift, AltGr,
/// Ctrl, Alt at 0, 1, 2, 3.
///
/// A program polls this instead of opening an evdev device, so a bit in the
/// wrong place is a modifier it reads as another one -- and two of them
/// sharing a bit is AltGr indistinguishable from Ctrl.
#[test]
fn the_shift_state_bits_are_the_ones_linux_reports() {
    let _alone = vt_test_lock();
    quiet();
    let read = || {
        let mut v: u8 = TIOCL_GETSHIFTSTATE;
        assert_eq!(
            tty_ioctl(VT, TIOCLINUX as u32, &mut v as *mut u8 as usize),
            Ok(0)
        );
        v
    };
    assert_eq!(read(), 0, "nothing is down");
    for (latch, bit) in [
        (&SHIFT_DOWN, 1u8 << 0),
        (&ALTGR_DOWN, 1 << 1),
        (&CTRL_DOWN, 1 << 2),
        (&LEFT_ALT_DOWN, 1 << 3),
    ] {
        latch.store(true, Ordering::SeqCst);
        assert_eq!(read(), bit, "one modifier, one bit");
        latch.store(false, Ordering::SeqCst);
    }
    // All four at once: the four bits and nothing else.
    for latch in [&SHIFT_DOWN, &ALTGR_DOWN, &CTRL_DOWN, &LEFT_ALT_DOWN] {
        latch.store(true, Ordering::SeqCst);
    }
    assert_eq!(read(), 0b1111);
    quiet();
}
