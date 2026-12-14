use super::*;
use alloc::string::String;
use alloc::sync::Arc;

/// `F_SETFL(O_DIRECT)` on a pipe is packet mode, and taking the bit away
/// turns it off: the pipe is shared, so the other end sees it too.
#[test]
fn o_direct_on_a_pipe_turns_packet_mode_on_and_off() {
    let (r, w) = Pipe::create_pair();
    let like: Arc<dyn FileLike> =
        File::new(Arc::new(r), OpenFlags::RDONLY, String::from("pipe:[1]"));
    setfl_pipe_direct(&like, OpenFlags::RDONLY | OpenFlags::DIRECT);
    assert!(w.is_packet());
    setfl_pipe_direct(&like, OpenFlags::RDONLY | OpenFlags::NON_BLOCK);
    assert!(!w.is_packet());
}
