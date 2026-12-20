# Audio: HD Audio driver, NVIDIA HDMI, PulseAudio, and `/dev/dsp`

**English** · [Español](README-audio.es.md)

Eclipse's audio subsystem is a single Intel HD Audio (HDA) driver that covers
every PCI class-0403 controller:

- the PCH's onboard controller (e.g. `00:1f.3` on X299 boards) with its
  analog codec,
- the HDA function of the NVIDIA GPU that drives the monitor (`xx:00.1`).
  Extra GPUs on a dual-board (e.g. a second RTX 2060 SUPER with no display)
  are left unbound, like Linux leaving those HDMI pins without ELD —
  `aplay -l` shows Intel PCH + one HDMI, not two silent NVIDIA cards.
- QEMU's `-device intel-hda -device hda-output`, used to exercise the
  driver in emulation.

## Architecture

```
userspace:  pactl / paplay / mpg123 / aplay / SDL / OpenAL
                 │ libpulse  or  ALSA `type pulse`
PulseAudio ── /run/pulse/native  (system instance, mmap=0 sink on hw:0,0)
                 │
userspace:  wavplay / ffmpeg -f oss
                 │ write(2) + OSS ioctls
/dev/dsp[N] ─ linux-object/src/fs/devfs/dsp.rs   (OSS node, one per controller)
/dev/snd/*  ─ linux-object/src/fs/devfs/snd.rs   (ALSA, Pulse's backend)
                 │ AudioScheme::open_stream  → one stream per open(2)
drivers/src/audio/pipeline/host.rs                (host buffer + SRC, per stream)
                 │ pulled by the fill loop, every 4 ms while the engine runs
drivers/src/audio/pipeline/mixer.rs + volume.rs   (sum of every stream, master gain)
                 │
drivers/src/audio/hda.rs                          (controller + codec + DMA ring: the DAI)
                 │ CORB/RIRB verbs + stream DMA (all polled, no interrupts)
HDA controller (PCI 04:03) ── codec ── pin ── HDMI/DP or analog jack
```

