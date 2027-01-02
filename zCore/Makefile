################ Arguments ################

ARCH ?= x86_64
PLATFORM ?= qemu
MODE ?= release
# warn (not error): the kernel routes its userspace-crash diagnostics through
# log::warn! — the "unhandled page fault ... -> SIGSEGV" line plus the [crash]
# dump of registers and the code bytes around the faulting PC (loader/src/
# linux.rs). LOG=error discarded ALL of that, so a segfaulting client (e.g.
# foot exiting rc=139) left nothing in dmesg to diagnose it with. Overridable:
# `make ... LOG=error` for a quiet build.
LOG ?= error
LINUX ?= 1
MOCK ?=
LIBOS ?=
MEM_DEBUG ?=
ULEAK_SCAN ?=
TEST ?=
GRAPHIC ?=
DISPLAY_UI ?=
DISK ?=
DISK_SIZE ?= 512M
V ?=

USER ?=
ZBI ?= bringup

SMP ?= 6
ACCEL ?=
IFACE ?= $(shell ip route show | grep default | grep -oE 'dev [^ ]+' | cut -d' ' -f2)
ifeq ($(IFACE),)
  IFACE := eno1
endif

NET ?=
OBJDUMP :=
OBJCOPY ?= rust-objcopy --binary-architecture=$(ARCH)

ifeq ($(ARCH), x86_64)
  OBJDUMP := rust-objdump --print-imm-hex --x86-asm-syntax=intel
else ifeq ($(ARCH), riscv64)
  OBJDUMP := riscv64-linux-musl-objdump
endif

# Optional desktop selector appended to the kernel cmdline as `desktop=<name>`.
# eclipse-init reads it from /proc/cmdline to pick the session (labwc vs xorg).
# Unset by default so real hardware falls through to /etc/eclipse/desktop; the
# top-level `make qemu` sets DESKTOP=xorg to boot the framebuffer X session.
#
# A test boot (`TEST=1`, what `scripts/linux_libc_test.py` and the `tests`
# submodule pass) starts NO desktop session unless asked. The libc-test image
# of aarch64 and x86_64 is the desktop variant, and with the default session
# eclipse-init brought labwc, dbus, hunter, notify and gtk-caches up WHILE the
# suite was typing cases at the console shell: their log lines on the serial
# port split the end-of-case marker (`__ZC[eclipse-init] ... ORE_DONE_`), one
# case in eight came back TIMEOUT and was retried on a fresh QEMU, and after
# enough restarts one boot showed no prompt within 300 s and the job died
# (`Linux Libc Test Baremetal (aarch64)`, every run). `desktop=none` is what
# the ISO installer already boots with: console shell only.
ifeq ($(TEST), 1)
  DESKTOP ?= none
endif
desktop_arg := $(if $(DESKTOP),:desktop=$(DESKTOP))

# Optional boot-time file-access recorder appended as `BOOTTRACE=<comm>`.
# `make ... BOOTTRACE=labwc` makes the kernel record every file the `labwc`
# process opens (path + timestamp + result) and expose it at /proc/bootprofile
# as a startup timeline plus a deduplicated preload list. Unset by default
# (one relaxed atomic per openat when off). See linux-object/src/boot_trace.rs.
boottrace_arg := $(if $(BOOTTRACE),:BOOTTRACE=$(BOOTTRACE))

# GL renderer selector. DEFAULT: auto (`GL ?= auto`) — eclipse-init picks the
# renderer from the GPU present (`detect_renderer()`), so ONE image does the
# right thing in QEMU and on real hardware. Modes:
#   GL=auto (default) -> renderer=auto  (per-GPU at boot, detect_renderer:
#                                         NVIDIA without the nvidia.nouveau_uapi
#                                         flag -> pixman; any other GPU -> gl-sw;
#                                         no GPU -> pixman. NVIDIA + the flag is
#                                         the GL=1 case below.)
#   GL=0              -> renderer=pixman (CPU 2D software; always renders)
#   GL=sw             -> renderer=gl-sw  (wlroots GLES2 over Mesa llvmpipe;
#                                         software GL, RENDERS in QEMU, slow)
#   GL=1              -> renderer=gl + nvidia.nouveau_uapi (turns on the NVIDIA
#                                         nouveau uAPI; on real NVIDIA hardware
#                                         the session defaults to GLES2/zink with
#                                         CE/surfaceflip/hwflip. Kill-switch:
#                                         `nvidia.wlr_pixman`. Native Vulkan:
#                                         `nvidia.wlr_vulkan`. On a machine with
#                                         no NVIDIA GPU -- QEMU -- userspace
#                                         still degrades itself to the gl-sw
#                                         stack, so the same image renders.)
#
# GL=1 also stamps `nvidia.nouveau_uapi` (the nouveau-compatible DRM ioctl
# surface — see docs/README-nouveau-uapi.md): Mesa's nouveau_dri.so / NVK need
# it or every GETPARAM/GEM/CHANNEL ioctl returns ENOSYS. It is a no-op without
# a real NVIDIA GPU (nothing to answer), so it is harmless in QEMU.
#
# Why GL=1 can't render HARDWARE GL in QEMU: the virtio-gpu we expose is
# 2D-ONLY — its DRM ioctl surface is a single GETPARAM stub, no virgl/3D
# (drivers/src/virtio/gpu.rs). Hardware GL in QEMU would need the guest virgl
# protocol (large) + virglrenderer on the host. What the GL=1 image does in
# QEMU instead: eclipse-init (build_child_env) and /etc/profile both apply the
# kernel's own two-condition logic — the flag is a REQUEST, an NVIDIA GPU is
# the CAPABILITY — and with no NVIDIA GPU they degrade the session to the SAME
# software-GL stack as GL=sw (labwc on GLES2/llvmpipe, clients on llvmpipe).
# Leaving the env unpinned instead put labwc on pixman with hardware-probing
# clients: glxgears rendered (FPS on the console) into buffers the pixman
# compositor never composited — no window. On real NVIDIA hardware, GL=1
# defaults to GLES2/zink; if labwc dies twice the init degrades to pixman for
# the rest of that boot (`nvidia.wlr_pixman` forces software from the start).
#
# NOTE for real hardware: the ESP's rboot.conf cmdline is written from CMDLINE,
# so a default build stamps `renderer=auto` there. auto resolves per GPU at
# boot (eclipse-init detect_renderer): NVIDIA WITHOUT the nvidia.nouveau_uapi
# flag -> pixman (the kernel uAPI is off, so hardware GL cannot exist — same
# two-condition rule as everywhere else); any other GPU -> gl-sw; no GPU ->
# pixman. Force `GL=1` for GPU accel on NVIDIA, or edit the ESP's rboot.conf.
# Extra kernel cmdline options, appended verbatim to CMDLINE. This is the knob
# for every boot-time flag that has no Makefile variable of its own, and there
# are a dozen of those (`drm.present_probe`, `drm.atomic`, `drm.flip_fence=off`,
# `smp=off`, `nvidia.wlr_gles2`, ...). Without it the only way to try one was to
# set CMDLINE by hand -- which drops LOG, TERM, console.shell, ROOT, ROOTPROC,
# desktop= and renderer= all at once, so the guest boots to nothing -- or to
# edit the ESP's rboot.conf after every build. Several options are separated by
# colons, the same way CMDLINE separates its own:
#
#   make qemu KOPTS=drm.present_probe
#   make qemu KOPTS=drm.present_probe:drm.flip_fence=off
#
# Changing it does NOT rebuild the image: `justrun` seds the new cmdline into
# the ESP's rboot.conf and mcopies that one file in.
KOPTS ?=
kopts_arg := $(if $(KOPTS),:$(KOPTS))

