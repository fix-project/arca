use super::*;
use crate::platform::Mutex;
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec::Vec};
use fixrepository::{Repository, RepositoryError};
use memory::ShardedMap;

#[derive(Default)]
struct Publication {
    objects: Vec<(Object, Box<[u8]>)>,
    bytes: usize,
}

impl Publication {
    fn flush(&mut self, repository: &Repository) -> Result<(), RepositoryError> {
        let result = repository.publish_batch(&self.objects);
        self.objects.clear();
        self.bytes = 0;
        result
    }

    fn push(
        &mut self,
        repository: &Repository,
        object: Object,
        bytes: Box<[u8]>,
    ) -> Result<(), RepositoryError> {
        const MAX_OBJECTS: usize = 32;
        const MAX_BYTES: usize = 1 << 20;
        if self.bytes.saturating_add(bytes.len()) > MAX_BYTES {
            self.flush(repository)?;
        }
        if bytes.len() > MAX_BYTES {
            return repository.publish_batch(&[(object, bytes)]);
        }
        self.bytes += bytes.len();
        self.objects.push((object, bytes));
        if self.objects.len() == MAX_OBJECTS {
            self.flush(repository)?;
        }
        Ok(())
    }
}

/// None reports the start of a read; Some reports whether the read succeeded.
pub type LoadObserver = dyn Fn(Object, Option<bool>) + Send + Sync;

pub struct RepositoryStorage {
    repository: Repository,
    sources: Vec<Repository>,
    memory: memory::MemoryStorage,
    /// One gate per Object being read, so concurrent loads read it once.
    loading: ShardedMap<[u8; HANDLE_SIZE], Arc<Mutex<()>>>,
    load_observer: Mutex<Option<Arc<LoadObserver>>>,
    names_loaded: Mutex<bool>,
    todos: Mutex<BTreeMap<[u8; HANDLE_SIZE], Option<Handle>>>,
}

impl core::fmt::Debug for RepositoryStorage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RepositoryStorage")
            .field("repository", &self.repository)
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

impl AsRef<memory::MemoryStorage> for RepositoryStorage {
    fn as_ref(&self) -> &memory::MemoryStorage {
        &self.memory
    }
}

impl AsRef<memory::MemoryStorage> for Arc<RepositoryStorage> {
    fn as_ref(&self) -> &memory::MemoryStorage {
        &self.memory
    }
}