This is Sound Open Firmware's playback pipeline (`host -> src -> mixer ->
volume -> dai`) run in the kernel instead of on a DSP: every client owns a
host buffer, the mixer pulls from all of them at the DAI's pace, and the
DAI -- the HDA stream and its ring -- never sees a client.

- **Controller** (`drivers/src/audio/hda.rs`): CRST reset, codec discovery
  via STATESTS, CORB/RIRB rings with polled responses, one output stream
  over a 256 KiB physically contiguous cyclic ring described by a BDL.
  Progress is derived from the link clock (WALCLK) and capped by the
  position counters.
- **The ring is the DAI's, filled by the kernel** (after Sound Open
  Firmware's `dai-zephyr.c`). No client writes into it. A *fill loop*
  (`HdaInner::fill_ring`, run from every front-end call and from the ALSA
  watchdog timer every 4 ms while the engine runs) keeps the ring
  `FILL_DEPTH` (16 KiB, 85 ms) ahead of the furthest point the engine can
  have reached -- the link clock's play position or the controller's own
  counter, whichever runs ahead (`fill_span`) -- with the mix of every
  active stream, never within `RING_GUARD` of the play position from
  behind. A `SILENCE_AHEAD` band of zeros is kept past the fill point so a
  fill that comes late plays silence rather than a lap-old ring, and a
  fill the engine overtook skips forward (`late fills` in `/proc/gpusnd`):
  the streams' PCM is late, not lost. A fill that mixes nothing (no
  stream has PCM) opens a *gap*: the engine is *not* stopped, it keeps
  cycling over zeros, and is stopped after 5 s of that
  (`DAI_IDLE_STOP_US`, PulseAudio's own idle timeout). Nothing a client
  does -- prepare, drop, pause, close, a rate change -- touches the
  engine; only the idle stop does. Before the DAI model every underrun
  stopped the stream and the next write restarted it -- codec verbs, pin
  sense, HDMI kick -- and an HDMI/DP sink that sees its audio stream
  restart mutes while it re-locks, hundreds of milliseconds on a
  television: a 10 ms hole in the data was heard as a half-second hole in
  the sound. The ring's size is not the latency any more: a client's
  latency is its own buffer (`HOST_BUFFER`, 48 KiB, 256 ms: what the old
  ring offered once the guard was taken off, so nothing a client sees
  changed) plus the fill depth. What the ring has to cover is the
  position *lead* -- QEMU's `intel-hda` fetches for its backend's buffer
  and has been seen 106 KB ahead of the link clock, which with the old
  64 KiB ring left no write window at all (`free = 0` with nothing
  audible queued).
- **Streams** (`drivers/src/audio/pipeline/host.rs`): SOF's host
  component. `AudioScheme::open_stream` hands each `open(2)` of `hw:0,0`
  or `/dev/dsp` a `HostStream` of its own, a full `AudioScheme`: rate,
  buffer, counts, pause, start hold, rewind/forward and reset are all per
  stream, and dropping the handle removes it from the mix. The device's
  own trait implementation is one more stream. Several clients therefore
  play at once through the kernel -- PulseAudio on `hw:0,0` and a bare
  `mpg123` on `/dev/dsp` are mixed in `mix_block` -- and a second open is
  no longer `EBUSY`. The single-client claim the front ends used to
  serialise opens with still exists, for a device whose `open_stream`
  answers `None` (one ring, no mixer); the HDA driver never answers that.
- **Processing components** (`drivers/src/audio/pipeline/`), SOF's
  numerics in Rust, pure and unit-tested without hardware:
  `volume` is SOF's volume component -- Q8.16 gain (`1 << 16` = 0 dB),
  rounded multiply (`(x·g >> 15) + 1 >> 1`, saturated), and a 32 ms linear
  ramp recomputed every 250 µs of audio, so `amixer set Master`, the panel
  slider and mute are fades rather than steps in the waveform. The mixer
  percent is linear amplitude (PulseAudio's cubic curve sits above it).
  `src` is a polyphase FIR sample-rate converter after SOF's SRC and
  libsamplerate's sinc converter: one Kaiser-windowed prototype low-pass
  (256 phases, 16 taps, ~-90 dB stopband, generated by
  `tools/audio-src-coef/generate.py`) indexed at a fractional phase per
  output sample, with the phase step scaled by the ratio on downsampling so
  the cutoff follows the lower Nyquist and nothing aliases. Fixed-point and
  streaming (it keeps the input history a straddling window needs, so a
  chunked stream resamples the same as one buffer). It is **wired into
  every stream as a fixed-rate sink**: the link is always programmed at
  48 kHz (`LINK_RATE`), `set_params` accepts any client rate, and a client
  at another rate is resampled into its stream on the way in. The stream
  holds link frames; only the four numbers the front ends see (free,
  queued, delay, buffer) and the write itself cross into client frames,
  through `accept_client_frames` / `link_to_client_bytes` /
  `client_to_link_bytes`. `free_bytes` reports exactly what `write` will
  accept, and `queued_bytes` is derived from that same figure
  (`client_counts`: `buffer - accept`), so the ALSA node's own `avail =
  buffer_size - queued` equals what `write` takes at every fill level.
  That identity is what keeps PulseAudio alive: its `alsa-sink.c` aborts
  if a write it was just told had room returns 0 (`try_recover`'s EAGAIN
  assert). Three separate ways of losing it each cost the daemon a
  SIGABRT -- converting `queued` independently (off by one to four
  frames near a full buffer), bounding the client's buffer with the
  previous stream's capacity at negotiation time (the buffer holds a
  rate-dependent number of *client* frames, 12288 at 48 kHz and 11289 at
  44.1 kHz, so the ALSA node asks for the capacity *at the requested
  rate*, `AudioScheme::buffer_bytes_at`, before the `set_params` that
  switches), and, back when clients wrote straight into the DMA ring,
  leaving the driver's own silence pad out of `queued` while `write` was
  bounded by it. With the ring the kernel's there is no pad and no third
  case: both counts come out of one function from one occupancy figure,
  by construction, and the host tests check the identity at every fill
  level for every rate with the real converter. A client at 48 kHz takes
  a byte-for-byte path; `/proc/gpusnd` shows `client=.. Hz
  src=passthrough|resampling` per stream. A rate change never touches
  the engine: `set_params` is the stream's prepare (queued PCM dropped, a
  fresh converter), and the link's format is fixed. Letting the daemon
  hand streams to the sink at their native rate (`avoid-resampling` in
  `daemon.conf`) is then one reversible line.
  `mixer` is SOF's mixer component (`mix_n_s16`): it sums several S16LE
  streams into one, accumulating each frame in `i32` and clamping once at the
  end, never pairwise (a pairwise clamp folds a loud stream over a quiet one
  before they cancel). It carries no per-source gain; the master `volume`
  runs on the mix, on its way into the ring. The fill loop is its caller
  (`mix_block`: one `pull` per stream into a shared `i32` accumulator, a
  stream with less than the block contributes silence past what it has).
- **Codec graph**: the widget walk collects every output-capable pin with a
  reachable converter as a *candidate path*. Path choice is scored (digital
  HDMI/DP pin > presence > ELD valid) and — crucially — **re-evaluated at
  every stream start** (`repick_path`), because on NVIDIA GPUs presence/ELD
  only appear on the pins after the display driver pushes the monitor's ELD,
  long after this driver's PCI probe. The re-evaluation is sticky
  (`choose_route`): the current path keeps its place on a tie and is only
  left for a pin that itself reports presence. A `SET_PIN_SENSE` right after
  a stop can read PD=0 on the monitor's own pin for a moment, and scoring
  alone then sent an underrun-triggered restart to the first dead connector
  and the next one back: the same track audible once and silent the next.
  `/proc/gpusnd` counts re-routes (`routing:` line) with the last one.
- **HDMI specifics**: digital converter enable, `SET_CVT_CHAN_COUNT`
  (`0x72d`) + HDMI channel slots, CEA audio infoframe through the pin's
  DIP buffer (reindexed every 8 bytes), and the NVIDIA coherent-DMA
  (snoop) PCI config bits. Path scoring prefers a pin with live
  presence/ELD so an unconnected GPU connector does not steal card 0
  from analog. At stream start the HDA driver re-enables HDMI transmission
  (`kick_hdmi_audio`) and re-runs pin sense (`SET_PIN_SENSE` then
  `GET_PIN_SENSE`) because GOP never enables audio packets.

On boot, `eclipse-boot-sound` plays `/usr/share/eclipse/Eclipse_Awakening.mp3`
(`mpg123` via Pulse, or ALSA card 0 without it). It is **one** service row, with
no `desktop =` and `after = *`: it plays at the end of the boot under any
session (labwc, Xorg) and on a console with no desktop at all. It is
best-effort: with no player or no PCM it exits 0 and is not retried.

The install medium (the ISO) installs no `pulseaudio.service`: its root is
assembled from `LIVE_KEEP`, which carries no `usr/bin`, so the binary never
ships and the row was only ever `exit 127`, twenty times per boot. That is
`LIVE_DROP_SERVICES` in `xtask/src/linux/image.rs`; the QEMU live image, which
does get `usr/bin`, gets the row back.

## The display side (NVIDIA GPUs)

The HDA codec alone is not enough on a GPU: the **display engine** must
transmit audio packets for the head, and the codec pin only reports
presence/ELD once someone writes the ELD. That is the same split Linux
uses (`snd_hda_intel` + `nvidia`/`nouveau`).

Eclipse scans out on the UEFI GOP's boot modeset, and firmware never
enables audio. The console GPU — the one the monitor is on — is not
GSP-booted (SEC2 wedges the bus), so HDMI audio is enabled the **nouveau
way**: BAR0 MMIO on the live GOP modeset (`gf119_sor_hda_eld` /
`gf119_sor_hda_hpd` + GV100 SF_USER GCP unmute), using the UEFI EDID to
build the ELD. No GSP, no `cat /proc/gpustep14`. A GPU that already has
RM attached still uses the nvkms-equivalent RM controls
(`SET_HDMI_ENABLE`, `SET_ELD_AUDIO_CAPS`, `SET_AUDIO_ENABLE`, unmute).

Cards match a typical Linux desktop:

- **card 0** is HDMI when the monitor pin has presence/ELD (PipeWire's
  rule); otherwise the PCH analog codec (ALSA's PCI order).
- **card 1** is the other one. A second NVIDIA HDA with no display is
  not registered.

Watch for `[hdmi-audio]` lines in dmesg (`GOP ... ELD+PD+GCP unmute`
on the console GPU); `[hda]` lines show each codec's candidate paths
with their live presence/ELD state.

## Diagnosing silence: `/proc/gpusnd`

A GPU HDA function that accepts a stream proves nothing — the codec drains the
ring whether or not the display engine puts audio packets on the cable, so the
failure mode is *silence with no error anywhere*. `cat /proc/gpusnd` dumps, per
card, what the hardware is actually doing right now:

```sh
cat /proc/gpusnd
```

- **Controller/stream**: GCAP, STATESTS, the codec address, and the output
  stream descriptor — `SD_CTL` (RUN bit and stream tag), `SD_FMT`, `SD_CBL`,
  and `SD_LPIB` sampled twice 2 ms apart, reported as `ADVANCING` or
  `STALLED`. `STALLED` with RUN set means the DMA engine is not fetching:
  a controller/BDL problem, not a display one.
- **Ring, streams and events**: the `ring:` line says how far ahead of
  the playhead the ring is filled, how many streams are open, and `gap=`
  how long the engine has been idling on silence; one `stream N:` line
  per open follows, with its client rate, whether it resamples, what it
  holds, its state (`started`, `stopped`, `paused`, `start held`) and its
  own `underruns` (pulls that found a started stream empty: that client
  fell behind). The `events` line counts gaps (`drains`: no stream was
  started; `underruns`: a started stream had nothing), `idle stops` (a
  gap that reached 5 s), `stream restarts` (an engine start from stopped:
  the first write after an idle stop) and `late fills` (the engine
  overtook the fill loop: a scheduling hole longer than the fill depth
  plus the silence band). Each `gap:` line places one in its stream.
- **Active path**, read back *from the codec* rather than from what the driver
  believes it wrote: the converter's stream id and format, digital-converter
  enable, power state, and on the pin the OUT_EN bit, presence/ELD-valid from
  `GET_PIN_SENSE`, and EAPD. A converter whose stream id reads back 0 was
  never armed; a pin with `present=0 eld=0` has no live display.
- **Every candidate path** with its live presence/ELD, `<== ACTIVE` marking
  the one in use — this is where a wrong pin choice shows up.
- **`[hdmi-audio]`**: one line per NVIDIA GPU from the last stream-start
  kick. The monitor GPU is enabled via the GOP/BAR0 path (or RM, if GSP
  is up). Extra GPUs with no display are skipped. If the stream is
  `ADVANCING` on a pin that reports present+ELD and the monitor is still
  silent, this block is the remaining suspect.

Play something first — most of the state above only exists while a stream is
running:

```sh
speaker-test -c 2 -t sine &
cat /proc/gpusnd
```

## Userspace API: PulseAudio

The session runs a **system-instance** PulseAudio daemon (`pulseaudio --system`)
on top of ALSA card 0. It is what gives every libpulse and ALSA-`default`
client per-stream volume and format conversion in userspace; the kernel PCM
itself mixes too (one stream per open, see the architecture above), so a
client that opens `hw:0,0` or `/dev/dsp` directly plays alongside the daemon
rather than being refused. (No dmix — it needs SysV IPC, and there is
nothing left for it to do.) The daemon
Pulse mixes in userspace.

- Socket: `unix:/run/pulse/native` (`PULSE_SERVER` is set in eclipse-init, the
  labwc wrapper, `/etc/profile` and labwc `environment`).
- ALSA `default` is the pulse plugin (`/etc/asound.conf`), so `aplay` / `mpg123`
  / SDL with `SDL_AUDIODRIVER=alsa` go through the daemon too (SDL's default
  here is `pulseaudio,alsa`: through the plugin a game re-created its stream on
  every underrun, ~100 times a second, flooding `/tmp/pulseaudio.log`). Direct kernel access is
  `aplay -D eclipse_hw` (fails while Pulse holds the device).
- **The sink's fixed buffer is 60 ms (`fragments=4 fragment_size=2880`), and
  that ceiling is load-bearing.** With `tsched=0` that buffer is the sink's
  latency, and PulseAudio never grants a client less: `fix_playback_buffer_attr`
  raises `tlength` to `sink_latency + 2*minreq`. At the old 4 x 12000 B (250 ms)
  a client asking for 93 ms was answered with 261 ms, and a client arriving
  through the ALSA pulse plugin then saw more writable space than the ALSA
  buffer it had sized itself: alsa-lib reads `avail > buffer_size` as an xrun,
  the application re-prepares, and `pulse_prepare` disconnects the stream and
  creates a new one. `make qemu` (`intel-hda` -> `audiodev alsa`) span that loop
  **~60 times a second**; each turn takes the sink and writes ~25 log lines, so
  Firefox, `mpg123` and everything else on the machine went silent while QEMU
  played. Measured on Moebius's hardware: 1500 log lines a second before,
  30 lines flat after. `system_pa_sink_buffer_stays_under_what_a_client_asks_for`
  keeps the budget under 80 ms.
- The ALSA sink is `mmap=0 tsched=0`: this kernel's PCM is RW-interleaved +
`SYNC_PTR` only. Period wakeups come from the poll timer (~4 ms). After a
track ends, a kernel watchdog keeps reading LPIB so the cyclic DMA ring
cannot loop the last fragment. `module-suspend-on-idle` is deliberately NOT
loaded: a suspended sink was not being resumed when a new stream attached
(the resume runs in the sink IO thread), so every later play went silent.
The sink stays IDLE with the PCM open instead.
- **The kernel resamples, not the daemon.** `daemon.conf` sets
  `avoid-resampling = yes` with `default-sample-rate = 48000` and no
  `alternate-sample-rate`. The kernel is a fixed-rate sink (see the
  processing components above): the HDA link always runs at 48 kHz, `hw:0,0`
  accepts any client rate and converts it into the client's stream with
  `pipeline::src` (~-90 dB), and a rate change is that stream's own prepare
  and never touches the engine, so it never re-locks an HDMI/DP sink. `avoid-resampling` therefore
  hands a lone stream to the sink at its native rate -- 44.1 kHz for most
  music -- instead of resampling it in userspace with speex; the daemon only
  resamples when two streams at different rates play at once, to
  `default-sample-rate`. `alternate-sample-rate` stays unset: that is the
  old way of following a rate, by reprogramming the link, which is exactly
  the re-lock mute this avoids. The daemon's own resampler, for the
  two-streams case, is `speex-float-5` (speex's high-quality tier). To fall
  back to the daemon resampling everything, `avoid-resampling = no` is the
  one line: the kernel side is then passthrough, byte-identical to before.
  What to look at in `/proc/gpusnd` with a 44.1 kHz track playing: the
  daemon's `stream N:` line reads `client=44100 Hz src=resampling`, and
  switching tracks leaves `stream restarts` where it was.
- A bare `mpg123 file.mp3` may play through `/dev/dsp` rather than the
  daemon. mpg123 1.3x has no config file at all, so with no `-o` libout123
  walks its built-in driver list and takes the first module that both loads
  AND opens -- and the OSS one is in that list. With the kernel mixing, that
  open is served (a stream of its own, mixed with the daemon's) and plays;
  it just bypasses the daemon's per-stream volume. `mpg123 -o alsa` goes
  through `/etc/asound.conf` and the pulse plugin as before. (When the
  kernel PCM was single-client, `/dev/dsp` answered `EBUSY` while the
  daemon held the card and that refusal was what sent mpg123 on to the
  daemon; before the claim existed, OSS won the list, put a second writer
  into Pulse's ring and played silent.)
- OpenAL (`ALSOFT_DRIVERS=pulse,alsa`) talks native libpulse. PI-futexes are
  implemented, so `pa_mutex_new()` no longer aborts.

```sh
pactl info
pactl list sinks short
pactl set-sink-volume @DEFAULT_SINK@ 50%
paplay music.wav          # PCM; MP3 still goes through mpg123 → ALSA → Pulse
speaker-test -c 2 -t sine # ALSA default → Pulse
```

`module-native-protocol-unix` **must** carry `auth-cookie-enabled=0`. Without
it the module loads-or-creates a cookie under a path the `pulse` account
cannot write, fails to initialise, and the daemon runs on with **no socket**:
alive, owning the cards, refusing every client (`Connection refused` from the
pulse plugin). xtask only rewrites configs carrying
its `# eclipse-generated` marker, so an older `system.pa` used to survive
every rebuild in that state; it now moves such a file aside (`system.pa.bak`),
always ships the canonical script as `/etc/pulse/system.pa.eclipse`, and
`eclipse-pulseaudio` starts from that copy (`pulseaudio -n --file=`) whenever
the config in place lacks the key. `audio-probe` checks the line directly.

