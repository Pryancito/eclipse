//! `/proc/interrupts`: how many of each interrupt each CPU has taken.
//!
//! In Linux's layout, so `cat`, `watch` and the scripts written against it
//! read it:
//!
//! ```text
//!            CPU0       CPU1       CPU2       CPU3
//!  30:      52311      51978      52004      51870   GICv2  timer
//!  33:         97         12          3          0   GICv2  uart
//! ```
//!
//! A header naming every CPU, then one row per interrupt that has fired, its
//! number, its count on each CPU, and the controller. The numbers are the
//! controller's own: the IDT vector on x86_64, the GIC interrupt id on aarch64
//! (SGIs 0..16, PPIs 16..32, SPIs from 32), the PLIC source on riscv64.
//! Ids past 255 are counted in `/proc/stat`'s `intr` but get no row here.

use alloc::{string::String, vec::Vec};
use core::fmt::Write as _;

/// The controller's name, for the column Linux puts the chip name in.
const CHIP: &str = if cfg!(target_arch = "aarch64") {
    "GICv2"
} else if cfg!(target_arch = "riscv64") {
    "PLIC"
} else {
    "APIC"
};

/// What a well-known id is, where the architecture fixes it.
fn label(v: u16) -> &'static str {
    if cfg!(target_arch = "aarch64") {
        match v {
            0 => "IPI",
            30 => "timer",
            33 => "uart",
            48..=79 => "virtio-mmio",
            _ => "",
        }
    } else {
        ""
    }
}

/// The file, for `ncpus` columns and `rows` of `(id, per-CPU counts)`.
pub(super) fn interrupts_text(ncpus: usize, rows: &[(u16, Vec<u32>)]) -> String {
    let mut s = String::new();
    let _ = write!(s, "    ");
    for cpu in 0..ncpus {
        let _ = write!(s, " {:>10}", alloc::format!("CPU{}", cpu));
    }
    s.push('\n');
    for (v, counts) in rows {
        let _ = write!(s, "{:>3}:", v);
        for cpu in 0..ncpus {
            let _ = write!(s, " {:>10}", counts.get(cpu).copied().unwrap_or(0));
        }
        let _ = writeln!(s, "   {:<6} {}", CHIP, label(*v));
    }
    // The row above ends in a space when the id has no label.
    s.lines()
        .map(str::trim_end)
        .fold(String::new(), |mut out, l| {
            out.push_str(l);
            out.push('\n');
            out
        })
}

/// `/proc/interrupts` now: one column per CPU up to the highest online one.
pub(super) fn proc_interrupts_content() -> String {
    let mask = kernel_hal::cpu_online_mask();
    let ncpus = (64 - mask.leading_zeros() as usize).max(1);
    interrupts_text(ncpus, &kernel_hal::kstats::irq_percpu(ncpus))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn a_header_per_cpu_and_a_row_per_interrupt() {
        let text = interrupts_text(2, &[(30, vec![5, 7]), (33, vec![1, 0])]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("CPU0") && lines[0].contains("CPU1"));
        let fields: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(&fields[..3], ["30:", "5", "7"]);
        assert_eq!(fields[3], CHIP);
        let fields: Vec<&str> = lines[2].split_whitespace().collect();
        assert_eq!(&fields[..3], ["33:", "1", "0"]);
    }

    #[test]
    fn a_short_row_reads_zero_for_the_missing_cpus() {
        let text = interrupts_text(3, &[(40, vec![9])]);
        let row: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(&row[..4], ["40:", "9", "0", "0"]);
    }

    #[test]
    fn no_line_ends_in_a_space() {
        let text = interrupts_text(1, &[(200, vec![1])]);
        assert!(text.lines().all(|l| !l.ends_with(' ')));
    }
}
