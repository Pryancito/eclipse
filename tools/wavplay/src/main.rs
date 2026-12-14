//! wavplay — minimal OSS PCM player for Eclipse OS.
//!
//! Usage:
//!   wavplay [-d /dev/dspN] file.wav     play a PCM WAV file (S16LE / mono / stereo)
//!   wavplay [-d /dev/dspN] --tone [HZ]  play a 3-second sine test tone (default 440 Hz)
//!
//! The default device is /dev/dsp (first HDA controller). On a machine with
//! NVIDIA HDMI audio the GPU functions are /dev/dsp1, /dev/dsp2, …
//!
//! A card does not mix: while PulseAudio runs it keeps every card's PCM open
//! (module-alsa-sink, no suspend-on-idle), so `/dev/dsp` answers `EBUSY`, as
//! Linux's OSS emulation does on a card that a sound server holds. On Linux
//! the answer is `padsp`/osspd, which route `/dev/dsp` through the server;
//! wavplay is static, so it does the same itself: on `EBUSY` it plays
//! through PulseAudio with `pacat` (pulseaudio-utils), on the default output
//! (the one lunarbar picks), or on the sink of the card `-d` named.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::process::{exit, Command, Stdio};

const SNDCTL_DSP_SPEED: libc::c_ulong = 0xc004_5002;
const SNDCTL_DSP_SETFMT: libc::c_ulong = 0xc004_5005;
const SNDCTL_DSP_CHANNELS: libc::c_ulong = 0xc004_5006;
const SNDCTL_DSP_SYNC: libc::c_ulong = 0x0000_5001;
const AFMT_S16_LE: i32 = 0x10;

fn ioctl_int(fd: i32, req: libc::c_ulong, mut val: i32, name: &str) -> i32 {
    let r = unsafe { libc::ioctl(fd, req as _, &mut val as *mut i32) };
    if r < 0 {
        eprintln!("wavplay: ioctl {name} failed");
        exit(1);
    }
    val
}

struct Wav {
    channels: u16,
    rate: u32,
    data: Vec<u8>,
}

fn parse_wav(mut f: File) -> Result<Wav, String> {
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut channels = 0u16;
    let mut rate = 0u32;
    let mut bits = 0u16;
    let mut fmt_tag = 0u16;
    let mut data = Vec::new();
    loop {
        let mut ch = [0u8; 8];
        match f.read_exact(&mut ch) {
            Ok(()) => {}
            Err(_) => break,
        }
        let id = &ch[0..4];
        let len = u32::from_le_bytes(ch[4..8].try_into().unwrap()) as usize;
        match id {
            b"fmt " => {
                if len < 16 {
                    return Err("corrupt wav: fmt chunk too short".into());
                }
                if len > 64 * 1024 * 1024 {
                    return Err("corrupt wav: fmt chunk excessively large".into());
                }
                let mut fmt = vec![0u8; len];
                f.read_exact(&mut fmt).map_err(|e| e.to_string())?;
                fmt_tag = u16::from_le_bytes(fmt[0..2].try_into().unwrap());
                channels = u16::from_le_bytes(fmt[2..4].try_into().unwrap());
                rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                bits = u16::from_le_bytes(fmt[14..16].try_into().unwrap());
            }
            b"data" => {
                if len > 256 * 1024 * 1024 {
                    return Err("wav data chunk too large (>256MB)".into());
                }
                data = vec![0u8; len];
                f.read_exact(&mut data).map_err(|e| e.to_string())?;
                break;
            }
            _ => {
                // Skip unknown chunk (word-aligned).
                let skip = len + (len & 1);
                let mut sink = vec![0u8; skip.min(1 << 20)];
                let mut left = skip;
                while left > 0 {
                    let n = sink.len().min(left);
                    f.read_exact(&mut sink[..n]).map_err(|e| e.to_string())?;
                    left -= n;
                }
            }
        }
    }
    if fmt_tag != 1 {
        return Err(format!("unsupported WAV format tag {fmt_tag} (PCM only)"));
    }
    if bits != 16 {
        return Err(format!("unsupported sample size {bits} (16-bit only)"));
    }
    if channels == 0 || channels > 2 || data.is_empty() {
        return Err("unsupported channel count or empty data chunk".into());
    }
    Ok(Wav {
        channels,
        rate,
        data,
    })
}

