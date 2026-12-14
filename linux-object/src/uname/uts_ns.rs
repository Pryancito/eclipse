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

    #[test]
    fn a_copy_starts_with_the_names_and_then_keeps_its_own() {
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
}
