# eclipsefs-fuzz

Coverage-guided fuzzing (cargo-fuzz / libFuzzer) of the EclipseFS driver
against disks a forger prepared. The kernel mounts any disk it is given with
`vendor/eclipsefs-rs`, so a panic, an endless loop or a runaway allocation
here is a machine taken down by a USB stick.

`mount_image`: an honest 1 MiB image (directories, a file of many extents,
symlink, hard link, xattr, fifo, an fsync log left to replay), patched where
the input says, optionally with every superblock and tree-node CRC resealed,
then mounted read-only (walk, read, xattrs, check, scrub) and read-write
(create, write, truncate, rename, unlink, sync, check).

```sh
cd tools/eclipsefs-fuzz
cargo +nightly fuzz build --fuzz-dir . -O mount_image
mkdir -p corpus/mount_image artifacts && printf '\x03' > corpus/mount_image/seed
./target/x86_64-unknown-linux-gnu/release/mount_image -detect_leaks=0 \
    -rss_limit_mb=2048 -timeout=20 -max_len=512 -jobs=4 -workers=4 \
    -artifact_prefix=artifacts/ corpus/mount_image
```

`-detect_leaks=0`: the seed keeps one filesystem unmounted on purpose (so
its fsync log stays to be replayed), which LeakSanitizer reports. A crash
found here gets a test in `vendor/eclipsefs-rs/tests/` built from the
behaviour (the image that broke it), which must fail without the fix.
