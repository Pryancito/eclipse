//! The `ext` of a process or a thread as the type it was made with.
//!
//! `Box<dyn Any>::downcast_ref` asks the object its type, which is a call
//! through the vtable, and a system call asked some fifteen times. The type
//! never changes: it is written down when the object is made, next to the two
//! words of the fat pointer, and read back here.

use super::*;
use alloc::boxed::Box;
use core::any::{Any, TypeId};

type Ext = Box<dyn Any + Send + Sync>;

/// `ext` as a `T`, when it was made with one and neither of its two words
/// (`now`) has moved since (`born`). `None` says only that it has to be asked
/// the long way: that is where a wrong type and a wild write are told apart.
#[inline(always)]
fn ext_as<T: Any>(
    ext: &Ext,
    made_with: TypeId,
    now: (usize, usize),
    born: (usize, usize),
) -> Option<&T> {
    if made_with != TypeId::of::<T>() || now != born {
        return None;
    }
    // SAFETY: `made_with` is the type of the value this very fat pointer was
    // built from, and both its words still read as they did then, so the data
    // word points at that `T`, which lives as long as the box does.
    Some(unsafe { &*(&**ext as *const (dyn Any + Send + Sync) as *const T) })
}

impl Process {
    /// The `ext` as a `T`, checked for both of its words: see the module.
    #[inline(always)]
    pub fn ext_as<T: Any>(&self) -> Option<&T> {
        ext_as(self.ext(), self.ext_type, self.ext_fat(), self.ext_born())
    }
}

impl Thread {
    /// The `ext` as a `T`, checked for both of its words: see the module.
    #[inline(always)]
    pub fn ext_as<T: Any>(&self) -> Option<&T> {
        ext_as(self.ext(), self.ext_type, self.ext_fat(), self.ext_born())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_and_a_thread_answer_as_what_they_were_made_with() {
        let job = Job::root();
        let proc = Process::create_with_ext(&job, "p", 7u32).unwrap();
        assert_eq!(proc.ext_as::<u32>(), Some(&7));
        assert!(proc.ext_as::<i32>().is_none());
        let thread = Thread::create_with_ext(&proc, "t", 9u16).unwrap();
        assert_eq!(thread.ext_as::<u16>(), Some(&9));
        assert!(thread.ext_as::<u32>().is_none());
    }

    #[test]
    fn a_word_that_moved_sends_the_caller_the_long_way() {
        let ext: Ext = Box::new(7u32);
        let made = TypeId::of::<u32>();
        let now = (0x1000, 0x2000);
        assert_eq!(ext_as::<u32>(&ext, made, now, now), Some(&7));
        for born in [(0, 0), (0x1008, 0x2000), (0x1000, 0x2008)] {
            assert!(
                ext_as::<u32>(&ext, made, now, born).is_none(),
                "{:x?}",
                born
            );
        }
    }
}