`system.pa` loads `module-native-protocol-unix` **before** the ALSA sinks.
`module-alsa-sink` touches hardware, and a card whose load wedges leaves the
daemon alive, owning that PCM, with the socket module never reached: every
client gets `Connection refused` (ALSA `default` is the pulse plugin). With
the socket first, that costs one sink instead of the whole daemon, and
`pactl list sinks` still names the card that did not come up. `audio-probe`
reports a live daemon with no socket as its own failure.

The daemon is an eclipse-init `respawn` service (`pulseaudio.service` →
`/usr/local/bin/eclipse-pulseaudio`). Logs: `/tmp/pulseaudio.log`. A ~150 ms
exit is a startup abort (`--system` could not chown `/var/run/pulse` /
`/var/lib/pulse`, or `XDG_RUNTIME_DIR` was still `/run/user/0` after the
drop to user `pulse`); those directories are ramfs and the wrapper unsets
`XDG_RUNTIME_DIR` before exec.

## Userspace API: ALSA (`/dev/snd/*`)

System sound is mixed by PulseAudio; the kernel side is still the native ALSA
ABI: one `controlC<card>` + `pcmC<card>D0p` pair per HDA controller
(`linux-object/src/fs/devfs/snd.rs`), in the same card order as `/dev/dsp<N>`.
It implements what alsa-lib's `hw` plugin (and Pulse's `module-alsa-sink`)
needs in RW-interleaved mode — `HW_REFINE`/`HW_PARAMS` (constrained to
S16LE stereo at the HDA rate set), `SW_PARAMS`, `PREPARE`, `WRITEI_FRAMES`,
`DRAIN`/`DROP`, `PAUSE` (stops DMA, keeps the ring), `REWIND`/`FORWARD`
(silence the dropped range), `STATUS`, `DELAY` and `SYNC_PTR` (the
status/control pages are not mmap-able; alsa-lib falls back to `SYNC_PTR`
automatically).

