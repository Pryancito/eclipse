//! `KEYCTL_DH_COMPUTE` (`security/keys/dh.c`): `base ^ private mod prime`,
//! the three numbers big-endian in `user` keys, and the SP800-56A
//! counter KDF that may be run over the result.

use alloc::vec;
use alloc::vec::Vec;

use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};

use crate::error::{LxError, LxResult};

/// `KEYCTL_KDF_MAX_OUTPUT_LEN` and `KEYCTL_KDF_MAX_OI_LEN`.
pub const KDF_MAX_OUTPUT: usize = 1024;
pub const KDF_MAX_OI: usize = 64;

/// A number, 64-bit limbs, least significant first.
type Big = Vec<u64>;

fn from_be(bytes: &[u8]) -> Big {
    let mut v = vec![0u64; bytes.len().div_ceil(8)];
    for (i, b) in bytes.iter().rev().enumerate() {
        v[i / 8] |= (*b as u64) << (8 * (i % 8));
    }
    v
}

fn to_be(v: &[u64], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for i in 0..len.min(v.len() * 8) {
        out[len - 1 - i] = (v[i / 8] >> (8 * (i % 8))) as u8;
    }
    out
}

/// `a >= b`, both `n` limbs.
fn ge(a: &[u64], b: &[u64]) -> bool {
    for i in (0..b.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

/// `a -= b`, both `n` limbs, `a >= b`.
fn sub(a: &mut [u64], b: &[u64]) {
    let mut borrow = 0u64;
    for i in 0..b.len() {
        let (d, o1) = a[i].overflowing_sub(b[i]);
        let (d, o2) = d.overflowing_sub(borrow);
        a[i] = d;
        borrow = (o1 | o2) as u64;
    }
}

/// `x mod m`, a bit at a time (only the base needs it).
fn reduce(x: &[u64], m: &[u64]) -> Big {
    let n = m.len();
    let mut r = vec![0u64; n + 1];
    for bit in (0..x.len() * 64).rev() {
        // r = 2r + bit
        let mut carry = (x[bit / 64] >> (bit % 64)) & 1;
        for limb in r.iter_mut() {
            let next = *limb >> 63;
            *limb = *limb << 1 | carry;
            carry = next;
        }
        if r[n] != 0 || ge(&r[..n], m) {
            let mut low = r[..n].to_vec();
            if r[n] != 0 {
                // r < 2m, so r - m fits in n limbs with the top carry gone.
                let mut borrow = 0u64;
                for i in 0..n {
                    let (d, o1) = low[i].overflowing_sub(m[i]);
                    let (d, o2) = d.overflowing_sub(borrow);
                    low[i] = d;
                    borrow = (o1 | o2) as u64;
                }
            } else {
                sub(&mut low, m);
            }
            r[..n].copy_from_slice(&low);
            r[n] = 0;
        }
    }
    r.truncate(n);
    r
}

struct Mont<'a> {
    m: &'a [u64],
    inv: u64,
}

impl<'a> Mont<'a> {
    fn new(m: &'a [u64]) -> Self {
        // -m^-1 mod 2^64 by Newton's iteration.
        let mut x: u64 = 1;
        for _ in 0..6 {
            x = x.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(x)));
        }
        Mont {
            m,
            inv: x.wrapping_neg(),
        }
    }

    /// `a * b / R mod m` (CIOS).
    #[allow(clippy::needless_range_loop)]
    fn mul(&self, a: &[u64], b: &[u64]) -> Big {
        let n = self.m.len();
        let mut t = vec![0u64; n + 2];
        for i in 0..n {
            let mut c: u128 = 0;
            for j in 0..n {
                let s = t[j] as u128 + a[j] as u128 * b[i] as u128 + c;
                t[j] = s as u64;
                c = s >> 64;
            }
            let s = t[n] as u128 + c;
            t[n] = s as u64;
            t[n + 1] = (s >> 64) as u64;
            let q = t[0].wrapping_mul(self.inv);
            let s = t[0] as u128 + q as u128 * self.m[0] as u128;
            let mut c = s >> 64;
            for j in 1..n {
                let s = t[j] as u128 + q as u128 * self.m[j] as u128 + c;
                t[j - 1] = s as u64;
                c = s >> 64;
            }
            let s = t[n] as u128 + c;
            t[n - 1] = s as u64;
            t[n] = t[n + 1] + (s >> 64) as u64;
        }
        let top = t[n];
        let mut r = t[..n].to_vec();
        if top != 0 || ge(&r, self.m) {
            sub(&mut r, self.m);
        }
        r
    }
}

