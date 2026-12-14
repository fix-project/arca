use crate::continuation::receive;
use crate::continuation::{Operation, operation};
use arca::{Blob, Entry, Table, Value, Word};
use arca::{Runtime as _, Tuple};
use arcane::{
    __MODE_read_only, __MODE_read_write, __NR_length, __TYPE_table, arca_argument,
    arca_blob_create, arca_blob_read, arca_entry, arca_mmap, arca_mprotect, arca_table_map, arcad,
};

use crate::handles::Reference;
use crate::handles::{self, Query};
use core::ffi::{CStr, c_char, c_uint, c_void};
use fixhandle::HANDLE_SIZE;
use fixtypes::{DataType, EncodeType, ThunkType, ValueType};

use user::Runtime;
use user::error::log as arca_log;
use user::error::log_int as arca_log_int;

/// # Safety
/// `bytes` must encode a Handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_blob_i32(result: Reference, val: u32) {
    let bytes = val.to_le_bytes();
    unsafe { fixpoint_create_blob(result, &bytes) }
}

/// # Safety
/// `bytes` must encode a Handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_blob_i64(result: Reference, val: u64) {
    let bytes = val.to_le_bytes();
    unsafe { fixpoint_create_blob(result, &bytes) }
}

/// Attaches a blob to a region of memory.  Returns the size (in bytes) of the mapped blob.
///
/// # Safety
///
/// `addr` must start a reserved memory slot containing `old_size` mapped bytes.
/// No Rust references may point into the slot.
#[inline]
pub unsafe extern "C" fn fixpoint_attach_blob(
    handle: Reference,
    addr: *mut c_void,
    old_size: usize,
) -> usize {
    if !unsafe { fixpoint_is_blob_obj(handle) } {
        arca_log("attach_blob: handle does not refer to a BlobObject");
        panic!()
    }

    let blob = match crate::locals::local_address(handles::address(handle)) {
        Some(address) => crate::locals::backing(address),
        None => operation(Operation::GetBlob)
            .reference(handle)
            .call_with_current_continuation(),
    };
    let len = unsafe { fixpoint_len(handle) };
    assert!(len <= crate::rt::PAYLOAD_SIZE);
    unsafe {
        attach_data(
            blob,
            addr.cast(),
            old_size,
            len,
            len.next_multiple_of(crate::rt::PAGE_SIZE as usize),
        )
    };
    len
}

pub unsafe extern "C" fn fixpoint_attach_tree_bytes(
    handle: Reference,
    addr: *mut c_void,
    old_size: usize,
) -> usize {
    require_privilege();
    assert!(unsafe { fixpoint_is_object(handle) && fixpoint_is_tree(handle) });
    let bytes = unsafe { fixpoint_len(handle) }
        .checked_mul(HANDLE_SIZE)
        .expect("Tree byte length overflow");
    if bytes == 0 {
        unsafe { crate::rt::replace_region(addr.cast(), old_size, 0) };
        return 0;
    }
    crate::locals::lift(&[handle]);
    let tree: Value<Runtime> = operation(Operation::GetTree)
        .reference(handle)
        .call_with_current_continuation();
    unsafe {
        attach_data(
            tree,
            addr.cast(),
            old_size,
            bytes,
            bytes.next_multiple_of(crate::rt::PAGE_SIZE as usize),
        )
    };
    bytes
}

unsafe fn attach_data(
    data: Value<Runtime>,
    addr: *mut u8,
    old_size: usize,
    len: usize,
    size: usize,
) {
    unsafe {
        crate::rt::replace_region(addr, old_size, 0);
        map_data(data, addr, len, size);
    }
}

