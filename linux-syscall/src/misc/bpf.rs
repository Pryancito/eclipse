//! `bpf(2)`: maps and programs. The checking and running is the `ebpf`
//! crate's (through `linux_object::bpf`); this is the system call: reading
//! `union bpf_attr`, who may ask for what, and the descriptors.
//!
//! Commands: `MAP_CREATE`, `MAP_LOOKUP_ELEM`, `MAP_UPDATE_ELEM`,
//! `MAP_DELETE_ELEM`, `MAP_GET_NEXT_KEY`, `MAP_LOOKUP_AND_DELETE_ELEM`
//! (hash), `MAP_FREEZE`, `PROG_LOAD`, `PROG_TEST_RUN` (socket filters) and
//! `OBJ_GET_INFO_BY_FD`. Any other is `EINVAL`, Linux's answer for a
//! command it does not have: pinning (no bpffs), BTF, links, attaching to
//! cgroups and perf events are not here.

use super::*;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;
use kbpf::ebpf::map::{Def, Map};
use kbpf::ebpf::verifier::{verify, Log, Options};
use linux_object::bpf::{self as kbpf, errno, BpfMap, BpfProg};
use linux_object::kmem::Charge;
use linux_object::process::CAP_SYS_ADMIN;

const MAP_CREATE: usize = 0;
const MAP_LOOKUP_ELEM: usize = 1;
const MAP_UPDATE_ELEM: usize = 2;
const MAP_DELETE_ELEM: usize = 3;
const MAP_GET_NEXT_KEY: usize = 4;
const PROG_LOAD: usize = 5;
const PROG_TEST_RUN: usize = 10;
const OBJ_GET_INFO_BY_FD: usize = 15;
const MAP_LOOKUP_AND_DELETE_ELEM: usize = 21;
const MAP_FREEZE: usize = 22;

/// `CAP_PERFMON` and `CAP_BPF`.
const CAP_PERFMON: u32 = 38;
const CAP_BPF: u32 = 39;

/// The bytes of `union bpf_attr` this kernel reads; a caller's larger
/// attr must be zero past it (`bpf_check_uarg_tail_zero`).
const ATTR_SIZE: usize = 168;

/// Little-endian field readers over the attr bytes.
fn u32_at(a: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(a[off..off + 4].try_into().unwrap())
}
fn u64_at(a: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(a[off..off + 8].try_into().unwrap())
}

fn copy_in(addr: u64, n: usize) -> LxResult<Vec<u8>> {
    if n == 0 {
        return Ok(Vec::new());
    }
    UserInPtr::<u8>::from(addr as usize)
        .read_array(n)
        .map_err(|_| LxError::EFAULT)
}

fn copy_out(addr: u64, data: &[u8]) -> LxResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    UserOutPtr::<u8>::from(addr as usize)
        .write_array(data)
        .map_err(|_| LxError::EFAULT)
}

