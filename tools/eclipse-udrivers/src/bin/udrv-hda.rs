//! `udrv-hda [N]`: the driver of Intel HD Audio controller `N` (default 0)
//! that the kernel left to userspace (`udriver=hda@N` on its command line),
//! served as `/dev/dsp` (`udrivers::oss`) and as ALSA's
//! `/dev/snd/controlC0` and `/dev/snd/pcmC0D0p` (`udrivers::alsa`):
//! `mpg123 -o oss`, `aplay`, PulseAudio's ALSA sink and the rest play
//! through them as through the kernel's. One open plays at a time, of
//! `/dev/dsp` and the PCM.
//!
//! A thread answers each node; another follows the stream every few
//! milliseconds, giving back what the controller played and telling a
//! writer waiting for room. With nothing open and nothing playing that
//! thread sleeps until a request comes, so an idle card costs nothing. When this process goes the nodes go with it;
//! the kernel resets the controller, and the next driver starts it again.
//!
//! Exit status: 2 when the Zircon gateway is off, 1 on any other error and
//! when the kernel lets go of the node.

use std::process::exit;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use udrivers::alsa::{self, Ctl, CtlNode, Pcm, PcmNode};
use udrivers::hda::{self, Controller};
use udrivers::oss::{Dsp, DspNode};
use udrivers::served::Node;
use udrivers::status;
use udrivers::stream::{Owner, Stream};
use udrivers::zx::Status;

const NAME: &str = "udrv-hda";
/// `/dev/dsp`: OSS's major and minor.
const SOUND_MAJOR: u32 = 14;
const DSP_MINOR: u32 = 3;
/// ALSA's major; card 0's control and its playback PCM.
const ALSA_MAJOR: u32 = 116;
const CONTROL_MINOR: u32 = 0;
const PCM_MINOR: u32 = 16;
/// How many card numbers are tried for a free one.
const CARDS: u32 = 8;

/// Card `card`'s three nodes, as Linux names and numbers them: the OSS
/// `/dev/dsp<card>` (`/dev/dsp` for card 0, minor 3 + 16 a card), the ALSA
/// control (32 minors a card) and its playback PCM.
fn card_nodes(card: u32) -> [(String, u32, u32); 3] {
    let suffix = if card == 0 {
        String::new()
    } else {
        card.to_string()
    };
    [
        (format!("dsp{suffix}"), SOUND_MAJOR, DSP_MINOR + 16 * card),
        (
            format!("snd/controlC{card}"),
            ALSA_MAJOR,
            CONTROL_MINOR + 32 * card,
        ),
        (
            format!("snd/pcmC{card}D0p"),
            ALSA_MAJOR,
            PCM_MINOR + 32 * card,
        ),
    ]
}

/// Where the driver of a GPU's HDMI audio says whether a display hears it
/// (`live`) or not (`silent`), then its `hda@N`, for the board's driver to
/// number its card after: the display is card 0 when it is live, as on
/// Linux with PulseAudio, and the board's jacks otherwise.
const HDMI_SAYS: &str = "/run/eclipse-uhda.hdmi";
/// How long the board's driver waits for that word when there is a GPU's
/// HDMI audio to wait for.
const HDMI_WAIT: Duration = Duration::from_secs(4);

/// The first card number to try: for a GPU's HDMI audio, 0 when a display
/// hears it and 1 when none does; for the board's controller, 1 when the
/// display's is live (said in [`HDMI_SAYS`]) and 0 otherwise.
pub fn first_card(hdmi_only: bool, live: bool, hdmi_says: Option<&str>) -> u32 {
    let word = hdmi_says.and_then(|s| s.split_whitespace().next());
    match (hdmi_only, live, word) {
        (true, true, _) => 0,
        (true, false, _) => 1,
        (false, _, Some("live")) => 1,
        (false, _, _) => 0,
    }
}

/// Which board controller `hda@index` is, counted from 0: the GPU's HDMI
/// audio, which the bus can list before the board's (a GPU behind a root
/// port of bus 0 comes before the board's 00:1f.3), is not counted. Without
/// a word from the HDMI driver, its index.
pub fn board_rank(index: usize, hdmi_says: Option<&str>) -> u32 {
    let hdmi_at = hdmi_says
        .and_then(|s| s.split_whitespace().nth(1))
        .and_then(|n| n.parse::<usize>().ok());
    match hdmi_at {
        Some(h) if h < index => (index - 1) as u32,
        _ => index as u32,
    }
}

