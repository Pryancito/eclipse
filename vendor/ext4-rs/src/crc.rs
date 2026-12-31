//! The checksums ext4 keeps: CRC32C (`metadata_csum`) and CRC16
//! (`gdt_csum`, group descriptors only).

const fn table32() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn table16() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u16;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xA001
            } else {
                c >> 1
            };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

/// The slicing-by-8 tables: `T8[k][i]` is the CRC of byte `i` followed by
/// `k` zero bytes, so eight bytes go through in one step.
const fn tables8() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = table32();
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

static T8: [[u32; 256]; 8] = tables8();
static T16: [u16; 256] = table16();

/// Linux's `crc32c(crc, data, len)`: no inversion in or out, as
/// `ext4_chksum` uses it.
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    let t = &T8;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize]
            ^ t[2][((hi >> 8) & 0xff) as usize]
            ^ t[1][((hi >> 16) & 0xff) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ b as u32) & 0xff) as usize];
    }
    crc
}

/// Linux's `crc16(crc, data, len)` (polynomial 0x8005, reflected).
pub fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = (crc >> 8) ^ T16[((crc ^ b as u16) & 0xff) as usize];
    }
    crc
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_values() {
        // RFC 3720's CRC32C of "123456789" is 0xE3069283 with inversion.
        assert_eq!(!super::crc32c(!0, b"123456789"), 0xE306_9283);
        // CRC-16/ARC of "123456789".
        assert_eq!(super::crc16(0, b"123456789"), 0xBB3D);
    }

    /// Eight bytes a step gives what one byte a step gives, at every
    /// length and seed.
    #[test]
    fn sliced_is_bytewise() {
        let bytewise = |mut crc: u32, data: &[u8]| {
            for &b in data {
                crc = (crc >> 8) ^ super::T8[0][((crc ^ b as u32) & 0xff) as usize];
            }
            crc
        };
        let data: alloc::vec::Vec<u8> = (0..300u32).map(|i| (i * 7919 % 251) as u8).collect();
        for len in 0..data.len() {
            for seed in [0, !0, 0x1234_5678] {
                assert_eq!(
                    super::crc32c(seed, &data[..len]),
                    bytewise(seed, &data[..len])
                );
            }
        }
    }
}
