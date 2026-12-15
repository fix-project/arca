use crate::handles::{self, Reference};

pub const BASE: usize = crate::rt::HANDLE_BASE;
const CAPACITY: u32 = (crate::rt::PAYLOAD_SIZE / fixhandle::HANDLE_SIZE) as u32;
static mut LOCAL: alloc::collections::BTreeSet<u32> = alloc::collections::BTreeSet::new();
static mut CHANGED: Option<alloc::collections::BTreeSet<u32>> = None;
static mut SLOTS: fixhandle::descriptors::Descriptors = fixhandle::descriptors::Descriptors::new();

pub fn initialize(value: Reference) -> u32 {
    assert_eq!(value as usize, BASE);
    crate::memory::descriptor_capacity(0, 4096);
    unsafe {
        assert_eq!((&mut *(&raw mut SLOTS)).allocate(CAPACITY), Some(0));
    }
    0
}

pub fn address(index: u32) -> Reference {
    unsafe {
        assert!((&*(&raw const SLOTS)).contains(index), "closed descriptor");
    }
    (BASE + index as usize * fixhandle::HANDLE_SIZE) as Reference
}

pub fn allocate() -> u32 {
    unsafe {
        let index = (&mut *(&raw mut SLOTS))
            .allocate(CAPACITY)
            .expect("descriptor table exhausted");
        let cell = BASE + index as usize * fixhandle::HANDLE_SIZE;
        if cell == BASE + crate::memory::mapped(BASE) {
            crate::memory::descriptor_capacity(cell - BASE, cell - BASE + 4096);
            crate::rt::map_region(cell as *mut u8, 4096, arcane::__MODE_read_write)
                .expect("descriptor allocation failed");
        }
        index
    }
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
    unsafe {
        core::ptr::write_bytes(cell.cast::<u8>(), 0, fixhandle::HANDLE_SIZE);
        assert!((&mut *(&raw mut SLOTS)).close(index));
        (&mut *(&raw mut LOCAL)).remove(&index);
    }
    if local {
        crate::locals::release_unreachable();
    }
}

pub fn local_roots() -> impl Iterator<Item = usize> {
    unsafe { (&*(&raw const LOCAL)).iter().copied() }
        .filter(|index| unsafe { (&*(&raw const SLOTS)).contains(*index) })
        .filter_map(|index| crate::locals::local_address(address(index) as usize))
}

pub fn prepare_capture() -> usize {
    let bytes = unsafe { (&*(&raw const SLOTS)).len() } as usize * fixhandle::HANDLE_SIZE;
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
    bytes
}

/// Record a descriptor written with a local name since the last promotion.
pub fn local(address: usize) {
    if (BASE..BASE + crate::rt::PAYLOAD_SIZE).contains(&address) {
        assert!(address.is_multiple_of(fixhandle::HANDLE_SIZE));
        unsafe {
            (&mut *(&raw mut LOCAL)).insert(((address - BASE) / fixhandle::HANDLE_SIZE) as u32);
        }
    }
}

pub fn take_local() -> alloc::vec::Vec<u8> {
    let slots = unsafe { core::mem::take(&mut *(&raw mut LOCAL)) };
    slots.into_iter().flat_map(u32::to_le_bytes).collect()
}

pub fn take_local_in(objects: &alloc::collections::BTreeSet<usize>) -> alloc::vec::Vec<u8> {
    let mut slots = alloc::vec::Vec::new();
    unsafe {
        (&mut *(&raw mut LOCAL)).retain(|index| {
            let cell = BASE + *index as usize * fixhandle::HANDLE_SIZE;
            match crate::locals::local_address(cell) {
                Some(address) if objects.contains(&address) => {
                    slots.extend(index.to_le_bytes());
                    false
                }
                Some(_) => true,
                None => false,
            }
        });
    }
    slots
}

pub fn changed(address: usize) {
    if (BASE..BASE + crate::rt::PAYLOAD_SIZE).contains(&address) {
        unsafe {
            if let Some(changed) = (&mut *(&raw mut CHANGED)).as_mut() {
                changed.insert(((address - BASE) / fixhandle::HANDLE_SIZE) as u32);
            }
        }
    }
}

pub fn take_changes() -> alloc::vec::Vec<u8> {
    unsafe {
        match (&mut *(&raw mut CHANGED)).replace(alloc::collections::BTreeSet::new()) {
            Some(changed) => changed.into_iter().flat_map(u32::to_le_bytes).collect(),
            None => (0..(&*(&raw const SLOTS)).len())
                .flat_map(u32::to_le_bytes)
                .collect(),
        }
    }
}
