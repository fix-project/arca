extern crate alloc;

use crate::handle::*;
use crate::runtime::{ExecutionError, Runtime};
use crate::storage::memory::{MemoryStorage, ObjectOwner};
use crate::storage::repository::RepositoryStorage;
use crate::storage::{ImmutableBytes, Storage};
use alloc::{collections::BTreeMap, sync::Arc};
use common::protocol::control::{EvaluationPhase, EvaluationStep};
#[cfg(not(feature = "no_continuation_serialization"))]
mod checkpoint;
#[cfg(feature = "no_coupon_collection")]
#[path = "arca/collector_unchecked.rs"]
mod collector;
#[cfg(not(feature = "no_coupon_collection"))]
mod collector;
#[cfg(all(
    feature = "no_continuation_serialization",
    feature = "no_machine_names"
))]
compile_error!("no-machine-names cannot name an opaque continuation");
#[cfg(all(
    feature = "no_continuation_serialization",
    feature = "no_lazy_serialization"
))]
compile_error!("no-lazy-serialization requires continuation serialization");
mod continuation;
mod handles;
mod images;
mod locals;
mod trace;
use continuation::Store;
use core::sync::atomic::{AtomicUsize, Ordering};
pub use fixtrust as trust;
use kernel::kthread::KMutex;
use kernel::prelude::{Blob as ArcaBlob, Function, Tuple, Value, Vec};

const INVOCATION_COST: usize = fixhandle::accounting::INVOCATION;

#[derive(Clone)]
pub struct OwnedValue {
    value: Handle,
    owner: Option<ObjectOwner>,
}

impl OwnedValue {
    pub(crate) fn literal(bytes: &[u8]) -> Self {
        Self {
            value: Blob::literal(bytes).expect("inline blob").into(),
            owner: None,
        }
    }

    pub fn handle(&self) -> Handle {
        self.value
    }
}

pub enum EffectAction {
    Resume(Handle),
    #[doc(hidden)]
    ResumeOwned(OwnedValue),
    Stop(Handle),
    Unhandled,
}

enum CallableTarget {
    Continuation(Tree, TreeRef),
    Runnable(Tree, usize),
    Error(Tree),
}

pub struct Advice {
    pub target: Handle,
    _target_owner: Option<ObjectOwner>,
    pub key: AdviceBytes,
    pub payload: AdviceBytes,
    pub(crate) delivery_memory: kernel::memory::FreeMemory,
}

impl Advice {
    pub(crate) fn trace(&self, events: &mut Vec<common::protocol::control::AdviceEvent>) {
        if kernel::host::trace_enabled()
            && events.len() < 128
            && !self.key.is_empty()
            && self.key.len() <= 128
        {
            events.push(common::protocol::control::AdviceEvent {
                timestamp_ns: kernel::kvmclock::now().unix_timestamp_nanos() as u64,
                target: *self.target.as_bytes(),
                key: self.key.to_vec(),
                payload: self.payload[..self.payload.len().min(512)].to_vec(),
            });
        }
    }
    pub fn title(&self) -> Option<&str> {
        if self.key != b"fix::title" {
            return None;
        }
        core::str::from_utf8(&self.payload)
            .ok()
            .filter(|title| !title.is_empty())
    }

    pub fn units(&self) -> Option<(u64, u64)> {
        if self.key != b"fix::progress" {
            return None;
        }
        let payload: [u8; 16] = self.payload.as_slice().try_into().ok()?;
        let (completed, total) = payload.split_at(8);
        let completed = u64::from_le_bytes(completed.try_into().unwrap());
        let total = u64::from_le_bytes(total.try_into().unwrap());
        (completed <= total).then_some((completed, total))
    }
}

#[derive(Clone, Debug)]
pub struct AdviceBytes {
    bytes: Arc<[u8]>,
    _memory: Option<Arc<kernel::memory::FreeMemory>>,
}

impl AdviceBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }
}

impl core::ops::Deref for AdviceBytes {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

impl AsRef<[u8]> for AdviceBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl<T: AsRef<[u8]>> PartialEq<T> for AdviceBytes {
    fn eq(&self, other: &T) -> bool {
        self.bytes.as_ref() == other.as_ref()
    }
}

impl Eq for AdviceBytes {}

#[expect(
    clippy::large_enum_variant,
    reason = "Keep advice delivery allocation-free."
)]
pub enum Execution<T = Handle> {
    Complete(T),
    Advice { event: Advice, suspended: Suspended },
}

pub(crate) type OwnedExecution = Execution<OwnedValue>;

pub(crate) fn report_advice_log(key: &[u8], payload: &[u8]) {
    if key == b"fix::log" && !payload.is_empty() {
        kernel::host::os::evaluation_step(EvaluationStep {
            cause: None,
            node: None,
            sequence: 0,
            parents: alloc::vec::Vec::new(),
            location: alloc::vec::Vec::new(),
            task: Default::default(),
            phase: EvaluationPhase::Log(
                alloc::string::String::from_utf8_lossy(payload).into_owned(),
            ),
        });
    }
}

pub struct Suspended {
    invocation: Invocation,
    certification: Option<Certification>,
}

enum Certification {
    Apply(Tree),
    Think(Thunk),
}

impl Suspended {
    pub fn admission_usage(&self) -> kernel::memory::accounting::Usage {
        self.invocation.admission.usage()
    }
}

type ApplicationObserver<'a> =
    dyn FnMut(Option<Tree>, Option<[u8; 32]>, &Arc<kernel::memory::Admission>) + 'a;

struct Invocation {
    runtime_id: usize,
    function: Function,
    combination: Tree,
    application: Option<Thunk>,
    trace_task: Option<[u8; 32]>,
    privileged: bool,
    pending: Option<(ArcaBlob, usize, Option<Handle>)>,
    profiles: Vec<([u8; 32], usize)>,
    memory: kernel::memory::Budget,
    admission: Arc<kernel::memory::Admission>,
    owners: Vec<ObjectOwner>,
    descriptors: DescriptorOwners,
}

#[derive(Default)]
struct DescriptorOwners {
    live: BTreeMap<usize, ObjectOwner>,
    // A displaced owner may still be in a descriptor copy the guest has not reported.
    displaced: Vec<ObjectOwner>,
}

impl DescriptorOwners {
    fn write(&mut self, function: &mut Function, address: usize, value: OwnedValue) -> usize {
        self.replace(address, value.owner);
        handles::insert(function, address, value.value)
    }

    /// Forgets the owners of cells at or past `end`, which the guest has closed.
    fn truncate(&mut self, end: usize) {
        let closed = self.live.split_off(&end);
        self.displaced.extend(closed.into_values());
    }

    fn replace(&mut self, address: usize, owner: Option<ObjectOwner>) {
        let previous = match owner {
            Some(owner) => self.live.insert(address, owner),
            None => self.live.remove(&address),
        };
        self.displaced.extend(previous);
    }
}

pub enum CoordinationAction {
    Resume(u64, Handle),
    #[doc(hidden)]
    ResumeOwned(u64, OwnedValue),
    Stop(Handle),
}

#[derive(Debug)]
pub struct FixOnArca<S = MemoryStorage> {
    storage: Store<S>,
    saved_claims: Option<Arc<RepositoryStorage>>,
}

const WASM_TRAP_UNREACHABLE: u32 = 5;

type Coordinator<'a> = dyn FnMut(&[u8], &[Handle]) -> CoordinationAction + 'a;

#[derive(Clone, Copy)]
struct InvokeFlags {
    privileged: bool,
    observing: bool,
}

type ProfileKey = ([u8; 32], usize);
type ProfileTiming = (u64, u64);

type ClaimKey = [[u8; HANDLE_SIZE]; 2];
type ClaimEntry = Arc<KMutex<Option<Vec<Tree>>>>;

/// A scheduler run's view of repository claims. In-memory claims remain live.
#[derive(Default)]
pub struct SavedClaims {
    entries: KMutex<hashbrown::HashMap<ClaimKey, ClaimEntry>>,
    hits: AtomicUsize,
    misses: AtomicUsize,
    profile: bool,
}