GL ?= auto
gl_arg := $(if $(filter 0,$(GL)),:renderer=pixman,$(if $(filter sw,$(GL)),:renderer=gl-sw,$(if $(filter 1,$(GL)),:renderer=gl:nvidia.nouveau_uapi:nvidia.cepresent,:renderer=auto)))

ifeq ($(LINUX), 1)
  ifeq ($(ARCH), x86_64)
    CMDLINE ?= LOG=$(LOG):TERM=xterm-256color:console.shell=true:virtcon.disable=true:ROOT=/dev/vda:ROOTPROC=/bin/busybox?sh$(desktop_arg)$(boottrace_arg)$(gl_arg)$(kopts_arg)
  else
    CMDLINE ?= LOG=$(LOG)$(desktop_arg)$(boottrace_arg)$(gl_arg)$(kopts_arg)
  endif
else
  CMDLINE ?= LOG=$(LOG):TERM=xterm-256color:console.shell=true:virtcon.disable=true$(desktop_arg)$(boottrace_arg)$(gl_arg)$(kopts_arg)
endif

# `prebuilt/zircon/` names its directories the Fuchsia way (x64, arm64,
# riscv64), not the way this tree spells architectures. The ZBI used to be
# taken from `x64/` for EVERY arch, so a riscv64 or aarch64 zircon build was
# handed an x86_64 ZBI -- the same mismatch `scripts/zircon_core_test.py`
# guards against for LINUX=1. `loader/src/zircon.rs` picks userboot and the
# vDSO per `target_arch` from these same directories, so both must agree.
zbi_dir := x64
ifeq ($(ARCH), aarch64)
  zbi_dir := arm64
else ifeq ($(ARCH), riscv64)
  zbi_dir := riscv64
endif

# Which image variant to boot. The root Makefile owns this knob and passes it
# down; this default keeps a bare `make -C zCore run` behaving as it always has.
# `desktop` carries NO suffix on purpose, so every historical path is unchanged.
VARIANT ?= desktop
ifeq ($(filter $(VARIANT),desktop minimal),)
  $(error VARIANT debe ser `desktop` o `minimal`, no `$(VARIANT)`)
endif
VARIANT_SUFFIX := $(patsubst desktop,,$(patsubst minimal,-minimal,$(VARIANT)))

ifeq ($(LINUX), 1)
# Variant-suffixed, because `cargo image --variant minimal` writes
# `zCore/x86_64-minimal.img` and leaves `x86_64.img` alone. Without the suffix
# here, `make qemu VARIANT=minimal` built the minimal image and then booted the
# DESKTOP one -- or, on a tree that had only ever built minimal, booted nothing.
  user_img := $(ARCH)$(VARIANT_SUFFIX).img
else ifeq ($(USER), 1)
  user_img := ../zircon-user/target/zcore-user.zbi
else
  user_img := ../prebuilt/zircon/$(zbi_dir)/$(ZBI).zbi
endif
# Default: the QEMU live SFS (`x86_64.img`, desktop + payloads). `make iso`
# overrides this with `ignored/target/iso-initramfs.img` (installer only).
INITRAMFS_IMG ?= $(user_img)

ifeq ($(PLATFORM), libos)
  LIBOS := 1
endif
ifeq ($(LIBOS), 1)
  build_path := ../target/$(MODE)
  PLATFORM := libos
  ifeq ($(LINUX), 1)
    ARGS ?= /bin/busybox
  else
    ARGS ?= $(user_img) $(CMDLINE)
  endif
else
  build_path := ../target/$(ARCH)/$(MODE)
endif

################ Internal variables ################

QEMU ?= qemu-system-$(ARCH)
qemu := $(QEMU)
kernel_elf := $(build_path)/zcore
kernel_img := $(build_path)/zcore.bin
esp := $(build_path)/esp
ovmf := ../rboot/OVMF.fd
qemu_disk := $(build_path)/disk.qcow2

# `make qemu` used to hand QEMU the ESP *directory* via `-drive fat:rw:$(esp)`,
# whose built-in FAT emulation is FAT16 and caps at ~504 MiB. Once the image
# grew (the baked-in X.Org stack pushes the initramfs well past that), QEMU
# aborted: "Directory does not fit in FAT16". Build a real FAT32 image instead
# when the tools are available (mkfs.vfat + mtools), sized to the ESP contents
# — this is what a real hardware ESP is anyway. Fall back to the old directory
# method (fine for small images / hosts without the tools).
esp_img := $(build_path)/esp.img
have_vfat := $(shell command -v mkfs.vfat >/dev/null 2>&1 && command -v mcopy >/dev/null 2>&1 && command -v mmd >/dev/null 2>&1 && echo yes)
ifeq ($(have_vfat),yes)
  x86_esp_drive := -drive format=raw,file=$(esp_img)
else
  x86_esp_drive := -drive format=raw,file=fat:rw:$(esp)
endif

ifeq ($(shell uname), Darwin)
  sed := sed -i ""
else
  sed := sed -i
endif


################ Export environments ###################

export ARCH
export SMP
export PLATFORM
export LOG
export USER_IMG=$(realpath $(user_img))

################ Cargo features ################

ifeq ($(LINUX), 1)
  features := linux
else
  features := zircon
endif

# `uname -m` spells 64-bit ARM `arm64` on Darwin and `aarch64` on Linux; this
# tree spells it `aarch64` everywhere (target names, `prebuilt/zircon/arm64`,
# `zCore/src/platform/aarch64`). Normalise the HOST spelling before comparing,
# so an Apple-silicon host accepts the same `ARCH=aarch64` a Linux arm host
# does. Without this, CI's `Zircon Core Test Libos (aarch64 macOS)` job died in
# the `$(error)` below on every run: its step only wanted to build and record a
# SKIP, but `shell: /bin/bash -e` aborts the step at the failing `make`.
host_arch := $(shell uname -m)
ifeq ($(host_arch), arm64)
  host_arch := aarch64
endif

ifeq ($(LIBOS), 1)
  ifneq ($(ARCH), $(host_arch))
    $(error "ARCH" must be "$(host_arch)" for libos mode)
  endif
  features += libos
else
  ifeq ($(ARCH), riscv64)
    ifeq ($(PLATFORM), d1)
	features += board-d1 link-user-img
    else ifeq ($(PLATFORM), fu740)
	SMP := 5
	features += board-fu740
    else ifeq ($(PLATFORM), c910light)
	features += board-c910light link-user-img
    endif
  else ifeq ($(ARCH), aarch64)
  	ifeq ($(PLATFORM), raspi4b)
  	  features += link-user-img
  	endif
  endif
endif

