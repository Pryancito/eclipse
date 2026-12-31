//! CRC32C (Castagnoli) used by btrfs for tree-block / superblock checksums
//! and for directory name hashes.

const POLY: u32 = 0x82F6_3B78; // reflected 0x1EDC6F41

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Slicing-by-8 tables: `TABLES[k][i]` is the CRC of byte `i` followed by
/// `k` zero bytes, so eight bytes are folded in per step instead of one.
const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = make_table();
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = make_tables();

/// Raw CRC32C update without initial/final inversion (matches the kernel's
/// `crc32c(seed, data, len)`).
///
/// Eight bytes a step (slicing-by-8): every tree block a commit writes is
/// summed whole, and the byte-at-a-time loop was a quarter of an
/// fsync-heavy workload once each commit copies the blocks it changes.
#[allow(clippy::chunks_exact_to_as_chunks)]
pub fn crc32c_update(seed: u32, data: &[u8]) -> u32 {
    let t = &TABLES;
    let mut crc = seed;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        crc = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][c[4] as usize]
            ^ t[2][c[5] as usize]
            ^ t[1][c[6] as usize]
            ^ t[0][c[7] as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ b as u32) & 0xff) as usize];
    }
    crc
}

/// Standard CRC32C (init `!0`, final inversion) — what btrfs stores in
/// superblock and tree-block checksum fields.
pub fn checksum(data: &[u8]) -> u32 {
    !crc32c_update(!0, data)
}

/// btrfs directory entry name hash: `crc32c((u32)~1, name, len)` with no
/// final inversion.
pub fn name_hash(name: &[u8]) -> u64 {
    crc32c_update(!1u32, name) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        // iSCSI CRC32C of "123456789" is 0xE3069283.
        assert_eq!(checksum(b"123456789"), 0xE306_9283);
        // btrfs name hash of "default" (as used by mkfs for the default
        // subvolume dir item) is 0x8dbfc2d2.
        assert_eq!(name_hash(b"default"), 0x8dbf_c2d2);
    }

    /// The eight-at-a-time loop agrees with the byte-at-a-time definition
    /// for every length and alignment around its step.
    #[test]
    fn slicing_matches_bytewise() {
        let table = make_table();
        let data: alloc::vec::Vec<u8> = (0..300u32).map(|i| (i * 131 + 7) as u8).collect();
        for start in 0..9 {
            for len in 0..(data.len() - start) {
                let d = &data[start..start + len];
                let mut want = 0x1234_5678u32;
                for &b in d {
                    want = (want >> 8) ^ table[((want ^ b as u32) & 0xff) as usize];
                }
                assert_eq!(
                    crc32c_update(0x1234_5678, d),
                    want,
                    "start {start} len {len}"
                );
            }
        }
    }
}
