use lazy_static::lazy_static;
use {
    super::exception::*,
    super::job_policy::*,
    super::process::Process,
    crate::object::*,
    crate::task::Task,
    alloc::sync::{Arc, Weak},
    alloc::vec::Vec,
    kernel_hal::sync::Mutex,
};

/// Control a group of processes
///
/// ## SYNOPSIS
///
/// A job is a group of processes and possibly other (child) jobs. Jobs are used to
/// track privileges to perform kernel operations (i.e., make various syscalls,
/// with various options), and track and limit basic resource (e.g., memory, CPU)
/// consumption. Every process belongs to a single job. Jobs can also be nested,
/// and every job except the root job also belongs to a single (parent) job.
///
/// ## DESCRIPTION
///
/// A job is an object consisting of the following:
/// - a reference to a parent job
/// - a set of child jobs (each of whom has this job as parent)
/// - a set of member [processes](crate::task::Process)
/// - a set of policies
///
/// Jobs control "applications" that are composed of more than one process to be
/// controlled as a single entity.
#[allow(dead_code)]
pub struct Job {
    base: KObjectBase,
    _counter: CountHelper,
    parent: Option<Arc<Job>>,
    parent_policy: JobPolicy,
    exceptionate: Arc<Exceptionate>,
    debug_exceptionate: Arc<Exceptionate>,
    /// How many more levels of jobs may hang under this one.
    max_height: u32,
    inner: Mutex<JobInner>,
    /// Held from a change to the child lists until the `ZX_JOB_NO_*` signals
    /// that follow from it are published (`publish_emptiness`), so two
    /// changes publish in the order they were made. The signals are
    /// published with `inner` dropped; without this the last process leaving
    /// could publish its empty snapshot after a concurrent addition had
    /// published the full one, and an occupied job would say
    /// `JOB_NO_PROCESSES` for good. Never taken while holding `inner`.
    publishing: Mutex<()>,
}

/// How deep the job tree goes under the root: Zircon's `kRootJobMaxHeight`.
///
/// `kill`, `find_process` and `Drop` walk the tree one frame per level,
/// so a tree as deep as userspace cared to nest it was a kernel stack
/// overflow waiting for the first walk.
pub const ROOT_JOB_MAX_HEIGHT: u32 = 32;

impl_kobject!(Job
    fn get_child(&self, id: KoID) -> ZxResult<Arc<dyn KernelObject>> {
        let inner = self.inner.lock();
        if let Some(job) = inner.children.iter().filter_map(|o|o.upgrade()).find(|o| o.id() == id) {
            return Ok(job);
        }
        if let Some(proc) = inner.processes.get(&id) {
            return Ok(proc.clone());
        }
        Err(ZxError::NOT_FOUND)
    }
    fn related_koid(&self) -> KoID {
        self.parent.as_ref().map(|p| p.id()).unwrap_or(0)
    }
);
define_count_helper!(Job);

#[derive(Default)]
struct JobInner {
    policy: JobPolicy,
    children: Vec<Weak<Job>>,
    /// By KoID: `find_process` and `remove_process` ran on every process
    /// exit (finding init, sending SIGCHLD, leaving the job), and on a Vec
    /// each was a scan of every member. Ten thousand processes unwinding a
    /// vfork chain took minutes (stress-ng `vforkmany`).
    processes: alloc::collections::BTreeMap<KoID, Arc<Process>>,
    // if the job is killed, no more child creation should works
    killed: bool,
    timer_policy: TimerSlack,
    self_ref: Weak<Job>,
}

lazy_static! {
    /// Global root job.
    pub static ref ROOT_JOB: Arc<Job> = Job::root();
}

impl Job {
    /// Find process by KoID recursively.
    pub fn find_process(&self, id: KoID) -> Option<Arc<Process>> {
        let inner = self.inner.lock();
        if let Some(proc) = inner.processes.get(&id) {
            return Some(proc.clone());
        }
        for child_weak in &inner.children {
            if let Some(child) = child_weak.upgrade() {
                if let Some(proc) = child.find_process(id) {
                    return Some(proc);
                }
            }
        }
        None
    }

