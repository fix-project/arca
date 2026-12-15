use super::*;
use crate::storage::{CanonicalHandle, ImmutableBytes, StorageError};
use kernel::kthread::KMutex;
use kernel::prelude::{Arc, Box, Weak};

pub(super) type Resident = Arc<KMutex<Option<Function>>>;
pub(super) type Captured<R = Arc<[ObjectOwner]>> = (
    Arc<KMutex<Option<CapturedFrame>>>,
    usize,
    Tree,
    R,
    kernel::memory::Budget,
);

#[derive(Debug)]
pub(super) struct CapturedFrame {
    function: Function,
    credit: kernel::memory::FreeMemory,
}
type Resumable = (
    Function,
    usize,
    Tree,
    kernel::memory::Budget,
    Option<[u8; 32]>,
);

type ResumedCapture = (Function, Arc<kernel::memory::Admission>, Option<[u8; 32]>);

pub(super) struct Frame {
    pub function: Function,
    pub used: usize,
    pub reply: usize,
    pub attachments: Tuple,
    pub combination: Tree,
}

#[derive(Debug)]
struct CaptureEntry {
    state: Captured<Weak<[ObjectOwner]>>,
    issued_clone: bool,
    producer: Option<Thunk>,
    trace_task: Option<[u8; 32]>,
}

enum AttachmentBacking {
    Stored(Handle),
    Captured(ImmutableBytes),
}

struct Recovery {
    input: Tree,
    witness: Tree,
    _owners: [Option<ObjectOwner>; 2],
}

impl core::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Recovery")
            .field("input", &self.input)
            .field("witness", &self.witness)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) struct Store<S> {
    inner: S,
    pub(super) profile: core::sync::atomic::AtomicBool,
    pub(super) trust: trust::Trust,
    pub(super) image_cache_id: usize,
    pub(super) images: KMutex<hashbrown::HashMap<[u8; 32], Resident>>,
    pub(super) applications: KMutex<hashbrown::HashMap<ProfileKey, ProfileTiming>>,
    continuations: KMutex<hashbrown::HashMap<[u8; 32], CaptureEntry>>,
    recoveries: KMutex<hashbrown::HashMap<[u8; 32], Recovery>>,
    captures: AtomicUsize,
    capture_backing: AtomicUsize,
    reclaimed_captures: AtomicUsize,
    elf_loads: AtomicUsize,
    elf_load_ns: core::sync::atomic::AtomicU64,
    kernel_calls: AtomicUsize,
    tree_gets: AtomicUsize,
    handle_reads: AtomicUsize,
    privilege_checks: AtomicUsize,
    force_ns: core::sync::atomic::AtomicU64,
    tree_get_ns: core::sync::atomic::AtomicU64,
    handle_read_ns: core::sync::atomic::AtomicU64,
    privilege_ns: core::sync::atomic::AtomicU64,
    attach_tree_ns: core::sync::atomic::AtomicU64,
    lifts: AtomicUsize,
    blob_reads: AtomicUsize,
    effects: AtomicUsize,
    returns: AtomicUsize,
    blob_gets: AtomicUsize,
}

impl<S: Storage + AsRef<MemoryStorage>> Store<S> {
    pub(super) fn memory(&self) -> &MemoryStorage {
        self.inner.as_ref()
    }

    pub(super) fn new(inner: S) -> Self {
        Self {
            inner,
            profile: core::sync::atomic::AtomicBool::new(false),
            applications: KMutex::new(hashbrown::HashMap::new()),
            images: KMutex::new(hashbrown::HashMap::new()),
            trust: trust::Trust::default(),
            image_cache_id: {
                static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
                NEXT_ID
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                    .expect("runtime identity exhausted")
            },
            continuations: KMutex::new(hashbrown::HashMap::new()),
            recoveries: KMutex::new(hashbrown::HashMap::new()),
            captures: AtomicUsize::new(0),
            capture_backing: AtomicUsize::new(0),
            reclaimed_captures: AtomicUsize::new(0),
            elf_loads: AtomicUsize::new(0),
            elf_load_ns: core::sync::atomic::AtomicU64::new(0),
            kernel_calls: AtomicUsize::new(0),
            tree_gets: AtomicUsize::new(0),
            handle_reads: AtomicUsize::new(0),
            privilege_checks: AtomicUsize::new(0),
            force_ns: core::sync::atomic::AtomicU64::new(0),
            tree_get_ns: core::sync::atomic::AtomicU64::new(0),
            handle_read_ns: core::sync::atomic::AtomicU64::new(0),
            privilege_ns: core::sync::atomic::AtomicU64::new(0),
            attach_tree_ns: core::sync::atomic::AtomicU64::new(0),
            lifts: AtomicUsize::new(0),
            blob_reads: AtomicUsize::new(0),
            effects: AtomicUsize::new(0),
            returns: AtomicUsize::new(0),
            blob_gets: AtomicUsize::new(0),
        }
    }

