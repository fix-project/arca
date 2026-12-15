use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use arca::Value;
use user::Runtime;

use crate::handles::{self, Query, Reference};
use crate::rt;

struct LocalObject {
    backing: Value<Runtime>,
    bytes: usize,
    promotion: usize,
    children: BTreeSet<usize>,
}

static mut OBJECTS: BTreeMap<usize, LocalObject> = BTreeMap::new();
const LOCAL_REGIONS: u64 = (1 << rt::LOCAL_REGION_COUNT) - 1;
static mut FREE_REGIONS: u64 = LOCAL_REGIONS;

pub fn region() -> usize {
    unsafe {
        if FREE_REGIONS == 0 {
            lift_all();
        }
        let index = FREE_REGIONS.trailing_zeros() as usize;
        FREE_REGIONS &= !(1 << index);
        rt::LOCAL_BASE + index * rt::SLOT_SIZE
    }
}

fn release_region(address: usize) {
    unsafe {
        rt::map_region(address as *mut u8, rt::SLOT_SIZE, arcane::__MODE_none)
            .expect("local data unmap failed");
        FREE_REGIONS |= 1 << ((address - rt::LOCAL_BASE) / rt::SLOT_SIZE);
    }
}

pub unsafe fn create(
    result: Reference,
    backing: Value<Runtime>,
    address: usize,
    bytes: usize,
    metadata: u16,
    promotion: usize,
    children: BTreeSet<usize>,
) {
    unsafe {
        handles::create_local(handles::address(result), address, bytes, metadata);
        assert!(
            (&mut *(&raw mut OBJECTS))
                .insert(
                    address,
                    LocalObject {
                        backing,
                        bytes,
                        promotion,
                        children,
                    },
                )
                .is_none()
        );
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
    unsafe { (&*(&raw const OBJECTS))[&address].backing.clone() }
}

pub fn release_unreachable() {
    let mut pending: Vec<_> = crate::descriptors::local_roots().collect();
    let mut live = BTreeSet::new();
    while let Some(address) = pending.pop() {
        if !live.insert(address) {
            continue;
        }
        let object = unsafe { &(&*(&raw const OBJECTS))[&address] };
        pending.extend(object.children.iter().copied());
    }
    let objects = unsafe { &mut *(&raw mut OBJECTS) };
    let dead: Vec<_> = objects
        .keys()
        .copied()
        .filter(|key| !live.contains(key))
        .collect();
    for address in dead {
        let object = objects.remove(&address).unwrap();
        release_region(address);
        if crate::memory::ACCOUNTING_ENABLED {
            let charge = fixhandle::accounting::object(object.bytes);
            drop(object);
            crate::memory::release(charge);
        }
    }
}

pub fn lift(roots: &[Reference]) {
    let mut selected: BTreeSet<_> = roots
        .iter()
        .filter_map(|root| local_address(handles::address(*root)))
        .collect();
    if selected.is_empty() {
        return;
    }
    let objects = unsafe { &mut *(&raw mut OBJECTS) };
    // Local names embedded in immutable trees must be promoted with their aliases.
    loop {
        if selected.len() == objects.len() {
            lift_all();
            return;
        }
        let before = selected.len();
        for (&address, object) in objects.iter() {
            if selected.contains(&address) || !selected.is_disjoint(&object.children) {
                selected.insert(address);
                selected.extend(&object.children);
            }
        }
        if selected.len() == before {
            break;
        }
    }
    let slots = crate::descriptors::take_local_in(&selected);
    let records = selected
        .into_iter()
        .map(|address| (address, objects.remove(&address).unwrap()));
    promote(records, slots);
}

pub fn lift_all() {
    let objects = unsafe { core::mem::take(&mut *(&raw mut OBJECTS)) };
    let slots = crate::descriptors::take_local();
    if !objects.is_empty() {
        promote(objects.into_iter(), slots);
    }
}

fn promote(objects: impl Iterator<Item = (usize, LocalObject)>, slots: Vec<u8>) {
    use crate::continuation::Argument::{Tuple, Value, Word};
    let mut promotion_bytes = 0;
    let records = Tuple(
        objects
            .map(|(address, object)| {
                if crate::memory::ACCOUNTING_ENABLED {
                    promotion_bytes += object.promotion;
                }
                release_region(address);
                Tuple(alloc::vec![
                    Word(address as u64),
                    Value(object.backing),
                    Word(object.bytes as u64)
                ])
            })
            .collect(),
    );
    crate::memory::charge(promotion_bytes);
    crate::continuation::operation("lift")
        .argument(records)
        .blob(&slots)
        .call_with_current_continuation();
    crate::memory::release(promotion_bytes);
}
