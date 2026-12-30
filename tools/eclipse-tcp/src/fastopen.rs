//! TCP Fast Open (RFC 7413) as Linux has it: the server's cookies, made
//! as `__tcp_fastopen_cookie_gen_cipher` makes them (SipHash-2-4 of the
//! peer's address and ours, keyed with `tcp_fastopen_key`), and the
//! knobs of `net.ipv4.tcp_fastopen`.

use alloc::vec::Vec;

/// `TFO_CLIENT_ENABLE`: `sendto(MSG_FASTOPEN)` and
/// `TCP_FASTOPEN_CONNECT` send data in the SYN.
pub const CLIENT_ENABLE: u32 = 1;
/// `TFO_SERVER_ENABLE`: a listener that asked for it takes data in SYNs.
pub const SERVER_ENABLE: u32 = 2;
/// `TFO_CLIENT_NO_COOKIE`: data in the SYN without a cookie.
pub const CLIENT_NO_COOKIE: u32 = 4;
/// `TFO_SERVER_COOKIE_NOT_REQD`: data in a SYN is taken without a cookie.
pub const SERVER_COOKIE_NOT_REQD: u32 = 0x200;
/// `TFO_SERVER_WO_SOCKOPT1`: every listener takes it, as if it had said
/// `TCP_FASTOPEN` with its backlog.
pub const SERVER_WO_SOCKOPT1: u32 = 0x400;

/// The bytes of a cookie this side makes (`TCP_FASTOPEN_COOKIE_SIZE`).
pub const COOKIE_SIZE: usize = 8;
/// The shortest and the longest cookie a peer's option may carry.
pub const COOKIE_MIN: usize = 4;
pub const COOKIE_MAX: usize = 16;

/// A key: 16 bytes, as `TCP_FASTOPEN_KEY` and the knob say them.
pub type Key = [u8; 16];

/// The cookie for a SYN from `src` to `dst` (4 or 16 bytes each), with
/// `key`.
pub fn cookie(key: &Key, src: &[u8], dst: &[u8]) -> [u8; COOKIE_SIZE] {
    let mut m = [0u8; 32];
    m[..src.len()].copy_from_slice(src);
    m[src.len()..src.len() + dst.len()].copy_from_slice(dst);
    let k0 = u64::from_le_bytes(key[..8].try_into().unwrap_or([0; 8]));
    let k1 = u64::from_le_bytes(key[8..].try_into().unwrap_or([0; 8]));
    siphash(k0, k1, &m[..src.len() + dst.len()]).to_le_bytes()
}

/// Which of `keys` made `cookie` for that SYN: 1 the first, 2 the
/// backup, 0 none (`tcp_fastopen_cookie_gen_check`).
pub fn check(keys: &[Key], src: &[u8], dst: &[u8], cookie_said: &[u8]) -> usize {
    for (i, key) in keys.iter().enumerate() {
        if cookie_said == cookie(key, src, dst) {
            return i + 1;
        }
    }
    0
}

/// The knob's text (`proc_tcp_fastopen_key`): a key of four words of
/// eight hex digits joined by `-`, and maybe a backup after a `,`.
/// `None` when it is not that.
pub fn parse_keys(text: &str) -> Option<Vec<Key>> {
    let mut keys = Vec::new();
    for part in text.trim().split(',') {
        let words: Vec<&str> = part.split('-').collect();
        if words.len() != 4 {
            return None;
        }
        let mut key = [0u8; 16];
        for (i, w) in words.iter().enumerate() {
            let n = u32::from_str_radix(w.trim(), 16).ok()?;
            key[i * 4..i * 4 + 4].copy_from_slice(&n.to_le_bytes());
        }
        keys.push(key);
    }
    if keys.is_empty() || keys.len() > 2 {
        return None;
    }
    Some(keys)
}

/// SipHash-2-4, as the kernel's `siphash`.
fn siphash(k0: u64, k1: u64, m: &[u8]) -> u64 {
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    fn round(v: &mut [u64; 4]) {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    }
    let whole = m.len() / 8 * 8;
    for w in m[..whole].chunks_exact(8) {
        let w = u64::from_le_bytes(w.try_into().unwrap_or([0; 8]));
        v[3] ^= w;
        round(&mut v);
        round(&mut v);
        v[0] ^= w;
    }
    let mut last = [0u8; 8];
    last[..m.len() - whole].copy_from_slice(&m[whole..]);
    let b = u64::from_le_bytes(last) | ((m.len() as u64) << 56);
    v[3] ^= b;
    round(&mut v);
    round(&mut v);
    v[0] ^= b;
    v[2] ^= 0xff;
    for _ in 0..4 {
        round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> alloc::string::String {
        use core::fmt::Write;
        let mut s = alloc::string::String::new();
        for x in b {
            let _ = write!(s, "{:02x}", x);
        }
        s
    }

    #[test]
    fn cookies_are_linux_s() {
        // packetdrill's `TFO_COOKIE` for its addresses with the key
        // `defaults.sh` sets, and the one `simple1.pkt` names.
        let keys = parse_keys("a1a1a1a1-b2b2b2b2-c3c3c3c3-d4d4d4d4").unwrap();
        let c = cookie(&keys[0], &[192, 0, 2, 1], &[192, 168, 0, 1]);
        assert_eq!(hex(&c), "3021b9d889017eeb");
        let src6 = [
            0xfd, 0x3d, 0xfa, 0x7b, 0xd1, 0x7d, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ];
        let dst6 = [
            0xfd, 0x3d, 0x0a, 0x0b, 0x17, 0xd6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ];
        assert_eq!(hex(&cookie(&keys[0], &src6, &dst6)), "c1d1e9742a47a9bc");
        let keys = parse_keys("a0bf63f7-ed803d81-cd641d30-cebc4a90").unwrap();
        let c = cookie(&keys[0], &[10, 248, 0, 2], &[192, 168, 0, 2]);
        assert_eq!(hex(&c), "00abaaabe8e954c2");
        assert_eq!(check(&keys, &[10, 248, 0, 2], &[192, 168, 0, 2], &c), 1);
        let zero = [0u8; 16];
        let c = cookie(&zero, &[10, 248, 0, 2], &[192, 168, 0, 2]);
        assert_eq!(hex(&c), "93b7aa4f550f8a1a");
    }

    #[test]
    fn keys_are_read_as_the_knob_says_them() {
        let keys = parse_keys("00000001-00000002-00000003-00000004,a-b-c-d").unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0][..4], [1, 0, 0, 0]);
        assert_eq!(keys[1][12..], [0xd, 0, 0, 0]);
        assert!(parse_keys("1-2-3").is_none());
        assert!(parse_keys("x-2-3-4").is_none());
    }
}