# Embed the boot medium INSIDE the kernel instead of expecting the bootloader
# to hand it over. `link-user-img` makes `zCore/src/fs.rs` `include_bytes!` the
# image named by `USER_IMG` and return it from `init_ram_disk()`, so the kernel
# needs nothing at all from the loader to find its root.
#
# This is what makes an aarch64 ISO possible. An ISO is ONE medium, so the root
# cannot come from a second block device -- and the prebuilt rayboot that boots
# aarch64 has no initramfs field in its `Boot.json`, so it cannot pass one
# either. With the image inside `disk/os`, which is the very file rayboot reads
# off the ESP, the whole question goes away and the loader is untouched.
#
# Off by default: `make qemu ARCH=aarch64` hands QEMU two drives and that keeps
# working as it always has, with a kernel that is not 100+ MiB. `raspi4b` above
# already turned it on for the same reason (no handoff on that board).
LINK_USER_IMG ?= 0
ifeq ($(LINK_USER_IMG), 1)
  ifeq ($(filter link-user-img,$(features)),)
    features += link-user-img
  endif
endif

ifeq ($(MOCK), 1)
  features += mock-disk
endif

# Memory-corruption forensics. Behind this feature `zCore/src/memory_x86_64.rs`
# puts a 16-byte redzone with an 0xAB canary after every heap allocation, 0xA5
# poison on a heap free and 0x5A on a frame free, and a bitset of allocated
# frames that reports a double alloc and a double free ([frametrack]).
#
# This catches an overrun AT THE WRITE instead of ten minutes later, as a
# BTreeMap that blows up or a Vec whose length was overwritten -- which is how
# the last two corruptions arrived. Off by default: it costs a SeqCst RMW per
# frame on the hottest path in the memory system.
#
# x86_64 has the full set (zCore/src/memory_x86_64.rs); riscv64 and aarch64
# share zCore/src/memory.rs and get its own: a quarantine that poisons every
# freed block and reports a write to it, a canary after each heap block, a
# check that two CPUs are never inside the heap lock, and a walk of the buddy's
# free lists on every heap operation that names a clobbered node. Any other
# architecture would quietly build a kernel with no memory debugging that looks
# like it has some -- hence an error rather than a silence.
ifeq ($(MEM_DEBUG), 1)
  ifeq ($(filter $(ARCH), x86_64 riscv64 aarch64),)
    $(error MEM_DEBUG=1 only exists for ARCH=x86_64, riscv64 and aarch64)
  endif
  features += mem-debug
endif

# The user-pointer leak scanner, in a switch of its own.
#
# `uleak-scan` watches the return path of every data-returning syscall for a
# kernel physmap pointer (`0xffff8000_...`) on its way to userspace -- the
# original cause of apk dying with `rbp` in kernel space. Its own doc comment
# in `kernel-hal/src/common/user.rs` says "re-enable the feature to chase a
# regression", and until now there was no way to: no switch here, no job
# building it. A tool you are told to turn on and cannot is not a tool.
#
# Not under LIBOS=1: the scan is `cfg(not(feature = "libos"))`, so asking for
# it there would build a kernel with no scanner that looks like it has one.
ifeq ($(ULEAK_SCAN), 1)
  ifeq ($(LIBOS), 1)
    $(error ULEAK_SCAN=1 does not exist in LIBOS mode (the scan is cfg(not(libos)), see kernel-hal/src/common/user.rs))
  endif
  features += uleak-scan
endif

ifeq ($(TEST), 1)
  features += baremetal-test
  NET := loopback
endif

ifeq ($(GRAPHIC), on)
  features += graphic
else ifeq ($(MAKECMDGOALS), vbox)
  features += graphic
endif

ifeq ($(NET), loopback)
  features += loopback
endif

################ Cargo build args ################

build_args := --features "$(features)"

ifneq ($(LIBOS), 1) # no_std
  build_args += --no-default-features --target $(ARCH).json -Z json-target-spec -Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem
endif

ifeq ($(MODE), release)
  build_args += --release
endif

ifeq ($(V), 1)
  build_args += --verbose
endif

################ QEMU options ################

# USB pointer attached to the emulated xHCI: `tablet` (default) or `mouse`.
#
# `usb-tablet` reports ABSOLUTE coordinates and is decoded by the tablet arm of
# the HID driver. `usb-mouse` is a boot-subclass relative mouse
# (bInterfaceSubClass 1, bInterfaceProtocol 2) whose report descriptor declares
# buttons, X, Y and a Wheel -- the shape of every mouse on a real desk.
#
# Only the tablet has ever run here, so everything the relative path does that
# the absolute one does not -- parsing the report descriptor, SET_PROTOCOL,
# decoding the wheel out of a report-protocol report -- has never been
# exercised by anything, in CI or by hand. That is why "works in QEMU" has kept
# saying nothing about the mouse on real hardware. `USB_POINTER=mouse` runs it.
#
# The two are mutually exclusive on purpose: an absolute pointer takes the
# pointer role away from every relative one (USB_ABS_POINTER), so attaching
# both would leave the mouse's reports decoded by nothing.
USB_POINTER ?= tablet
# USB_INPUT=off: no USB keyboard or pointer on the xhci, so what QEMU is
# typed (QMP input-send-event) goes to the PS/2 keyboard and mouse, as it
# must to try the i8042's driver (`KOPTS=udriver=i8042@0`).
USB_INPUT ?= on

qemu_opts := -smp $(SMP) -device qemu-xhci,id=xhci
ifneq ($(USB_INPUT),off)
qemu_opts += -device usb-kbd,bus=xhci.0 -device usb-$(USB_POINTER),bus=xhci.0
endif

ifeq ($(ARCH), x86_64)
  qemu_opts += \
		-machine q35 \
		-cpu Haswell,+smap,-check,+fsgsbase \
		-m 12G \
		-serial mon:stdio \
		-serial file:/tmp/serial.out \
		-drive format=raw,if=pflash,readonly=on,file=$(ovmf) \
		$(x86_esp_drive) \
		-nic none
else ifeq ($(ARCH), riscv64)
  # `v=true`: the vector unit. QEMU 8.2's `virt` leaves it off, and Fuchsia's
  # riscv64 libc uses vector instructions in its start-up, so without it
  # `userboot` dies on its first one. The kernel saves the state lazily
  # (`trapframe::VectorState`) and switches it on for user mode only when
  # the device tree says the hart has it, so a QEMU without this is still a
  # working machine, just one whose Zircon user space cannot start. `vlen`
  # is well inside the width the user context is sized for (VLEN 256).
  #
  # `-m 2G`: the root filesystem travels inside the guest's memory (`-initrd`).
  # From 1 GiB up, QEMU 10 puts it 512 MiB into RAM (8.2: 128 MiB) and
  # the device tree after it, so 1 GiB left 508 MiB for the image and the
  # machine did not start: "No enough memory to place DTB after kernel/initrd".
  # `RISCV64_GUEST_MIB` (xtask/src/linux/image.rs) is this number, and a test
  # there reads it from here.
  qemu_opts += \
		-machine virt \
		-cpu rv64,v=true,vlen=128,vext_spec=v1.0 \
		-bios default \
		-m 2G \
		-no-reboot \
		-serial mon:stdio \
		-serial file:/tmp/serial.out \
		-kernel $(kernel_img) \
		-initrd $(USER_IMG) \
		-append "$(CMDLINE)"
