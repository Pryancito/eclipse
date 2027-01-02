//! dmesglog as the image ships it: the wrapper `eclipse-init` runs and the
//! service file that starts it.
//!
//! It keeps the kernel log ring (what `dmesg` prints) in `/var/log/dmesg`,
//! the file Debian and Ubuntu have there: this boot's kernel messages, with
//! the previous boot's moved to `/var/log/dmesg.0` when the machine starts.
//! The ring lives in RAM and is gone at the next boot; the file is what is
//! left to read after a hang or a reboot. It lives apart from `linux/mod.rs`
//! because that file sits at its size ceiling (see `xtask/src/tamano.rs`).

use super::LinuxRootfs;
use std::fs;
use std::path::Path;

/// The wrapper. Every 5 s it appends to `/var/log/dmesg` what the ring has
/// gained since the last pass; nothing is written when nothing changed.
///
/// Two ways to find "what is new", because the ring (8 MiB) grows until it
/// is full and then drops its oldest lines:
///
/// * while it grows, the new part is the bytes past the count already
///   written: one `tail -c`, no parsing, the path every ordinary boot takes;
/// * once it is full (or `dmesg -c` emptied it) the count says nothing, so
///   the new part is what follows the last line the file already holds.
///   Every line carries its `[seconds.micros]` stamp, so that line is found
///   once; if it has already fallen out of the ring, everything is new.
///
/// `/run/eclipse-dmesglog.done` (a tmpfs, gone at the next boot) says this
/// boot already rotated the file and how many bytes are in it: a respawned
/// wrapper must carry on, not move this boot's log to `dmesg.0`.
///
/// eclipse-init does not signal services before reboot(2), so at most the
/// last 5 s of messages are missing from the file after a reboot.
pub(super) const DMESGLOG_SH: &str = "#!/bin/sh\n\
# eclipse-dmesglog: the kernel log ring (dmesg) -> /var/log/dmesg.\n\
# This boot's messages; the previous boot's are in /var/log/dmesg.0.\n\
OUT=/var/log/dmesg\n\
SNAP=/run/eclipse-dmesglog.snap\n\
DONE=/run/eclipse-dmesglog.done\n\
mkdir -p /var/log 2>/dev/null\n\
if [ -f \"$DONE\" ]; then\n\
\x20 done_bytes=$(cat \"$DONE\")\n\
else\n\
\x20 [ -s \"$OUT\" ] && mv -f \"$OUT\" \"$OUT.0\"\n\
\x20 : > \"$OUT\"\n\
\x20 done_bytes=0\n\
\x20 echo 0 > \"$DONE\"\n\
fi\n\
case \"$done_bytes\" in ''|*[!0-9]*) done_bytes=0 ;; esac\n\
chmod 0644 \"$OUT\" 2>/dev/null\n\
while :; do\n\
\x20 if dmesg > \"$SNAP\" 2>/dev/null; then\n\
\x20 \x20 now_bytes=$(wc -c < \"$SNAP\")\n\
\x20 \x20 if [ \"$now_bytes\" -gt \"$done_bytes\" ]; then\n\
\x20 \x20 \x20 tail -c +$((done_bytes + 1)) \"$SNAP\" >> \"$OUT\"\n\
\x20 \x20 elif [ \"$(tail -n 1 \"$SNAP\")\" != \"$(tail -n 1 \"$OUT\")\" ]; then\n\
\x20 \x20 \x20 # Full (or cleared) ring: append what follows the last line kept.\n\
\x20 \x20 \x20 # ENVIRON, not -v: awk would read the backslashes of a -v value.\n\
\x20 \x20 \x20 last=$(tail -n 1 \"$OUT\")\n\
\x20 \x20 \x20 L=\"$last\" awk 'NR==FNR{if($0==ENVIRON[\"L\"])n=FNR;next} FNR>n' \"$SNAP\" \"$SNAP\" >> \"$OUT\"\n\
\x20 \x20 fi\n\
\x20 \x20 done_bytes=$now_bytes\n\
\x20 \x20 echo \"$done_bytes\" > \"$DONE\"\n\
\x20 fi\n\
\x20 rm -f \"$SNAP\"\n\
\x20 sleep 5\n\
done\n";

