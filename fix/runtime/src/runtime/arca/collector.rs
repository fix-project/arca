extern crate alloc;

use super::{CouponRequest, handles::read_backing};
use crate::handle::*;
use crate::storage::Storage;
use alloc::{
    alloc::{alloc_zeroed, dealloc, handle_alloc_error},
    collections::BTreeMap,
    vec,
    vec::Vec,
};
use bytes::Buf;
use common::util::spinlock::SpinLock;
use core::{alloc::Layout, ffi::c_void, ptr::NonNull, slice};
use fix::{DataType, EncodeType, ThunkType, ValueType};

const INVALID: u32 = u32::MAX;

struct Exchange<'a> {
    storage: &'a dyn Storage,
    handles: Vec<Handle>,
    author: Handle,
}

impl Exchange<'_> {
    fn get(&self, slot: u32) -> Option<Handle> {
        self.handles.get(slot as usize).copied()
    }

    fn insert(&mut self, handle: Handle) -> Option<u32> {
        let slot = u32::try_from(self.handles.len())
            .ok()
            .filter(|slot| *slot != INVALID)?;
        self.handles.try_reserve(1).ok()?;
        self.handles.push(handle);
        Some(slot)
    }

    fn child(&self, tree: Tree, index: usize) -> Option<Handle> {
        if index >= tree.len() {
            return None;
        }
        let data = self.storage.get_tree_backing(tree).ok()?;
        Some(read_backing(&data, index))
    }
}

unsafe extern "C" {
    fn fix_collector_create() -> NonNull<c_void>;
    fn fix_collector_destroy(instance: NonNull<c_void>);
    fn fix_collector_step(instance: NonNull<c_void>, exchange: *mut c_void) -> u32;
    fn fix_collector_exchange(exchange: *mut c_void) -> u32;
}

#[derive(Default)]
pub(crate) struct Collector(Option<NonNull<c_void>>);

impl Drop for Collector {
    fn drop(&mut self) {
        if let Some(instance) = self.0 {
            // The batch owns this instance and no exchange is active here.
            unsafe { fix_collector_destroy(instance) };
        }
    }
}

