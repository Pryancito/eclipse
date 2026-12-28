//! A machine laid out in a temporary directory: `/sys/block` with the
//! attributes the kernel writes and a `/proc/mounts` with its rows.

use super::*;

/// A fresh `/sys/block` and `/proc/mounts` of this test's own.
fn maquina(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunarburner-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sys/block")).unwrap();
    dir
}

/// A disk in `/sys/block`, with the two attributes the list reads.
fn disco(dir: &Path, name: &str, removable: &str, size: &str) {
    let at = dir.join("sys/block").join(name);
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(at.join("removable"), format!("{removable}\n")).unwrap();
    std::fs::write(at.join("size"), format!("{size}\n")).unwrap();
}

fn montajes(dir: &Path, text: &str) -> PathBuf {
    let at = dir.join("mounts");
    std::fs::write(&at, text).unwrap();
    at
}

fn sticks_de(dir: &Path, mounts: &Path) -> Vec<Stick> {
    sticks_in(&dir.join("sys/block"), mounts)
}

#[test]
fn solo_sale_el_disco_que_el_nucleo_llama_extraible() {
    let dir = maquina("extraible");
    disco(&dir, "nvme0n1", "0", "1000215216");
    disco(&dir, "sda", "0", "234441648");
    disco(&dir, "sdb", "1", "30720000");
    let mounts = montajes(&dir, "");

    let sticks = sticks_de(&dir, &mounts);
    assert_eq!(sticks.len(), 1, "{sticks:?}");
    assert_eq!(sticks[0].name, "sdb");
    assert_eq!(sticks[0].dev, Path::new("/dev/sdb"));
    assert_eq!(sticks[0].sectors, 30_720_000);
    assert_eq!(sticks[0].bytes(), 30_720_000 * 512);
    assert!(sticks[0].mounted.is_empty());
}

#[test]
fn un_lector_de_tarjetas_vacio_no_se_lista() {
    // `removable` dice 1 y no hay tarjeta dentro: cero sectores, nada que
    // grabar. Si saliera, el grabador abriria un disco de tamano cero.
    let dir = maquina("vacio");
    disco(&dir, "sdb", "1", "0");
    disco(&dir, "sdc", "1", "15138816");
    let mounts = montajes(&dir, "");

    let nombres: Vec<_> = sticks_de(&dir, &mounts)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(nombres, vec!["sdc".to_string()]);
}

#[test]
fn un_removable_que_no_se_puede_leer_no_cuenta_como_extraible() {
    let dir = maquina("sin-attr");
    let at = dir.join("sys/block/sdb");
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(at.join("size"), "15138816\n").unwrap();
    let mounts = montajes(&dir, "");

    assert!(sticks_de(&dir, &mounts).is_empty());
}

#[test]
fn las_particiones_montadas_se_cuelgan_de_su_disco() {
    let dir = maquina("montado");
    disco(&dir, "sdb", "1", "15138816");
    disco(&dir, "sdc", "1", "30720000");
    let mounts = montajes(
        &dir,
        "/dev/sdb1 /media/usb vfat rw,relatime 0 0\n\
         /dev/sdb2 /media/datos ext4 rw 0 0\n\
         proc /proc proc rw 0 0\n\
         /dev/nvme0n1p2 / ext4 rw 0 0\n",
    );

    let sticks = sticks_de(&dir, &mounts);
    assert_eq!(sticks.len(), 2);
    assert_eq!(sticks[0].name, "sdb");
    assert_eq!(
        sticks[0].mounted,
        vec!["/media/usb".to_string(), "/media/datos".to_string()]
    );
    assert_eq!(sticks[1].name, "sdc");
    assert!(sticks[1].mounted.is_empty());
}

#[test]
fn un_proc_mounts_que_falta_no_se_lleva_la_lista() {
    let dir = maquina("sin-mounts");
    disco(&dir, "sdb", "1", "15138816");

    let sticks = sticks_de(&dir, &dir.join("no-existe"));
    assert_eq!(sticks.len(), 1);
    assert!(sticks[0].mounted.is_empty());
}

#[test]
fn sin_sys_block_la_lista_esta_vacia_y_no_revienta() {
    let dir = maquina("sin-sys");
    let mounts = montajes(&dir, "");
    assert!(sticks_in(&dir.join("no-existe"), &mounts).is_empty());
}

#[test]
fn la_lista_sale_ordenada_por_nombre() {
    let dir = maquina("orden");
    for name in ["sdd", "sdb", "sdc"] {
        disco(&dir, name, "1", "15138816");
    }
    let mounts = montajes(&dir, "");

    let nombres: Vec<_> = sticks_de(&dir, &mounts)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(
        nombres,
        vec!["sdb".to_string(), "sdc".to_string(), "sdd".to_string()]
    );
}

#[test]
fn una_particion_se_reconoce_por_el_disco_y_no_por_su_nombre() {
    assert!(part_of("sdb", "sdb"));
    assert!(part_of("sdb1", "sdb"));
    assert!(part_of("sdb15", "sdb"));
    assert!(!part_of("sdb1", "sdc"));
    assert!(!part_of("sdba", "sdb"));
    assert!(!part_of("sdb", "sdb1"));
    // Un disco cuyo nombre acaba en digito mete una `p` antes del numero, y
    // sin ella no es particion suya: `nvme0n11` seria OTRO disco.
    assert!(part_of("nvme0n1", "nvme0n1"));
    assert!(part_of("nvme0n1p3", "nvme0n1"));
    assert!(!part_of("nvme0n11", "nvme0n1"));
    assert!(part_of("mmcblk0p1", "mmcblk0"));
    assert!(!part_of("mmcblk01", "mmcblk0"));
    // Y uno que acaba en letra NO la mete: `sdbp1` no cuelga de `sdb`.
    assert!(!part_of("sdbp1", "sdb"));
}

