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

static T32: [u32; 256] = table32();
static T16: [u16; 256] = table16();

/// Linux's `crc32c(crc, data, len)`: no inversion in or out, as
/// `ext4_chksum` uses it.
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = (crc >> 8) ^ T32[((crc ^ b as u32) & 0xff) as usize];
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
}
