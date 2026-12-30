//! A TCP segment as it is on the wire: the header, its options, and the
//! bytes it carries. Read as RFC 9293 has it and written as Linux writes
//! it (`tcp_options_write`), option for option and in the same order, so
//! that a peer -- or packetdrill -- sees what it would see from Linux.

use alloc::vec::Vec;

use crate::seq::Seq;

pub const FIN: u16 = 0x001;
pub const SYN: u16 = 0x002;
pub const RST: u16 = 0x004;
pub const PSH: u16 = 0x008;
pub const ACK: u16 = 0x010;
pub const URG: u16 = 0x020;
pub const ECE: u16 = 0x040;
pub const CWR: u16 = 0x080;
/// The accurate-ECN bit (RFC 3540's nonce sum, AccECN's AE).
pub const AE: u16 = 0x100;

/// The header with no options.
pub const HEADER_LEN: usize = 20;
/// The most option bytes a header has room for.
pub const OPTIONS_MAX: usize = 40;

const OPT_EOL: u8 = 0;
const OPT_NOP: u8 = 1;
const OPT_MSS: u8 = 2;
const OPT_WSCALE: u8 = 3;
const OPT_SACK_PERM: u8 = 4;
const OPT_SACK: u8 = 5;
const OPT_TS: u8 = 8;
const OPT_MD5: u8 = 19;
const OPT_FASTOPEN: u8 = 34;
/// The experimental option Fast Open used before it had a number of its
/// own, with its magic (RFC 7413 section 4.1.1).
const OPT_EXP: u8 = 254;
const FASTOPEN_MAGIC: u16 = 0xf989;

/// The most SACK blocks an option carries (four fill it with no room
/// for timestamps; three is what fits beside them).
pub const SACK_BLOCKS_MAX: usize = 4;

/// The options of a segment, as far as they mean something here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
    pub sack_perm: bool,
    /// `TSval`, `TSecr`.
    pub timestamp: Option<(u32, u32)>,
    /// Left and right edges of what arrived beyond the cumulative ACK.
    pub sack: Vec<(Seq, Seq)>,
    /// The signature of RFC 2385, when there is one.
    pub md5: Option<[u8; 16]>,
    /// A Fast Open cookie, or a request for one (empty).
    pub fastopen: Option<Vec<u8>>,
    /// Fast Open as the experimental option (kind 254) instead of 34.
    pub fastopen_exp: bool,
}

/// A TCP segment, its options read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: Seq,
    pub ack: Seq,
    pub flags: u16,
    pub window: u16,
    pub urgent: u16,
    pub options: Options,
    pub payload: &'a [u8],
}

/// Why a segment could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// Shorter than its header says.
    Truncated,
    /// A data offset under 5, or an option that runs past the header.
    BadHeader,
    /// The checksum does not add up.
    Checksum,
}

impl<'a> Segment<'a> {
    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    /// The sequence space it takes: its bytes, and one for a SYN and one
    /// for a FIN.
    pub fn seq_len(&self) -> u32 {
        self.payload.len() as u32 + self.has(SYN) as u32 + self.has(FIN) as u32
    }

