//! `io_uring_register(2)`: what a ring is given (buffers, files, buffer
//! rings, restrictions, sizes) and what it is asked (probe, query).

use super::*;

impl Syscall<'_> {
    /// `io_uring_register(fd, opcode, arg, nr_args)`.
    pub async fn sys_io_uring_register(
        &mut self,
        fd: usize,
        opcode: u32,
        arg: usize,
        nr: u32,
    ) -> SysResult {
        let registered = opcode & IORING_REGISTER_USE_REGISTERED_RING != 0;
        let opcode = opcode & !IORING_REGISTER_USE_REGISTERED_RING;
        if fd as i32 == -1 && !registered {
            // No ring: `io_uring_register_blind`, under the task's own
            // register restrictions.
            if let Some(r) = self.linux_process().io_uring_restrict() {
                if r.reg_registered && (opcode as usize >= 256 || !r.register_op[opcode as usize]) {
                    return Err(LxError::EACCES);
                }
            }
            return match opcode {
                11 => self.task_restrictions(arg, nr),
                37 => self.task_bpf_filter(arg, nr),
                IORING_REGISTER_SEND_MSG_RING => self.sync_msg_ring(arg, nr),
                IORING_REGISTER_QUERY => query(arg, nr),
                _ => Err(LxError::EINVAL),
            };
        }
        let file = ring_of(self.linux_process(), fd, registered).map_err(|e| {
            if registered && e == LxError::EINVAL {
                LxError::EINVAL
            } else if e == LxError::EINVAL {
                LxError::EBADF
            } else {
                e
            }
        })?;
        let ring = file.ring.clone();
        if let Some(r) = ring.restrictions.lock().as_ref() {
            // A disabled ring is exempt from its own register restrictions,
            // not from those of its task.
            if r.reg_registered
                && (ring.enabled.load(Ordering::Acquire) || r.inherited)
                && (opcode as usize >= 256 || !r.register_op[opcode as usize])
            {
                return Err(LxError::EACCES);
            }
        }
        match opcode {
            0 => self.register_buffers(&ring, arg, nr, None),
            1 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut b = ring.buffers.lock();
                if b.is_empty() {
                    return Err(LxError::ENXIO);
                }
                b.clear();
                drop(b);
                ring.release_all_tags(&ring.buf_tags);
                Ok(0)
            }
            2 => {
                self.files_limits(&ring, nr)?;
                let fds = UserInPtr::<i32>::from(arg).read_array(nr as usize)?;
                self.register_files(&ring, Some(&fds), nr, None)
            }
            3 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut f = ring.files.lock();
                if f.is_empty() {
                    return Err(LxError::ENXIO);
                }
                f.clear();
                drop(f);
                *ring.file_alloc.lock() = (0, 0);
                ring.release_all_tags(&ring.file_tags);
                Ok(0)
            }
            4 | 7 => {
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let efd = UserInPtr::<i32>::from(arg).read()?;
                let mut slot = ring.eventfd.lock();
                if slot.is_some() {
                    return Err(LxError::EBUSY);
                }
                let f = self.linux_process().get_file_like(efd.into())?;
                let e = f.downcast_arc::<EventFd>().map_err(|_| LxError::EINVAL)?;
                *slot = Some((e, opcode == 7));
                Ok(0)
            }
            5 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                match ring.eventfd.lock().take() {
                    Some(_) => Ok(0),
                    None => Err(LxError::ENXIO),
                }
            }
            6 => {
                // `struct io_uring_files_update { u32 offset; u32 resv; u64 fds; }`.
                let w = UserInPtr::<[u64; 2]>::from(arg).read()?;
                if w[0] >> 32 != 0 {
                    return Err(LxError::EINVAL);
                }
                if nr == 0 {
                    return Err(LxError::EINVAL);
                }
                update_bounds(ring.files.lock().len(), w[0] as u32, nr)?;
                let fds = UserInPtr::<i32>::from(w[1] as usize).read_array(nr as usize)?;
                self.update_files(&ring, w[0] as u32, &fds, None)
            }
            8 => probe(arg, nr),
            9 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut p = ring.personalities.lock();
                let id = (1..=u16::MAX)
                    .find(|i| !p.contains_key(i))
                    .ok_or(LxError::EBUSY)?;
                p.insert(id, self.linux_process().save_creds());
                Ok(id as usize)
            }
            10 => {
                if arg != 0 {
                    return Err(LxError::EINVAL);
                }
                match ring.personalities.lock().remove(&(nr as u16)) {
                    Some(_) => Ok(0),
                    None => Err(LxError::EINVAL),
                }
            }
            11 => register_restrictions(&ring, arg, nr),
            37 => super::bpf_filter::ring_bpf_filter(&ring, arg, nr),
            12 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                if ring.enabled.load(Ordering::Acquire) {
                    return Err(LxError::EBADFD);
                }
                ring.enabled.store(true, Ordering::Release);
                claim_submitter(&ring, self.thread.id());
                if ring.flags & IORING_SETUP_SQPOLL != 0 && ring.sqpoll.lock().is_none() {
                    self.start_sqpoll(&ring);
                }
                Ok(0)
            }
            13 | 15 => {
                // `struct io_uring_rsrc_register { u32 nr; u32 flags; u64
                // resv2; u64 data; u64 tags; }`.
                if nr as usize != 32 {
                    return Err(LxError::EINVAL);
                }
                let w = UserInPtr::<[u64; 4]>::from(arg).read()?;
                let (n, flags) = (w[0] as u32, (w[0] >> 32) as u32);
                if flags & !1 != 0 || w[1] != 0 {
                    return Err(LxError::EINVAL);
                }
                let sparse = flags & 1 != 0;
                if sparse && (w[2] != 0 || w[3] != 0) {
                    return Err(LxError::EINVAL);
                }
                let tags = if w[3] != 0 && n != 0 && n <= MAX_FIXED_FILES {
                    Some(UserInPtr::<u64>::from(w[3] as usize).read_array(n as usize)?)
                } else {
                    None
                };
                if opcode == 13 {
                    self.files_limits(&ring, n)?;
                    let fds = if sparse {
                        None
                    } else {
                        Some(UserInPtr::<i32>::from(w[2] as usize).read_array(n as usize)?)
                    };
                    self.register_files(&ring, fds.as_deref(), n, tags.as_deref())
                } else if sparse {
                    let mut b = ring.buffers.lock();
                    if !b.is_empty() {
                        return Err(LxError::EBUSY);
                    }
                    if n == 0 || n > MAX_REG_BUFFERS {
                        return Err(LxError::EINVAL);
                    }
                    *b = vec![FixedBuf::default(); n as usize];
                    ring.set_tags(&ring.buf_tags, n as usize, None);
                    Ok(0)
                } else {
                    self.register_buffers(&ring, w[2] as usize, n, tags.as_deref())
                }
            }
            14 | 16 => {
                // `struct io_uring_rsrc_update2 { u32 offset; u32 resv; u64
                // data; u64 tags; u32 nr; u32 resv2; }`.
                if nr as usize != 32 {
                    return Err(LxError::EINVAL);
                }
                let w = UserInPtr::<[u64; 4]>::from(arg).read()?;
                let offset = w[0] as u32;
                let n = w[3] as u32;
                if w[0] >> 32 != 0 || w[3] >> 32 != 0 {
                    return Err(LxError::EINVAL);
                }
                let tags = if w[2] != 0 {
                    Some(UserInPtr::<u64>::from(w[2] as usize).read_array(n as usize)?)
                } else {
                    None
                };
                if opcode == 14 {
                    update_bounds(ring.files.lock().len(), offset, n)?;
                    let fds = UserInPtr::<i32>::from(w[1] as usize).read_array(n as usize)?;
                    self.update_files(&ring, offset, &fds, tags.as_deref())
                } else {
                    self.update_buffers(&ring, offset, w[1] as usize, n, tags.as_deref())
                }
            }
            17 => {
                // `IORING_REGISTER_IOWQ_AFF`: `arg` is a CPU mask of `nr`
                // bytes for the ring's workers.
                if arg == 0 || nr == 0 {
                    return Err(LxError::EINVAL);
                }
                let bytes = UserInPtr::<u8>::from(arg).read_array((nr as usize).min(8))?;
                let mut mask = 0u64;
                for (i, b) in bytes.iter().enumerate() {
                    mask |= (*b as u64) << (i * 8);
                }
                let mask = mask & kernel_hal::cpu_online_mask();
                if mask == 0 {
                    return Err(LxError::EINVAL);
                }
                ring.iowq_aff.store(mask, Ordering::Release);
                self.apply_iowq_aff(&ring, mask);
                Ok(0)
            }
            18 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                ring.iowq_aff.store(0, Ordering::Release);
                self.apply_iowq_aff(&ring, kernel_hal::cpu_online_mask());
                Ok(0)
            }
            19 => {
                if nr != 2 {
                    return Err(LxError::EINVAL);
                }
                let new = UserInPtr::<[u32; 2]>::from(arg).read()?;
                let old = {
                    let mut m = ring.iowq_max.lock();
                    let old = *m;
                    for i in 0..2 {
                        if new[i] != 0 {
                            m[i] = new[i];
                        }
                    }
                    old
                };
                let cpus = kernel_hal::cpu::cpu_count() as u32;
                let out = [
                    if old[0] == 0 { cpus } else { old[0] },
                    if old[1] == 0 { 1024 } else { old[1] },
                ];
                UserOutPtr::<[u32; 2]>::from(arg).write(out)?;
                Ok(0)
            }
            20 | 21 => self.register_ring_fds(&file, opcode == 20, arg, nr),
            22 => register_buf_ring(&ring, arg, nr),
            23 => {
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let r = UserInPtr::<[u64; 5]>::from(arg).read()?;
                let bgid = (r[1] >> 32) as u16;
                if r[1] >> 48 != 0 || r[2..].iter().any(|&w| w != 0) {
                    return Err(LxError::EINVAL);
                }
                match ring.buf_rings.lock().remove(&bgid) {
                    Some(_) => Ok(0),
                    None => Err(LxError::ENOENT),
                }
            }
            26 => {
                // `struct io_uring_buf_status { u32 buf_group; u32 head; u32
                // resv[8]; }`.
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let st = UserInPtr::<[u32; 10]>::from(arg).read()?;
                if st[2..].iter().any(|&w| w != 0) || st[0] > u16::MAX as u32 {
                    return Err(LxError::EINVAL);
                }
                let head = match ring.buf_rings.lock().get(&(st[0] as u16)) {
                    Some(b) => b.head,
                    None => return Err(LxError::ENOENT),
                };
                UserOutPtr::<u32>::from(arg + 4).write(head as u32)?;
                Ok(0)
            }
            24 => self.sync_cancel(&ring, arg, nr).await,
            25 => {
                // `struct io_uring_file_index_range { u32 off; u32 len; u64
                // resv; }`.
                let w = UserInPtr::<[u64; 2]>::from(arg).read()?;
                if w[1] != 0 {
                    return Err(LxError::EINVAL);
                }
                let (off, len) = (w[0] as u32, (w[0] >> 32) as u32);
                let files = ring.files.lock().len() as u64;
                // `io_register_file_alloc_range`: a sum past u32 is EOVERFLOW.
                if off.checked_add(len).is_none() {
                    return Err(LxError::EOVERFLOW);
                }
                if off as u64 + len as u64 > files {
                    return Err(LxError::EINVAL);
                }
                *ring.file_alloc.lock() = (off, off + len);
                Ok(0)
            }
            IORING_REGISTER_QUERY => query(arg, nr),
            30 => self.clone_buffers(&ring, arg, nr),
            34 => register_mem_region(&ring, arg, nr),
            33 => {
                // `IORING_REGISTER_RESIZE_RINGS`: `arg` is a `struct
                // io_uring_params` with the new sizes (`CQSIZE`, `CLAMP`),
                // and gets the new offsets back.
                if nr != 1 || ring.flags & IORING_SETUP_NO_MMAP != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut params = UserInOutPtr::<IoUringParams>::from(arg);
                let mut p = params.read()?;
                if p.flags & !(IORING_SETUP_CQSIZE | IORING_SETUP_CLAMP) != 0 {
                    return Err(LxError::EINVAL);
                }
                // Linux's `COPY_FLAGS`: the ring's own layout flags come
                // back, so the process maps the new rings the same way.
                p.flags |= ring.flags
                    & (IORING_SETUP_NO_SQARRAY
                        | IORING_SETUP_SQE128
                        | IORING_SETUP_CQE32
                        | IORING_SETUP_NO_MMAP
                        | IORING_SETUP_CQE_MIXED
                        | IORING_SETUP_SQE_MIXED);
                let (sq, cq) = ring_sizes(p.sq_entries, &p)?;
                let layout = Layout::new(sq, cq, ring.flags);
                // The process is to map the new rings next to the old ones
                // before it lets them go, SQ ring, CQ ring and SQEs each on
                // its own (the answer carries no `IORING_FEAT_SINGLE_MMAP`):
                // where `RLIMIT_AS` leaves no room for that, the resize
                // fails and the old rings stay.
                let page =
                    |n: usize| (n + kernel_hal::PAGE_SIZE - 1) & !(kernel_hal::PAGE_SIZE - 1);
                let sq_ring = layout.sq_array.unwrap_or(0) + sq as usize * 4;
                let cq_ring = linux_object::fs::io_uring::CQES + cq as usize * layout.cqe_size;
                let grow = page(sq_ring) + page(cq_ring) + page(layout.sqes_len);
                if !self.may_expand_vm(&self.zircon_process().vmar(), grow, None) {
                    return Err(LxError::ENOMEM);
                }
                if ring.flags & IORING_SETUP_SQPOLL != 0 {
                    // Linux parks the SQPOLL thread, which has taken what
                    // the process queued: let it submit that first.
                    let until = kernel_hal::timer::timer_now() + Duration::from_millis(500);
                    while ring.sqpoll.lock().is_some()
                        && ring.enabled.load(Ordering::Acquire)
                        && (ring.sq_pending() > 0 || ring.sq_busy.load(Ordering::Acquire))
                        && kernel_hal::timer::timer_now() < until
                    {
                        let seen = ring.sq_moved.gen();
                        ring.sq_moved.notify();
                        let nap = kernel_hal::thread::sleep_until(
                            kernel_hal::timer::timer_now() + Duration::from_micros(100),
                        );
                        futures::pin_mut!(nap);
                        let _ = select(ring.sq_moved.changed(seen), nap).await;
                    }
                }
                ring.resize(layout)?;
                let (sq_off, cq_off) = layout.offsets();
                p.sq_entries = sq;
                p.cq_entries = cq;
                p.sq_off = sq_off;
                p.cq_off = cq_off;
                params.write(p)?;
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    pub(super) fn register_buffers(
        &self,
        ring: &Arc<Ring>,
        arg: usize,
        nr: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        if nr == 0 || nr > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        let iovs = UserInPtr::<[u64; 2]>::from(arg).read_array(nr as usize)?;
        let mut bufs = Vec::with_capacity(nr as usize);
        for (i, v) in iovs.into_iter().enumerate() {
            // `io_sqe_buffers_register`: no tag on an empty slot.
            if v[0] == 0 && tags.map_or(0, |t| t[i]) != 0 {
                return Err(LxError::EINVAL);
            }
            bufs.push(check_buffer(v[0], v[1])?);
        }
        let mut b = ring.buffers.lock();
        if !b.is_empty() {
            return Err(LxError::EBUSY);
        }
        *b = bufs;
        ring.set_tags(&ring.buf_tags, nr as usize, tags);
        Ok(0)
    }

    /// `IORING_REGISTER_CLONE_BUFFERS` (`io_register_clone_buffers`):
    /// `struct io_uring_clone_buffers { u32 src_fd, flags, src_off, dst_off,
    /// nr, pad[3]; }` copies `nr` of another ring's registered buffers
    /// (all with `nr` 0) to `dst_off` of this one's table, which grows as
    /// needed; with `IORING_REGISTER_DST_REPLACE` the table may have
    /// buffers already, and those in the range give way.
    pub(super) fn clone_buffers(&self, ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
        const SRC_REGISTERED: u32 = 1 << 0;
        const DST_REPLACE: u32 = 1 << 1;
        if nr != 1 {
            return Err(LxError::EINVAL);
        }
        let a = UserInPtr::<[u32; 8]>::from(arg).read()?;
        let (src_fd, flags, src_off, dst_off, mut n) = (a[0], a[1], a[2], a[3], a[4]);
        if flags & !(SRC_REGISTERED | DST_REPLACE) != 0 || a[5..].iter().any(|&w| w != 0) {
            return Err(LxError::EINVAL);
        }
        if !ring.buffers.lock().is_empty() && flags & DST_REPLACE == 0 {
            return Err(LxError::EBUSY);
        }
        let src = ring_of(
            self.linux_process(),
            src_fd as usize,
            flags & SRC_REGISTERED != 0,
        )
        .map_err(|e| {
            if e == LxError::EINVAL && flags & SRC_REGISTERED == 0 {
                LxError::EBADF
            } else {
                e
            }
        })?;
        let from: Vec<FixedBuf> = src.ring.buffers.lock().clone();
        if n == 0 && (dst_off != 0 || src_off != 0) {
            return Err(LxError::EINVAL);
        }
        let nbufs = from.len() as u32;
        if nbufs == 0 {
            return Err(LxError::ENXIO);
        }
        if n == 0 {
            n = nbufs;
        } else if n > nbufs || n > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        let end = n.checked_add(dst_off).ok_or(LxError::EOVERFLOW)?;
        if end > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        match n.checked_add(src_off) {
            Some(e) if e <= nbufs => {}
            _ => return Err(LxError::EOVERFLOW),
        }
        let mut b = ring.buffers.lock();
        if !b.is_empty() && flags & DST_REPLACE == 0 {
            return Err(LxError::EBUSY);
        }
        let size = (end as usize).max(b.len());
        let mut table = b.clone();
        table
            .try_reserve(size - table.len())
            .map_err(|_| LxError::ENOMEM)?;
        table.resize(size, FixedBuf::default());
        for i in 0..n as usize {
            table[dst_off as usize + i] = from[src_off as usize + i];
        }
        let grow = size > b.len();
        *b = table;
        drop(b);
        // The replaced slots lose their tags; the copies carry none.
        let mut t = ring.buf_tags.lock();
        if grow {
            t.resize_with(size, || None);
        }
        let gone: Vec<_> = (dst_off as usize..end as usize)
            .filter_map(|i| t.get_mut(i).and_then(Option::take))
            .collect();
        drop(t);
        drop(gone);
        Ok(0)
    }

    pub(super) fn update_buffers(
        &self,
        ring: &Arc<Ring>,
        offset: u32,
        data: usize,
        n: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        update_bounds(ring.buffers.lock().len(), offset, n)?;
        let iovs = UserInPtr::<[u64; 2]>::from(data).read_array(n as usize)?;
        let mut done = 0;
        for (i, v) in iovs.into_iter().enumerate() {
            let tag = tags.map_or(0, |t| t[i]);
            let fail = |e| if done > 0 { Ok(done) } else { Err(e) };
            if v[0] == 0 && tag != 0 {
                return fail(LxError::EINVAL);
            }
            let b = match check_buffer(v[0], v[1]) {
                Ok(b) => b,
                Err(e) => return fail(e),
            };
            let slot = offset as usize + i;
            let had = ring.buffers.lock()[slot].len != 0;
            if had {
                ring.release_tag(&ring.buf_tags, slot);
            }
            ring.buffers.lock()[slot] = b;
            ring.set_tag(&ring.buf_tags, slot, tag);
            done += 1;
        }
        Ok(done)
    }

    /// What `io_sqe_files_register` checks before it reads the array.
    pub(super) fn files_limits(&self, ring: &Arc<Ring>, n: u32) -> LxResult<()> {
        if !ring.files.lock().is_empty() {
            return Err(LxError::EBUSY);
        }
        if n == 0 {
            return Err(LxError::EINVAL);
        }
        let nofile = self.linux_process().nofile_limit() as u64;
        if n > MAX_FIXED_FILES || n as u64 > nofile {
            return Err(LxError::EMFILE);
        }
        Ok(())
    }

    pub(super) fn register_files(
        &self,
        ring: &Arc<Ring>,
        fds: Option<&[i32]>,
        n: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        self.files_limits(ring, n)?;
        let mut table: Vec<Option<Arc<dyn FileLike>>> = Vec::new();
        table
            .try_reserve_exact(n as usize)
            .map_err(|_| LxError::ENOMEM)?;
        for i in 0..n as usize {
            let fd = fds.map_or(-1, |f| f[i]);
            // `io_sqe_files_register`: no tag on an empty slot.
            if fd == -1 && tags.map_or(0, |t| t[i]) != 0 {
                return Err(LxError::EINVAL);
            }
            let file = match fd {
                -1 => None,
                fd => Some(self.registrable(fd)?),
            };
            table.push(file);
        }
        let mut f = ring.files.lock();
        if !f.is_empty() {
            return Err(LxError::EBUSY);
        }
        *f = table;
        ring.set_tags(&ring.file_tags, n as usize, tags);
        *ring.file_alloc.lock() = (0, n);
        Ok(0)
    }

    /// `IORING_REGISTER_RING_FDS` / `IORING_UNREGISTER_RING_FDS`: an array of
    /// `struct io_uring_rsrc_update { u32 offset; u32 resv; u64 data; }`.
    pub(super) fn register_ring_fds(
        &self,
        _file: &Arc<IoUring>,
        add: bool,
        arg: usize,
        nr: u32,
    ) -> SysResult {
        if nr == 0 || nr > linux_object::fs::io_uring::RINGFD_REG_MAX {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let regs = proc.io_uring_rings();
        let mut done = 0;
        for i in 0..nr as usize {
            let at = arg + i * 16;
            let w = match UserInPtr::<[u64; 2]>::from(at).read() {
                Ok(w) => w,
                Err(e) => return if done > 0 { Ok(done) } else { Err(e.into()) },
            };
            let offset = w[0] as u32;
            if w[0] >> 32 != 0 {
                return if done > 0 {
                    Ok(done)
                } else {
                    Err(LxError::EINVAL)
                };
            }
            if add {
                let r = (|| -> LxResult<u32> {
                    let f = proc.get_file_like((w[1] as i32).into())?;
                    let ring = f
                        .downcast_arc::<IoUring>()
                        .map_err(|_| LxError::EOPNOTSUPP)?;
                    let idx = if offset == u32::MAX {
                        None
                    } else {
                        Some(offset)
                    };
                    let got = regs.insert(idx, ring)?;
                    if UserOutPtr::<u32>::from(at).write(got).is_err() {
                        regs.remove(got);
                        return Err(LxError::EFAULT);
                    }
                    Ok(got)
                })();
                if let Err(e) = r {
                    return if done > 0 { Ok(done) } else { Err(e) };
                }
            } else {
                if offset >= linux_object::fs::io_uring::RINGFD_REG_MAX {
                    return if done > 0 {
                        Ok(done)
                    } else {
                        Err(LxError::EINVAL)
                    };
                }
                regs.remove(offset);
            }
            done += 1;
        }
        Ok(done)
    }

    /// `IORING_REGISTER_SYNC_CANCEL`: cancel and wait until what matched is
    /// gone.
    pub(super) async fn sync_cancel(&self, ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
        if arg == 0 || nr != 1 {
            return Err(LxError::EINVAL);
        }
        // `struct io_uring_sync_cancel_reg { u64 addr; s32 fd; u32 flags;
        // struct __kernel_timespec timeout; u8 opcode; u8 pad[7]; u64
        // pad2[3]; }`: 64 bytes.
        let w = UserInPtr::<[u64; 8]>::from(arg).read()?;
        if w[4] >> 8 != 0 || w[5] != 0 || w[6] != 0 || w[7] != 0 {
            return Err(LxError::EINVAL);
        }
        let key = Cancel {
            flags: (w[1] >> 32) as u32,
            user_data: w[0],
            fd: w[1] as u32 as i32,
            opcode: w[4] as u8,
        };
        let deadline = if w[2] as i64 == -1 && w[3] as i64 == -1 {
            None
        } else {
            Some(kernel_hal::timer::timer_now() + Duration::new(w[2], w[3] as u32))
        };
        let n = cancel_matching(ring, &key, u64::MAX);
        if n == 0 {
            return Err(LxError::ENOENT);
        }
        // Wait until nothing that matches is in flight.
        loop {
            let seen = ring.posted.gen();
            let (left, left_async) = ring
                .inflight
                .lock()
                .values()
                .filter(|i| key.matches(i) && i.is_cancelled().is_some())
                .fold((false, false), |(_, a), i| (true, a || i.forced_async));
            if !left {
                break;
            }
            if let Some(d) = deadline {
                // A request waiting on a poll is cancelled at once; one an
                // io-wq worker runs takes the time it takes.
                if kernel_hal::timer::timer_now() >= d {
                    if !left_async {
                        break;
                    }
                    return Err(LxError::ETIME);
                }
                let sleep = kernel_hal::thread::sleep_until(d);
                futures::pin_mut!(sleep);
                linux_object::process::interruptible(select(ring.posted.changed(seen), sleep))
                    .await?;
            } else {
                linux_object::process::interruptible(ring.posted.changed(seen)).await?;
            }
        }
        Ok(if n == usize::MAX {
            1
        } else if n == usize::MAX - 1 {
            0
        } else if key.all() {
            n
        } else {
            0
        })
    }
}

/// The SQ and CQ sizes `io_uring_setup` makes for `entries` (`io_uring_fill_params`).
pub(super) fn ring_sizes(entries: u32, p: &IoUringParams) -> LxResult<(u32, u32)> {
    let clamp = p.flags & IORING_SETUP_CLAMP != 0;
    if entries == 0 {
        return Err(LxError::EINVAL);
    }
    let entries = if entries > IORING_MAX_ENTRIES {
        if !clamp {
            return Err(LxError::EINVAL);
        }
        IORING_MAX_ENTRIES
    } else {
        entries
    };
    let sq = entries.next_power_of_two();
    let cq = if p.flags & IORING_SETUP_CQSIZE != 0 {
        if p.cq_entries == 0 {
            return Err(LxError::EINVAL);
        }
        let mut cq = p.cq_entries;
        if cq > IORING_MAX_CQ_ENTRIES {
            if !clamp {
                return Err(LxError::EINVAL);
            }
            cq = IORING_MAX_CQ_ENTRIES;
        }
        let cq = cq.next_power_of_two();
        if cq < sq {
            return Err(LxError::EINVAL);
        }
        cq
    } else {
        2 * sq
    };
    Ok((sq, cq))
}

/// An update of `n` slots from `offset` of a table of `len`: `ENXIO` with
/// no table, `EINVAL` past its end.
pub(super) fn update_bounds(len: usize, offset: u32, n: u32) -> LxResult<()> {
    if len == 0 {
        return Err(LxError::ENXIO);
    }
    if offset as u64 + n as u64 > len as u64 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `struct epoll_event`-style events of a poll request: the low 16 bits
/// (`IORING_FEAT_POLL_32BITS` keeps the rest, none of which this kernel
/// reports).
pub(super) fn poll_events(v: u32) -> PollEvents {
    PollEvents::from_bits_truncate(v as u16)
}

/// A registered buffer as `IORING_REGISTER_BUFFERS` takes it.
pub(super) fn check_buffer(base: u64, len: u64) -> LxResult<FixedBuf> {
    if base == 0 && len == 0 {
        return Ok(FixedBuf::default());
    }
    if base == 0 || len == 0 || len > 1 << 30 {
        return Err(LxError::EFAULT);
    }
    if base.checked_add(len).is_none() {
        return Err(LxError::EOVERFLOW);
    }
    // The memory has to be there, as `io_pin_pages` finds it.
    let first = UserInPtr::<u8>::from(base as usize).read()?;
    let last = UserInPtr::<u8>::from((base + len - 1) as usize).read()?;
    let _ = (first, last);
    Ok(FixedBuf { addr: base, len })
}

/// `IORING_OP_READ_FIXED`/`WRITE_FIXED`: the range has to lie in the
/// registered buffer.
pub(super) fn fixed_range(ring: &Arc<Ring>, idx: u16, addr: usize, len: usize) -> LxResult<()> {
    let b = ring.buffers.lock();
    let buf = b.get(idx as usize).ok_or(LxError::EFAULT)?;
    let (addr, len) = (addr as u64, len as u64);
    if buf.len == 0 || addr < buf.addr || addr.saturating_add(len) > buf.addr + buf.len {
        return Err(LxError::EFAULT);
    }
    Ok(())
}

/// Put `file` in the registered table at `slot` (1-based, or
/// `IORING_FILE_INDEX_ALLOC` for the first free one in the allocation
/// range). Returns the index the completion reports: the allocated index, or
/// 0 for a named slot.
pub(super) fn install_fixed(ring: &Arc<Ring>, slot: u32, file: Arc<dyn FileLike>) -> LxResult<u32> {
    let mut files = ring.files.lock();
    if files.is_empty() {
        // `io_file_bitmap_get` with no table is ENFILE.
        return Err(if slot == IORING_FILE_INDEX_ALLOC {
            LxError::ENFILE
        } else {
            LxError::ENXIO
        });
    }
    if slot == IORING_FILE_INDEX_ALLOC {
        let (lo, hi) = *ring.file_alloc.lock();
        let hi = (hi as usize).min(files.len());
        let free = (lo as usize..hi)
            .find(|&i| files[i].is_none())
            .ok_or(LxError::ENFILE)?;
        files[free] = Some(file);
        return Ok(free as u32);
    }
    let i = slot as usize - 1;
    let s = files.get_mut(i).ok_or(LxError::EINVAL)?;
    let had = s.replace(file).is_some();
    drop(files);
    if had {
        ring.release_tag(&ring.file_tags, i);
    }
    Ok(0)
}

/// `IORING_REGISTER_PBUF_RING` (`io_register_pbuf_ring`).
pub(super) fn register_buf_ring(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    const IOU_PBUF_RING_MMAP: u16 = 1;
    const IOU_PBUF_RING_INC: u16 = 2;
    if nr != 1 {
        return Err(LxError::EINVAL);
    }
    // `struct io_uring_buf_reg { u64 ring_addr; u32 ring_entries; u16
    // bgid; u16 flags; u32 min_left; u16 inc_align; u16 resv2; u32
    // resv[4]; }`.
    let r = UserInPtr::<[u64; 5]>::from(arg).read()?;
    let addr = r[0];
    let entries = r[1] as u32;
    let bgid = (r[1] >> 32) as u16;
    let flags = (r[1] >> 48) as u16;
    let min_left = r[2] as u32;
    let inc_align = (r[2] >> 32) as u16 as u32;
    if (r[2] >> 48) != 0 || r[3] != 0 || r[4] != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & !(IOU_PBUF_RING_MMAP | IOU_PBUF_RING_INC) != 0 {
        return Err(LxError::EINVAL);
    }
    let inc = flags & IOU_PBUF_RING_INC != 0;
    if (!inc && (min_left != 0 || inc_align != 0))
        || (inc_align != 0 && !inc_align.is_power_of_two())
    {
        return Err(LxError::EINVAL);
    }
    if !entries.is_power_of_two() || entries >= 65536 {
        return Err(LxError::EINVAL);
    }
    let mem = if flags & IOU_PBUF_RING_MMAP != 0 {
        if addr != 0 {
            return Err(LxError::EINVAL);
        }
        BufMem::Kernel(RingMem::new(entries as usize * 16)?)
    } else {
        if addr == 0 {
            return Err(LxError::EFAULT);
        }
        if addr % 4096 != 0 {
            return Err(LxError::EINVAL);
        }
        // Linux pins the ring's pages here: memory that is not there is
        // `EFAULT` now, not at the first use.
        UserInPtr::<u8>::from(addr as usize).read_array(entries as usize * 16)?;
        BufMem::User(addr)
    };
    // A group of classic buffers with some left is in use; an empty one
    // goes (`io_register_pbuf_ring`).
    {
        let mut p = ring.provided.lock();
        match p.get(&bgid) {
            Some(q) if !q.is_empty() => return Err(LxError::EEXIST),
            Some(_) => {
                p.remove(&bgid);
            }
            None => {}
        }
    }
    let mut rings = ring.buf_rings.lock();
    if rings.contains_key(&bgid) {
        return Err(LxError::EEXIST);
    }
    rings.insert(
        bgid,
        BufRing {
            entries,
            head: 0,
            inc,
            inc_align,
            min_left,
            mem,
        },
    );
    Ok(0)
}

/// `IORING_REGISTER_PROBE`: `struct io_uring_probe { u8 last_op; u8 ops_len;
/// u16 resv; u32 resv2[3]; struct io_uring_probe_op ops[]; }`, 16 bytes and
/// 8 per op.
/// `IORING_REGISTER_QUERY`, with or without a ring.
pub(super) const IORING_REGISTER_QUERY: u32 = 35;
/// Register opcodes there are (`IORING_REGISTER_LAST`), past the query.
pub(super) const REGISTER_LAST: u32 = 36;
/// `IO_MAX_QUERY_ENTRIES`: a longer chain is taken for a loop.
pub(super) const MAX_QUERY_ENTRIES: usize = 1000;
/// `IO_MAX_QUERY_SIZE`: the largest answer, `struct io_uring_query_opcode`.
pub(super) const MAX_QUERY_SIZE: usize = 48;

/// `io_query`: a chain of `struct io_uring_query_hdr`, each answered in
/// place (`result`, `size`) with its data written to `query_data`.
pub(super) fn query(arg: usize, nr: u32) -> SysResult {
    if nr != 0 {
        return Err(LxError::EINVAL);
    }
    let mut at = arg;
    let mut n = 0;
    while at != 0 {
        let raw = UserInPtr::<[u8; 40]>::from(at).read()?;
        let u64_at = |o: usize| {
            u64::from_ne_bytes(core::convert::TryInto::try_into(&raw[o..o + 8]).unwrap())
        };
        let u32_at = |o: usize| {
            u32::from_ne_bytes(core::convert::TryInto::try_into(&raw[o..o + 4]).unwrap())
        };
        let (next, data, op, usize_, result) = (
            u64_at(0),
            u64_at(8) as usize,
            u32_at(16),
            u32_at(20),
            u32_at(24),
        );
        let resv = raw[28..40].iter().any(|&b| b != 0);
        let size = (usize_ as usize).min(MAX_QUERY_SIZE);
        let mut buf = [0u8; MAX_QUERY_SIZE];
        let ret: i32 = if op > 2 {
            neg(LxError::EOPNOTSUPP)
        } else if resv || result != 0 || size == 0 {
            neg(LxError::EINVAL)
        } else {
            UserInPtr::<u8>::from(data)
                .read_array(size)
                .map(|v| buf[..size].copy_from_slice(&v))?;
            match op {
                0 => {
                    // `struct io_uring_query_opcode`.
                    buf[0..4].copy_from_slice(&(op::LAST as u32 + 1).to_ne_bytes());
                    buf[4..8].copy_from_slice(&REGISTER_LAST.to_ne_bytes());
                    buf[8..16].copy_from_slice(&(FEATURES as u64).to_ne_bytes());
                    buf[16..24].copy_from_slice(&(SETUP_FLAGS as u64).to_ne_bytes());
                    buf[24..32].copy_from_slice(&(ENTER_FLAGS as u64).to_ne_bytes());
                    buf[32..40].copy_from_slice(&(IOSQE_ALL as u64).to_ne_bytes());
                    buf[40..44].copy_from_slice(&3u32.to_ne_bytes());
                    buf[44..48].fill(0);
                    48
                }
                // `IO_URING_QUERY_ZCRX`: no zero-copy receive here.
                1 => neg(LxError::EOPNOTSUPP),
                _ => {
                    // `struct io_uring_query_scq`: the rings' header ends
                    // where the CQEs start, on a cache line.
                    buf[..16].fill(0);
                    buf[0..8]
                        .copy_from_slice(&(linux_object::fs::io_uring::CQES as u64).to_ne_bytes());
                    buf[8..16].copy_from_slice(&64u64.to_ne_bytes());
                    16
                }
            }
        };
        let out_size = if ret >= 0 {
            let w = size.min(ret as usize);
            UserOutPtr::<u8>::from(data).write_array(&buf[..w])?;
            w as u32
        } else {
            usize_
        };
        let mut hdr = raw;
        hdr[20..24].copy_from_slice(&out_size.to_ne_bytes());
        hdr[24..28].copy_from_slice(&(if ret >= 0 { 0 } else { ret }).to_ne_bytes());
        UserOutPtr::<[u8; 40]>::from(at).write(hdr)?;
        at = next as usize;
        n += 1;
        if n >= MAX_QUERY_ENTRIES {
            return Err(LxError::ERANGE);
        }
    }
    Ok(0)
}

pub(super) fn probe(arg: usize, nr: u32) -> SysResult {
    let nr = nr.min(256) as usize;
    let size = 16 + nr * 8;
    let cur = UserInPtr::<u8>::from(arg).read_array(size)?;
    if cur.iter().any(|&b| b != 0) {
        return Err(LxError::EINVAL);
    }
    let mut out = vec![0u8; size];
    out[0] = op::LAST;
    let ops = nr.min(op::LAST as usize + 1);
    out[1] = ops as u8;
    for i in 0..ops {
        let at = 16 + i * 8;
        out[at] = i as u8;
        if supported(i as u8) {
            out[at + 2] = 1;
        }
    }
    UserOutPtr::<u8>::from(arg).write_array(&out)?;
    Ok(0)
}

pub(super) fn register_restrictions(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    if ring.enabled.load(Ordering::Acquire) {
        return Err(LxError::EBADFD);
    }
    let mut slot = ring.restrictions.lock();
    // Only one registration; restrictions the ring has from its task
    // count as one.
    if slot
        .as_ref()
        .is_some_and(|r| r.op_registered || r.reg_registered)
    {
        return Err(LxError::EBUSY);
    }
    let mut r = slot.clone().unwrap_or_default();
    parse_restrictions(&mut r, arg, nr)?;
    *slot = Some(r);
    Ok(0)
}

/// `IORING_REGISTER_MEM_REGION` (`io_register_mem_region`): a region of
/// the process's own memory (`IORING_MEM_REGION_TYPE_USER`), the registered
/// wait arguments with `IORING_MEM_REGION_REG_WAIT_ARG`, which only a ring
/// still disabled takes. One per ring.
fn register_mem_region(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    let _ = nr;
    let mut slot = ring.param_region.lock();
    if slot.is_some() {
        return Err(LxError::EBUSY);
    }
    // `struct io_uring_mem_region_reg`: region_uptr, flags, __resv[2].
    let reg = UserInPtr::<[u64; 4]>::from(arg).read()?;
    // `struct io_uring_region_desc`: user_addr, size, flags | id << 32,
    // mmap_offset, __resv[4].
    let rd = UserInPtr::<[u64; 8]>::from(reg[0] as usize).read()?;
    if reg[2] != 0 || reg[3] != 0 || reg[1] & !1 != 0 {
        return Err(LxError::EINVAL);
    }
    let wait = reg[1] & 1 != 0;
    if wait && ring.enabled.load(Ordering::Acquire) {
        return Err(LxError::EINVAL);
    }
    // `io_create_region`.
    let (addr, size, rflags) = (rd[0], rd[1], rd[2] as u32);
    if rd[4..].iter().any(|&w| w != 0) || rflags & !1 != 0 {
        return Err(LxError::EINVAL);
    }
    // Memory the kernel allocates and the process maps is not offered:
    // only the process's own.
    if rflags & 1 == 0 {
        return Err(if addr != 0 {
            LxError::EFAULT
        } else {
            LxError::EINVAL
        });
    }
    if addr == 0 {
        return Err(LxError::EFAULT);
    }
    if size == 0 || rd[3] != 0 || rd[2] >> 32 != 0 {
        return Err(LxError::EINVAL);
    }
    let page = kernel_hal::PAGE_SIZE as u64 - 1;
    if (addr | size) & page != 0 {
        return Err(LxError::EINVAL);
    }
    addr.checked_add(size).ok_or(LxError::EOVERFLOW)?;
    // Pinned (and written to) in Linux: here it is read from the process at
    // each wait, and has to be there, writable, now.
    let mut at = addr as usize;
    while at < (addr + size) as usize {
        UserInPtr::<u8>::from(at)
            .check_for(kernel_hal::MMUFlags::READ | kernel_hal::MMUFlags::WRITE)
            .map_err(|_| LxError::EFAULT)?;
        at += kernel_hal::PAGE_SIZE;
    }
    *slot = Some((addr as usize, size as usize, wait));
    Ok(0)
}

/// `io_parse_restrictions` into `r`. None at all is allowed: then nothing is.
fn parse_restrictions(r: &mut Restrictions, arg: usize, nr: u32) -> LxResult<()> {
    if arg == 0 || nr > 1024 {
        return Err(LxError::EINVAL);
    }
    let raw = if nr == 0 {
        Vec::new()
    } else {
        UserInPtr::<[u64; 2]>::from(arg).read_array(nr as usize)?
    };
    for w in raw {
        let opcode = w[0] as u16;
        let v = (w[0] >> 16) as u8;
        match opcode {
            0 if (v as u32) < REGISTER_LAST => {
                r.register_op[v as usize] = true;
                r.reg_registered = true;
            }
            1 if v <= op::LAST => {
                r.sqe_op[v as usize] = true;
                r.op_registered = true;
            }
            2 => {
                r.sqe_flags_allowed = v;
                r.op_registered = true;
            }
            3 => {
                r.sqe_flags_required = v;
                r.op_registered = true;
            }
            _ => return Err(LxError::EINVAL),
        }
    }
    if nr == 0 {
        r.op_registered = true;
        r.reg_registered = true;
    }
    Ok(())
}

impl Syscall<'_> {
    /// `IORING_REGISTER_RESTRICTIONS` with no ring
    /// (`io_register_restrictions_task`): restrictions for every ring the
    /// task creates from now on. Once, and only with `no_new_privs` or
    /// `CAP_SYS_ADMIN`, as for a seccomp filter.
    pub(super) fn task_restrictions(&self, arg: usize, nr: u32) -> SysResult {
        let lp = self.linux_process();
        if lp.io_uring_restrict().is_some() {
            return Err(LxError::EPERM);
        }
        if !lp.no_new_privs()
            && !lp
                .credentials()
                .capable(linux_object::process::CAP_SYS_ADMIN)
        {
            return Err(LxError::EACCES);
        }
        if nr != 1 {
            return Err(LxError::EINVAL);
        }
        // `struct io_uring_task_restriction`: flags, nr_res, resv[3], then
        // the restrictions.
        let h = UserInPtr::<[u32; 4]>::from(arg).read()?;
        if h[0] & 0xffff != 0 || h[1] != 0 || h[2] != 0 || h[3] != 0 {
            return Err(LxError::EINVAL);
        }
        let mut r = Restrictions::default();
        parse_restrictions(&mut r, arg + 16, h[0] >> 16)?;
        lp.set_io_uring_restrict(r)?;
        Ok(0)
    }
}
