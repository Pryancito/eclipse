//! `/proc/cpuinfo`: one block per CPU, each ended by a blank line.

use alloc::string::String;

/// The whole file.
pub(super) fn proc_cpuinfo_content() -> String {
    let mut brand = kernel_hal::cpu::cpu_brand();
    if brand.is_empty() {
        brand = "Eclipse CPU".into();
    }
    let cpu_count = kernel_hal::cpu::cpu_count() as usize;
    // Feature flags the kernel has made usable. Missing this line made Ollama
    // (and anything that greps `flags`) guess wrong and load an AVX2/CUDA
    // runner that then died with SIGILL (`illegal instruction`).
    let flags = kernel_hal::cpu::cpuinfo_flags();
    // CPUID leaf 0, not a constant: an AMD machine said `GenuineIntel`, and
    // what keys off `vendor_id` (mesa, ollama, `lscpu`) took the wrong path.
    let mut vendor = kernel_hal::cpu::cpu_vendor();
    if vendor.is_empty() {
        vendor = "unknown".into();
    }
    let (family, model, stepping) = signature(kernel_hal::cpu::cpu_signature());
    let sizes = Sizes::read();
    let mut s = String::new();
    for i in 0..cpu_count {
        #[cfg(target_arch = "x86_64")]
        {
            use core::fmt::Write;
            // One package: every CPU has `physical id` 0, its own `core id`,
            // and `siblings` = `cpu cores` = the count. `show_cpuinfo` ends
            // each block with a blank line, which is what `lscpu` and every
            // `awk -v RS=` parser split the file on.
            let _ = writeln!(
                s,
                "processor\t: {}\n\
                 vendor_id\t: {}\n\
                 cpu family\t: {}\n\
                 model\t\t: {}\n\
                 model name\t: {}\n\
                 stepping\t: {}\n\
                 cpu MHz\t\t: {:.3}\n\
                 cache size\t: 4096 KB\n\
                 physical id\t: 0\n\
                 siblings\t: {}\n\
                 core id\t\t: {}\n\
                 cpu cores\t: {}\n\
                 apicid\t\t: {}\n\
                 initial apicid\t: {}\n\
                 fpu\t\t: yes\n\
                 fpu_exception\t: yes\n\
                 cpuid level\t: {}\n\
                 wp\t\t: yes\n\
                 flags\t\t: {}\n\
                 bogomips\t: {:.2}\n\
                 clflush size\t: {}\n\
                 cache_alignment\t: {}\n\
                 address sizes\t: {} bits physical, {} bits virtual\n\
                 power management:\n",
                i,
                vendor,
                family,
                model,
                brand,
                stepping,
                kernel_hal::cpu::cpu_frequency() as f64,
                cpu_count,
                i,
                cpu_count,
                i,
                i,
                sizes.cpuid_level,
                flags,
                // `calibrate_delay`'s loops_per_jiffy shown as MHz * 2.
                kernel_hal::cpu::cpu_frequency() as f64 * 2.0,
                sizes.clflush,
                sizes.clflush,
                sizes.phys_bits,
                sizes.virt_bits
            );
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            use core::fmt::Write;
            let _ = writeln!(
                s,
                "processor\t: {}\n\
                 model name\t: {}\n\
                 cpu cores\t: {}\n",
                i, brand, cpu_count
            );
            let _ = &vendor;
            let _ = (family, model, stepping, &sizes);
            let _ = flags; // unused on non-x86 until we grow a flags path
        }
    }
    s
}

/// `cpu family`, `model` and `stepping` out of CPUID leaf 1 `EAX`, as
/// `x86_family` and `x86_model` read it: the extended family counts only
/// for family 15, the extended model for families 6 and 15. `lscpu` and
/// every library that picks a code path by CPU model read these lines.
fn signature(eax: u32) -> (u32, u32, u32) {
    let stepping = eax & 0xf;
    let mut family = (eax >> 8) & 0xf;
    let mut model = (eax >> 4) & 0xf;
    if family == 0xf {
        family += (eax >> 20) & 0xff;
    }
    if family >= 6 {
        model += ((eax >> 16) & 0xf) << 4;
    }
    (family, model, stepping)
}

/// What `/proc/cpuinfo` reads off CPUID besides the signature.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
struct Sizes {
    /// Leaf 0 `EAX`: the highest basic leaf.
    cpuid_level: u32,
    /// Leaf 1 `EBX[15:8]` times 8: `clflush size` and `cache_alignment`.
    clflush: u32,
    /// Leaf `0x80000008` `EAX[7:0]` and `EAX[15:8]`.
    phys_bits: u32,
    virt_bits: u32,
}