impl SavedClaims {
    pub fn with_profile(profile: bool) -> Self {
        Self {
            profile,
            ..Self::default()
        }
    }

    fn get(
        &self,
        repository: &crate::repository::Repository,
        prefix: &[Handle; 2],
    ) -> Result<Vec<Tree>, &'static str> {
        let key = prefix.map(|value| *value.as_bytes());
        let entry = self.entries.lock().entry(key).or_default().clone();
        let mut entry = entry.lock();
        if let Some(claims) = &*entry {
            if self.profile {
                self.hits.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(claims.clone());
        }
        if self.profile {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        let claims = repository
            .claims(prefix)
            .map_err(|_| "could not read saved claims")?;
        *entry = Some(claims.clone());
        Ok(claims)
    }

    pub fn counts(&self) -> (usize, usize) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

impl Default for FixOnArca {
    fn default() -> Self {
        Self::new(MemoryStorage::default())
    }
}

impl<S: Storage + AsRef<MemoryStorage>> Runtime for FixOnArca<S> {
    fn storage(&self) -> &dyn Storage {
        &self.storage
    }

    fn execute(&self, combination: Tree) -> Result<Tree, ExecutionError> {
        assert!(
            combination.as_handle().is_value(),
            "application requires an evaluated combination"
        );
        let fields = self
            .storage
            .get_tree(combination)
            .map_err(|_| ExecutionError::InvalidApplication)?;
        crate::runtime::memory_limit(&self.storage, &fields)?;
        let result = self.storage.execute(combination, false)?;
        Ok(self.storage.certificate(2, combination.into(), result))
    }
}

impl<S: Storage + AsRef<MemoryStorage>> FixOnArca<S> {
    pub(crate) fn enable_profile(&self) {
        self.storage.profile.store(true, Ordering::Relaxed);
    }

    pub(crate) fn application_profiles(&self) -> Vec<(ProfileKey, ProfileTiming)> {
        self.storage
            .applications
            .lock()
            .iter()
            .map(|(key, value)| (*key, *value))
            .collect()
    }

    pub(crate) fn capture_profile(&self) -> (usize, usize, usize) {
        self.storage.capture_profile()
    }

    pub(crate) fn elf_loads(&self) -> (usize, u64) {
        self.storage.elf_loads()
    }

    #[doc(hidden)]
    pub fn kernel_calls(&self) -> (usize, usize, usize, usize) {
        self.storage.kernel_calls()
    }

    pub(crate) fn call_times(&self) -> [u64; 5] {
        self.storage.call_times()
    }

    pub(crate) fn other_calls(&self) -> [usize; 5] {
        self.storage.other_calls()
    }

    pub(crate) fn index_claim(&self, value: Handle) -> Result<(), &'static str> {
        self.storage
            .memory()
            .index_claim(&self.storage, value)
            .map_err(|_| "could not index claim")
    }

    pub(crate) fn known_canonical(&self, value: Handle) -> Option<Handle> {
        self.storage.memory().known_canonical(value)
    }

    #[cfg(feature = "no_user_scheduler")]
    pub(crate) fn canonicalize_present(&self, value: Handle) {
        let _ = self.storage.memory().canonicalize_present(value);
    }

    /// Return the application budget if its continuation is resident in this runtime.
    pub fn resident_continuation_budget(&self, combination: Tree) -> Option<u64> {
        if combination.len() != 3 {
            return None;
        }
        let memory = self.storage.memory();
        let fields = memory.present_children(combination)?;
        if !self.storage.has_resident_continuation(fields[1]) {
            return None;
        }
        Some(crate::runtime::memory_limit(memory, &fields).ok()? as u64)
    }

    pub(crate) fn resume_backing(&self, combination: Tree) -> Option<TreeRef> {
        if combination.len() != 3 {
            return None;
        }
        let fields = self.storage.get_tree(combination).ok()?;
        match self.storage.callable_target(&fields).ok()? {
            CallableTarget::Continuation(tag, payload)
                if !self.storage.has_resident_continuation(tag.into()) =>
            {
                Some(payload)
            }
            _ => None,
        }
    }

    pub(crate) fn preserve_persistence_input(
        &self,
        value: Handle,
    ) -> Result<bool, crate::storage::StorageError> {
        self.storage.memory().preserve_persistence_input(value)
    }

    pub fn cached_claims_in(
        &self,
        prefix: &[Handle],
        saved: &SavedClaims,
    ) -> Result<Vec<Tree>, &'static str> {
        let [operation, input] = prefix else {
            return Err("expected operation and input");
        };
        let memory = self.storage.memory();
        let mut coupons = memory.claims([*operation, *input]);
        let Some(canonical) = memory.known_canonical(*input) else {
            return Ok(coupons);
        };
        if !input.same_encoding(&canonical) {
            for coupon in memory.claims([*operation, canonical]) {
                if !coupons
                    .iter()
                    .any(|saved| saved.as_handle().same_encoding(coupon.as_handle()))
                {
                    coupons.push(coupon);
                }
            }
        }
        if let Some(cache) = &self.saved_claims {
            if !operation.is_canonical() {
                return Ok(coupons);
            }
            let prefix = [*operation, canonical];
            let stored = saved.get(cache.repository(), &prefix)?;
            for coupon in stored {
                if !coupons
                    .iter()
                    .any(|saved| saved.as_handle().same_encoding(coupon.as_handle()))
                {
                    coupons.push(coupon);
                }
            }
        }
        Ok(coupons)
    }

    /// `storage.as_ref()` must expose the memory store backing `storage`.
    pub fn new(storage: S) -> Self {
        Self {
            storage: Store::new(storage),
            saved_claims: None,
        }
    }

    pub fn with_trust(mut self, trust: trust::Trust) -> Self {
        self.storage.trust = trust;
        self
    }

    pub(crate) fn evict(&self, blob: Blob, witness: Option<Handle>) -> bool {
        let saved = match witness {
            Some(witness) => match self.saved_blob_witness(blob, witness) {
                Some(saved) => Some(saved),
                None => return false,
            },
            None => None,
        };
        self.storage.evict_blob(blob, saved)
    }

    fn saved_blob_witness(&self, blob: Blob, witness: Handle) -> Option<Blob> {
        let witness = Tree::try_from(witness).ok()?;
        if !witness.is_tag() || witness.len() != 2 {
            return None;
        }
        let fields = self.storage.get_tree(witness).ok()?;
        if !trust::is_kernel_author(fields[0]) {
            return None;
        }
        let claim = TreeRef::try_from(fields[1]).ok()?;
        let fields = self.storage.get_tree(claim.object_descriptor()).ok()?;
        let [kind, input, result] = fields.as_ref() else {
            return None;
        };
        let canonicalize = Blob::literal(&0u64.to_le_bytes()).unwrap();
        if !kind.same_encoding(canonicalize.as_handle())
            || !input.same_encoding(blob.into_ref().as_handle())
        {
            return None;
        }
        let object = Ref::try_from(*result).ok()?.object_descriptor();
        let result = Blob::try_from(Handle::from(object)).ok()?;
        result.as_handle().is_canonical().then_some(result)
    }

    /// Runs an application or privileged callable, yielding each advice event to the caller.
    /// Applications complete with an Apply coupon; privileged calls return their raw result.
    /// Resuming never supplies scheduler data to the application.
    pub fn execute_observed(
        &self,
        combination: Tree,
        privileged: bool,
    ) -> Result<Execution, ExecutionError> {
        self.observe(combination, privileged, !privileged, None)
            .map(|execution| self.storage.publish_execution(execution))
    }

    /// Run an ordinary application with advice delivery and no Apply coupon.
    pub fn run_observed(&self, combination: Tree) -> Result<Execution, ExecutionError> {
        self.observe(combination, false, false, None)
            .map(|execution| self.storage.publish_execution(execution))
    }

