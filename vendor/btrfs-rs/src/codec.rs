//! The three ways Linux compresses a btrfs extent, byte for byte as Linux
//! writes and reads them (`fs/btrfs/{zlib,lzo,zstd}.c`):
//!
//! - zlib: one zlib stream for the whole extent.
//! - lzo: a little-endian `u32` with the length of everything (itself
//!   included), then one segment per sector of file data: a `u32` with the
//!   segment's length and that many bytes of LZO1X. A segment's length never
//!   straddles a sector: when fewer than four bytes are left in one, they are
//!   zeros and the length starts the next sector.
//! - zstd: one zstd frame, window at most 128 KiB (Linux reads no larger,
//!   `ZSTD_BTRFS_MAX_WINDOWLOG`). What follows the frame up to the sector is
//!   zeros.
//!
//! Inline extents use the same layouts.

use crate::structs::{COMPRESS_LZO, COMPRESS_NONE, COMPRESS_ZLIB, COMPRESS_ZSTD};
use crate::{Error, Result};
use alloc::vec::Vec;

/// The length of an lzo length field (`LZO_LEN`).
const LZO_LEN: usize = 4;

/// `data` compressed as `kind` at `level` (0: the default), or `None` when
/// that kind is not one this code writes.
pub fn pack(kind: u8, level: u8, data: &[u8], sectorsize: usize) -> Option<Vec<u8>> {
    match kind {
        COMPRESS_ZLIB => {
            let level = if level == 0 { 3 } else { level.min(9) };
            Some(miniz_oxide::deflate::compress_to_vec_zlib(data, level))
        }
        COMPRESS_LZO => lzo_pack(data, sectorsize),
        COMPRESS_ZSTD => Some(ruzstd::encoding::compress_to_vec(
            data,
            ruzstd::encoding::CompressionLevel::Fastest,
        )),
        _ => None,
    }
}

/// The `ram_bytes` of file data `src` holds as `kind`. `src` may run on
/// past the compressed data (the rest of its last sector).
pub fn unpack(kind: u8, src: &[u8], ram_bytes: usize, sectorsize: usize) -> Result<Vec<u8>> {
    match kind {
        COMPRESS_ZLIB => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, ram_bytes)
            .map_err(|e| {
                warn!(
                    "btrfs: zlib inflate failed: {:?} ({} compressed bytes, {} expected)",
                    e.status,
                    src.len(),
                    ram_bytes,
                );
                Error::Corrupt("zlib inflate failed")
            }),
        COMPRESS_LZO => lzo_unpack(src, ram_bytes, sectorsize),
        COMPRESS_ZSTD => zstd_unpack(src, ram_bytes),
        COMPRESS_NONE => Err(Error::Corrupt("uncompressed extent inflated")),
        _ => Err(Error::Corrupt("unknown extent compression")),
    }
}

fn put_len(out: &mut Vec<u8>, at: usize, len: usize) {
    out[at..at + LZO_LEN].copy_from_slice(&(len as u32).to_le_bytes());
}

/// Zeros up to the next sector when a length would not fit in this one.
fn lzo_pad(out: &mut Vec<u8>, sectorsize: usize) {
    let left = out.len().next_multiple_of(sectorsize) - out.len();
    if left < LZO_LEN {
        out.resize(out.len() + left, 0);
    }
}

fn lzo_pack(data: &[u8], sectorsize: usize) -> Option<Vec<u8>> {
    let mut dict = lzokay::compress::Dict::new();
    let mut out = alloc::vec![0u8; LZO_LEN];
    for sector in data.chunks(sectorsize) {
        let seg = lzokay::compress::compress_with_dict(sector, &mut dict).ok()?;
        lzo_pad(&mut out, sectorsize);
        let at = out.len();
        out.resize(at + LZO_LEN, 0);
        put_len(&mut out, at, seg.len());
        out.extend_from_slice(&seg);
        // Linux gives up as soon as the output is no smaller than the input.
        if out.len() > data.len() + sectorsize {
            return None;
        }
    }
    lzo_pad(&mut out, sectorsize);
    let total = out.len();
    put_len(&mut out, 0, total);
    Some(out)
}

fn read_len(src: &[u8], at: usize) -> Result<usize> {
    src.get(at..at + LZO_LEN)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
        .ok_or(Error::Corrupt("lzo extent cut short"))
}