else ifeq ($(ARCH), aarch64)
  # The root filesystem is a writable image that outlives the boot, and a
  # test run kills QEMU whenever a case times out. SFS has no journal: the
  # boot after such a kill panicked on the image it was left
  # (`rcore-fs-sfs/src/lib.rs:1285 assertion failed:
  # !self.free_map.read()[id]`, or `:658 Unknown file type`), and the suite
  # died on a broken pipe to a QEMU that was gone. A test boot writes to a
  # throwaway overlay instead, so every restart finds the image as built.
  comma := ,
  aarch64_rootfs_opts := $(if $(filter 1,$(TEST)),$(comma)snapshot=on)
  # The image of the variant asked for: `VARIANT=minimal` builds
  # `aarch64-minimal.img`, and with `aarch64.img` spelled out here it booted
  # the desktop image, or nothing on a tree that only has the minimal one.
  aarch64_rootfs := $(if $(filter 1,$(LINUX)),$(user_img),aarch64.img)
	qemu_opts += \
		-machine virt$(if $(filter smmuv3,$(IOMMU)),$(comma)iommu=smmuv3) \
		-cpu cortex-a72 \
		-m 1G \
		-serial mon:stdio \
		-serial file:/tmp/serial.out \
		-bios ../ignored/target/aarch64/firmware/QEMU_EFI.fd \
		-hda fat:rw:disk \
		-drive file=$(aarch64_rootfs),if=none,format=raw,id=x0$(aarch64_rootfs_opts) \
		-device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0
endif

# Which NIC model the guest sees. `e1000e` is the default because it is what
# every log in the tree was taken against; `NIC=pcnet` is how the AMD
# PCnet driver (`drivers/src/net/pcnet32.rs`) is exercised, since that chip
# is the one AMD part QEMU emulates. Any `-device` name QEMU knows works:
# `qemu-system-x86_64 -device help` lists them.
NIC ?= e1000e

# `NIC=none`: no such card at all, for a machine whose only network card is
# the one a userspace driver takes (`UNET=1`).
#
# `NIC_NET=none`: the card is there with nothing plugged into it, as a port
# with no cable.
ifeq ($(NIC_NET), none)
  qemu_opts += -device $(NIC)
else ifneq ($(NIC), none)
  qemu_opts += \
	-netdev user,id=net1 \
	-device $(NIC),netdev=net1 \
	-object filter-dump,id=f0,netdev=net1,file=/tmp/eclipse.pcap
endif

# `NIC2=<model>`: a second card, of that model, on a user-mode network of
# its own (10.0.4.0/24): a machine with two ports. The kernel lends the
# stack process every card it drives, and that stack is the machine's
# network by whichever has an address (`tools/eclipse-netstack`, `cards`).
NIC2_NET ?= user,net=10.0.4.0/24
ifneq ($(NIC2),)
  qemu_opts += -netdev $(NIC2_NET),id=net2 -device $(NIC2),netdev=net2
endif
qemu_opts += -no-reboot

# IOMMU=intel: an Intel IOMMU (VT-d, QEMU `intel-iommu`) in front of the PCI
# devices. The kernel uses it unless `KOPTS=iommu=off`, which leaves the
# devices as without one. It has to come before every other device.
# virtio devices bypass it unless they are given `iommu_platform=on`.
# IOMMU=amd: the AMD one (QEMU `amd-iommu`, interrupt remapping off).
# IOMMU=amd-ir: the same with interrupt remapping on, so that a claimed
# device's interrupts go through the table the kernel gives it.
# IOMMU=smmuv3 (aarch64): QEMU `virt`'s SMMUv3 in front of the PCIe bus.
# IOMMU=intel-ir: the Intel one with interrupt remapping on (xAPIC ids, no
# x2APIC), which the kernel then uses for every interrupt.
ifeq ($(IOMMU),intel)
  qemu_opts := -device intel-iommu $(qemu_opts)
else ifeq ($(IOMMU),intel-ir)
  qemu_opts := -device intel-iommu,intremap=on,eim=off $(qemu_opts)
else ifeq ($(IOMMU),amd)
  qemu_opts := -device amd-iommu,intremap=off $(qemu_opts)
else ifeq ($(IOMMU),amd-ir)
  qemu_opts := -device amd-iommu,intremap=on $(qemu_opts)
endif

# Capture packets to dump.pcap only when explicitly requested (PCAP=on).
# The filter-dump hook adds a synchronous disk write per packet and can
# reduce bulk-download throughput by an order of magnitude.
ifeq ($(PCAP), on)
  ifneq ($(NIC), none)
    ifneq ($(NIC_NET), none)
      qemu_opts += -object filter-dump,id=f1,netdev=net1,file=dump.pcap
    endif
  endif
endif

ifeq ($(DISK), on)
  ifeq ($(ARCH), x86_64)
    qemu_opts += -device virtio-blk-pci,drive=userdisk
  else ifeq ($(ARCH), riscv64)
    qemu_opts += -device virtio-blk-device,drive=userdisk
  endif
  qemu_opts += -drive format=qcow2,id=userdisk,if=none,file=$(qemu_disk)
endif

# USBDISK=<raw image>: a USB disk (usb-storage) on the xhci, which
# `udriver=xhci@0` leaves to its driver in userspace with the keyboard.
# USB_HUB=on: a hub on the xhci, with a USB mouse behind it and the USB disk
# too when there is one.
ifeq ($(USB_HUB),on)
  qemu_opts += -device usb-hub,bus=xhci.0,port=3,id=usbhub -device usb-mouse,bus=xhci.0,port=3.2
  usbdisk_at := ,port=3.1
endif
ifneq ($(USBDISK),)
  qemu_opts += -drive file=$(USBDISK),if=none,format=raw,id=usbdisk
  qemu_opts += -device usb-storage,bus=xhci.0,drive=usbdisk$(usbdisk_at)
endif

# UDISK=<raw image>: one more virtio disk, for the driver in userspace. The
# kernel leaves every virtio disk to that driver but the one it boots from on
# a machine with no initrd: on aarch64 the root disk is the first, so this
# one is 1; riscv64 and x86_64 boot from an initrd, so it is 0 there.
# `tools/zx-device-claim` checks that a process can take it.
ifneq ($(UDISK),)
  qemu_opts += -drive file=$(UDISK),if=none,format=raw,id=udisk
  ifeq ($(ARCH), aarch64)
    qemu_opts += -device virtio-blk-device,drive=udisk,bus=virtio-mmio-bus.1
  else ifeq ($(ARCH), riscv64)
    qemu_opts += -device virtio-blk-device,drive=udisk
  else
    qemu_opts += -device virtio-blk-pci,drive=udisk
  endif
endif

# UNVME=<raw image>: an NVMe disk (QEMU `nvme`, on PCI), served by the
# driver in userspace (`tools/eclipse-udrivers`, `udrv-nvme`): the kernel
# has none of its own. On aarch64 the controller is on `virt`'s PCIe bus,
# which the kernel finds in the device tree QEMU leaves at the base of RAM.
ifneq ($(UNVME),)
  qemu_opts += -drive file=$(UNVME),if=none,format=raw,id=unvme
  qemu_opts += -device nvme,serial=eclipse0,drive=unvme
endif

# UAHCI=<raw image>: one more AHCI controller with that SATA disk on its
# first port, served by the driver in userspace (`udrv-ahci`), as the
# kernel has no AHCI driver of its own: on x86_64 it is the first
# AHCI controller on the bus, before q35's own (00:1f.2), which holds the
# boot disk and is `ahci@1`.
ifneq ($(UAHCI),)
  qemu_opts += -device ahci,id=uahci
  qemu_opts += -drive file=$(UAHCI),if=none,format=raw,id=uahcid
  qemu_opts += -device ide-hd,drive=uahcid,bus=uahci.0
endif

