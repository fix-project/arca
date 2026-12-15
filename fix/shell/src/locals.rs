use arca::Value;
use user::Runtime;

use crate::continuation::Operation;
use crate::handles::{self, Query, Reference};
use crate::rt;

struct LocalObject {
    backing: Value<Runtime>,
    bytes: usize,
    promotion: usize,
    /// Local objects this object names, one bit per region.
    children: u64,
}

static mut OBJECTS: [Option<LocalObject>; rt::LOCAL_REGION_COUNT] =
    [const { None }; rt::LOCAL_REGION_COUNT];
/// Regions holding an object, one bit per region.
static mut LIVE_OBJECTS: u64 = 0;
const LOCAL_REGIONS: u64 = (1 << rt::LOCAL_REGION_COUNT) - 1;
static mut FREE_REGIONS: u64 = LOCAL_REGIONS;

/// The region bit of a local object's address.
pub fn bit(address: usize) -> u64 {
    1 << ((address - rt::LOCAL_BASE) / rt::SLOT_SIZE)
}

fn address(index: u32) -> usize {
    rt::LOCAL_BASE + index as usize * rt::SLOT_SIZE
}

fn regions(mut mask: u64) -> impl Iterator<Item = u32> {
    core::iter::from_fn(move || {
        (mask != 0).then(|| {
            let index = mask.trailing_zeros();
            mask &= mask - 1;
            index
        })
    })
}

fn objects() -> &'static mut [Option<LocalObject>; rt::LOCAL_REGION_COUNT] {
    unsafe { &mut *(&raw mut OBJECTS) }
}

fn object(index: u32) -> &'static LocalObject {
    objects()[index as usize]
        .as_ref()
        .expect("missing local object")
}

fn take(index: u32) -> LocalObject {
    unsafe { LIVE_OBJECTS &= !(1 << index) };
    objects()[index as usize]
        .take()
        .expect("missing local object")
}

pub fn region() -> usize {
    unsafe {
        if FREE_REGIONS == 0 {
            lift_all();
        }
        let index = FREE_REGIONS.trailing_zeros();
        FREE_REGIONS &= !(1 << index);
        address(index)
    }
}

fn release_region(address: usize, bytes: usize) {
    let mapped = if bytes <= 4096 {
        bytes.next_multiple_of(4096)
    } else {
        rt::SLOT_SIZE
    };
    unsafe {
        rt::map_region(address as *mut u8, mapped, arcane::__MODE_none)
            .expect("local data unmap failed");
        FREE_REGIONS |= bit(address);
    }
}

/// `children` holds the region bit of each local object the new object names.
pub unsafe fn create(
    result: Reference,
    backing: Value<Runtime>,
    address: usize,
    bytes: usize,
    metadata: u16,
    promotion: usize,
    children: u64,
) {
    unsafe {
        handles::create_local(handles::address(result), address, bytes, metadata);
        let index = (address - rt::LOCAL_BASE) / rt::SLOT_SIZE;
        assert!(objects()[index].is_none());
        objects()[index] = Some(LocalObject {
            backing,
            bytes,
            promotion,
            children,
        });
        LIVE_OBJECTS |= bit(address);
        crate::descriptors::local(handles::address(result));
    }
}

pub fn local_address(cell: usize) -> Option<usize> {
    unsafe {
        (handles::query_cell(cell, Query::Local) != 0)
            .then(|| handles::query_cell(cell, Query::LocalAddress))
    }
}

pub fn backing(address: usize) -> Value<Runtime> {
    object(bit(address).trailing_zeros()).backing.clone()
}

/// Adds every object named by an object in `selected`.
fn reachable(mut selected: u64) -> u64 {
    loop {
        let next = regions(selected).fold(selected, |mask, index| mask | object(index).children);
        if next == selected {
            return selected;
        }
        selected = next;
    }
}

pub fn release_unreachable() {
    let mut roots = 0;
    crate::descriptors::local_roots(|address| roots |= bit(address));
    let dead = unsafe { LIVE_OBJECTS } & !reachable(roots);
    for index in regions(dead) {
        let object = take(index);
        release_region(address(index), object.bytes);
        if crate::memory::ACCOUNTING_ENABLED {
            let charge = fixhandle::accounting::object(object.bytes);
            drop(object);
            crate::memory::release(charge);
        }
    }
}

pub fn lift(roots: &[Reference]) {
    let mut selected = roots
        .iter()
        .filter_map(|root| local_address(handles::address(*root)))
        .fold(0, |mask, address| mask | bit(address));
    if selected == 0 {
        return;
    }
    let live = unsafe { LIVE_OBJECTS };
    // Local names embedded in immutable trees must be promoted with their aliases.
    loop {
        if selected == live {
            lift_all();
            return;
        }
        let before = selected;
        for index in regions(live) {
            let children = object(index).children;
            if selected & (1 << index | children) != 0 {
                selected |= 1 << index | children;
            }
        }
        if selected == before {
            break;
        }
    }
    let slots = crate::descriptors::take_local_in(|address| selected & bit(address) != 0);
    promote(selected, slots);
}

pub fn lift_all() {
    let live = unsafe { LIVE_OBJECTS };
    if live != 0 {
        promote(live, crate::descriptors::take_local());
    }
}

fn promote(selected: u64, slots: &[u8]) {
    let mut promotion_bytes = 0;
    let request = crate::continuation::operation(Operation::Lift).tuple(|records| {
        for index in regions(selected) {
            let object = take(index);
            if crate::memory::ACCOUNTING_ENABLED {
                promotion_bytes += object.promotion;
            }
            release_region(address(index), object.bytes);
            records.tuple(|record| {
                record.word(address(index) as u64);
                record.value(object.backing);
                record.word(object.bytes as u64);
            });
        }
    });
    crate::memory::charge(promotion_bytes);
    request.blob(slots).call_with_current_continuation();
    crate::memory::release(promotion_bytes);
}