fn sine_tone(freq: f32, secs: f32, rate: u32) -> Vec<u8> {
    let frames = (rate as f32 * secs) as usize;
    let mut out = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        // Gentle fade in/out to avoid clicks.
        let env_len = rate as f32 * 0.02;
        let env = (i as f32 / env_len)
            .min((frames - i) as f32 / env_len)
            .min(1.0);
        let s = (2.0 * core::f32::consts::PI * freq * t).sin() * 0.35 * env;
        let v = (s * i16::MAX as f32) as i16;
        out.extend_from_slice(&v.to_le_bytes()); // L
        out.extend_from_slice(&v.to_le_bytes()); // R
    }
    out
}

/// The ALSA card number of an OSS node: `/dev/dsp` is card 0, `/dev/dspN`
/// card N (`linux-object/src/fs/devfs/dsp.rs`, udrv-hda's `oss`).
fn dsp_card(device: &str) -> Option<u32> {
    let name = device.rsplit('/').next()?;
    let n = name.strip_prefix("dsp")?;
    if n.is_empty() {
        Some(0)
    } else {
        n.parse().ok()
    }
}

/// The name of the sink that plays on ALSA card `card`, read from
/// `pactl list sinks` (each sink's `Name:` and its `alsa.card = "N"`).
fn sink_of_card(listing: &str, card: u32) -> Option<String> {
    let want = format!("alsa.card = \"{card}\"");
    let mut name: Option<&str> = None;
    for line in listing.lines() {
        let l = line.trim();
        if let Some(n) = l.strip_prefix("Name: ") {
            name = Some(n.trim());
        } else if l == want {
            if let Some(n) = name {
                return Some(n.to_string());
            }
        }
    }
    None
}

/// `name` from PATH, or from /usr/bin when PATH does not reach it (a shell
/// whose PATH holds only busybox's directories).
fn tool(name: &str) -> String {
    let in_path = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()));
    if in_path {
        name.to_string()
    } else {
        format!("/usr/bin/{name}")
    }
}

/// `pacat`'s arguments for `rate` Hz, `channels` channels of S16LE on stdin.
fn pacat_args(rate: u32, channels: u16, sink: Option<&str>) -> Vec<String> {
    let mut a = vec![
        "--playback".to_string(),
        "--raw".to_string(),
        "--format=s16le".to_string(),
        format!("--rate={rate}"),
        format!("--channels={channels}"),
        "--client-name=wavplay".to_string(),
        "--stream-name=wavplay".to_string(),
    ];
    if let Some(s) = sink {
        a.push(format!("--device={s}"));
    }
    a
}

/// Play `pcm` through PulseAudio with `pacat`; the process's exit status.
fn play_via_pulse(
    pcm: &[u8],
    rate: u32,
    channels: u16,
    card: Option<u32>,
    device: &str,
    busy: &std::io::Error,
) -> i32 {
    let sink = card.and_then(|c| {
        let out = Command::new(tool("pactl"))
            .args(["list", "sinks"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        sink_of_card(&String::from_utf8_lossy(&out.stdout), c)
    });
    eprintln!(
        "wavplay: {device} is held by the sound server; playing through PulseAudio ({}, {rate} Hz, {channels} ch)",
        sink.as_deref().unwrap_or("default output")
    );
    let mut child = match Command::new(tool("pacat"))
        .args(pacat_args(rate, channels, sink.as_deref()))
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wavplay: {device}: {busy}");
            eprintln!("wavplay: pacat: {e} (install pulseaudio-utils, or stop pulseaudio)");
            return 1;
        }
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let wrote = stdin.write_all(pcm);
    drop(stdin); // EOF: pacat drains what it has and exits
    let status = child.wait();
    if let Err(e) = wrote {
        eprintln!("wavplay: pacat: {e}");
        return 1;
    }
    match status {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            eprintln!("wavplay: pacat: {s}");
            1
        }
        Err(e) => {
            eprintln!("wavplay: pacat: {e}");
            1
        }
    }
}

