use super::*;

#[test]
fn the_first_executable_vdso_mapping_is_the_one_that_counts() {
    let root_job = Job::root();
    let proc = Process::create(&root_job, "vdso").unwrap();
    assert!(
        proc.syscall_may_come_from(0x1234),
        "no vDSO yet: anything goes"
    );
    proc.set_vdso_code(0x1000, 0x3000);
    proc.set_vdso_code(0x9000, 0x1000);
    assert!(proc.syscall_may_come_from(0x1000));
    assert!(proc.syscall_may_come_from(0x3ffe));
    // The saved pc sits just past the `syscall`, which may be the last
    // instruction of the mapping.
    assert!(proc.syscall_may_come_from(0x4000));
    assert!(!proc.syscall_may_come_from(0x4001));
    assert!(!proc.syscall_may_come_from(0xfff));
    assert!(!proc.syscall_may_come_from(0x9800));
}

/// userboot maps the vDSO into a child VMAR of the process it launches,
/// from its own process: the record has to land on the owner's tree.
#[test]
fn a_vdso_mapped_into_a_child_vmar_counts_for_the_owning_process() {
    let root_job = Job::root();
    let proc = Process::create(&root_job, "vdso").unwrap();
    let child = proc
        .vmar()
        .allocate(None, 0x10000, crate::vm::VmarFlags::CAN_MAP_RXW, 0x1000)
        .unwrap();
    child.set_vdso_code(child.addr(), 0x2000);
    assert!(proc.syscall_may_come_from(child.addr() + 0x1000));
    assert!(!proc.syscall_may_come_from(child.addr() + 0x3000));
}

#[test]
fn vdso_vmos_are_remembered_by_koid_without_duplicates() {
    assert!(!is_vdso_vmo(0));
    register_vdso_vmo(0x7_7777_0001);
    register_vdso_vmo(0x7_7777_0001);
    register_vdso_vmo(0x7_7777_0002);
    assert!(is_vdso_vmo(0x7_7777_0001));
    assert!(is_vdso_vmo(0x7_7777_0002));
    assert!(!is_vdso_vmo(0x7_7777_0003));
    assert!(!is_vdso_vmo(0));
}