pub(crate) unsafe fn map_data(data: Value<Runtime>, addr: *mut u8, len: usize, size: usize) {
    assert!(len <= size && size.is_multiple_of(4096));
    if (addr as usize) < crate::rt::LOCAL_BASE {
        crate::memory::mapping(addr as usize, size, false);
    }
    unsafe fn map(value: Value<Runtime>, address: *mut u8) {
        let (datatype, data) = match value {
            Value::Page(page) => {
                assert_eq!(page.len(), 4096);
                (arcane::__TYPE_page, page.into_inner().into_raw())
            }
            Value::Table(table) => (arcane::__TYPE_table, table.into_inner().into_raw()),
            _ => panic!("expected mapping"),
        };
        let mut entry = arca_entry {
            mode: __MODE_read_only,
            datatype,
            data: data as usize,
        };
        assert_eq!(unsafe { arca_mmap(address.cast(), &mut entry) }, 0);
        if entry.datatype != arcane::__TYPE_null {
            assert_eq!(unsafe { arcane::arca_drop(entry.data as i64) }, 0);
        }
    }
    if len != 0 {
        match data {
            Value::Tuple(mut chunks) => {
                assert!(chunks.len() <= 4);
                for index in 0..len.div_ceil(1 << 30) {
                    unsafe {
                        map(chunks.take(index), addr.add(index << 30));
                    }
                }
            }
            value => unsafe { map(value, addr) },
        }
    }
    let mapped = len.next_multiple_of(4096);
    if size > mapped {
        unsafe { crate::rt::map_region(addr.add(mapped), size - mapped, __MODE_read_only) }
            .expect("attachment padding failed");
    }
}

pub unsafe fn detach_data(addr: *mut u8, size: usize, copy: bool) {
    if copy {
        for offset in (0..size).step_by(4096) {
            assert_eq!(
                unsafe { arca_mprotect(addr.add(offset).cast(), __MODE_read_write as i32) },
                0
            );
        }
    } else {
        assert!(unsafe { crate::rt::map_region(addr, size, arcane::__MODE_none) }.is_some());
    }
}

/// Creates a blob from a region of memory.  Returns the handle,
///
/// # Safety
///
/// [addr] must refer to an region of memory which is large enough for the specified [len];  
#[inline]
pub unsafe fn fixpoint_create_blob(result: Reference, slice: &[u8]) {
    unsafe { create_blob_from_memory(result, slice.as_ptr(), slice.len(), true) }
}

/// # Safety
/// The region at `data` must contain `len` readable bytes.
/// When `copy` is false, a region larger than 30 bytes must start at a memory slot.
#[inline]
pub(crate) unsafe fn create_blob_from_memory(
    result: Reference,
    data: *const u8,
    len: usize,
    copy: bool,
) {
    if len == 0 {
        unsafe { core::ptr::write_bytes(result, 0, HANDLE_SIZE) };
        return;
    }
    if len <= 30 {
        let cell = handles::address(result);
        unsafe {
            core::ptr::write_bytes(cell as *mut u8, 0, HANDLE_SIZE);
            crate::rt::copy_guest_bytes(data as usize, cell, len);
            *((cell + 30) as *mut u8) = len as u8;
        }
        return;
    }
    if crate::memory::ACCOUNTING_ENABLED {
        crate::memory::charge(fixhandle::accounting::object(len));
    }
    let address = crate::locals::region();
    let mapped = len.next_multiple_of(4096);
    let (data, old_size) = if copy {
        unsafe {
            map_local(address as *mut u8, len);
            crate::rt::copy_guest_bytes(data as usize, address, len);
        }
        (address as *const u8, mapped)
    } else {
        (data, 0)
    };
    let backing = if copy {
        unsafe { seal(address as *mut u8, len) }
    } else {
        let backing = unsafe { snapshot_tree(data, len) };
        unsafe { attach_data(backing.clone(), address as *mut u8, old_size, len, mapped) };
        backing
    };
    unsafe {
        crate::locals::create(result, backing, address, len, 0x800f, 0, 0);
    }
}

/// Maps zeroed private pages for `len` bytes that the caller will write.
///
/// # Safety
/// `addr` must start an unmapped local-data region.
pub(crate) unsafe fn map_local(addr: *mut u8, len: usize) {
    let bytes = len.next_multiple_of(4096);
    if bytes != 0 {
        let mode = __MODE_read_write | arcane::__MODE_eager;
        let mapped = unsafe { arcane::arca_compat_mmap(addr.cast(), bytes, mode) };
        assert_eq!(mapped, bytes as i64, "local data allocation failed");
    }
}

