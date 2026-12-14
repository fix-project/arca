use crate::abi::{coordinate, coordinated, effect, request};
pub use crate::acquisition::{acquire_from, add_sources, import_source, sources};
pub use crate::inventory::{Inventory, byte_size, inventory};
use crate::shell::{Value, capture, child};
use alloc::{collections::BTreeMap, string::String};
use core::cell::RefCell;
use fixwasm::{Blob, Error, Value as AsValue, ValueType, tree};

struct Identified(RefCell<BTreeMap<[u8; 32], Value>>);
// A scheduler Wasm instance is accessed by one kernel thread. Successful
// identification is immutable until eviction; misses are not cached.
unsafe impl Sync for Identified {}
static IDENTIFIED: Identified = Identified(RefCell::new(BTreeMap::new()));
/// Cached objects hold handles; this bounds how many.
const IDENTIFIED_CAPACITY: usize = 4096;

fn clear_identified() {
    IDENTIFIED.0.borrow_mut().clear();
}

/// Index a coupon for reuse in this runtime.
pub fn cache(value: &Value) -> Result<Value, Error> {
    retain(value, 0)?.ok_or(Error::WrongType)
}

/// Index a coupon and queue it for persistence.
pub fn persist(value: &Value) -> Result<Value, Error> {
    retain(value, 1)?.ok_or(Error::OutOfBounds)
}

/// Index a coupon and attempt to save it in response to an advisory hint.
pub fn persist_hint(value: &Value) -> Result<Value, Error> {
    retain(value, 2)?.ok_or(Error::OutOfBounds)
}

pub fn persist_completion(value: &Value) -> Result<(), Error> {
    if retain(value, 1)?.is_none() {
        cache(value)?;
    }
    Ok(())
}

fn retain(value: &Value, mode: u64) -> Result<Option<Value>, Error> {
    match coordinate(b"storage_cache", &[value.clone(), capture(mode)?])? {
        (0, value) => Ok(Some(value)),
        (7, _) if mode != 0 => Ok(None),
        _ => Err(Error::WrongType),
    }
}
pub fn put(value: &Value) -> Result<Value, Error> {
    effect(b"storage_put", core::slice::from_ref(value))
}
/// Requests eviction of a Blob Object or Ref. The store may refuse if the
/// backing is in use or if it cannot independently recover the same name.
pub fn evict(value: &Value) -> Result<bool, Error> {
    request_eviction(core::slice::from_ref(value))
}

/// Requests eviction using a canonicalization coupon for the target Ref.
pub fn evict_with_coupon(target: &Value, coupon: &Value) -> Result<bool, Error> {
    request_eviction(&[target.clone(), coupon.clone()])
}

fn request_eviction(arguments: &[Value]) -> Result<bool, Error> {
    clear_identified();
    let (status, removed) = coordinate(b"storage_evict", arguments)?;
    match status {
        0 => Ok(removed.read_u64()? != 0),
        _ => Err(Error::WrongType),
    }
}
pub fn get_todo(value: &Value) -> Result<Option<Value>, Error> {
    let (status, value) = request(tree![Blob::create(b"storage_get_todo"), value])?;
    match status {
        0 => Ok(Some(value)),
        1 => Ok(None),
        _ => panic!("todo metadata read failed"),
    }
}
pub fn set_todo(value: &Value, metadata: &Value) -> Result<(), Error> {
    effect(b"storage_set_todo", &[value.clone(), metadata.clone()])?;
    Ok(())
}
/// Recover a Thunk from a Thunk or Encode without loading its operand.
pub fn thunk(value: &Value) -> Result<Value, Error> {
    coordinated(b"storage_thunk", core::slice::from_ref(value))
}

/// Return the underlying data Ref without loading its backing.
pub fn reference(value: &Value) -> Result<Value, Error> {
    coordinated(b"storage_reference", core::slice::from_ref(value))
}