    /// Read `bytes`, a whole segment, with no checksum check.
    pub fn parse(bytes: &'a [u8]) -> Result<Segment<'a>, Malformed> {
        if bytes.len() < HEADER_LEN {
            return Err(Malformed::Truncated);
        }
        let be16 = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
        let be32 = |at: usize| {
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let offset = (bytes[12] >> 4) as usize * 4;
        if offset < HEADER_LEN {
            return Err(Malformed::BadHeader);
        }
        if bytes.len() < offset {
            return Err(Malformed::Truncated);
        }
        let flags = be16(12) & 0x1ff;
        let options = parse_options(&bytes[HEADER_LEN..offset], flags & SYN != 0)?;
        Ok(Segment {
            src_port: be16(0),
            dst_port: be16(2),
            seq: Seq(be32(4)),
            ack: Seq(be32(8)),
            flags,
            window: be16(14),
            urgent: be16(18),
            options,
            payload: &bytes[offset..],
        })
    }

    /// The bytes of its options, as Linux writes them.
    pub fn option_bytes(&self) -> Vec<u8> {
        write_options(&self.options)
    }

    /// The length of the segment once written.
    pub fn len(&self) -> usize {
        HEADER_LEN + write_options_buf(&self.options).len() + self.payload.len()
    }

    /// Write the segment, checksum and all, for `pseudo` (the addresses of
    /// the IP packet it goes in).
    pub fn emit(&self, pseudo: &Pseudo) -> Vec<u8> {
        let mut out = alloc::vec![0u8; self.len()];
        self.emit_into(pseudo, &mut out);
        out
    }

    /// [`emit`](Self::emit) into `out`, at least [`len`](Self::len)
    /// long; the length written.
    pub fn emit_into(&self, pseudo: &Pseudo, out: &mut [u8]) -> usize {
        self.emit_into_with(pseudo, out, [&[], &[]])
    }

    /// [`emit_into`](Self::emit_into) with `more`, two pieces of payload,
    /// after its own.
    pub fn emit_into_with(&self, pseudo: &Pseudo, out: &mut [u8], more: [&[u8]; 2]) -> usize {
        let options = write_options_buf(&self.options);
        let options = options.bytes();
        let offset = HEADER_LEN + options.len();
        let len = offset + self.payload.len() + more[0].len() + more[1].len();
        let out = &mut out[..len];
        out[0..2].copy_from_slice(&self.src_port.to_be_bytes());
        out[2..4].copy_from_slice(&self.dst_port.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq.0.to_be_bytes());
        out[8..12].copy_from_slice(&self.ack.0.to_be_bytes());
        let word = ((offset as u16 / 4) << 12) | (self.flags & 0x1ff);
        out[12..14].copy_from_slice(&word.to_be_bytes());
        out[14..16].copy_from_slice(&self.window.to_be_bytes());
        out[16..18].copy_from_slice(&[0, 0]);
        out[18..20].copy_from_slice(&self.urgent.to_be_bytes());
        out[HEADER_LEN..offset].copy_from_slice(options);
        let mut at = offset;
        for piece in [self.payload, more[0], more[1]] {
            out[at..at + piece.len()].copy_from_slice(piece);
            at += piece.len();
        }
        let sum = pseudo.checksum(out);
        out[16..18].copy_from_slice(&sum.to_be_bytes());
        len
    }
}

/// The addresses of the IP packet a segment goes in, which its checksum
/// covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pseudo {
    V4 { src: [u8; 4], dst: [u8; 4] },
    V6 { src: [u8; 16], dst: [u8; 16] },
}

impl Pseudo {
    /// The checksum of `segment` (with its own checksum field as it is)
    /// under this pseudo-header.
    pub fn checksum(&self, segment: &[u8]) -> u16 {
        let mut sum: u64 = 0;
        let len = segment.len() as u32;
        match self {
            Pseudo::V4 { src, dst } => {
                sum += add_words(src) + add_words(dst);
                sum += 6 + len as u64;
            }
            Pseudo::V6 { src, dst } => {
                sum += add_words(src) + add_words(dst);
                sum += (len >> 16) as u64 + (len & 0xffff) as u64 + 6;
            }
        }
        sum += add_words(segment);
        !fold(sum)
    }