/// What the driver of a GPU's HDMI audio said, waited for when the kernel
/// left more than one HD Audio controller to userspace.
fn hdmi_word() -> Option<String> {
    let hdas = std::fs::read_to_string("/proc/udrivers")
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("hda@"))
        .count();
    if hdas < 2 {
        return None;
    }
    let start = std::time::Instant::now();
    loop {
        if let Ok(word) = std::fs::read_to_string(HDMI_SAYS) {
            return Some(word);
        }
        if start.elapsed() >= HDMI_WAIT {
            println!("{NAME}: no word from the HDMI audio's driver in {HDMI_WAIT:?}: numbering as if it were silent");
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Serve the first card from `first` on whose three nodes are free: card 0 unless the
/// kernel drives a card that took it (it leaves card 0 to this driver,
/// `first_kernel_audio_card`; a kernel without that numbered its GPU's
/// HDMI card 0 and this driver died at every start with
/// `dev_serve /dev/dsp: -26`), or another server holds it.
fn serve_card(first: u32) -> (u32, [Node; 3]) {
    for card in (first..CARDS).chain(0..first) {
        let mut made = Vec::new();
        for (name, major, minor) in card_nodes(card) {
            match Node::serve_status(&name, major, minor, 0o666) {
                Ok(node) => made.push(node),
                Err((Some(Status::ALREADY_EXISTS), _)) => {
                    println!(
                        "{NAME}: /dev/{name} is taken (another card's): trying card {}",
                        card + 1
                    );
                    break;
                }
                Err((_, e)) => die(e),
            }
        }
        // Those made of a card with a name taken go when dropped here.
        if let Ok(nodes) = <[Node; 3]>::try_from(made) {
            return (card, nodes);
        }
    }
    die(format_args!("cards 0 to {} are all taken", CARDS - 1))
}

/// The card: its stream, and the nodes over it.
struct Card {
    stream: Stream<Controller>,
    dsp: Dsp,
    pcm: Pcm,
    ctl: Ctl,
    /// With `ualsa.lean`: when the follower is to wake next (monotonic ns),
    /// 0 while it waits for a request with nothing to follow.
    wake_at: u64,
}
/// How often the stream is followed: a period of 256 frames at 48 kHz, the
/// shortest an ALSA client is likely to ask for, is 5.3 ms.
const TICK: Duration = Duration::from_millis(5);
/// At most this often the counters go to `/run/eclipse-servers`.
const STATS_NS: u64 = 2_000_000_000;

/// The PCM's counters and the follower's worst lateness, as status lines.
fn stats_fields(
    s: &alsa::Stats,
    late_max_us: u64,
    (doubted, laps): (u64, u64),
) -> Vec<(&'static str, String)> {
    vec![
        ("dry_runs", s.dry_runs.to_string()),
        ("dry_frames", s.dry_frames.to_string()),
        ("skipped_frames", s.skipped_frames.to_string()),
        ("rewinds", s.rewinds.to_string()),
        ("rewind_asked", s.rewind_asked.to_string()),
        ("rewound", s.rewound.to_string()),
        ("tick_late_max_us", late_max_us.to_string()),
        // Positions of the controller not believed, and ring laps the
        // clock added (`hda::sane_advance`).
        ("lpib_doubted", doubted.to_string()),
        ("lpib_laps", laps.to_string()),
    ]
}

/// Whether `hda@index` is an NVIDIA function, as `/proc/udevices` says.
fn is_nvidia(index: usize) -> bool {
    let listed = std::fs::read_to_string("/proc/udevices").unwrap_or_default();
    nvidia_in(&listed, index)
}

fn nvidia_in(listed: &str, index: usize) -> bool {
    let me = format!("hda@{index}\t");
    listed
        .lines()
        .find(|l| l.starts_with(&me))
        .is_some_and(|l| l.contains("id=10de:"))
}

/// A page of memory shared with the kernel for the PCM's pointers
/// (`alsa::lean::LeanPage`), and the handle the kernel maps it by.
fn lean_page() -> Result<alsa::lean::LeanPage, String> {
    let (ptr, handle) = udrivers::zx::shared_memory(4096)?;
    // SAFETY: a fresh, zeroed, page-aligned mapping of a whole page that
    // this process never takes down, so it lives as long as `'static`; its
    // first words are only touched through these atomics.
    let words = unsafe { &*(ptr as *const [std::sync::atomic::AtomicU64; alsa::lean::WORDS]) };
    Ok(alsa::lean::LeanPage::new(words, handle))
}

fn die(what: impl std::fmt::Display) -> ! {
    println!("{NAME}: {what}");
    exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let index: usize = match args.get(1).map(|a| a.parse()) {
        None => 0,
        Some(Ok(index)) => index,
        Some(Err(_)) => die("usage: udrv-hda [N]"),
    };
    let claim = match hda::claim(index) {
        Ok(c) => c,
        Err(Status::NO_GATEWAY) => {
            println!("{NAME}: the gateway is off (zircon.gateway=0 on the command line?)");
            exit(2);
        }
        Err(e) => die(format_args!(
            "claim (boot with udriver=hda@N and a controller there): {e}"
        )),
    };
    let ctl = Controller::start(&claim).unwrap_or_else(|e| die(format_args!("hda@{index}: {e}")));
    let path = ctl.path;
    let hdmi_only = ctl.hdmi_only;
    let first = if ctl.hdmi_only {
        let word = if ctl.live { "live" } else { "silent" };
        if let Err(e) = std::fs::write(HDMI_SAYS, format!("{word} {index}")) {
            println!("{NAME}: {HDMI_SAYS}: {e}");
        }
        first_card(true, ctl.live, None)
    } else {
        // A second board controller after the first, and so on: the same
        // card numbers at every boot, whichever driver starts first. Only
        // the board's are counted: the GPU's HDMI audio can be hda@0, and
        // counting it put the board's jacks on card 2, which PulseAudio
        // does not open (it opens hw:0 and hw:1), so there was no output.
        let says = hdmi_word();
        (first_card(false, false, says.as_deref()) + board_rank(index, says.as_deref()))
            .min(CARDS - 1)
    };
    let (card_no, [dsp_node, ctl_node, pcm_node]) = serve_card(first);
    let names = card_nodes(card_no).map(|(name, _, _)| format!("/dev/{name}"));
    let place = format!("hda@{index}");
    let status_name = format!("driver.{place}");
    let base: Vec<(&str, String)> = vec![
        ("program", NAME.to_string()),
        ("device", place.clone()),
        ("serves", names.join(" ")),
        ("card", card_no.to_string()),
        ("path", path.describe()),
    ];
    let publish = |extra: &[(&str, String)]| {
        let fields: Vec<(&str, &str)> = base
            .iter()
            .chain(extra.iter())
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        status::publish(&status_name, &fields);
    };
    publish(&[]);
    println!(
        "{NAME}: {place} is card {card_no} ({}), on {}",
        names.join(" "),
        path.describe()
    );

    let mut card = Card {
        stream: Stream::new(ctl),
        dsp: Dsp::new(udrivers::now_ns),
        pcm: Pcm::new(udrivers::now_ns),
        ctl: Ctl::default(),
        wake_at: 0,
    };
    card.pcm.card = card_no as i32;
    // `ualsa.full_write=off`: a waiting write is one round, all or nothing,
    // as before the kernel asked again for the rest (`alsa::Pcm::take`).
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    card.pcm.wake_at_avail_min = alsa::full_write(&cmdline);
    if !card.pcm.wake_at_avail_min {
        println!("{NAME}: ualsa.full_write=off: a waiting write waits for all it asks");
    }
    card.pcm.catch_up = alsa::catch_up(&cmdline);
    if !card.pcm.catch_up {
        println!("{NAME}: ualsa.catchup=off: a late writer's stream plays late");
    }
    // `ualsa.lean`: the pointers in a page the kernel reads, and the stream
    // followed when something is due (`alsa::lean`).
    let lean = alsa::lean::lean(&cmdline);
    if lean {
        match lean_page() {
            Ok(page) => card.pcm.page = Some(page),
            Err(e) => println!("{NAME}: no page for the kernel ({e}): every SYNC_PTR asked here"),
        }
    } else {
        println!("{NAME}: ualsa.lean=0: every call asked here, the stream followed every 5 ms");
    }
    card.ctl.card = card_no as i32;
    let name = alsa::card_name(hdmi_only, is_nvidia(index));
    card.pcm.name = name;
    card.ctl.name = name;
    let card = &Mutex::new(card);
    // Rung after every request to /dev/dsp or the PCM: one may have opened
    // the card or started the stream, and the stream has to be followed.
    let woken = &Condvar::new();
    let (dsp_node, ctl_node, pcm_node) = (&dsp_node, &ctl_node, &pcm_node);
    let names = &names;
    let publish = &publish;
    std::thread::scope(|s| {
        s.spawn(move || {
            // How late the follower woke, at worst, and what the PCM went
            // through: on /run/eclipse-servers every few seconds when it
            // changed, for whoever asks why the sound was off.
            let mut late_max_us = 0u64;
            let mut said = (alsa::Stats::default(), 0u64, (0u64, 0u64));
            let mut said_at = 0u64;
            let mut ticked_at = 0u64;
            loop {
                let mut c = card.lock().unwrap_or_else(|p| p.into_inner());
                c.wake_at = 0;
                // A stream that does not run has nothing to follow, open or
                // not: what changes it is a request, and that rings `woken`.
                // An open held with nothing playing (a /dev/dsp kept open, a
                // PCM set up and not started, or paused) cost a wake every
                // 5 ms.
                let idle = |c: &mut Card| !c.stream.running();
                c = woken.wait_while(c, idle).unwrap_or_else(|p| p.into_inner());
                let lean_pcm = lean && matches!(c.stream.owner, Some(Owner::Pcm(_)));
                let mut guard = if lean_pcm {
                    // What is due is counted from where the controller is
                    // now: this thread may have waited for the lock, or
                    // the CPU, since its last tick, and a wait counted from
                    // then came that much late. Followed and told, as a
                    // tick does, so room that came meanwhile is not slept
                    // through.
                    if udrivers::now_ns().saturating_sub(ticked_at) > alsa::lean::SLACK_NS {
                        let c = &mut *c;
                        c.pcm.tick(&mut c.stream, Some(pcm_node));
                    }
                    // Until something is due, or a request makes it due
                    // sooner (it rings `woken` then).
                    let wait = c.pcm.next_event_ns(&c.stream);
                    let due = udrivers::now_ns() + wait;
                    c.wake_at = due;
                    let (c, _) = woken
                        .wait_timeout(c, Duration::from_nanos(wait))
                        .unwrap_or_else(|p| p.into_inner());
                    let late = udrivers::now_ns().saturating_sub(due);
                    late_max_us = late_max_us.max(late / 1000);
                    c
                } else {
                    drop(c);
                    let before = udrivers::now_ns();
                    std::thread::sleep(TICK);
                    let late = udrivers::now_ns()
                        .saturating_sub(before)
                        .saturating_sub(TICK.as_nanos() as u64);
                    late_max_us = late_max_us.max(late / 1000);
                    card.lock().unwrap_or_else(|p| p.into_inner())
                };
                let now = udrivers::now_ns();
                ticked_at = now;
                let c = &mut *guard;
                match c.stream.owner {
                    // `tick` publishes the page before it tells.
                    Some(Owner::Pcm(_)) => c.pcm.tick(&mut c.stream, Some(pcm_node)),
                    _ => c.dsp.tick(&mut c.stream, Some(dsp_node)),
                }
                let stats = c.pcm.stats;
                let lpib = (c.stream.doubted, c.stream.laps);
                drop(guard);
                if (stats, late_max_us, lpib) != said && now.saturating_sub(said_at) >= STATS_NS {
                    said = (stats, late_max_us, lpib);
                    said_at = now;
                    publish(&stats_fields(&stats, late_max_us, lpib));
                }
            }
        });
        s.spawn(move || {
            let left = ctl_node.run_with(card, |c, n, req| {
                n.answer(
                    &mut CtlNode {
                        ctl: &mut c.ctl,
                        stream: &mut c.stream,
                    },
                    req,
                )
            });
            die(format_args!("the kernel let go of {}: {left}", names[1]))
        });
        s.spawn(move || {
            let left = pcm_node.run_with(card, |c, n, req| {
                let reply = n.answer(
                    &mut PcmNode {
                        pcm: &mut c.pcm,
                        stream: &mut c.stream,
                    },
                    req,
                );
                if lean {
                    // The page says what this request did, before the
                    // answer goes; the follower is rung only when it is
                    // waiting for a request, or what is due came sooner.
                    c.pcm.publish(&mut c.stream);
                    let due = udrivers::now_ns() + c.pcm.next_event_ns(&c.stream);
                    if c.wake_at == 0 || due + alsa::lean::SLACK_NS < c.wake_at {
                        woken.notify_one();
                    }
                } else {
                    woken.notify_one();
                }
                reply
            });
            die(format_args!("the kernel let go of {}: {left}", names[2]))
        });
        let left = dsp_node.run_with(card, |c, n, req| {
            let reply = n.answer(
                &mut DspNode {
                    dsp: &mut c.dsp,
                    stream: &mut c.stream,
                },
                req,
            );
            woken.notify_one();
            reply
        });
        die(format_args!("the kernel let go of {}: {left}", names[0]))
    })
}

#[cfg(test)]
mod tests {
    use super::{board_rank, card_nodes, first_card, nvidia_in};

    #[test]
    fn the_gpus_hdmi_is_named_for_what_it_is() {
        let listed = "hda@0\tpci:0000:00:1f.3\tid=8086:a348 class=040300\n\
                      hda@1\tpci:0000:01:00.1\tid=10de:10f9 class=040300\n";
        assert!(!nvidia_in(listed, 0));
        assert!(nvidia_in(listed, 1));
        assert!(!nvidia_in(listed, 2));
        assert_eq!(
            udrivers::alsa::card_name(true, true),
            "Eclipse HDMI (nvidia-hdmi) (udrv-hda)"
        );
        assert_eq!(
            udrivers::alsa::card_name(false, false),
            udrivers::alsa::NAME
        );
    }

    #[test]
    fn a_live_display_is_card_zero_and_the_board_otherwise() {
        assert_eq!(first_card(true, true, None), 0);
        assert_eq!(first_card(true, false, None), 1);
        assert_eq!(first_card(false, false, Some("live\n")), 1);
        assert_eq!(first_card(false, false, Some("silent")), 0);
        assert_eq!(first_card(false, false, None), 0);
        assert_eq!(first_card(false, false, Some("live 0")), 1);
        assert_eq!(first_card(false, false, Some("silent 0")), 0);
    }

    #[test]
    fn the_gpus_hdmi_audio_listed_first_does_not_push_the_board_on() {
        // NVIDIA's HDMI audio at hda@0, live: the board's jacks at hda@1
        // are card 1, not 2.
        let says = Some("live 0");
        assert_eq!(first_card(false, false, says) + board_rank(1, says), 1);
        // Silent: the board's is card 0.
        assert_eq!(
            first_card(false, false, Some("silent 0")) + board_rank(1, Some("silent 0")),
            0
        );
        // The HDMI audio listed after the boards: they keep their order.
        assert_eq!(board_rank(0, Some("live 2")), 0);
        assert_eq!(board_rank(1, Some("live 2")), 1);
        assert_eq!(board_rank(2, Some("live 1")), 1);
        // No word (an older HDMI driver, or none): the index, as before.
        assert_eq!(board_rank(1, Some("live")), 1);
        assert_eq!(board_rank(1, None), 1);
    }

    #[test]
    fn cards_are_named_and_numbered_as_linux_does() {
        let names = |card| card_nodes(card).map(|(n, major, minor)| (n, major, minor));
        assert_eq!(
            names(0),
            [
                ("dsp".into(), 14, 3),
                ("snd/controlC0".into(), 116, 0),
                ("snd/pcmC0D0p".into(), 116, 16)
            ]
        );
        assert_eq!(
            names(1),
            [
                ("dsp1".into(), 14, 19),
                ("snd/controlC1".into(), 116, 32),
                ("snd/pcmC1D0p".into(), 116, 48)
            ]
        );
    }
}