    pub(crate) fn call_observed(
        &self,
        combination: Tree,
        on_start: &mut ApplicationObserver<'_>,
    ) -> Result<Execution, ExecutionError> {
        let owner = self
            .storage
            .memory()
            .own(&self.storage, combination.into())?;
        self.storage
            .invoke(
                combination,
                owner,
                InvokeFlags {
                    privileged: false,
                    observing: true,
                },
                &mut |_| EffectAction::Unhandled,
                &mut None,
                Some(on_start),
            )
            .map(|execution| self.storage.publish_execution(execution))
    }

    pub(crate) fn advice_matches(&self, input: Handle, target: Handle) -> bool {
        input.same_encoding(&target)
            || self
                .known_canonical(input)
                .zip(self.known_canonical(target))
                .is_some_and(|(input, target)| input.same_encoding(&target))
    }

    pub(crate) fn application_callable(&self, combination: Tree) -> Option<Handle> {
        let fields = self.storage.memory().present_children(combination)?;
        let callable = *fields.get(1)?;
        Some(self.known_canonical(callable).unwrap_or(callable))
    }

    pub(crate) fn observe(
        &self,
        combination: Tree,
        privileged: bool,
        certify: bool,
        on_start: Option<&mut ApplicationObserver<'_>>,
    ) -> Result<OwnedExecution, ExecutionError> {
        let owner = self
            .storage
            .memory()
            .own(&self.storage, combination.into())?;
        self.observe_with_owner(combination, owner, privileged, certify, on_start)
    }

    pub(crate) fn with_owned_observation<T>(
        &self,
        application: OwnedValue,
        privileged: bool,
        certify: bool,
        on_start: Option<&mut ApplicationObserver<'_>>,
        complete: impl FnOnce(Result<OwnedExecution, ExecutionError>) -> T,
    ) -> T {
        let execution = Tree::try_from(application.handle())
            .map_err(|_| ExecutionError::InvalidApplication)
            .and_then(|combination| {
                self.observe_with_owner(combination, None, privileged, certify, on_start)
            });
        let result = complete(execution);
        drop(application);
        result
    }

    fn observe_with_owner(
        &self,
        combination: Tree,
        owner: Option<ObjectOwner>,
        privileged: bool,
        certify: bool,
        on_start: Option<&mut ApplicationObserver<'_>>,
    ) -> Result<OwnedExecution, ExecutionError> {
        if !privileged {
            assert!(
                combination.as_handle().is_value(),
                "application requires an evaluated combination"
            );
        }
        let execution = self.storage.invoke(
            combination,
            owner,
            InvokeFlags {
                privileged,
                observing: true,
            },
            &mut |_| EffectAction::Unhandled,
            &mut None,
            on_start,
        )?;
        self.complete_observed(
            execution,
            certify.then_some(Certification::Apply(combination)),
        )
    }

    /// Resumes an invocation belonging to this runtime with its fixed acknowledgement.
    pub fn resume_observed(&self, suspended: Suspended) -> Result<Execution, ExecutionError> {
        self.resume_owned(suspended)
            .map(|execution| self.storage.publish_execution(execution))
    }

    pub(crate) fn resume_owned(
        &self,
        suspended: Suspended,
    ) -> Result<OwnedExecution, ExecutionError> {
        let execution = self.storage.resume(
            suspended.invocation,
            &mut |_| EffectAction::Unhandled,
            &mut None,
            true,
        )?;
        self.complete_observed(execution, suspended.certification)
    }

    pub(crate) fn own(&self, value: Handle) -> Result<OwnedValue, crate::storage::StorageError> {
        self.storage.own(value)
    }

    pub(crate) fn publish(&self, value: Handle) -> Result<Handle, crate::storage::StorageError> {
        self.own(value)
            .map(|value| self.storage.publish_value(value))
    }

    pub(crate) fn owned_tree(&self, values: &[Handle]) -> OwnedValue {
        self.owned_tree_with_memory(values, core::iter::empty())
    }

    pub(crate) fn owned_tree_with_memory(
        &self,
        values: &[Handle],
        memory: impl IntoIterator<Item = kernel::memory::FreeMemory>,
    ) -> OwnedValue {
        let data = memory
            .into_iter()
            .fold(ImmutableBytes::from_handles(values), ImmutableBytes::retain);
        // All entries came from typed handles with established naming provenance.
        let (tree, owner) = unsafe { self.storage.memory().add_owned_tree_backing(data) };
        OwnedValue {
            value: tree.into(),
            owner,
        }
    }

    fn complete_observed(
        &self,
        execution: OwnedExecution,
        certification: Option<Certification>,
    ) -> Result<OwnedExecution, ExecutionError> {
        Ok(match execution {
            OwnedExecution::Complete(value) => {
                let value = if let Some(certification) = certification {
                    let (operation, subject) = match certification {
                        Certification::Apply(combination) => (2, combination.into()),
                        Certification::Think(thunk) => (4, thunk.into()),
                    };
                    let coupon = self.storage.certificate(operation, subject, value.handle());
                    self.own(coupon.into())?
                } else {
                    value
                };
                OwnedExecution::Complete(value)
            }
            OwnedExecution::Advice {
                event,
                mut suspended,
            } => {
                suspended.certification = certification;
                OwnedExecution::Advice { event, suspended }
            }
        })
    }

    /// Runs outside deterministic Fix semantics and must not receive an application coupon.
    /// Exchanges `[rule, lhs, rhs, witnesses]` for a kernel-authored coupon.
    pub fn collect(&self, request: Tree) -> Option<Tree> {
        collector::collect(&self.storage, request)
    }

    #[doc(hidden)]
    pub fn private_application_reply(&self, thunk: Thunk) -> Option<Handle> {
        let (_, [_, _, reply]) = self.storage.memory().private_application(thunk)?;
        Some(reply)
    }

    pub(crate) fn private_replay(&self, thunk: Thunk) -> Option<(Thunk, Handle)> {
        let (origin, [_, _, reply]) = self.storage.memory().private_application(thunk)?;
        Some((origin, reply))
    }

    pub(crate) fn private_reply_for(&self, thunk: Thunk, replay: Thunk) -> Option<Handle> {
        let (origin, [_, _, reply]) = self.storage.memory().private_application(thunk)?;
        Handle::from(origin)
            .same_encoding(&replay.into())
            .then_some(reply)
    }

    #[doc(hidden)]
    pub fn application_recovery(&self, thunk: Thunk) -> Option<(Thunk, Tree)> {
        self.storage.memory().application_recovery(thunk)
    }

    pub(crate) fn checkpoint_producer(&self, continuation: Tree) -> Option<Tree> {
        let ThunkView::Application(reference) =
            self.storage.checkpoint_producer(continuation)?.view()
        else {
            return None;
        };
        Some(reference.object_descriptor())
    }

    pub(crate) fn retire_checkpoint(&self, continuation: Tree, apply: Tree, witness: Tree) -> bool {
        let Some(input) = self.checkpoint_producer(continuation) else {
            return false;
        };
        let Some([producing, pair]) = self.storage.kernel_claim(apply, 2) else {
            return false;
        };
        let Some(tag) = self.storage.memory().present_children(continuation) else {
            return false;
        };
        let Ok(Some(state)) = Store::<S>::continuation_payload(continuation, &tag) else {
            return false;
        };
        let Some(pair) = Tree::try_from(pair)
            .ok()
            .filter(|tree| !tree.is_tag())
            .and_then(|tree| self.storage.memory().present_children(tree))
        else {
            return false;
        };
        if !producing.same_encoding(input.as_handle())
            || pair.len() != 2
            || !pair[1].same_encoding(continuation.as_handle())
        {
            return false;
        }
        let Some([old, expression]) = self.storage.kernel_claim(witness, 0) else {
            return false;
        };
        if !old.same_encoding(state.as_handle()) {
            return false;
        }
        let Ok(expression) = Encode::try_from(expression) else {
            return false;
        };
        let EncodeView::Shallow(mut selection) = expression.view() else {
            return false;
        };
        for _ in 0..2 {
            let ThunkView::Selection(operands) = selection.view() else {
                return false;
            };
            let Some(operands) = self
                .storage
                .memory()
                .present_children(operands.object_descriptor())
            else {
                return false;
            };
            let [target, index] = operands.as_ref() else {
                return false;
            };
            if !index.same_encoding(&Blob::literal(&1u64.to_le_bytes()).unwrap().into()) {
                return false;
            }
            let Ok(target) = Encode::try_from(*target) else {
                return false;
            };
            let EncodeView::Strict(inner) = target.view() else {
                return false;
            };
            selection = inner;
        }
        if !selection
            .as_handle()
            .same_encoding(input.into_ref().application().as_handle())
        {
            return false;
        }
        self.storage
            .retire_checkpoint(continuation, state, input, witness)
            .unwrap_or(false)
    }

