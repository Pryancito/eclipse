//! Where the kernel's random bytes come from.
//!
//! [`fill_random`] is the only source in the tree. It feeds `/dev/random` and
//! `/dev/urandom`, `getrandom(2)`, `zx_cprng_draw`, FreeBSD's `kern.arandom`,
//! the UUID and boot id in `/proc/sys/kernel/random/`, the sixteen
//! `AT_RANDOM` bytes that glibc turns into every process's stack canary and
//! pointer guard, and every key user space makes (the machine identity in
//! `~/.e-keys` among them).
//!
//! ## What it was
//!
//! First a constant-seeded congruential generator, then splitmix64 over one
//! global counter seeded from the boot timer, with RDRAND XORed over the
//! output where the machine had it. splitmix64's mixer is a bijection, so one
//! 8-byte output gave the counter, and the counter gave every output before
//! and after: on aarch64, riscv64 and any x86 VM that masks RDRAND, a peer
//! that saw 32 bytes of a challenge nonce could compute the seeds of keys made
//! before and after it.
//!
//! ## What it is
//!
//! What CNSA 2.0 and NIST SP 800-90A allow: a 256-bit key that SHA-512
//! conditions what is gathered into, and for each request a **CTR_DRBG with
//! AES-256** ([`super::drbg`]) seeded from that key and thrown away after.
//! With **fast key erasure**: each request turns the key into its seed and a
//! new key, and the old key is gone, so nothing read now says anything about
//! bytes handed out before or after. The key is the only state, and it is
//! never handed out.
//!
//! It was ChaCha20 until December 2026, which is as good a generator and not
//! one of NIST's. Nobody has validated this one (FIPS 140-3 and ESV are
//! certificates, not algorithms): what it has is the algorithms, checked
//! against NIST's vectors.
//!
//! What goes into the key ([`absorb`]):
//!
//! * On first use, everything this kernel has that differs between boots:
//!   RDSEED and RDRAND where the CPU has them, the monotonic and wall clocks,
//!   timing jitter (the low bits of the TSC or the clock around work whose
//!   length varies), stack and static addresses.
//! * On every request, the clock and, where there is one, a hardware word.
//!   Small requests are handed out of a larger one made ahead ([`ready`]).
//! * Whatever user space writes to `/dev/random` or `/dev/urandom`
//!   ([`add_entropy`]), as Linux does: a seed saved at shutdown and written
//!   back at boot, or `rngd`.
//!
//! On a machine with no hardware source the first bytes are only as
//! unpredictable as its clocks at boot. That is the floor, and it is no
//! longer a floor that one output gives away.
//!
//! The state is four atomic words, not a lock: this is called from places
//! (the loader, interrupt paths) where a spinning lock could deadlock.
//! Every request takes a unique nonce from a counter, so two CPUs drawing
//! at once never get the same bytes even under the same key, and updates
//! are XORed in, so a concurrent update is combined rather than lost.

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use super::drbg::{CtrDrbg, MAX_REQUEST, SEED};
use ready::{Ready, SMALL};
use sha2::{Digest, Sha512};
use zeroize::Zeroizing;

mod ready;

/// What a hash is for, as its first bytes: no two uses share an input.
const TAG_NEXT: &[u8; 8] = b"nextkey\0";
const TAG_SEED: &[u8; 8] = b"seed\0\0\0\0";
const TAG_ABSORB: &[u8; 8] = b"absorb\0\0";
const TAG_FOLD: &[u8; 8] = b"fold\0\0\0\0";

/// SHA-512 of `tag` and `parts`. Every part but the last has a fixed length,
/// so two different inputs never read the same.
///
/// `parts` may be the key, so what the hasher buffered of them is written
/// over before it goes. What `sha2` itself leaves on the stack while it
/// compresses is out of reach.
fn hash(tag: &[u8; 8], parts: &[&[u8]]) -> Zeroizing<[u8; 64]> {
    let mut h = Sha512::new();
    h.update(tag);
    for p in parts {
        h.update(p);
    }
    let mut out = Zeroizing::new([0u8; 64]);
    h.finalize_into_reset((&mut *out).into());
    // One byte short of a block, so it stays in the buffer.
    h.update([0u8; 127]);
    core::hint::black_box(&h);
    out
}

