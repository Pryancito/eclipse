//! The order the root auto-detection probes disks in (`determine_real_root`).

use super::auto_root_order;
use alloc::string::String;

#[test]
fn un_pendrive_se_prueba_despues_de_los_discos_fijos() {
    // The stick was named first, yet the SATA root is probed first.
    let names = ["sda", "sda1", "sda2", "sdb", "sdb1", "sdb2"];
    let removable = [
        String::from("sda"),
        String::from("sda1"),
        String::from("sda2"),
    ];
    assert_eq!(auto_root_order(&names, &removable), [4, 5, 1, 2]);
}

#[test]
fn sin_pendrive_el_orden_es_el_de_siempre() {
    assert_eq!(auto_root_order(&["sda", "sda1", "sda2"], &[]), [1, 2]);
    // No partitions anywhere: the whole disks are probed.
    assert_eq!(auto_root_order(&["vda", "vdb"], &[]), [0, 1]);
}

#[test]
fn un_pendrive_solo_sigue_siendo_candidato() {
    // A root installed on a USB disk, with no fixed disk: still found.
    let removable = [String::from("sda"), String::from("sda2")];
    assert_eq!(auto_root_order(&["sda", "sda2"], &removable), [1]);
}