The stream state machine follows `sound/core/pcm_native.c`:

- `PREPARE` arms the driver's start hold (`AudioScheme::set_start_hold`):
  writes queue into the ring and the engine starts once `start_threshold`
  frames are queued (alsa-lib's default is 1, aplay uses a period) or on an
  explicit `START` (PulseAudio sets the threshold to the boundary). `START`
  needs PREPARED and data (`EBADFD` / `EPIPE` otherwise).
- The ring running dry on a RUNNING stream is an underrun once `avail`
  reaches `stop_threshold` (the buffer size by default): `writei`, `DELAY`
  and `HWSYNC` answer `EPIPE`, `poll()` raises `POLLERR|POLLOUT`, and
  `PREPARE` recovers. A `stop_threshold` at the boundary keeps the stream
  free-running (the HDA engine stops itself and the next write restarts it
  seamlessly), which is also what a stall with the ring still full reports
  after a whole buffer's worth of time.
- `HW_PARAMS` (OPEN/SETUP/PREPARED only), `HW_FREE` (SETUP/PREPARED),
  `PREPARE` (not OPEN, RUNNING or DRAINING), `DROP` (not OPEN) and `PAUSE`
  (pause RUNNING, resume PAUSED) refuse other states with `EBADFD`, as Linux
  does. `SW_PARAMS` validates like `snd_pcm_sw_params` (`avail_min` 0,
  a bad `tstamp_mode`, an oversized `silence_threshold` are `EINVAL`), keeps
  every field for readback and reports the kernel's boundary rather than
  taking the client's.
- The control node also answers `TLV_READ` (`ENXIO`, no dB scale),
  `HWDEP_NEXT_DEVICE`/`RAWMIDI_NEXT_DEVICE` (none) and `POWER_STATE` (D0).

`/etc/asound.conf` (written by xtask) sets `default` to the **PulseAudio
plugin** when `pulseaudio` and the ALSA pulse plugin (`libasound2-plugins`) are in the image, so
mpg123/`aplay` multiplex through the daemon. The kernel PCM remains
`eclipse_hw` (`hw:0,0`) for Pulse's own ALSA sink. Format conversion is still
available as `aplay -D plug`. Without Pulse in the image, `default` is `hw:0,0`,
and the kernel mixes its opens. Card 0 is the preferred playback device (HDMI/DP
with a live display outranks analog jacks); the remaining controllers follow
in PCI probe order:

```sh
aplay -l                      # list cards
aplay music.wav               # default = Pulse → hw:0,0 (usually HDMI, S16LE stereo)
aplay -D plug music.wav       # convert format/rate in userspace (via Pulse)
aplay -D eclipse_hw music.wav # kernel PCM directly (busy if Pulse is up)
speaker-test -c 2 -t sine
pactl set-sink-volume @DEFAULT_SINK@ 50%
amixer set Master 50%         # Pulse ctl, or kernel Master if Pulse is down
amixer set Master mute
```

`libasound2t64`, `libasound2-plugins`, `alsa-utils`, `pulseaudio`,
`pulseaudio-utils`, `libpulse0` and `mpg123` are baked into the rootfs package
set (`DESKTOP_UBUNTU` in `xtask/src/linux/apt_rootfs.rs`); anything missing can be added at runtime with
`apt-get install`. Each card exposes a simple **Master** mixer (`amixer set Master 50%`,
`amixer set Master mute`) on the kernel node; with Pulse running, lunarbar and
`pactl` adjust the sink volume instead.

Card 0 is the preferred playback device — HDMI/DP with a live display outranks
analog jacks — so `aplay` and `amixer` without `-c` hit the monitor speakers.

### hw_params negotiation (and how to test it without hardware)

alsa-lib does not hand the kernel a finished configuration. It narrows one
parameter at a time (`snd_pcm_hw_params_choose`), calling `HW_REFINE` after
every step and expecting the kernel to derive the dependent parameters — most
clients, `speaker-test` and `aplay` included, only ever set `period_time` and
`buffer_time` and let the frame counts fall out. So the refine implements
Linux-style constraint propagation, iterated to a fixed point:

```
frame_bits   = sample_bits × channels          (= 32, S16LE stereo)
period_bytes = period_size × 4
buffer_bytes = buffer_size × 4
buffer_size ≈ period_size × periods            (see below)
period_time  = period_size × 1e6 / rate
buffer_time  = buffer_size × 1e6 / rate
```

Two properties of that arithmetic are load-bearing, and both were bugs first:

* **The time↔size directions must be exact inverses.** A size of N frames owns
  the half-open time cell `[N/rate, (N+1)/rate)`. If one direction rounds a
  time up to a size and the other rounds that size back to a *different* time,
  the interval empties and hw_params fails with EINVAL — which is how 0.5 s at
  11.025 kHz (5512.5 frames) got rejected.
* **`buffer_size = period_size × periods` is approximate here.** The DMA ring
  is continuous, not carved into period segments, so a buffer that is not a
  whole number of periods plays fine. Demanding the exact multiple rejects
  ordinary requests: 0.5 s at 44.1 kHz is 22050 frames while four 125 ms
  periods are 22048. The refine carries a period of slack and `install` picks
  the exactly-coherent triple at the end.

`tools/alsa-hwparams-sim/run.sh` exercises all of this with no hardware and no
QEMU. It **extracts** the refine/install code from `snd.rs` at run time (so it
always tests what ships) and drives it with a faithful replay of alsa-lib's
negotiation across 23 scenarios — every supported rate, low latency, oversized
buffers, explicit period/periods. Exit code 0 means every scenario negotiated a
coherent configuration. Run it after touching the refine.

A rejected configuration logs the offending parameter and the full interval
state (`[snd] hw_params rejected: …`, budgeted to 8 lines a boot), so a bare
EINVAL in userspace can still be traced to the constraint that caused it.

## Userspace API: `/dev/dsp` (OSS)

One node per controller in the same order as `/dev/snd`: `/dev/dsp` is card 0
(preferred HDMI/DP when a display is live), `/dev/dsp1`, `/dev/dsp2`, … for
the rest, each with a `/dev/audio<N>` twin (Sun defaults: µ-law, 8 kHz,
mono) and a `/dev/mixer<N>`. The node follows Linux's `snd-pcm-oss`
(`sound/core/oss/pcm_oss.c`), so a program written for a Linux `/dev/dsp`
behaves the same here:

- **Formats** (`SNDCTL_DSP_SETFMT`/`GETFMTS`): µ-law, A-law, U8, S8,
  S16 LE/BE, U16 LE/BE, S24 packed / in 32 bits (LE/BE), S32 LE/BE, float.
  The ring carries S16LE stereo; the node converts on the way in and
  duplicates mono onto both channels. An unknown format is answered with
  `AFMT_U8`, as on Linux.
- **Rate** (`SPEED`, `SOUND_PCM_READ_RATE`): clamped to 1000..192000 and
  snapped to the nearest rate the HDA stream format encodes (8000, 11025,
  16000, 22050, 32000, 44100, 48000, 88200, 96000, 176400, 192000); the ioctl
  hands back the rate in effect. Linux would resample to the exact request;
  every real client reads the granted value back.
- **Fragments** (`SETFRAGMENT`, `SUBDIVIDE`, `GETBLKSIZE`, `GETOSPACE`,
  `GETOPTR`, `GETODELAY`): Linux's `snd_pcm_oss_period_size` algorithm with
  the ring as the slave constraint. By default a 48 kHz S16LE stereo client
  gets 8 fragments of 4096 bytes; `SETFRAGMENT` (once per open, as on Linux)
  picks the size and count, and a write never queues past
  `fragments × fragsize`, so the latency a client asks for is the latency it
  gets. `GETOSPACE.bytes`, `GETODELAY` and `GETOPTR` are in the client's
  bytes.
- **Triggers** (`SETTRIGGER`/`GETTRIGGER`, `DSP_CAP_TRIGGER`): clearing
  `PCM_ENABLE_OUTPUT` drops what is queued and holds the stream; writes then
  fill the buffer and nothing plays until the bit is set again (the "fill,
  then start" idiom). The hold is a driver primitive
  (`AudioScheme::set_start_hold`) and dies with the fd.
- **Writes**: whole frames go to the device, a trailing partial frame is
  kept for the next write. Blocking writes retry against the ring (bounded);
  with `O_NONBLOCK` or after `SNDCTL_DSP_NONBLOCK` a write returns what fit
  or `EAGAIN`. Underruns never surface: the driver restarts the stream on
  the next write, exactly as Linux's emulation re-prepares on `EPIPE`.
  `poll(2)` reports writable while the stream is stopped or once a whole
  fragment fits.
- **The rest**: `SYNC` (drain, then the next write re-prepares), `POST`,
  `RESET`, `GETCAPS` (revision 1, `REALTIME`, `TRIGGER`; no mmap, no
  duplex), `OSS_GETVERSION` (3.8.1a), `SOUND_PCM_READ_BITS/CHANNELS`,
  `SETSYNCRO`/`PROFILE` (accepted), `SETDUPLEX` and the `FILTER` pair
  (`EIO`), `GETISPACE`/`GETIPTR`/`MAPINBUF`/`MAPOUTBUF` (`EINVAL`).
  Anything else, including a stray `TCGETS`, is `EINVAL` as on Linux.
  `read(2)` is `ENXIO`; an `O_RDONLY` open is `EINVAL` (no capture).

The one deliberate difference: a fresh `/dev/dsp` is 48 kHz S16LE stereo
rather than Linux's 8 kHz U8 mono, so `cat music.raw > /dev/dsp` plays a
modern raw file. Only `cat` can tell; `/dev/audio` keeps the µ-law defaults.

`/dev/mixer<N>` follows `snd-mixer-oss`: `SOUND_MIXER_READ/WRITE_VOLUME` and
`_PCM` both drive the card's one gain (`Master`; HDMI/DP has no analog
volume, the driver scales S16LE), a channel written as 0 is muted,
`DEVMASK`/`STEREODEVS` list those two, `RECSRC`/`RECMASK`/`CAPS` are 0 and
`SOUND_MIXER_INFO` names the card. `aumix`, `ossmix` and mpv's OSS volume
control land here.

`/dev/dsp<N>` and `/dev/snd/pcmC<N>D0p` are two front ends onto the same
card, and every open of either is a stream of its own, mixed in the kernel:
`wavplay` on `/dev/dsp` plays while PulseAudio holds `hw:0,0`. (On a device
whose driver does not answer `open_stream`, the two nodes fall back to one
shared single-client claim and whichever opens second gets `EBUSY`, as on
Linux with one substream behind both nodes; the HDA driver never takes that
path.)

## Testing

```sh
wavplay --tone                 # 440 Hz sine, 3 s, /dev/dsp (card 0)
wavplay --tone 880             # another frequency
wavplay -d /dev/dsp1 --tone    # next codec (often analog)
wavplay file.wav               # 16-bit PCM WAV (mono is upmixed)
aplay -l                       # ALSA cards (needs /usr/share/alsa/alsa.conf)
aplay music.wav                # default = Pulse → hw:0,0
pactl info                     # PulseAudio daemon
pactl set-sink-volume @DEFAULT_SINK@ 80%
amixer set Master 80%          # Pulse ctl, or kernel Master if Pulse is down
```

`tools/wavplay` is a static musl binary installed into the rootfs by xtask.
`aplay`/`amixer`/`mpg123` talk to `/dev/snd` through alsa-lib (and, with Pulse
up, through the pulse plugin); QEMU boots the live initramfs, which must
include `usr/share/alsa` (the `hw` plugin lives in `alsa.conf`) and
`usr/bin/pulseaudio`. OSS (`wavplay` → `/dev/dsp`) does not need that file
and bypasses Pulse.

`HW_REFINE` returning `EINVAL` during `aplay`/`mpg123` is normal: alsa-lib
probes unsupported format/period combinations that way. A real failure prints
`Unable to set hw params` / `cannot set hw params` in the client. Rebuild the
kernel after changing `snd.rs`, and the rootfs after changing `/etc/asound.conf`.

`make qemu` attaches Intel HD Audio automatically (`-device intel-hda` +
`hda-output`). The host backend is picked from whatever QEMU supports —
pipewire, then PulseAudio, then ALSA. The `/usr/local` QEMU build in PATH
often has none of those; in that case the run uses `/usr/bin/qemu-system-x86_64`
so you can hear the guest. Override with `AUDIODEV=wav` (PCM to
`/tmp/eclipse-qemu.wav`) or `AUDIO=off` (codec present, host silent).

## Known limits

- Playback only (no capture), stereo only, S16LE only at the kernel PCM.
  PulseAudio resamples other formats in userspace.
- Several clients play at once, through PulseAudio or directly: every open
  of `hw:0,0` and `/dev/dsp` is a stream mixed in the kernel. There is no
  per-stream volume at the kernel (the one `Master` gain is applied to the
  mix); PulseAudio's per-stream volume is the daemon's.
- `/dev/snd/timer` samples the registry node's PCM state, which no
  client-of-a-stream drives, so an ALSA timer bound to `hw:0,0` does not
  tick for a client's stream. Nothing in the image uses one (`dmix` would,
  and there is nothing left for it to do).
