//! The process's handle table, as the proved operations of `handle-table`
//! see it (`docs/README-verus.md`).
//!
//! Every change to a table goes through those operations; this file is the
//! trusted edge they rest on: a `HashMap` that behaves as a map, and the few
//! things a `Handle` does on its way in and out.

use super::{CancelQueue, Handle, HandleValue, Rights};
use core::ops::{Deref, DerefMut};
use hashbrown::hash_map::Entry;
use hashbrown::HashMap;

/// The handles of a process, by value, each with the waits parked on it.
#[derive(Default)]
pub(super) struct HandleMap(HashMap<HandleValue, (Handle, CancelQueue)>);

impl Deref for HandleMap {
    type Target = HashMap<HandleValue, (Handle, CancelQueue)>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for HandleMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl handle_table::Slots for HandleMap {
    type H = Handle;
    type V = (Handle, CancelQueue);

    #[inline(always)]
    fn len(&self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    fn rights_at(&self, k: u32) -> Option<u32> {
        self.0.get(&k).map(|(h, _)| h.rights.bits())
    }

    #[inline(always)]
    fn try_insert(&mut self, k: u32, v: Self::V) -> Result<(), Self::V> {
        match self.0.entry(k) {
            Entry::Vacant(slot) => {
                slot.insert(v);
                Ok(())
            }
            Entry::Occupied(_) => Err(v),
        }
    }

    /// The per-value tokens (`zx_object_wait_one`) travel with the handle: a
    /// closed handle fires them when it is dropped, a moved one when it is
    /// read out of its channel into a table again. They used to go off here,
    /// which cancelled a wait at the WRITE of its handle into a channel,
    /// where Zircon keeps it blocked until the read
    /// (`HandleTransferTest.CancelsWait`). And the handle itself lives on --
    /// the caller may be moving it into a channel message -- so it is marked
    /// as being between tables.
    #[inline(always)]
    fn take(&mut self, k: u32) -> Option<Handle> {
        let (mut handle, queue) = self.0.remove(&k)?;
        handle.carry_waits(queue.senders);
        handle.detach();
        Some(handle)
    }

    /// Arriving from somewhere else rather than freshly created? Then this
    /// is the delivery of a transfer, and a call parked on the handle's old
    /// value ends here -- see `KObjectBase::on_handle_lost`.
    #[inline(always)]
    fn arrive(mut h: Handle) -> Self::V {
        h.attach();
        (h, CancelQueue::default())
    }

    #[inline(always)]
    fn copy(&self, k: u32, rights: u32) -> Option<Handle> {
        let (handle, _) = self.0.get(&k)?;
        Some(Self::copy_of(handle, rights))
    }

    /// `rights` is always the `bits()` of a `Rights`, so the truncation
    /// keeps every bit.
    #[inline(always)]
    fn copy_of(h: &Handle, rights: u32) -> Handle {
        let mut copy = h.clone();
        copy.rights = Rights::from_bits_truncate(rights);
        copy
    }
}

/// The contracts `handle-table` takes on trust from `HandleMap`, each
/// checked on a real table: what goes in comes out with the same rights and
/// object, and a copy has exactly the rights asked for.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::KernelObject;
    use crate::signal::Event;
    use handle_table::Slots;

    fn event_handle(rights: Rights) -> (Handle, u64) {
        let event = Event::new();
        let koid = event.id();
        (Handle::new(event, rights), koid)
    }

    #[test]
    fn a_handle_keeps_its_rights_and_object_through_the_table() {
        let mut map = HandleMap::default();
        let (handle, koid) = event_handle(Rights::DEFAULT_EVENT);
        assert_eq!(map.len(), 0);
        assert!(map.try_insert(7, HandleMap::arrive(handle)).is_ok());
        assert_eq!(map.len(), 1);
        assert_eq!(map.rights_at(7), Some(Rights::DEFAULT_EVENT.bits()));
        assert_eq!(map.rights_at(11), None);

        let (other, other_koid) = event_handle(Rights::WAIT);
        let (back, _) = map
            .try_insert(7, HandleMap::arrive(other))
            .expect_err("7 is taken");
        assert_eq!(back.object.id(), other_koid, "not the one handed in");
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.rights_at(7),
            Some(Rights::DEFAULT_EVENT.bits()),
            "the one there changed"
        );

        let out = map.take(7).expect("it was put in");
        assert_eq!(out.rights, Rights::DEFAULT_EVENT);
        assert_eq!(out.object.id(), koid);
        assert_eq!(map.len(), 0);
        assert_eq!(map.rights_at(7), None);
        assert!(map.take(7).is_none(), "taken twice");
    }

    #[test]
    fn a_copy_has_the_same_object_and_exactly_the_rights_asked_for() {
        let mut map = HandleMap::default();
        let (handle, koid) = event_handle(Rights::DEFAULT_EVENT);
        assert!(map.try_insert(3, HandleMap::arrive(handle)).is_ok());
        assert!(
            map.copy(5, Rights::WAIT.bits()).is_none(),
            "5 names nothing"
        );
        let fewer = Rights::WAIT | Rights::TRANSFER;
        let copy = map.copy(3, fewer.bits()).expect("3 names the event");
        assert_eq!(copy.rights, fewer);
        assert_eq!(copy.object.id(), koid);
        let more = Rights::DEFAULT_EVENT | Rights::EXECUTE;
        let again = HandleMap::copy_of(&copy, more.bits());
        assert_eq!(again.rights, more);
        assert_eq!(again.object.id(), koid);
        assert_eq!(
            map.rights_at(3),
            Some(Rights::DEFAULT_EVENT.bits()),
            "the source changed"
        );
    }
}