    pub(super) fn capture_profile(&self) -> (usize, usize, usize) {
        (
            self.captures.load(Ordering::Relaxed),
            self.capture_backing.load(Ordering::Relaxed),
            self.reclaimed_captures.load(Ordering::Relaxed),
        )
    }

    pub(super) fn elf_loads(&self) -> (usize, u64) {
        (
            self.elf_loads.load(Ordering::Relaxed),
            self.elf_load_ns.load(Ordering::Relaxed),
        )
    }

    pub(super) fn record_elf_load(&self, started: Option<core::time::Duration>) {
        if let Some(started) = started {
            self.elf_loads.fetch_add(1, Ordering::Relaxed);
            self.elf_load_ns.fetch_add(
                kernel::tsc::read().saturating_sub(started).as_nanos() as u64,
                Ordering::Relaxed,
            );
        }
    }

    pub(super) fn kernel_calls(&self) -> (usize, usize, usize, usize) {
        (
            self.kernel_calls.load(Ordering::Relaxed),
            self.tree_gets.load(Ordering::Relaxed),
            self.handle_reads.load(Ordering::Relaxed),
            self.privilege_checks.load(Ordering::Relaxed),
        )
    }
    pub(super) fn record_kernel_call(&self, name: &[u8]) {
        self.kernel_calls.fetch_add(1, Ordering::Relaxed);
        match name {
            b"get_tree_element" | b"get_tree_elements" => {
                self.tree_gets.fetch_add(1, Ordering::Relaxed);
            }
            b"unsound_handle_bytes" => {
                self.handle_reads.fetch_add(1, Ordering::Relaxed);
            }
            b"is_privileged" => {
                self.privilege_checks.fetch_add(1, Ordering::Relaxed);
            }
            b"lift" => {
                self.lifts.fetch_add(1, Ordering::Relaxed);
            }
            b"read_blob" => {
                self.blob_reads.fetch_add(1, Ordering::Relaxed);
            }
            b"effect" => {
                self.effects.fetch_add(1, Ordering::Relaxed);
            }
            b"return" => {
                self.returns.fetch_add(1, Ordering::Relaxed);
            }
            b"get_blob" => {
                self.blob_gets.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    pub(super) fn other_calls(&self) -> [usize; 5] {
        [
            self.lifts.load(Ordering::Relaxed),
            self.blob_reads.load(Ordering::Relaxed),
            self.effects.load(Ordering::Relaxed),
            self.returns.load(Ordering::Relaxed),
            self.blob_gets.load(Ordering::Relaxed),
        ]
    }

    pub(super) fn call_times(&self) -> [u64; 5] {
        [
            self.force_ns.load(Ordering::Relaxed),
            self.tree_get_ns.load(Ordering::Relaxed),
            self.handle_read_ns.load(Ordering::Relaxed),
            self.privilege_ns.load(Ordering::Relaxed),
            self.attach_tree_ns.load(Ordering::Relaxed),
        ]
    }

    pub(super) fn record_force(&self, started: Option<core::time::Duration>) {
        if let Some(started) = started {
            self.force_ns.fetch_add(
                kernel::tsc::read().saturating_sub(started).as_nanos() as u64,
                Ordering::Relaxed,
            );
        }
    }

    pub(super) fn record_call_time(&self, name: &[u8], started: Option<core::time::Duration>) {
        let Some(started) = started else {
            return;
        };
        let elapsed = kernel::tsc::read().saturating_sub(started);
        let field = match name {
            b"get_tree_element" => &self.tree_get_ns,
            b"unsound_handle_bytes" => &self.handle_read_ns,
            b"is_privileged" => &self.privilege_ns,
            b"get_tree" => &self.attach_tree_ns,
            _ => return,
        };
        field.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }

    pub(super) fn capture(
        &self,
        frame: Frame,
        memory: &mut kernel::memory::Budget,
        private: bool,
        continuing: bool,
        producer: Option<Thunk>,
        trace_task: Option<[u8; 32]>,
    ) -> Result<Option<Tree>, StorageError> {
        let Frame {
            mut function,
            used,
            reply,
            attachments,
            combination,
        } = frame;
        #[cfg(not(feature = "no_continuation_serialization"))]
        use fixhandle::accounting::{BUDGET, tree_encoding};

        let mut captured_budget = memory.checkpoint();
        captured_budget.release(INVOCATION_COST);
        #[cfg(feature = "no_continuation_serialization")]
        let metadata_bytes = 0;
        #[cfg(not(feature = "no_continuation_serialization"))]
        let metadata_bytes = if kernel::memory::ACCOUNTING_ENABLED {
            let bytes = BUDGET
                .saturating_add(tree_encoding(attachments.len()))
                .saturating_add(attachments.len().saturating_mul(tree_encoding(4)));
            if private {
                // The invocation allowance covers the private resume definition.
                assert!(bytes <= INVOCATION_COST);
            } else if memory.charge(bytes).is_err() {
                return Ok(None);
            }
            bytes
        } else {
            0
        };
        #[cfg(not(feature = "no_continuation_serialization"))]
        let mut metadata = memory
            .retain(metadata_bytes)
            .expect("capture has an admission");
        let empty = Blob::literal(b"").unwrap();
        let mut cell = [0; HANDLE_SIZE];
        if handles::read(&mut function, reply, &mut cell) != cell.len()
            || &cell != empty.as_handle().as_bytes()
        {
            handles::insert(&mut function, reply, empty.into());
        }
        function.inner_mut().arca_mut().unwrap().share_page_tables();
        #[cfg(not(feature = "no_continuation_serialization"))]
        let mut addresses = Vec::with_capacity(attachments.len() + 1);
        let mut records = Vec::with_capacity(attachments.len());
        for record in attachments {
            let mut record: Tuple = record.try_into().expect("invalid attachment");
            let address: kernel::prelude::Word = record.take(0).try_into().unwrap();
            let backing = record.take(1);
            let length: kernel::prelude::Word = record.take(2).try_into().unwrap();
            let bytes: kernel::prelude::Word = record.take(3).try_into().unwrap();
            let writable: kernel::prelude::Word = record.take(4).try_into().unwrap();
            let address = address.read() as usize;
            let backing = match backing {
                Value::Blob(reference) => AttachmentBacking::Stored(handles::resolve(
                    &mut function,
                    unpack_reference(&reference),
                )),
                Value::Null(_) => {
                    let backing = handles::backing(&mut function, address, bytes.read() as usize);
                    AttachmentBacking::Captured(backing)
                }
                _ => panic!("invalid table backing"),
            };
            #[cfg(not(feature = "no_continuation_serialization"))]
            if address < handles::HANDLE_BASE {
                addresses.push(address);
            }
            records.push((address, backing, length.read(), writable.read()));
        }
        let arena = handles::backing(&mut function, handles::HANDLE_BASE, used);
        // A continuing frame keeps its own charge, so its checkpoint needs separate credit.
        let mut credit = if continuing {
            match kernel::memory::FreeMemory::new(captured_budget.used()) {
                Ok(credit) => credit,
                Err(_) => return Ok(None),
            }
        } else {
            memory
                .retain(captured_budget.used())
                .expect("capture has an admission")
        };
        self.captures.fetch_add(1, Ordering::Relaxed);
        if kernel::memory::ACCOUNTING_ENABLED {
            self.capture_backing.fetch_add(
                captured_budget.used().saturating_add(metadata_bytes),
                Ordering::Relaxed,
            );
            if !private {
                let checkpoint = Value::Function(function);
                if credit.try_transfer_backing(&checkpoint) {
                    credit = kernel::memory::FreeMemory::default();
                }
                let Value::Function(checkpoint) = checkpoint else {
                    unreachable!()
                };
                function = checkpoint;
            }
        }
        #[cfg(not(feature = "no_continuation_serialization"))]
        addresses.push(handles::HANDLE_BASE);
        let mut comparable = true;
        let mut value = true;
        let mut roots = Vec::new();
        let mut own = |handle: Handle| -> Result<(), StorageError> {
            comparable &= handle.is_comparable();
            value &= handle.is_value();
            roots.extend(self.memory().own(self, handle)?);
            Ok(())
        };
        let table_backings = records
            .iter()
            .filter_map(|(_, backing, _, _)| match backing {
                AttachmentBacking::Captured(backing) => Some(backing),
                AttachmentBacking::Stored(_) => None,
            });
        for backing in core::iter::once(&arena).chain(table_backings) {
            let mut checked = Ok(());
            backing.for_each_chunk(|chunk| {
                if checked.is_ok() {
                    checked = chunk
                        .as_chunks::<HANDLE_SIZE>()
                        .0
                        .iter()
                        .try_for_each(|cell| {
                            let handle =
                                unsafe { Handle::parse(*cell) }.expect("invalid descriptor");
                            own(handle)
                        });
                }
            });
            checked?;
        }
        for (_, backing, _, _) in &records {
            if let AttachmentBacking::Stored(handle) = backing {
                own(*handle)?;
            }
        }
        own(combination.into())?;
        let roots = Arc::<[ObjectOwner]>::from(roots);
        let resident_roots = Arc::downgrade(&roots);
        let resident = Arc::new(KMutex::new(Some(CapturedFrame { function, credit })));
        #[cfg(feature = "no_continuation_serialization")]
        let state =
            self.memory()
                .opaque_continuation(6, comparable, value, (resident.clone(), roots));
        #[cfg(not(feature = "no_continuation_serialization"))]
        let state = {
            let serialized_budget = captured_budget.clone();
            let saved = resident.clone();
            let serialize = move |storage: &MemoryStorage| unsafe {
                let CapturedFrame {
                    function: mut checkpoint,
                    credit,
                } = saved.lock().take().expect("missing native checkpoint");
                for address in addresses {
                    for offset in (0..1usize << 32).step_by(1 << 30) {
                        assert!(
                            checkpoint
                                .inner_mut()
                                .arca_mut()
                                .unwrap()
                                .mappings_mut()
                                .map(address + offset, kernel::prelude::Entry::Null(1 << 30))
                                .is_ok()
                        );
                    }
                }
                let snapshot = checkpoint::encode(storage, checkpoint.into());
                let (arena, _arena_owner) = storage.add_owned_tree_backing(arena);
                let mut attachment_tree = |fields: &[Handle]| {
                    if fields.is_empty() {
                        return Tree::empty();
                    }
                    let data = ImmutableBytes::from_handles(fields)
                        .retain(metadata.split(tree_encoding(fields.len())));
                    storage.add_tree_backing(data)
                };
                let records: Vec<_> = records
                    .into_iter()
                    .map(|(address, backing, length, writable)| {
                        let handle = match backing {
                            AttachmentBacking::Stored(handle) => handle,
                            AttachmentBacking::Captured(backing) => {
                                storage.add_tree_backing(backing).into()
                            }
                        };
                        attachment_tree(&[
                            storage.add_blob(&(address as u64).to_le_bytes()).into(),
                            handle,
                            storage.add_blob(&length.to_le_bytes()).into(),
                            storage.add_blob(&writable.to_le_bytes()).into(),
                        ])
                        .into()
                    })
                    .collect();
                let attachments = attachment_tree(&records);
                let budget = storage.add_blob(&postcard::to_allocvec(&serialized_budget).unwrap());
                let fields: [Handle; 6] = [
                    snapshot,
                    arena.into(),
                    attachments.into(),
                    storage.add_blob(&(reply as u64).to_le_bytes()).into(),
                    combination.into(),
                    budget.into(),
                ];
                let serialized = ImmutableBytes::from_handles(&fields)
                    .retain(metadata)
                    .retain(credit);
                let serialized = storage.add_tree_backing(serialized);
                drop(roots);
                serialized
            };
            if cfg!(any(
                feature = "no_machine_names",
                feature = "no_lazy_serialization"
            )) {
                serialize(self.memory()).into_ref()
            } else {
                unsafe {
                    self.memory()
                        .defer_tree(6, comparable, value, move |storage| {
                            storage
                                .get_tree_backing(serialize(storage))
                                .expect("interned checkpoint")
                        })?
                }
            }
        };
        let author = self.add_tree(&[]);
        let tree = self.tag_tree(self.add_tree(&[
            author.into(),
            state.into(),
            Blob::literal(b"Continuation").unwrap().into(),
        ]));
        self.continuations.lock().insert(
            *tree.as_handle().as_bytes(),
            CaptureEntry {
                state: (
                    resident,
                    reply,
                    combination,
                    resident_roots,
                    captured_budget,
                ),
                issued_clone: false,
                producer,
                trace_task,
            },
        );
        Ok(Some(tree))
    }

    pub(super) fn checkpoint_producer(&self, continuation: Tree) -> Option<Thunk> {
        self.continuations
            .lock()
            .get(continuation.as_handle().as_bytes())?
            .producer
    }

    pub(super) fn retire_checkpoint(
        &self,
        continuation: Tree,
        state: TreeRef,
        input: Tree,
        witness: Tree,
    ) -> Result<bool, StorageError> {
        let owners = [
            self.own(input.into())?.owner,
            self.own(witness.into())?.owner,
        ];
        let mut recoveries = self.recoveries.lock();
        let key = *state.as_handle().as_bytes();
        if recoveries.contains_key(&key) {
            return Ok(false);
        }
        recoveries.insert(
            key,
            Recovery {
                input,
                witness,
                _owners: owners,
            },
        );
        if !unsafe { self.memory().retire_deferred_tree(state) } {
            recoveries.remove(&key);
            return Ok(false);
        }
        drop(recoveries);
        let captured = self
            .continuations
            .lock()
            .remove(continuation.as_handle().as_bytes());
        if captured.is_some() {
            self.reclaimed_captures.fetch_add(1, Ordering::Relaxed);
        }
        drop(captured);
        Ok(true)
    }

    pub(super) fn checkpoint_replay(&self, state: TreeRef) -> Option<(Tree, Tree)> {
        let recoveries = self.recoveries.lock();
        let recovery = recoveries.get(state.as_handle().as_bytes())?;
        Some((recovery.input, recovery.witness))
    }

    pub(super) fn restore_checkpoint(
        &self,
        state: TreeRef,
        replacement: TreeRef,
    ) -> Result<bool, StorageError> {
        let Some((_, _)) = self.checkpoint_replay(state) else {
            return Ok(false);
        };
        let backing = self.get_tree_backing(replacement.object_descriptor())?;
        let restored = unsafe { self.memory().restore_deferred_tree(state, backing) };
        if restored {
            self.recoveries.lock().remove(state.as_handle().as_bytes());
        }
        Ok(restored)
    }

    pub(super) fn continuation(
        &self,
        tree: Tree,
        payload: TreeRef,
        owners: &mut Vec<ObjectOwner>,
        admit: impl Fn(&mut kernel::memory::Budget) -> Result<bool, ExecutionError>,
    ) -> Result<Option<Resumable>, ExecutionError> {
        let key = tree.as_handle().as_bytes();
        let mut memory = self
            .continuations
            .lock()
            .get(key)
            .map(|entry| entry.state.4.clone());
        if let Some(budget) = &mut memory {
            if !admit(budget)? {
                return Ok(None);
            }
            let mut captures = self.continuations.lock();
            if let Some(entry) = captures.get_mut(key) {
                let (resident, reply, combination, roots, _) = &entry.state;
                if let Some(roots) = roots.upgrade()
                    && let Some(frame) = resident.lock().as_ref()
                {
                    entry.issued_clone = true;
                    owners.extend(roots.iter().cloned());
                    return Ok(Some((
                        frame.function.clone(),
                        *reply,
                        *combination,
                        memory.take().unwrap(),
                        entry.trace_task,
                    )));
                }
                captures.remove(key);
            }
        }
        #[cfg(feature = "no_continuation_serialization")]
        {
            let _ = payload;
            Err(StorageError::OpaqueContinuation.into())
        }
        #[cfg(not(feature = "no_continuation_serialization"))]
        {
            let payload = payload.object_descriptor();
            owners.extend(self.memory().own(self, payload.into())?);
            let payload = self.get_tree(payload).map_err(|error| match error {
                StorageError::Recomputable => ExecutionError::CheckpointRetired,
                _ => {
                    ExecutionError::InvalidExecution("continuation payload backing is unavailable")
                }
            })?;
            assert_eq!(payload.len(), 6);
            let memory = if let Some(memory) = memory {
                memory
            } else {
                let mut memory = postcard::from_bytes(
                    self.get_blob(Blob::try_from(payload[5]).unwrap())?.as_ref(),
                )
                .unwrap();
                if !admit(&mut memory)? {
                    return Ok(None);
                }
                memory
            };
            let mut function: Function = self
                .decode(payload[0])
                .try_into()
                .expect("invalid attested checkpoint");
            let arena = self
                .get_tree_backing(Tree::try_from(payload[1]).unwrap())
                .unwrap();
            handles::map_backing(&mut function, handles::HANDLE_BASE, &arena, true);
            let attachments = self.get_tree(Tree::try_from(payload[2]).unwrap()).unwrap();
            for attachment in attachments {
                let record = self.get_tree(Tree::try_from(attachment).unwrap()).unwrap();
                let address = self.integer(record[0]) as usize;
                let length = self.integer(record[2]) as usize;
                let backing = match Object::try_from(record[1]).unwrap().view() {
                    ObjectView::Blob(blob) => self.get_blob_backing(*blob)?,
                    ObjectView::Tree(tree) => self.get_tree_backing(*tree).unwrap(),
                };
                let writable = self.integer(record[3]) != 0;
                handles::map_backing(&mut function, address, &backing, writable);
                for offset in (backing.len().next_multiple_of(4096)..length).step_by(4096) {
                    assert!(
                        function
                            .inner_mut()
                            .arca_mut()
                            .unwrap()
                            .mappings_mut()
                            .map(
                                address + offset,
                                if writable {
                                    kernel::prelude::Entry::RWPage(kernel::prelude::Page::new(4096))
                                } else {
                                    kernel::prelude::Entry::ROPage(kernel::prelude::Page::new(4096))
                                }
                            )
                            .is_ok()
                    );
                }
            }
            Ok(Some((
                function,
                self.integer(payload[3]) as usize,
                Tree::try_from(payload[4]).unwrap(),
                memory,
                None,
            )))
        }
    }

    pub(super) fn captured(&self, tree: Tree) -> Option<Captured> {
        let captures = self.continuations.lock();
        let entry = captures.get(tree.as_handle().as_bytes())?;
        if entry.issued_clone {
            return None;
        }
        let (resident, reply, combination, roots, memory) = &entry.state;
        Some((
            resident.clone(),
            *reply,
            *combination,
            roots.upgrade()?,
            memory.clone(),
        ))
    }

    pub(super) fn consume_capture(
        &self,
        tree: Tree,
        resident: &Arc<KMutex<Option<CapturedFrame>>>,
        memory: &mut kernel::memory::Budget,
    ) -> Result<Option<ResumedCapture>, kernel::memory::AdmissionError> {
        let mut captures = self.continuations.lock();
        let key = tree.as_handle().as_bytes();
        let Some(entry) = captures.get(key) else {
            return Ok(None);
        };
        if entry.issued_clone || !Arc::ptr_eq(&entry.state.0, resident) {
            return Ok(None);
        }
        let mut resident = resident.lock();
        let Some(frame) = resident.as_mut() else {
            return Ok(None);
        };
        let admission = memory.resume_retained(&mut frame.credit)?;
        let frame = resident.take().unwrap();
        let trace_task = entry.trace_task;
        captures.remove(key);
        Ok(Some((frame.function, admission, trace_task)))
    }

    pub(super) fn continuation_payload(
        tree: Tree,
        fields: &[Handle],
    ) -> Result<Option<TreeRef>, ExecutionError> {
        let [author, payload, kind] = fields else {
            return Ok(None);
        };
        if !tree.is_tag()
            || !trust::is_kernel_author(*author)
            || !kind.same_encoding(&Blob::literal(b"Continuation").unwrap().into())
        {
            return Ok(None);
        }
        TreeRef::try_from(*payload)
            .map(Some)
            .map_err(|_| ExecutionError::InvalidExecution("continuation payload is not a Tree Ref"))
    }

    pub(super) fn has_resident_continuation(&self, continuation: Handle) -> bool {
        if !Tree::try_from(continuation).is_ok_and(|tree| tree.is_tag() && tree.len() == 3) {
            return false;
        }
        let resident = self
            .continuations
            .lock()
            .get(continuation.as_bytes())
            .map(|entry| entry.state.0.clone());
        resident.is_some_and(|function| function.lock().is_some())
    }

    #[cfg(not(feature = "no_continuation_serialization"))]
    pub(super) fn integer(&self, value: Handle) -> u64 {
        let blob = Blob::try_from(value).unwrap();
        u64::from_le_bytes(blob.literal_bytes().unwrap().try_into().unwrap())
    }
}

impl<S: Storage> Storage for Store<S> {
    fn friendly_name(
        &self,
        value: Handle,
        labels: &[([u8; 32], alloc::string::String)],
    ) -> alloc::string::String {
        self.inner.friendly_name(value, labels)
    }

    fn identify(&self, bytes: &[u8; HANDLE_SIZE]) -> Result<Handle, StorageError> {
        self.inner.identify(bytes)
    }

    fn load(&self, handle: Handle) {
        self.inner.load(handle)
    }

    fn has_blob(&self, blob: Blob) -> bool {
        self.inner.has_blob(blob)
    }

    fn has_tree(&self, tree: Tree) -> bool {
        self.inner.has_tree(tree)
    }

    fn canonicalize(&self, handle: Handle) -> Result<CanonicalHandle, StorageError> {
        self.inner.canonicalize(handle)
    }

    fn add_blob(&self, bytes: &[u8]) -> Blob {
        self.inner.add_blob(bytes)
    }
    fn add_blob_backing(&self, data: ImmutableBytes) -> Blob {
        self.inner.add_blob_backing(data)
    }
    fn add_tree(&self, children: &[Handle]) -> Tree {
        self.inner.add_tree(children)
    }

    fn tag_tree(&self, tree: Tree) -> Tree {
        self.inner.tag_tree(tree)
    }
    unsafe fn add_tree_backing(&self, data: ImmutableBytes) -> Tree {
        unsafe { self.inner.add_tree_backing(data) }
    }
    fn get_blob(&self, blob: Blob) -> Result<Box<[u8]>, StorageError> {
        self.inner.get_blob(blob)
    }
    fn get_blob_backing(&self, blob: Blob) -> Result<ImmutableBytes, StorageError> {
        self.inner.get_blob_backing(blob)
    }
    fn get_tree(&self, tree: Tree) -> Result<Box<[Handle]>, StorageError> {
        self.inner.get_tree(tree)
    }
    fn pin_blob(&self, blob: Blob) -> Result<Arc<ImmutableBytes>, StorageError> {
        self.inner.pin_blob(blob)
    }
    fn evict_blob(&self, blob: Blob, saved: Option<Blob>) -> bool {
        self.inner.evict_blob(blob, saved)
    }
    fn get_tree_backing(&self, tree: Tree) -> Result<ImmutableBytes, StorageError> {
        self.inner.get_tree_backing(tree)
    }
    fn canonicalize_blob(&self, blob: Blob) -> Result<CanonicalHandle, StorageError> {
        self.inner.canonicalize_blob(blob)
    }
    fn canonicalize_tree(&self, tree: Tree) -> Result<CanonicalHandle, StorageError> {
        self.inner.canonicalize_tree(tree)
    }
}
