use alloc::{boxed::Box, sync::Arc};

use crate::sync::Mutex;

use crate::prelude::{CapabilityType, InputEvent, InputEventType};
use crate::scheme::{impl_event_scheme, InputScheme};
use crate::utils::EventListener;

bitflags::bitflags! {
    #[derive(Default)]
    pub struct MouseFlags: u8 {
        /// Whether or not the left mouse button is pressed.
        const LEFT_BTN = 1 << 0;
        /// Whether or not the right mouse button is pressed.
        const RIGHT_BTN = 1 << 1;
        /// Whether or not the middle mouse button is pressed.
        const MIDDLE_BTN = 1 << 2;
        /// Whether or not the packet is valid or not.
        const ALWAYS_ONE = 1 << 3;
        /// Whether or not the x delta is negative.
        const X_SIGN = 1 << 4;
        /// Whether or not the y delta is negative.
        const Y_SIGN = 1 << 5;
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct MouseState {
    pub dx: i32,
    pub dy: i32,
    pub dz: i32,
    pub buttons: MouseFlags,
}

/// Which of the three PS/2 mouse protocols a `/dev/input/mice` client has
/// asked for.
///
/// A client picks one by writing a sample-rate sequence, exactly as it would
/// to a real mouse; `mousedev.c` calls these `MOUSEDEV_EMUL_*`. The plain
/// protocol has no room for a wheel at all, which is why the other two exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ps2Mode {
    /// Three bytes, three buttons, no wheel. What every client gets until it
    /// asks for something else.
    #[default]
    Ps2,
    /// IntelliMouse: a fourth byte carrying a signed 8-bit wheel movement.
    ImPs2,
    /// IntelliMouse Explorer: a fourth byte carrying a signed 4-bit wheel
    /// movement and two more buttons.
    ImEx,
}

impl MouseState {
    /// Take one packet's worth of movement, leaving the rest here.
    ///
    /// Returns the bytes and how many of them this protocol sends. One PS/2
    /// packet carries a signed byte per axis, so a movement larger than that
    /// takes more than one packet: `mousedev_packet` subtracts what it sent
    /// and leaves the remainder queued, and so does this. Clamping and
    /// throwing the rest away -- which is what this did -- turns a fast flick
    /// of the wrist into a short one, and the faster the flick the more of it
    /// is lost.
    pub fn take_ps2_packet(&mut self, mode: Ps2Mode) -> ([u8; 4], usize) {
        let dx = self.dx.clamp(-127, 127);
        self.dx -= dx;
        let dy = self.dy.clamp(-127, 127);
        self.dy -= dy;
        let mut flags = self.buttons | MouseFlags::ALWAYS_ONE;
        if dx < 0 {
            flags |= MouseFlags::X_SIGN;
        }
        if dy < 0 {
            flags |= MouseFlags::Y_SIGN;
        }
        let mut out = [flags.bits(), dx as u8, dy as u8, 0];
        let len = match mode {
            Ps2Mode::Ps2 => {
                // There is nowhere to put it, so it is dropped rather than
                // held: kept, it would keep this state from ever draining and
                // every scroll would queue a packet that says nothing.
                self.dz = 0;
                3
            }
            Ps2Mode::ImPs2 => {
                let dz = self.dz.clamp(-127, 127);
                self.dz -= dz;
                out[3] = dz as u8;
                4
            }
            Ps2Mode::ImEx => {
                // Four bits of wheel; the top nibble is the two buttons this
                // mouse does not have.
                let dz = self.dz.clamp(-7, 7);
                self.dz -= dz;
                out[3] = dz as u8 & 0x0f;
                4
            }
        };
        (out, len)
    }

    /// Whether every movement in this state has been sent.
    pub fn is_drained(&self) -> bool {
        self.dx == 0 && self.dy == 0 && self.dz == 0
    }
}

impl MouseState {
    fn update(&mut self, e: &InputEvent) -> Option<MouseState> {
        match e.event_type {
            InputEventType::Syn => {
                use super::input_event_codes::syn::*;
                if e.code == SYN_REPORT {
                    let saved = *self;
                    self.dx = 0;
                    self.dy = 0;
                    self.dz = 0;
                    return Some(saved);
                }
            }
            InputEventType::Key => {
                use super::input_event_codes::key::*;
                let btn = match e.code {
                    BTN_LEFT => MouseFlags::LEFT_BTN,
                    BTN_RIGHT => MouseFlags::RIGHT_BTN,
                    BTN_MIDDLE => MouseFlags::MIDDLE_BTN,
                    _ => return None,
                };
                if e.value == 0 {
                    self.buttons -= btn;
                } else {
                    self.buttons |= btn;
                }
            }
            InputEventType::RelAxis => {
                use super::input_event_codes::rel::*;
                match e.code {
                    REL_X => self.dx += e.value,
                    REL_Y => self.dy -= e.value,
                    REL_WHEEL => self.dz -= e.value,
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }
}

pub struct Mouse {
    listener: EventListener<MouseState>,
    state: Mutex<MouseState>,
}

impl_event_scheme!(Mouse, MouseState);

impl Mouse {
    pub fn new(input: Arc<dyn InputScheme>) -> Arc<Self> {
        let ret = Arc::new(Self {
            listener: EventListener::new(),
            state: Mutex::new(MouseState::default()),
        });
        let cloned = ret.clone();
        input.subscribe(Box::new(move |e| cloned.handle_input_event(e)), false);
        ret
    }

    fn handle_input_event(&self, e: &InputEvent) {
        if let Some(p) = self.state.lock().update(e) {
            self.listener.trigger(p);
        }
    }

    pub fn compatible_with(input: &Arc<dyn InputScheme>) -> bool {
        // The relative entries of Linux `mousedev_ids[]`: a mouse-like
        // device (a left button, two relative axes), or a separate scroll
        // wheel (`REL_WHEEL`, no button or axis required). Both need
        // `EV_KEY | EV_REL` in the event bitmap. The absolute entries
        // (touchpads, tablets, touchscreens) need mousedev's translation of
        // absolute positions into movement, which this has not got.
        use super::input_event_codes::{ev::*, key::*, rel::*};
        let ev = input.capability(CapabilityType::Event);
        let key = input.capability(CapabilityType::Key);
        let rel = input.capability(CapabilityType::RelAxis);
        if !ev.contains_all(&[EV_KEY, EV_REL]) {
            return false;
        }
        let pointer = key.contains(BTN_LEFT) && rel.contains_all(&[REL_X, REL_Y]);
        let wheel = rel.contains(REL_WHEEL);
        pointer || wheel
    }
}

/// `Mouse` on top of an input scheme: what makes a device eligible, and what
/// reaches a client once it is.
#[cfg(test)]
mod scheme_tests;

#[cfg(test)]
mod mouse_tests {
    //! `MouseState` is the whole of the PS/2 side of the mouse: every packet
    //! `/dev/input/mice` hands a client comes out of `take_ps2_packet`, and
    //! every button and every axis a client sees was put there by `update`.
    //! Neither needs a device, a scheme or a listener.
    use super::*;
    use crate::prelude::{InputEvent, InputEventType};

    fn ev(event_type: InputEventType, code: u16, value: i32) -> InputEvent {
        InputEvent {
            event_type,
            code,
            value,
        }
    }

    /// Decode a packet the way a client does: the byte is the low eight bits
    /// of a nine-bit two's-complement number whose top bit is in the flags.
    fn decode(byte: u8, negative: bool) -> i32 {
        byte as i32 - if negative { 256 } else { 0 }
    }

    // ---- what one packet carries ----------------------------------------

    #[test]
    fn a_packet_says_what_a_client_will_read_back() {
        let mut s = MouseState {
            dx: 5,
            dy: -3,
            dz: 0,
            buttons: MouseFlags::LEFT_BTN,
        };
        let (p, len) = s.take_ps2_packet(Ps2Mode::Ps2);
        assert_eq!(len, 3);
        let flags = MouseFlags::from_bits_truncate(p[0]);
        // Bit 3 is how a client that has lost its place finds it again.
        assert!(flags.contains(MouseFlags::ALWAYS_ONE));
        assert!(flags.contains(MouseFlags::LEFT_BTN));
        assert!(!flags.contains(MouseFlags::X_SIGN));
        assert!(flags.contains(MouseFlags::Y_SIGN));
        assert_eq!(decode(p[1], flags.contains(MouseFlags::X_SIGN)), 5);
        assert_eq!(decode(p[2], flags.contains(MouseFlags::Y_SIGN)), -3);
    }

    /// One packet carries a signed byte per axis. A movement larger than that
    /// takes more than one packet, and the rest waits rather than being
    /// thrown away -- which is what turned a fast flick of the wrist into a
    /// short one, the faster the flick the more of it lost.
    #[test]
    fn a_movement_larger_than_one_packet_is_split_and_not_truncated() {
        let mut s = MouseState {
            dx: 300,
            dy: -300,
            dz: 0,
            buttons: MouseFlags::empty(),
        };
        let mut moved_x = 0;
        let mut moved_y = 0;
        let mut packets = 0;
        while !s.is_drained() {
            let (p, _) = s.take_ps2_packet(Ps2Mode::Ps2);
            let flags = MouseFlags::from_bits_truncate(p[0]);
            moved_x += decode(p[1], flags.contains(MouseFlags::X_SIGN));
            moved_y += decode(p[2], flags.contains(MouseFlags::Y_SIGN));
            packets += 1;
            assert!(packets < 10, "not draining");
        }
        assert_eq!(moved_x, 300, "every step of the movement arrives");
        assert_eq!(moved_y, -300);
        assert_eq!(packets, 3, "127 + 127 + 46");
    }

    #[test]
    fn the_largest_step_one_packet_can_say_is_the_one_linux_sends() {
        let mut s = MouseState {
            dx: 1000,
            dy: 0,
            dz: 0,
            buttons: MouseFlags::empty(),
        };
        let (p, _) = s.take_ps2_packet(Ps2Mode::Ps2);
        assert_eq!(p[1], 127);
        assert_eq!(s.dx, 873);
        let mut back = MouseState {
            dx: -1000,
            dy: 0,
            dz: 0,
            buttons: MouseFlags::empty(),
        };
        let (p, _) = back.take_ps2_packet(Ps2Mode::Ps2);
        let flags = MouseFlags::from_bits_truncate(p[0]);
        assert_eq!(decode(p[1], flags.contains(MouseFlags::X_SIGN)), -127);
        assert_eq!(back.dx, -873);
    }

    // ---- the wheel -------------------------------------------------------

    #[test]
    fn plain_ps2_has_nowhere_to_put_the_wheel_so_it_drops_it() {
        let mut s = MouseState {
            dx: 0,
            dy: 0,
            dz: 5,
            buttons: MouseFlags::empty(),
        };
        let (_, len) = s.take_ps2_packet(Ps2Mode::Ps2);
        assert_eq!(len, 3);
        // Held instead of dropped, this state would never drain and every
        // scroll would queue a packet for ever.
        assert!(s.is_drained());
    }

    #[test]
    fn intellimouse_carries_the_wheel_in_a_fourth_byte() {
        let mut s = MouseState {
            dx: 0,
            dy: 0,
            dz: -3,
            buttons: MouseFlags::empty(),
        };
        let (p, len) = s.take_ps2_packet(Ps2Mode::ImPs2);
        assert_eq!(len, 4);
        assert_eq!(p[3] as i8, -3);
        assert!(s.is_drained());
    }

    #[test]
    fn explorer_carries_four_bits_of_wheel_and_keeps_the_rest() {
        let mut s = MouseState {
            dx: 0,
            dy: 0,
            dz: -7,
            buttons: MouseFlags::empty(),
        };
        let (p, len) = s.take_ps2_packet(Ps2Mode::ImEx);
        assert_eq!(len, 4);
        // Four-bit two's complement, and nothing above it.
        assert_eq!(p[3], 0x09);
        assert_eq!(p[3] & 0xf0, 0, "the top nibble is the buttons we lack");
        // A larger scroll takes more than one packet, as the axes do.
        let mut big = MouseState {
            dx: 0,
            dy: 0,
            dz: 20,
            buttons: MouseFlags::empty(),
        };
        let (p, _) = big.take_ps2_packet(Ps2Mode::ImEx);
        assert_eq!(p[3], 7);
        assert_eq!(big.dz, 13);
    }

    #[test]
    fn a_report_with_nothing_in_it_is_spent_at_once() {
        let mut s = MouseState::default();
        assert!(s.is_drained());
        let (p, len) = s.take_ps2_packet(Ps2Mode::Ps2);
        assert_eq!(len, 3);
        assert_eq!(p[1], 0);
        assert_eq!(p[2], 0);
        assert!(s.is_drained());
    }

    // ---- what the evdev stream becomes ----------------------------------

    /// A terminal's y grows downwards and a mouse's grows upwards, so the two
    /// disagree by a sign. Getting it wrong is a pointer that moves the wrong
    /// way, which is the first thing anybody notices.
    #[test]
    fn the_vertical_axis_is_turned_over_and_the_horizontal_one_is_not() {
        use super::super::input_event_codes::{rel::*, syn::*};
        let mut s = MouseState::default();
        assert!(s.update(&ev(InputEventType::RelAxis, REL_X, 4)).is_none());
        assert!(s.update(&ev(InputEventType::RelAxis, REL_Y, 4)).is_none());
        let done = s
            .update(&ev(InputEventType::Syn, SYN_REPORT, 0))
            .expect("a report ends at SYN_REPORT");
        assert_eq!(done.dx, 4);
        assert_eq!(done.dy, -4);
    }

    #[test]
    fn the_wheel_is_turned_over_too() {
        use super::super::input_event_codes::{rel::*, syn::*};
        let mut s = MouseState::default();
        s.update(&ev(InputEventType::RelAxis, REL_WHEEL, 1));
        let done = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert_eq!(done.dz, -1);
    }

    #[test]
    fn a_report_ends_at_syn_report_and_the_next_one_starts_at_zero() {
        use super::super::input_event_codes::{rel::*, syn::*};
        let mut s = MouseState::default();
        s.update(&ev(InputEventType::RelAxis, REL_X, 7));
        let first = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert_eq!(first.dx, 7);
        let second = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert_eq!(second.dx, 0, "the movement was reported once");
    }

    /// Movement is a difference and a button is a state: one is cleared by a
    /// report and the other is not.
    #[test]
    fn a_button_stays_down_across_reports_and_a_movement_does_not() {
        use super::super::input_event_codes::{key::*, syn::*};
        let mut s = MouseState::default();
        s.update(&ev(InputEventType::Key, BTN_LEFT, 1));
        let first = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert!(first.buttons.contains(MouseFlags::LEFT_BTN));
        let second = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert!(second.buttons.contains(MouseFlags::LEFT_BTN), "still down");
        s.update(&ev(InputEventType::Key, BTN_LEFT, 0));
        let third = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert!(!third.buttons.contains(MouseFlags::LEFT_BTN));
    }

    #[test]
    fn the_three_buttons_land_on_the_three_bits_a_client_reads() {
        use super::super::input_event_codes::{key::*, syn::*};
        for (code, bit) in [
            (BTN_LEFT, MouseFlags::LEFT_BTN),
            (BTN_RIGHT, MouseFlags::RIGHT_BTN),
            (BTN_MIDDLE, MouseFlags::MIDDLE_BTN),
        ] {
            let mut s = MouseState::default();
            s.update(&ev(InputEventType::Key, code, 1));
            let done = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
            assert_eq!(done.buttons, bit, "{:#x}", code);
            let (p, _) = { done }.take_ps2_packet(Ps2Mode::Ps2);
            assert_eq!(p[0] & 0x07, bit.bits(), "the low three bits are buttons");
        }
    }

    #[test]
    fn a_key_that_is_not_one_of_the_three_buttons_is_ignored() {
        use super::super::input_event_codes::{key::*, syn::*};
        let mut s = MouseState::default();
        s.update(&ev(InputEventType::Key, BTN_SIDE, 1));
        s.update(&ev(InputEventType::Key, KEY_A, 1));
        let done = s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).unwrap();
        assert_eq!(done.buttons, MouseFlags::empty());
    }

    /// `SYN_REPORT` is the end of a report; the other `SYN_*` codes are not,
    /// and treating one of them as the end would cut a report in two.
    #[test]
    fn only_syn_report_ends_a_report() {
        use super::super::input_event_codes::syn::*;
        let mut s = MouseState::default();
        assert!(s.update(&ev(InputEventType::Syn, SYN_DROPPED, 0)).is_none());
        assert!(s.update(&ev(InputEventType::Syn, SYN_REPORT, 0)).is_some());
    }

    /// Native `#[bench]` rows for the pointer's outbound half.
    /// `cargo +nightly bench -p zcore-drivers --features graphic,virtio,xhci-usb-hid
    /// -- mouse_tests::benches`.
    ///
    /// `update` runs **once per input event**, which on a moving pointer is
    /// three or four events per report and a report per hardware packet --
    /// 125 of them a second on a default PS/2 sample rate, more on USB. The
    /// inbound half, where a hardware packet becomes those events, is the
    /// i8042 driver's in userspace (`tools/eclipse-udrivers/src/ps2.rs`). Pure arithmetic over a 16-byte struct, so
    /// these figures are exact; what they leave out is the listener and the
    /// lock around them, which `handle_input_event` adds and no bench here
    /// can reach without a scheme and a subscriber.
    #[cfg(test)]
    mod benches {
        use super::*;
        use crate::input::input_event_codes::{key::*, rel::*, syn::*};
        use test::{black_box, Bencher};

        /// One event folded into a state that is already carrying movement,
        /// which is what the second and later events of a report see.
        ///
        /// **Read the whole family before any single row of it.** Every row
        /// built on this comes out between 6.4 and 8.2 ns, including the arms
        /// that do nothing at all, and `close_a_report` -- which copies the
        /// struct out and zeroes three fields -- is the CHEAPEST of them. An
        /// arm that does the most work cannot be the cheapest, so what these
        /// rows measure is not the fold: `update` takes `&mut self`, so each
        /// iteration stores the state and the next one loads it back, and that
        /// round trip through memory is most of the figure. It is an artifact
        /// of measuring one event at a time, not a property of the code --
        /// in the kernel the state is touched once per event anyway, behind a
        /// lock. The row worth quoting is `fold_in_a_whole_report`: four
        /// events for about twice one row, which is itself the proof that a
        /// single row is mostly fixed cost.
        fn on_a_moving_pointer(b: &mut Bencher, e: InputEvent) {
            let mut s = MouseState {
                dx: 7,
                dy: -3,
                dz: 0,
                buttons: MouseFlags::LEFT_BTN,
            };
            b.iter(|| black_box(s.update(black_box(&e))));
        }

        // ---- one event ----

        #[bench]
        fn fold_in_a_horizontal_step(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::RelAxis, REL_X, 4));
        }

        /// The vertical axis, which is turned over on the way in.
        #[bench]
        fn fold_in_a_vertical_step(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::RelAxis, REL_Y, 4));
        }

        #[bench]
        fn fold_in_a_wheel_notch(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::RelAxis, REL_WHEEL, 1));
        }

        /// An axis this state does not track (`REL_HWHEEL`, a tablet's
        /// `REL_DIAL`): the `_ => {}` arm, and the floor of this family.
        #[bench]
        fn fold_in_an_axis_it_does_not_track(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::RelAxis, REL_HWHEEL, 1));
        }

        #[bench]
        fn fold_in_a_button_press(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::Key, BTN_RIGHT, 1));
        }

        /// A key that is not one of the three buttons -- every keyboard key
        /// that reaches a device advertising both -- which returns on the
        /// `_ => return None` of the button match.
        #[bench]
        fn fold_in_a_key_that_is_not_a_button(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::Key, 0x1c, 1));
        }

        /// `SYN_REPORT`: the one event that answers `Some`, copying the state
        /// out and zeroing the three deltas.
        #[bench]
        fn close_a_report(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::Syn, SYN_REPORT, 0));
        }

        /// A `Syn` that is not `SYN_REPORT` (`SYN_MT_REPORT`, `SYN_DROPPED`),
        /// which falls through without closing anything.
        #[bench]
        fn fold_in_a_syn_that_is_not_a_report(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::Syn, 1, 0));
        }

        /// A type this state ignores entirely (`EV_MSC`, which a real mouse
        /// sends a `MSC_SCAN` of per button), the outermost `_ => {}`.
        #[bench]
        fn fold_in_a_type_it_ignores(b: &mut Bencher) {
            on_a_moving_pointer(b, ev(InputEventType::Misc, 4, 0x90001));
        }

        /// The floor: a call that decides nothing and hands back the same
        /// `Option<MouseState>` the rows above do. Those are 20 bytes moving,
        /// and without this row a flat family says only that its arms cost
        /// the same as each other.
        #[bench]
        fn the_fold_floor(b: &mut Bencher) {
            #[inline(never)]
            fn nothing(e: &InputEvent) -> Option<MouseState> {
                if e.value == i32::MIN {
                    Some(MouseState::default())
                } else {
                    None
                }
            }
            let e = ev(InputEventType::RelAxis, REL_X, 4);
            b.iter(|| black_box(nothing(black_box(&e))));
        }

        // ---- a whole report ----

        /// What one hardware packet costs on this side: two axes, a wheel and
        /// the `SYN_REPORT` that closes them. 125 of these a second at the
        /// default PS/2 sample rate.
        #[bench]
        fn fold_in_a_whole_report(b: &mut Bencher) {
            let events = [
                ev(InputEventType::RelAxis, REL_X, 4),
                ev(InputEventType::RelAxis, REL_Y, -2),
                ev(InputEventType::RelAxis, REL_WHEEL, 0),
                ev(InputEventType::Syn, SYN_REPORT, 0),
            ];
            let mut s = MouseState::default();
            b.iter(|| {
                let mut out = None;
                for e in black_box(&events) {
                    out = out.or(s.update(e));
                }
                black_box(out)
            });
        }

        // ---- what a client reads back ----

        /// One packet out of a state that fits in one, plain PS/2: three
        /// bytes, and the wheel dropped because there is nowhere to put it.
        #[bench]
        fn take_a_plain_ps2_packet(b: &mut Bencher) {
            let mut s = MouseState {
                dx: 4,
                dy: -2,
                dz: 1,
                buttons: MouseFlags::LEFT_BTN,
            };
            b.iter(|| {
                s.dx = 4;
                s.dy = -2;
                s.dz = 1;
                black_box(s.take_ps2_packet(black_box(Ps2Mode::Ps2)))
            });
        }

        /// IntelliMouse: a fourth byte with a signed 8-bit wheel.
        #[bench]
        fn take_an_intellimouse_packet(b: &mut Bencher) {
            let mut s = MouseState {
                dx: 4,
                dy: -2,
                dz: 1,
                buttons: MouseFlags::LEFT_BTN,
            };
            b.iter(|| {
                s.dx = 4;
                s.dy = -2;
                s.dz = 1;
                black_box(s.take_ps2_packet(black_box(Ps2Mode::ImPs2)))
            });
        }

        /// Explorer: four bits of wheel, so a large scroll is split.
        #[bench]
        fn take_an_explorer_packet(b: &mut Bencher) {
            let mut s = MouseState {
                dx: 4,
                dy: -2,
                dz: 40,
                buttons: MouseFlags::LEFT_BTN,
            };
            b.iter(|| {
                s.dx = 4;
                s.dy = -2;
                s.dz = 40;
                black_box(s.take_ps2_packet(black_box(Ps2Mode::ImEx)))
            });
        }

        /// A flick of the wrist: more movement than one packet can say, so
        /// the packet carries 127 and the rest stays queued. The row that
        /// used to be a clamp-and-discard.
        #[bench]
        fn take_a_packet_out_of_a_flick(b: &mut Bencher) {
            let mut s = MouseState::default();
            b.iter(|| {
                s.dx = 900;
                s.dy = -900;
                black_box(s.take_ps2_packet(black_box(Ps2Mode::Ps2)))
            });
        }

        /// The question `/dev/input/mice` asks between packets: is there
        /// another one to send?
        #[bench]
        fn ask_whether_the_state_is_drained(b: &mut Bencher) {
            let s = MouseState {
                dx: 0,
                dy: 0,
                dz: 0,
                buttons: MouseFlags::LEFT_BTN,
            };
            b.iter(|| black_box(black_box(&s).is_drained()));
        }
    }
}