# UNET=1: a virtio network card on a user-mode network of its own
# (10.0.3.0/24, so that it is not the kernel card's 10.0.2.0/24), for a
# driver in userspace. The kernel has no virtio-net driver, so it leaves
# the first such card for a process to claim without a word in KOPTS
# (`udriver=virtio-net@0` says the same; with UDISK the disk is named:
# `udriver=virtio-blk@N`). `unetstack=none` in KOPTS is the boot where the
# kernel does not leave it and nothing takes it.
#
# Who claims it is the network stack that runs as a process
# (`tools/eclipse-netstack`), which is the card's driver too and asks a
# DHCP server for its address; `unetstack=ADDR/PREFIX[,GATEWAY]` in KOPTS
# gives it one. With `NIC=none` that card is the machine's only one and
# every program's sockets are that stack's; a card of the kernel's as
# well is lent to it too.
#
# Without UNET that stack has the first card the kernel drives itself (the
# e1000e of an x86_64 run): the kernel goes on driving it and lends it, its
# frames go to the stack process and that stack is the network of every
# program, as with a card of its own. `unetcard=kernel` lends
# it even with UNET's card there, which then is not left to userspace.
#
# On x86_64 that e1000e is left to userspace instead, without a word: the
# kernel does not bring it up, and the stack process claims it and is its
# driver (`tools/eclipse-udrivers/src/e1000e.rs`), as with UNET's card.
# `unetcard=kernel` in KOPTS is the boot where the kernel drives it and
# lends it, as above; `udriver=e1000e@0` asks for the userspace driver on
# the other architectures.
#
# UNET_NET=<backend>: what that card is plugged into, in place of the
# user-mode network. A user-mode network answers for its own addresses and
# lets nothing in, so nobody can ping the guest through it; with
# `UNET_NET=socket,udp=127.0.0.1:5700,localaddr=127.0.0.1:5701` every frame
# the card sends is a datagram to port 5700 of this machine and every
# datagram to port 5701 a frame it receives, which is what
# `scripts/udp_ping.py` speaks. For TCP, QEMU's own is the other end: with
# `UNET_NET=user,net=10.0.9.0/24,host=10.0.9.1,hostfwd=tcp:127.0.0.1:5800-10.0.9.15:7000`
# a connection to port 5800 of this machine is one to port 7000 of the
# guest, which is what `scripts/tcp_bench.py` makes.
UNET_NET ?= user,net=10.0.3.0/24
ifneq ($(UNET),)
  qemu_opts += -netdev $(UNET_NET),id=unet
  ifeq ($(ARCH), aarch64)
    qemu_opts += -device virtio-net-device,netdev=unet,bus=virtio-mmio-bus.2
  else ifeq ($(ARCH), riscv64)
    qemu_opts += -device virtio-net-device,netdev=unet
  else
    qemu_opts += -device virtio-net-pci,netdev=unet
  endif
  # PCAP=on: what crosses that card, to unet.pcap.
  ifeq ($(PCAP), on)
    qemu_opts += -object filter-dump,id=f2,netdev=unet,file=unet.pcap
  endif
endif

# UINPUT=1: a virtio keyboard (`id=ukbd`) and a virtio tablet (`id=utab`),
# for the userspace input driver: `udriver=virtio-input@0` in KOPTS leaves
# the keyboard to it (`tools/eclipse-udrivers/src/input.rs`). QMP=<path>: a
# QMP socket at that path, to type on them from this machine with
# `input-send-event`.
ifneq ($(UINPUT),)
  ifeq ($(ARCH), x86_64)
    qemu_opts += -device virtio-keyboard-pci,id=ukbd -device virtio-tablet-pci,id=utab
  else ifeq ($(ARCH), aarch64)
    # Beside the disk (.0) and UNET's card (.2): a device QEMU places by
    # itself goes on the last transport, which the kernel does not reach.
    qemu_opts += -device virtio-keyboard-device,id=ukbd,bus=virtio-mmio-bus.3 \
		-device virtio-tablet-device,id=utab,bus=virtio-mmio-bus.4
  else
    qemu_opts += -device virtio-keyboard-device,id=ukbd -device virtio-tablet-device,id=utab
  endif
endif
ifneq ($(QMP),)
  qemu_opts += -qmp unix:$(QMP),server=on,wait=off
endif

ifeq ($(GRAPHIC), on)
  ifeq ($(ARCH), x86_64)
    ifeq ($(GL), 1)
      # GL=1 (opt-in): the hardware GPU renderer path, meant for real-hardware
      # nouveau (drivers/src/display/nvidia.rs). In QEMU our virtio-gpu is
      # 2D-only, so this does NOT render here — kept for parity/experiments. The
      # GPU stays plain `-vga virtio` (a virgl-capable `virtio-vga-gl` needs
      # virglrenderer on the host, which many hosts lack); `-display gtk,gl=on`
      # only enables GL on the host window. For a rendering desktop in QEMU use
      # GL=auto (default) or GL=sw.
      qemu_opts += -vga virtio -display gtk,gl=on
    else
      # GL=auto (default; -> gl-sw in QEMU), GL=0 (pixman) and GL=sw all scan out
      # through the plain 2D virtio GPU — no host virgl needed.
      qemu_opts += -vga virtio
    endif
  else ifeq ($(ARCH), riscv64)
    qemu_opts += \
		-device virtio-gpu-device \
		-device virtio-keyboard-device \
		-device virtio-mouse-device
  endif
else
  qemu_opts += -display none
endif