pub(super) fn collect(
    storage: &dyn Storage,
    request: CouponRequest,
    batch: Option<&mut Collector>,
) -> Option<Tree> {
    let combination = storage.add_tree(&[
        Blob::literal(&0u64.to_le_bytes()).unwrap().into(),
        request.author,
        request.rule,
        request.lhs,
        request.rhs,
        request.witnesses,
    ]);
    let mut exchange = Exchange {
        storage,
        handles: vec![combination.into()],
        author: request.author,
    };
    let context = (&mut exchange as *mut Exchange<'_>).cast();
    // Each step gets a fresh descriptor table. The checked Wasm entry point
    // accepts any page contents at its fixed memory size.
    let result = unsafe {
        match batch {
            Some(batch) => {
                let instance = *batch.0.get_or_insert_with(|| fix_collector_create());
                fix_collector_step(instance, context)
            }
            None => fix_collector_exchange(context),
        }
    };
    Tree::try_from(exchange.get(result)?).ok()
}

// The C trap target follows the kernel thread across storage waits and CPU migration.
static TRAPS: SpinLock<BTreeMap<usize, usize>> = SpinLock::new(BTreeMap::new());

#[unsafe(no_mangle)]
extern "C" fn fix_collector_set_trap(target: *mut c_void) {
    let tid = kernel::kthread::tid();
    let mut traps = TRAPS.lock();
    if target.is_null() {
        traps.remove(&tid);
    } else {
        assert!(traps.insert(tid, target as usize).is_none());
    }
}

#[unsafe(no_mangle)]
extern "C" fn fix_collector_trap_target() -> *mut c_void {
    TRAPS.lock()[&kernel::kthread::tid()] as *mut c_void
}

#[unsafe(no_mangle)]
extern "C" fn fix_collector_allocate(size: usize, align: usize) -> *mut u8 {
    let layout = Layout::from_size_align(size, align).unwrap();
    let data = unsafe { alloc_zeroed(layout) };
    if data.is_null() {
        handle_alloc_error(layout);
    }
    data
}

#[unsafe(no_mangle)]
unsafe extern "C" fn fix_collector_free(data: *mut u8, size: usize, align: usize) {
    unsafe { dealloc(data, Layout::from_size_align(size, align).unwrap()) };
}

macro_rules! import {
    ($name:ident($exchange:ident $(, $arg:ident: $type:ty)*) -> $result:ty $body:block) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(exchange: *mut c_void, $($arg: $type),*) -> $result {
            let $exchange = unsafe { &mut *exchange.cast::<Exchange<'_>>() };
            (|| -> Option<$result> { $body })().unwrap_or(<$result>::MAX)
        }
    };
}

import!(fix_collector_get_type(exchange, slot: u32) -> u32 {
    Some(match exchange.get(slot)?.view() {
        HandleView::Object(_) => ValueType::Object,
        HandleView::Ref(_) => ValueType::Ref,
        HandleView::Thunk(_) => ValueType::Thunk,
        HandleView::Encode(_) => ValueType::Encode,
    } as u32)
});

import!(fix_collector_get_data_type(exchange, slot: u32) -> u32 {
    let handle = exchange.get(slot)?;
    match handle.view() {
        HandleView::Object(_) | HandleView::Ref(_) => Some(if handle.is_tree_data() {
            DataType::Tree as u32
        } else {
            DataType::Blob as u32
        }),
        _ => None,
    }
});

import!(fix_collector_get_encode_type(exchange, slot: u32) -> u32 {
    Some(match Encode::try_from(exchange.get(slot)?).ok()?.view() {
        EncodeView::Strict(_) => EncodeType::Strict,
        EncodeView::Shallow(_) => EncodeType::Shallow,
    } as u32)
});

import!(fix_collector_get_thunk_type(exchange, slot: u32) -> u32 {
    let handle = exchange.get(slot)?;
    let thunk = match handle.view() {
        HandleView::Thunk(thunk) => *thunk,
        HandleView::Encode(encode) => match encode.view() {
            EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
        },
        _ => return None,
    };
    Some(match thunk.view() {
        ThunkView::Application(_) => ThunkType::Application,
        ThunkView::Selection(_) => ThunkType::Selection,
        ThunkView::Identification(_) => ThunkType::Identification,
    } as u32)
});

import!(fix_collector_is_tag(exchange, slot: u32) -> u32 {
    Some(u32::from(exchange.get(slot)?.as_bytes()[31] & 0x40 != 0))
});

import!(fix_collector_is_value(exchange, slot: u32) -> u32 {
    Some(u32::from(exchange.get(slot)?.is_value()))
});

import!(fix_collector_same_handle_bytes(exchange, lhs: u32, rhs: u32) -> u32 {
    Some(u32::from(exchange.get(lhs)?.same_encoding(&exchange.get(rhs)?)))
});

import!(fix_collector_equals(exchange, lhs: u32, rhs: u32) -> u32 {
    exchange.storage.equals(exchange.get(lhs)?, exchange.get(rhs)?).ok().map(u32::from)
});

import!(fix_collector_len(exchange, slot: u32) -> u64 {
    let handle = exchange.get(slot)?;
    match handle.view() {
        HandleView::Object(_) | HandleView::Ref(_) => Some(handle.len() as u64),
        _ => None,
    }
});

import!(fix_collector_get_tree_element(exchange, slot: u32, index: u32) -> u32 {
    let tree = Tree::try_from(exchange.get(slot)?).ok()?;
    exchange.insert(exchange.child(tree, index as usize)?)
});

import!(fix_collector_access_blob(exchange, slot: u32, offset: u32, dest: *mut u8, length: u32) -> u32 {
    let blob = Blob::try_from(exchange.get(slot)?).ok()?;
    let offset = offset as usize;
    fn copy(mut data: impl Buf, offset: usize, dest: &mut [u8]) -> Option<u32> {
        let count = dest.len().min(data.remaining().checked_sub(offset)?);
        data.advance(offset);
        data.copy_to_slice(&mut dest[..count]);
        Some(count as u32)
    }
    let dest = unsafe { slice::from_raw_parts_mut(dest, length as usize) };
    if let Some(bytes) = blob.literal_bytes() {
        copy(bytes, offset, dest)
    } else {
        copy(exchange.storage.get_blob_backing(blob).ok()?.into_buf(), offset, dest)
    }
});

import!(fix_collector_create_tree(exchange, source: *const u8, length: u32) -> u32 {
    let bytes = unsafe { slice::from_raw_parts(source, length as usize * 4) };
    let fields = bytes.as_chunks::<4>().0.iter().map(|entry| {
        exchange.get(u32::from_le_bytes(*entry))
    }).collect::<Option<Vec<_>>>()?;
    exchange.insert(exchange.storage.add_tree(&fields).into())
});

import!(fix_collector_create_blob_i64(exchange, value: u64) -> u32 {
    exchange.insert(Blob::literal(&value.to_le_bytes()).ok()?.into())
});

import!(fix_collector_create_ref(exchange, slot: u32) -> u32 {
    exchange.insert(Object::try_from(exchange.get(slot)?).ok()?.into_ref().into())
});

import!(fix_collector_create_tag(exchange, slot: u32) -> u32 {
    let tree = Tree::try_from(exchange.get(slot)?).ok()?;
    let author = exchange.child(tree, 0)?;
    if !author.same_encoding(&exchange.author) {
        return None;
    }
    exchange.insert(exchange.storage.tag_tree(tree).into())
});

import!(fix_collector_create_tag_unchecked(exchange, slot: u32) -> u32 {
    let tree = Tree::try_from(exchange.get(slot)?).ok()?;
    if tree.is_empty() {
        return None;
    }
    exchange.insert(exchange.storage.tag_tree(tree).into())
});

import!(fix_collector_create_application_thunk(exchange, slot: u32) -> u32 {
    let tree = Tree::try_from(exchange.get(slot)?).ok()?;
    exchange.insert(tree.into_ref().application().into())
});

import!(fix_collector_create_selection_thunk(exchange, slot: u32) -> u32 {
    let tree = Tree::try_from(exchange.get(slot)?).ok()?;
    exchange.insert(tree.into_ref().selection().into())
});

import!(fix_collector_create_identification_thunk(exchange, slot: u32) -> u32 {
    let reference = Ref::try_from(exchange.get(slot)?).ok()?;
    exchange.insert(reference.identification().into())
});

import!(fix_collector_create_strict_encode(exchange, slot: u32) -> u32 {
    exchange.insert(Thunk::try_from(exchange.get(slot)?).ok()?.strict().into())
});

import!(fix_collector_create_shallow_encode(exchange, slot: u32) -> u32 {
    exchange.insert(Thunk::try_from(exchange.get(slot)?).ok()?.shallow().into())
});

import!(fix_collector_clone(exchange, slot: u32) -> u32 {
    exchange.insert(exchange.get(slot)?)
});