    /// Whether `segment`'s checksum adds up.
    pub fn verify(&self, segment: &[u8]) -> bool {
        self.checksum(segment) == 0
    }
}

fn add_words(bytes: &[u8]) -> u64 {
    // The ones' complement sum does not care for the order of the bytes
    // in a word, so long as all are summed the same way (RFC 1071): eight
    // bytes a step in the machine's order, with the carry folded back,
    // and the 16 bits swapped once at the end.
    // Thirty-two bytes a step into 128 bits, whose top holds the carries
    // (an add and an add-with-carry each eight bytes).
    let word = |c: &[u8]| u64::from_ne_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
    let mut wide = 0u128;
    let mut runs = bytes.chunks_exact(32);
    for c in &mut runs {
        wide += word(&c[..8]) as u128;
        wide += word(&c[8..16]) as u128;
        wide += word(&c[16..24]) as u128;
        wide += word(&c[24..]) as u128;
    }
    let (s, carry) = (wide as u64).overflowing_add((wide >> 64) as u64);
    let mut sum = s + carry as u64;
    let mut eights = runs.remainder().chunks_exact(8);
    for c in &mut eights {
        let (s, carry) = sum.overflowing_add(word(c));
        sum = s + carry as u64;
    }
    let rest = eights.remainder();
    let mut last = [0u8; 8];
    last[..rest.len()].copy_from_slice(rest);
    let (s, carry) = sum.overflowing_add(u64::from_ne_bytes(last));
    sum = s + carry as u64;
    let native = fold(sum);
    u16::from_be(native) as u64
}

fn fold(mut sum: u64) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// Read a header's options. One that means nothing here is skipped; one
/// whose length runs past the header makes the segment bad, as Linux
/// stops reading there (`tcp_parse_options`) -- the segment itself is
/// still taken, with what was read before it.
fn parse_options(mut bytes: &[u8], syn: bool) -> Result<Options, Malformed> {
    let mut o = Options::default();
    while let Some(&kind) = bytes.first() {
        match kind {
            OPT_EOL => break,
            OPT_NOP => {
                bytes = &bytes[1..];
                continue;
            }
            _ => {}
        }
        let Some(&len) = bytes.get(1) else { break };
        let len = len as usize;
        if len < 2 || len > bytes.len() {
            // `tcp_parse_options`: "don't parse partial options".
            break;
        }
        let body = &bytes[2..len];
        match (kind, body.len()) {
            (OPT_MSS, 2) if syn => o.mss = Some(u16::from_be_bytes([body[0], body[1]])),
            (OPT_WSCALE, 1) if syn => o.wscale = Some(body[0].min(14)),
            (OPT_SACK_PERM, 0) if syn => o.sack_perm = true,
            (OPT_TS, 8) => {
                let v = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let e = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                o.timestamp = Some((v, e));
            }
            (OPT_SACK, n) if n % 8 == 0 && n > 0 && !syn => {
                for b in body.chunks_exact(8) {
                    let l = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    let r = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                    o.sack.push((Seq(l), Seq(r)));
                }
            }
            (OPT_MD5, 16) => {
                let mut sig = [0u8; 16];
                sig.copy_from_slice(body);
                o.md5 = Some(sig);
            }
            (OPT_FASTOPEN, n) if n == 0 || (4..=16).contains(&n) && n % 2 == 0 => {
                o.fastopen = Some(body.to_vec());
            }
            (OPT_EXP, n) if n >= 2 && u16::from_be_bytes([body[0], body[1]]) == FASTOPEN_MAGIC => {
                let cookie = &body[2..];
                if cookie.is_empty() || (4..=16).contains(&cookie.len()) && cookie.len() % 2 == 0 {
                    o.fastopen = Some(cookie.to_vec());
                    o.fastopen_exp = true;
                }
            }
            _ => {}
        }
        bytes = &bytes[len..];
    }
    Ok(o)
}

/// Write `o` as Linux's `tcp_options_write` does: MD5, MSS, timestamps
/// (with SACK-permitted in front of them when both go), SACK-permitted
/// alone, window scale, SACK blocks, Fast Open -- each padded with NOPs
/// to a word, so that no EOL is ever needed.
/// The options as bytes, in a buffer of the most a header holds: no
/// allocation for each segment sent.
pub fn write_options_buf(o: &Options) -> OptBuf {
    let mut out = OptBuf { b: [0; 40], n: 0 };
    if let Some(sig) = o.md5 {
        out.extend_from_slice(&[OPT_NOP, OPT_NOP, OPT_MD5, 18]);
        out.extend_from_slice(&sig);
    }
    if let Some(mss) = o.mss {
        out.extend_from_slice(&[OPT_MSS, 4]);
        out.extend_from_slice(&mss.to_be_bytes());
    }
    let mut sack_perm = o.sack_perm;
    if let Some((val, ecr)) = o.timestamp {
        if sack_perm {
            out.extend_from_slice(&[OPT_SACK_PERM, 2, OPT_TS, 10]);
            sack_perm = false;
        } else {
            out.extend_from_slice(&[OPT_NOP, OPT_NOP, OPT_TS, 10]);
        }
        out.extend_from_slice(&val.to_be_bytes());
        out.extend_from_slice(&ecr.to_be_bytes());
    }
    if sack_perm {
        out.extend_from_slice(&[OPT_NOP, OPT_NOP, OPT_SACK_PERM, 2]);
    }
    if let Some(shift) = o.wscale {
        out.extend_from_slice(&[OPT_NOP, OPT_WSCALE, 3, shift]);
    }
    if !o.sack.is_empty() {
        let n = o.sack.len().min(SACK_BLOCKS_MAX);
        out.extend_from_slice(&[OPT_NOP, OPT_NOP, OPT_SACK, 2 + 8 * n as u8]);
        for (l, r) in &o.sack[..n] {
            out.extend_from_slice(&l.0.to_be_bytes());
            out.extend_from_slice(&r.0.to_be_bytes());
        }
    }
    if let Some(cookie) = &o.fastopen {
        if o.fastopen_exp {
            out.extend_from_slice(&[OPT_EXP, 4 + cookie.len() as u8]);
            out.extend_from_slice(&FASTOPEN_MAGIC.to_be_bytes());
        } else {
            out.extend_from_slice(&[OPT_FASTOPEN, 2 + cookie.len() as u8]);
        }
        out.extend_from_slice(cookie);
        while out.len() % 4 != 0 {
            out.extend_from_slice(&[OPT_NOP]);
        }
    }
    out
}

/// Options written, at most the 40 bytes a header has room for.
#[derive(Clone, Copy)]
pub struct OptBuf {
    b: [u8; 40],
    n: usize,
}

impl OptBuf {
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(40 - self.n);
        self.b[self.n..self.n + n].copy_from_slice(&bytes[..n]);
        self.n += n;
    }
    fn len(&self) -> usize {
        self.n
    }
    pub fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
}