fn main() {
    let mut device = String::from("/dev/dsp");
    let mut device_named = false;
    let mut tone_hz: Option<f32> = None;
    let mut path: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-d" | "--device" => {
                device = args.next().unwrap_or_else(|| {
                    eprintln!("wavplay: -d needs a device path");
                    exit(2);
                });
                device_named = true;
            }
            "--tone" => {
                tone_hz = Some(440.0);
                if let Some(next) = args.next() {
                    if let Ok(hz) = next.parse::<f32>() {
                        tone_hz = Some(hz);
                    } else {
                        path = Some(next);
                    }
                }
            }
            "-h" | "--help" => {
                eprintln!("usage: wavplay [-d /dev/dspN] (file.wav | --tone [HZ])");
                exit(0);
            }
            other => path = Some(other.to_string()),
        }
    }

    let (mut pcm, rate, channels) = if let Some(hz) = tone_hz {
        (sine_tone(hz, 3.0, 48000), 48000u32, 2u16)
    } else {
        let p = path.unwrap_or_else(|| {
            eprintln!("usage: wavplay [-d /dev/dspN] (file.wav | --tone [HZ])");
            exit(2);
        });
        let f = File::open(&p).unwrap_or_else(|e| {
            eprintln!("wavplay: {p}: {e}");
            exit(1);
        });
        let wav = parse_wav(f).unwrap_or_else(|e| {
            eprintln!("wavplay: {p}: {e}");
            exit(1);
        });
        (wav.data, wav.rate, wav.channels)
    };

    let mut dev = match std::fs::OpenOptions::new().write(true).open(&device) {
        Ok(dev) => dev,
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            // The sound server holds the card: play through it instead.
            let card = if device_named {
                dsp_card(&device)
            } else {
                None
            };
            exit(play_via_pulse(&pcm, rate, channels, card, &device, &e));
        }
        Err(e) => {
            eprintln!("wavplay: {device}: {e}");
            exit(1);
        }
    };
    let fd = dev.as_raw_fd();

    let fmt = ioctl_int(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE, "SETFMT");
    if fmt != AFMT_S16_LE {
        eprintln!("wavplay: device does not accept S16LE");
        exit(1);
    }
    let dev_ch = ioctl_int(fd, SNDCTL_DSP_CHANNELS, channels as i32, "CHANNELS");
    let dev_rate = ioctl_int(fd, SNDCTL_DSP_SPEED, rate as i32, "SPEED");
    if dev_rate as u32 != rate {
        eprintln!(
            "wavplay: note: device runs at {dev_rate} Hz, source is {rate} Hz (will play off-speed)"
        );
    }

    // The kernel path is stereo; duplicate mono into both channels.
    if channels == 1 && dev_ch == 2 {
        let mut st = Vec::with_capacity(pcm.len() * 2);
        for s in pcm.chunks_exact(2) {
            st.extend_from_slice(s);
            st.extend_from_slice(s);
        }
        pcm = st;
    } else if dev_ch == 2 {
        let rem = pcm.len() % 4;
        if rem > 0 {
            pcm.truncate(pcm.len() - rem);
        }
    }

    eprintln!(
        "wavplay: {} -> {device} ({dev_rate} Hz, {dev_ch} ch, {} KiB)",
        if tone_hz.is_some() {
            "test tone"
        } else {
            "wav"
        },
        pcm.len() / 1024
    );

    let mut off = 0;
    while off < pcm.len() {
        match dev.write(&pcm[off..]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(e) => {
                eprintln!("wavplay: write: {e}");
                exit(1);
            }
        }
    }
    unsafe { libc::ioctl(fd, SNDCTL_DSP_SYNC as _, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsp_node_names_its_card() {
        assert_eq!(dsp_card("/dev/dsp"), Some(0));
        assert_eq!(dsp_card("/dev/dsp1"), Some(1));
        assert_eq!(dsp_card("/dev/dsp12"), Some(12));
        assert_eq!(dsp_card("/dev/audio"), None);
        assert_eq!(dsp_card("/dev/dspx"), None);
    }

    #[test]
    fn sink_found_by_alsa_card() {
        let listing = "Sink #0\n\tState: IDLE\n\tName: alsa_output.hw_0_0\n\tProperties:\n\t\talsa.card = \"0\"\n\t\talsa.card_name = \"HDA\"\n\nSink #1\n\tName: analog\n\tProperties:\n\t\talsa.card = \"1\"\n";
        assert_eq!(
            sink_of_card(listing, 0).as_deref(),
            Some("alsa_output.hw_0_0")
        );
        assert_eq!(sink_of_card(listing, 1).as_deref(), Some("analog"));
        assert_eq!(sink_of_card(listing, 2), None);
    }

    #[test]
    fn pacat_gets_the_stream_format() {
        let a = pacat_args(48000, 2, Some("analog"));
        assert!(a.contains(&"--raw".to_string()));
        assert!(a.contains(&"--format=s16le".to_string()));
        assert!(a.contains(&"--rate=48000".to_string()));
        assert!(a.contains(&"--channels=2".to_string()));
        assert!(a.contains(&"--device=analog".to_string()));
        assert!(!pacat_args(44100, 1, None)
            .iter()
            .any(|x| x.starts_with("--device")));
    }
}
