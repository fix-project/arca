#![no_std]
use fixwasm::{Blob, Error, Handle, Object, Tree, Value};

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<impl Value, Error> {
    fixwasm::advise(combination, fixwasm::advice::TITLE, b"fanout work")?;
    let left = Handle::<Object<Blob>>::try_from(combination.get(2))?.read_u64()?;
    let right = Handle::<Object<Blob>>::try_from(combination.get(3))?.read_u64()?;
    let length = combination.len()?;
    let iterations = if length >= 5 {
        fixwasm::progress(combination, 1, 2)?;
        if length == 6 {
            fixwasm::advise(combination, fixwasm::advice::LOG, b"call is running\n")?;
        }
        Handle::<Object<Blob>>::try_from(combination.get(4))?.read_u64()?
    } else {
        20_000_000
    };
    let mut result = left.wrapping_add(right);
    for _ in 0..iterations {
        result = core::hint::black_box(result)
            .wrapping_mul(1664525)
            .wrapping_add(1013904223);
    }
    Ok(Blob::create(result.to_le_bytes()))
}