/// `base ^ exp mod m`, the result as many bytes as `m` has.
fn modpow(base: &[u8], exp: &[u8], m: &[u8]) -> LxResult<Vec<u8>> {
    let mut mod_ = from_be(m);
    while mod_.len() > 1 && *mod_.last().unwrap() == 0 {
        mod_.pop();
    }
    if mod_.iter().all(|&l| l == 0) || mod_[0] & 1 == 0 {
        return Err(LxError::EINVAL);
    }
    let n = mod_.len();
    let mont = Mont::new(&mod_);
    // R^2 mod m: R mod m doubled 64n more times.
    let mut one = vec![0u64; n];
    one[0] = 1;
    let mut r2 = reduce(&one, &mod_);
    for _ in 0..2 * 64 * n {
        let carry = r2[n - 1] >> 63;
        for i in (1..n).rev() {
            r2[i] = r2[i] << 1 | r2[i - 1] >> 63;
        }
        r2[0] <<= 1;
        if carry != 0 || ge(&r2, &mod_) {
            sub(&mut r2, &mod_);
        }
    }
    let b = reduce(&from_be(base), &mod_);
    let bm = mont.mul(&b, &r2);
    let mut acc = mont.mul(&one, &r2);
    for byte in exp {
        for bit in (0..8).rev() {
            acc = mont.mul(&acc, &acc);
            if byte >> bit & 1 != 0 {
                acc = mont.mul(&acc, &bm);
            }
        }
    }
    let out = mont.mul(&acc, &one);
    Ok(to_be(&out, m.len()))
}

/// The shared secret of `private` with `base` under `prime` (`dh_compute`):
/// as long as the prime, leading zeros kept.
pub fn compute(prime: &[u8], base: &[u8], private: &[u8]) -> LxResult<Vec<u8>> {
    if base.len() > prime.len() || prime.is_empty() {
        return Err(LxError::EINVAL);
    }
    modpow(base, private, prime)
}

/// The hashes the KDF knows by their crypto API names; `ENOENT` for any
/// other (`crypto_alloc_shash`).
pub fn check_hash(name: &str) -> LxResult<()> {
    match name {
        "sha224" | "sha256" | "sha384" | "sha512" => Ok(()),
        _ => Err(LxError::ENOENT),
    }
}

fn hash(name: &str, parts: &[&[u8]]) -> Vec<u8> {
    fn run<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
        let mut d = D::new();
        for p in parts {
            d.update(p);
        }
        d.finalize().to_vec()
    }
    match name {
        "sha224" => run::<Sha224>(parts),
        "sha384" => run::<Sha384>(parts),
        "sha512" => run::<Sha512>(parts),
        _ => run::<Sha256>(parts),
    }
}

/// `kdf_ctr`: `hash(counter || secret || otherinfo)` for counters 1, 2...
/// until `len` bytes.
pub fn kdf(name: &str, secret: &[u8], otherinfo: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    let mut counter: u32 = 1;
    while out.len() < len {
        out.extend(hash(name, &[&counter.to_be_bytes(), secret, otherinfo]));
        counter += 1;
    }
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modpow_matches_small_numbers() {
        // 4^13 mod 497 = 445 (the textbook example).
        assert_eq!(
            modpow(&[4], &[13], &[0x01, 0xf1]).unwrap(),
            vec![0x01, 0xbd]
        );
        // Base bigger than the modulus, exponent zero.
        assert_eq!(modpow(&[0xff, 0xff], &[0], &[7]).unwrap(), vec![1]);
        // 3^(2^64) mod (2^61 - 1): Fermat, 2^64 = 8 mod (p - 1)... checked
        // by repeated squaring by hand below.
        let p: u64 = (1 << 61) - 1;
        let mut x: u128 = 3;
        for _ in 0..64 {
            x = x * x % p as u128;
        }
        let mut e = vec![0u8; 9];
        e[0] = 1;
        assert_eq!(
            modpow(&[3], &e, &p.to_be_bytes()).unwrap(),
            (x as u64).to_be_bytes().to_vec()
        );
    }

    #[test]
    fn an_even_or_zero_modulus_is_refused() {
        assert_eq!(compute(&[8], &[2], &[3]), Err(LxError::EINVAL));
        assert_eq!(compute(&[0], &[2], &[3]), Err(LxError::EINVAL));
    }

    #[test]
    fn the_kdf_is_the_counter_construction() {
        let k = kdf("sha256", b"z", b"oi", 40);
        let mut want = hash("sha256", &[&1u32.to_be_bytes(), b"z", b"oi"]);
        want.extend(hash("sha256", &[&2u32.to_be_bytes(), b"z", b"oi"]));
        want.truncate(40);
        assert_eq!(k, want);
        assert_eq!(check_hash("sha9000"), Err(LxError::ENOENT));
    }
}