fn lzo_unpack(src: &[u8], ram_bytes: usize, sectorsize: usize) -> Result<Vec<u8>> {
    const BAD: Error = Error::Corrupt("lzo extent");
    let total = read_len(src, 0)?;
    if total < LZO_LEN || total > src.len() {
        return Err(BAD);
    }
    let mut out = alloc::vec![0u8; ram_bytes];
    let mut done = 0;
    let mut at = LZO_LEN;
    while at < total && done < ram_bytes {
        let left = at.next_multiple_of(sectorsize) - at;
        if left < LZO_LEN {
            at += left;
            continue;
        }
        let len = read_len(src, at)?;
        at += LZO_LEN;
        let seg = src
            .get(at..at + len)
            .filter(|_| at + len <= total)
            .ok_or(BAD)?;
        at += len;
        let want = sectorsize.min(ram_bytes - done);
        // A segment holds one sector; the decoder wants room for all of it.
        let mut sector = alloc::vec![0u8; sectorsize];
        let n = match lzokay::decompress::decompress(seg, &mut sector) {
            Ok(n) => n,
            Err(e) => {
                warn!("btrfs: lzo segment at {} of {}: {:?}", at - len, total, e);
                return Err(BAD);
            }
        };
        if n < want {
            return Err(Error::Corrupt("short lzo segment"));
        }
        out[done..done + want].copy_from_slice(&sector[..want]);
        done += want;
    }
    if done < ram_bytes {
        return Err(Error::Corrupt("short lzo extent"));
    }
    Ok(out)
}

fn zstd_unpack(src: &[u8], ram_bytes: usize) -> Result<Vec<u8>> {
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    const BAD: Error = Error::Corrupt("zstd extent");
    let mut input = src;
    let mut dec = FrameDecoder::new();
    dec.reset(&mut input).map_err(|e| {
        warn!("btrfs: zstd frame header: {:?}", e);
        BAD
    })?;
    if dec.content_size() > ram_bytes as u64 {
        return Err(BAD);
    }
    let mut out = Vec::with_capacity(ram_bytes);
    // Block by block, so that a stream claiming more than the item stops
    // being decoded once it has.
    while !dec.is_finished() && out.len() < ram_bytes {
        dec.decode_blocks(&mut input, BlockDecodingStrategy::UptoBlocks(1))
            .map_err(|e| {
                warn!("btrfs: zstd block: {:?}", e);
                BAD
            })?;
        if let Some(part) = dec.collect() {
            out.extend_from_slice(&part);
        }
    }
    if let Some(part) = dec.collect() {
        out.extend_from_slice(&part);
    }
    if out.len() < ram_bytes {
        return Err(Error::Corrupt("short zstd extent"));
    }
    out.truncate(ram_bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(len: usize) -> Vec<u8> {
        let mut v = Vec::new();
        let mut i = 0u32;
        while v.len() < len {
            v.extend_from_slice(alloc::format!("line {} of some text\n", i).as_bytes());
            i = i.wrapping_mul(7).wrapping_add(13) % 1000;
        }
        v.truncate(len);
        v
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x1234_5678_9abc_def0u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn every_kind_reads_back_what_it_wrote() {
        for kind in [COMPRESS_ZLIB, COMPRESS_LZO, COMPRESS_ZSTD] {
            for len in [1, 100, 2048, 4095, 4096, 4097, 65536, 128 * 1024] {
                let data = text(len);
                let mut z = pack(kind, 0, &data, 4096).unwrap();
                // On disk the last sector is zero-filled.
                z.resize(z.len().next_multiple_of(4096), 0);
                let back = unpack(kind, &z, len, 4096).unwrap();
                assert!(back == data, "kind {} len {}", kind, len);
            }
        }
    }

    #[test]
    fn lzo_lengths_never_straddle_a_sector() {
        // Noise does not shrink, so segments end at every offset in a sector.
        for len in [4096 * 3, 4096 * 7 + 5] {
            let data = noise(len);
            let Some(z) = lzo_pack(&data, 4096) else {
                continue;
            };
            assert_eq!(read_len(&z, 0).unwrap(), z.len());
            let back = lzo_unpack(&z, len, 4096).unwrap();
            assert!(back == data);
        }
        let mut data = text(4096 * 32);
        data[50_000..58_000].copy_from_slice(&noise(8000));
        let z = lzo_pack(&data, 4096).unwrap();
        assert!(z.len() < data.len());
        assert!(lzo_unpack(&z, data.len(), 4096).unwrap() == data);
    }

    #[test]
    fn a_stream_shorter_than_its_item_is_corrupt() {
        for kind in [COMPRESS_ZLIB, COMPRESS_LZO, COMPRESS_ZSTD] {
            let data = text(8192);
            let z = pack(kind, 0, &data, 4096).unwrap();
            // (zlib hands back what the stream holds, as before: the reader
            // refuses what it then lacks.)
            if kind != COMPRESS_ZLIB {
                assert!(
                    unpack(kind, &z, 8192 + 4096, 4096).is_err(),
                    "kind {}",
                    kind
                );
            }
            assert!(
                unpack(kind, &z[..z.len() / 2], 8192, 4096).is_err(),
                "kind {}",
                kind
            );
        }
    }

    #[test]
    fn garbage_is_refused_not_panicked_on() {
        for kind in [COMPRESS_ZLIB, COMPRESS_LZO, COMPRESS_ZSTD] {
            for seed in 0..64usize {
                let mut g = noise(4096 + seed);
                if kind == COMPRESS_LZO {
                    g[..4].copy_from_slice(&((100 + seed * 50) as u32).to_le_bytes());
                }
                let _ = unpack(kind, &g, 8192, 4096);
            }
        }
    }
}
