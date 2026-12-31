//! Swap in compressed memory at boot: `/dev/zram0`, as Fedora's
//! `zram-generator`, ChromeOS and Android set it up.
//!
//! The device takes half the RAM, up to 8 GiB, of *uncompressed* pages; it
//! holds no memory until a page goes out to it, and a page out there takes a
//! third to a quarter of its size. Priority 100 puts it before a disk swap
//! partition, which the slower disk then only sees once zram is full.
//!
//! `zram=off` on the kernel command line leaves it off; `zram=<size>`
//! (`512M`, `2G`) sets the size instead. A boot where `/dev/zram0` is
//! already swap, or has a size (someone set it up before init), is left
//! alone.

use std::fs;
use std::io::{Seek, SeekFrom, Write};

const PAGE: usize = 4096;
/// The most the device takes: `zram-generator`'s cap.
const MAX_BYTES: u64 = 8 << 30;
/// `SWAP_FLAG_PREFER` and the priority, as `swapon -p 100`.
const SWAP_FLAG_PREFER: i32 = 0x8000;
const PRIORITY: i32 = 100;

/// The device's size in bytes for a machine of `mem_total_kb` and a kernel
/// command line `cmdline`: `None` when it stays off.
pub(crate) fn size_for(mem_total_kb: u64, cmdline: &str) -> Option<u64> {
    let bytes = match crate::cmdline_value(cmdline, "zram=") {
        Some("off") | Some("0") => return None,
        Some(v) => parse_size(v)?,
        None => (mem_total_kb * 1024 / 2).min(MAX_BYTES),
    };
    // At least the header page and one page to swap to.
    let bytes = bytes / PAGE as u64 * PAGE as u64;
    (bytes >= 2 * PAGE as u64).then_some(bytes)
}

/// `512M`, `2G`, `65536K` or a plain byte count.
fn parse_size(text: &str) -> Option<u64> {
    let t = text.trim();
    let (digits, shift) = match t.as_bytes().last()? {
        b'k' | b'K' => (&t[..t.len() - 1], 10),
        b'm' | b'M' => (&t[..t.len() - 1], 20),
        b'g' | b'G' => (&t[..t.len() - 1], 30),
        _ => (t, 0),
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// The first page of a swap area of `bytes`, as `mkswap` writes it: a
/// version 1 header at 1 KiB and the `SWAPSPACE2` magic at the page's end.
pub(crate) fn swap_header(bytes: u64, uuid: [u8; 16]) -> Vec<u8> {
    let mut page = vec![0u8; PAGE];
    let last_page = (bytes / PAGE as u64 - 1) as u32;
    page[1024..1028].copy_from_slice(&1u32.to_ne_bytes());
    page[1028..1032].copy_from_slice(&last_page.to_ne_bytes());
    // nr_badpages stays 0.
    page[1036..1052].copy_from_slice(&uuid);
    page[1052..1057].copy_from_slice(b"zram0");
    page[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    page
}

/// Whether `/proc/swaps` (`swaps`) already lists the device.
pub(crate) fn already_swap(swaps: &str) -> bool {
    swaps
        .lines()
        .skip(1)
        .any(|l| l.split_whitespace().next() == Some("/dev/zram0"))
}

/// Set it up, saying on the console what it did.
pub(crate) fn start() {
    let cmdline = crate::read_cmdline();
    let mem_kb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0);
    let Some(bytes) = size_for(mem_kb, &cmdline) else {
        crate::log("zram: off (zram=off, or no RAM size)");
        return;
    };
    let sys = "/sys/block/zram0";
    if fs::metadata(sys).is_err() {
        crate::log("zram: no /dev/zram0 in this kernel");
        return;
    }
    if already_swap(&fs::read_to_string("/proc/swaps").unwrap_or_default())
        || fs::read_to_string(format!("{sys}/disksize"))
            .map(|s| s.trim() != "0")
            .unwrap_or(true)
    {
        crate::log("zram: /dev/zram0 already set up, left alone");
        return;
    }
    match set_up(sys, bytes) {
        Ok(()) => crate::log(&format!(
            "zram: {} MiB of swap in compressed memory on /dev/zram0",
            bytes >> 20
        )),
        Err(e) => crate::log(&format!("zram: not set up: {e}")),
    }
}

fn set_up(sys: &str, bytes: u64) -> std::io::Result<()> {
    fs::write(format!("{sys}/disksize"), format!("{bytes}\n"))?;
    let mut uuid = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut uuid);
    }
    let mut dev = fs::OpenOptions::new().write(true).open("/dev/zram0")?;
    dev.seek(SeekFrom::Start(0))?;
    dev.write_all(&swap_header(bytes, uuid))?;
    dev.sync_all()?;
    drop(dev);
    let path = c"/dev/zram0";
    // SAFETY: a NUL-terminated path and a flag word; the call reads only them.
    let rc = unsafe { libc::swapon(path.as_ptr(), SWAP_FLAG_PREFER | PRIORITY) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::write(format!("{sys}/reset"), "1\n");
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB_KB: u64 = 1 << 20;

    #[test]
    fn half_the_ram_up_to_eight_gib() {
        assert_eq!(size_for(4 * GIB_KB, ""), Some(2 << 30));
        assert_eq!(size_for(64 * GIB_KB, "LOG=warn"), Some(8 << 30));
        assert_eq!(size_for(0, ""), None, "no RAM size read");
    }

    #[test]
    fn the_command_line_turns_it_off_or_sizes_it() {
        assert_eq!(size_for(4 * GIB_KB, "LOG=warn:zram=off"), None);
        assert_eq!(size_for(4 * GIB_KB, "zram=0"), None);
        assert_eq!(size_for(4 * GIB_KB, "zram=512M"), Some(512 << 20));
        assert_eq!(size_for(4 * GIB_KB, "quiet zram=3G"), Some(3 << 30));
        assert_eq!(
            size_for(4 * GIB_KB, "zram=10000"),
            Some(8192),
            "whole pages"
        );
        assert_eq!(size_for(4 * GIB_KB, "zram=lots"), None);
        assert_eq!(size_for(4 * GIB_KB, "zram=4K"), None, "no page to swap to");
    }

    #[test]
    fn the_header_is_the_one_mkswap_writes() {
        let h = swap_header(16 << 20, [7; 16]);
        assert_eq!(h.len(), PAGE);
        assert_eq!(&h[PAGE - 10..], b"SWAPSPACE2");
        assert_eq!(u32::from_ne_bytes(h[1024..1028].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_ne_bytes(h[1028..1032].try_into().unwrap()),
            4095,
            "last_page is the index of the last page"
        );
        assert_eq!(&h[1032..1036], &[0; 4], "no bad pages");
        assert_eq!(&h[1036..1052], &[7; 16]);
        assert!(
            h[..1024].iter().all(|&b| b == 0),
            "the boot block is left blank"
        );
    }

    #[test]
    fn a_device_already_swap_is_seen_in_proc_swaps() {
        let head = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n";
        assert!(!already_swap(head));
        assert!(already_swap(&format!(
            "{head}/dev/zram0                              partition\t3145724\t\t0\t\t-2\n"
        )));
        assert!(!already_swap(&format!(
            "{head}/dev/sda3                               partition\t1000\t\t0\t\t-2\n"
        )));
    }
}