- Volume is software PCM scaling (no analog AMP programming), ramped over
  32 ms of audio; already-queued ring contents are not retroactively gained
  — the new level applies from the next `write`, so with PulseAudio's
  60 ms sink buffer it is heard that much later. Pulse sink
  volume applies to mixed output.
- A stream's PCM is mixed into the ring up to `FILL_DEPTH` (85 ms) plus
  the position lead ahead of the playhead, so a client's hardware pointer
  runs that far ahead of what is audible; `DELAY`/`GETODELAY` report the
  difference. A stall of the fill loop longer than the depth plus the
  silence band delays the streams rather than dropping their PCM (`late
  fills` in `/proc/gpusnd`).
- The DP audio path uses the same ELD/enable controls but has not been
  exercised; DP-MST audio (device entries > 0) is not implemented.
- The HDMI/DP unmute is re-sent at every digital stream start (GOP never
  enables audio packets). A monitor hot-plugged after boot gets ELD/PD when
  playback starts.
- The audio path never boots the console GPU's GSP (a `write(2)` to
  `/dev/snd` must not hang the machine). HDMI on that GPU uses the GOP/BAR0
  path instead; `/proc/gpusnd` shows `GOP ... ELD+PD+GCP unmute`.
- ALSA card 0 prefers a *live* HDMI/DP pin (presence/ELD). A dead NVIDIA pin
  does not outrank the PCH analog codec. A second GPU with no monitor is not
  registered as a sound card.