/// # Safety
/// `addr` must start a local-data region whose first `len` bytes are mapped writable.
unsafe fn seal(addr: *mut u8, len: usize) -> Value<Runtime> {
    if len == 0 || len > 4096 {
        let backing = unsafe { snapshot_tree(addr, len) };
        let mapped = len.next_multiple_of(4096);
        unsafe { attach_data(backing.clone(), addr, mapped, len, mapped) };
        return backing;
    }
    let mut entry = arca_entry {
        mode: arcane::__MODE_none,
        datatype: arcane::__TYPE_null,
        data: 4096,
    };
    assert_eq!(unsafe { arca_mmap(addr.cast(), &mut entry) }, 0);
    assert_eq!(entry.datatype, arcane::__TYPE_page);
    let page =
        arca::Page::<Runtime>::from_inner(user::Ref::from_raw(u32::try_from(entry.data).unwrap()));
    let backing = page.clone();
    entry = arca_entry {
        mode: __MODE_read_only,
        datatype: arcane::__TYPE_page,
        data: page.into_inner().into_raw() as usize,
    };
    assert_eq!(unsafe { arca_mmap(addr.cast(), &mut entry) }, 0);
    assert_eq!(entry.datatype, arcane::__TYPE_null);
    backing.into()
}

/// # Safety
/// `slice` must contain packed handles at the start of a local-data region.
pub unsafe fn fixpoint_create_tree(result: Reference, slice: &[u8]) {
    assert!(slice.len().is_multiple_of(HANDLE_SIZE));
    let mut metadata = 0xa00fu16;
    let mut children = 0;
    for offset in (0..slice.len()).step_by(HANDLE_SIZE) {
        let cell = slice.as_ptr() as usize + offset;
        if let Some(address) = crate::locals::local_address(cell) {
            children |= crate::locals::bit(address);
        }
        if unsafe { handles::query_cell(cell, Query::Comparable) } == 0 {
            metadata &= !4;
        }
        if unsafe { handles::query_cell(cell, Query::Value) } == 0 {
            metadata &= !8;
        }
    }
    let address = slice.as_ptr() as usize;
    let backing = unsafe { seal(address as *mut u8, slice.len()) };
    unsafe {
        crate::locals::create(
            result,
            backing,
            address,
            slice.len(),
            metadata,
            if crate::memory::ACCOUNTING_ENABLED {
                fixhandle::accounting::mapping(slice.len())
            } else {
                0
            },
            children,
        );
    }
}

pub unsafe fn snapshot_tree(addr: *const u8, len: usize) -> Value<Runtime> {
    const CHUNK: usize = 1 << 30;
    assert_eq!(addr as usize % CHUNK, 0);
    if len == 0 {
        return arca::Page::<Runtime>::new(4096).into();
    }
    let mut chunks = Tuple::<Runtime>::new(len.div_ceil(CHUNK).max(1));
    for index in 0..chunks.len() {
        let used = (len - index * CHUNK).min(CHUNK);
        let position = addr.wrapping_add(index * CHUNK);
        let mut raw = arca_entry {
            mode: arcane::__MODE_none,
            datatype: arcane::__TYPE_null,
            data: if len > CHUNK {
                CHUNK
            } else if used <= 4096 {
                4096
            } else if used <= 1 << 21 {
                1 << 21
            } else {
                CHUNK
            },
        };
        assert_eq!(
            unsafe { arca_mmap(position.cast_mut().cast(), &mut raw) },
            0
        );
        let reference = user::Ref::from_raw(u32::try_from(raw.data).unwrap());
        let mut source = match (raw.datatype, raw.mode) {
            (arcane::__TYPE_page, arcane::__MODE_read_only) => {
                Entry::ROPage(arca::Page::from_inner(reference))
            }
            (arcane::__TYPE_page, arcane::__MODE_read_write) => {
                Entry::RWPage(arca::Page::from_inner(reference))
            }
            (arcane::__TYPE_table, arcane::__MODE_read_only) => {
                Entry::ROTable(Table::from_inner(reference))
            }
            (arcane::__TYPE_table, arcane::__MODE_read_write) => {
                Entry::RWTable(Table::from_inner(reference))
            }
            _ => panic!("missing tree mapping"),
        };
        let snapshot: Value<Runtime> = match snapshot_tree_entry(&mut source, used) {
            Entry::ROPage(page) => page.into(),
            Entry::ROTable(table) => table.into(),
            _ => unreachable!(),
        };
        raw.data = match source {
            Entry::ROPage(page) | Entry::RWPage(page) => page.into_inner().into_raw() as usize,
            Entry::ROTable(table) | Entry::RWTable(table) => table.into_inner().into_raw() as usize,
            Entry::Null(_) => unreachable!(),
        };
        assert_eq!(
            unsafe { arca_mmap(position.cast_mut().cast(), &mut raw) },
            0
        );
        chunks.set(index, snapshot);
    }
    if chunks.len() == 1 {
        chunks.take(0)
    } else {
        chunks.into()
    }
}

