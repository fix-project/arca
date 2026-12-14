extern crate alloc;

use super::*;
use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use bytes::Buf;
use core::hash::{BuildHasher, Hasher};
use core::sync::atomic::{AtomicU64, Ordering};
use hashbrown::HashSet;

mod table;
use crate::platform::{Mutex as KMutex, SlotLock};
pub use table::ShardedMap;
use table::Table;

static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

const MACHINE_NAMES: bool = !cfg!(feature = "no_machine_names");

#[derive(Debug)]
pub struct MemoryStorage {
    inner: Arc<Inner>,
}

/// Keeps an Object and the Objects it can directly expose resident in memory.
#[derive(Clone)]
pub struct ObjectOwner {
    backing: OwnedBacking,
}

impl ObjectOwner {
    fn is_complete(&self) -> bool {
        match &self.backing {
            OwnedBacking::Blob { .. } => true,
            OwnedBacking::Tree(tree) => tree.complete,
        }
    }
}

#[derive(Clone)]
enum OwnedBacking {
    Blob { _bytes: Arc<ImmutableBytes> },
    Tree(Arc<TreeOwner>),
}

struct TreeEntry {
    backing: TreeBacking,
    comparable: bool,
    value: bool,
    definition: Option<Box<KMutex<Definition>>>,
    // The first complete graph is immutable. Re-admission after its last owner drops uses roots.
    initial: Weak<TreeOwner>,
    roots: SlotLock<TreeRoots>,
}

struct Definition {
    origin: Option<Thunk>,
    access: DefinitionAccess,
}

enum DefinitionAccess {
    Private,
    Exposed,
    Replaced {
        replay: Thunk,
        witness: Tree,
        _owners: [Option<ObjectOwner>; 2],
    },
}

#[derive(Default)]
struct TreeRoots {
    live: Weak<TreeOwner>,
    retained: Option<Arc<TreeOwner>>,
}

impl TreeEntry {
    fn new(backing: TreeBacking, comparable: bool, value: bool) -> Self {
        Self {
            backing,
            comparable,
            value,
            definition: None,
            initial: Weak::new(),
            roots: SlotLock::new(TreeRoots::default()),
        }
    }

    fn get(&self, storage: &MemoryStorage) -> Result<ImmutableBytes, StorageError> {
        self.expose_definition()?;
        self.backing.get(storage, self.comparable, self.value)
    }

    fn expose_definition(&self) -> Result<(), StorageError> {
        if let Some(definition) = &self.definition {
            let mut definition = definition.lock();
            match definition.access {
                DefinitionAccess::Private => definition.access = DefinitionAccess::Exposed,
                DefinitionAccess::Exposed => {}
                DefinitionAccess::Replaced { .. } => return Err(StorageError::NotFound),
            }
        }
        Ok(())
    }

    fn owner(&self) -> Option<Arc<TreeOwner>> {
        self.initial
            .upgrade()
            .or_else(|| self.roots.lock().live.upgrade())
    }

    fn definition_available(&self) -> bool {
        self.definition.as_ref().is_none_or(|definition| {
            !matches!(definition.lock().access, DefinitionAccess::Replaced { .. })
        })
    }

    fn install(&self, candidate: Arc<TreeOwner>, retain: bool) -> Arc<TreeOwner> {
        let mut roots = self.roots.lock();
        let existing = roots.live.upgrade();
        if let Some(existing) = &existing
            && (existing.complete || !candidate.complete)
        {
            if retain {
                roots.retained.get_or_insert_with(|| existing.clone());
            }
            let owner = existing.clone();
            drop(roots);
            return owner;
        }
        let previous = core::mem::replace(&mut roots.live, Arc::downgrade(&candidate));
        let displaced = if retain || roots.retained.is_some() {
            roots.retained.replace(candidate.clone())
        } else {
            None
        };
        drop(roots);
        drop(displaced);
        drop(previous);
        candidate
    }
}

struct TreeOwner {
    complete: bool,
    children: Vec<ObjectOwner>,
}

impl Drop for TreeOwner {
    fn drop(&mut self) {
        let mut children = core::mem::take(&mut self.children);
        while let Some(child) = children.pop() {
            if let OwnedBacking::Tree(child) = child.backing
                && let Some(mut child) = Arc::into_inner(child)
            {
                children.append(&mut child.children);
            }
        }
    }
}

fn validate_blob(name: Blob, data: &ImmutableBytes) -> Result<(), StorageError> {
    if data.len() as u64 != name.byte_len() {
        return Err(StorageError::LengthMismatch);
    }
    if name.as_handle().comparability_bit() == Some(false) {
        return Err(StorageError::InvalidComparisonBit);
    }
    if name.as_handle().value_bit() == Some(false) {
        return Err(StorageError::InvalidValueBit);
    }
    Ok(())
}

#[derive(Debug)]
struct Inner {
    id: u64,
    next_blob: AtomicU64,
    next_tree: AtomicU64,
    blobs: Table<BlobEntry>,
    trees: Table<TreeEntry>,
    canonicals: ShardedMap<CanonicalHandle, usize>,
    locals: ShardedMap<[u8; HANDLE_SIZE], CanonicalHandle>,
    claims: ShardedMap<[[u8; HANDLE_SIZE]; 2], Vec<IndexedClaim>>,
    tree_hasher: hashbrown::DefaultHashBuilder,
    tree_index: ShardedMap<u64, Vec<Tree>>,
    #[cfg(not(target_os = "linux"))]
    pages: ShardedMap<(usize, usize), Blob>,
    names: KMutex<crate::friendly::Names>,
    published: ShardedMap<[u8; HANDLE_SIZE], ObjectOwner>,
    #[cfg(not(target_os = "linux"))]
    memory: Arc<crate::data::RetainedMemory>,
}

struct BlobEntry {
    canonical: bool,
    state: SlotLock<BlobState>,
}

struct BlobState {
    backing: Option<Arc<ImmutableBytes>>,
    saved: Option<Blob>,
}

#[derive(Clone, Debug)]
struct IndexedClaim {
    coupon: Tree,
    author: [u8; HANDLE_SIZE],
    result: [u8; HANDLE_SIZE],
}

type TreeProducer = Box<dyn FnOnce(&MemoryStorage) -> ImmutableBytes + Send>;
type ChildReader = fn(&MemoryStorage, Tree) -> Result<Box<[Handle]>, StorageError>;

#[derive(Clone, Debug)]
enum TreeBacking {
    Ready(ImmutableBytes),
    Deferred {
        len: usize,
        state: Arc<KMutex<DeferredTree>>,
    },
}

enum DeferredTree {
    Pending {
        producer: Option<TreeProducer>,
        exposed: bool,
    },
    Opaque {
        _owner: Box<dyn Send>,
    },
    Ready(ImmutableBytes),
    Failed(StorageError),
    Retired,
}

impl core::fmt::Debug for DeferredTree {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pending { .. } => f.write_str("Pending"),
            Self::Opaque { .. } => f.write_str("Opaque"),
            Self::Ready(data) => f.debug_tuple("Ready").field(data).finish(),
            Self::Failed(error) => f.debug_tuple("Failed").field(error).finish(),
            Self::Retired => f.write_str("Retired"),
        }
    }
}

impl TreeBacking {
    fn is_retired(&self) -> bool {
        matches!(self, Self::Deferred { state, .. } if matches!(*state.lock(), DeferredTree::Retired))
    }

    fn len(&self) -> usize {
        match self {
            Self::Ready(bytes) => bytes.len(),
            Self::Deferred { len, .. } => *len,
        }
    }

