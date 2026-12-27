//! `/usr/bin/cuda-probe`: CUDA through NVIDIA's own libcuda (see
//! tools/cuda-probe). A glibc program like libcuda itself, so it is built
//! with the build machine's C compiler, not musl, and goes in with NVIDIA's
//! userspace, whose glibc it runs on. Own file for the size ceiling of
//! `nvidia_userspace.rs`.
//!
//! Also installs `/usr/bin/cuda-status` (shell): hatch + nodes + libcuda +
//! Ollama CUDA runners, and `/usr/bin/install-ollama-cuda` to fetch the
//! official tarball that actually contains `lib/ollama/cuda_v*`.

use crate::PROJECT_DIR;
use std::{fs, path::Path, process::Command};

/// Where the glibc probe goes in the root.
pub(super) const PATH: &str = "usr/bin/cuda-probe";

/// Hatch / device / libcuda / ollama checklist (shell).
pub(super) const STATUS_PATH: &str = "usr/bin/cuda-status";

/// Official Ollama tarball installer (CUDA runners).
pub(super) const INSTALL_OLLAMA_PATH: &str = "usr/bin/install-ollama-cuda";

/// Wrapper that prefers `cuda_v*` when `cuda-status` is green.
pub(super) const ECLIPSE_OLLAMA_PATH: &str = "usr/bin/eclipse-ollama";

/// Checks that every processor of each GPU computes right; `eclipse-ollama`
/// runs it before `ollama serve`.
pub(super) const SM_PATH: &str = "usr/bin/cuda-sm";

/// Checks that managed memory goes to video memory and comes back whole.
pub(super) const MANAGED_PATH: &str = "usr/bin/cuda-managed";

/// Builds the probe and puts it in `rootfs`. Best-effort, like the rest of
/// NVIDIA's userspace: a build machine that cannot make an x86_64 glibc
/// program leaves the image without it.
pub(super) fn install(rootfs: &Path) {
    install_shell(rootfs, "cuda-status.sh", STATUS_PATH);
    install_shell(rootfs, "install-ollama-cuda.sh", INSTALL_OLLAMA_PATH);
    install_shell(rootfs, "eclipse-ollama.sh", ECLIPSE_OLLAMA_PATH);
    if !cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        eprintln!(
            "warning: cuda-probe needs an x86_64 glibc build machine; no CUDA probe in the image"
        );
        return;
    }
    install_program(rootfs, "cuda-probe", PATH);
    install_program(rootfs, "cuda-sm", SM_PATH);
    install_program(rootfs, "cuda-managed", MANAGED_PATH);
}

/// Builds `tools/cuda-probe/<name>.c` and puts it in `rootfs` at `dest`.
fn install_program(rootfs: &Path, name: &str, dest: &str) {
    let dir = PROJECT_DIR.join("tools").join("cuda-probe");
    let executable = dir.join(name);
    let built = Command::new("cc")
        .args(["-O2", "-s", "-o"])
        .arg(&executable)
        .arg(dir.join(format!("{name}.c")))
        .arg("-ldl")
        .status()
        .is_ok_and(|status| status.success());
    if !built {
        eprintln!("warning: {name} not built (cc); not in the image");
        return;
    }
    let dst = rootfs.join(dest);
    let _ = fs::remove_file(&dst);
    if let Err(e) = fs::copy(&executable, &dst) {
        eprintln!("warning: {name}: {}: {e}", dst.display());
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
    }
}

fn install_shell(rootfs: &Path, src_name: &str, dest: &str) {
    let src = PROJECT_DIR.join("tools").join("cuda-probe").join(src_name);
    let dst = rootfs.join(dest);
    let _ = fs::remove_file(&dst);
    if let Err(e) = fs::copy(&src, &dst) {
        eprintln!("warning: {dest}: {}: {e}", dst.display());
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// `eclipse-ollama serve` with an ollama that says which GPUs it got and
    /// a cuda-sm whose answers are, in turn, the lines of `checks`: a status
    /// and the GPUs. What ollama got, and how many times cuda-sm was asked.
    fn serve(dir: &Path, checks: &str) -> (String, usize) {
        let script = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\n{text}")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let ollama = script("bin/ollama", "echo \"${CUDA_VISIBLE_DEVICES-all}\"\n");
        fs::create_dir_all(dir.join("lib/ollama/cuda_v12")).unwrap();
        fs::write(dir.join("lib/ollama/cuda_v12/libggml-cuda.so"), "").unwrap();
        fs::write(dir.join("checks"), checks).unwrap();
        let _ = fs::remove_file(dir.join("asked"));
        let sm = script(
            "cuda-sm",
            &format!(
                "cd '{}'\necho >>asked\nset -- $(sed -n \"$(wc -l <asked)p\" checks)\n\
                 printf %s \"${{2-}}\"\nexit \"$1\"\n",
                dir.display()
            ),
        );
        // The wrapper takes /usr/local/bin/ollama first; the one here is meant.
        let source = PROJECT_DIR.join("tools/cuda-probe/eclipse-ollama.sh");
        let text = fs::read_to_string(source).unwrap();
        let wrapper = dir.join("eclipse-ollama");
        fs::write(
            &wrapper,
            text.replace("/usr/local/bin/ollama", ollama.to_str().unwrap()),
        )
        .unwrap();
        let out = Command::new("sh")
            .arg(&wrapper)
            .arg("serve")
            .env_remove("CUDA_VISIBLE_DEVICES")
            .env_remove("OLLAMA_LLM_LIBRARY")
            .env_remove("ECLIPSE_GPU_CHECK")
            .env("CUDA_SM", sm)
            .env("ECLIPSE_GPUS", dir.join("state/gpus"))
            .env("ECLIPSE_GPU_CHECK_WAIT", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let asked = fs::read_to_string(dir.join("asked")).map_or(0, |s| s.lines().count());
        let got = String::from_utf8(out.stdout).unwrap();
        (got.trim().to_string(), asked)
    }

    #[test]
    fn ollama_is_kept_off_a_gpu_that_computes_wrong() {
        let dir = std::env::temp_dir().join(format!("eclipse-ollama-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let got = |s: &str, n| (s.to_string(), n);
        assert_eq!(serve(&dir, "0 A,B\n"), got("all", 1));
        // Never told: all of them, there being nothing known against any.
        assert_eq!(serve(&dir, "4\n4\n4\n4\n"), got("all", 4));
        // Not ready at first, as may be at boot.
        assert_eq!(serve(&dir, "4\n2 A,B\n1 A\n"), got("A", 3));
        // The one known to be bad stays out when nothing can be told.
        assert_eq!(serve(&dir, "2 A,B\n4\n4\n2 A,B\n"), got("A", 4));
        assert_eq!(serve(&dir, "1\n"), got("-1", 1));
        // Every one right again: what was known is forgotten.
        assert_eq!(serve(&dir, "0 A,B\n"), got("all", 1));
        assert_eq!(serve(&dir, "4\n4\n4\n4\n"), got("all", 4));
        assert_eq!(serve(&dir, "3 A\n3 A\n3 A\n3 A\n"), got("A", 4));
        let _ = fs::remove_dir_all(&dir);
    }
}