fn snapshot_tree_entry(source: &mut Entry<Runtime>, len: usize) -> Entry<Runtime> {
    match source {
        Entry::ROTable(table) | Entry::RWTable(table) => {
            let mut result = Table::<Runtime>::new(table.len());
            let span = table.len() / 512;
            for index in 0..len.div_ceil(span) {
                let mut entry = table.take(index).expect("tree mapping");
                result
                    .set(
                        index,
                        snapshot_tree_entry(&mut entry, (len - index * span).min(span)),
                    )
                    .expect("tree mapping");
                table.set(index, entry).expect("tree mapping");
            }
            Entry::ROTable(result)
        }
        Entry::ROPage(page) | Entry::RWPage(page) => {
            assert_eq!(page.len(), 4096);
            Entry::ROPage(page.clone())
        }
        Entry::Null(_) => panic!("missing tree mapping"),
    }
}

/// # Safety
/// `tree` must refer to a Tree Object supplied by the Shell.
pub unsafe fn fixpoint_create_tag(result: Reference, tree: Reference) {
    crate::locals::lift(&[tree]);
    assert!(unsafe { fixpoint_len(tree) } != 0, "missing tag author");
    receive(result, operation(Operation::CreateTag).reference(tree))
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_get_type(bytes: Reference) -> ValueType {
    match unsafe { handles::query(bytes, Query::Type) } {
        0 => ValueType::Object,
        1 => ValueType::Ref,
        2 => ValueType::Thunk,
        3 => ValueType::Encode,
        _ => panic!("invalid value type"),
    }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_get_data_type(bytes: Reference) -> DataType {
    match unsafe { handles::query(bytes, Query::DataType) } {
        0 => DataType::Blob,
        1 => DataType::Tree,
        _ => panic!("get_data_type: expected Object or Ref"),
    }
}

/// # Safety
/// `handle` must be a handle supplied by the runtime.
pub unsafe fn fixpoint_get_thunk_type(handle: Reference) -> ThunkType {
    require_privilege();
    match unsafe { handles::query(handle, Query::ThunkType) } {
        0 => ThunkType::Application,
        1 => ThunkType::Selection,
        2 => ThunkType::Identification,
        _ => panic!("get_thunk_type: expected Thunk or Encode"),
    }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_get_encode_type(bytes: Reference) -> EncodeType {
    match unsafe { handles::query(bytes, Query::EncodeType) } {
        0 => EncodeType::Strict,
        1 => EncodeType::Shallow,
        _ => panic!("get_encode_type: expected Encode"),
    }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_blob_obj(bytes: Reference) -> bool {
    unsafe { fixpoint_is_object(bytes) && fixpoint_is_blob(bytes) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_blob(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::DataType) }) == 0
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_tree(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::DataType) }) == 1
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_object(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::Type) }) == 0
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_data(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::Type) }) < 2
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_tag(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::Tag) }) == 1
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_comparable(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::Comparable) }) == 1
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_is_value(bytes: Reference) -> bool {
    (unsafe { handles::query(bytes, Query::Value) }) == 1
}

