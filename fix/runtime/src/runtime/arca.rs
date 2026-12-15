extern crate alloc;

use crate::handle::*;
use crate::runtime::{ExecutionError, Runtime};
use crate::storage::memory::{MemoryStorage, ObjectOwner};
use crate::storage::repository::RepositoryStorage;
use crate::storage::{ImmutableBytes, Storage};
use alloc::{collections::BTreeMap, sync::Arc};
use common::protocol::control::{EvaluationPhase, EvaluationStep};
use fix::Memoization;
mod checkpoint;
mod continuation;
mod handles;
mod images;
mod locals;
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

/// What a combination applies.
enum Callable {
    Continuation(Function, usize, Tree, kernel::memory::Budget),
    Runnable(Blob, usize),
}

pub struct Advice {
    pub target: Handle,
    _target_owner: Option<ObjectOwner>,
    pub key: AdviceBytes,
    pub payload: AdviceBytes,
    pub(crate) delivery_memory: kernel::memory::FreeMemory,
}

#[derive(Clone, Debug)]
pub struct AdviceBytes {
    bytes: Arc<[u8]>,
    _memory: Arc<kernel::memory::FreeMemory>,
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

pub struct Suspended {
    invocation: Invocation,
    application: Option<Tree>,
}

struct Invocation {
    runtime_id: usize,
    function: Function,
    combination: Tree,
    privileged: bool,
    pending: Option<(ArcaBlob, usize, Handle)>,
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
    memoization: Option<Arc<RepositoryStorage>>,
    pub(crate) memoize: Memoization,
}

const WASM_TRAP_UNREACHABLE: u32 = 5;

type Coordinator<'a> = dyn FnMut(&[u8], &[Handle]) -> CoordinationAction + 'a;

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
        if self.memoization.is_some() {
            let contents = self.storage.get_tree(combination)?;
            crate::runtime::memory_limit(&self.storage, &contents)?;
            let apply = self.storage.add_blob(&2u64.to_le_bytes());
            for coupon in self
                .cached_claims(&[apply.into(), combination.into()])
                .unwrap()
            {
                let fields = self.storage.get_tree(coupon).unwrap();
                if fields.len() == 2 && trust::is_kernel_author(fields[0]) {
                    return Ok(coupon);
                }
            }
        }
        let result = self.storage.execute(combination, false)?;
        let coupon = self.storage.certificate(2, combination.into(), result);
        if self.memoization.is_some() {
            self.index_claim(coupon.into()).unwrap();
        }
        Ok(coupon)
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

    pub(crate) fn capture_count(&self) -> usize {
        self.storage.capture_count()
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

    pub(crate) fn persists_coupon(&self, recommendation: u64) -> bool {
        match self.memoize {
            Memoization::Always => true,
            Memoization::Never => false,
            Memoization::Auto => recommendation != 0,
        }
    }

    pub(crate) fn cached_claims(&self, prefix: &[Handle]) -> Result<Vec<Tree>, &'static str> {
        self.claims(prefix, None)
    }