    fn get(
        &self,
        storage: &MemoryStorage,
        comparable: bool,
        value: bool,
    ) -> Result<ImmutableBytes, StorageError> {
        let (len, state) = match self {
            Self::Ready(bytes) => return Ok(bytes.clone()),
            Self::Deferred { len, state } => (*len, state),
        };
        let mut state = state.lock();
        if let DeferredTree::Pending { producer, .. } = &mut *state {
            let bytes = producer.take().expect("recursive tree materialization")(storage);
            let result = if bytes.len() != len {
                Err(StorageError::LengthMismatch)
            } else {
                let (actual_comparable, actual_value) = tree_properties(&bytes);
                if actual_comparable != comparable {
                    Err(StorageError::InvalidComparisonBit)
                } else if actual_value != value {
                    Err(StorageError::InvalidValueBit)
                } else {
                    Ok(bytes)
                }
            };
            *state = match result {
                Ok(bytes) => DeferredTree::Ready(bytes),
                Err(error) => DeferredTree::Failed(error),
            };
        }
        match &*state {
            DeferredTree::Ready(bytes) => Ok(bytes.clone()),
            DeferredTree::Failed(error) => Err(*error),
            DeferredTree::Opaque { .. } => Err(StorageError::OpaqueContinuation),
            DeferredTree::Retired => Err(StorageError::Recomputable),
            DeferredTree::Pending { .. } => unreachable!(),
        }
    }
}

fn tree_bytes(children: &[Handle]) -> ImmutableBytes {
    let bytes = unsafe {
        core::slice::from_raw_parts(children.as_ptr().cast(), core::mem::size_of_val(children))
    };
    ImmutableBytes::new(bytes)
}

/// Return the comparability and value flags for a backing of encoded handles.
pub fn tree_properties(data: &ImmutableBytes) -> (bool, bool) {
    assert!(data.len().is_multiple_of(HANDLE_SIZE));
    let mut comparable = true;
    let mut value = true;
    data.for_each_chunk(|bytes| {
        for bytes in bytes.as_chunks::<HANDLE_SIZE>().0 {
            let handle = unsafe { Handle::parse(*bytes) }.expect("invalid tree entry");
            comparable &= handle.is_comparable();
            value &= handle.is_value();
        }
    });
    (comparable, value)
}

impl AsRef<MemoryStorage> for MemoryStorage {
    fn as_ref(&self) -> &MemoryStorage {
        self
    }
}

impl Default for MemoryStorage {
    fn default() -> Self {
        let id = if MACHINE_NAMES {
            NEXT_STORAGE_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("storage identifiers exhausted")
        } else {
            0
        };
        Self {
            inner: Arc::new(Inner {
                id,
                next_blob: AtomicU64::new(0),
                next_tree: AtomicU64::new(0),
                blobs: Table::default(),
                trees: Table::default(),
                canonicals: ShardedMap::default(),
                locals: ShardedMap::default(),
                claims: ShardedMap::default(),
                tree_hasher: hashbrown::DefaultHashBuilder::default(),
                tree_index: ShardedMap::default(),
                #[cfg(not(target_os = "linux"))]
                pages: ShardedMap::default(),
                names: KMutex::new(crate::friendly::Names::default()),
                published: ShardedMap::default(),
                #[cfg(not(target_os = "linux"))]
                memory: Arc::default(),
            }),
        }
    }
}

