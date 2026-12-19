//! UTS namespaces (`CLONE_NEWUTS`): a host and a domain name of their own,
//! which bubblewrap sets with `--hostname` and which `uname`,
//! `sethostname` and `/proc/sys/kernel/{hostname,domainname}` see.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use lazy_static::lazy_static;
use lock::Mutex;

use crate::process::UserNamespace;

/// `/proc/<pid>/ns/uts` of the machine's namespace (`PROC_UTS_INIT_INO`).
pub const INIT_INUM: u64 = 0xEFFF_FFFE;

static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF300_0000);

/// How many namespaces other than the machine's exist: while none does,
/// every name is the machine's and nobody's namespace is looked up.
static OTHERS: AtomicUsize = AtomicUsize::new(0);

lazy_static! {
    static ref INITIAL: Arc<UtsNamespace> = Arc::new(UtsNamespace {
        user_ns: UserNamespace::initial(),
        inum: INIT_INUM,
        names: None,
    });
}

/// A UTS namespace.
pub struct UtsNamespace {
    /// Whose `CAP_SYS_ADMIN` may rename it.
    user_ns: Arc<UserNamespace>,
    inum: u64,
    /// Host and domain name; `None` for the machine's, which keeps them
    /// where they always were ([`super::hostname`]).
    names: Option<Mutex<(String, String)>>,
}

impl core::fmt::Debug for UtsNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "UtsNamespace({:#x})", self.inum)
    }
}

impl UtsNamespace {
    /// The machine's.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    pub fn is_initial(&self) -> bool {
        self.names.is_none()
    }

    /// Whether any namespace but the machine's exists.
    pub fn any_other() -> bool {
        OTHERS.load(Ordering::Relaxed) != 0
    }

    pub fn inum(&self) -> u64 {
        self.inum
    }

    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// A copy of this one, belonging to `user_ns` (`copy_utsname`).
    pub fn copy(&self, user_ns: Arc<UserNamespace>) -> Arc<Self> {
        OTHERS.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            user_ns,
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            names: Some(Mutex::new((self.hostname(), self.domainname()))),
        })
    }

    pub fn hostname(&self) -> String {
        match &self.names {
            None => super::machine_hostname(),
            Some(n) => n.lock().0.clone(),
        }
    }

    pub fn domainname(&self) -> String {
        match &self.names {
            None => super::machine_domainname(),
            Some(n) => n.lock().1.clone(),
        }
    }

    pub fn set_hostname(&self, name: &str) {
        match &self.names {
            None => super::set_machine_hostname(name),
            Some(n) => n.lock().0 = super::bounded_name(name).to_string(),
        }
    }

    pub fn set_domainname(&self, name: &str) {
        match &self.names {
            None => super::set_machine_domainname(name),
            Some(n) => n.lock().1 = super::bounded_name(name).to_string(),
        }
    }
}

impl Drop for UtsNamespace {
    fn drop(&mut self) {
        if self.names.is_some() {
            OTHERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`OTHERS`] is one count for the whole machine, so a test that reads it
    /// has to be the only test touching it -- `cargo test` runs them in
    /// parallel, and an assert on a global count is otherwise a race with the
    /// test next door. Nothing else in this crate makes a namespace: the only
    /// other caller of [`UtsNamespace::copy`] is `NsProxy::copied`, which no
    /// test of this crate reaches, so holding this while a test holds a
    /// namespace is enough.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    #[test]
    fn a_copy_starts_with_the_names_and_then_keeps_its_own() {
        let _one = ONE_AT_A_TIME.lock();
        let machine = UtsNamespace::initial();
        let copy = machine.copy(UserNamespace::initial());
        assert!(!copy.is_initial() && UtsNamespace::any_other());
        assert_eq!(copy.hostname(), machine.hostname());
        copy.set_hostname("sandbox");
        copy.set_domainname("inside");
        assert_eq!(copy.hostname(), "sandbox");
        assert_eq!(copy.domainname(), "inside");
        assert_ne!(machine.hostname(), "sandbox", "the machine's is untouched");
        assert_ne!(copy.inum(), INIT_INUM);
    }

    /// A namespace of its own bounds its names where the machine's does
    /// (`super::bounded_name`, `__NEW_UTS_LEN`). The six fields of
    /// `utsname` are `char[65]`, so a namespace that kept a longer name
    /// would hand `uname(2)` one that does not fit the field it travels
    /// in -- and `sethostname(2)` answers EINVAL above that length rather
    /// than storing it.
    #[test]
    fn a_namespace_bounds_its_names_as_the_machine_does() {
        let _one = ONE_AT_A_TIME.lock();
        let copy = UtsNamespace::initial().copy(UserNamespace::initial());
        let long = "n".repeat(crate::uname::HOST_NAME_MAX + 20);
        copy.set_hostname(&long);
        copy.set_domainname(&long);
        assert_eq!(
            copy.hostname().len(),
            crate::uname::HOST_NAME_MAX,
            "the hostname of a namespace was kept unbounded"
        );
        assert_eq!(
            copy.domainname().len(),
            crate::uname::HOST_NAME_MAX,
            "the domainname of a namespace was kept unbounded"
        );
        // And a name that fits is kept whole, so the bound is a bound and
        // not a truncation of everything.
        copy.set_hostname("sandbox");
        assert_eq!(copy.hostname(), "sandbox");
    }

    /// The count comes back down when a namespace goes. It is what decides
    /// whether anybody's namespace is looked up at all
    /// (`super::current_ns` answers the machine's without asking while it
    /// is zero), so a dropped namespace left counted sends every `uname(2)`
    /// on the machine through `current_nsproxy` for ever, and leaves
    /// `any_other` disagreeing with every `is_initial`.
    #[test]
    fn a_dropped_namespace_gives_the_count_back() {
        let _one = ONE_AT_A_TIME.lock();
        assert!(
            !UtsNamespace::any_other(),
            "no other test of this module holds a namespace while this lock is held"
        );
        let first = UtsNamespace::initial().copy(UserNamespace::initial());
        assert!(UtsNamespace::any_other());
        let second = first.copy(UserNamespace::initial());
        drop(first);
        assert!(
            UtsNamespace::any_other(),
            "the second namespace is still here"
        );
        drop(second);
        assert!(
            !UtsNamespace::any_other(),
            "a dropped namespace stayed counted"
        );
    }
}