static mut PRIVILEGED: bool = false;

pub(crate) fn clear_privilege_cache() {
    unsafe { PRIVILEGED = false };
}

pub(crate) fn require_privilege() {
    if unsafe { PRIVILEGED } {
        return;
    }
    let privileged: Word<Runtime> = operation(Operation::IsPrivileged)
        .call_with_current_continuation()
        .try_into()
        .expect("is_privileged: return type is not a word");
    if privileged.read() != 1 {
        crate::continuation::trap(crate::rt::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
    }
    unsafe { PRIVILEGED = true };
}

/// # Safety
/// `handle` must have been supplied by the runtime.
pub unsafe fn fixpoint_unsound_handle_bytes(result: Reference, handle: Reference) {
    crate::locals::lift(&[handle]);
    receive(
        result,
        operation(Operation::UnsoundHandleBytes).reference(handle),
    )
}

/// # Safety
/// Both operands must be Handles supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_equals(lhs: Reference, rhs: Reference) -> bool {
    crate::locals::lift(&[lhs, rhs]);
    assert!(
        unsafe { fixpoint_is_comparable(lhs) && fixpoint_is_comparable(rhs) },
        "equals: non-comparable operand"
    );
    let result: Word<Runtime> = operation(Operation::Equals)
        .reference(lhs)
        .reference(rhs)
        .call_with_current_continuation()
        .try_into()
        .expect("equals: return type is not a word");

    let result = result.read();
    result == 1
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_ref(result: Reference, bytes: Reference) {
    assert!(
        unsafe { fixpoint_is_object(bytes) },
        "create_ref: expected Object"
    );
    unsafe { handles::transform(result, bytes, 0x10) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_identification_thunk(result: Reference, bytes: Reference) {
    assert!(
        unsafe { fixpoint_is_data(bytes) },
        "identification: expected Object or Ref"
    );
    unsafe { handles::transform(result, bytes, 0x18) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_application_thunk(result: Reference, bytes: Reference) {
    assert!(
        unsafe { fixpoint_is_tree(bytes) },
        "application: expected Tree Object or Ref"
    );
    unsafe { handles::transform(result, bytes, 0x14) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_selection_thunk(result: Reference, bytes: Reference) {
    assert!(
        unsafe { fixpoint_is_tree(bytes) },
        "selection: expected Tree Object or Ref"
    );
    unsafe { handles::transform(result, bytes, 0x1c) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_strict_encode(result: Reference, bytes: Reference) {
    assert_eq!(
        unsafe { fixpoint_get_type(bytes) },
        ValueType::Thunk,
        "strict: expected Thunk"
    );
    unsafe { handles::transform(result, bytes, 1) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_create_shallow_encode(result: Reference, bytes: Reference) {
    assert_eq!(
        unsafe { fixpoint_get_type(bytes) },
        ValueType::Thunk,
        "shallow: expected Thunk"
    );
    unsafe { handles::transform(result, bytes, 2) }
}

/// # Safety
/// `bytes` must be a handle supplied by the runtime.
#[inline]
pub unsafe extern "C" fn fixpoint_len(bytes: Reference) -> usize {
    let length = unsafe { handles::query(bytes, Query::Length) };
    assert_ne!(length, usize::MAX, "len: expected Object or Ref");
    length
}

// void __assert_fail(const char * assertion, const char * file, unsigned int line, const char * function);
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __assert_fail(
    assertion: *const c_char,
    file: *const c_char,
    line: c_uint,
    function: *const c_char,
) -> ! {
    unsafe {
        let assertion = CStr::from_ptr(assertion).display();
        let file = CStr::from_ptr(file).display();
        let function = CStr::from_ptr(function).display();
        panic!("assertion failed at {file}:{line} in {function}: {assertion}");
    }
}