impl MemoryStorage {
    pub fn preserve_persistence_input(&self, root: Handle) -> Result<bool, StorageError> {
        let mut seen = HashSet::new();
        let mut pending = alloc::vec![root];
        while let Some(handle) = pending.pop() {
            if handle.is_canonical() || !handle.is_tree_data() {
                continue;
            }
            let object = handle.object_descriptor();
            if seen.insert(*object.as_handle().as_bytes()) {
                let tree = Tree::try_from(object.handle()).map_err(|_| StorageError::NotFound)?;
                let entry = self.tree_entry(tree)?;
                if entry.expose_definition().is_err() {
                    return Ok(false);
                }
                let bytes = match entry.backing.get(self, entry.comparable, entry.value) {
                    Ok(bytes) => bytes,
                    Err(StorageError::OpaqueContinuation | StorageError::Recomputable) => {
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
                pending.extend(bytes.read_handles()?.into_vec());
            }
        }
        Ok(true)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn add_page(&self, page: kernel::prelude::Page) -> Blob {
        let data = ImmutableBytes::from_page(page);
        let (page, _) = data.page(0);
        if !MACHINE_NAMES {
            let blob = page.with_ref(|bytes| Blob::canonical(bytes).expect("page fits in Blob"));
            self.admit_canonical_blob(blob, data);
            self.register_names([*blob.as_handle().as_bytes()]);
            return blob;
        }
        // The blob store keeps each indexed backing live.
        let key = (page.inner().as_ptr() as usize, data.len());
        self.inner.pages.with(&key, |pages| {
            if let Some(&blob) = pages.get(&key) {
                return blob;
            }
            let blob = page.with_ref(|bytes| Blob::canonical(bytes).expect("page fits in Blob"));
            let canonical = CanonicalHandle::try_from(blob).expect("canonical page Blob");
            self.inner.canonicals.with(&canonical, |canonicals| {
                canonicals.entry(canonical).or_insert_with(|| {
                    let stored = self.add_blob_backing(data);
                    pages.insert(key, blob);
                    self.index(stored.as_handle()).expect("new Blob index")
                });
            });
            blob
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn keep_memory(&self, memory: kernel::memory::FreeMemory) {
        self.inner.memory.keep(memory);
    }

    fn retain_backing(&self, data: ImmutableBytes) -> ImmutableBytes {
        #[cfg(not(target_os = "linux"))]
        {
            if kernel::memory::ACCOUNTING_ENABLED {
                data.with_memory(self.inner.memory.clone())
            } else {
                data
            }
        }
        #[cfg(target_os = "linux")]
        {
            data
        }
    }
    /// Index canonical names for unambiguous display without admitting their backing.
    pub fn register_names(&self, names: impl IntoIterator<Item = [u8; 32]>) {
        self.inner.names.lock().extend(names);
    }

    fn cache_alias(&self, handle: Handle, canonical: CanonicalHandle) {
        let key = *handle.as_bytes();
        self.inner
            .locals
            .with(&key, |locals| locals.insert(key, canonical));
        self.register_names([*Handle::from(canonical).as_bytes()]);
    }

    fn alias(&self, handle: &Handle) -> Option<CanonicalHandle> {
        self.inner.locals.with(handle.as_bytes(), |locals| {
            locals.get(handle.as_bytes()).copied()
        })
    }

    pub fn known_canonical(&self, handle: Handle) -> Option<Handle> {
        if handle.is_canonical() {
            return Some(handle);
        }
        self.alias(handle.object_descriptor().as_handle())?;
        self.canonicalize_handle(handle).ok()
    }

    /// Canonicalize using backing already available for naming.
    pub fn canonicalize_present(&self, handle: Handle) -> Result<CanonicalHandle, StorageError> {
        if let Some(tree) = Self::referenced_tree(handle) {
            self.canonicalize_tree_inner(tree, |storage, tree| {
                let entry = storage.tree_entry(tree)?;
                match &entry.backing {
                    TreeBacking::Ready(bytes) if entry.definition.is_none() => bytes.read_handles(),
                    _ => Err(StorageError::NotFound),
                }
            })?;
        }
        self.canonicalize(handle)
    }

    pub fn contains(&self, handle: Handle) -> bool {
        if handle.is_empty() && handle.same_encoding(&Tree::empty().into()) {
            return true;
        }
        let Ok(index) = self.index(&handle) else {
            return false;
        };
        if handle.is_tree_data() {
            self.tree_at(index)
                .is_some_and(|entry| entry.definition_available() && !entry.backing.is_retired())
        } else {
            self.blob_present(index)
        }
    }

    pub fn index_claim(&self, source: &dyn Storage, value: Handle) -> Result<(), StorageError> {
        let Ok(coupon) = Tree::try_from(value) else {
            return Ok(());
        };
        if !coupon.is_tag() {
            return Ok(());
        }
        let fields = source.get_tree(coupon)?;
        let [author, reference] = fields.as_ref() else {
            return Ok(());
        };
        let Ok(reference) = TreeRef::try_from(*reference) else {
            return Ok(());
        };
        let claim = source.get_tree(reference.object_descriptor())?;
        let [statement, input, result] = claim.as_ref() else {
            return Ok(());
        };
        let key = [*statement.as_bytes(), *input.as_bytes()];
        let author = *author.as_bytes();
        let result = *result.as_bytes();
        self.inner.claims.with(&key, |claims| {
            let coupons = claims.entry(key).or_default();
            if !coupons
                .iter()
                .any(|saved| saved.author == author && saved.result == result)
            {
                coupons.push(IndexedClaim {
                    coupon,
                    author,
                    result,
                });
            }
        });
        Ok(())
    }

    /// Stores an Object read from elsewhere under its canonical name.
    ///
    /// # Safety
    /// `bytes` must be the contents that `object`'s canonical name denotes.
    pub unsafe fn insert_canonical(&self, object: Object, bytes: ImmutableBytes) {
        if object.is_empty() && object.as_handle().same_encoding(&Tree::empty().into()) {
            return;
        }
        let canonical = unsafe { CanonicalHandle::new(object.into()) };
        match object.view() {
            ObjectView::Blob(blob) => {
                self.admit_canonical_blob(*blob, bytes);
            }
            ObjectView::Tree(_) => {
                let (comparable, value) = tree_properties(&bytes);
                let entry = TreeEntry::new(TreeBacking::Ready(bytes), comparable, value);
                self.inner.canonicals.with(&canonical, |canonicals| {
                    canonicals.entry(canonical).or_insert_with(|| {
                        let index = self.next(&self.inner.next_tree);
                        self.inner.trees.insert(index, entry);
                        index
                    });
                });
            }
        };
        self.register_names([*object.as_handle().as_bytes()]);
    }

    pub(crate) fn admit_canonical_blob(
        &self,
        blob: Blob,
        data: ImmutableBytes,
    ) -> Arc<ImmutableBytes> {
        let backing = Arc::new(self.retain_backing(data));
        let canonical = CanonicalHandle::try_from(blob).expect("canonical Blob");
        let index = self.inner.canonicals.with(&canonical, |names| {
            *names.entry(canonical).or_insert_with(|| {
                let index = self.next(&self.inner.next_blob);
                self.insert_blob(index, true, backing.clone());
                index
            })
        });
        self.inner
            .blobs
            .get(index, |entry| {
                entry.state.lock().backing.get_or_insert(backing).clone()
            })
            .expect("indexed Blob")
    }

    fn insert_blob(&self, index: usize, canonical: bool, data: Arc<ImmutableBytes>) {
        self.inner.blobs.insert(
            index,
            BlobEntry {
                canonical,
                state: SlotLock::new(BlobState {
                    backing: Some(data),
                    saved: None,
                }),
            },
        );
    }

    pub(crate) fn evict_saved_blob(
        &self,
        blob: Blob,
        saved: Blob,
        verify_saved: impl FnOnce() -> bool,
    ) -> bool {
        let Ok(index) = self.index(blob.as_handle()) else {
            return false;
        };
        let admitted = match blob.as_handle().name() {
            Name::Canonical(_) => {
                blob.as_handle().same_encoding(saved.as_handle())
                    && self
                        .inner
                        .blobs
                        .get(index, |entry| entry.canonical)
                        .unwrap_or(false)
            }
            Name::Machine { .. } => self
                .alias(blob.as_handle())
                .is_some_and(|name| Handle::from(name).same_encoding(saved.as_handle())),
            _ => false,
        };
        if !admitted {
            return false;
        }
        let Ok(backing) = self.blob_backing(index) else {
            return false;
        };
        if Arc::strong_count(&backing) != 2 || !verify_saved() {
            return false;
        }
        let removed = self
            .inner
            .blobs
            .get(index, |entry| {
                let mut state = entry.state.lock();
                if Arc::strong_count(&backing) != 2 {
                    return None;
                }
                state.saved = Some(saved);
                state.backing.take()
            })
            .flatten();
        removed.is_some()
    }

    pub(crate) fn saved_blob(&self, blob: Blob) -> Option<Blob> {
        let index = self.index(blob.as_handle()).ok()?;
        let saved = self
            .inner
            .blobs
            .get(index, |entry| entry.state.lock().saved)??;
        if matches!(blob.as_handle().name(), Name::Machine { .. })
            && !self
                .alias(blob.as_handle())
                .is_some_and(|name| Handle::from(name).same_encoding(saved.as_handle()))
        {
            return None;
        }
        Some(saved)
    }

    pub(crate) fn restore_saved_blob(
        &self,
        blob: Blob,
        saved: Blob,
        data: ImmutableBytes,
    ) -> Option<Arc<ImmutableBytes>> {
        let index = self.index(blob.as_handle()).ok()?;
        let backing = Arc::new(self.retain_backing(data));
        self.inner
            .blobs
            .get(index, |entry| {
                let mut state = entry.state.lock();
                state
                    .saved
                    .filter(|name| name.as_handle().same_encoding(saved.as_handle()))?;
                Some(state.backing.get_or_insert(backing).clone())
            })
            .flatten()
    }

    fn blob_present(&self, index: usize) -> bool {
        self.inner
            .blobs
            .get(index, |entry| entry.state.lock().backing.is_some())
            .unwrap_or(false)
    }

    fn blob_backing(&self, index: usize) -> Result<Arc<ImmutableBytes>, StorageError> {
        self.inner
            .blobs
            .get(index, |entry| entry.state.lock().backing.clone())
            .flatten()
            .ok_or(StorageError::NotFound)
    }

    fn next(&self, counter: &AtomicU64) -> usize {
        counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("storage identifiers exhausted") as usize
    }

    /// The children of a tree whose contents are present, without materializing a
    /// deferred tree.
    pub fn present_children(&self, tree: Tree) -> Option<Box<[Handle]>> {
        if tree.is_empty() && tree.as_handle().same_encoding(&Tree::empty().into()) {
            return Some(Box::new([]));
        }
        let index = self.index(tree.as_handle()).ok()?;
        let entry = self.tree_at(index)?;
        if !entry.definition_available() {
            return None;
        }
        let bytes = match &entry.backing {
            TreeBacking::Ready(bytes) => bytes.clone(),
            TreeBacking::Deferred { state, .. } => match &*state.lock() {
                DeferredTree::Ready(bytes) => bytes.clone(),
                _ => return None,
            },
        };
        Some(bytes.read_handles().expect("stored tree entries"))
    }

    pub fn claims(&self, key: [Handle; 2]) -> Vec<Tree> {
        let key = key.map(|handle| *handle.as_bytes());
        self.inner.claims.with(&key, |claims| {
            claims
                .get(&key)
                .map(|coupons| coupons.iter().map(|claim| claim.coupon).collect())
                .unwrap_or_default()
        })
    }

    pub fn blob_bytes(&self) -> usize {
        let mut total = 0;
        let end = self.inner.next_blob.load(Ordering::Acquire) as usize;
        self.inner.blobs.for_each(end, |entry| {
            total += entry
                .state
                .lock()
                .backing
                .as_ref()
                .map_or(0, |bytes| bytes.len());
        });
        total
    }

    pub fn tree_bytes(&self) -> usize {
        let mut total = 0;
        let end = self.inner.next_tree.load(Ordering::Acquire) as usize;
        self.inner
            .trees
            .for_each(end, |entry| total += entry.backing.len());
        total
    }

    /// Create a Tree Ref whose backing is produced on first access.
    /// A nonempty deferred Tree requires machine naming.
    ///
    /// # Safety
    /// The producer must return valid handles with the declared length and flags.
    /// Its storage dependencies must be acyclic.
    pub unsafe fn defer_tree(
        &self,
        elements: usize,
        comparable: bool,
        value: bool,
        produce: impl FnOnce(&MemoryStorage) -> ImmutableBytes + Send + 'static,
    ) -> Result<TreeRef, StorageError> {
        if elements == 0 {
            return Ok(Tree::empty().into_ref());
        }
        if !MACHINE_NAMES {
            return Err(StorageError::UnsupportedName);
        }
        let backing = TreeBacking::Deferred {
            len: elements
                .checked_mul(HANDLE_SIZE)
                .expect("tree length overflow"),
            state: Arc::new(KMutex::new(DeferredTree::Pending {
                producer: Some(Box::new(produce)),
                exposed: false,
            })),
        };
        Ok(self
            .tree(TreeEntry::new(backing, comparable, value))
            .into_ref())
    }

    pub fn opaque_continuation(
        &self,
        elements: usize,
        comparable: bool,
        value: bool,
        owner: impl Send + 'static,
    ) -> TreeRef {
        self.tree(TreeEntry::new(
            TreeBacking::Deferred {
                len: elements * HANDLE_SIZE,
                state: Arc::new(KMutex::new(DeferredTree::Opaque {
                    _owner: Box::new(owner),
                })),
            },
            comparable,
            value,
        ))
        .into_ref()
    }

    /// # Safety
    /// The caller must hold a verified replay route for the state.
    pub unsafe fn retire_deferred_tree(&self, state: TreeRef) -> bool {
        let Ok(entry) = self.tree_entry(state.object_descriptor()) else {
            return false;
        };
        let TreeBacking::Deferred { state, .. } = &entry.backing else {
            return false;
        };
        let mut state = state.lock();
        if !matches!(
            *state,
            DeferredTree::Pending {
                producer: Some(_),
                exposed: false
            }
        ) || entry.owner().is_some()
        {
            return false;
        }
        let pending = core::mem::replace(&mut *state, DeferredTree::Retired);
        drop(state);
        drop(pending);
        true
    }

    /// # Safety
    /// The caller must verify equivalence between the retired Ref and the backing.
    pub unsafe fn restore_deferred_tree(&self, target: TreeRef, backing: ImmutableBytes) -> bool {
        let Ok(entry) = self.tree_entry(target.object_descriptor()) else {
            return false;
        };
        let TreeBacking::Deferred { state, len } = &entry.backing else {
            return false;
        };
        if backing.len() != *len || tree_properties(&backing) != (entry.comparable, entry.value) {
            return false;
        }
        let mut state = state.lock();
        if !matches!(*state, DeferredTree::Retired) {
            return false;
        }
        *state = DeferredTree::Ready(backing);
        true
    }

    fn tree(&self, entry: TreeEntry) -> Tree {
        let len = entry.backing.len();
        if len == 0 {
            return Tree::empty();
        }
        let index = self.next(&self.inner.next_tree);
        let handle = unsafe {
            Tree::named(
                Name::Machine {
                    index: index as u64,
                    storage_id: self.inner.id,
                },
                len as u64,
                entry.comparable,
                entry.value,
            )
        }
        .expect("tree exceeds handle length");
        self.inner.trees.insert(index, entry);
        handle
    }

    fn tree_at(&self, index: usize) -> Option<&TreeEntry> {
        self.inner.trees.get(index, |entry| entry)
    }

    fn tree_entry(&self, tree: Tree) -> Result<&TreeEntry, StorageError> {
        let index = self.index(tree.as_handle())?;
        let entry = self.tree_at(index).ok_or(StorageError::NotFound)?;
        if entry.backing.len() as u64 != tree.byte_len() {
            return Err(StorageError::LengthMismatch);
        }
        if tree.as_handle().comparability_bit() != Some(entry.comparable) {
            return Err(StorageError::InvalidComparisonBit);
        }
        if tree.as_handle().value_bit() != Some(entry.value) {
            return Err(StorageError::InvalidValueBit);
        }
        Ok(entry)
    }

    fn ready_tree(&self, bytes: ImmutableBytes, retain: bool) -> (TreeEntry, Arc<TreeOwner>) {
        let (comparable, value, owner) = self.tree_owner(&bytes);
        let live = Arc::downgrade(&owner);
        let entry = TreeEntry {
            backing: TreeBacking::Ready(self.retain_backing(bytes)),
            comparable,
            value,
            definition: None,
            initial: if owner.complete {
                live.clone()
            } else {
                Weak::new()
            },
            roots: SlotLock::new(TreeRoots {
                live,
                retained: retain.then(|| owner.clone()),
            }),
        };
        (entry, owner)
    }

    fn tree_owner(&self, bytes: &ImmutableBytes) -> (bool, bool, Arc<TreeOwner>) {
        let mut comparable = true;
        let mut value = true;
        let mut complete = true;
        let mut children = Vec::new();
        bytes.for_each_chunk(|chunk| {
            for cell in chunk.as_chunks::<HANDLE_SIZE>().0 {
                let handle = unsafe { Handle::parse(*cell) }.expect("invalid tree entry");
                comparable &= handle.is_comparable();
                value &= handle.is_value();
                match self.resident_owner(handle) {
                    Ok(Some(owner)) => {
                        if let OwnedBacking::Tree(tree) = &owner.backing {
                            complete &= tree.complete;
                        }
                        children.push(owner);
                    }
                    Ok(None) => {}
                    Err(_) => complete = false,
                }
            }
        });
        (
            comparable,
            value,
            Arc::new(TreeOwner { complete, children }),
        )
    }

    fn resident_owner(&self, handle: Handle) -> Result<Option<ObjectOwner>, StorageError> {
        let object = match handle.view() {
            HandleView::Object(object) => object,
            HandleView::Ref(reference) => {
                self.expose_definition(reference.object_descriptor())?;
                return Ok(None);
            }
            _ => return Ok(None),
        };
        let backing = match object.view() {
            ObjectView::Blob(blob) if blob.literal_bytes().is_none() => {
                let bytes = self.blob_backing(self.index(blob.as_handle())?)?;
                validate_blob(*blob, &bytes)?;
                OwnedBacking::Blob { _bytes: bytes }
            }
            ObjectView::Tree(tree)
                if !tree.as_handle().same_encoding(Tree::empty().as_handle()) =>
            {
                let entry = self.tree_entry(*tree)?;
                entry.expose_definition()?;
                OwnedBacking::Tree(entry.owner().ok_or(StorageError::NotFound)?)
            }
            _ => return Ok(None),
        };
        Ok(Some(ObjectOwner { backing }))
    }

    /// Keep an Object published through an API that returns an unowned Handle.
    pub fn publish_owner(&self, handle: Handle, owner: ObjectOwner) {
        let name = *handle.as_bytes();
        self.inner.published.with(&name, |published| {
            published.entry(name).or_insert(owner);
        });
    }

    /// Acquire a root, loading any missing backing before making the Object accessible.
    pub fn own(
        &self,
        source: &dyn Storage,
        root: Handle,
    ) -> Result<Option<ObjectOwner>, StorageError> {
        if matches!(root.view(), HandleView::Ref(_)) {
            return self.resident_owner(root);
        }
        match self.resident_owner(root) {
            Ok(Some(owner)) if owner.is_complete() => return Ok(Some(owner)),
            Ok(None) => return Ok(None),
            Ok(Some(_)) | Err(StorageError::NotFound) => {}
            Err(error) => return Err(error),
        }
        if let Ok(tree) = Tree::try_from(root) {
            return self.load_tree_owner(source, tree).map(Some);
        }
        let bytes = source.pin_blob(Blob::try_from(root).expect("Blob Object"))?;
        Ok(Some(ObjectOwner {
            backing: OwnedBacking::Blob { _bytes: bytes },
        }))
    }

    fn load_tree_owner(
        &self,
        source: &dyn Storage,
        root: Tree,
    ) -> Result<ObjectOwner, StorageError> {
        struct Frame<'a> {
            tree: Tree,
            entry: &'a TreeEntry,
            handles: alloc::vec::IntoIter<Handle>,
            children: Vec<ObjectOwner>,
        }

        let frame = |tree: Tree| -> Result<Frame<'_>, StorageError> {
            let entry = match self.tree_entry(tree) {
                Err(StorageError::NotFound) => {
                    source.get_tree_backing(tree)?;
                    self.tree_entry(tree)?
                }
                result => result?,
            };
            Ok(Frame {
                tree,
                entry,
                handles: entry.get(self)?.read_handles()?.into_vec().into_iter(),
                children: Vec::new(),
            })
        };

        let mut active = HashSet::new();
        active.insert(*root.as_handle().as_bytes());
        let mut stack = alloc::vec![frame(root)?];
        loop {
            let current = stack.last_mut().unwrap();
            if let Some(handle) = current.handles.next() {
                match self.resident_owner(handle) {
                    Ok(Some(owner)) if owner.is_complete() => {
                        current.children.push(owner);
                        continue;
                    }
                    Ok(None) => continue,
                    Ok(Some(_)) | Err(StorageError::NotFound) => {}
                    Err(error) => return Err(error),
                }
                if let Ok(tree) = Tree::try_from(handle) {
                    if !active.insert(*handle.as_bytes()) {
                        return Err(StorageError::Cycle);
                    }
                    stack.push(frame(tree)?);
                } else if let Some(owner) = self.own(source, handle)? {
                    current.children.push(owner);
                }
            } else {
                let done = stack.pop().unwrap();
                let owner = done.entry.install(
                    Arc::new(TreeOwner {
                        complete: true,
                        children: done.children,
                    }),
                    false,
                );
                let owner = ObjectOwner {
                    backing: OwnedBacking::Tree(owner),
                };
                active.remove(done.tree.as_handle().as_bytes());
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(owner);
                } else {
                    return Ok(owner);
                }
            }
        }
    }

    /// Creates a tree whose accessible data is retained by the returned owner.
    pub fn add_owned_tree(&self, children: &[Handle]) -> (Tree, Option<ObjectOwner>) {
        self.intern_tree(tree_bytes(children), false)
    }

    /// # Safety
    /// The resume procedure and its state ref must be fresh and private to this definition.
    pub unsafe fn add_application_definition(
        &self,
        children: &[Handle; 3],
        origin: Option<Thunk>,
    ) -> Thunk {
        if !MACHINE_NAMES {
            return self.add_tree(children).into_ref().application();
        }
        let (mut entry, _) = self.ready_tree(tree_bytes(children), true);
        entry.definition = Some(Box::new(KMutex::new(Definition {
            origin,
            access: DefinitionAccess::Private,
        })));
        self.tree(entry).into_ref().application()
    }

    fn expose_definition(&self, object: Object) -> Result<(), StorageError> {
        if !object.as_handle().is_canonical()
            && let ObjectView::Tree(tree) = object.view()
            && let Ok(entry) = self.tree_entry(*tree)
        {
            entry.expose_definition()?;
        }
        Ok(())
    }

    fn application_definition(&self, thunk: Thunk) -> Option<&TreeEntry> {
        let ThunkView::Application(application) = thunk.view() else {
            return None;
        };
        let entry = self.tree_entry(application.object_descriptor()).ok()?;
        entry.definition.as_ref()?;
        Some(entry)
    }

    pub fn private_application(&self, thunk: Thunk) -> Option<(Thunk, [Handle; 3])> {
        let entry = self.application_definition(thunk)?;
        let origin = {
            let definition = entry.definition.as_ref()?.lock();
            match definition.access {
                DefinitionAccess::Private => definition.origin?,
                _ => return None,
            }
        };
        let TreeBacking::Ready(backing) = &entry.backing else {
            unreachable!();
        };
        Some((
            origin,
            backing.read_handles().ok()?.as_ref().try_into().ok()?,
        ))
    }

    /// # Safety
    /// The caller must validate the coupon, the independence of the replay input, and that
    /// `state` is the private payload of this application's continuation.
    pub unsafe fn replace_application<T>(
        &self,
        thunk: Thunk,
        replay: Thunk,
        witness: Tree,
        owners: [Option<ObjectOwner>; 2],
        state: TreeRef,
        consume: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let entry = self.application_definition(thunk)?;
        let state_entry = self.tree_entry(state.object_descriptor()).ok()?;
        let TreeBacking::Deferred { state, .. } = &state_entry.backing else {
            return None;
        };
        let mut state = state.lock();
        if !matches!(
            *state,
            DeferredTree::Pending {
                producer: Some(_),
                exposed: false
            } | DeferredTree::Opaque { .. }
        ) {
            return None;
        }
        let mut definition = entry.definition.as_ref()?.lock();
        if !matches!(definition.access, DefinitionAccess::Private) {
            return None;
        }
        let function = consume()?;
        definition.access = DefinitionAccess::Replaced {
            replay,
            witness,
            _owners: owners,
        };
        *state = DeferredTree::Failed(StorageError::NotFound);
        Some(function)
    }

    pub fn application_recovery(&self, thunk: Thunk) -> Option<(Thunk, Tree)> {
        let entry = self.application_definition(thunk)?;
        match entry.definition.as_ref()?.lock().access {
            DefinitionAccess::Replaced {
                replay, witness, ..
            } => Some((replay, witness)),
            _ => None,
        }
    }

    /// # Safety
    /// Every entry must encode a handle with established naming provenance.
    pub unsafe fn add_owned_tree_backing(
        &self,
        data: ImmutableBytes,
    ) -> (Tree, Option<ObjectOwner>) {
        self.intern_tree(data, false)
    }

    fn intern_tree(&self, data: ImmutableBytes, retain: bool) -> (Tree, Option<ObjectOwner>) {
        if data.is_empty() {
            return (Tree::empty(), None);
        }
        if !MACHINE_NAMES {
            return self.intern_canonical_tree(data, retain);
        }
        let mut hash = self.inner.tree_hasher.build_hasher();
        data.for_each_chunk(|chunk| {
            for handle in chunk.as_chunks::<HANDLE_SIZE>().0 {
                hash.write(handle);
            }
        });
        let key = hash.finish();
        let existing = self
            .inner
            .tree_index
            .with(&key, |index| self.find_tree(index.get(&key)?, &data));
        let (tree, owner) = if let Some(tree) = existing {
            let entry = self.tree_entry(tree).expect("interned tree");
            let owner = match entry.owner() {
                Some(owner) if !retain => owner,
                Some(owner) => entry.install(owner, true),
                None => entry.install(self.tree_owner(&data).2, retain),
            };
            (tree, owner)
        } else {
            let (entry, owner) = self.ready_tree(data.clone(), retain);
            let (tree, inserted) = self.inner.tree_index.with(&key, |index| {
                let candidates = index.entry(key).or_default();
                if let Some(tree) = self.find_tree(candidates, &data) {
                    return (tree, false);
                }
                let tree = self.tree(entry);
                candidates.push(tree);
                (tree, true)
            });
            let owner = if inserted {
                owner
            } else {
                self.tree_entry(tree)
                    .expect("interned tree")
                    .install(owner, retain)
            };
            (tree, owner)
        };
        (
            tree,
            Some(ObjectOwner {
                backing: OwnedBacking::Tree(owner),
            }),
        )
    }

    fn intern_canonical_tree(
        &self,
        data: ImmutableBytes,
        retain: bool,
    ) -> (Tree, Option<ObjectOwner>) {
        let children = data.read_handles().expect("stored tree entries");
        let tree = Tree::canonical(&children).expect("canonical tree entries");
        let name = CanonicalHandle::try_from(tree).unwrap();
        let (entry, owner) = self.ready_tree(data, retain);
        let index = self.inner.canonicals.with(&name, |names| {
            *names.entry(name).or_insert_with(|| {
                let index = self.next(&self.inner.next_tree);
                self.inner.trees.insert(index, entry);
                index
            })
        });
        self.register_names([*tree.as_handle().as_bytes()]);
        let owner = self
            .tree_at(index)
            .expect("indexed Tree")
            .install(owner, retain);
        (
            tree,
            Some(ObjectOwner {
                backing: OwnedBacking::Tree(owner),
            }),
        )
    }

    fn find_tree(&self, candidates: &[Tree], data: &ImmutableBytes) -> Option<Tree> {
        candidates.iter().copied().find(|tree| {
            let existing = self.get_tree_backing(*tree).expect("interned tree");
            if existing.len() != data.len() {
                return false;
            }
            let mut left = existing.into_buf();
            let mut right = data.clone().into_buf();
            while left.has_remaining() {
                let count = left.chunk().len().min(right.chunk().len());
                if left.chunk()[..count] != right.chunk()[..count] {
                    return false;
                }
                left.advance(count);
                right.advance(count);
            }
            true
        })
    }

    fn index(&self, handle: &Handle) -> Result<usize, StorageError> {
        match handle.name() {
            Name::Canonical(_) => self
                .inner
                .canonicals
                .with(handle.as_bytes(), |canonicals| {
                    canonicals.get(handle.as_bytes()).copied()
                })
                .ok_or(StorageError::NotFound),
            Name::Machine { index, storage_id } if MACHINE_NAMES && storage_id == self.inner.id => {
                usize::try_from(index).map_err(|_| StorageError::NotFound)
            }
            Name::Machine { .. } => Err(StorageError::WrongStorage),
            _ => Err(StorageError::UnsupportedName),
        }
    }

    fn canonicalize_object(&self, object: Object) -> Result<CanonicalHandle, StorageError> {
        match object.view() {
            ObjectView::Blob(blob) => self.canonicalize_blob(*blob),
            ObjectView::Tree(tree) => self.canonicalize_tree_inner(*tree, Self::get_tree),
        }
    }

    fn referenced_tree(handle: Handle) -> Option<Tree> {
        let object = match handle.view() {
            HandleView::Object(object) => *object,
            HandleView::Ref(reference) => reference.object_descriptor(),
            HandleView::Thunk(thunk) => match thunk.view() {
                ThunkView::Identification(reference) => reference.object_descriptor(),
                ThunkView::Application(reference) | ThunkView::Selection(reference) => {
                    reference.object_descriptor().object()
                }
            },
            HandleView::Encode(encode) => {
                let thunk = match encode.view() {
                    EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
                };
                return Self::referenced_tree(thunk.into());
            }
        };
        match object.view() {
            ObjectView::Tree(tree) => Some(*tree),
            ObjectView::Blob(_) => None,
        }
    }

    fn canonicalize_tree_inner(
        &self,
        tree: Tree,
        read_children: ChildReader,
    ) -> Result<CanonicalHandle, StorageError> {
        if let Ok(canonical) = CanonicalHandle::try_from(tree) {
            return Ok(canonical);
        }
        let handle = tree.handle();
        if let Some(canonical) = self.alias(&handle) {
            return Ok(canonical);
        }
        struct Frame {
            tree: Tree,
            children: Box<[Handle]>,
            next: usize,
        }
        let mut active = HashSet::new();
        active.insert(*handle.as_bytes());
        let mut stack = alloc::vec![Frame {
            tree,
            children: read_children(self, tree)?,
            next: 0,
        }];
        while !stack.is_empty() {
            let next = {
                let frame = stack.last_mut().unwrap();
                if frame.next < frame.children.len() {
                    let child = frame.children[frame.next];
                    frame.next += 1;
                    Some(child)
                } else {
                    None
                }
            };
            if let Some(child) = next {
                if let Some(dependency) = Self::referenced_tree(child) {
                    let key = *dependency.as_handle().as_bytes();
                    if !dependency.as_handle().is_canonical()
                        && self.alias(dependency.as_handle()).is_none()
                    {
                        if !active.insert(key) {
                            return Err(StorageError::Cycle);
                        }
                        stack.push(Frame {
                            tree: dependency,
                            children: read_children(self, dependency)?,
                            next: 0,
                        });
                    }
                }
                continue;
            }
            let mut frame = stack.pop().unwrap();
            for child in &mut frame.children {
                *child = self.canonicalize_handle(*child)?;
            }
            let canonical = Tree::canonical(&frame.children).expect("canonical children");
            let canonical_handle = CanonicalHandle::try_from(canonical).unwrap();
            let existing = self.inner.canonicals.with(&canonical_handle, |canonicals| {
                canonicals.get(&canonical_handle).copied()
            });
            let index = existing.unwrap_or_else(|| {
                let (stored, _) = self.add_owned_tree(&frame.children);
                let index = self.index(stored.as_handle()).expect("new tree index");
                self.inner.canonicals.with(&canonical_handle, |canonicals| {
                    *canonicals.entry(canonical_handle).or_insert(index)
                })
            });
            let tagged = CanonicalHandle::try_from(canonical.tag_descriptor()).unwrap();
            if frame.tree.is_tag() {
                self.inner.canonicals.with(&tagged, |canonicals| {
                    canonicals.entry(tagged).or_insert(index);
                });
            }
            let canonical = if frame.tree.is_tag() {
                tagged
            } else {
                canonical_handle
            };
            self.cache_alias(frame.tree.handle(), canonical);
            active.remove(frame.tree.as_handle().as_bytes());
        }
        Ok(self.alias(&handle).unwrap())
    }

    fn canonicalize_handle(&self, handle: Handle) -> Result<Handle, StorageError> {
        match handle.view() {
            HandleView::Object(object) => Ok(self.canonicalize_object(*object)?.into()),
            HandleView::Ref(reference) => {
                let canonical: Handle = self
                    .canonicalize_object(reference.object_descriptor())?
                    .into();
                Ok(Object::try_from(canonical).unwrap().into_ref().into())
            }
            HandleView::Thunk(thunk) => Ok(self.canonicalize_thunk(*thunk)?.into()),
            HandleView::Encode(encode) => match encode.view() {
                EncodeView::Strict(thunk) => Ok(self.canonicalize_thunk(thunk)?.strict().into()),
                EncodeView::Shallow(thunk) => Ok(self.canonicalize_thunk(thunk)?.shallow().into()),
            },
        }
    }

    fn canonicalize_thunk(&self, thunk: Thunk) -> Result<Thunk, StorageError> {
        match thunk.view() {
            ThunkView::Identification(reference) => {
                let canonical = self.canonicalize_handle(reference.into())?;
                Ok(Ref::try_from(canonical).unwrap().identification())
            }
            ThunkView::Application(reference) => {
                let canonical = self.canonicalize_handle(reference.into())?;
                Ok(TreeRef::try_from(canonical).unwrap().application())
            }
            ThunkView::Selection(reference) => {
                let canonical = self.canonicalize_handle(reference.into())?;
                Ok(TreeRef::try_from(canonical).unwrap().selection())
            }
        }
    }
}

impl Storage for MemoryStorage {
    fn friendly_name(&self, value: Handle, labels: &[([u8; 32], String)]) -> String {
        self.inner
            .names
            .lock()
            .friendly_name(value, labels, |tree| self.present_children(tree))
    }

    fn identify(&self, bytes: &[u8; HANDLE_SIZE]) -> Result<Handle, StorageError> {
        let view = Handle::parse_ref(bytes).map_err(|_| StorageError::NotFound)?;
        if !matches!(view.view(), HandleBytesView::Object(_)) {
            return Err(StorageError::UnsupportedName);
        }
        if let Name::Literal(contents) = view.name() {
            return Ok(Blob::literal(contents).unwrap().into());
        }
        if view.byte_len() == 0 && bytes == Tree::empty().as_handle().as_bytes() {
            return Ok(Tree::empty().into());
        }
        if matches!(view.name(), Name::Machine { .. }) {
            let object = unsafe { Handle::parse(*bytes) }.map_err(|_| StorageError::NotFound)?;
            if let Ok(blob) = Blob::try_from(object) {
                self.pin_blob(blob)?;
                return Ok(object);
            }
            if let Ok(tree) = Tree::try_from(object) {
                let entry = self.tree_entry(tree)?;
                entry.expose_definition()?;
                if let TreeBacking::Deferred { state, .. } = &entry.backing {
                    match &mut *state.lock() {
                        DeferredTree::Pending { exposed, .. } => *exposed = true,
                        DeferredTree::Retired => return Err(StorageError::NotFound),
                        _ => {}
                    }
                }
                return Ok(object);
            }
            return Err(StorageError::NotFound);
        }
        self.inner
            .canonicals
            .with(bytes, |canonicals| {
                canonicals
                    .get_key_value(bytes)
                    .filter(|(_, index)| view.is_tree_data() || self.blob_present(**index))
                    .map(|(name, _)| (*name).into())
            })
            .ok_or(StorageError::NotFound)
    }

    fn canonicalize(&self, handle: Handle) -> Result<CanonicalHandle, StorageError> {
        self.canonicalize_handle(handle).map(CanonicalHandle)
    }

    fn add_blob(&self, data: &[u8]) -> Blob {
        if data.len() <= 30 {
            return Blob::literal(data).expect("literal size checked");
        }
        self.add_blob_backing(ImmutableBytes::new(data))
    }

    fn add_blob_backing(&self, data: ImmutableBytes) -> Blob {
        if data.len() <= 30 {
            return Blob::literal(&data.to_bytes()).unwrap();
        }
        if !MACHINE_NAMES {
            let blob = Blob::canonical(&data.to_bytes()).expect("blob exceeds handle length");
            self.admit_canonical_blob(blob, data);
            self.register_names([*blob.as_handle().as_bytes()]);
            return blob;
        }
        let index = self.next(&self.inner.next_blob);
        let handle = unsafe {
            Blob::named(
                Name::Machine {
                    index: index as u64,
                    storage_id: self.inner.id,
                },
                data.len() as u64,
                true,
            )
        }
        .expect("blob exceeds handle length");
        self.insert_blob(index, false, Arc::new(self.retain_backing(data)));
        handle
    }

    fn add_tree(&self, data: &[Handle]) -> Tree {
        unsafe { self.add_tree_backing(ImmutableBytes::from_handles(data)) }
    }

    fn tag_tree(&self, tree: Tree) -> Tree {
        let tag = tree.tag_descriptor();
        if !MACHINE_NAMES {
            let index = self.index(tree.as_handle()).expect("stored tag fields");
            let name = CanonicalHandle::try_from(tag).expect("canonical tag fields");
            self.inner.canonicals.with(&name, |names| {
                names.entry(name).or_insert(index);
            });
            self.register_names([*tag.as_handle().as_bytes()]);
        }
        tag
    }

    unsafe fn add_tree_backing(&self, data: ImmutableBytes) -> Tree {
        self.intern_tree(data, true).0
    }

    fn get_blob(&self, name: Blob) -> Result<Box<[u8]>, StorageError> {
        if let Some(bytes) = name.literal_bytes() {
            return Ok(bytes.into());
        }
        Ok(self.get_blob_backing(name)?.to_bytes())
    }

    fn get_tree(&self, name: Tree) -> Result<Box<[Handle]>, StorageError> {
        self.get_tree_backing(name)?.read_handles()
    }

    fn get_blob_backing(&self, name: Blob) -> Result<ImmutableBytes, StorageError> {
        self.pin_blob(name).map(|data| data.as_ref().clone())
    }

    fn pin_blob(&self, name: Blob) -> Result<Arc<ImmutableBytes>, StorageError> {
        if let Some(bytes) = name.literal_bytes() {
            return Ok(Arc::new(ImmutableBytes::new(bytes)));
        }
        let index = self.index(name.as_handle())?;
        let data = self.blob_backing(index)?;
        validate_blob(name, &data)?;
        Ok(data)
    }

    fn get_tree_backing(&self, name: Tree) -> Result<ImmutableBytes, StorageError> {
        if name.is_empty() && name.as_handle().same_encoding(&Tree::empty().into()) {
            return Ok(ImmutableBytes::new(&[]));
        }
        self.tree_entry(name)?
            .get(self)
            .map(|data| self.retain_backing(data))
    }

    fn canonicalize_blob(&self, blob: Blob) -> Result<CanonicalHandle, StorageError> {
        if blob.as_handle().comparability_bit() == Some(false) {
            return Err(StorageError::InvalidComparisonBit);
        }
        if blob.as_handle().value_bit() == Some(false) {
            return Err(StorageError::InvalidValueBit);
        }
        if let Ok(canonical) = CanonicalHandle::try_from(blob) {
            return Ok(canonical);
        }
        let index = self.index(blob.as_handle())?;
        let cached = self.alias(blob.as_handle());
        let canonical_handle = match cached {
            Some(name) => name,
            None => {
                let bytes = self.blob_backing(index)?;
                if blob.byte_len() != bytes.len() as u64 {
                    return Err(StorageError::LengthMismatch);
                }
                let canonical = Blob::canonical(&bytes.to_bytes()).expect("stored blob length");
                CanonicalHandle::try_from(canonical).expect("canonical blob")
            }
        };
        self.inner.canonicals.with(&canonical_handle, |names| {
            names.entry(canonical_handle).or_insert(index);
        });
        if cached.is_none() {
            self.cache_alias(blob.into(), canonical_handle);
        }
        Ok(canonical_handle)
    }

    fn canonicalize_tree(&self, tree: Tree) -> Result<CanonicalHandle, StorageError> {
        self.canonicalize_object(tree.object())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_names_do_not_require_a_ref_target_or_thunk_definition() {
        let storage = MemoryStorage::default();
        let target = Tree::canonical(&[Blob::literal(b"unavailable").unwrap().into()]).unwrap();
        let reference = target.into_ref();
        let children = [reference.into(), reference.application().into()];
        let tree = storage.add_tree(&children);
        let expected = Tree::canonical(&children).unwrap();

        let name = Handle::from(storage.canonicalize(tree.into()).unwrap());
        assert!(name.same_encoding(expected.as_handle()));
        assert!(matches!(
            storage.get_tree(target),
            Err(StorageError::NotFound)
        ));
    }

    #[cfg(not(feature = "no_machine_names"))]
    #[test]
    fn naming_a_tree_with_a_deferred_ref_leaves_it_deferred() {
        use core::sync::atomic::AtomicBool;

        let storage = MemoryStorage::default();
        let produced = Arc::new(AtomicBool::new(false));
        let flag = produced.clone();
        let contents = Blob::literal(b"contents").unwrap();
        let reference = unsafe {
            storage.defer_tree(1, true, true, move |_| {
                flag.store(true, Ordering::Relaxed);
                ImmutableBytes::from_handles(&[contents.into()])
            })
        }
        .unwrap();
        let tree = storage.add_tree(&[reference.into()]);
        let object = storage.identify(tree.as_handle().as_bytes()).unwrap();
        assert!(object.same_encoding(tree.as_handle()));
        assert!(storage.get_tree(tree).unwrap()[0].same_encoding(&reference.into()));
        assert!(matches!(
            storage.canonicalize_present(tree.into()),
            Err(StorageError::NotFound)
        ));
        assert!(!produced.load(Ordering::Relaxed));

        let children = storage.get_tree(reference.object_descriptor()).unwrap();
        assert!(children[0].same_encoding(contents.as_handle()));
        assert!(produced.load(Ordering::Relaxed));
    }

    #[cfg(feature = "no_machine_names")]
    #[test]
    fn no_machine_names_uses_canonical_handles_for_storage_values() {
        let storage = MemoryStorage::default();
        let payload = [7; 128];
        let blob = storage.add_blob(&payload);
        assert!(blob.as_handle().is_canonical());
        assert_eq!(storage.get_blob(blob).unwrap().as_ref(), &payload);

        let children = [blob.into_ref().into(), blob.into()];
        let expected = Tree::canonical(&children).unwrap();
        let tree = storage.add_tree(&children);
        assert!(tree.as_handle().same_encoding(expected.as_handle()));

        let unissued_tag = tree.tag_descriptor();
        assert!(
            storage
                .identify(unissued_tag.as_handle().as_bytes())
                .is_err()
        );
        let tag = storage.tag_tree(tree);
        let identified = storage.identify(tag.as_handle().as_bytes()).unwrap();
        assert!(identified.same_encoding(tag.as_handle()));
        assert!(storage.get_tree(tag).unwrap()[1].same_encoding(blob.as_handle()));

        let deferred =
            unsafe { storage.defer_tree(2, true, true, |_| panic!("read deferred tree")) };
        assert!(matches!(deferred, Err(StorageError::UnsupportedName)));
    }

    #[cfg(not(feature = "no_machine_names"))]
    #[test]
    fn application_definition_exposure_tracks_the_exact_name() {
        let storage = MemoryStorage::default();
        let fields = [Blob::literal(b"test").unwrap().into(); 3];
        let thunk = unsafe { storage.add_application_definition(&fields, None) };
        let distinct = unsafe { storage.add_application_definition(&fields, None) };
        let nested = unsafe { storage.add_application_definition(&fields, None) };
        let independent = unsafe { storage.add_application_definition(&fields, None) };
        let object = |thunk: Thunk| Handle::from(thunk).object_descriptor();
        let definition = |thunk: Thunk| {
            storage
                .tree_entry(Tree::try_from(object(thunk).handle()).unwrap())
                .unwrap()
                .definition
                .as_ref()
                .unwrap()
        };
        let encode = thunk.strict();
        assert!(storage.own(&storage, thunk.into()).unwrap().is_none());
        assert!(storage.own(&storage, encode.into()).unwrap().is_none());
        assert!(!matches!(
            definition(thunk).lock().access,
            DefinitionAccess::Exposed
        ));

        std::thread::scope(|threads| {
            threads.spawn(|| storage.expose_definition(object(thunk)).unwrap());
            threads.spawn(|| {
                let name = Handle::from(encode).object_descriptor();
                let handle = storage.identify(name.as_handle().as_bytes()).unwrap();
                assert!(storage.own(&storage, handle).unwrap().is_some());
                let tree = Tree::try_from(handle).unwrap();
                let actual = storage.get_tree(tree).unwrap();
                assert_eq!(actual.len(), fields.len());
                assert!(actual.iter().zip(fields).all(|(a, b)| a.same_encoding(&b)));
            });
        });

        assert!(matches!(
            definition(thunk).lock().access,
            DefinitionAccess::Exposed
        ));
        assert!(!matches!(
            definition(distinct).lock().access,
            DefinitionAccess::Exposed
        ));

        let reference: Handle = object(independent).into_ref().into();
        assert!(storage.own(&storage, reference).unwrap().is_none());
        assert!(matches!(
            definition(independent).lock().access,
            DefinitionAccess::Exposed
        ));

        let reference: Handle = object(nested).into_ref().into();
        let container = storage.add_tree(&[reference]);
        assert!(matches!(
            definition(nested).lock().access,
            DefinitionAccess::Exposed
        ));
        assert!(storage.get_tree(container).unwrap()[0].same_encoding(&reference));
        assert!(!matches!(
            definition(distinct).lock().access,
            DefinitionAccess::Exposed
        ));
    }

    #[test]
    fn apply_claim_retains_the_combination_object() {
        let storage = MemoryStorage::default();
        let literal = Blob::literal(b"test").unwrap().into();
        let thunk = unsafe { storage.add_application_definition(&[literal; 3], None) };
        let combination = Handle::from(thunk).object_descriptor().handle();
        let entry = storage
            .tree_entry(Tree::try_from(combination).unwrap())
            .unwrap();
        let owner = entry.owner().unwrap();
        let before = Arc::strong_count(&owner);

        let coupon = storage.certificate(2, combination, literal);
        let coupon_owner = storage.tree_entry(coupon).unwrap().owner().unwrap();
        assert!(coupon_owner.children.is_empty());
        assert_eq!(Arc::strong_count(&owner), before + 1);

        let claim = storage.certificate_claim(coupon).unwrap();
        let claim_owner = storage.tree_entry(claim).unwrap().owner().unwrap();
        assert!(matches!(&claim_owner.children[0].backing,
            OwnedBacking::Tree(subject) if Arc::ptr_eq(subject, &owner)));
    }
}