/// The generator: its key in four atomic words, a request counter,
/// and whether it has been seeded.
pub struct Crng {
    key: [AtomicU64; 4],
    requests: AtomicU64,
    /// How many times user space has contributed.
    epoch: AtomicU64,
    /// 0 = never seeded, 1 = seeded.
    seeded: AtomicU8,
}

impl Default for Crng {
    fn default() -> Self {
        Self::new()
    }
}

impl Crng {
    pub const fn new() -> Self {
        Crng {
            key: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            requests: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            seeded: AtomicU8::new(0),
        }
    }

    fn snapshot(&self) -> Zeroizing<[u8; 32]> {
        let mut k = Zeroizing::new([0u8; 32]);
        for (i, w) in self.key.iter().enumerate() {
            k[8 * i..8 * i + 8].copy_from_slice(&w.load(Ordering::Relaxed).to_le_bytes());
        }
        k
    }

    /// XORs `d` into the key, word by word: an update made by another CPU
    /// at the same time is combined with this one, never overwritten.
    fn xor_in(&self, d: &[u8; 32]) {
        for (i, w) in self.key.iter().enumerate() {
            let mut b = [0u8; 8];
            b.copy_from_slice(&d[8 * i..8 * i + 8]);
            w.fetch_xor(u64::from_le_bytes(b), Ordering::Relaxed);
        }
    }

    /// Replaces the key `old` (as read) with `new`, by XORing in the
    /// difference.
    fn replace(&self, old: &[u8; 32], new: &[u8]) {
        let mut d = Zeroizing::new([0u8; 32]);
        for i in 0..32 {
            d[i] = old[i] ^ new[i];
        }
        self.xor_in(&d);
    }

    /// Mixes `data` into the key: the hash of `data` is XORed into it, and
    /// the key replaced by the hash of itself. Anything in `data` an
    /// attacker does not know makes the key unknown to them; anything they
    /// do know changes nothing.
    pub fn absorb(&self, data: &[u8]) {
        let mut d = Zeroizing::new([0u8; 32]);
        d.copy_from_slice(&hash(TAG_FOLD, &[data])[..32]);
        self.xor_in(&d);
        let old = self.snapshot();
        self.replace(&old, &hash(TAG_ABSORB, &[&*old])[..32]);
    }

    /// [`Self::absorb`] for bytes user space hands over: what was made before
    /// them is out of date.
    pub fn contribute(&self, data: &[u8]) {
        self.absorb(data);
        self.epoch.fetch_add(1, Ordering::Release);
    }

    /// Changes with every [`Self::contribute`].
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Fills `buf`, a request for each [`MAX_REQUEST`] bytes: the key and
    /// the request's number hash into the next key and, apart, into the seed
    /// of the request's own [`CtrDrbg`]. No two requests have the same
    /// number, so none share a seed even when two CPUs read the same key.
    pub fn fill(&self, buf: &mut [u8]) {
        for piece in buf.chunks_mut(MAX_REQUEST) {
            let r = self.requests.fetch_add(1, Ordering::Relaxed).to_le_bytes();
            let key = self.snapshot();
            self.replace(&key, &hash(TAG_NEXT, &[&*key, &r])[..32]);
            let mut seed = Zeroizing::new([0u8; SEED]);
            seed.copy_from_slice(&hash(TAG_SEED, &[&*key, &r])[..SEED]);
            CtrDrbg::new(&seed).generate_last(piece);
        }
    }