    pub(crate) fn checkpoint_replay(&self, state: TreeRef) -> Option<(Tree, Tree)> {
        self.storage.checkpoint_replay(state)
    }

    pub(crate) fn restore_checkpoint(&self, state: TreeRef, witness: Tree) -> bool {
        let Some([old, new]) = self.storage.kernel_claim(witness, 0) else {
            return false;
        };
        let Ok(new) = TreeRef::try_from(new) else {
            return false;
        };
        old.same_encoding(state.as_handle())
            && !new.as_handle().same_encoding(state.as_handle())
            && self.storage.restore_checkpoint(state, new).unwrap_or(false)
    }

    #[doc(hidden)]
    pub fn resume_private_application(
        &self,
        thunk: Thunk,
        recovery: Tree,
        evaluated_reply: Tree,
    ) -> Result<Option<Execution<OwnedValue>>, ExecutionError> {
        self.resume_private_observed(thunk, recovery, evaluated_reply, None, None)
    }

    pub(crate) fn resume_private_observed(
        &self,
        thunk: Thunk,
        recovery: Tree,
        evaluated_reply: Tree,
        trace_task: Option<[u8; 32]>,
        on_start: Option<&mut ApplicationObserver<'_>>,
    ) -> Result<Option<OwnedExecution>, ExecutionError> {
        let Some((replay, [limit, continuation, expression])) =
            self.storage.memory().private_application(thunk)
        else {
            return Ok(None);
        };
        let Some([expected, replaced]) = self.storage.kernel_claim(recovery, 0) else {
            return Ok(None);
        };
        if !expected.same_encoding(&replay.into()) || !replaced.same_encoding(&thunk.into()) {
            return Ok(None);
        }
        let Some([input, reply]) = self.storage.kernel_claim(evaluated_reply, 1) else {
            return Ok(None);
        };
        if !input.same_encoding(&expression) || !reply.is_value() {
            return Ok(None);
        }

        let limit = crate::runtime::memory_limit(&self.storage, &[limit])?;
        let continuation =
            Tree::try_from(continuation).map_err(|_| ExecutionError::InvalidApplication)?;
        let fields = self.storage.get_tree(continuation)?;
        let [_, state, _] = fields.as_ref() else {
            return Err(ExecutionError::InvalidApplication);
        };
        let state = TreeRef::try_from(*state).map_err(|_| ExecutionError::InvalidApplication)?;
        let Some((resident, address, author, roots, mut memory)) =
            self.storage.captured(continuation)
        else {
            return Ok(None);
        };
        memory.enforce(true);
        if memory.used().saturating_add(INVOCATION_COST) > limit || memory.set_limit(limit).is_err()
        {
            return Ok(None);
        }
        let owners = roots.iter().cloned().collect();
        let reply = self.own(reply)?;
        let object = Handle::from(replay).object_descriptor();
        let replay_owner = self.own(object.into())?.owner;
        let replay_owners = [replay_owner, self.own(recovery.into())?.owner];
        // This application created both the replay operand and the private capture payload.
        let mut admission_error = None;
        let resumed = unsafe {
            self.storage.memory().replace_application(
                thunk,
                replay,
                recovery,
                replay_owners,
                state,
                || match self
                    .storage
                    .consume_capture(continuation, &resident, &mut memory)
                {
                    Ok(resumed) => resumed,
                    Err(error) => {
                        admission_error = Some(error);
                        None
                    }
                },
            )
        };
        if let Some(error) = admission_error {
            return Err(ExecutionError::Admission(error));
        }
        let Some((mut function, admission, resumed_from)) = resumed else {
            return Ok(None);
        };
        memory
            .charge(INVOCATION_COST)
            .expect("resume has an admission");
        let mut descriptors = DescriptorOwners::default();
        let address = descriptors.write(&mut function, address, reply);
        if let Some(on_start) = on_start {
            on_start(Some(author), resumed_from, &admission);
        }
        let execution = self.storage.resume(
            Invocation {
                runtime_id: self.storage.image_cache_id,
                function: function.apply(pack_reference(address)),
                combination: author,
                application: Some(replay),
                trace_task,
                privileged: false,
                pending: None,
                profiles: Vec::new(),
                memory,
                admission,
                owners,
                descriptors,
            },
            &mut |_| EffectAction::Unhandled,
            &mut None,
            true,
        )?;
        Ok(Some(execution))
    }

    pub(crate) fn think_private_application(
        &self,
        thunk: Thunk,
        recovery: Tree,
        evaluated_reply: Tree,
        trace_task: Option<[u8; 32]>,
        on_start: Option<&mut ApplicationObserver<'_>>,
    ) -> Result<Option<OwnedExecution>, ExecutionError> {
        self.resume_private_observed(thunk, recovery, evaluated_reply, trace_task, on_start)?
            .map(|execution| self.complete_observed(execution, Some(Certification::Think(thunk))))
            .transpose()
    }

    pub fn execute_privileged(&self, combination: Tree) -> Result<Handle, ExecutionError> {
        self.storage.execute(combination, true)
    }
    /// Kernel-handled execution must not receive an application coupon.
    pub fn execute_with_effects(
        &self,
        combination: Tree,
        privileged: bool,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
    ) -> Result<Handle, ExecutionError> {
        self.storage
            .execute_with_effects(combination, privileged, handler)
    }

    pub fn execute_with_coordination(
        &self,
        combination: Tree,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut dyn FnMut(&[u8], &[Handle]) -> CoordinationAction,
    ) -> Result<Handle, ExecutionError> {
        self.storage
            .execute_with_coordination(combination, handler, coordinator)
    }
}

impl FixOnArca<Arc<RepositoryStorage>> {
    pub fn with_saved_claims(storage: Arc<RepositoryStorage>) -> Self {
        let mut runtime = Self::new(storage.clone());
        runtime.saved_claims = Some(storage);
        runtime
    }
}

impl<S: Storage + AsRef<MemoryStorage>> Store<S> {
    fn kernel_claim(&self, coupon: Tree, operation: u64) -> Option<[Handle; 2]> {
        if !coupon.is_tag() {
            return None;
        }
        let [author, claim] = self.get_tree(coupon).ok()?.as_ref().try_into().ok()?;
        if !trust::is_kernel_author(author) {
            return None;
        }
        let claim = TreeRef::try_from(claim).ok()?.object_descriptor();
        let [kind, input, result] = self.get_tree(claim).ok()?.as_ref().try_into().ok()?;
        let expected = Blob::literal(&operation.to_le_bytes()).unwrap();
        kind.same_encoding(&expected.into())
            .then_some([input, result])
    }
    fn own(&self, value: Handle) -> Result<OwnedValue, crate::storage::StorageError> {
        Ok(OwnedValue {
            value,
            owner: self.memory().own(self, value)?,
        })
    }

    fn publish_value(&self, value: OwnedValue) -> Handle {
        if let Some(owner) = value.owner {
            self.memory().publish_owner(value.value, owner);
        }
        value.value
    }

    fn publish_execution(&self, execution: OwnedExecution) -> Execution {
        match execution {
            OwnedExecution::Complete(value) => Execution::Complete(self.publish_value(value)),
            OwnedExecution::Advice { event, suspended } => Execution::Advice { event, suspended },
        }
    }