    pub fn cached_claims_in(
        &self,
        prefix: &[Handle],
        saved: &SavedClaims,
    ) -> Result<Vec<Tree>, &'static str> {
        self.claims(prefix, Some(saved))
    }

    fn claims(
        &self,
        prefix: &[Handle],
        saved: Option<&SavedClaims>,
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
        if let Some(cache) = &self.memoization {
            if !operation.is_canonical() {
                return Ok(coupons);
            }
            let prefix = [*operation, canonical];
            let stored = match saved {
                Some(saved) => saved.get(cache.repository(), &prefix)?,
                None => cache
                    .repository()
                    .claims(&prefix)
                    .map_err(|_| "could not read saved claims")?,
            };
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
            memoization: None,
            memoize: Memoization::Auto,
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

    pub(crate) fn keep_memory(&self, memory: kernel::memory::FreeMemory) {
        self.storage.memory().keep_memory(memory);
    }

    pub fn trusts_tagger(&self, callable: Tree) -> Result<bool, trust::TrustError> {
        self.storage.trust.is_tagger(&self.storage, callable)
    }

    /// Runs an application or privileged callable, yielding each advice event to the caller.
    /// Applications complete with an Apply coupon; privileged calls return their raw result.
    /// Resuming never supplies scheduler data to the application.
    pub fn execute_observed(
        &self,
        combination: Tree,
        privileged: bool,
    ) -> Result<Execution, ExecutionError> {
        self.observe(combination, privileged, !privileged)
            .map(|execution| self.storage.publish_execution(execution))
    }

    /// Run an ordinary application with advice delivery and no Apply coupon.
    pub fn run_observed(&self, combination: Tree) -> Result<Execution, ExecutionError> {
        self.observe(combination, false, false)
            .map(|execution| self.storage.publish_execution(execution))
    }

    pub(crate) fn observe(
        &self,
        combination: Tree,
        privileged: bool,
        certify: bool,
    ) -> Result<OwnedExecution, ExecutionError> {
        let owner = self
            .storage
            .memory()
            .own(&self.storage, combination.into())?;
        self.observe_with_owner(combination, owner, privileged, certify)
    }

    pub(crate) fn with_owned_observation<T>(
        &self,
        application: OwnedValue,
        privileged: bool,
        certify: bool,
        complete: impl FnOnce(Result<OwnedExecution, ExecutionError>) -> T,
    ) -> T {
        let execution = Tree::try_from(application.handle())
            .map_err(|_| ExecutionError::InvalidApplication)
            .and_then(|combination| {
                self.observe_with_owner(combination, None, privileged, certify)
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
            privileged,
            &mut |_| EffectAction::Unhandled,
            &mut None,
            true,
        )?;
        self.complete_observed(execution, certify.then_some(combination))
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
        self.complete_observed(execution, suspended.application)
    }

    pub(crate) fn own(&self, value: Handle) -> Result<OwnedValue, crate::storage::StorageError> {
        self.storage.own(value)
    }

    pub(crate) fn publish(&self, value: Handle) -> Result<Handle, crate::storage::StorageError> {
        self.own(value)
            .map(|value| self.storage.publish_value(value))
    }

    pub(crate) fn owned_tree(&self, values: &[Handle]) -> OwnedValue {
        let (tree, owner) = self.storage.memory().add_owned_tree(values);
        OwnedValue {
            value: tree.into(),
            owner,
        }
    }

    fn complete_observed(
        &self,
        execution: OwnedExecution,
        application: Option<Tree>,
    ) -> Result<OwnedExecution, ExecutionError> {
        Ok(match execution {
            OwnedExecution::Complete(value) => {
                let value = if let Some(combination) = application {
                    let coupon = self
                        .storage
                        .certificate(2, combination.into(), value.handle());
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
                suspended.application = application;
                OwnedExecution::Advice { event, suspended }
            }
        })
    }

    /// Runs outside deterministic Fix semantics and must not receive an application coupon.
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
    pub fn memoized(storage: Arc<RepositoryStorage>, mode: Memoization) -> Self {
        let mut runtime = Self::new(storage.clone());
        if mode != Memoization::Never {
            runtime.memoization = Some(storage);
        }
        runtime.memoize = mode;
        runtime
    }
}

impl<S: Storage + AsRef<MemoryStorage>> Store<S> {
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
        self.invoke(combination, owner, privileged, handler, &mut None, false)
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
            true,
            handler,
            &mut Some(coordinator),
            false,
        )
        .map(|execution| self.publish_result(execution))
    }

    fn invoke(
        &self,
        combination: Tree,
        owner: Option<ObjectOwner>,
        privileged: bool,
        handler: &mut dyn FnMut(Handle) -> EffectAction,
        coordinator: &mut Option<&mut Coordinator<'_>>,
        observing: bool,
    ) -> Result<OwnedExecution, ExecutionError> {
        let contents = self.get_tree(combination)?;
        let limit = crate::runtime::memory_limit(self, &contents)?;
        let admission = Arc::new(if privileged {
            kernel::memory::Admission::unreserved()
        } else {
            kernel::memory::Admission::new(limit).map_err(ExecutionError::Admission)?
        });
        let mut owners: Vec<_> = owner.into_iter().collect();
        let (function, combination, profiles, mut memory) = match self
            .callable(&contents, &mut owners)?
        {
            Callable::Continuation(mut function, address, author, mut memory) => {
                memory.enforce(!privileged);
                if memory.set_limit(limit).is_err() {
                    return Ok(self.memory_failure(limit));
                }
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
                )
            }
            Callable::Runnable(executable, arguments) => {
                let mut function = self.image(executable)?;
                let root = handles::insert(&mut function, handles::HANDLE_BASE, combination.into());
                let profiles = if !privileged && self.profile.load(Ordering::Relaxed) {
                    alloc::vec![(*executable.as_handle().as_bytes(), arguments)]
                } else {
                    Vec::new()
                };
                let function = function.apply(pack_reference(root));
                let mut memory = kernel::memory::Budget::new(limit);
                memory.enforce(!privileged);
                (function, combination, profiles, memory)
            }
        };
        if memory.attach(admission.clone()).is_err() || memory.charge(INVOCATION_COST).is_err() {
            return self.allocation_failure(&memory);
        }
        self.resume(
            Invocation {
                runtime_id: self.image_cache_id,
                function,
                combination,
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

    /// What `contents`, a combination, applies: a continuation taking one reply, or a
    /// trusted Runnable found by following the first element of each Tree.
    fn callable(
        &self,
        contents: &[Handle],
        owners: &mut Vec<ObjectOwner>,
    ) -> Result<Callable, ExecutionError> {
        let mut procedure = *contents.get(1).ok_or(ExecutionError::InvalidApplication)?;
        let mut arguments = contents.len().saturating_sub(2);
        loop {
            let tree = Tree::try_from(procedure).map_err(|_| ExecutionError::InvalidApplication)?;
            if let Some((function, address, author, memory)) = self.continuation(tree, owners)? {
                if contents.len() != 3 {
                    return Err(ExecutionError::InvalidApplication);
                }
                return Ok(Callable::Continuation(function, address, author, memory));
            }
            let fields = self
                .get_tree(tree)
                .map_err(|_| ExecutionError::InvalidApplication)?;
            procedure = *fields.get(1).ok_or(ExecutionError::InvalidApplication)?;
            if Blob::try_from(procedure).is_ok() {
                return Ok(Callable::Runnable(
                    self.trust.runnable(self, tree)?,
                    arguments,
                ));
            }
            arguments += fields.len().saturating_sub(2);
        }
    }

    fn tag(&self, data: ImmutableBytes) -> OwnedValue {
        let (tree, owner) = unsafe { self.memory().add_owned_tree_backing(data) };
        OwnedValue {
            value: tree.tag_descriptor().into(),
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
            let address = handles::HANDLE_BASE + u32::from_le_bytes(*slot) as usize * HANDLE_SIZE;
            let value = handles::resolve(function, address);
            descriptors.replace(address, self.memory().own(self, value)?);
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
            privileged,
            mut pending,
            profiles,
            mut memory,
            admission,
            owners,
            mut descriptors,
        } = invocation;
        let profile = self.profile.load(Ordering::Relaxed);
        loop {
            let started = profile.then(kernel::tsc::read);
            let value = match f.into_inner().force_with_memory(&mut memory) {
                Ok(value) => value,
                Err(_) => return self.allocation_failure(&memory),
            };
            self.record_force(started);
            let Value::Function(g) = value else {
                return Err(ExecutionError::InvalidApplication);
            };
            let (effect, mut args) = g
                .into_inner()
                .into_symbolic()
                .ok_or(ExecutionError::InvalidApplication)?;
            let effect: ArcaBlob = effect
                .try_into()
                .map_err(|_| ExecutionError::InvalidApplication)?;
            if memory.charge(8192).is_err() {
                return self.allocation_failure(&memory);
            }
            let mut temporary = 8192usize;
            if profile {
                self.record_kernel_call(&effect);
            }
            let Some(Value::Function(mut k)) = args.pop_back() else {
                return Err(ExecutionError::InvalidApplication);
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
                b"coordinate" | b"coordinate_handles" => {
                    let callback = coordinator
                        .as_mut()
                        .expect("scheduler coordination requires scheduler mode");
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
                    let arguments = if &*effect == b"coordinate_handles" {
                        assert_eq!(bytes.len() % 8, 0);
                        bytes
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|bytes| handles::resolve(&mut k, handles::reference(bytes)))
                            .collect::<Vec<_>>()
                    } else {
                        let tree =
                            Tree::try_from(handles::resolve(&mut k, unpack_reference(&bytes)))
                                .expect("coordination arguments must be a Tree Object");
                        self.get_tree(tree).unwrap().to_vec()
                    };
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
                    if !observing && &*key == b"fix::log" && !payload.is_empty() {
                        kernel::host::os::evaluation_step(EvaluationStep {
                            node: None,
                            sequence: 0,
                            location: alloc::vec::Vec::new(),
                            task: Default::default(),
                            phase: EvaluationPhase::Log(
                                alloc::string::String::from_utf8_lossy(&payload).into_owned(),
                            ),
                        });
                    }
                    let copied = fixhandle::accounting::allocation(key.len())
                        .saturating_add(fixhandle::accounting::allocation(payload.len()));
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
                    if observing {
                        memory.release(temporary);
                        let observer_memory = Arc::new(
                            memory
                                .retain(observed_bytes)
                                .expect("advice has an admission"),
                        );
                        let delivery_memory = memory
                            .retain(delivery_bytes)
                            .expect("advice has an admission");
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
                                    privileged,
                                    pending,
                                    profiles,
                                    memory,
                                    admission,
                                    owners,
                                    descriptors,
                                },
                                application: None,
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
                    pending = Some((effect, reply.read() as usize, value));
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

                    memory.release(temporary);
                    let Some(Value::Word(allowance)) = args.pop_back() else {
                        panic!("missing capture allowance")
                    };
                    let metadata = fixhandle::accounting::BUDGET;
                    if memory.charge(metadata).is_err() {
                        return self.allocation_failure(&memory);
                    }
                    let retained = allowance.read() as usize;
                    if memory.charge(retained - metadata).is_err() {
                        return self.allocation_failure(&memory);
                    }
                    let mut captured_memory = memory.clone();
                    captured_memory.release(retained + INVOCATION_COST);
                    let continuation = self.capture(
                        k,
                        used.read() as usize,
                        reply,
                        attachments,
                        combination,
                        captured_memory,
                    );
                    if let Some(memory) = memory.retain(retained) {
                        self.memory().keep_memory(memory);
                    }
                    if &*effect == b"eval" {
                        let metadata = Blob::literal(&(memory.limit() as u64).to_le_bytes())
                            .unwrap()
                            .into();
                        return Ok(OwnedExecution::Complete(
                            self.own(
                                self.add_tree(&[metadata, continuation.into(), value])
                                    .into_ref()
                                    .application()
                                    .into(),
                            )?,
                        ));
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
                        let owner = self.memory().own(self, combination.into())?;
                        let mut execution = self.invoke(
                            combination,
                            owner,
                            privileged,
                            handler,
                            coordinator,
                            observing,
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
                    let total = objects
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
                        .fold(0usize, usize::saturating_add);
                    let retained = self.lift(&mut k, objects, &slots, &memory, &mut descriptors)?;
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
                    if memory
                        .charge(fixhandle::accounting::allocation(length.read() as usize))
                        .is_err()
                    {
                        return self.allocation_failure(&memory);
                    }
                    temporary = temporary
                        .saturating_add(fixhandle::accounting::allocation(length.read() as usize));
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
                        let mappings = k.inner_mut().arca_mut().unwrap().mappings_mut();
                        let base = destination & !4095;
                        let Entry::RWPage(mut page) = mappings.unmap(base).unwrap() else {
                            panic!("Blob read destination is not writable")
                        };
                        assert_eq!(page.len(), 4096);
                        source.with_ref(|bytes| {
                            assert_eq!(
                                page.write(destination % 4096, &bytes[position..position + count]),
                                count
                            );
                        });
                        assert!(mappings.map(base, Entry::RWPage(page)).is_ok());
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
                    if memory
                        .charge(fixhandle::accounting::mapping(name.len()))
                        .is_err()
                    {
                        return self.allocation_failure(&memory);
                    }
                    temporary =
                        temporary.saturating_add(fixhandle::accounting::mapping(name.len()));
                    k.apply(self.get_blob_backing(name)?.attachment())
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
                    let child = handles::read_backing(&self.get_tree_backing(tree).unwrap(), index);
                    if coordinator.is_some() {
                        self.write_descriptor(&mut k, &mut descriptors, result_address, child)?;
                    } else {
                        handles::insert(&mut k, result_address, child);
                    }
                    let result = k.apply(pack_reference(result_address));
                    self.record_call_time(b"get_tree_element", started);
                    result
                }
                b"get_tree" => {
                    let started = profile.then(kernel::tsc::read);
                    let Some(Value::Blob(reference)) = args.pop_back() else {
                        panic!("expected Tree reference")
                    };
                    let name =
                        Tree::try_from(handles::resolve(&mut k, unpack_reference(&reference)))
                            .expect("expected tree object");
                    if memory
                        .charge(fixhandle::accounting::mapping(
                            (name.len()).saturating_mul(32),
                        ))
                        .is_err()
                    {
                        return self.allocation_failure(&memory);
                    }
                    temporary = temporary.saturating_add(fixhandle::accounting::mapping(
                        (name.len()).saturating_mul(32),
                    ));
                    let backing = self.get_tree_backing(name).unwrap();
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