/// Return the budget of an application calling a locally resident continuation.
pub fn resident_continuation_budget(value: &Value) -> Result<Option<u64>, Error> {
    match coordinate(
        b"storage_resident_continuation",
        core::slice::from_ref(value),
    )? {
        (0, budget) => budget.read_u64().map(Some),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn resume_backing(value: &Value) -> Result<Option<Value>, Error> {
    match coordinate(b"storage_resume_backing", core::slice::from_ref(value))? {
        (0, backing) => Ok(Some(backing)),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub fn checkpoint_producer(value: &Value) -> Result<Option<Value>, Error> {
    match coordinate(b"storage_checkpoint_producer", core::slice::from_ref(value))? {
        (0, producer) => Ok(Some(producer)),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub fn retire_checkpoint(tag: &Value, apply: &Value, witness: &Value) -> Result<bool, Error> {
    Ok(coordinated(
        b"storage_retire_checkpoint",
        &[tag.clone(), apply.clone(), witness.clone()],
    )?
    .read_u64()?
        != 0)
}

pub(crate) fn checkpoint_replay(state: &Value) -> Result<Option<(Value, Value)>, Error> {
    if state.value_type() != ValueType::Ref || state.data_type()? != fixwasm::DataType::Tree {
        return Ok(None);
    }
    match coordinate(b"storage_checkpoint_replay", core::slice::from_ref(state))? {
        (0, recovery) => Ok(Some((child(&recovery, 0)?, child(&recovery, 1)?))),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn restore_checkpoint(state: &Value, witness: &Value) -> Result<(), Error> {
    coordinated(
        b"storage_restore_checkpoint",
        &[state.clone(), witness.clone()],
    )?;
    Ok(())
}

/// Construct an opaque canonical Ref without accessing backing data.
pub fn reference_named(name: [u8; 32]) -> Result<Value, Error> {
    coordinated(b"storage_reference_named", &[capture(Blob::create(name))?])
}

/// Describe a value using labels, Fix notation, and unambiguous canonical prefixes.
pub fn friendly_name(value: &Value) -> Result<String, Error> {
    let name = coordinated(b"storage_friendly_name", core::slice::from_ref(value))?;
    let mut bytes = alloc::vec![0; usize::try_from(name.len()?)?];
    name.read_into(0, &mut bytes)?;
    String::from_utf8(bytes).map_err(|_| Error::WrongType)
}

pub fn identify(value: &Value) -> Result<Option<Value>, Error> {
    let key = value.raw_handle_bytes()?;
    if let Some(object) = IDENTIFIED.0.borrow().get(&key) {
        return Ok(Some(object.clone()));
    }
    match coordinate(b"storage_identify", core::slice::from_ref(value))? {
        (0, object) => {
            let mut identified = IDENTIFIED.0.borrow_mut();
            if identified.len() >= IDENTIFIED_CAPACITY {
                identified.clear();
            }
            identified.insert(key, object.clone());
            Ok(Some(object))
        }
        (1, _) => Ok(None),
        (3, _) => Err(Error::OutOfBounds),
        _ => Err(Error::WrongType),
    }
}

pub fn application_recovery(value: &Value) -> Result<Option<(Value, Value)>, Error> {
    match coordinate(
        b"storage_application_recovery",
        core::slice::from_ref(value),
    )? {
        (0, recovery) => Ok(Some((child(&recovery, 0)?, child(&recovery, 1)?))),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub fn private_reply(value: &Value) -> Result<Option<Value>, Error> {
    match coordinate(b"storage_private_reply", core::slice::from_ref(value))? {
        (0, reply) => Ok(Some(reply)),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn private_replay(value: &Value) -> Result<Option<(Value, Value)>, Error> {
    match coordinate(b"storage_private_replay", core::slice::from_ref(value))? {
        (0, pair) => Ok(Some((child(&pair, 0)?, child(&pair, 1)?))),
        (1, _) => Ok(None),
        _ => Err(Error::WrongType),
    }
}

pub fn canonicalize(value: &Value) -> Result<Value, Error> {
    match request(tree![Blob::create(b"storage_canonicalize"), value])? {
        (0, value) => Ok(value),
        (7, _) => Err(Error::OutOfBounds),
        _ => Err(Error::WrongType),
    }
}

pub fn canonical_value(value: &Value) -> Result<Value, Error> {
    let coupon = canonicalize(value)?;
    let assertion = identify(&child(&coupon, 1)?)?.ok_or(Error::OutOfBounds)?;
    child(&assertion, 2)
}

pub(crate) fn claims(operation: u64, input: &Value) -> Result<Value, Error> {
    coordinated(b"storage_claims", &[capture(operation)?, input.clone()])
}

/// Select a value without creating a coupon.
pub fn selection(input: &Value) -> Result<Value, Error> {
    effect(b"storage_selection", core::slice::from_ref(input))
}

/// Request a Select coupon for an evaluated combination.
pub fn select(input: &Value) -> Result<Value, Error> {
    effect(b"storage_select", core::slice::from_ref(input))
}

/// Request an identity Eval coupon for a value.
pub fn eval(input: &Value) -> Result<Value, Error> {
    coordinated(b"storage_eval", core::slice::from_ref(input))
}
