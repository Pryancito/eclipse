#!/bin/sh
# Boot the kernel (Zircon test build) with `kvm.selftest` and check that
# the self-test guest ran.
#
# ARCH=x86_64 (default): once under TCG with AMD-V emulated (always
# possible), and once with this machine's own VT-x / AMD-V through KVM when
# /dev/kvm exists and the CPU passes the extension on (nested KVM).
# ARCH=riscv64: under TCG with the H extension, and once without H to check
# the kernel says so and stays up.
#
# Needs: `make zircon-init` and
#   make -C zCore MODE=release LINUX=0 ZBI=core-tests TEST=1 \
#        BOOT_DISK_READONLY=on ARCH=$ARCH build
set -u
cd "$(dirname "$0")/.."
arch=${ARCH:-x86_64}
log_dir=${LOG_DIR:-target/test-logs/kvm-selftest-$arch}
mkdir -p "$log_dir"
wrapper="$log_dir/qemu"
cat > "$wrapper" <<'WRAP'
#!/bin/sh
timeout ${KVM_SELFTEST_TIMEOUT:-90} qemu-system-$KVM_SELFTEST_ARCH "$@" $KVM_SELFTEST_QEMU </dev/null
exit 0
WRAP
chmod +x "$wrapper"
wrapper=$(realpath "$wrapper")

run() { # name, extra qemu args, expected line
    out="$log_dir/$1.log"
    KVM_SELFTEST_ARCH=$arch KVM_SELFTEST_QEMU="$2" make -C zCore MODE=release LINUX=0 \
        ZBI=core-tests TEST=1 BOOT_DISK_READONLY=on ARCH=$arch SMP=1 ACCEL=0 \
        "CMDLINE=LOG=info:kvm.selftest" QEMU="$wrapper" justrun > "$out" 2>&1
    grep -a '\[kvm\]' "$out" | sed 's/\x1b\[[0-9;]*m//g'
    if [ -n "${3:-}" ]; then
        grep -aq "$3" "$out"
    else
        # The architecture's own guest, then the guest on memory from VMOs.
        grep -aq "selftest: guest ran and .*: PASS" "$out" &&
            grep -aq "memory selftest: .*: PASS" "$out"
    fi
}

status=0
if [ "$arch" = riscv64 ]; then
    rv="rv64,v=true,vlen=128,vext_spec=v1.0"
    echo "== TCG, H extension"
    run tcg-h "-cpu $rv,h=true" || { echo "FAIL: H selftest"; status=1; }
    echo "== TCG, no H"
    run tcg-noh "-cpu $rv,h=false" "the harts lack the H extension" || { echo "FAIL: no-H report"; status=1; }
    exit $status
fi
echo "== TCG, AMD-V emulated"
run tcg-svm "-cpu Haswell,+smap,-check,+fsgsbase,+svm,+npt" || { echo "FAIL: TCG SVM selftest"; status=1; }

if [ -w /dev/kvm ] && grep -qwE 'vmx|svm' /proc/cpuinfo; then
    echo "== KVM, this CPU's $(grep -owE 'vmx|svm' /proc/cpuinfo | head -1) passed through"
    if run kvm-host "-accel kvm -cpu host"; then
        :
    elif [ "$(cat /sys/module/kvm_intel/parameters/enlightened_vmcs 2>/dev/null)" = Y ] &&
        grep -aq "selftest: guest ran and .*: PASS" "$log_dir/kvm-host.log" &&
        grep -aq "memory selftest: FAIL StaleAfterUnmap" "$log_dir/kvm-host.log"; then
        # This runner's KVM itself runs on Hyper-V with enlightened VMCS:
        # there the guest keeps reading a page the kernel took away, whatever
        # INVEPT / INVVPID it issues (probed on 8370C, 8573C, 6973P; a fresh
        # linear address reads it too, so it is a stale shadow EPT below us,
        # not our table or TLB). Runners without enlightened VMCS, AMD and
        # bare-metal VT-x pass, so only this exact result is let through.
        echo "::warning::nested KVM on Hyper-V (enlightened VMCS) keeps a stale EPT translation after unmap: host bug, not checked here"
    else
        echo "FAIL: nested KVM selftest"
        status=1
    fi
else
    echo "::warning::no writable /dev/kvm with vmx/svm here: nested hardware self-test skipped"
fi
exit $status
