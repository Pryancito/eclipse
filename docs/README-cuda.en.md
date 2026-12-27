# CUDA on Eclipse OS

[Español](README-cuda.md) · **English**

Eclipse exposes the same character devices as `nvidia.ko` does on Linux, so
that a `libcuda.so` of the same version as the RM can talk to the Resource
Manager linked into the kernel. The boot hatch is **`nvidia.cuda`**.

## Boot

On the `rboot.conf` command line (ESP):

```
nvidia.cuda
```

This is equivalent to turning on `nvidia.nvidiactl` and `nvidia.uvm`. UVM alone
can be turned off with `nvidia.cuda:nvidia.uvm=0`. The product image
(`zCore/rboot.conf`) carries it by default; remove it (`nvidia.cuda=0`) on
machines without an NVIDIA compute GPU.

## Nodes

| Node | Major | Role |
|------|-------|-----|
| `/dev/nvidiactl` | 195:255 | RM control: version, CARD_INFO, Alloc/Free/Control, MAP, events |
| `/dev/nvidiaN` | 195:N | One per GPU whose `attach_gpu` succeeded |
| `/dev/nvidia-uvm` | 510 | UVM: `cuInit` + `cuCtxCreate` + managed memory (see below) |

Pinned version: **580.178.04** (`open-gpu-kernel-modules` + `gsp.bin`). It must
match the `libcuda.so` in the rootfs.

## Userspace in the ISO

`cargo image` installs (unless `ECLIPSE_NVIDIA_USERSPACE=0`):

- `libcuda.so.1`, `libnvidia-ptxjitcompiler`, `libnvidia-ml`, `nvidia-smi`
- `libnvcuvid` (NVDEC), `libnvidia-opticalflow`, `libnvidia-encode` (NVENC)
- Ubuntu 26.10 glibc + `/lib64/ld-linux-x86-64.so.2` (libcuda is glibc)
- `/usr/bin/cuda-probe` — `cuInit` → devices → context → alloc/memset → **PTX launch**
- `/usr/bin/cuda-status` — hatch + nodes + libcuda (`-p` runs the probe)
- `cuda-probe -v` — NVDEC and NVENC on every GPU (see "Video" below)

No system cuBLAS is needed: Ollama's runner ships its own CUDA libraries and
talks to this `libcuda` (driver API).

## What the kernel covers today

**nvidiactl:** `CHECK_VERSION_STR`, `CARD_INFO`, `SYS_PARAMS`, `REGISTER_FD`,
OS events, `RM_ALLOC`/`FREE`/`CONTROL`/`DUP`/`SHARE`, `RM_MAP_MEMORY` + mmap,
`RM_UNMAP_MEMORY`, `RM_VID_HEAP_CONTROL` (VRAM for `cuMemAlloc`),
OS-descriptor `RM_ALLOC_MEMORY`, etc.

**nvidia-uvm (served):** `INITIALIZE`, `MM_INITIALIZE`, `PAGEABLE_MEM_ACCESS`,
`REGISTER`/`UNREGISTER_GPU`, range groups, GPU VA space, channels, external
map/unmap/free, semaphore pool (+ CPU mmap), reflected SKED, `VALIDATE_VA_RANGE`,
peer access, managed memory (`cudaMallocManaged`: pinned system memory every
GPU maps, moved to video memory by a prefetch, see below) with its policy calls,
`PAGEABLE_MEM_ACCESS_ON_GPU`, `POPULATE_PAGEABLE`, `DISCARD`,
`CLEAN_UP_ZOMBIE_RESOURCES`, `CLEAR_ALL_ACCESS_COUNTERS`, `ALLOC_DEVICE_P2P`
(answers `NOT_SUPPORTED`, as Linux does for a GPU without device P2P) and the
`UVM_TOOLS_*` of `/dev/nvidia-uvm` (reading and writing managed memory, the UUID
table, flushing events). Unmapping, or mapping over, only part of an external
mapping keeps the rest, as on Linux; here the RM makes the rest again, so the GPU
must not be using it at that moment.

**Managed memory in video memory:** `cudaMemPrefetchAsync` (`UVM_MIGRATE`) to a
GPU moves the 2 MiB blocks it touches to that GPU's video memory. Each comes back
when the CPU touches it (a fault, or the kernel reading it for a syscall) or with
a prefetch to the CPU. The RM copies with the copy engine and makes the mapping
again with that GPU VA space's channels stopped for a moment, as GPU faults are
not served here. Off by default: a prefetch succeeds and moves nothing.
`echo Y > /sys/module/nvidia/parameters/uvm_migrate` turns it on, for memory
allocated from then on. By itself it is checked on the real machine up to 1 GiB,
but with it on by default ollama's models answered `????`, and not with it off
(2026-12-27); why is not known yet. `dmesg | grep UVM_MIGRATE` names the first block moved, or why
none was. `cuda-managed` (in the image, `tools/cuda-probe/cuda-managed.c`) checks
it on the real machine. Limits against Linux: only what a prefetch asks for
moves; only a range a single GPU maps moves (with contexts on two GPUs in one
process it stays in system memory); the system pages stay reserved and pinned
meanwhile, so there is no oversubscription, and with no video memory free the
prefetch succeeds and the memory stays where it was.