    fn publish_result(&self, execution: OwnedExecution) -> Handle {
        match self.publish_execution(execution) {
            Execution::Complete(value) => value,
            Execution::Advice { .. } => unreachable!(),
        }
    }

    fn memory_failure(&self, limit: usize) -> OwnedExecution {
        let fields = [
            self.add_blob(b"Fix.memory").into(),
            self.add_blob(&(limit as u64).to_le_bytes()).into(),
        ];
        OwnedExecution::Complete(
            self.own(self.add_tree(&fields).into())
                .expect("memory failure result"),
        )
    }

    fn allocation_failure(
        &self,
        memory: &kernel::memory::Budget,
    ) -> Result<OwnedExecution, ExecutionError> {
        match memory.capacity_failure() {
            Some(error) => Err(ExecutionError::Admission(error)),
            None => Ok(self.memory_failure(memory.limit())),
        }
    }

    fn trap(&self, code: u32) -> OwnedExecution {
        let marker = self.add_blob(b"Wasm.trap");
        let code = self.add_blob(&code.to_le_bytes());
        OwnedExecution::Complete(
            self.own(self.add_tree(&[marker.into(), code.into()]).into())
                .expect("trap result"),
        )
    }

    fn execute(&self, combination: Tree, privileged: bool) -> Result<Handle, ExecutionError> {
        self.execute_with_effects(combination, privileged, &mut |_| EffectAction::Unhandled)
    }

    fn execute_with_effects(
        &self,
        combination: Tree,
        privileged: bool,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
    ) -> Result<Handle, ExecutionError> {
        let owner = self.memory().own(self, combination.into())?;
        self.invoke(
            combination,
            owner,
            InvokeFlags {
                privileged,
                observing: false,
            },
            handler,
            &mut None,
            None,
        )
        .map(|execution| self.publish_result(execution))
    }

    fn execute_with_coordination(
        &self,
        combination: Tree,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut dyn FnMut(&[u8], &[Handle]) -> CoordinationAction,
    ) -> Result<Handle, ExecutionError> {
        let owner = self.memory().own(self, combination.into())?;
        self.invoke(
            combination,
            owner,
            InvokeFlags {
                privileged: true,
                observing: false,
            },
            handler,
            &mut Some(coordinator),
            None,
        )
        .map(|execution| self.publish_result(execution))
    }