# Intel HD Audio: the guest driver matches PCI class 04:03 and needs a codec
# (`hda-output`) or STATESTS stays 0. Host backend is whatever this QEMU was
# built with — the /usr/local build only has none/oss/wav, distro QEMU has
# pipewire/pa/alsa. AUDIO=off keeps the guest codec but silences the host
# (`none`). AUDIODEV=wav dumps PCM to AUDIOWAV.
AUDIO ?= on
AUDIODEV ?=
AUDIOWAV ?= /tmp/eclipse-qemu.wav
ifeq ($(ARCH), x86_64)
  qemu_audiodevs := $(shell $(qemu) -audiodev help 2>/dev/null)
  ifeq ($(AUDIO),on)
    ifeq ($(filter pipewire pa alsa,$(qemu_audiodevs)),)
      ifneq ($(wildcard /usr/bin/qemu-system-$(ARCH)),)
        distro_audiodevs := $(shell /usr/bin/qemu-system-$(ARCH) -audiodev help 2>/dev/null)
        ifneq ($(filter pipewire pa alsa,$(distro_audiodevs)),)
          qemu := /usr/bin/qemu-system-$(ARCH)
          qemu_audiodevs := $(distro_audiodevs)
        endif
      endif
    endif
  endif
  # A backend this QEMU was BUILT with is not a backend this host can OPEN.
  # CI runners and headless containers ship the PipeWire client library with no
  # session behind it, and QEMU then refuses to start at all -- "Could not
  # create PipeWire context: No such file or directory" -- taking every
  # QEMU-driven test with it. So require the backend's socket/device to exist,
  # and otherwise fall back to `wav`, which needs nothing from the host and
  # still clocks the guest codec.
  audio_runtime := $(or $(XDG_RUNTIME_DIR),/run/user/$(shell id -u))
  # Where PulseAudio listens: the per-user socket under XDG_RUNTIME_DIR, what
  # PULSE_SERVER names, or the system instance. Looking only at the first is
  # how this probe sent `make qemu` to the ALSA backend ON ECLIPSE ITSELF:
  # Eclipse runs `pulseaudio --system` on /run/pulse/native (PULSE_SERVER
  # points there) and never creates /run/user/0/pulse/native, so `pa` was
  # judged unusable on the one host that always has it. QEMU then went out
  # through the ALSA pulse plugin, which tears its stream down and builds a
  # new one on every xrun -- ~60 a second, measured, each taking the sink and
  # silencing Firefox and mpg123 for as long as the guest played.
  # pa_system_sock is a variable so a test can point it at a temp dir.
  pa_system_sock ?= /run/pulse/native
  pa_env_sock := $(patsubst unix:%,%,$(filter unix:%,$(PULSE_SERVER)))
  pa_sock := $(firstword $(wildcard $(audio_runtime)/pulse/native $(pa_env_sock) $(pa_system_sock)))
  audio_usable := $(strip \
    $(if $(wildcard $(audio_runtime)/pipewire-0),pipewire) \
    $(if $(pa_sock),pa) \
    $(if $(wildcard /dev/snd/pcm*),alsa))
  # Preference order comes from the text argument, not the pattern list.
  audio_pick := $(firstword $(filter $(audio_usable),$(filter $(qemu_audiodevs),pipewire pa alsa)))
  ifeq ($(AUDIODEV),)
    ifeq ($(AUDIO),off)
      AUDIODEV := none
    else ifneq ($(audio_pick),)
      AUDIODEV := $(audio_pick)
    else
      AUDIODEV := wav
    endif
  endif
  ifeq ($(AUDIODEV),wav)
    qemu_opts += -audiodev wav,id=snd0,path=$(AUDIOWAV)
  else ifeq ($(AUDIODEV),pipewire)
    # Default PW buffer is tiny; HDA + PW dropouts/silence are common without
    # extra latency (see qemu-devel PipeWire backend threads).
    qemu_opts += -audiodev pipewire,id=snd0,out.latency=100000
  else ifeq ($(AUDIODEV),pa)
    # Name the socket we actually found: libpulse's own default is the
    # per-user path, which on Eclipse does not exist.
    pa_comma := ,
    qemu_opts += -audiodev pa,id=snd0$(if $(pa_sock),$(pa_comma)server=unix:$(pa_sock))
  else
    qemu_opts += -audiodev $(AUDIODEV),id=snd0
  endif
  qemu_opts += -device intel-hda,id=snd -device hda-output,bus=snd.0,cad=0,audiodev=snd0
  ifneq ($(filter run justrun debug,$(MAKECMDGOALS)),)
    $(info [qemu] audio backend=$(AUDIODEV) via $(qemu)$(if $(filter wav,$(AUDIODEV)), -> $(AUDIOWAV)))
  endif
endif

ifeq ($(GRAPHIC)$(ARCH), onx86_64)
ifneq ($(GL), 1)
  # Which window QEMU opens. Distro QEMU (Ubuntu/Debian) ships its gtk and
  # sdl windows as loadable modules in a SEPARATE package, qemu-system-gui,
  # which is only a Recommends of qemu-system-x86 -- so an install with
  # recommends off (the README's line, and Eclipse OS's own apt, which sets
  # APT::Install-Recommends "false") has no window at all, and QEMU then
  # runs headless on a VNC server at localhost:5900 WITHOUT saying so: the
  # guest boots, the serial console works, and no window ever appears.
  # So when there is a desktop to open a window on, ask QEMU which windows
  # it has: pick gtk (else sdl) explicitly, so a window that cannot open
  # fails loudly, and say what to install when it has neither. With no
  # DISPLAY/WAYLAND_DISPLAY (CI, ssh) nothing changes. DISPLAY_UI=<name>
  # forces one (`make qemu DISPLAY_UI=sdl`). This runs after the audio block,
  # which may swap $(qemu) for /usr/bin's, so it asks the QEMU that runs.
  ifneq ($(DISPLAY_UI),)
    qemu_opts += -display $(DISPLAY_UI)
  else ifneq ($(WAYLAND_DISPLAY)$(DISPLAY),)
    qemu_displays := $(shell $(qemu) -display help 2>/dev/null)
    ifneq ($(filter gtk,$(qemu_displays)),)
      qemu_opts += -display gtk
    else ifneq ($(filter sdl,$(qemu_displays)),)
      qemu_opts += -display sdl
    else ifneq ($(filter run justrun debug,$(MAKECMDGOALS)),)
      $(warning [qemu] $(qemu) has no gtk/sdl window (only: $(strip $(filter-out Available display backend types:,$(qemu_displays)))): it would run headless with VNC on localhost:5900. Install the window with: apt install qemu-system-gui (or make qemu DISPLAY_UI=curses))
    endif
  endif
endif
endif

ifeq ($(ARCH), x86_64)
  ifeq ($(PLATFORM), qemu)
    ifeq ($(ACCEL), 1)
      ifeq ($(shell uname), Darwin)
        qemu_opts += -accel hvf
      else ifeq ($(wildcard /dev/kvm),)
        # No /dev/kvm (e.g. building and running inside Eclipse OS, which has
        # no KVM yet): fall back to TCG instead of failing in QEMU.
        $(warning [qemu] /dev/kvm not found: running without -accel kvm (TCG, slow); ACCEL=0 hides this warning)
      else
        qemu_opts += -accel kvm -cpu host,migratable=no,+invtsc
      endif
	endif
  endif
endif

################ Make targets ################

.PHONY: all
all: build

.PHONY: build run test debug
ifeq ($(LIBOS), 1)
build: kernel
run:
	cargo run $(build_args) -- $(ARGS)
test:
	cargo test $(build_args)
debug: build
	gdb --args $(kernel_elf) $(ARGS)
else
build: $(kernel_img)
ifeq ($(PLATFORM), fu740)
	gzip -9 -cvf $(build_path)/zcore.bin > ./zcore.bin.gz
	mkimage -f ../prebuilt/firmware/riscv/fu740_fdt.its ./zcore-fu740.itb
	@echo 'Build zcore-fu740.itb FIT-uImage done'
else ifeq ($(PLATFORM), c910light)
	mkimage -A riscv -O linux -C none -T kernel -a 0x200000 -e 0x200000 \
		-n "zCore for c910" \
		-d $(build_path)/zcore.bin uImageC910
endif
run: build justrun
debug: build debugrun
endif

# The QCOW2 scratch disk is attached ONLY under `DISK=on` (see the `qemu_opts`
# rule above), and `DISK` defaults to empty, so requiring it on every run was
# wasted work everywhere and fatal on riscv64: that arm of the `$(qemu_disk)`
# rule converts `zCore/riscv64.img`, a Linux rootfs image that only
# `make image ARCH=riscv64` produces. A Zircon job never builds one, so every
# riscv64 Zircon run died inside the prerequisite -- `make` exit 2, 13 ms, QEMU
# never launched, zero guest output (`Zircon Core Test Baremetal (riscv64)`).
# The other two architectures took the `qemu-img create` arm, which needs no
# input file, which is why only riscv64 was red.
run_disk :=
ifeq ($(DISK), on)
  run_disk := $(qemu_disk)
endif

