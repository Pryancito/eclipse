#!/bin/sh
# Boot the x86_64 kernel (Zircon test build) with `kvm.selftest` and check
# that the self-test guest ran: once under TCG with AMD-V emulated (always
# possible), and once with this machine's own VT-x / AMD-V through KVM when
# /dev/kvm exists and the CPU passes the extension on (nested KVM).
#
# Needs: `make zircon-init` and
#   make -C zCore MODE=release LINUX=0 ZBI=core-tests TEST=1 \
#        BOOT_DISK_READONLY=on ARCH=x86_64 build
set -u
cd "$(dirname "$0")/.."
log_dir=${LOG_DIR:-target/test-logs/kvm-selftest}
mkdir -p "$log_dir"
wrapper="$log_dir/qemu"
cat > "$wrapper" <<'WRAP'
#!/bin/sh
timeout ${KVM_SELFTEST_TIMEOUT:-90} qemu-system-x86_64 "$@" $KVM_SELFTEST_QEMU </dev/null
exit 0
WRAP
chmod +x "$wrapper"
wrapper=$(realpath "$wrapper")

run() { # name, extra qemu args
    out="$log_dir/$1.log"
    KVM_SELFTEST_QEMU="$2" make -C zCore MODE=release LINUX=0 ZBI=core-tests TEST=1 \
        BOOT_DISK_READONLY=on ARCH=x86_64 ACCEL=0 "CMDLINE=LOG=info:kvm.selftest" \
        QEMU="$wrapper" justrun > "$out" 2>&1
    grep -a '\[kvm\]' "$out" | sed 's/\x1b\[[0-9;]*m//g'
    grep -aq 'selftest: guest ran and halted: PASS' "$out"
}

status=0
echo "== TCG, AMD-V emulated"
run tcg-svm "-cpu Haswell,+smap,-check,+fsgsbase,+svm,+npt" || { echo "FAIL: TCG SVM selftest"; status=1; }

if [ -w /dev/kvm ] && grep -qwE 'vmx|svm' /proc/cpuinfo; then
    echo "== KVM, this CPU's $(grep -owE 'vmx|svm' /proc/cpuinfo | head -1) passed through"
    run kvm-host "-accel kvm -cpu host" || { echo "FAIL: nested KVM selftest"; status=1; }
else
    echo "::warning::no writable /dev/kvm with vmx/svm here: nested hardware self-test skipped"
fi
exit $status