**Sleeping waits** (`CU_EVENT_BLOCKING_SYNC`, `CU_CTX_SCHED_BLOCKING_SYNC`):
libcuda puts a NON_STALL_INTERRUPT after the work and sleeps on an OS event's
file. On Linux the RM's ISR wakes it when the MSI comes; this RM has no
interrupt, so while somebody waits on an OS event the kernel has the RM
service the pending nonstall interrupts (the same `intrServiceNonStall_HAL`
as `rm_isr`): every 100 µs right after a wait starts, stretching to every
4 ms while none comes. `dmesg | grep nonstall` names the first one serviced,
or says somebody waited 2 s without seeing one.

**Video (NVDEC/NVENC):** the image carries `libnvcuvid` (NVDEC, with
`libnvidia-opticalflow`) and `libnvidia-encode` (NVENC), from Ubuntu's
`libnvidia-decode-580` and `libnvidia-encode-580` of the RM's own version,
like libcuda. They need only glibc and reach the RM through `/dev/nvidiactl`:
GSP-RM hands out the NVDEC/NVENC engines, so the kernel needs nothing more.
Without an NVIDIA GPU, or without `nvidia.cuda` on the cmdline, they do
nothing. `libvdpau_nvidia` is left out because it needs X11. `cuda-probe -v`
checks them on every GPU: it asks NVDEC for its caps (H.264, HEVC, VP9, AV1)
and opens an NVENC session on the GPU's CUDA context. They are what
`ffmpeg -hwaccel cuda` and `-c:v h264_nvenc`/`hevc_nvenc` load
(`apt-get install ffmpeg`).

**Sparse mappings** (`UVM_MAP_EXTERNAL_SPARSE`, arrays with
`CUDA_ARRAY3D_SPARSE`): where the program put no memory the GPU reads zeroes and
its writes are lost, without failing. The RM does it with an
`NVOS32_ALLOC_FLAGS_SPARSE` virtual allocation.

**Profilers** (`/dev/nvidia-uvm-tools`, minor 1): the event queues and counters
CUPTI and Nsight open for managed memory, with both versions of `UvmEventEntry`.
Blocks moving either way are told, and the CPU faults that bring one back (with
no `pc` and no GPU time stamps). The other events can be asked for and never come,
as they do not happen here: GPU faults, thrashing, eviction, read duplication.

**Not yet:** UVM's own page tables / GPU page faults / HMM.

## Testing on the machine

```sh
cuda-status          # hatch + /dev/nvidia* + libcuda
cuda-status -p       # the above plus the full cuda-probe
# or:
cuda-probe
nvidia-smi -L
dmesg | grep -E 'nvidia-uvm|nvidiactl|mmap'
```

With `BOOTTRACE=cuda-probe` on the cmdline, `/proc/bootprofile` lists the
probe's failed syscalls (e.g. behind `CUDA_ERROR_OPERATING_SYSTEM` 304).

Expected output at the end: `OK: CUDA works on GPU 0 (init, memory, launch)`.

`cuda-probe -d` goes further, on every GPU: what Ollama's runner (llama.cpp)
asks for, with the exact answer checked and what it costs. 64 MiB copies
(normal memory, `cuMemAllocHost`, `cuMemHostRegister` on a stream, and a mapped
file the way llama.cpp maps the model) with their MB/s; llama.cpp's pool (a
32 GiB reservation with memory mapped in pieces via `cuMemCreate`/`cuMemMap`);
many-block kernels, reductions with shuffles and shared memory, 64 KiB of
dynamic shared memory, local memory, atomics, `dp4a`, int8 and f16 tensor
cores, a CUDA graph; and the latency of launching a kernel and of waiting for
it, both spinning and sleeping (`CU_EVENT_BLOCKING_SYNC`, which needs the GPU's
nonstall interrupt to wake up, see above). A wrong answer says where; a GPU that never finishes is
named after 60 s instead of hanging. The kernels are in
`tools/cuda-probe/kernels.cu` and ship as PTX in `kernels_ptx.h`
(`gen-kernels.sh` regenerates it). For reference, on a 2060 SUPER under Linux:
copies of 6 to 12 GB/s, about 3-5 µs to launch and about 10-20 µs to launch
and wait.

