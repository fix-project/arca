use fixhandle::accounting;

pub const ACCOUNTING_ENABLED: bool = !cfg!(feature = "no_memory_accounting");

static mut FRAME: usize = 0;
static mut ENCODED: usize = 0;
static mut MAPPED: [usize; 127] = [0; 127];

pub fn initialize() {
    unsafe {
        MAPPED[crate::rt::HANDLE_BASE / crate::rt::SLOT_SIZE] = accounting::PAGE;
    }
    if !ACCOUNTING_ENABLED {
        return;
    }
    unsafe extern "C" {
        static _stext: u8;
        static __image_text_end: u8;
        static __image_data_start: u8;
        static __image_data_end: u8;
        static __stack_bottom: u8;
        static __stack_top: u8;
    }
    unsafe {
        FRAME = accounting::INVOCATION;
        ENCODED = accounting::encoded_metadata(accounting::INVOCATION)
            .saturating_add(accounting::table_encoding());
    }
    let text_start = (&raw const _stext) as usize / accounting::PAGE * accounting::PAGE;
    let text_bytes = ((&raw const __image_text_end) as usize)
        .next_multiple_of(accounting::PAGE)
        .saturating_sub(text_start);
    record_frame(text_bytes, accounting::encoded_leaves(text_bytes));
    add_frame(
        accounting::mapping_bookkeeping(text_start, text_bytes),
        accounting::encoded_nodes(text_start, text_bytes),
    );
    for (start, end) in [
        (
            (&raw const __image_data_start) as usize,
            (&raw const __image_data_end) as usize,
        ),
        (
            (&raw const __stack_bottom) as usize,
            (&raw const __stack_top) as usize,
        ),
    ] {
        let address = start / accounting::PAGE * accounting::PAGE;
        let bytes = end
            .next_multiple_of(accounting::PAGE)
            .saturating_sub(address);
        add_frame(
            bytes.saturating_add(accounting::mapping_bookkeeping(address, bytes)),
            accounting::encoded_mapping(address, bytes),
        );
    }
}

#[inline]
pub fn charge(bytes: usize) {
    if ACCOUNTING_ENABLED && bytes != 0 {
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        assert_eq!(unsafe { arcane::arca_memory_adjust(bytes) }, 0);
    }
}

#[inline]
pub fn release(bytes: usize) {
    if ACCOUNTING_ENABLED && bytes != 0 {
        let bytes = i64::try_from(bytes).expect("invalid memory release");
        assert_eq!(unsafe { arcane::arca_memory_adjust(-bytes) }, 0);
    }
}

#[inline]
pub fn add_frame(bytes: usize, encoded: usize) {
    if ACCOUNTING_ENABLED {
        charge(bytes);
        record_frame(bytes, encoded);
    }
}

fn record_frame(bytes: usize, encoded: usize) {
    unsafe {
        FRAME = FRAME
            .checked_add(bytes)
            .expect("memory accounting overflow");
        ENCODED = ENCODED
            .checked_add(encoded)
            .expect("checkpoint accounting overflow");
    }
}

#[inline]
pub fn remove_frame(bytes: usize, encoded: usize) {
    if !ACCOUNTING_ENABLED {
        return;
    }
    unsafe {
        FRAME = FRAME.checked_sub(bytes).expect("unbalanced frame release");
        ENCODED = ENCODED
            .checked_sub(encoded)
            .expect("unbalanced checkpoint release");
    }
    release(bytes);
}

#[inline]
pub fn descriptor_capacity(previous: usize, next: usize) {
    if !ACCOUNTING_ENABLED {
        return;
    }
    let cost = |bytes| bytes / fixhandle::HANDLE_SIZE * accounting::DESCRIPTOR;
    let previous = cost(previous);
    let next = cost(next);
    if next >= previous {
        add_frame(
            next - previous,
            accounting::encoded_metadata(next) - accounting::encoded_metadata(previous),
        );
    } else {
        remove_frame(
            previous - next,
            accounting::encoded_metadata(previous) - accounting::encoded_metadata(next),
        );
    }
}

