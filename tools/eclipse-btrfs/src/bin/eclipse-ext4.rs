//! `eclipse-ext4 [-f] [-r] DEVICE DIR`: serve the ext4 volume on `DEVICE`
//! at `DIR` (see [`btrfsserve::serve`]).

fn main() {
    btrfsserve::serve::main::<ext4::Ext4>("eclipse-ext4")
}