impl RepositoryStorage {
    pub fn preview(&self, value: Handle) -> Option<String> {
        let labels = self
            .repository
            .labels()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|label| Some((self.repository.label_name(&label).ok()?, label)))
            .collect::<Vec<_>>();
        friendly::Names::preview(value, &labels, |tree| self.get_tree(tree).ok())
    }

    pub fn new(repository: Repository) -> Self {
        Self {
            repository,
            sources: Vec::new(),
            memory: memory::MemoryStorage::default(),
            loading: ShardedMap::default(),
            load_observer: Mutex::new(None),
            names_loaded: Mutex::new(false),
            todos: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_source(mut self, source: Repository) -> Self {
        self.add_source(source);
        self
    }

    pub fn add_source(&mut self, source: Repository) {
        self.sources.push(source);
        *self.names_loaded.lock() = false;
    }

    /// Observe actual repository reads without materializing additional backing.
    pub fn observe_loads(&self, observer: Option<Arc<LoadObserver>>) {
        *self.load_observer.lock() = observer;
    }

    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    pub fn get_todo(&self, reference: Ref) -> Result<Option<Handle>, RepositoryError> {
        let mut todos = self.todos.lock();
        let name = *reference.object_descriptor().as_handle().as_bytes();
        if let Some(todo) = todos.get(&name) {
            return Ok(*todo);
        }
        let todo = self.repository.get_todo(reference)?;
        todos.insert(name, todo);
        Ok(todo)
    }

    pub fn set_todo(&self, reference: Ref, value: Handle) -> Result<(), RepositoryError> {
        let mut todos = self.todos.lock();
        self.repository.set_todo(reference, value)?;
        todos.insert(
            *reference.object_descriptor().as_handle().as_bytes(),
            Some(value),
        );
        Ok(())
    }

    pub fn invalidate_todo(&self, name: &[u8; HANDLE_SIZE]) {
        self.todos.lock().remove(name);
    }

    /// Expand a handle abbreviation across this repository and its local sources.
    pub fn resolve_name(&self, name: &str) -> Result<[u8; 32], RepositoryError> {
        self.repository
            .resolve_name_with_sources(name, self.sources.iter())
    }

    pub fn save(&self, handle: Handle) -> Result<Handle, RepositoryError> {
        let handle: Handle = self
            .memory
            .canonicalize(handle)
            .map_err(RepositoryError::Storage)?
            .into();
        let mut batch = Publication::default();
        let result = self.publish(handle, &mut batch);
        batch.flush(&self.repository)?;
        result?;
        Ok(handle)
    }

    /// Persist an Object already available in memory or a local source repository.
    pub fn persist_available(&self, bytes: &[u8; HANDLE_SIZE]) -> Result<bool, RepositoryError> {
        let Ok(handle) = self.identify(bytes) else {
            return Ok(false);
        };
        let object = Object::try_from(handle)?;
        let available = match object.view() {
            ObjectView::Blob(blob) => self.has_blob(*blob),
            ObjectView::Tree(tree) => self.has_tree(*tree),
        };
        if available {
            self.save(handle)?;
        }
        Ok(available)
    }

    fn publish(&self, handle: Handle, batch: &mut Publication) -> Result<(), RepositoryError> {
        self.memory.register_names([*handle.as_bytes()]);
        let object = match handle.view() {
            HandleView::Object(object) => *object,
            HandleView::Ref(reference) => reference.object_descriptor(),
            HandleView::Thunk(thunk) => return self.publish_thunk(*thunk, batch),
            HandleView::Encode(encode) => {
                return match encode.view() {
                    EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => {
                        self.publish_thunk(thunk, batch)
                    }
                };
            }
        };
        let is_tag = matches!(object.view(), ObjectView::Tree(tree) if tree.is_tag());
        if is_tag {
            batch.flush(&self.repository)?;
        } else if batch
            .objects
            .iter()
            .any(|(pending, _)| pending.as_handle().same_encoding(object.as_handle()))
        {
            return Ok(());
        }
        if self.repository.has_backing(object).unwrap_or(false) {
            if let Ok(tree) = Tree::try_from(handle)
                && tree.is_tag()
            {
                self.repository.index_tag(tree)?;
            }
            return Ok(());
        }
        if matches!(handle.view(), HandleView::Ref(_)) {
            let resident = match object.view() {
                ObjectView::Blob(blob) => self.memory.has_blob(*blob),
                ObjectView::Tree(tree) => self.memory.has_tree(*tree),
            };
            if !resident && self.repository.lookup(handle.as_bytes()).is_ok() {
                return Ok(());
            }
        }
        let bytes = match object.view() {
            ObjectView::Blob(blob) => self.get_blob(*blob).map_err(RepositoryError::Storage)?,
            ObjectView::Tree(tree) => {
                let children = self.get_tree(*tree).map_err(RepositoryError::Storage)?;
                for child in &children {
                    self.publish(*child, batch)?;
                }
                children
                    .iter()
                    .flat_map(|child| *child.as_bytes())
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            }
        };
        if is_tag {
            batch.flush(&self.repository)?;
            self.repository.publish(object.into(), &bytes)
        } else {
            batch.push(&self.repository, object, bytes)
        }
    }

    fn load_object(&self, object: Object) -> bool {
        match object.view() {
            ObjectView::Blob(blob) => self.pin_blob(*blob).is_ok(),
            ObjectView::Tree(tree) => self
                .load_canonical(
                    object,
                    || self.memory.contains((*tree).into()).then_some(()),
                    |bytes| {
                        unsafe { self.memory.insert_canonical(object, bytes) };
                        Some(())
                    },
                )
                .is_some(),
        }
    }

    fn load_canonical<T>(
        &self,
        object: Object,
        resident: impl Fn() -> Option<T>,
        admit: impl FnOnce(ImmutableBytes) -> Option<T>,
    ) -> Option<T> {
        if let Some(value) = resident() {
            return Some(value);
        }
        let handle: Handle = object.into();
        if !matches!(handle.name(), Name::Canonical(_)) {
            return None;
        }
        let key = *handle.as_bytes();
        let gate = self
            .loading
            .with(&key, |loading| loading.entry(key).or_default().clone());
        let _loading = gate.lock();
        if let Some(value) = resident() {
            return Some(value);
        }
        let observer = self.load_observer.lock().clone();
        if let Some(observer) = &observer {
            observer(object, None);
        }
        let read = |repository: &Repository| match object.view() {
            ObjectView::Blob(blob) => repository.read_blob(*blob),
            ObjectView::Tree(tree) => repository.read_tree(*tree).map(|children| {
                children
                    .iter()
                    .flat_map(|child| *child.as_bytes())
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            }),
        };
        let bytes = read(&self.repository).or_else(|error| {
            if matches!(
                error,
                RepositoryError::MissingObject { .. } | RepositoryError::MissingBacking { .. }
            ) {
                for source in &self.sources {
                    if let Ok(bytes) = read(source) {
                        return Ok(bytes);
                    }
                }
            }
            Err(error)
        });
        let value = bytes
            .ok()
            .and_then(|bytes| admit(ImmutableBytes::new(&bytes)));
        self.loading.with(&key, |loading| loading.remove(&key));
        if let Some(observer) = observer {
            observer(object, Some(value.is_some()));
        }
        value
    }

    fn publish_thunk(&self, thunk: Thunk, batch: &mut Publication) -> Result<(), RepositoryError> {
        let backing = match thunk.view() {
            ThunkView::Identification(reference) => reference.into(),
            ThunkView::Application(reference) | ThunkView::Selection(reference) => reference.into(),
        };
        self.publish(backing, batch)
    }
}

impl Storage for RepositoryStorage {
    fn friendly_name(&self, value: Handle, labels: &[([u8; 32], String)]) -> String {
        let mut loaded = self.names_loaded.lock();
        if !*loaded {
            for repository in core::iter::once(&self.repository).chain(&self.sources) {
                let Ok(names) = repository.inventory() else {
                    return alloc::format!("{value}");
                };
                self.memory
                    .register_names(names.iter().map(|name| *name.as_bytes()));
            }
            *loaded = true;
        }
        drop(loaded);
        self.memory.friendly_name(value, labels)
    }

    fn identify(&self, bytes: &[u8; HANDLE_SIZE]) -> Result<Handle, StorageError> {
        self.memory.identify(bytes).or_else(|_| {
            if Handle::parse_ref(bytes)
                .is_ok_and(|view| matches!(view.name(), Name::Machine { .. }))
            {
                let handle =
                    unsafe { Handle::parse(*bytes) }.map_err(|_| StorageError::NotFound)?;
                let blob = Blob::try_from(handle).map_err(|_| StorageError::NotFound)?;
                self.pin_blob(blob)?;
                return Ok(handle);
            }
            self.repository
                .lookup(bytes)
                .or_else(|error| {
                    self.sources
                        .iter()
                        .find_map(|source| source.lookup(bytes).ok())
                        .ok_or(error)
                })
                .map_err(|_| StorageError::NotFound)
        })
    }

    fn load(&self, handle: Handle) {
        let mut pending = alloc::vec![handle];
        let mut visited = hashbrown::HashSet::new();
        while let Some(handle) = pending.pop() {
            let HandleView::Object(object) = handle.view() else {
                continue;
            };
            if visited.insert(*handle.as_bytes())
                && self.load_object(*object)
                && let ObjectView::Tree(tree) = object.view()
                && let Some(children) = self.memory.present_children(*tree)
            {
                pending.extend(children);
            }
        }
    }

    fn has_blob(&self, name: Blob) -> bool {
        if self.memory.has_blob(name) {
            return true;
        }
        let name = self.memory.saved_blob(name).unwrap_or(name);
        self.repository.has_backing(name.object()).unwrap_or(false)
            || self
                .sources
                .iter()
                .any(|source| source.has_backing(name.object()).unwrap_or(false))
    }
    fn has_tree(&self, name: Tree) -> bool {
        self.memory.has_tree(name)
            || self.repository.has_backing(name.into()).unwrap_or(false)
            || self
                .sources
                .iter()
                .any(|source| source.has_backing(name.into()).unwrap_or(false))
    }

    fn canonicalize(&self, handle: Handle) -> Result<CanonicalHandle, StorageError> {
        self.memory.canonicalize(handle)
    }

    fn add_blob(&self, bytes: &[u8]) -> Blob {
        self.memory.add_blob(bytes)
    }
    fn add_blob_backing(&self, data: ImmutableBytes) -> Blob {
        self.memory.add_blob_backing(data)
    }
    fn add_tree(&self, children: &[Handle]) -> Tree {
        self.memory.add_tree(children)
    }

    fn tag_tree(&self, tree: Tree) -> Tree {
        self.memory.tag_tree(tree)
    }
    unsafe fn add_tree_backing(&self, data: ImmutableBytes) -> Tree {
        unsafe { self.memory.add_tree_backing(data) }
    }
    fn get_blob(&self, blob: Blob) -> Result<Box<[u8]>, StorageError> {
        Ok(self.get_blob_backing(blob)?.to_bytes())
    }
    fn get_tree(&self, tree: Tree) -> Result<Box<[Handle]>, StorageError> {
        self.get_tree_backing(tree)?.read_handles()
    }
    fn get_blob_backing(&self, blob: Blob) -> Result<ImmutableBytes, StorageError> {
        self.pin_blob(blob).map(|backing| backing.as_ref().clone())
    }

    fn pin_blob(&self, blob: Blob) -> Result<Arc<ImmutableBytes>, StorageError> {
        match self.memory.pin_blob(blob) {
            Err(StorageError::NotFound) => {}
            result => return result,
        }
        if let Some(saved) = self.memory.saved_blob(blob) {
            return self
                .load_canonical(
                    saved.into(),
                    || self.memory.pin_blob(blob).ok(),
                    |bytes| self.memory.restore_saved_blob(blob, saved, bytes),
                )
                .ok_or(StorageError::NotFound);
        }
        self.load_canonical(
            blob.into(),
            || self.memory.pin_blob(blob).ok(),
            |bytes| {
                let backing = self.memory.admit_canonical_blob(blob, bytes);
                self.memory.register_names([*blob.as_handle().as_bytes()]);
                Some(backing)
            },
        )
        .ok_or(StorageError::NotFound)
    }

    fn evict_blob(&self, blob: Blob, saved: Option<Blob>) -> bool {
        let saved = saved.unwrap_or(blob);
        matches!(saved.as_handle().name(), Name::Canonical(_))
            && self
                .memory
                .evict_saved_blob(blob, saved, || self.repository.read_blob(saved).is_ok())
    }

    fn get_tree_backing(&self, tree: Tree) -> Result<ImmutableBytes, StorageError> {
        self.memory.get_tree_backing(tree).or_else(|_| {
            self.load_object(tree.into());
            self.memory.get_tree_backing(tree)
        })
    }
    fn canonicalize_blob(&self, blob: Blob) -> Result<CanonicalHandle, StorageError> {
        self.memory.canonicalize_blob(blob)
    }
    fn canonicalize_tree(&self, tree: Tree) -> Result<CanonicalHandle, StorageError> {
        self.memory.canonicalize_tree(tree)
    }
}
