//! The two images, read back the way glibc's `_dl_discover_osversion` and
//! `setup_vdso` read them.

use super::*;

fn u16at(b: &[u8], at: usize) -> usize {
    u16::from_le_bytes([b[at], b[at + 1]]) as usize
}
fn u32at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The ABI in the `PT_NOTE`'s "Linux" note, glibc's way: walk the program
/// headers, find `PT_NOTE`, compare the note header and name, read the word.
/// `(phoff, phentsize, phnum)` and how to read a `p_offset` / `p_memsz`.
fn glibc_osversion(b: &[u8], wide: bool) -> Option<u32> {
    let (phoff, ent, num) = if wide {
        (u32at(b, 32) as usize, u16at(b, 54), u16at(b, 56))
    } else {
        (u32at(b, 28) as usize, u16at(b, 42), u16at(b, 44))
    };
    let mut seen = [0u32; 3];
    for i in 0..num {
        let ph = phoff + i * ent;
        let ty = u32at(b, ph);
        seen[i] = ty;
        if ty != PT_NOTE {
            continue;
        }
        let (vaddr, memsz) = if wide {
            (u32at(b, ph + 16) as usize, u32at(b, ph + 40) as usize)
        } else {
            (u32at(b, ph + 8) as usize, u32at(b, ph + 20) as usize)
        };
        assert!(vaddr + memsz <= b.len(), "the note is past the image");
        let note = &b[vaddr..vaddr + memsz];
        let header = [6u32, 4, 0];
        if (0..3).all(|k| u32at(note, k * 4) == header[k]) && &note[12..20] == b"Linux\0\0\0" {
            return Some(u32at(note, 20));
        }
    }
    assert_eq!(seen, [PT_LOAD, PT_DYNAMIC, PT_NOTE]);
    None
}

#[test]
fn both_images_carry_an_abi_glibc_accepts() {
    let at_least_3_2 = (3 << 16) | (2 << 8);
    let wide = image64(EM_HOST);
    let narrow = image32();
    assert_eq!(glibc_osversion(&wide, true), Some(LINUX_ABI));
    assert_eq!(glibc_osversion(&narrow, false), Some(LINUX_ABI));
    assert!(LINUX_ABI >= at_least_3_2);
}

#[test]
fn the_headers_say_what_glibc_and_musl_check() {
    let wide = image64(EM_HOST);
    assert_eq!(&wide[..7], &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    assert_eq!(u16at(&wide, 18) as u16, EM_HOST);
    let narrow = image32();
    assert_eq!(&narrow[..7], &[0x7f, b'E', b'L', b'F', 1, 1, 1]);
    assert_eq!(u16at(&narrow, 18) as u16, EM_I386);
    // The dynamic section is a lone DT_NULL: no symbols to find.
    assert!(wide[64 + 3 * 56..64 + 3 * 56 + 16].iter().all(|&x| x == 0));
    assert!(narrow[52 + 96..52 + 96 + 8].iter().all(|&x| x == 0));
    // The PT_LOAD starts at 0 and covers the whole image (musl's base).
    assert_eq!(u32at(&wide, 64 + 32), IMAGE64_LEN as u32);
    assert_eq!(u32at(&narrow, 52 + 16), IMAGE32_LEN as u32);
}

/// i386 glibc calls `e_entry` for every system call: it must be
/// `int $0x80; ret`, inside the mapped segment.
#[test]
fn the_i386_entry_point_is_a_kernel_vsyscall() {
    let narrow = image32();
    let entry = u32at(&narrow, 24) as usize;
    assert!(entry + 3 <= IMAGE32_LEN);
    assert_eq!(&narrow[entry..entry + 3], &[0xcd, 0x80, 0xc3]);
}
