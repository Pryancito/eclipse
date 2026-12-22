//! What `/sys` says about the machine's CPUs, its disks' names and a card
//! it does not have.

use super::*;

/// `/sys/devices/system/node/node0/cpulist`, which is a range: a machine
/// with one CPU says `0`, not `0-0`, and the last CPU named is the last
/// one there is.
#[test]
fn the_nodes_cpu_list_is_a_range_that_ends_at_the_last_cpu() {
    assert_eq!(cpulist_text(1), "0\n");
    assert_eq!(cpulist_text(2), "0-1\n");
    assert_eq!(cpulist_text(8), "0-7\n");
    assert_eq!(cpulist_text(64), "0-63\n");
}

/// `/sys/devices/system/node/node0/cpumap`, which is the same set as a
/// mask: groups of 32 bits, eight hex digits each, HIGHEST group first,
/// commas between. CPU 0 is the lowest bit of the LAST group, which is
/// where every reader counts from.
#[test]
fn the_nodes_cpu_map_is_groups_of_thirty_two_bits_highest_first() {
    assert_eq!(cpumap_text(1), "00000001\n");
    assert_eq!(cpumap_text(4), "0000000f\n");
    assert_eq!(cpumap_text(32), "ffffffff\n");
    assert_eq!(cpumap_text(33), "00000001,ffffffff\n");
    assert_eq!(cpumap_text(64), "ffffffff,ffffffff\n");
    assert_eq!(cpumap_text(65), "00000001,ffffffff,ffffffff\n");

    // Whatever the count, the same things hold: it ends in a newline, every
    // group is eight hex digits, and exactly `cpu_count` bits are set.
    for count in [1usize, 3, 31, 32, 40, 96] {
        let text = cpumap_text(count);
        let line = text.strip_suffix('\n').expect("ends in a newline");
        let groups: Vec<&str> = line.split(',').collect();
        assert_eq!(groups.len(), count.div_ceil(32), "{}", count);
        let mut bits = 0u32;
        for group in &groups {
            assert_eq!(group.len(), 8, "{}: {}", count, group);
            bits += u32::from_str_radix(group, 16).unwrap().count_ones();
        }
        assert_eq!(bits as usize, count, "{}", count);
        let last = u32::from_str_radix(groups.last().unwrap(), 16).unwrap();
        assert_eq!(last & 1, 1, "CPU 0 is the lowest bit of the last group");
    }
}

/// A card the machine has not is not card zero: an index of its own is
/// what every `/sys/class/net/<name>` inode number is built from, and
/// handing out zero gives two cards one inode.
#[test]
fn a_card_that_is_not_there_does_not_borrow_the_first_ones_index() {
    let names = list_net_ifnames();
    for (i, name) in names.iter().enumerate() {
        assert_eq!(net_iface_index(name), i, "{}", name);
    }
    assert_eq!(net_iface_index("no-such-card"), 0);
}

/// Two disks of the same family get the letters Linux gives them, in the
/// order they were plugged in: the name of each is worked out from the
/// ones BEFORE it, so neither the first one counting itself nor a later
/// one counting nothing gives the right answer. Two disks called `sda`
/// would be one disk to everything that resolves a name.
#[test]
fn each_disk_gets_the_letter_its_place_in_the_list_gives_it() {
    let _drm_table = crate::fs::devfs::drm::test_globals::lock();
    let bus = test_bus::with(test_bus::a_real_machine());
    let _disks = test_bus::disks(&bus, &["ahci0", "ahci1", "nvme0", "virtio-blk"], 2048);

    assert_eq!(
        list_block_devices(),
        ["sda", "sdb", "nvme0n1", "vda"],
        "each family counts its own"
    );
    assert_eq!(block_index_by_name("sda"), Some(0));
    assert_eq!(block_index_by_name("sdb"), Some(1));
    assert_eq!(block_index_by_name("nvme0n1"), Some(2));
    assert_eq!(block_index_by_name("no-such-disk"), None);
}