pub fn write_options(o: &Options) -> Vec<u8> {
    write_options_buf(o).bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn syn_options(ts: bool, sack: bool, ws: bool) -> Options {
        Options {
            mss: Some(1460),
            wscale: ws.then_some(8),
            sack_perm: sack,
            timestamp: ts.then_some((100, 0)),
            ..Options::default()
        }
    }

    #[test]
    fn a_syn_with_everything_is_written_as_linux_writes_it() {
        // <mss 1460,sackOK,TS val 100 ecr 0,nop,wscale 8>
        let bytes = write_options(&syn_options(true, true, true));
        assert_eq!(
            bytes,
            [2, 4, 0x05, 0xb4, 4, 2, 8, 10, 0, 0, 0, 100, 0, 0, 0, 0, 1, 3, 3, 8]
        );
    }

    #[test]
    fn sack_permitted_alone_is_padded_in_front() {
        // <mss 1460,nop,nop,sackOK,nop,wscale 8>
        let bytes = write_options(&syn_options(false, true, true));
        assert_eq!(bytes, [2, 4, 0x05, 0xb4, 1, 1, 4, 2, 1, 3, 3, 8]);
        // <mss 1460,nop,wscale 8>
        let bytes = write_options(&syn_options(false, false, true));
        assert_eq!(bytes, [2, 4, 0x05, 0xb4, 1, 3, 3, 8]);
    }

    #[test]
    fn what_is_written_reads_back() {
        let mut o = syn_options(true, true, true);
        o.sack = vec![];
        let seg = Segment {
            src_port: 8080,
            dst_port: 40000,
            seq: Seq(1),
            ack: Seq(0),
            flags: SYN,
            window: 65535,
            urgent: 0,
            options: o.clone(),
            payload: &[],
        };
        let pseudo = Pseudo::V4 {
            src: [192, 168, 0, 1],
            dst: [192, 0, 2, 1],
        };
        let bytes = seg.emit(&pseudo);
        assert!(pseudo.verify(&bytes));
        let back = Segment::parse(&bytes).unwrap();
        assert_eq!(back, seg);
    }

    #[test]
    fn sack_blocks_and_their_padding() {
        let o = Options {
            timestamp: Some((5, 6)),
            sack: vec![(Seq(10), Seq(20)), (Seq(30), Seq(40))],
            ..Options::default()
        };
        let bytes = write_options(&o);
        assert_eq!(bytes.len(), 12 + 4 + 16);
        assert_eq!(&bytes[12..16], &[1, 1, 5, 18]);
        let back = parse_options(&bytes, false).unwrap();
        assert_eq!(back, o);
    }

    #[test]
    fn options_only_a_syn_carries_are_not_read_from_others() {
        let bytes = write_options(&syn_options(true, true, true));
        let back = parse_options(&bytes, false).unwrap();
        assert_eq!(back.mss, None);
        assert_eq!(back.wscale, None);
        assert!(!back.sack_perm);
        assert_eq!(back.timestamp, Some((100, 0)));
    }

    #[test]
    fn a_partial_option_ends_the_reading() {
        let back = parse_options(&[2, 4, 5, 0xb4, 8, 10, 0, 0], true).unwrap();
        assert_eq!(back.mss, Some(1460));
        assert_eq!(back.timestamp, None);
    }

    #[test]
    fn fast_open_cookies_both_ways() {
        let o = Options {
            fastopen: Some(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            ..Options::default()
        };
        let b = write_options(&o);
        assert_eq!(b[..2], [34, 10]);
        assert_eq!(b.len() % 4, 0);
        assert_eq!(parse_options(&b, true).unwrap().fastopen, o.fastopen);
        let e = Options {
            fastopen_exp: true,
            ..o.clone()
        };
        let b = write_options(&e);
        assert_eq!(b[..4], [254, 12, 0xf9, 0x89]);
        let back = parse_options(&b, true).unwrap();
        assert!(back.fastopen_exp);
        assert_eq!(back.fastopen, o.fastopen);
    }

    #[test]
    fn words_add_up_as_rfc_1071_says_at_every_length() {
        // The plain sum: sixteen bits a step, big-endian.
        fn plain(bytes: &[u8]) -> u64 {
            let mut sum = 0u64;
            for c in bytes.chunks(2) {
                sum += ((c[0] as u64) << 8) | c.get(1).map_or(0, |&b| b as u64);
            }
            fold(sum) as u64
        }
        let mut x = 0x9e37_79b9u32;
        let bytes: Vec<u8> = (0..300)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if i % 7 == 0 {
                    0xff
                } else {
                    x as u8
                }
            })
            .collect();
        for len in 0..bytes.len() {
            assert_eq!(add_words(&bytes[..len]), plain(&bytes[..len]), "{len}");
        }
        assert_eq!(add_words(&[0xff; 1000]), plain(&[0xff; 1000]));
    }

    #[test]
    fn the_checksum_of_ipv6() {
        let seg = Segment {
            src_port: 1,
            dst_port: 2,
            seq: Seq(3),
            ack: Seq(4),
            flags: ACK | PSH,
            window: 5,
            urgent: 0,
            options: Options::default(),
            payload: b"hello",
        };
        let mut src = [0u8; 16];
        src[15] = 1;
        let pseudo = Pseudo::V6 { src, dst: src };
        let bytes = seg.emit(&pseudo);
        assert!(pseudo.verify(&bytes));
        let mut bad = bytes.clone();
        bad[21] ^= 1;
        assert!(!pseudo.verify(&bad));
    }
}

#[cfg(test)]
mod sum_tests {
    #[test]
    fn eight_at_a_time_sums_as_two_at_a_time() {
        let bytes: alloc::vec::Vec<u8> = (0..1501u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        for len in [0, 1, 2, 7, 8, 9, 15, 16, 17, 1460, 1501] {
            let b = &bytes[..len];
            let mut slow = 0u64;
            for (i, x) in b.iter().enumerate() {
                slow += if i % 2 == 0 {
                    (*x as u64) << 8
                } else {
                    *x as u64
                };
            }
            assert_eq!(super::fold(super::add_words(b)), super::fold(slow), "{len}");
        }
    }
}