#[test]
fn el_montaje_de_un_disco_no_se_cuela_en_el_de_al_lado() {
    // `sdb` y `sdb1` existiendo los dos como disco es imposible, pero
    // `sdb` y `sdc` con particiones montadas a la vez no lo es.
    let dir = maquina("vecinos");
    disco(&dir, "sdb", "1", "15138816");
    disco(&dir, "sdc", "1", "15138816");
    let mounts = montajes(
        &dir,
        "/dev/sdc1 /media/dos vfat rw 0 0\n/dev/sdb1 /media/uno vfat rw 0 0\n",
    );

    let sticks = sticks_de(&dir, &mounts);
    assert_eq!(sticks[0].mounted, vec!["/media/uno".to_string()]);
    assert_eq!(sticks[1].mounted, vec!["/media/dos".to_string()]);
}

#[test]
fn un_punto_de_montaje_con_espacio_se_desescapa() {
    let dir = maquina("espacio");
    disco(&dir, "sdb", "1", "15138816");
    let mounts = montajes(&dir, "/dev/sdb1 /media/Mi\\040pendrive vfat rw 0 0\n");

    let sticks = sticks_de(&dir, &mounts);
    assert_eq!(sticks[0].mounted, vec!["/media/Mi pendrive".to_string()]);
}

#[test]
fn una_barra_suelta_en_el_punto_de_montaje_se_queda_como_esta() {
    assert_eq!(unescape_mount("/media/a\\b"), "/media/a\\b");
    assert_eq!(unescape_mount("/media/a\\04"), "/media/a\\04");
    assert_eq!(unescape_mount("/media/a\\011b"), "/media/a\tb");
    assert_eq!(unescape_mount("/media/a\\134b"), "/media/a\\b");
}

#[test]
fn cabe_lo_que_no_pasa_del_tamano_del_pendrive() {
    let stick = Stick {
        name: "sdb".into(),
        dev: "/dev/sdb".into(),
        sectors: 2048,
        mounted: Vec::new(),
        ..Stick::default()
    };
    assert_eq!(stick.bytes(), 1024 * 1024);
    assert!(stick.fits(1024 * 1024));
    assert!(stick.fits(0));
    assert!(!stick.fits(1024 * 1024 + 1));
}

#[test]
fn un_tamano_absurdo_no_desborda() {
    let stick = Stick {
        name: "sdb".into(),
        dev: "/dev/sdb".into(),
        sectors: u64::MAX,
        mounted: Vec::new(),
        ..Stick::default()
    };
    assert_eq!(stick.bytes(), u64::MAX);
}

#[test]
fn el_tamano_se_dice_en_potencias_de_1024() {
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(512), "512 B");
    assert_eq!(human_size(1024), "1.0 KiB");
    assert_eq!(human_size(1536), "1.5 KiB");
    assert_eq!(human_size(1024 * 1024), "1.0 MiB");
    // El pendrive de "16 GB" de la caja.
    assert_eq!(human_size(15_032_385_536), "14 GiB");
    assert_eq!(human_size(2 * 1024_u64.pow(4)), "2.0 TiB");
    // Mas alla de TiB no hay unidad: se sigue contando en TiB.
    assert_eq!(human_size(4096 * 1024_u64.pow(4)), "4096 TiB");
}

#[test]
fn el_nombre_del_pendrive_sale_del_sysfs_y_falta_sin_romper_nada() {
    let dir = maquina("nombre");
    disco(&dir, "sdb", "1", "15138816");
    disco(&dir, "sdc", "1", "15138816");
    let at = dir.join("sys/block/sdb/device");
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(at.join("vendor"), "SanDisk\n").unwrap();
    std::fs::write(at.join("model"), "Ultra\n").unwrap();
    let mounts = montajes(&dir, "");

    let sticks = sticks_de(&dir, &mounts);
    assert_eq!(
        (sticks[0].maker.as_str(), sticks[0].model.as_str()),
        ("SanDisk", "Ultra")
    );
    assert_eq!(sticks[0].label(), "SanDisk Ultra");
    // Un disco sin `device/` sigue saliendo en la lista: lo que falta es el
    // nombre, no el pendrive.
    assert_eq!(sticks[1].label(), "");
    assert_eq!(sticks[1].name, "sdc");
}

#[test]
fn con_media_respuesta_el_nombre_es_esa_mitad() {
    let medio = |maker: &str, model: &str| Stick {
        maker: maker.into(),
        model: model.into(),
        ..Stick::default()
    };
    // Un NVMe no dice marca; un pendrive raro no dice modelo.
    assert_eq!(medio("", "Samsung SSD 980").label(), "Samsung SSD 980");
    assert_eq!(medio("Kingston", "").label(), "Kingston");
    assert_eq!(medio("", "").label(), "");
    assert_eq!(
        medio("Kingston", "DataTraveler").label(),
        "Kingston DataTraveler"
    );
}