impl Sizes {
    fn read() -> Self {
        Self::from_leaves(
            kernel_hal::cpu::cpuid(0)[0],
            kernel_hal::cpu::cpuid(1)[1],
            kernel_hal::cpu::cpuid(0x8000_0008)[0],
        )
    }

    /// As `get_cpu_address_sizes` and `detect_extended_topology` read them;
    /// with no leaf to read, Linux's defaults: 64-byte lines, 36 and 48 bits.
    fn from_leaves(level: u32, leaf1_ebx: u32, ext8_eax: u32) -> Self {
        let clflush = ((leaf1_ebx >> 8) & 0xff) * 8;
        let (phys, virt) = (ext8_eax & 0xff, (ext8_eax >> 8) & 0xff);
        Self {
            cpuid_level: level,
            clflush: if clflush == 0 { 64 } else { clflush },
            phys_bits: if phys == 0 { 36 } else { phys },
            virt_bits: if virt == 0 { 48 } else { virt },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gVisor `ProcCpuinfo.RequiredFieldsArePresent`; the numbers are those
    /// of a Haswell (`0x306c3`: family 6, model 60, stepping 3) and a Zen 2
    /// (`0x830f10`: family 23, model 49, stepping 0).
    /// Haswell's leaves: 13 basic leaves, CLFLUSH of 8 eight-byte units,
    /// 39/48 address bits; and Linux's defaults when there are none.
    #[test]
    fn sizes_come_from_their_leaves_or_linux_defaults() {
        let s = Sizes::from_leaves(13, 0x0001_0800, 0x0000_3027);
        assert_eq!(
            (s.cpuid_level, s.clflush, s.phys_bits, s.virt_bits),
            (13, 64, 39, 48)
        );
        let d = Sizes::from_leaves(0, 0, 0);
        assert_eq!((d.clflush, d.phys_bits, d.virt_bits), (64, 36, 48));
    }

    /// Every field gVisor's `required_fields` lists for x86_64, which
    /// `show_cpuinfo` prints unconditionally.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn every_field_linux_always_prints_is_there() {
        let s = proc_cpuinfo_content();
        for f in [
            "processor",
            "vendor_id",
            "cpu family",
            "model\t\t:",
            "model name",
            "stepping",
            "cpu MHz",
            "cache size",
            "physical id",
            "siblings",
            "core id",
            "cpu cores",
            "apicid\t\t:",
            "initial apicid",
            "fpu\t\t:",
            "fpu_exception",
            "cpuid level",
            "wp",
            "bogomips",
            "clflush size",
            "cache_alignment",
            "address sizes",
            "power management",
        ] {
            assert!(s.contains(f), "{}", f);
        }
    }

    #[test]
    fn family_model_and_stepping_are_read_as_linux_reads_them() {
        assert_eq!(signature(0x0003_06c3), (6, 60, 3));
        assert_eq!(signature(0x0083_0f10), (23, 49, 0));
        assert_eq!(signature(0), (0, 0, 0));
        #[cfg(target_arch = "x86_64")]
        {
            let s = proc_cpuinfo_content();
            for key in ["cpu family\t: ", "model\t\t: ", "stepping\t: "] {
                assert!(s.contains(key), "{}", key);
            }
        }
    }

    /// `show_cpuinfo` ends every block with a blank line, which is what
    /// `lscpu` and `awk -v RS=` split on; one package, so `physical id` 0.
    #[test]
    fn every_cpu_is_its_own_block_ended_by_a_blank_line() {
        let s = proc_cpuinfo_content();
        let blocks: alloc::vec::Vec<&str> = s.split("\n\n").filter(|b| !b.is_empty()).collect();
        assert_eq!(blocks.len(), kernel_hal::cpu::cpu_count() as usize, "{}", s);
        assert!(s.ends_with("\n\n"), "the last block is ended too: {:?}", s);
        for (i, block) in blocks.iter().enumerate() {
            assert!(
                block.starts_with(&alloc::format!("processor\t: {i}\n")),
                "{}",
                block
            );
            #[cfg(target_arch = "x86_64")]
            {
                assert!(block.contains("\nphysical id\t: 0\n"), "{}", block);
                assert!(
                    block.contains(&alloc::format!("\ncore id\t\t: {i}\n")),
                    "{}",
                    block
                );
                assert!(!block.contains("vendor_id\t: \n"), "{}", block);
            }
        }
    }
}