# The ESP image, built once and refreshed only when the tree under $(esp)/EFI
# changes. The recipe is a `define` because two targets need it: `build`
# (through `$(kernel_img)`, right after the initramfs is copied into the
# tree) and `justrun` (for a `make run` after editing the tree by hand).
#
# It used to live in `justrun` only. `scripts/linux_other_test.py` runs
# `make ... build` once, untimed, and then `make ... justrun` once PER CASE
# under a 60 s budget that also has to cover UEFI and the kernel boot
# (~22 s on a CI runner). With the desktop rootfs the image is ~3 GiB, and
# its first build (a 3 GiB `dd`, `mkfs.vfat` and an `mcopy` of the whole
# tree, on a runner's cold disk) landed inside the FIRST case's budget, so
# `/bin/busybox?cal`, the first case of the suite, was a TIMEOUT on every
# run of `Linux Other Test Baremetal (x86_64)` while the other nine passed
# in 21-27 s each. Building it in `build` moves that cost to where nothing
# is timing it; `justrun` then always takes the cheap branch.
# Size by APPARENT size: the initramfs SFS is written sparse (xtask `fuse`
# does `set_len`, and the free blocks -- 256 MiB of them on the QEMU live
# image -- are never touched), so plain `du` under-reports it by that much
# while mcopy copies the whole file. Sizing from `du -sm` produced a FAT32
# image the initramfs did not fit in ("Disk full" from mcopy). The
# `|| du -sm` fallback keeps non-GNU du (macOS) working as before.
# Rebuild the image only when it is missing or something OTHER than the
# cmdline changed. That cost is not small -- the QEMU live image is ~1.8 GiB,
# so a rebuild is a 1.8 GiB `dd`, a `mkfs.vfat` and an `mcopy` of the whole
# tree. `scripts/linux_libc_test.py` and `tests/linux_other_test.py` call
# `justrun` once PER TEST CASE under a 10 s budget, which that rebuild eats
# whole before QEMU is ever launched. The one-file `mcopy` below carries the
# new cmdline into the existing image, which is all that actually changed.
#
# TWO exclusions are needed, and only having the first is why this guard never
# once took the cheap branch:
#
# * `! -name rboot.conf`, because the `$(sed)` above rewrites that file on
#   EVERY `justrun`; and
# * `-type f`, because `sed -i` replaces it through a temporary file, which
#   bumps the mtime of the DIRECTORY holding it. `$(esp)/EFI/Boot` is not
#   excluded by name, so the guard matched it every single time.
#
# The symptom was the full `Building .../esp.img (1904 MiB FAT32 ...)` line
# once per test case in CI, and `Linux Other Test Baremetal (x86_64)` and
# `Linux Libc Test Baremetal (x86_64)` timing out on every case with zero
# guest output.
#
# The expensive branch builds into a SIDECAR and renames at the end, so the
# image only ever becomes visible complete. That branch does not fit in the
# 10 s per-case budget on a cold checkout, so the FIRST case is always killed
# part-way through it. Writing straight to $(esp_img) left behind a file of
# the right size with no filesystem structure inside, and the guard above
# trusted it -- the guard only asks whether the file EXISTS -- so the retry
# took the cheap branch and died on `::/EFI/Boot/rboot.conf: no match for
# target`, failing the whole job rather than just that one case. With the
# sidecar a killed build leaves nothing to trust and the retry rebuilds.
# The `&&` chain covers the other way this goes wrong: a step that FAILS
# without being killed must not publish a half-written image either.
#
# A file of 4 GiB or more cannot be on FAT32 at all, and mcopy does not fail
# over it: it prints `File "initramfs.img" too big` and exits 0. The image was
# published without its initramfs and the boot died in rboot with `failed to
# read file at offset 0x0: VOLUME_CORRUPTED`. So such a file stops the build
# here, by name and size. (`-size +Nc` is "more than N bytes", in GNU and BSD
# find alike.)
define build_esp_img
	@if [ ! -f "$(esp_img)" ] || [ -n "$$(find "$(esp)/EFI" -newer "$(esp_img)" \
	      -type f ! -name rboot.conf -print -quit 2>/dev/null)" ]; then \
	  big=$$(find "$(esp)/EFI" -type f -size +4294967295c -print 2>/dev/null); \
	  if [ -n "$$big" ]; then \
	    for f in $$big; do echo "error: $$f is $$(wc -c < "$$f") bytes; a FAT32 file stops at 4294967295 (4 GiB - 1)" >&2; done; \
	    echo "error: the ESP is FAT32: rebuild the image (cargo image) so the initramfs is under 4 GiB" >&2; \
	    exit 1; \
	  fi; \
	  esp_mb=$$(sh "$(abspath ../scripts/esp-size-mb.sh)" "$(esp)/EFI" 128) || exit 1; \
	  echo "Building $(esp_img) ($$esp_mb MiB FAT32 — real ESP image; fat:rw dir emulation caps at FAT16 504 MiB)"; \
	  rm -f "$(esp_img).tmp"; \
	  dd if=/dev/zero of="$(esp_img).tmp" bs=1M count=$$esp_mb status=none \
	    && mkfs.vfat -F 32 "$(esp_img).tmp" >/dev/null \
	    && mmd -i "$(esp_img).tmp" ::/EFI ::/EFI/Boot ::/EFI/zCore \
	    && mcopy -i "$(esp_img).tmp" -s "$(esp)/EFI" ::/ \
	    && mv -f "$(esp_img).tmp" "$(esp_img)"; \
	  rm -f "$(esp_img).tmp"; \
	else \
	  mcopy -i "$(esp_img)" -o "$(esp)/EFI/Boot/rboot.conf" ::/EFI/Boot/rboot.conf; \
	fi
endef

.PHONY: justrun
justrun: $(run_disk)
ifeq ($(ARCH), x86_64)
	$(sed) 's#cmdline=.*#cmdline=$(CMDLINE)#' $(esp)/EFI/Boot/rboot.conf
  ifeq ($(have_vfat),yes)
	$(build_esp_img)
  endif
endif
ifeq ($(ARCH), aarch64)
	$(sed) 's#\"cmdline\":.*#\"cmdline\": \"$(CMDLINE)\",#' disk/EFI/Boot/Boot.json
endif
ifeq ($(PLATFORM), d1)
	$(OBJCOPY) ../prebuilt/firmware/riscv/d1_fw_payload.elf --strip-all -O binary ./zcore_d1.bin
	dd if=$(kernel_img) of=zcore_d1.bin bs=512 seek=2048
	xfel ddr ddr3
	xfel write 0x40000000 zcore_d1.bin
	xfel exec 0x40000000
else
	$(qemu) $(qemu_opts)
endif


ifeq ($(ARCH), x86_64)
  gdb := gdb
else ifeq ($(ARCH), riscv64)
  gdb := riscv64-unknown-elf-gdb
endif

.PHONY: debugrun
debugrun: $(run_disk)
	cp .gdbinit_$(ARCH) .gdbinit
ifeq ($(ARCH), x86_64)
	$(sed) 's#cmdline=.*#cmdline=$(CMDLINE)#' $(esp)/EFI/Boot/rboot.conf
endif
ifeq ($(ARCH), aarch64)
	$(sed) 's#\"cmdline\":.*#\"cmdline\": \"$(CMDLINE)\",#' disk/EFI/Boot/Boot.json
endif
	$(qemu) $(qemu_opts) -S -gdb tcp::15234 &
	@sleep 1
	$(gdb)

.PHONY: kernel
kernel:
	@echo Building zCore kernel
	SMP=$(SMP) cargo build $(build_args)
