use crate::handles::{self, Reference};
use crate::rt::PRIVATE_BASE;

pub const BASE: usize = crate::rt::HANDLE_BASE;
const CAPACITY: u32 = (crate::rt::PAYLOAD_SIZE / fixhandle::HANDLE_SIZE) as u32;
const BITMAP_BYTES: usize = CAPACITY as usize / 8;
const CLOSED: usize = PRIVATE_BASE;
const CHANGED: usize = CLOSED + BITMAP_BYTES;
const LOCAL: usize = CHANGED + BITMAP_BYTES;
const SCRATCH: usize = LOCAL + BITMAP_BYTES;
pub const PRIVATE_END: usize = SCRATCH + CAPACITY as usize * 4;

static mut SLOTS: fixhandle::descriptors::Descriptors = fixhandle::descriptors::Descriptors::new();
/// Descriptors whose bitmap entries are mapped.
static mut COVERED: u32 = 0;
static mut SCRATCH_BYTES: usize = 0;
static mut ALL_CHANGED: bool = true;
static mut CHANGED_END: u32 = 0;
static mut LOCAL_END: u32 = 0;

fn bitmap(base: usize) -> &'static mut [u64] {
    unsafe { core::slice::from_raw_parts_mut(base as *mut u64, COVERED as usize / 64) }
}

fn slots() -> &'static mut fixhandle::descriptors::Descriptors {
    unsafe { &mut *(&raw mut SLOTS) }
}

fn mark(base: usize, index: u32) {
    bitmap(base)[index as usize / 64] |= 1 << (index % 64);
}

fn unmark(base: usize, index: u32) {
    bitmap(base)[index as usize / 64] &= !(1 << (index % 64));
}

/// Calls `f` with each marked index below `end` and clears the marks `f` returns true for.
fn drain(base: usize, end: u32, mut f: impl FnMut(u32) -> bool) {
    let words = bitmap(base);
    for word in 0..(end as usize).div_ceil(64) {
        let mut bits = words[word];
        while bits != 0 {
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            if f((word * 64) as u32 + bit) {
                words[word] &= !(1 << bit);
            }
        }
    }
}

/// Collects indices into the scratch list, which stays valid until the next collection.
fn collect(capacity: u32, fill: impl FnOnce(&mut [u32]) -> usize) -> &'static [u8] {
    let bytes = (capacity as usize * 4).next_multiple_of(4096);
    unsafe {
        while SCRATCH_BYTES < bytes {
            crate::memory::map_private(SCRATCH + SCRATCH_BYTES, 4096);
            SCRATCH_BYTES += 4096;
        }
        let list = core::slice::from_raw_parts_mut(SCRATCH as *mut u32, capacity as usize);
        let count = fill(list);
        core::slice::from_raw_parts(SCRATCH as *const u8, count * 4)
    }
}

pub fn initialize(value: Reference) -> u32 {
    assert_eq!(value as usize, BASE);
    crate::memory::descriptor_capacity(0, 4096);
    assert_eq!(allocate(), 0);
    0
}

pub fn address(index: u32) -> Reference {
    assert!(slots().contains(bitmap(CLOSED), index), "closed descriptor");
    (BASE + index as usize * fixhandle::HANDLE_SIZE) as Reference
}

pub fn allocate() -> u32 {
    let index = slots()
        .allocate(bitmap(CLOSED), CAPACITY)
        .expect("descriptor table exhausted");
    unsafe {
        if index == COVERED {
            for base in [CLOSED, CHANGED, LOCAL] {
                crate::memory::map_private(base + COVERED as usize / 8, 4096);
            }
            COVERED += 4096 * 8;
        }
        let cell = BASE + index as usize * fixhandle::HANDLE_SIZE;
        if cell == BASE + crate::memory::mapped(BASE) {
            crate::memory::descriptor_capacity(cell - BASE, cell - BASE + 4096);
            crate::rt::map_region(cell as *mut u8, 4096, arcane::__MODE_read_write)
                .expect("descriptor allocation failed");
        }
    }
    index
}

pub fn insert(value: Reference) -> u32 {
    let index = allocate();
    unsafe { handles::copy_handle(handles::address(value), address(index) as usize, 0) };
    index
}