fn private_cost(address: usize, bytes: usize) -> (usize, usize) {
    (
        bytes.saturating_add(accounting::mapping_bookkeeping(address, bytes)),
        accounting::encoded_mapping(address, bytes),
    )
}

/// Maps writable shell-private memory outside every accounted slot and charges it to the frame.
/// Releasing it with `unmap_private` must use the same `address` and `bytes`.
pub fn map_private(address: usize, bytes: usize) {
    let mode = arcane::__MODE_read_write;
    let mapped =
        unsafe { arcane::arca_compat_mmap(address as *mut core::ffi::c_void, bytes, mode) };
    assert_eq!(mapped, bytes as i64, "shell memory allocation failed");
    let (bytes, encoded) = private_cost(address, bytes);
    add_frame(bytes, encoded);
}

pub fn unmap_private(address: usize, bytes: usize) {
    let mode = arcane::__MODE_none;
    let unmapped =
        unsafe { arcane::arca_compat_mmap(address as *mut core::ffi::c_void, bytes, mode) };
    assert_eq!(unmapped, bytes as i64, "shell memory release failed");
    let (bytes, encoded) = private_cost(address, bytes);
    remove_frame(bytes, encoded);
}

pub fn mapped(address: usize) -> usize {
    unsafe { MAPPED[address / crate::rt::SLOT_SIZE] }
}

#[inline]
pub fn snapshot() -> usize {
    if !ACCOUNTING_ENABLED {
        return 0;
    }
    unsafe {
        FRAME
            .saturating_add(ENCODED)
            .saturating_add(accounting::BUDGET)
    }
}

#[inline]
pub fn become_scratch(bytes: usize) {
    if !ACCOUNTING_ENABLED {
        return;
    }
    add_frame(
        bytes.next_multiple_of(accounting::PAGE),
        accounting::encoded_leaves(bytes),
    );
}

pub fn mapping(address: usize, bytes: usize, writable: bool) {
    let index = address / crate::rt::SLOT_SIZE;
    let base = index * crate::rt::SLOT_SIZE;
    let end = (address - base)
        .saturating_add(bytes)
        .next_multiple_of(accounting::PAGE);
    let previous = unsafe { MAPPED[index] };
    let high = previous.max(end);
    if ACCOUNTING_ENABLED {
        add_frame(
            accounting::mapping_bookkeeping(base, high)
                .saturating_sub(accounting::mapping_bookkeeping(base, previous)),
            accounting::encoded_nodes(base, high)
                .saturating_sub(accounting::encoded_nodes(base, previous)),
        );
    }
    unsafe {
        MAPPED[index] = high;
    }
    if ACCOUNTING_ENABLED && writable {
        let backing = bytes.next_multiple_of(accounting::PAGE);
        add_frame(backing, accounting::encoded_leaves(bytes));
    }
}

pub fn unmap(address: usize, bytes: usize) {
    let index = address / crate::rt::SLOT_SIZE;
    let extent = bytes.next_multiple_of(accounting::PAGE);
    unsafe {
        assert_eq!(MAPPED[index], address % crate::rt::SLOT_SIZE + extent);
        MAPPED[index] -= extent;
    }
    if !ACCOUNTING_ENABLED {
        return;
    }
    let attached = index < crate::rt::NUM_MEMORIES && unsafe { crate::rt::MEMORY_ATTACHED[index] };
    let base = index * crate::rt::SLOT_SIZE;
    let next = address - base;
    let previous = next + extent;
    remove_frame(
        accounting::mapping_bookkeeping(base, previous)
            - accounting::mapping_bookkeeping(base, next),
        accounting::encoded_nodes(base, previous) - accounting::encoded_nodes(base, next),
    );
    if !attached {
        remove_frame(extent, accounting::encoded_leaves(extent));
    }
}

pub struct Working {
    bytes: usize,
    encoded: usize,
}

impl Working {
    #[inline]
    pub fn new(bytes: usize) -> Self {
        let encoded = accounting::encoded_metadata(bytes);
        add_frame(bytes, encoded);
        Self { bytes, encoded }
    }
}

impl Drop for Working {
    #[inline]
    fn drop(&mut self) {
        remove_frame(self.bytes, self.encoded);
    }
}
