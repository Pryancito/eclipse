# rayboot (vendored)

Source: https://github.com/Luchangcheng2333/rayboot, commit b19c6c3
(release 2.0.0), licence MIT/Apache-2.0 (see `Cargo.toml`).

Changes for Eclipse OS:

- aarch64 (`src/arch/aarch64/entry.rs`, `src/bin/aarch64_uefi.rs`): when the
  firmware starts the loader at EL2, it installs a small hyp stub
  (`install_el2_stub`) before dropping to EL1 and sets `BootInfo::el2_stub` to
  `EL2_STUB_MAGIC`. The kernel then takes EL2 for KVM
  (`kernel-hal/src/bare/arch/aarch64/virt.rs`). The stub forwards every other
  `hvc` (PSCI) to EL3 with `smc`.
- aarch64: FP/SIMD is no longer trapped at EL2 (CPTR_EL2/CPACR_EL1), so the
  loader no longer hangs when the firmware runs at EL2.
- `SECURE_BOOT = "OFF"` in `.cargo/config.toml`: the kernel is not signed.
- `rust-toolchain` pins `nightly-2022-06-01` (the `uefi` 0.15 crate does not
  build on newer nightlies). `cargo image --arch aarch64` builds the loader
  from here and falls back to the prebuilt 2.0.0 loader (with no EL2) if the
  build fails.
- `Cargo.lock` is kept in the repo, resolved for rustc 1.63 (the pinned
  nightly): without it cargo picked `serde_json`/`quote` releases that need
  rustc 1.71+, the loader failed to build and the image fell back to the
  prebuilt one with no EL2. To refresh it, add `rust-version = "1.63"` to
  `Cargo.toml` for the moment and run
  `CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback cargo +nightly generate-lockfile`.