# Patch the in-kernel symbol table into the freshly linked image, so crash
# reports name functions instead of printing bare addresses that only mean
# something against this exact ELF. Best-effort by design: a missing tool or a
# kernel without the `.ksyms` reservation warns and leaves the image alone.
ifneq ($(PLATFORM), libos)
	@python3 ../tools/gen_ksyms.py $(kernel_elf) || true
endif
# Stage the kernel where the aarch64 boot disk expects it. Guarded on libos
# as well as on the architecture: a libos build has no `--target` (see
# `build_args`), so cargo builds for the HOST and leaves the binary in
# `target/$(MODE)/zcore`, not under `target/aarch64/`. Without the guard the
# aarch64 libos job compiled fine and then died in this `cp` -- which is what
# `Zircon Core Test Libos (aarch64 Linux)` had been failing on. `$(kernel_elf)`
# already resolves to whichever of the two paths applies, so use it.
ifeq ($(ARCH), aarch64)
ifneq ($(PLATFORM), libos)
	@mkdir -p disk/EFI/Boot
	@cp $(kernel_elf) disk/os
endif
endif

.PHONY: disasm
disasm: build
	$(OBJDUMP) -d $(kernel_elf) > kernel.asm

.PHONY: header
header:
	$(OBJDUMP) -x $(kernel_elf) | less

# Resolve kernel addresses from a crash log against THIS tree's kernel.
#
#   make sym ADDRS="0xffffff0000349212 0xffffff0000051648 ..."
#
# Kernel backtraces (`[kfault-bt]`, `[heap-reentrant]`, `[oops]`, panic RIPs)
# print raw addresses, and they are only meaningful against the exact ELF that
# produced them -- two builds of the same commit on different machines do NOT
# share a .text layout, so a log symbolized against somebody else's kernel is
# worse than no symbols at all. Run this where the crashing kernel was built
# and paste the output next to the log.
.PHONY: sym
sym:
	@test -n "$(ADDRS)" || { echo 'usage: make sym ADDRS="0xffffff0000349212 0x..."'; exit 2; }
	@test -f $(kernel_elf) || { echo "no kernel at $(kernel_elf) -- run make build first"; exit 2; }
	@for a in $(ADDRS); do \
	  echo "=== $$a"; \
	  llvm-addr2line -e $(kernel_elf) -fCi $$a 2>/dev/null || addr2line -e $(kernel_elf) -fCi $$a; \
	done

.PHONY: clippy
clippy:
	SMP=$(SMP) cargo clippy $(build_args)

.PHONY: clean
clean:
	cargo clean
	@rm -rf disk

.PHONY: bootloader
bootloader:
ifeq ($(ARCH), x86_64)
	@cd ../rboot && env -u RUSTUP_TOOLCHAIN make build
endif

$(kernel_img): kernel bootloader
ifeq ($(ARCH), x86_64)
  ifeq ($(USER), 1)
	make -C ../zircon-user
  endif
	mkdir -p $(esp)/EFI/zCore $(esp)/EFI/Boot
	cp ../rboot/target/x86_64-unknown-uefi/release/rboot.efi $(esp)/EFI/Boot/BootX64.efi
	cp rboot.conf $(esp)/EFI/Boot/rboot.conf
	$(sed) 's#cmdline=.*#cmdline=$(CMDLINE)#' $(esp)/EFI/Boot/rboot.conf
# Strip debug info from the ESP copy of the kernel: the full ELF is ~137 MB of
# which only ~12 MB is loadable (PT_LOAD), and rboot reads the WHOLE file
# through the UEFI FAT driver at 50-200 MB/s — the fat ELF cost 0.7-2.7 s of
# every boot. --strip-debug (not --strip-all) keeps .symtab for in-kernel
# symbolization; the unstripped ELF stays at $(kernel_elf) for the
# llvm-addr2line crash-hunt workflow.
	@if command -v rust-objcopy >/dev/null 2>&1; then \
	  rust-objcopy --strip-debug $(kernel_elf) $(esp)/EFI/zCore/zcore.elf; \
	elif command -v objcopy >/dev/null 2>&1; then \
	  objcopy --strip-debug $(kernel_elf) $(esp)/EFI/zCore/zcore.elf; \
	else \
	  echo "objcopy not found; ESP kernel left unstripped (slower rboot load)"; \
	  cp $(kernel_elf) $(esp)/EFI/zCore/zcore.elf; \
	fi
	rm -f $(esp)/EFI/zCore/initramfs.img $(esp)/EFI/zCore/$(ARCH).img
	rm -f $(esp)/EFI/zCore/x86_64.img $(esp)/EFI/zCore/aarch64.img $(esp)/EFI/zCore/riscv64.img
# The initramfs only exists after `make rootfs`/`make image`. A build-only run
# (CI compiles the kernel without a rootfs) must still succeed: skip the copy
# with a notice instead of dying on `cp`. `make iso` passes INITRAMFS_IMG to
# the lean installer SFS so the ISO ESP does not carry Mesa/labwc.
	@if [ -f "$(INITRAMFS_IMG)" ]; then \
	  cp $(INITRAMFS_IMG) $(esp)/EFI/zCore/initramfs.img; \
	else \
	  echo "initramfs '$(INITRAMFS_IMG)' not present; skipping (build-only, no rootfs image)"; \
	fi
  ifeq ($(have_vfat),yes)
	$(build_esp_img)
  endif
else ifeq ($(ARCH), riscv64)
	$(OBJCOPY) $(kernel_elf) --strip-all -O binary $@
endif

.PHONY: image
image:
# for macOS only
	hdiutil create -fs fat32 -ov -volname EFI -format UDTO -srcfolder $(esp) $(build_path)/zcore.cdr
	qemu-img convert -f raw $(build_path)/zcore.cdr -O qcow2 $(build_path)/zcore.qcow2

################ Deprecated ################

VMDISK := $(build_path)/boot.vdi
VBOX_GOP ?= 1920x1080

# Live VirtualBox session (labwc), same initramfs as `make qemu`. The
# distribution ISO is `desktop=none` + installer SFS (no Mesa); booting that
# in VBox skips the compositor on purpose. Recopy the QEMU live image and
# stamp `desktop=$(DESKTOP)` so a previous `make iso` cannot leave the ESP
# on the installer cmdline.
.PHONY: vbox
vbox: build
	@test -f "$(INITRAMFS_IMG)" || (echo "falta $(INITRAMFS_IMG) — ejecuta make image"; exit 1)
	@mkdir -p $(esp)/EFI/zCore $(esp)/EFI/Boot
	@cp "$(INITRAMFS_IMG)" "$(esp)/EFI/zCore/initramfs.img"
	@$(sed) 's#cmdline=.*#cmdline=$(CMDLINE)#' $(esp)/EFI/Boot/rboot.conf
	@$(sed) 's#^resolution=.*#resolution=$(VBOX_GOP)#' $(esp)/EFI/Boot/rboot.conf
	@bash $(abspath ../scripts/vbox-eclipse.sh) --live "$(abspath $(esp))"

$(qemu_disk):
ifeq ($(ARCH), riscv64)
# FIXME: no longer need to create QCOW2 when use initrd for RISC-V
	@echo Generating riscv64 sfsimg
	@qemu-img convert -f raw riscv64.img -O qcow2 $@
	@qemu-img resize $@ +5M
else
	@qemu-img create -f qcow2 $@ $(DISK_SIZE)
endif