    fn invoke(
        &self,
        combination: Tree,
        owner: Option<ObjectOwner>,
        flags: InvokeFlags,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut Option<&mut Coordinator<'_>>,
        on_start: Option<&mut ApplicationObserver<'_>>,
    ) -> Result<OwnedExecution, ExecutionError> {
        let InvokeFlags {
            privileged,
            observing,
        } = flags;
        let input_combination = combination;
        let application = Some(combination.into_ref().application());
        let trace_task = (on_start.is_some() && kernel::host::trace_enabled())
            .then(|| *combination.as_handle().as_bytes());
        let contents = self
            .get_tree(combination)
            .map_err(|_| ExecutionError::InvalidApplication)?;
        let limit = crate::runtime::memory_limit(self, &contents)?;
        let admission = Arc::new(if privileged {
            kernel::memory::Admission::unreserved()
        } else {
            kernel::memory::Admission::new(limit).map_err(ExecutionError::Admission)?
        });
        let mut owners: Vec<_> = owner.into_iter().collect();
        let (function, combination, profiles, memory, resumed_from) = match self
            .callable_target(&contents)?
        {
            CallableTarget::Continuation(tag, payload) => {
                let prepared = self.continuation(tag, payload, &mut owners, |memory| {
                    memory.enforce(!privileged);
                    if memory.set_limit(limit).is_err()
                        || memory.attach(&admission).is_err()
                        || memory.charge(INVOCATION_COST).is_err()
                    {
                        if let Some(error) = memory.capacity_failure() {
                            return Err(ExecutionError::Admission(error));
                        }
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                let Some((mut function, address, author, memory, resumed_from)) = prepared else {
                    return Ok(self.memory_failure(limit));
                };
                let reply = handles::insert(&mut function, address, contents[2]);
                let profiles = if !privileged && self.profile.load(Ordering::Relaxed) {
                    self.application_profile(author).into_iter().collect()
                } else {
                    Vec::new()
                };
                (
                    function.apply(pack_reference(reply)),
                    author,
                    profiles,
                    memory,
                    resumed_from,
                )
            }
            CallableTarget::Runnable(tag, arguments) => {
                let executable = self
                    .trust
                    .runnable(self, tag)
                    .map_err(|_| ExecutionError::InvalidApplication)?;
                let mut memory = kernel::memory::Budget::new(limit);
                memory.enforce(!privileged);
                if memory.attach(&admission).is_err() || memory.charge(INVOCATION_COST).is_err() {
                    return self.allocation_failure(&memory);
                }
                let mut function = self.image(executable)?;
                let root = handles::insert(&mut function, handles::HANDLE_BASE, combination.into());
                let profiles = if !privileged && self.profile.load(Ordering::Relaxed) {
                    alloc::vec![(*executable.as_handle().as_bytes(), arguments)]
                } else {
                    Vec::new()
                };
                (
                    function.apply(pack_reference(root)),
                    combination,
                    profiles,
                    memory,
                    None,
                )
            }
            CallableTarget::Error(tag) => {
                let error = self
                    .canonicalize(tag.into())
                    .map_err(|_| ExecutionError::InvalidApplication)?;
                return Err(ExecutionError::ApplicationError(error));
            }
        };
        if let Some(on_start) = on_start {
            let origin = (!combination
                .as_handle()
                .same_encoding(input_combination.as_handle()))
            .then_some(combination);
            on_start(origin, resumed_from, &admission);
        }
        self.resume(
            Invocation {
                runtime_id: self.image_cache_id,
                function,
                combination,
                application,
                trace_task,
                privileged,
                pending: None,
                profiles,
                memory,
                admission,
                owners,
                descriptors: DescriptorOwners::default(),
            },
            handler,
            coordinator,
            observing,
        )
    }

    fn resume(
        &self,
        invocation: Invocation,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut Option<&mut Coordinator<'_>>,
        observing: bool,
    ) -> Result<OwnedExecution, ExecutionError> {
        if invocation.runtime_id != self.image_cache_id {
            return Err(ExecutionError::InvalidApplication);
        }
        let profiles = invocation.profiles.clone();
        let started = (!profiles.is_empty()).then(kernel::tsc::read);
        let result = self.run(invocation, handler, coordinator, observing);
        if let Some(started) = started {
            let elapsed = kernel::tsc::read().saturating_sub(started).as_nanos() as u64;
            let completed = !matches!(&result, Ok(OwnedExecution::Advice { .. }));
            let mut applications = self.applications.lock();
            for key in profiles {
                let entry = applications.entry(key).or_default();
                entry.0 += u64::from(completed);
                entry.1 += elapsed;
            }
        }
        result
    }

    fn application_profile(&self, combination: Tree) -> Option<([u8; 32], usize)> {
        let fields = self.get_tree(combination).ok()?;
        let mut procedure = *fields.get(1)?;
        let mut arguments = fields.len().saturating_sub(2);
        loop {
            let tree = Tree::try_from(procedure).ok()?;
            let fields = self.get_tree(tree).ok()?;
            procedure = *fields.get(1)?;
            if Blob::try_from(procedure).is_ok() {
                let executable = self.trust.runnable(self, tree).ok()?;
                return Some((*executable.as_handle().as_bytes(), arguments));
            }
            arguments += fields.len().saturating_sub(2);
        }
    }

    fn callable_target(&self, contents: &[Handle]) -> Result<CallableTarget, ExecutionError> {
        let mut procedure = *contents.get(1).ok_or(ExecutionError::InvalidApplication)?;
        let mut arguments = contents.len().saturating_sub(2);
        loop {
            let tree = Tree::try_from(procedure).map_err(|_| ExecutionError::InvalidApplication)?;
            let fields = self
                .get_tree(tree)
                .map_err(|_| ExecutionError::InvalidApplication)?;
            if let Some(payload) = Self::continuation_payload(tree, &fields)? {
                if contents.len() != 3 {
                    return Err(ExecutionError::InvalidApplication);
                }
                return Ok(CallableTarget::Continuation(tree, payload));
            }
            if tree.is_tag()
                && let [_, _, kind] = fields.as_ref()
                && kind.same_encoding(&Blob::literal(b"Error").unwrap().into())
            {
                return Ok(CallableTarget::Error(tree));
            }
            procedure = *fields.get(1).ok_or(ExecutionError::InvalidApplication)?;
            if Blob::try_from(procedure).is_ok() {
                return Ok(CallableTarget::Runnable(tree, arguments));
            }
            arguments += fields.len().saturating_sub(2);
        }
    }

    fn tag(&self, data: ImmutableBytes) -> OwnedValue {
        let (tree, owner) = unsafe { self.memory().add_owned_tree_backing(data) };
        OwnedValue {
            value: self.tag_tree(tree).into(),
            owner,
        }
    }

    fn write_descriptor(
        &self,
        function: &mut Function,
        descriptors: &mut DescriptorOwners,
        address: usize,
        value: Handle,
    ) -> Result<usize, crate::storage::StorageError> {
        Ok(descriptors.write(function, address, self.own(value)?))
    }

    fn update_descriptors(
        &self,
        function: &mut Function,
        changes: &[u8],
        descriptors: &mut DescriptorOwners,
    ) -> Result<(), crate::storage::StorageError> {
        let (slots, rest) = changes.as_chunks::<4>();
        assert!(rest.is_empty());
        for slot in slots {
            let address = handles::descriptor(slot);
            let mut bytes = [0; HANDLE_SIZE];
            let owner = match handles::read(function, address, &mut bytes) {
                0 => None,
                HANDLE_SIZE => self.memory().own(
                    self,
                    unsafe { Handle::parse(bytes) }.expect("invalid handle cell"),
                )?,
                _ => panic!("truncated handle cell"),
            };
            descriptors.replace(address, owner);
        }
        descriptors.displaced.clear();
        Ok(())
    }

    fn run(
        &self,
        invocation: Invocation,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut Option<&mut Coordinator<'_>>,
        observing: bool,
    ) -> Result<OwnedExecution, ExecutionError> {
        let Invocation {
            runtime_id,
            function: mut f,
            combination,
            application,
            trace_task,
            privileged,
            mut pending,
            profiles,
            mut memory,
            admission,
            owners,
            mut descriptors,
        } = invocation;
        let profile = self.profile.load(Ordering::Relaxed);
        let mut execution_trace = trace::Execution::start();
        loop {
            let started = profile.then(kernel::tsc::read);
            let active = execution_trace
                .as_ref()
                .map(|_| kernel::tsc::read().as_nanos() as u64);
            let value = match f.into_inner().force_with_memory(&mut memory) {
                Ok(value) => value,
                Err(_) => return self.allocation_failure(&memory),
            };
            if let Some(active) = active {
                execution_trace.as_mut().unwrap().add_active(active);
            }
            self.record_force(started);
            let Value::Function(g) = value else {
                return Err(ExecutionError::InvalidExecution(
                    "native code returned a non-function",
                ));
            };
            let (effect, mut args) =
                g.into_inner()
                    .into_symbolic()
                    .ok_or(ExecutionError::InvalidExecution(
                        "native code returned a non-symbolic function",
                    ))?;
            let effect: ArcaBlob = effect.try_into().map_err(|_| {
                ExecutionError::InvalidExecution("native call has a non-Blob effect name")
            })?;
            if effect.is_empty()
                && matches!(args.front(), Some(Value::Blob(marker)) if &**marker == b"exception")
                && let Some(Value::Blob(reason)) = args.back()
            {
                let reason = self.add_blob(reason);
                let reason = self
                    .canonicalize_blob(reason)
                    .expect("stored exception Blob");
                return Err(ExecutionError::NativeException(reason));
            }
            if memory.charge(8192).is_err() {
                return self.allocation_failure(&memory);
            }
            let mut temporary = 8192usize;
            if profile {
                self.record_kernel_call(&effect);
            }
            let Some(Value::Function(mut k)) = args.pop_back() else {
                return Err(ExecutionError::InvalidExecution(
                    "native call has no return continuation",
                ));
            };

            let result_address = if matches!(
                &*effect,
                b"create_tag"
                    | b"create_tag_unchecked"
                    | b"get_tree_element"
                    | b"unsound_handle_bytes"
            ) {
                let Some(Value::Word(address)) = args.pop_back() else {
                    panic!("missing result cell")
                };
                address.read() as usize
            } else {
                0
            };
            f = match &*effect {
                b"coordinate" => {
                    let Some(callback) = coordinator.as_mut().filter(|_| privileged) else {
                        return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                    };
                    let Some(Value::Word(reply)) = args.pop_back() else {
                        panic!("missing coordination reply cell")
                    };
                    let Some(Value::Blob(bytes)) = args.pop_back() else {
                        panic!("missing coordination arguments")
                    };
                    let Some(Value::Blob(name)) = args.pop_back() else {
                        panic!("missing coordination name")
                    };
                    if let Some(changes) = args.pop_back() {
                        let changes = ArcaBlob::try_from(changes)
                            .map_err(|_| ExecutionError::InvalidApplication)?;
                        self.update_descriptors(&mut k, &changes, &mut descriptors)?;
                    }
                    let (indices, rest) = bytes.as_chunks::<4>();
                    assert!(rest.is_empty());
                    let arguments = indices
                        .iter()
                        .map(|index| handles::resolve(&mut k, handles::descriptor(index)))
                        .collect::<Vec<_>>();
                    let (status, result) = match callback(&name, &arguments) {
                        CoordinationAction::Resume(status, value) => (status, self.own(value)?),
                        CoordinationAction::ResumeOwned(status, value) => (status, value),
                        CoordinationAction::Stop(value) => {
                            return Ok(OwnedExecution::Complete(self.own(value)?));
                        }
                    };
                    descriptors.write(&mut k, reply.read() as usize, result);
                    k.apply(kernel::prelude::Word::new(status))
                }
                b"advise" => {
                    let Some(Value::Blob(payload)) = args.pop_back() else {
                        panic!("missing advice payload")
                    };
                    let Some(Value::Blob(key)) = args.pop_back() else {
                        panic!("missing advice key")
                    };
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing advised value")
                    };
                    let target = handles::resolve(&mut k, unpack_reference(&value));
                    let function = k.apply(kernel::prelude::Word::new(0));
                    if !observing {
                        report_advice_log(&key, &payload);
                    }
                    let copied = if kernel::memory::ACCOUNTING_ENABLED {
                        fixhandle::accounting::allocation(key.len())
                            .saturating_add(fixhandle::accounting::allocation(payload.len()))
                    } else {
                        0
                    };
                    if memory.charge(copied).is_err() {
                        return self.allocation_failure(&memory);
                    }
                    temporary += copied;
                    let observed_bytes = copied
                        .saturating_mul(2)
                        .saturating_add(crate::storage::OBJECT_METADATA);
                    let delivery_bytes = copied.saturating_add(4 * crate::storage::OBJECT_METADATA);
                    if memory
                        .charge(observed_bytes.saturating_add(delivery_bytes))
                        .is_err()
                    {
                        return self.allocation_failure(&memory);
                    }
                    let observer_memory = memory
                        .retain(observed_bytes)
                        .expect("advice has an admission");
                    let delivery_memory = memory
                        .retain(delivery_bytes)
                        .expect("advice has an admission");
                    if observing {
                        memory.release(temporary);
                        let observer_memory =
                            kernel::memory::ACCOUNTING_ENABLED.then(|| Arc::new(observer_memory));
                        return Ok(OwnedExecution::Advice {
                            event: Advice {
                                target,
                                _target_owner: self.memory().own(self, target)?,
                                key: AdviceBytes {
                                    bytes: Arc::from(&*key),
                                    _memory: observer_memory.clone(),
                                },
                                payload: AdviceBytes {
                                    bytes: Arc::from(&*payload),
                                    _memory: observer_memory,
                                },
                                delivery_memory,
                            },
                            suspended: Suspended {
                                invocation: Invocation {
                                    runtime_id,
                                    function,
                                    combination,
                                    application,
                                    trace_task,
                                    privileged,
                                    pending,
                                    profiles,
                                    memory,
                                    admission,
                                    owners,
                                    descriptors,
                                },
                                certification: None,
                            },
                        });
                    }
                    function
                }
                b"trap" => {
                    let Some(Value::Word(code)) = args.pop_back() else {
                        return Err(ExecutionError::InvalidApplication);
                    };
                    let code = u32::try_from(code.read())
                        .map_err(|_| ExecutionError::InvalidApplication)?;
                    return Ok(self.trap(code));
                }
                b"return" => {
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing result")
                    };
                    return Ok(OwnedExecution::Complete(
                        self.own(handles::resolve(&mut k, unpack_reference(&value)))?,
                    ));
                }
                b"effect" | b"eval" | b"return_cc" | b"call_cc" => {
                    assert!(pending.is_none(), "effect during capture preparation");
                    let Some(Value::Word(reply)) = args.pop_back() else {
                        panic!("missing reply cell")
                    };
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing control argument")
                    };
                    let value = handles::resolve(&mut k, unpack_reference(&value));
                    if &*effect == b"effect" {
                        let result = match handler(value) {
                            EffectAction::Resume(value) => Some(self.own(value)?),
                            EffectAction::ResumeOwned(value) => Some(value),
                            EffectAction::Stop(value) => {
                                return Ok(OwnedExecution::Complete(self.own(value)?));
                            }
                            EffectAction::Unhandled => None,
                        };
                        if let Some(result) = result {
                            let address = descriptors.write(&mut k, reply.read() as usize, result);
                            f = k.apply(pack_reference(address));
                            memory.release(temporary);
                            continue;
                        }
                    }
                    pending = Some((effect, reply.read() as usize, Some(value)));
                    k.apply(kernel::prelude::Null::new())
                }
                b"get_cc" => {
                    assert!(pending.is_none(), "effect during capture preparation");
                    let Some(Value::Word(reply)) = args.pop_back() else {
                        panic!("missing reply cell")
                    };
                    pending = Some((effect, reply.read() as usize, None));
                    k.apply(kernel::prelude::Null::new())
                }
                b"capture" => {
                    let (effect, reply, value) = pending.take().expect("unexpected capture");
                    let Some(Value::Tuple(attachments)) = args.pop_back() else {
                        panic!("missing attachments")
                    };
                    let Some(Value::Word(used)) = args.pop_back() else {
                        panic!("missing handle count")
                    };
                    descriptors.truncate(handles::HANDLE_BASE + used.read() as usize);

                    memory.release(temporary);
                    let Some(Value::Word(_)) = args.pop_back() else {
                        panic!("missing capture allowance")
                    };
                    let resumed = value.is_none().then(|| {
                        k.inner_mut().arca_mut().unwrap().share_page_tables();
                        k.clone()
                    });
                    let Some(continuation) = self.capture(
                        continuation::Frame {
                            function: k,
                            used: used.read() as usize,
                            reply,
                            attachments,
                            combination,
                        },
                        &mut memory,
                        &*effect == b"eval",
                        resumed.is_some(),
                        if &*effect == b"return_cc" {
                            application
                        } else {
                            None
                        },
                        trace_task,
                    )?
                    else {
                        return self.allocation_failure(&memory);
                    };
                    let Some(value) = value else {
                        let mut resumed = resumed.unwrap();
                        let continuation = self.own(continuation.into())?;
                        let address = descriptors.write(&mut resumed, reply, continuation);
                        f = resumed.apply(pack_reference(address));
                        continue;
                    };
                    if &*effect == b"eval" {
                        if kernel::host::trace_enabled() {
                            kernel::host::os::report_scheduler_trace(
                                common::protocol::control::EvaluationStatus::EvaluationRequested {
                                    input: *value.as_bytes(),
                                    application: *combination.as_handle().as_bytes(),
                                },
                            );
                        }
                        let metadata = Blob::literal(&(memory.limit() as u64).to_le_bytes())
                            .unwrap()
                            .into();
                        // The continuation and state have no other outward handle.
                        let thunk = unsafe {
                            self.memory().add_application_definition(
                                &[metadata, continuation.into(), value],
                                application,
                            )
                        };
                        return Ok(OwnedExecution::Complete(self.own(thunk.into())?));
                    }
                    return if &*effect != b"call_cc" {
                        Ok(OwnedExecution::Complete(self.own(
                            self.add_tree(&[value, continuation.into()]).into(),
                        )?))
                    } else {
                        let metadata = Blob::literal(&(memory.limit() as u64).to_le_bytes())
                            .unwrap()
                            .into();
                        let combination = self.add_tree(&[metadata, value, continuation.into()]);
                        drop(memory);
                        drop(admission);
                        let owner = self.memory().own(self, combination.into())?;
                        let mut execution = self.invoke(
                            combination,
                            owner,
                            InvokeFlags {
                                privileged,
                                observing,
                            },
                            handler,
                            coordinator,
                            None,
                        )?;
                        if let OwnedExecution::Advice { suspended, .. } = &mut execution {
                            suspended.invocation.profiles.extend(profiles);
                        }
                        Ok(execution)
                    };
                }
                b"lift" => {
                    let slots: ArcaBlob = args.pop_back().unwrap().try_into().unwrap();
                    let objects: Tuple = args.pop_back().unwrap().try_into().unwrap();
                    let total = if kernel::memory::ACCOUNTING_ENABLED {
                        objects
                            .inner()
                            .iter()
                            .map(|record| {
                                let Value::Tuple(record) = record else {
                                    panic!("invalid local object")
                                };
                                let Value::Word(bytes) = &record.inner()[2] else {
                                    panic!("missing object length")
                                };
                                fixhandle::accounting::object(bytes.read() as usize)
                            })
                            .fold(0usize, usize::saturating_add)
                    } else {
                        0
                    };
                    let retained =
                        self.lift(&mut k, objects, &slots, &mut memory, &mut descriptors)?;
                    memory.release(total.saturating_sub(retained));
                    k.apply(kernel::prelude::Word::new(0))
                }
                b"is_privileged" => {
                    let started = profile.then(kernel::tsc::read);
                    let result = k.apply(kernel::prelude::Word::new(privileged as u64));
                    self.record_call_time(b"is_privileged", started);
                    result
                }
                b"is_trusted_tagger" => {
                    let allowed = privileged && self.trust.is_tagger(self, combination)?;
                    k.apply(kernel::prelude::Word::new(allowed as u64))
                }
                b"create_tag_unchecked" => {
                    if !privileged || !self.trust.is_tagger(self, combination)? {
                        return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                    }
                    let Some(Value::Blob(reference)) = args.pop_back() else {
                        panic!("missing tag fields")
                    };
                    let tree =
                        Tree::try_from(handles::resolve(&mut k, unpack_reference(&reference)))
                            .expect("tag fields must be a Tree Object");
                    assert!(!tree.is_empty(), "missing tag author");
                    let tag = self.tag(self.get_tree_backing(tree)?);
                    let address = descriptors.write(&mut k, result_address, tag);
                    k.apply(pack_reference(address))
                }
                b"unsound_handle_bytes" => {
                    let started = profile.then(kernel::tsc::read);
                    if !privileged {
                        return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                    }
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing handle")
                    };
                    let value = handles::resolve(&mut k, unpack_reference(&value));
                    let bytes = self.add_blob(value.as_bytes());
                    let result = self.write_descriptor(
                        &mut k,
                        &mut descriptors,
                        result_address,
                        bytes.into(),
                    )?;
                    let result = k.apply(pack_reference(result));
                    self.record_call_time(b"unsound_handle_bytes", started);
                    result
                }
                b"equals" => {
                    let Some(Value::Blob(rhs)) = args.pop_back() else {
                        panic!()
                    };
                    let Some(Value::Blob(lhs)) = args.pop_back() else {
                        panic!()
                    };
                    let equal = self.equals(
                        handles::resolve(&mut k, unpack_reference(&lhs)),
                        handles::resolve(&mut k, unpack_reference(&rhs)),
                    )?;
                    k.apply(kernel::prelude::Word::new(equal as u64))
                }
                b"create_tag" => {
                    let Some(Value::Blob(reference)) = args.pop_back() else {
                        panic!("missing tag fields")
                    };
                    let tree =
                        Tree::try_from(handles::resolve(&mut k, unpack_reference(&reference)))
                            .expect("tag fields must be a Tree Object");
                    assert!(!tree.is_empty(), "missing tag author");
                    let data = self.get_tree_backing(tree).unwrap();
                    let author = handles::read_backing(&data, 0);
                    if !trust::is_author(self, combination, author)? {
                        return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                    }
                    let tag = self.tag(data);
                    let address = descriptors.write(&mut k, result_address, tag);
                    k.apply(pack_reference(address))
                }
                b"read_blob" => {
                    use kernel::prelude::{Entry, Word};

                    let Some(Value::Word(length)) = args.pop_back() else {
                        panic!("missing Blob read length")
                    };
                    let Some(Value::Word(destination)) = args.pop_back() else {
                        panic!("missing Blob read destination")
                    };
                    let Some(Value::Word(offset)) = args.pop_back() else {
                        panic!("missing Blob read offset")
                    };
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing Blob handle")
                    };
                    let name = Blob::try_from(handles::resolve(&mut k, unpack_reference(&value)))
                        .expect("expected Blob Object");
                    if kernel::memory::ACCOUNTING_ENABLED {
                        let cost = fixhandle::accounting::allocation(length.read() as usize);
                        if memory.charge(cost).is_err() {
                            return self.allocation_failure(&memory);
                        }
                        temporary = temporary.saturating_add(cost);
                    }
                    let backing = self.get_blob_backing(name)?;
                    let mut offset = offset.read() as usize;
                    let mut destination = destination.read() as usize;
                    let length = length.read() as usize;
                    assert!(offset <= backing.len() && length <= backing.len() - offset);
                    assert!(destination <= 1 << 32 && length <= (1 << 32) - destination);
                    let mut remaining = length;
                    while remaining != 0 {
                        let (source, position) = backing.page(offset);
                        let count = remaining
                            .min(source.len() - position)
                            .min(4096 - destination % 4096);
                        let arca = k.inner_mut().arca_mut().unwrap();
                        let written = source.with_ref(|bytes| {
                            arca.write_unique(destination, &bytes[position..position + count])
                        });
                        if written != count {
                            let mappings = arca.mappings_mut();
                            let base = destination & !4095;
                            let Entry::RWPage(mut page) = mappings.unmap(base).unwrap() else {
                                panic!("Blob read destination is not writable")
                            };
                            assert_eq!(page.len(), 4096);
                            source.with_ref(|bytes| {
                                assert_eq!(
                                    page.write(
                                        destination % 4096,
                                        &bytes[position..position + count]
                                    ),
                                    count
                                );
                            });
                            assert!(mappings.map(base, Entry::RWPage(page)).is_ok());
                        }
                        offset += count;
                        destination += count;
                        remaining -= count;
                    }
                    k.apply(Word::new(length as u64))
                }
                b"get_blob" => {
                    let Some(Value::Blob(b)) = args.pop_back() else {
                        panic!()
                    };
                    let name = Blob::try_from(handles::resolve(&mut k, unpack_reference(&b)))
                        .expect("expected blob object");
                    k.apply(self.get_blob_backing(name).unwrap().attachment())
                }
                b"get_tree_element" => {
                    let started = profile.then(kernel::tsc::read);
                    let Some(Value::Word(index)) = args.pop_back() else {
                        panic!("missing Tree index")
                    };
                    let Some(Value::Blob(value)) = args.pop_back() else {
                        panic!("missing Tree handle")
                    };
                    let tree = Tree::try_from(handles::resolve(&mut k, unpack_reference(&value)))
                        .expect("expected Tree Object");
                    if memory.charge(4096).is_err() {
                        return self.allocation_failure(&memory);
                    }
                    temporary += 4096;
                    let index = index.read() as usize;
                    assert!(index < tree.len(), "Tree index out of bounds");
                    let backing = match self.get_tree_backing(tree) {
                        Ok(backing) => backing,
                        Err(crate::storage::StorageError::OpaqueContinuation) => {
                            return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let child = handles::read_backing(&backing, index);
                    if coordinator.is_some() {
                        self.write_descriptor(&mut k, &mut descriptors, result_address, child)?;
                    } else {
                        handles::insert(&mut k, result_address, child);
                    }
                    let result = k.apply(pack_reference(result_address));
                    self.record_call_time(b"get_tree_element", started);
                    result
                }
                b"get_tree_elements" => {
                    let started = profile.then(kernel::tsc::read);
                    let Some(Value::Blob(destinations)) = args.pop_back() else {
                        panic!("missing Tree destinations");
                    };
                    let Some(Value::Word(offset)) = args.pop_back() else {
                        panic!("missing Tree offset");
                    };
                    let Some(Value::Blob(source)) = args.pop_back() else {
                        panic!("missing Tree handle");
                    };
                    if kernel::memory::ACCOUNTING_ENABLED {
                        let cost = 4096 + fixhandle::accounting::allocation(destinations.len());
                        if memory.charge(cost).is_err() {
                            return self.allocation_failure(&memory);
                        }
                        temporary += cost;
                    }
                    let tree = Tree::try_from(handles::resolve(&mut k, unpack_reference(&source)))
                        .expect("expected Tree Object");
                    let offset = offset.read() as usize;
                    let (cells, remainder) = destinations.as_chunks::<4>();
                    assert!(remainder.is_empty());
                    assert!(offset <= tree.len() && cells.len() <= tree.len() - offset);
                    let backing = match self.get_tree_backing(tree) {
                        Ok(backing) => backing,
                        Err(crate::storage::StorageError::OpaqueContinuation) => {
                            return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                        }
                        Err(error) => return Err(error.into()),
                    };
                    for (index, cell) in cells.iter().enumerate() {
                        let child = handles::read_backing(&backing, offset + index);
                        handles::insert(&mut k, handles::descriptor(cell), child);
                    }
                    self.record_call_time(b"get_tree_element", started);
                    k.apply(kernel::prelude::Word::new(0))
                }
                b"get_tree" => {
                    let started = profile.then(kernel::tsc::read);
                    let Some(Value::Blob(reference)) = args.pop_back() else {
                        panic!("expected Tree reference")
                    };
                    let name =
                        Tree::try_from(handles::resolve(&mut k, unpack_reference(&reference)))
                            .expect("expected tree object");
                    let backing = match self.get_tree_backing(name) {
                        Ok(backing) => backing,
                        Err(crate::storage::StorageError::OpaqueContinuation) => {
                            return Ok(self.trap(WASM_TRAP_UNREACHABLE));
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let result = k.apply(backing.attachment());
                    self.record_call_time(b"get_tree", started);
                    result
                }
                _ => {
                    todo!("handle effect {:?}", &*effect);
                }
            };

            memory.release(temporary);
        }
    }
}

pub(crate) fn eviction_target(value: Handle) -> Option<Blob> {
    let object = match value.view() {
        HandleView::Object(object) => *object,
        HandleView::Ref(reference) => reference.object_descriptor(),
        _ => return None,
    };
    Blob::try_from(Handle::from(object)).ok()
}

fn pack_reference(address: usize) -> ArcaBlob {
    ArcaBlob::new((address as u64).to_le_bytes())
}

fn unpack_reference(blob: &ArcaBlob) -> usize {
    assert_eq!(blob.len(), 8, "invalid handle reference length");
    let mut bytes = [0; 8];
    assert_eq!(blob.read(0, &mut bytes), bytes.len());
    handles::reference(&bytes)
}
