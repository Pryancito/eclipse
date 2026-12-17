# eshell: the channel between Eclipse machines

`eshell taller-rtx` opens a terminal on another Eclipse machine on the local
network; `eshell taller-rtx -- command` runs one command and returns its
output; `eshell --wayland taller-rtx` brings its desktop into a window.
With no terminal in front (`echo ls | eshell taller-rtx`), the other
side reads what comes as a script. `~.` right after Enter cuts the session
from this end, as in ssh. All the cryptography is CNSA 2.0: ML-KEM-1024, ML-DSA-87, SHA-384
and AES-256. OpenSSH stays in the image for machines that are not Eclipse
([README-desktop](README-desktop.en.md#ssh-openssh)); it cannot be CNSA 2.0.

Spanish: [eshell.md](eshell.md).

Code: `tools/lunarbar/src/eshell.rs` (protocol) and
`tools/lunarbar/src/eshell/` (server, client, terminal). The server is
`lunarpanel --eshell-servidor` (service `eshell`, off by default); the
client is `lunarpanel --eshell` behind the wrapper `/usr/local/bin/eshell`.

## Threat model

### What it protects

- **Who comes in**: only a **known** machine (`/etc/eclipse/conocidas`)
  that the owner marked **"may come in"** (`/etc/eclipse/entran`), proven
  by its ML-DSA-87 root. Taking the mark off cuts its sessions at once.
- **Who is spoken to**: the client goes on only if the other machine is the
  known fingerprint it asked for; a host that spoofs its IP or name does
  not have its root.
- **What travels**: confidentiality and integrity of every byte, also
  against a future quantum computer that recorded the traffic today.
- **The past**: one ephemeral ML-KEM-1024 key per session; stealing both
  machines' keys later does not decrypt what was recorded (forward secrecy).

### Against whom

| Attacker | Can | Stopped by |
|---|---|---|
| Someone on the local network (read, change, inject, replay) | see and touch packets | ML-KEM-1024 ×3, ML-DSA-87 signatures over the whole transcript, AES-256-GCM with a counter |
| An Eclipse machine not known, or known without "may come in" | complete the handshake | the server checks the lists before opening anything |
| Whoever stole an old signing key | sign as that machine | serial lower than the one seen: revoked; expired aval: out |
| Whoever records today to decrypt with a quantum computer | keep the traffic | the whole exchange is post-quantum, no X25519 to depend on |
| Flooding (connections, half handshakes, sessions) | spend CPU and memory, fill the record | 10 s for the whole handshake and 10 more to ask what to open, 8 handshakes at once and 2 per address, 8 sessions, 2 per machine, 30 min idle, frames of 64 KiB at most, one failed handshake recorded every 10 s at most |
| Whoever sets the clock back (fake NTP) | pass an expired aval as current | with the clock before 2026 eshell does not handshake; the highest signing serial seen still holds |
| Replaying a recorded session | resend it | both sides' nonces and the ephemeral key: another transcript, other keys |

### What it does not protect

- **A machine already compromised**: root on either end reads the terminal
  in the clear. eshell does not isolate root from itself.
- **Randomness**: the keys are as unpredictable as `/dev/urandom`
  (in the kernel, NIST's CTR_DRBG with AES-256; RDSEED/RDRAND where present).
- **Hiding that there is traffic**: who talks to whom, when and how much is
  visible on the network.
- **Library bugs**: RustCrypto's are used (`ml-kem`, `ml-dsa`, `sha2`,
  `hkdf`, `aes-gcm`); the tests cross them with another implementation
  (OpenSSL through Python's `cryptography`,
  `tools/lunarbar/tests/eshell_par.py`): an OpenSSL client against the Rust
  server and a Rust client against an OpenSSL server that changes keys
  midway. Without python3 and `cryptography` ≥ 46 those two tests are
  skipped and say so.
- **Timing side channels** in ML-KEM/ML-DSA/AES beyond what those libraries
  give (software AES is constant time in `aes`).

## Protocol `eshell-1`

TCP 5381. Each frame: length (u32, big endian) and content. A three-message
handshake, Noise KK pattern with an ephemeral key, with KEM instead of DH:

```
A (client)                                       B (server)
1 HELLO    "ESH" 1 | fingerprint A | fingerprint B | nA (32) | ekE (1568)
           | credential A                              ─────▶
2 ANSWER   "ESH" 1 | nB (32) | credential B
           | ctE = Encaps(ekE)        → sE
           | ctA = Encaps(cifrado A)  → sA
           | signature B (ML-DSA-87, h₂)        ◀─────
3 FINISH   ctB = Encaps(cifrado B)    → sB
           | signature A (ML-DSA-87, h₃)           ─────▶
```

- **Credential**: public root (2592 bytes), signing aval and encryption aval
  ([`llaves`](../tools/lunarbar/src/llaves.rs)). Checked: SHA-384 of the
  root = the fingerprint; both avales signed by that root, for the right
  use, current; signing serial no lower than the highest the beacon saw.
- **Transcript**: `h` = SHA-384 of `"eshell-1"` and of each part as it
  travelled, in order, each preceded by its length: message 1, message 2
  without the signature, B's signature, and `ctB`. `h₂` is the value after
  message 2 without the signature; `h₃`, after `ctB`.
- **Signatures**: with the signing key of its aval, over
  `"eshell-1 firma B\n" ‖ h₂` and `"eshell-1 firma A\n" ‖ h₃`. The prefixes
  differ from the beacon's (`eclipse-faro-5`) and the avales'
  (`eclipse-aval-1`).
- **Keys**: `prk = HKDF-Extract(salt = h₃, sE ‖ sA ‖ sB)`; 48-byte traffic
  secrets `HKDF-Expand(prk, "eshell-1 a>b" | "eshell-1 b>a")`. Each gives
  its AES-256 key (`"clave"`) and the next secret (`"siguiente"`).
- **Records**: AES-256-GCM, nonce = 4 zero bytes ‖ 64-bit counter, never
  repeated; associated data = the length. Content: type (1 byte) and data.
  Types: `ABRE` (1), `RESPUESTA` (2), `DATOS` (3), `ERROR` (4), `TAMAÑO`
  (5), `FIN` (6), `NUEVA_CLAVE` (7).
- **New key**: every 1 GiB, 2²⁰ records or 1 h, the sender sends
  `NUEVA_CLAVE` and moves to the next secret; the counter goes back to 0.
- **Version**: if B does not speak A's version it answers `"ESH?"` and its
  own, and closes; A says which one each speaks.

A failure in the handshake closes the connection without telling the other
side why; the record does say it. After the handshake, inside the encrypted
channel, A asks with `ABRE` for a terminal (mode 0), a command (1) or the
screen (2, `eshell --wayland`) and B answers `RESPUESTA`: 0 if
it may come in, or why not (1 not known, 2 without "may come in", 3
sessions full, 4 could not open, 5 no screen offered: a minimal Eclipse
without Wayland). Only one who has proven who
it is gets to learn that.

## The screen: `eshell --wayland`

`eshell --wayland taller-rtx` opens the other machine's desktop in a window
and lends it this keyboard and mouse; without `--wayland`, eshell is a
console, like ssh. It goes over the same channel with the same permission:
the other machine must know you and have you marked "may come in". The other
side is not asked to accept. A minimal Eclipse (no Wayland) answers "no
screen offered".

- **On the other side**: the server looks for the desktop in
  `/run/user/<uid>/wayland-N` (root's first) and starts
  `lunarpanel --eshell-pantalla` there, which captures the output with
  `ext-image-copy-capture` (labwc ≥ 0.9) or, failing that,
  `wlr-screencopy`, and types with `zwp_virtual_keyboard_v1` and
  `wlr-virtual-pointer`. The keyboard gets this side's keymap.
- **Over the channel**: only the zones that change (64 px tiles inside the
  damage the compositor reports, at most 64 per frame), in BGRA compressed
  with LZ4. The next frame leaves once the viewer has painted the previous
  one, so a slow network gives fewer frames, not lag.
- **The viewer**: a plain Wayland window, the screen fitted under a bar with
  name, fingerprint, output, scale, frames per second and Mb/s. A click lends
  the keyboard; Ctrl+Alt+End gives it back; F11 toggles full screen. Losing
  focus releases any held keys. Closing the window ends the session.
- **Not yet**: GPU video (NVENC H.264/AV1), clipboard, sound, several
  screens (the first output goes) and asking the other side for permission.

Messages inside `DATOS` (1-byte type, 32-bit length, content): `Salida`,
`Zona`, `Cuadro`, `Aviso` and `Teclado` from B to A; `Tecla`, `Mods`,
`Puntero`, `Boton`, `Rueda` and `Listo` from A to B. Sizes are checked (side
≤ 8192, zone inside the output, LZ4 giving exactly the stated size) before
any memory is touched.

## Record

`/var/log/eshell.log`, one tab-separated line per event, with time, event
(`entra`, `sale`, `rechazada`, `cortada`), name, fingerprint, IP and the
reason or the duration; only root reads it. `lunarmon` shows it in the
ACCESS tab (`lunarmon --accesos`) with the open sessions
(`/run/eclipse/eshell`).