impl Syscall<'_> {
    /// `bpf(cmd, attr, size)`.
    pub fn sys_bpf(&self, cmd: usize, attr: usize, size: usize) -> SysResult {
        let cmd = cmd as u32 as usize;
        let size = size as u32 as usize;
        info!("bpf: cmd={} attr={:#x} size={}", cmd, attr, size);
        let proc = self.linux_process();
        let capable = proc.capable(CAP_BPF) || proc.capable(CAP_SYS_ADMIN);
        if kbpf::unprivileged_disabled() != 0 && !capable {
            return Err(LxError::EPERM);
        }
        // `bpf_check_uarg_tail_zero`, then a copy of what we read.
        if size > 4096 {
            return Err(LxError::E2BIG);
        }
        let mut a = [0u8; ATTR_SIZE];
        let take = size.min(ATTR_SIZE);
        if take > 0 {
            a[..take].copy_from_slice(&copy_in(attr as u64, take)?);
        }
        if size > ATTR_SIZE {
            let rest = copy_in(attr as u64 + ATTR_SIZE as u64, size - ATTR_SIZE)?;
            if rest.iter().any(|&b| b != 0) {
                return Err(LxError::E2BIG);
            }
        }
        match cmd {
            MAP_CREATE => self.bpf_map_create(&a, capable),
            MAP_LOOKUP_ELEM => self.bpf_map_elem(&a, cmd),
            MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_GET_NEXT_KEY | MAP_LOOKUP_AND_DELETE_ELEM => {
                self.bpf_map_elem(&a, cmd)
            }
            MAP_FREEZE => {
                let m = self.bpf_map(u32_at(&a, 0))?;
                if m.map.frozen() {
                    return Err(LxError::EBUSY);
                }
                m.map.freeze();
                Ok(0)
            }
            PROG_LOAD => self.bpf_prog_load(
                &a,
                capable,
                proc.capable(CAP_PERFMON) || proc.capable(CAP_SYS_ADMIN),
            ),
            PROG_TEST_RUN => self.bpf_prog_test_run(attr, &a),
            OBJ_GET_INFO_BY_FD => self.bpf_obj_info(attr, &a),
            _ => Err(LxError::EINVAL),
        }
    }

    fn bpf_map(&self, fd: u32) -> LxResult<Arc<BpfMap>> {
        let f = self.linux_process().get_file_like((fd as usize).into())?;
        f.downcast_arc::<BpfMap>().map_err(|_| LxError::EINVAL)
    }

    fn bpf_map_create(&self, a: &[u8], capable: bool) -> SysResult {
        let mut name = [0u8; 16];
        name.copy_from_slice(&a[28..44]);
        // `bpf_obj_name_cpy`: letters, digits, `_` and `.`, NUL-ended.
        let end = name.iter().position(|&c| c == 0).ok_or(LxError::EINVAL)?;
        if !name[..end]
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
        {
            return Err(LxError::EINVAL);
        }
        let def = Def {
            map_type: u32_at(a, 0),
            key_size: u32_at(a, 4),
            value_size: u32_at(a, 8),
            max_entries: u32_at(a, 12),
            flags: u32_at(a, 16),
            name,
        };
        // `inner_map_fd`, `map_ifindex` (offload), `btf_fd` and the BTF
        // type ids: nothing here takes them.
        if [20usize, 44, 48, 52, 56, 60]
            .iter()
            .any(|&o| u32_at(a, o) != 0)
        {
            return Err(LxError::EINVAL);
        }
        // Unprivileged callers get the plain types (Linux: array, hash,
        // their per-CPU twins, ring buffers).
        let _ = capable;
        let bytes = def.check().map_err(errno)?;
        let charge = Charge::try_new(bytes)?;
        let map = Map::new(def).map_err(errno)?;
        let fd = self.linux_process().add_file(BpfMap::new(map, charge))?;
        Ok(fd.into())
    }

    fn bpf_map_elem(&self, a: &[u8], cmd: usize) -> SysResult {
        let m = self.bpf_map(u32_at(a, 0))?;
        let map = &m.map;
        let def = map.def;
        let (key, val, flags) = (u64_at(a, 8), u64_at(a, 16), u64_at(a, 24));
        let ks = def.key_size as usize;
        let vs = def.value_size as usize;
        let read_key = || copy_in(key, ks);
        let writing = matches!(
            cmd,
            MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_LOOKUP_AND_DELETE_ELEM
        );
        // `BPF_F_RDONLY` / `BPF_F_WRONLY` maps, and a frozen one.
        if writing && (def.flags & kbpf::ebpf::map::F_RDONLY != 0 || map.frozen()) {
            return Err(LxError::EPERM);
        }
        if matches!(
            cmd,
            MAP_LOOKUP_ELEM | MAP_LOOKUP_AND_DELETE_ELEM | MAP_GET_NEXT_KEY
        ) && def.flags & kbpf::ebpf::map::F_WRONLY != 0
        {
            return Err(LxError::EPERM);
        }
        match cmd {
            MAP_LOOKUP_ELEM => {
                // `BPF_F_LOCK` needs a spin lock in the value: none here.
                if flags != 0 {
                    return Err(LxError::EINVAL);
                }
                let k = read_key()?;
                let mut out = Vec::new();
                out.try_reserve_exact(vs).map_err(|_| LxError::ENOMEM)?;
                out.resize(vs, 0);
                map.lookup_copy(&k, &mut out).map_err(errno)?;
                copy_out(val, &out)?;
                Ok(0)
            }
            MAP_UPDATE_ELEM => {
                let k = read_key()?;
                let v = copy_in(val, vs)?;
                map.update(&k, &v, flags).map_err(errno)?;
                Ok(0)
            }
            MAP_DELETE_ELEM => {
                let k = read_key()?;
                map.delete(&k).map_err(errno)?;
                Ok(0)
            }
            MAP_LOOKUP_AND_DELETE_ELEM => {
                if def.map_type != kbpf::ebpf::map_type::HASH || flags != 0 {
                    return Err(LxError::EINVAL);
                }
                let k = read_key()?;
                let mut out = alloc::vec![0u8; vs];
                map.lookup_copy(&k, &mut out).map_err(errno)?;
                map.delete(&k).map_err(errno)?;
                copy_out(val, &out)?;
                Ok(0)
            }
            _ => {
                // MAP_GET_NEXT_KEY: `key` NULL asks for the first one.
                let k = if key == 0 { None } else { Some(read_key()?) };
                let mut out = alloc::vec![0u8; ks];
                map.next_key(k.as_deref(), &mut out).map_err(errno)?;
                copy_out(val, &out)?;
                Ok(0)
            }
        }
    }

    fn bpf_prog_load(&self, a: &[u8], capable: bool, leaks: bool) -> SysResult {
        let prog_type = u32_at(a, 0);
        let insn_cnt = u32_at(a, 4) as usize;
        let insns_ptr = u64_at(a, 8);
        let license = u64_at(a, 16);
        let log_level = u32_at(a, 24);
        let log_size = u32_at(a, 28) as usize;
        let log_buf = u64_at(a, 32);
        let prog_flags = u32_at(a, 44);
        let mut name = [0u8; 16];
        name.copy_from_slice(&a[48..64]);
        let end = name.iter().position(|&c| c == 0).ok_or(LxError::EINVAL)?;
        if !name[..end]
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
        {
            return Err(LxError::EINVAL);
        }
        if u32_at(a, 64) != 0 {
            return Err(LxError::EINVAL);
        }
        // `bpf_verifier_log_attr_valid`.
        if log_level != 0 || log_buf != 0 || log_size != 0 {
            if log_size < 128
                || log_size > (u32::MAX >> 2) as usize
                || log_level == 0
                || log_buf == 0
                || log_level & !0x7 != 0
            {
                return Err(LxError::EINVAL);
            }
        }
        // `BPF_F_STRICT_ALIGNMENT` and `BPF_F_ANY_ALIGNMENT` change nothing
        // here (the stack and the context are aligned-only, map values may
        // be unaligned); the rest are attach-time flags of program types
        // this kernel does not load.
        if prog_flags & !0x3 != 0 {
            return Err(LxError::EINVAL);
        }
        // BTF, func and line info, attach targets: not here.
        for off in [72usize, 88, 104, 108, 112] {
            if u32_at(a, off) != 0 {
                return Err(LxError::EINVAL);
            }
        }
        let limit = if capable {
            kbpf::ebpf::verifier::MAX_INSNS
        } else {
            kbpf::ebpf::verifier::MAX_INSNS_UNPRIV
        };
        if insn_cnt == 0 || insn_cnt > limit {
            return Err(LxError::E2BIG);
        }
        // The license must be a readable string (GPL or not changes nothing:
        // no helper here is GPL-only).
        if license != 0 {
            UserInPtr::<u8>::from(license as usize)
                .as_c_str()
                .map_err(|_| LxError::EFAULT)?;
        }
        let bytes = copy_in(insns_ptr, insn_cnt * 8)?;
        let insns = kbpf::ebpf::insn::decode(&bytes).ok_or(LxError::ENOMEM)?;
        drop(bytes);
        let opts = Options {
            prog_type,
            capable,
            leaks,
        };
        if !matches!(prog_type, kbpf::ebpf::prog_type::SOCKET_FILTER) && !capable {
            // `bpf_prog_load`: tracing types need `CAP_BPF` and
            // `CAP_PERFMON`; an unknown type is `EINVAL` either way.
            let known = matches!(
                prog_type,
                kbpf::ebpf::prog_type::KPROBE | kbpf::ebpf::prog_type::TRACEPOINT
            );
            return Err(if known {
                LxError::EPERM
            } else {
                LxError::EINVAL
            });
        }
        let charge = Charge::try_new(insn_cnt * 8 + 256)?;
        let proc = self.linux_process();
        let mut map_of = |fd: i32| -> Option<Arc<Map>> {
            if fd < 0 {
                return None;
            }
            let f = proc.get_file_like((fd as usize).into()).ok()?;
            f.downcast_arc::<BpfMap>().ok().map(|m| m.map.clone())
        };
        let mut log = Log::new(if log_level != 0 { log_size } else { 0 });
        let result = verify(&insns, &opts, &mut map_of, &mut log);
        if log_level != 0 {
            let mut text = log.text.into_bytes();
            text.truncate(log_size - 1);
            text.push(0);
            copy_out(log_buf, &text)?;
        }
        let prog = result.map_err(errno)?;
        let fd = proc.add_file(BpfProg::new(prog, name, charge))?;
        Ok(fd.into())
    }

    /// `BPF_PROG_TEST_RUN` of a socket filter: run it once (or `repeat`
    /// times) over `data_in`, answer r0 in `retval`.
    fn bpf_prog_test_run(&self, attr: usize, a: &[u8]) -> SysResult {
        let f = self
            .linux_process()
            .get_file_like((u32_at(a, 0) as usize).into())?;
        let prog = f.downcast_arc::<BpfProg>().map_err(|_| LxError::EINVAL)?;
        if prog.prog.prog_type != kbpf::ebpf::prog_type::SOCKET_FILTER {
            return Err(LxError::EOPNOTSUPP);
        }
        let size_in = u32_at(a, 8) as usize;
        let data_out = u64_at(a, 24);
        let repeat = u32_at(a, 32).max(1);
        // No context in or out, flags, cpu or batch for this type.
        if u32_at(a, 40) != 0 || u32_at(a, 44) != 0 || u32_at(a, 64) != 0 || u32_at(a, 68) != 0 {
            return Err(LxError::EINVAL);
        }
        // `bpf_prog_test_run_skb`: at least an Ethernet header, at most a page.
        if size_in < 14 || size_in > 4096 - 320 {
            return Err(LxError::EINVAL);
        }
        let data = copy_in(u64_at(a, 16), size_in)?;
        let env = kbpf::KernelEnv {
            socket_cookie: 0,
            socket_uid: 0,
        };
        let t0 = kernel_hal::timer::timer_now();
        let mut ret = 0;
        for _ in 0..repeat.min(1 << 20) {
            let mut ctx = kbpf::ebpf::ctx::SkBuff {
                len: size_in as u32,
                ..Default::default()
            }
            .to_bytes();
            ret = prog.run(&mut ctx, &data, &env).unwrap_or(0);
        }
        let ns = (kernel_hal::timer::timer_now() - t0).as_nanos() as u64 / repeat as u64;
        // retval, data_size_out, duration: written back into the attr.
        copy_out(attr as u64 + 4, &(ret as u32).to_ne_bytes())?;
        if data_out != 0 {
            let room = u32_at(a, 12) as usize;
            let n = if room == 0 {
                size_in
            } else {
                room.min(size_in)
            };
            copy_out(data_out, &data[..n])?;
        }
        copy_out(attr as u64 + 12, &(size_in as u32).to_ne_bytes())?;
        copy_out(
            attr as u64 + 36,
            &(ns.min(u32::MAX as u64) as u32).to_ne_bytes(),
        )?;
        Ok(0)
    }

    /// `BPF_OBJ_GET_INFO_BY_FD`: the head of `struct bpf_map_info` or
    /// `struct bpf_prog_info`, as much as `info_len` asks for.
    fn bpf_obj_info(&self, attr: usize, a: &[u8]) -> SysResult {
        let f = self
            .linux_process()
            .get_file_like((u32_at(a, 0) as usize).into())?;
        let len = u32_at(a, 4) as usize;
        let ptr = u64_at(a, 8);
        // What the caller put there stays (its buffer pointers and counts
        // for the arrays this kernel does not fill), but for our fields.
        let mut info = [0u8; 96];
        let given = len.min(80);
        info[..given].copy_from_slice(&copy_in(ptr, given)?);
        let put32 =
            |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_ne_bytes());
        let used = if let Ok(m) = f.clone().downcast_arc::<BpfMap>() {
            // struct bpf_map_info { type, id, key_size, value_size,
            // max_entries, map_flags, name[16], ... }
            let d = &m.map.def;
            put32(&mut info, 0, d.map_type);
            put32(&mut info, 4, m.map.id);
            put32(&mut info, 8, d.key_size);
            put32(&mut info, 12, d.value_size);
            put32(&mut info, 16, d.max_entries);
            put32(&mut info, 20, d.flags);
            info[24..40].copy_from_slice(&d.name);
            40
        } else if let Ok(p) = f.downcast_arc::<BpfProg>() {
            // struct bpf_prog_info { type, id, tag[8], jited_prog_len,
            // xlated_prog_len, jited_prog_insns, xlated_prog_insns,
            // load_time, created_by_uid, nr_map_ids, map_ids, name[16] }
            put32(&mut info, 0, p.prog.prog_type);
            put32(&mut info, 4, p.id);
            info[8..16].copy_from_slice(&p.tag);
            put32(&mut info, 20, (p.prog.insns.len() * 8) as u32);
            put32(&mut info, 52, 0);
            info[64..80].copy_from_slice(&p.name);
            80
        } else {
            return Err(LxError::EINVAL);
        };
        let n = len.min(used);
        copy_out(ptr, &info[..n])?;
        // `info_len` is written back as what was filled.
        copy_out(attr as u64 + 4, &(n as u32).to_ne_bytes())?;
        Ok(0)
    }
}
