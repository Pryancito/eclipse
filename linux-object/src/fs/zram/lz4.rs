//! A page into an LZ4 block, the way zram's `lz4` backend packs it: one
//! pass with a hash of the next four bytes, no chains. `lz4_flex` reads it
//! back. Its own compressor takes its table from the heap on every call,
//! which a page on its way to swap, under memory pressure and with the
//! object's lock held, must not.
//!
//! The block format: sequences of a token (literal run length in the high
//! nibble, match length minus 4 in the low one, 15 meaning more bytes
//! follow), the literals, a two-byte little-endian offset back and the rest
//! of the match length; the last sequence is literals only. A match starts
//! at least 12 bytes before the end and ends at least 5 before it.

/// Shortest match the format encodes.
const MIN_MATCH: usize = 4;
/// Bytes at the end that are always literals.
const LAST_LITERALS: usize = 5;
/// No match starts in the last this many bytes.
const MF_LIMIT: usize = 12;
/// Farthest back a match may point.
const MAX_OFFSET: usize = 65535;
/// log2 of the table's entries.
const HASH_BITS: u32 = 12;

/// Entries of the table [`compress`] takes: positions seen, by the hash of
/// their next four bytes, as position + 1, 0 for none.
pub(super) const TABLE: usize = 1 << HASH_BITS;

/// Most bytes [`compress`] may write for `n` bytes in.
pub(super) const fn worst_size(n: usize) -> usize {
    n + n / 255 + 16
}

fn read4(s: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([s[i], s[i + 1], s[i + 2], s[i + 3]])
}

fn hash(v: u32) -> usize {
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

/// Writes into `dst` from `at`, refusing to run past its end.
struct Out<'a> {
    dst: &'a mut [u8],
    at: usize,
}

impl Out<'_> {
    fn byte(&mut self, b: u8) -> Option<()> {
        *self.dst.get_mut(self.at)? = b;
        self.at += 1;
        Some(())
    }

    fn bytes(&mut self, b: &[u8]) -> Option<()> {
        self.dst
            .get_mut(self.at..self.at + b.len())?
            .copy_from_slice(b);
        self.at += b.len();
        Some(())
    }

    /// The rest of a length whose nibble said 15.
    fn more(&mut self, mut n: usize) -> Option<()> {
        while n >= 255 {
            self.byte(255)?;
            n -= 255;
        }
        self.byte(n as u8)
    }

    /// Literals `lit` and then, with `m`, a match of `m.1` bytes `m.0`
    /// back.
    fn sequence(&mut self, lit: &[u8], m: Option<(usize, usize)>) -> Option<()> {
        let ml = m.map_or(0, |(_, len)| len - MIN_MATCH);
        self.byte(((lit.len().min(15) as u8) << 4) | ml.min(15) as u8)?;
        if lit.len() >= 15 {
            self.more(lit.len() - 15)?;
        }
        self.bytes(lit)?;
        if let Some((off, _)) = m {
            self.bytes(&(off as u16).to_le_bytes())?;
            if ml >= 15 {
                self.more(ml - 15)?;
            }
        }
        Some(())
    }
}

/// `src` (shorter than 64 KiB) as an LZ4 block into `dst`: its length,
/// `None` when it does not fit there. `table` is scratch of [`TABLE`]
/// entries.
pub(super) fn compress(src: &[u8], dst: &mut [u8], table: &mut [u16]) -> Option<usize> {
    let table: &mut [u16; TABLE] = core::convert::TryInto::try_into(table).ok()?;
    let n = src.len();
    if n >= u16::MAX as usize {
        return None;
    }
    let mut out = Out { dst, at: 0 };
    let mut anchor = 0;
    if n > MF_LIMIT {
        table.fill(0);
        let mut i = 0;
        while i < n - MF_LIMIT {
            let v = read4(src, i);
            let h = hash(v);
            let seen = table[h] as usize;
            table[h] = (i + 1) as u16;
            if seen != 0 {
                let c = seen - 1;
                if i - c <= MAX_OFFSET && read4(src, c) == v {
                    let most = n - LAST_LITERALS - i;
                    let mut len = MIN_MATCH;
                    while len < most && src[c + len] == src[i + len] {
                        len += 1;
                    }
                    out.sequence(&src[anchor..i], Some((i - c, len)))?;
                    i += len;
                    anchor = i;
                    continue;
                }
            }
            i += 1;
        }
    }
    out.sequence(&src[anchor..], None)?;
    Some(out.at)
}

/// The block `src` into `dst`: how many bytes it gave, `None` when it is
/// not a well-formed block or gives more than `dst` holds.
pub(super) fn decompress(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    lz4_flex::block::decompress_into(src, dst).ok()
}