    /// Create the root job.
    pub fn root() -> Arc<Self> {
        let job = Arc::new(Job {
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            parent: None,
            parent_policy: JobPolicy::default(),
            exceptionate: Exceptionate::new(ExceptionChannelType::Job),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::JobDebugger),
            max_height: ROOT_JOB_MAX_HEIGHT,
            inner: Mutex::new(JobInner::default()),
            publishing: Mutex::new(()),
        });
        job.inner.lock().self_ref = Arc::downgrade(&job);
        job.base.signal_set(JobInner::default().emptiness_signals());
        job
    }

    /// Create a new child job object.
    ///
    /// Fails with `OUT_OF_RANGE` when this job already sits
    /// [`ROOT_JOB_MAX_HEIGHT`] levels under the root, as `zx_job_create` does.
    pub fn create_child(self: &Arc<Self>) -> ZxResult<Arc<Self>> {
        if self.max_height == 0 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let _in_order = self.publishing.lock();
        let mut inner = self.inner.lock();
        if inner.killed {
            return Err(ZxError::BAD_STATE);
        }
        let child = Arc::new(Job {
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            parent: Some(self.clone()),
            parent_policy: inner.policy.merge(&self.parent_policy),
            exceptionate: Exceptionate::new(ExceptionChannelType::Job),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::JobDebugger),
            max_height: self.max_height - 1,
            inner: Mutex::new(JobInner::default()),
            publishing: Mutex::new(()),
        });
        let child_weak = Arc::downgrade(&child);
        child.inner.lock().self_ref = child_weak.clone();
        child
            .base
            .signal_set(JobInner::default().emptiness_signals());
        inner.children.push(child_weak);
        let signals = inner.emptiness_signals();
        drop(inner);
        self.publish_emptiness(signals);
        Ok(child)
    }

    fn remove_child(&self, to_remove: &Weak<Job>) {
        let _in_order = self.publishing.lock();
        let mut inner = self.inner.lock();
        inner.children.retain(|child| !to_remove.ptr_eq(child));
        let signals = inner.emptiness_signals();
        let terminate = inner.killed && inner.is_empty();
        drop(inner);
        self.publish_emptiness(signals);
        if terminate {
            self.terminate()
        }
    }

    /// Publish `ZX_JOB_NO_JOBS`, `ZX_JOB_NO_PROCESSES` and `ZX_JOB_NO_CHILDREN`
    /// as the job's child lists stand, the way Zircon keeps them: a new job
    /// carries all three, adding a process or a child job clears the ones it
    /// contradicts, and the last one leaving sets them back. Nobody set them
    /// at all, so a `zx_object_wait_one(job, ZX_JOB_NO_JOBS)` on a job with no
    /// child jobs (`JobTest.WaitTest`) waited forever and took the whole
    /// core-test run with it. Called with the job lock DROPPED: the waiters'
    /// callbacks run under the object's own lock, and a port's may look back
    /// at the job. Called with `publishing` HELD, so the snapshots go out in
    /// the order the lists changed.
    fn publish_emptiness(&self, signals: Signal) {
        const ALL: Signal = Signal::JOB_NO_JOBS
            .union(Signal::JOB_NO_PROCESSES)
            .union(Signal::JOB_NO_CHILDREN);
        self.base.signal_change(ALL.difference(signals), signals);
    }

    /// Get the policy of the job.
    pub fn policy(&self) -> JobPolicy {
        self.inner.lock().policy.merge(&self.parent_policy)
    }

    /// Get the parent job.
    pub fn parent(&self) -> Option<Arc<Self>> {
        self.parent.clone()
    }

    /// Sets one or more security and/or resource policies to an empty job.
    ///
    /// The job's effective policies is the combination of the parent's
    /// effective policies and the policies specified in policy.
    ///
    /// After this call succeeds any new child process or child job will have
    /// the new effective policy applied to it.
    pub fn set_policy_basic(
        &self,
        options: SetPolicyOptions,
        policies: &[BasicPolicy],
    ) -> ZxResult {
        let mut inner = self.inner.lock();
        if !inner.is_empty() {
            return Err(ZxError::BAD_STATE);
        }
        // Parse and weigh the whole array before applying any of it. Both
        // halves of this used to happen inside one loop that also wrote to
        // `inner.policy`: an array whose second entry collided with the parent
        // returned `ALREADY_EXISTS` with the first entry already applied, and
        // an entry naming a condition the enums do not have was read as one
        // anyway, because the caller's bytes arrive here unchecked.
        // `ZX_JOB_POL_ABSOLUTE` means every condition in the array or none.
        let mut to_apply = Vec::with_capacity(policies.len());
        for policy in policies {
            let (condition, action) = policy.parse()?;
            // Weighed against every condition this entry WRITES, not just the
            // one it names: `NewAny` writes the ten `NEW_*` as well, and
            // checking its own slot alone let an absolute call through when the
            // parent had spoken for one of the ten. The parent's word wins
            // either way (see `JobPolicy::merge`), so relative still applies
            // what it can and lets the merge decide.
            let overridden = JobPolicy::conditions_written(condition)
                .any(|written| self.parent_policy.get_action(written).is_some());
            // The parent has spoken for at least one condition this entry
            // writes, and its word wins either way (see `JobPolicy::merge`).
            // Absolute says every condition or none, so that is an error.
            // Relative applies the entry all the same: the merge decides slot
            // by slot, so the conditions the parent did NOT speak for still
            // take the child's action. Skipping the whole entry lost them --
            // for `NewAny` that is nine of the ten it stands for.
            if overridden && matches!(options, SetPolicyOptions::Absolute) {
                return Err(ZxError::ALREADY_EXISTS);
            }
            to_apply.push((condition, action));
        }
        for (condition, action) in to_apply {
            inner.policy.apply(condition, action);
        }
        Ok(())
    }

    /// Sets timer slack policy to an empty job.
    pub fn set_policy_timer_slack(&self, policy: TimerSlackPolicy) -> ZxResult {
        let mut inner = self.inner.lock();
        if !inner.is_empty() {
            return Err(ZxError::BAD_STATE);
        }
        let (min_slack, mode) = policy.parse()?;
        inner.timer_policy = inner.timer_policy.generate_new(min_slack, mode);
        Ok(())
    }

    /// Add a process to the job.
    pub(super) fn add_process(&self, process: Arc<Process>) -> ZxResult {
        let _in_order = self.publishing.lock();
        let mut inner = self.inner.lock();
        if inner.killed {
            return Err(ZxError::BAD_STATE);
        }
        inner.processes.insert(process.id(), process);
        let signals = inner.emptiness_signals();
        drop(inner);
        self.publish_emptiness(signals);
        Ok(())
    }

    /// Remove a process from the job.
    pub(super) fn remove_process(&self, id: KoID) {
        let _in_order = self.publishing.lock();
        let mut inner = self.inner.lock();
        inner.processes.remove(&id);
        let signals = inner.emptiness_signals();
        let terminate = inner.killed && inner.is_empty();
        drop(inner);
        self.publish_emptiness(signals);
        if terminate {
            self.terminate()
        }
    }

    /// Get information of this job.
    pub fn get_info(&self) -> JobInfo {
        JobInfo::default()
    }

    /// Check whether this job is root job.
    pub fn check_root_job(&self) -> ZxResult {
        if self.parent.is_some() {
            Err(ZxError::ACCESS_DENIED)
        } else {
            Ok(())
        }
    }

    /// Get KoIDs of Processes.
    pub fn process_ids(&self) -> Vec<KoID> {
        self.inner.lock().processes.keys().copied().collect()
    }

    /// Sum of per-process `ZX_INFO_TASK_RUNTIME` for this job (direct members).
    pub fn get_runtime_info(&self) -> crate::task::TaskRuntimeInfo {
        let mut total = crate::task::TaskRuntimeInfo::default();
        for process in self.inner.lock().processes.values() {
            total = total.saturating_add(process.get_runtime_info());
        }
        total
    }

    /// The member Processes themselves, under ONE lock.
    ///
    /// [`process_ids`](Self::process_ids) followed by
    /// [`find_process`](Self::find_process) per id is the same answer for a
    /// higher price: `find_process` takes the lock again for each one, so a
    /// walk of a job with `n` members costs `n` locks and `n` lookups. Anything that wants every member
    /// wants this.
    pub fn processes(&self) -> Vec<Arc<Process>> {
        self.inner.lock().processes.values().cloned().collect()
    }

    /// The child Jobs themselves, under ONE lock, for the same reason
    /// [`processes`](Self::processes) exists: `children_ids` followed by
    /// `get_child` per id is a linear scan of `children` per child.
    pub fn children(&self) -> Vec<Arc<Self>> {
        self.inner
            .lock()
            .children
            .iter()
            .filter_map(|j| j.upgrade())
            .collect()
    }

    /// Get KoIDs of children Jobs.
    pub fn children_ids(&self) -> Vec<KoID> {
        self.inner
            .lock()
            .children
            .iter()
            .filter_map(|j| j.upgrade())
            .map(|j| j.id())
            .collect()
    }

    /// Return true if this job has no processes and no child jobs.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().is_empty()
    }

    /// The job finally terminates.
    fn terminate(&self) {
        self.exceptionate.shutdown();
        self.debug_exceptionate.shutdown();
        self.base.signal_set(Signal::JOB_TERMINATED);
        if let Some(parent) = self.parent.as_ref() {
            // Clone the self-ref and DROP our own `inner` lock before locking the
            // parent's. Holding `self.inner` (child) across `parent.remove_child`
            // (which locks `parent.inner`) takes the two job locks in child→parent
            // order, the exact reverse of `find_process` (parent→child). Under SMP
            // a process exiting here while another core walks the job tree
            // (`find_process`/`ps`/signal delivery) is an AB-BA deadlock: both
            // cores then spin forever with interrupts disabled — two pegged cores,
            // i.e. silent heat. Taking only one job lock at a time breaks the cycle.
            let self_ref = self.inner.lock().self_ref.clone();
            parent.remove_child(&self_ref)
        }
    }
}