    /// Seeds from `seed` the first time it is asked; every call after that
    /// takes the cheap path.
    pub fn seed_once(&self, seed: impl FnOnce(&Crng)) {
        if self.seeded.load(Ordering::Acquire) == 0 {
            seed(self);
            self.seeded.store(1, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn is_seeded(&self) -> bool {
        self.seeded.load(Ordering::Acquire) != 0
    }
}

static CRNG: Crng = Crng::new();
static READY: Ready = Ready::new();

/// How often anybody has asked: part of what each request mixes in.
static CALLS: AtomicU64 = AtomicU64::new(0);

/// A cycle counter where there is one (the TSC), the clock's nanoseconds
/// otherwise.
fn cycles() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        crate::timer::timer_now().as_nanos() as u64
    }
}

/// Everything there is to seed from at first use, folded into the key.
fn seed_from_machine(g: &Crng) {
    let mut pool = [0u8; 8 * 64];
    let mut n = 0;
    let put = |pool: &mut [u8; 512], n: &mut usize, w: u64| {
        if *n + 8 <= pool.len() {
            pool[*n..*n + 8].copy_from_slice(&w.to_le_bytes());
            *n += 8;
        }
    };
    #[cfg(target_arch = "x86_64")]
    {
        if x86::has_rdseed() {
            for _ in 0..8 {
                if let Some(w) = x86::rdseed64() {
                    put(&mut pool, &mut n, w);
                }
            }
        }
        if x86::has_rdrand() {
            for _ in 0..8 {
                if let Some(w) = x86::rdrand64() {
                    put(&mut pool, &mut n, w);
                }
            }
        }
    }
    let now = crate::timer::timer_now();
    put(&mut pool, &mut n, now.as_nanos() as u64);
    put(&mut pool, &mut n, CALLS.load(Ordering::Relaxed));
    let here = 0u64;
    put(&mut pool, &mut n, &here as *const u64 as u64);
    put(&mut pool, &mut n, &CALLS as *const AtomicU64 as u64);
    g.absorb(&pool[..n]);
    // Jitter: how long hashes take varies with caches, interrupts
    // and the other CPUs; the low bits of the counter around them are what
    // a machine without a hardware source has at boot.
    let mut jitter = [0u8; 256];
    let mut k = Zeroizing::new([0u8; 64]);
    for b in jitter.iter_mut() {
        let t0 = cycles();
        k = hash(TAG_FOLD, &[&*k, &t0.to_le_bytes()]);
        let t1 = cycles();
        *b = (t1.wrapping_sub(t0) ^ t1) as u8;
    }
    g.absorb(&jitter);
}

/// Mixes a little more into the key: the clock, the call count and, where
/// the CPU has one, a hardware word.
fn stir(g: &Crng) {
    let mut more = [0u8; 24];
    more[..8]
        .copy_from_slice(&(crate::timer::timer_now().as_nanos() as u64 ^ cycles()).to_le_bytes());
    more[8..16].copy_from_slice(&CALLS.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    #[cfg(target_arch = "x86_64")]
    {
        if x86::has_rdrand() {
            if let Some(w) = x86::rdrand64() {
                more[16..].copy_from_slice(&w.to_le_bytes());
            }
        }
    }
    g.absorb(&more);
}

/// Fill `buf` with random bytes.
pub fn fill_random(buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    CRNG.seed_once(seed_from_machine);
    if buf.len() <= SMALL {
        READY.fill(crate::cpu::cpu_id() as usize, &CRNG, buf, stir);
    } else {
        stir(&CRNG);
        CRNG.fill(buf);
    }
}

/// Mix bytes user space hands over (a write to `/dev/random` or
/// `/dev/urandom`) into the generator. Never makes it worse: bytes an
/// attacker chose change nothing they did not already know.
pub fn add_entropy(buf: &[u8]) {
    CRNG.seed_once(seed_from_machine);
    for piece in buf.chunks(4096) {
        CRNG.contribute(piece);
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use core::sync::atomic::{AtomicU8, Ordering};

    /// 0 = not asked yet, 1 = absent, 2 = present.
    static HAS: AtomicU8 = AtomicU8::new(0);

    /// For tests: what has been remembered, 0 if nothing yet.
    #[cfg(test)]
    pub fn cached() -> u8 {
        HAS.load(Ordering::Relaxed)
    }

    /// For tests: pretend the machine has, or has not, the instruction, and
    /// give back what was there so the test can put it back.
    #[cfg(test)]
    pub fn force(present: bool) -> u8 {
        HAS.swap(if present { 2 } else { 1 }, Ordering::Relaxed)
    }

    /// For tests: undo a [`force`].
    #[cfg(test)]
    pub fn restore(was: u8) {
        HAS.store(was, Ordering::Relaxed);
    }

    /// CPUID leaf 1, ECX bit 30. Asking matters: `rdrand` on a part that does
    /// not have it is `#UD`, and plenty of hypervisors mask it out.
    pub fn has_rdrand() -> bool {
        match HAS.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let present = core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0;
                HAS.store(if present { 2 } else { 1 }, Ordering::Relaxed);
                present
            }
        }
    }

    /// One `rdrand`, retried as the SDM says to.
    ///
    /// The instruction clears CF and leaves the destination zero when the
    /// on-chip pool is momentarily empty. Ten attempts is Intel's own
    /// recommendation; past that the part is broken, and the answer is `None`
    /// rather than a zero the caller cannot tell from a number.
    pub fn rdrand64() -> Option<u64> {
        retrying(|| {
            let mut r: u64 = 0;
            let ok = unsafe { core::arch::x86_64::_rdrand64_step(&mut r) };
            if ok == 1 {
                Some(r)
            } else {
                None
            }
        })
    }

    /// How many times [`rdrand64`] asks before giving up.
    pub const TRIES: u32 = 10;

    /// Ask `attempt` for a word up to [`TRIES`] times.
    ///
    /// Split out because the number is the whole point of the function and
    /// nothing can make the real instruction decline on demand: a part that
    /// asks once hands back `None` -- and so contributes nothing at all to
    /// that eight bytes -- every time the on-chip pool happens to be empty,
    /// which is the condition the SDM says to retry through rather than an
    /// error.
    pub fn retrying(mut attempt: impl FnMut() -> Option<u64>) -> Option<u64> {
        (0..TRIES).find_map(|_| attempt())
    }

    /// 0 = not asked yet, 1 = absent, 2 = present.
    static HAS_SEED: AtomicU8 = AtomicU8::new(0);

    /// CPUID leaf 7, EBX bit 18: RDSEED, the entropy source behind RDRAND.
    pub fn has_rdseed() -> bool {
        match HAS_SEED.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let max = core::arch::x86_64::__cpuid(0).eax;
                let present =
                    max >= 7 && core::arch::x86_64::__cpuid_count(7, 0).ebx & (1 << 18) != 0;
                HAS_SEED.store(if present { 2 } else { 1 }, Ordering::Relaxed);
                present
            }
        }
    }

    /// One `rdseed`, retried like [`rdrand64`].
    pub fn rdseed64() -> Option<u64> {
        retrying(|| {
            let mut r: u64 = 0;
            let ok = unsafe { core::arch::x86_64::_rdseed64_step(&mut r) };
            if ok == 1 {
                Some(r)
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// Wiping the hasher changes nothing of what it gives.
    #[test]
    fn the_hash_is_sha_512_of_the_tag_and_the_parts() {
        for n in [0usize, 24, 111, 112, 127, 128, 300] {
            let part = vec![7u8; n];
            let mut whole = TAG_FOLD.to_vec();
            whole.extend_from_slice(&part);
            whole.extend_from_slice(b"end");
            let plain: [u8; 64] = Sha512::digest(&whole).into();
            assert_eq!(*hash(TAG_FOLD, &[&part, b"end"]), plain);
        }
    }

    /// A request past what NIST lets one generator hand out goes on in
    /// another, and both are written in full.
    #[test]
    fn a_long_request_is_several() {
        let g = Crng::new();
        g.absorb(b"long");
        let mut buf = vec![0u8; 2 * MAX_REQUEST + 5];
        g.fill(&mut buf);
        assert_eq!(g.requests.load(Ordering::Relaxed), 3);
        assert_ne!(buf[..MAX_REQUEST], buf[MAX_REQUEST..2 * MAX_REQUEST]);
        assert!(buf
            .chunks(64)
            .all(|c| c.len() < 8 || c.iter().any(|b| *b != 0)));
    }

    #[test]
    fn the_key_is_never_what_was_handed_out_and_changes_every_request() {
        let g = Crng::new();
        g.absorb(b"seed");
        let k0 = g.snapshot();
        let mut a = [0u8; 64];
        g.fill(&mut a);
        let k1 = g.snapshot();
        assert_ne!(k0, k1, "the key was not erased");
        assert!(
            a.windows(32).all(|w| w != *k1),
            "the new key is in the output"
        );
        let mut b = [0u8; 64];
        g.fill(&mut b);
        assert_ne!(a, b);
    }

    #[test]
    fn the_same_seed_gives_the_same_bytes_and_a_different_one_does_not() {
        let (a, b, c) = (Crng::new(), Crng::new(), Crng::new());
        a.absorb(b"one");
        b.absorb(b"one");
        c.absorb(b"two");
        let (mut x, mut y, mut z) = ([0u8; 100], [0u8; 100], [0u8; 100]);
        a.fill(&mut x);
        b.fill(&mut y);
        c.fill(&mut z);
        assert_eq!(x, y, "not deterministic in its key");
        assert_ne!(x, z, "the seed did not reach the key");
    }

    #[test]
    fn one_output_does_not_give_the_next() {
        // The old generator: one word was the state. Here two generators
        // that handed out the same first 64 bytes would need the same key.
        let g = Crng::new();
        g.absorb(&[7u8; 64]);
        let mut first = [0u8; 64];
        g.fill(&mut first);
        let mut second = [0u8; 64];
        g.fill(&mut second);
        let h = Crng::new();
        h.absorb(&first);
        let mut guess = [0u8; 64];
        h.fill(&mut guess);
        assert_ne!(guess, second);
    }

    #[test]
    fn every_byte_of_odd_lengths_is_written() {
        let g = Crng::new();
        g.absorb(b"x");
        for len in 1..=200usize {
            let mut buf = vec![0u8; len + 1];
            g.fill(&mut buf[..len]);
            assert_eq!(buf[len], 0, "ran past the end");
            assert!(buf[..len].iter().any(|&b| b != 0) || len < 4);
        }
    }

    #[test]
    fn everything_absorbed_reaches_the_key() {
        let base = {
            let g = Crng::new();
            g.absorb(&[1u8; 100]);
            g.snapshot()
        };
        for i in 0..100 {
            let mut d = [1u8; 100];
            d[i] ^= 0x80;
            let g = Crng::new();
            g.absorb(&d);
            assert_ne!(g.snapshot(), base, "byte {} of the input was ignored", i);
        }
    }

    #[test]
    fn seeding_happens_once() {
        let g = Crng::new();
        let mut n = 0;
        g.seed_once(|g| {
            n += 1;
            g.absorb(b"a")
        });
        g.seed_once(|_| n += 1);
        assert!(g.is_seeded());
        assert_eq!(n, 1);
    }

    #[test]
    fn a_write_to_the_device_changes_what_comes_next() {
        let (a, b) = (Crng::new(), Crng::new());
        a.absorb(b"s");
        b.absorb(b"s");
        b.absorb(b"saved seed");
        let (mut x, mut y) = ([0u8; 32], [0u8; 32]);
        a.fill(&mut x);
        b.fill(&mut y);
        assert_ne!(x, y);
        add_entropy(&[]);
        add_entropy(&[1, 2, 3]);
    }

    #[test]
    fn concurrent_draws_do_not_hand_out_the_same_bytes() {
        let g = std::sync::Arc::new(Crng::new());
        g.absorb(b"c");
        let drawers: alloc::vec::Vec<_> = (0..4)
            .map(|_| {
                let g = g.clone();
                std::thread::spawn(move || {
                    (0..5_000)
                        .map(|_| {
                            let mut b = [0u8; 16];
                            g.fill(&mut b);
                            b
                        })
                        .collect::<alloc::vec::Vec<[u8; 16]>>()
                })
            })
            .collect();
        let mut all = alloc::vec::Vec::new();
        for d in drawers {
            all.extend(d.join().unwrap());
        }
        let unique: alloc::collections::BTreeSet<[u8; 16]> = all.iter().copied().collect();
        assert_eq!(unique.len(), all.len(), "the same bytes came out twice");
    }

    #[test]
    fn rdseed_answers_with_a_number_or_with_nothing() {
        #[cfg(target_arch = "x86_64")]
        {
            if !x86::has_rdseed() {
                return;
            }
            let got: alloc::vec::Vec<u64> = (0..64).filter_map(|_| x86::rdseed64()).collect();
            assert!(!got.is_empty());
        }
    }

    #[test]
    fn the_hardware_source_is_asked_for_once_and_remembered() {
        // The CPUID check is the one that was missing: `rdrand` on a part
        // without it is `#UD`, and plenty of hypervisors mask it out. Asking
        // per word would also put a CPUID -- a serialising instruction -- in
        // the middle of every eight bytes of /dev/urandom.
        #[cfg(target_arch = "x86_64")]
        {
            let first = x86::has_rdrand();
            assert_ne!(
                x86::cached(),
                0,
                "the answer was not remembered, so every eight bytes of \
                 /dev/urandom carry a serialising CPUID"
            );
            for _ in 0..8 {
                assert_eq!(x86::has_rdrand(), first, "the answer changed");
            }
        }
    }

    #[test]
    fn the_hardware_source_answers_with_a_number_or_with_nothing() {
        // Never with a zero the caller cannot tell from a number, which is
        // what ignoring the carry flag produced. On a part that has the
        // instruction, sixty-four draws that all come back the same value
        // mean it is not producing anything.
        #[cfg(target_arch = "x86_64")]
        {
            if !x86::has_rdrand() {
                return;
            }
            let draws: alloc::vec::Vec<Option<u64>> = (0..64).map(|_| x86::rdrand64()).collect();
            let got: alloc::vec::Vec<u64> = draws.iter().filter_map(|d| *d).collect();
            assert!(
                !got.is_empty(),
                "the machine says it has the instruction and 64 draws all \
                 declined, so it is never being issued"
            );
            let unique: alloc::collections::BTreeSet<u64> = got.iter().copied().collect();
            assert!(
                unique.len() > 1,
                "{} draws all came back as the same value",
                got.len()
            );
        }
    }

    /// `has_rdrand` answers and remembers in the same breath, and the two
    /// have to say the same thing: remembering the opposite of what it
    /// returned gives the first caller one answer and everybody after it the
    /// other. This does not need to know whether the machine has the
    /// instruction, only that the two agree.
    #[test]
    fn what_the_cpuid_answer_remembers_is_what_it_answered() {
        #[cfg(target_arch = "x86_64")]
        {
            let was = x86::force(true);
            x86::restore(0); // unasked, so the next call really asks
            let first = x86::has_rdrand();
            assert_eq!(
                x86::cached(),
                if first { 2 } else { 1 },
                "recordo lo contrario de lo que acababa de contestar"
            );
            assert_eq!(x86::has_rdrand(), first, "y la segunda vez cambio");
            x86::restore(was);
        }
    }

    /// Ten attempts is Intel's own recommendation, and nothing can make the
    /// real instruction decline on demand.
    #[test]
    fn a_declined_draw_is_retried_the_number_of_times_the_sdm_says() {
        #[cfg(target_arch = "x86_64")]
        {
            let mut asked = 0u32;
            let got = x86::retrying(|| {
                asked += 1;
                if asked == x86::TRIES {
                    Some(42)
                } else {
                    None
                }
            });
            assert_eq!(got, Some(42), "se rindio antes del ultimo intento");
            assert_eq!(asked, x86::TRIES);

            let mut all = 0u32;
            let none = x86::retrying(|| {
                all += 1;
                None
            });
            assert_eq!(none, None);
            assert_eq!(all, x86::TRIES, "ni un intento mas, ni uno menos");
        }
    }

    #[test]
    fn the_public_entry_never_hands_back_a_buffer_of_zeros() {
        // This is the shape of the RDRAND failure it used to have: the
        // instruction declines, the flag is ignored, and sixteen zero bytes
        // become a process's stack canary. Whatever the hardware does, the
        // software fill has already run underneath it.
        //
        // A random byte is zero once in 256 fills, so the short lengths are
        // judged over eight fills: all zero is then a 2^-64 event for one
        // byte (it failed CI once as a single fill), and still certain for
        // the canary bug, which zeroes every fill.
        for len in [1usize, 8, 16, 63, 64, 4096] {
            let mut any = false;
            for _ in 0..8 {
                let mut buf = vec![0u8; len];
                fill_random(&mut buf);
                any |= buf.iter().any(|&b| b != 0);
            }
            assert!(any, "every {}-byte fill came back all zero", len);
        }
    }

    #[test]
    fn two_reads_of_the_same_length_do_not_come_back_equal() {
        // `/dev/urandom` read twice, or two processes' AT_RANDOM.
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        fill_random(&mut a);
        fill_random(&mut b);
        assert_ne!(a, b);
    }

    #[test]
    fn an_empty_fill_through_the_public_entry_writes_nothing() {
        fill_random(&mut []);
    }
}