pub fn close(index: u32) {
    let cell = address(index);
    let local = unsafe { handles::query(cell, handles::Query::Local) != 0 };
    changed(cell as usize);
    unsafe { core::ptr::write_bytes(cell.cast::<u8>(), 0, fixhandle::HANDLE_SIZE) };
    assert!(slots().close(bitmap(CLOSED), index));
    unmark(LOCAL, index);
    if local {
        crate::locals::release_unreachable();
    }
}

/// Calls `f` with the address of each local object an open descriptor names.
pub fn local_roots(mut f: impl FnMut(usize)) {
    drain(LOCAL, unsafe { LOCAL_END }, |index| {
        if slots().contains(bitmap(CLOSED), index)
            && let Some(object) = crate::locals::local_address(address(index) as usize)
        {
            f(object);
        }
        false
    });
}

pub fn prepare_capture() -> usize {
    let bytes = slots().len() as usize * fixhandle::HANDLE_SIZE;
    let next = bytes.next_multiple_of(4096).max(4096);
    let previous = crate::memory::mapped(BASE);
    if next < previous {
        unsafe {
            crate::rt::map_region(
                (BASE + next) as *mut u8,
                previous - next,
                arcane::__MODE_none,
            )
            .expect("descriptor unmap failed");
        }
        crate::memory::descriptor_capacity(previous, next);
    }
    release_private(slots().len());
    bytes
}

/// Releases private memory that no descriptor below `len` needs. The capture request reports
/// that descriptors at or past `len` are closed, so their pending changes are dropped.
fn release_private(len: u32) {
    unsafe {
        drain(CHANGED, CHANGED_END, |index| index >= len);
        CHANGED_END = CHANGED_END.min(len);
        let covered = len.next_multiple_of(4096 * 8);
        while COVERED > covered {
            COVERED -= 4096 * 8;
            for base in [CLOSED, CHANGED, LOCAL] {
                crate::memory::unmap_private(base + COVERED as usize / 8, 4096);
            }
        }
        while SCRATCH_BYTES > 0 {
            SCRATCH_BYTES -= 4096;
            crate::memory::unmap_private(SCRATCH + SCRATCH_BYTES, 4096);
        }
    }
}

fn index(address: usize) -> Option<u32> {
    (BASE..BASE + crate::rt::PAYLOAD_SIZE)
        .contains(&address)
        .then(|| ((address - BASE) / fixhandle::HANDLE_SIZE) as u32)
}

/// Record a descriptor written with a local name since the last promotion.
pub fn local(address: usize) {
    if let Some(index) = index(address) {
        assert!(address.is_multiple_of(fixhandle::HANDLE_SIZE));
        mark(LOCAL, index);
        unsafe { LOCAL_END = LOCAL_END.max(index + 1) };
    }
}

/// Returns the descriptors recorded with local names as little-endian indices.
pub fn take_local() -> &'static [u8] {
    take_local_in(|_| true)
}

/// Returns the recorded descriptors that name a selected local object, and forgets descriptors
/// that no longer have local names.
pub fn take_local_in(selected: impl Fn(usize) -> bool) -> &'static [u8] {
    let end = unsafe { LOCAL_END };
    collect(end, |list| {
        let mut count = 0;
        drain(LOCAL, end, |index| {
            let cell = BASE + index as usize * fixhandle::HANDLE_SIZE;
            match crate::locals::local_address(cell) {
                Some(address) if selected(address) => {
                    list[count] = index.to_le();
                    count += 1;
                    true
                }
                Some(_) => false,
                None => true,
            }
        });
        count
    })
}

pub fn changed(address: usize) {
    if let Some(index) = index(address) {
        unsafe {
            if !ALL_CHANGED {
                mark(CHANGED, index);
                CHANGED_END = CHANGED_END.max(index + 1);
            }
        }
    }
}

/// Returns the descriptors changed since the last call as little-endian indices.
pub fn take_changes() -> &'static [u8] {
    unsafe {
        if ALL_CHANGED {
            ALL_CHANGED = false;
            let len = slots().len();
            return collect(len, |list| {
                for (index, entry) in list.iter_mut().enumerate() {
                    *entry = (index as u32).to_le();
                }
                len as usize
            });
        }
        let end = CHANGED_END;
        CHANGED_END = 0;
        collect(end, |list| {
            let mut count = 0;
            drain(CHANGED, end, |index| {
                list[count] = index.to_le();
                count += 1;
                true
            });
            count
        })
    }
}