**`cuda-stress`** (`tools/cuda-probe/cuda-stress.c`, **not shipped in the
image**: build it on the machine with `cc -O2 -o /tmp/cuda-stress
tools/cuda-probe/cuda-stress.c -ldl`) is for a model that answers garbage
(`????`, `prediction aborted`) with CUDA reporting nothing. Where the probe
tries each thing once, this one reuses the same buffers over and over the way
llama.cpp does: pinned, write-combined, registered, GPU-written and pageable
copies; a model-sized load (4 GiB by default, in 512 MiB allocations, plus **one
single allocation over 4 GiB**, the shape ggml gives the weights: written
whole, read back whole and then worked on by kernels at the start, on both
sides of the 4 GiB mark and at the far end); and
what generating really does — a chain of dependent launches per "token", the
same chain **replayed from a CUDA graph** (what ollama does with
`USE_GRAPHS=1`) and one long kernel. The arithmetic is integer and exact, so a
single wrong bit shows, with the round, the byte and which earlier round it
came from. It also allocates, uses and frees memory over and over (`reuse`: the
same addresses with other memory behind them), grows a pool like llama.cpp's while
kernels work in it (`pool`), and loads as llama.cpp does without mmap, through four pinned buffers and CUDA events (`ring`); with a third argument,
the model's file, what the GPU holds is compared with the file.

**`cuda-sm`** (`tools/cuda-probe/cuda-sm.c`) checks that every processor (SM) of
each GPU computes the same: integers, floats, tensor cores, shared memory, local
memory and calls. When a block is wrong it says which SM it ran on, and a
step that ends in an error is narrowed down to the SMs that cause it (`cuda-sm 3 calls hold` runs only those steps). Always the
same SM, without touching memory, points at the card; wrong only in `local` or
`calls` points at the memory the kernel maps.
It is in the image (`/usr/bin/cuda-sm`): `eclipse-ollama serve` first runs
`cuda-sm --healthy`, a few seconds for each GPU, and keeps the ones that compute
wrong away from ollama (`/tmp/ollama.log` says so; with none left it uses the
CPU). When they cannot be checked it tries a few times more, and then goes by the
last check that found a bad one (`/var/lib/eclipse/ollama-gpus`). `CUDA_VISIBLE_DEVICES` or `ECLIPSE_GPU_CHECK=0` skip the check.

**`ggml-ops`** (`tools/cuda-probe/ggml-ops.c`) loads the libraries ollama
installs and asks the GPU for one operation at a time (quantized matrix times N
columns, cuBLAS, flash attention), with the CPU's answer beside it: it says which
rows and columns are wrong and whether they change between runs. The `model`
group runs a whole model of the Qwen2 family (its file goes after the card) on
the CPU and on the GPU and compares them layer by layer: the first wrong line
names the operation that breaks. With `GGML_CUDA_DISABLE_FUSION=1` it compares
every tensor; without it, only what each layer hands to the next.

**`ollama-diag.sh`** (same directory) does both at once: `cuda-stress` with the
model's file, then the same question to the model with one suspect changed at a
time (flash attention, graphs, the pool, prompt batch, the other card, context, mmap,
CUDA 12...). The line where the answer turns good says what is broken. `direct-0` and
`direct-1` start ollama's `llama-server` without ollama, on each card. It also
sums the model's file before and after (its name is its sum) and collects the disk's messages. All of it
goes in `/tmp/ollama-diag/report.txt`.

## Ollama (optional)

It is **not** in the default image. For those who want it:

```sh
apt-get install -y curl zstd ca-certificates   # if not already there
install-ollama-cuda                 # → /usr/local (official .tar.zst + cuda_v*)
cuda-status
```

The script also leaves the eclipse-init service
`/etc/eclipse/services/ollama.service` (`eclipse-ollama serve`, `respawn`, log
in `/tmp/ollama.log`): `ollama serve` is started on every boot and init
restarts it if it dies, so `killall ollama` only restarts it. Init reads its
services at boot, so the first time is on the next boot; the script prints how
to start it right away. `install-ollama-cuda --service` only rewrites the
service, without downloading anything; `OLLAMA_SERVICE=0` does not write it; to
remove it, delete the file.

The official binary is **glibc** (not musl). It uses the same Ubuntu runtime as
`libcuda` (`/lib64/ld-linux-x86-64.so.2` + `libresolv` in
`/usr/lib/x86_64-linux-gnu`). The script reinstalls those pieces if they are
missing.

Do **not** use Alpine's `gcompat`: it replaces the glibc loader and fails with
`Error relocating …: fcntl64: symbol not found`. If the loader ended up pointing
at gcompat:

```sh
install-ollama-cuda   # restores loader + libresolv and re-checks ollama --version
```

Optional build with the overlay already included: `ECLIPSE_OLLAMA_CUDA=1 cargo image …`
(cache in `ignored/ollama-cache`). Without the `cuda_v*` runners, `ollama ps`
stays at **100% CPU** even when `cuda-probe` passes.

## Code

- [`linux-object/src/fs/devfs/nvidia.rs`](../linux-object/src/fs/devfs/nvidia.rs)
- [`linux-object/src/fs/devfs/nvidia_uvm.rs`](../linux-object/src/fs/devfs/nvidia_uvm.rs)
- [`tools/cuda-probe/`](../tools/cuda-probe/)
- [`xtask/src/linux/nvidia_userspace.rs`](../xtask/src/linux/nvidia_userspace.rs)
- Hatch: [`zCore/src/main.rs`](../zCore/src/main.rs) (`nvidia.cuda`)