impl Task for Job {
    /// Kill the job. The job do not terminate immediately when killed.
    /// It will terminate after all its children and processes are terminated.
    fn kill(&self) {
        let (children, processes) = {
            let mut inner = self.inner.lock();
            if inner.killed {
                return;
            }
            inner.killed = true;
            (
                inner.children.clone(),
                inner.processes.values().cloned().collect::<Vec<_>>(),
            )
        };
        if children.is_empty() && processes.is_empty() {
            self.terminate();
            return;
        }
        for child in children {
            if let Some(child) = child.upgrade() {
                child.kill();
            }
        }
        for proc in processes {
            proc.kill();
        }
    }

    fn suspend(&self) {
        panic!("job do not support suspend");
    }

    fn resume(&self) {
        panic!("job do not support resume");
    }

    fn exceptionate(&self) -> Arc<Exceptionate> {
        self.exceptionate.clone()
    }

    fn debug_exceptionate(&self) -> Arc<Exceptionate> {
        self.debug_exceptionate.clone()
    }
}

impl JobInner {
    fn is_empty(&self) -> bool {
        self.processes.is_empty() && self.children.is_empty()
    }

    /// The `ZX_JOB_NO_*` signals these lists justify right now.
    fn emptiness_signals(&self) -> Signal {
        let mut signals = Signal::empty();
        signals.set(Signal::JOB_NO_JOBS, self.children.is_empty());
        signals.set(Signal::JOB_NO_PROCESSES, self.processes.is_empty());
        signals.set(Signal::JOB_NO_CHILDREN, self.is_empty());
        signals
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Information of a job.
#[repr(C)]
#[derive(Default)]
pub struct JobInfo {
    return_code: i64,
    exited: bool,
    kill_on_oom: bool,
    debugger_attached: bool,
    padding: [u8; 5],
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::Slack;
    use crate::task::{Status, Thread, ThreadState, TASK_RETCODE_SYSCALL_KILL};
    use core::time::Duration;

    #[test]
    fn create() {
        let root_job = Job::root();
        let job = Job::create_child(&root_job).expect("failed to create job");

        let child = root_job
            .get_child(job.id())
            .unwrap()
            .downcast_arc()
            .unwrap();
        assert!(Arc::ptr_eq(&child, &job));
        assert_eq!(job.related_koid(), root_job.id());
        assert_eq!(root_job.related_koid(), 0);

        root_job.kill();
        assert_eq!(root_job.create_child().err(), Some(ZxError::BAD_STATE));
    }

    /// Jobs nested without limit, and every walk of the tree (`kill`,
    /// `find_process`, `Drop`) is one stack frame per level. The tree stops
    /// `ROOT_JOB_MAX_HEIGHT` levels under the root, where `zx_job_create`
    /// answers `OUT_OF_RANGE`.
    #[test]
    fn the_job_tree_stops_at_the_root_max_height() {
        // The depth is written out rather than read from `ROOT_JOB_MAX_HEIGHT`:
        // a loop over the constant it is checking climbs however far the
        // constant says, so moving the constant to 31 passed green -- the
        // guard refused one level earlier and the loop asked for one level
        // less. The number is the ABI a process tree is built against, so it
        // is pinned here on its own.
        assert_eq!(ROOT_JOB_MAX_HEIGHT, 32, "the root job's depth moved");
        let root = Job::root();
        let mut job = root.clone();
        for level in 1..=32 {
            job = job
                .create_child()
                .unwrap_or_else(|e| panic!("level {} refused: {:?}", level, e));
        }
        assert_eq!(job.create_child().err(), Some(ZxError::OUT_OF_RANGE));
        assert!(
            job.parent().unwrap().create_child().is_ok(),
            "one level up there is still room"
        );
        root.kill();
        assert_eq!(job.create_child().err(), Some(ZxError::OUT_OF_RANGE));
    }

    /// `ZX_JOB_POL_RELATIVE` means "applied for the conditions not
    /// specifically overridden by the parent policy", so an entry for a
    /// condition the parent has already spoken for is dropped, not written.
    #[test]
    fn a_relative_policy_does_not_overwrite_the_parent() {
        let root_job = Job::root();
        root_job
            .set_policy_basic(
                SetPolicyOptions::Relative,
                &[BasicPolicy {
                    condition: PolicyCondition::BadHandle as u32,
                    action: PolicyAction::Deny as u32,
                }],
            )
            .expect("failed to set the parent policy");
        let job = Job::create_child(&root_job).expect("failed to create job");

        job.set_policy_basic(
            SetPolicyOptions::Relative,
            &[
                BasicPolicy {
                    condition: PolicyCondition::BadHandle as u32,
                    action: PolicyAction::Allow as u32,
                },
                BasicPolicy {
                    condition: PolicyCondition::VmarWx as u32,
                    action: PolicyAction::Allow as u32,
                },
            ],
        )
        .expect("failed to set policy");

        // The parent's word stands, and the condition it had not spoken for
        // is the child's to set.
        //
        // Only the first of those two is load-bearing in the loop: `policy()`
        // merges with the parent and `merge` gives the parent priority
        // unconditionally, so writing the dropped entry into the child's own
        // table would not change any answer either. The `continue` says what
        // is meant; the parent winning is what makes it true.
        assert_eq!(
            job.policy().get_action(PolicyCondition::BadHandle),
            Some(PolicyAction::Deny)
        );
        assert_eq!(
            job.policy().get_action(PolicyCondition::VmarWx),
            Some(PolicyAction::Allow)
        );
    }

    /// `ZX_JOB_POL_ABSOLUTE` means every condition in the array or none.
    /// `NEW_ANY` stands for the ten `NEW_*` conditions, so a parent that has
    /// spoken for one of them has spoken for part of it. `ZX_JOB_POL_ABSOLUTE`
    /// promises every condition or none, and this was weighed against
    /// `NEW_ANY`'s own slot alone: the call was accepted, and then the parent's
    /// word won for that one condition anyway, so the caller was told it had
    /// set a policy that was not the one in force. Relative still applies what
    /// it can and lets the merge decide.
    #[test]
    fn an_absolute_new_any_collides_with_a_parent_that_spoke_for_one_kind() {
        let root = Job::root();
        let parent = Job::create_child(&root).unwrap();
        parent
            .set_policy_basic(
                SetPolicyOptions::Relative,
                &[BasicPolicy {
                    condition: PolicyCondition::NewVMO as u32,
                    action: PolicyAction::Deny as u32,
                }],
            )
            .unwrap();

        let any_allow = [BasicPolicy {
            condition: PolicyCondition::NewAny as u32,
            action: PolicyAction::Allow as u32,
        }];

        let absolute = Job::create_child(&parent).unwrap();
        assert_eq!(
            absolute.set_policy_basic(SetPolicyOptions::Absolute, &any_allow),
            Err(ZxError::ALREADY_EXISTS),
            "the parent has spoken for one of the ten NEW_ANY stands for",
        );

        let relative = Job::create_child(&parent).unwrap();
        relative
            .set_policy_basic(SetPolicyOptions::Relative, &any_allow)
            .expect("relative applies what it can");
        let policy = relative.policy();
        assert_eq!(
            policy.get_action(PolicyCondition::NewVMO),
            Some(PolicyAction::Deny),
            "the parent's word stands for the one it spoke for",
        );
        assert_eq!(
            policy.get_action(PolicyCondition::NewChannel),
            Some(PolicyAction::Allow),
            "and the child's for the other nine",
        );
    }

    /// Parsing, weighing and applying all happened in one loop, so an array
    /// whose second entry collided with the parent came back
    /// `ALREADY_EXISTS` with the first entry already written.
    #[test]
    fn an_absolute_policy_that_fails_applies_nothing() {
        let root_job = Job::root();
        root_job
            .set_policy_basic(
                SetPolicyOptions::Relative,
                &[BasicPolicy {
                    condition: PolicyCondition::BadHandle as u32,
                    action: PolicyAction::Deny as u32,
                }],
            )
            .expect("failed to set the parent policy");
        let job = Job::create_child(&root_job).expect("failed to create job");

        // The first entry is fine; the second is one the parent has spoken for.
        assert_eq!(
            job.set_policy_basic(
                SetPolicyOptions::Absolute,
                &[
                    BasicPolicy {
                        condition: PolicyCondition::WrongObject as u32,
                        action: PolicyAction::Deny as u32,
                    },
                    BasicPolicy {
                        condition: PolicyCondition::BadHandle as u32,
                        action: PolicyAction::Allow as u32,
                    },
                ],
            )
            .err(),
            Some(ZxError::ALREADY_EXISTS)
        );
        assert_eq!(
            job.policy().get_action(PolicyCondition::WrongObject),
            None,
            "the first entry of a failed absolute call was applied"
        );
    }

    /// Both fields of an entry are raw `u32` out of the caller's memory, so an
    /// array is only worth applying once every entry of it has been read.
    #[test]
    fn an_array_with_an_unknown_condition_applies_nothing() {
        let root_job = Job::root();
        assert_eq!(
            root_job
                .set_policy_basic(
                    SetPolicyOptions::Relative,
                    &[
                        BasicPolicy {
                            condition: PolicyCondition::VmarWx as u32,
                            action: PolicyAction::Deny as u32,
                        },
                        BasicPolicy {
                            condition: u32::MAX,
                            action: PolicyAction::Deny as u32,
                        },
                    ],
                )
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(root_job.policy().get_action(PolicyCondition::VmarWx), None);

        // An action outside the enum is the same answer.
        assert_eq!(
            root_job
                .set_policy_basic(
                    SetPolicyOptions::Relative,
                    &[BasicPolicy {
                        condition: PolicyCondition::VmarWx as u32,
                        action: 99,
                    }],
                )
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(root_job.policy().get_action(PolicyCondition::VmarWx), None);
    }

    /// The timer slack topic of the same syscall. `TimerSlackPolicy` comes
    /// straight out of the caller's memory too, and its mode used to be a
    /// `Slack` that nothing checked.
    #[test]
    fn a_timer_slack_policy_the_caller_invented_changes_nothing() {
        let root_job = Job::root();
        let slack_of = |job: &Arc<Job>| job.inner.lock().timer_policy.parts();
        assert_eq!(slack_of(&root_job), (0, Slack::Center));

        // Set a real one first, so that a rejected policy has something to
        // leave alone: refusing and then writing the default would look the
        // same on an untouched job.
        root_job
            .set_policy_timer_slack(TimerSlackPolicy::from_raw_parts(1000, 2))
            .unwrap();
        assert_eq!(slack_of(&root_job), (1000, Slack::Late));

        for policy in [
            TimerSlackPolicy::from_raw_parts(3000, 3),
            TimerSlackPolicy::from_raw_parts(3000, u32::MAX),
            TimerSlackPolicy::from_raw_parts(-1, 0),
        ] {
            assert_eq!(
                root_job.set_policy_timer_slack(policy).err(),
                Some(ZxError::INVALID_ARGS)
            );
            assert_eq!(slack_of(&root_job), (1000, Slack::Late));
        }

        // Only an empty job takes a timer slack policy at all.
        let child = Job::create_child(&root_job).unwrap();
        assert_eq!(
            root_job
                .set_policy_timer_slack(TimerSlackPolicy::from_raw_parts(2000, 0))
                .err(),
            Some(ZxError::BAD_STATE)
        );
        assert_eq!(slack_of(&root_job), (1000, Slack::Late));
        assert_eq!(slack_of(&child), (0, Slack::Center));
    }

    #[test]
    fn set_policy() {
        let root_job = Job::root();

        // default policy
        assert_eq!(
            root_job.policy().get_action(PolicyCondition::BadHandle),
            None
        );

        // set policy for root job
        let policy = &[BasicPolicy {
            condition: PolicyCondition::BadHandle as u32,
            action: PolicyAction::Deny as u32,
        }];
        root_job
            .set_policy_basic(SetPolicyOptions::Relative, policy)
            .expect("failed to set policy");
        assert_eq!(
            root_job.policy().get_action(PolicyCondition::BadHandle),
            Some(PolicyAction::Deny)
        );

        // override policy should success
        let policy = &[BasicPolicy {
            condition: PolicyCondition::BadHandle as u32,
            action: PolicyAction::Allow as u32,
        }];
        root_job
            .set_policy_basic(SetPolicyOptions::Relative, policy)
            .expect("failed to set policy");
        assert_eq!(
            root_job.policy().get_action(PolicyCondition::BadHandle),
            Some(PolicyAction::Allow)
        );

        // create a child job
        let job = Job::create_child(&root_job).expect("failed to create job");

        // should inherit parent's policy.
        assert_eq!(
            job.policy().get_action(PolicyCondition::BadHandle),
            Some(PolicyAction::Allow)
        );

        // setting policy for a non-empty job should fail.
        assert_eq!(
            root_job.set_policy_basic(SetPolicyOptions::Relative, &[]),
            Err(ZxError::BAD_STATE)
        );

        // set new policy should success.
        let policy = &[BasicPolicy {
            condition: PolicyCondition::WrongObject as u32,
            action: PolicyAction::Allow as u32,
        }];
        job.set_policy_basic(SetPolicyOptions::Relative, policy)
            .expect("failed to set policy");
        assert_eq!(
            job.policy().get_action(PolicyCondition::WrongObject),
            Some(PolicyAction::Allow)
        );

        // relatively setting existing policy should be ignored.
        let policy = &[BasicPolicy {
            condition: PolicyCondition::BadHandle as u32,
            action: PolicyAction::Deny as u32,
        }];
        job.set_policy_basic(SetPolicyOptions::Relative, policy)
            .expect("failed to set policy");
        assert_eq!(
            job.policy().get_action(PolicyCondition::BadHandle),
            Some(PolicyAction::Allow)
        );

        // absolutely setting existing policy should fail.
        assert_eq!(
            job.set_policy_basic(SetPolicyOptions::Absolute, policy),
            Err(ZxError::ALREADY_EXISTS)
        );
    }

    #[test]
    fn parent_child() {
        let root_job = Job::root();
        let job = Job::create_child(&root_job).expect("failed to create job");
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        assert_eq!(root_job.get_child(job.id()).unwrap().id(), job.id());
        assert_eq!(root_job.get_child(proc.id()).unwrap().id(), proc.id());
        assert_eq!(
            root_job.get_child(root_job.id()).err(),
            Some(ZxError::NOT_FOUND)
        );
        assert!(Arc::ptr_eq(&job.parent().unwrap(), &root_job));

        let job1 = root_job.create_child().expect("failed to create job");
        let proc1 = Process::create(&root_job, "proc1").expect("failed to create process");
        assert_eq!(root_job.children_ids(), vec![job.id(), job1.id()]);
        assert_eq!(root_job.process_ids(), vec![proc.id(), proc1.id()]);

        root_job.kill();
        assert_eq!(root_job.create_child().err(), Some(ZxError::BAD_STATE));
    }

    #[test]
    fn check() {
        let root_job = Job::root();
        assert!(root_job.is_empty());
        let job = root_job.create_child().expect("failed to create job");
        assert_eq!(root_job.check_root_job(), Ok(()));
        assert_eq!(job.check_root_job(), Err(ZxError::ACCESS_DENIED));

        assert!(!root_job.is_empty());
        assert!(job.is_empty());

        let _proc = Process::create(&job, "proc").expect("failed to create process");
        assert!(!job.is_empty());
    }

    #[async_std::test]
    async fn kill() {
        let root_job = Job::root();
        let job = Job::create_child(&root_job).expect("failed to create job");
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");
        thread
            .start(|thread| {
                std::boxed::Box::pin(async {
                    println!("should not be killed");
                    async_std::task::sleep(Duration::from_millis(1000)).await;
                    {
                        // FIXME
                        drop(thread);
                        async_std::task::sleep(Duration::from_millis(1000)).await;
                    }
                    unreachable!("should be killed");
                })
            })
            .expect("failed to start thread");

        async_std::task::sleep(Duration::from_millis(500)).await;
        root_job.kill();
        assert!(root_job.inner.lock().killed);
        assert!(job.inner.lock().killed);
        assert_eq!(proc.status(), Status::Exited(TASK_RETCODE_SYSCALL_KILL));
        assert_eq!(thread.state(), ThreadState::Dying);
        // Killed but not yet torn down, since `CurrentThread` is not dropped:
        // the thread is still Dying and the job still holds the process.
        assert!(!root_job.signal().contains(Signal::JOB_TERMINATED));
        assert!(job.signal().contains(Signal::JOB_TERMINATED)); // but the lonely job is terminated

        // A Zircon process (no extension) is terminated when its last thread
        // is gone, as Zircon's is and as its runtime tests read it; a Linux
        // one publishes PROCESS_TERMINATED the moment its status is (`wait4`
        // semantics, a zombie right away). See the comment in `Process::exit`
        // and the two tests beside `exiting_publishes_termination_at_once`.
        assert!(!proc.signal().contains(Signal::PROCESS_TERMINATED));
        assert!(!thread.signal().contains(Signal::THREAD_TERMINATED));

        // wait for killing...
        async_std::task::sleep(Duration::from_millis(1000)).await;
        assert!(root_job.inner.lock().killed);
        assert!(job.inner.lock().killed);
        assert_eq!(proc.status(), Status::Exited(TASK_RETCODE_SYSCALL_KILL));
        assert_eq!(thread.state(), ThreadState::Dead);
        // all terminated now
        assert!(root_job.signal().contains(Signal::JOB_TERMINATED));
        assert!(job.signal().contains(Signal::JOB_TERMINATED));
        assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
        assert!(thread.signal().contains(Signal::THREAD_TERMINATED));

        // The job has no children.
        let root_job = Job::root();
        root_job.kill();
        assert!(root_job.inner.lock().killed);
        assert!(root_job.signal().contains(Signal::JOB_TERMINATED));

        // The job's process have no threads.
        let root_job = Job::root();
        let job = Job::create_child(&root_job).expect("failed to create job");
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        root_job.kill();
        assert!(root_job.inner.lock().killed);
        assert!(job.inner.lock().killed);
        assert_eq!(proc.status(), Status::Exited(TASK_RETCODE_SYSCALL_KILL));
        assert!(root_job.signal().contains(Signal::JOB_TERMINATED));
        assert!(job.signal().contains(Signal::JOB_TERMINATED));
        assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
    }

    #[test]
    fn critical_process() {
        let root_job = Job::root();
        let job = root_job.create_child().unwrap();
        let job1 = root_job.create_child().unwrap();

        let proc = Process::create(&job, "proc").expect("failed to create process");

        assert_eq!(
            proc.set_critical_at_job(&job1, true).err(),
            Some(ZxError::INVALID_ARGS)
        );
        proc.set_critical_at_job(&root_job, true).unwrap();
        assert_eq!(
            proc.set_critical_at_job(&job, true).err(),
            Some(ZxError::ALREADY_BOUND)
        );

        proc.exit(666);
        assert!(root_job.inner.lock().killed);
        assert!(root_job.signal().contains(Signal::JOB_TERMINATED));
    }
}

#[cfg(test)]
mod job_info_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `JobInfo` is what `object_get_info(ZX_INFO_JOB)` copies out, and the
    /// bindings upstream spell the same four fields in the same order:
    /// `return_code`, `exited`, `kill_on_oom`, `debugger_attached`. The three
    /// bools are adjacent and the same type, so trading two of them compiles,
    /// leaves the size at sixteen, and turns "this job is killed when memory
    /// runs out" into "this job has exited".
    /// Same tail as `ProcessInfo`: the alignment of eight swallows a shorter
    /// one, so the size cannot tell five bytes from one. The exact length is
    /// held by the byte test below, whose constructor spells `[0; 5]`, so
    /// shrinking it stops compiling. What the size catches is the element
    /// type.
    #[test]
    fn zx_info_job_t_is_two_words() {
        assert_eq!(size_of::<JobInfo>(), 16);
        assert_eq!(align_of::<JobInfo>(), 8);
        assert_eq!(offset_of!(JobInfo, return_code), 0);

        let info = JobInfo::default();
        assert_eq!(info.padding.len(), 5);
        assert!(
            info.padding.iter().all(|&b| b == 0),
            "the reserved tail is copied to userspace, so Default has to zero it",
        );
    }

    #[test]
    fn the_three_flags_are_exited_then_kill_on_oom_then_debugger_attached() {
        assert_eq!(offset_of!(JobInfo, exited), 8);
        assert_eq!(offset_of!(JobInfo, kill_on_oom), 9);
        assert_eq!(offset_of!(JobInfo, debugger_attached), 10);
        assert_eq!(offset_of!(JobInfo, padding), 11);
    }

    #[test]
    #[allow(unsafe_code)]
    fn the_sixteen_bytes_are_the_fields_that_wrote_them() {
        let info = JobInfo {
            return_code: -9,
            exited: true,
            kill_on_oom: false,
            debugger_attached: true,
            padding: [0; 5],
        };
        let bytes: [u8; 16] =
            unsafe { core::ptr::read_unaligned(&info as *const _ as *const [u8; 16]) };
        assert_eq!(&bytes[0..8], &(-9i64).to_le_bytes());
        assert_eq!(&bytes[8..11], &[1, 0, 1]);
        assert_eq!(&bytes[11..16], &[0; 5]);
    }
}

#[cfg(test)]
mod emptiness_tests {
    //! `ZX_JOB_NO_JOBS`, `ZX_JOB_NO_PROCESSES` and `ZX_JOB_NO_CHILDREN` follow
    //! the child lists, as `JobTest.WaitTest` waits for them.
    use super::*;

    const ALL: Signal = Signal::JOB_NO_JOBS
        .union(Signal::JOB_NO_PROCESSES)
        .union(Signal::JOB_NO_CHILDREN);

    fn job_signals(job: &Job) -> Signal {
        job.signal() & ALL
    }

    #[test]
    fn a_new_job_has_no_jobs_no_processes_and_no_children() {
        let root = Job::root();
        assert_eq!(job_signals(&root), ALL);
        let child = root.create_child().unwrap();
        assert_eq!(job_signals(&child), ALL);
        assert_eq!(job_signals(&root), Signal::JOB_NO_PROCESSES);
    }

    #[test]
    fn a_process_clears_no_processes_and_its_exit_sets_it_back() {
        let root = Job::root();
        let job = root.create_child().unwrap();
        let proc = Process::create(&job, "p").unwrap();
        assert_eq!(job_signals(&job), Signal::JOB_NO_JOBS);
        proc.exit(0);
        assert_eq!(job_signals(&job), ALL);
    }

    /// The members are kept by KoID: each is found, a leaver is gone and
    /// nobody else with it, and the list comes out in KoID order.
    #[test]
    fn members_are_found_and_removed_by_koid() {
        let root = Job::root();
        let job = root.create_child().unwrap();
        let procs: Vec<_> = (0..5)
            .map(|i| Process::create(&job, &alloc::format!("p{}", i)).unwrap())
            .collect();
        for p in &procs {
            assert!(Arc::ptr_eq(&job.find_process(p.id()).unwrap(), p));
        }
        procs[2].exit(0);
        assert!(job.find_process(procs[2].id()).is_none());
        let ids: Vec<KoID> = procs
            .iter()
            .map(|p| p.id())
            .filter(|&id| id != procs[2].id())
            .collect();
        assert_eq!(job.process_ids(), ids);
        assert_eq!(job.processes().len(), 4);
        assert!(
            root.find_process(procs[4].id()).is_some(),
            "found from above"
        );
    }

    #[test]
    fn the_last_child_job_leaving_sets_no_jobs_back() {
        let root = Job::root();
        let child = root.create_child().unwrap();
        assert!(!root.signal().contains(Signal::JOB_NO_JOBS));
        drop(child);
        assert_eq!(job_signals(&root), ALL);
    }
}