impl LinuxRootfs {
    /// Writes `/usr/local/bin/eclipse-dmesglog` (0755: a 0644 wrapper is an
    /// `execve` EACCES that init respawns forever, as `eclipse-oopslog` once
    /// did) and `dmesglog.service`.
    pub(super) fn write_dmesglog(localbin: &Path, svc_dir: &Path) {
        let script = localbin.join("eclipse-dmesglog");
        fs::write(&script, DMESGLOG_SH).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fs::write(
            svc_dir.join("dmesglog.service"),
            b"# Keep the kernel log (dmesg) in /var/log/dmesg; the previous\n\
              # boot's is /var/log/dmesg.0. See /usr/local/bin/eclipse-dmesglog.\n\
              exec = /usr/local/bin/eclipse-dmesglog\n\
              type = respawn\n\
              log = /tmp/dmesglog.log\n",
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-dmesglog-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One machine for the shipped script: its `/var/log`, its `/run` and a
    /// `dmesg` that prints the file `ring`, with the loop cut to `passes`
    /// turns. Each turn runs `between` (a shell line) where the script
    /// would sleep, so a test can change the ring between passes.
    struct Machine {
        dir: PathBuf,
    }

    impl Machine {
        fn new(tag: &str) -> Self {
            let dir = scratch(tag);
            fs::create_dir_all(dir.join("log")).unwrap();
            fs::create_dir_all(dir.join("run")).unwrap();
            Machine { dir }
        }
        fn p(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }
        fn ring(&self, text: &str) {
            fs::write(self.p("ring"), text).unwrap();
        }
        fn out(&self) -> String {
            fs::read_to_string(self.p("log/dmesg")).unwrap()
        }
        /// Boot the wrapper once: `stages[i]` becomes the ring before pass
        /// `i + 1`; the first ring is whatever `ring()` set.
        fn run(&self, stages: &[&str]) {
            for (i, s) in stages.iter().enumerate() {
                fs::write(self.p(&format!("stage{i}")), s).unwrap();
            }
            let d = self.dir.display();
            let mut between = format!(
                " ITER=$((ITER+1)); [ $ITER -gt {} ] && break; cp {d}/stage$((ITER-1)) {d}/ring",
                stages.len()
            );
            if stages.is_empty() {
                between = " break".into();
            }
            let driver = DMESGLOG_SH
                .replace("/var/log", &format!("{d}/log"))
                .replace("/run/", &format!("{d}/run/"))
                .replace("mkdir -p", "ITER=0; mkdir -p")
                .replace("dmesg >", &format!("cat {d}/ring >"))
                .replace(" sleep 5", &between);
            assert!(
                driver.contains("break"),
                "the sleep moved; the driver would loop forever"
            );
            assert!(
                !driver.contains(" dmesg "),
                "the real dmesg would run: {driver}"
            );
            fs::write(self.p("driver.sh"), driver).unwrap();
            let st = Command::new("sh")
                .arg(self.p("driver.sh"))
                .status()
                .unwrap();
            assert!(st.success(), "the wrapper failed");
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_wrapper_and_its_service_ship_runnable() {
        let dir = scratch("install");
        let (bin, svc) = (dir.join("bin"), dir.join("svc"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&svc).unwrap();
        LinuxRootfs::write_dmesglog(&bin, &svc);
        let script = bin.join("eclipse-dmesglog");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o755,
                "execve of a {mode:04o} wrapper fails with EACCES"
            );
        }
        assert!(Command::new("sh")
            .arg("-n")
            .arg(&script)
            .status()
            .unwrap()
            .success());
        let unit = fs::read_to_string(svc.join("dmesglog.service")).unwrap();
        assert!(
            unit.contains("exec = /usr/local/bin/eclipse-dmesglog"),
            "{unit}"
        );
        assert!(unit.contains("type = respawn"), "{unit}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A growing ring: every line lands in the file exactly once, in order.
    #[test]
    fn a_growing_ring_is_copied_once_in_order() {
        let m = Machine::new("grow");
        m.ring("[    0.000001] a\n");
        m.run(&[
            "[    0.000001] a\n[    0.500000] b\n",
            "[    0.000001] a\n[    0.500000] b\n",
            "[    0.000001] a\n[    0.500000] b\n[    1.000000] c\n",
        ]);
        assert_eq!(
            m.out(),
            "[    0.000001] a\n[    0.500000] b\n[    1.000000] c\n"
        );
    }

    /// A new boot moves the last boot's file to dmesg.0; a respawn in the
    /// same boot keeps appending and does not rotate.
    #[test]
    fn a_boot_rotates_and_a_respawn_does_not() {
        let m = Machine::new("rotate");
        m.ring("[    0.000001] old boot\n");
        m.run(&[]);
        // Reboot: /run is a tmpfs, so it comes back empty.
        fs::remove_dir_all(m.p("run")).unwrap();
        fs::create_dir_all(m.p("run")).unwrap();
        m.ring("[    0.000002] new boot\n");
        m.run(&[]);
        // init respawns the wrapper: same boot, one more line.
        m.ring("[    0.000002] new boot\n[    3.000000] later\n");
        m.run(&[]);
        assert_eq!(
            fs::read_to_string(m.p("log/dmesg.0")).unwrap(),
            "[    0.000001] old boot\n"
        );
        assert_eq!(m.out(), "[    0.000002] new boot\n[    3.000000] later\n");
    }

    /// A full ring keeps its size while its oldest lines go: what is new is
    /// what follows the last line kept, not a byte count.
    #[test]
    fn a_full_ring_appends_only_the_lines_after_the_last_kept() {
        let m = Machine::new("wrap");
        m.ring("[    1.000000] a\n[    2.000000] b\n");
        m.run(&[
            // Same size, one line dropped at the front, one added.
            "[    2.000000] b\n[    3.000000] c\n",
            // Everything kept already fell out of the ring.
            "[    8.000000] x\n[    9.000000] y\n",
        ]);
        assert_eq!(
            m.out(),
            "[    1.000000] a\n[    2.000000] b\n[    3.000000] c\n[    8.000000] x\n[    9.000000] y\n"
        );
    }
}
