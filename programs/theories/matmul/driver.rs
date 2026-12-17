#![no_std]
extern crate alloc;

pub mod matrix;

use alloc::vec::Vec;
use fixwasm::{tree, Any, Blob, Error, Handle, Object, Tree, Value};
use matrix::Shape;

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

fn matrix(rows: u64, cols: u64, fill: u64) -> Result<Handle<Any>, Error> {
    let shape = Shape { rows, cols };
    let entries = usize::try_from(shape.bytes()? / 8)?;
    let data = Blob::create(fill.to_le_bytes().repeat(entries));
    tree![rows, cols, data].capture()
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Any>, Error> {
    if combination.len()? != 4 {
        return Err(Error::WrongType);
    }
    let [_, _, matmul, dimensions] = combination.get_range(0)?;
    let dimensions = dimensions.checked::<Object<Tree>>()?;
    let dimensions = dimensions
        .iter()?
        .map(|dimension| dimension.checked::<Object<Blob>>()?.read_u64())
        .collect::<Result<Vec<_>, _>>()?;
    let [rows, cols, remaining @ ..] = dimensions.as_slice() else {
        return Err(Error::WrongType);
    };
    if remaining.is_empty() {
        return Err(Error::WrongType);
    }
    let mut left = matrix(*rows, *cols, 1)?;
    let mut inner = *cols;
    for (index, &cols) in remaining.iter().enumerate() {
        let right = matrix(inner, cols, index as u64 + 2)?;
        left = tree![1u64 << 32, matmul, left, right]
            .reference()
            .application()
            .strict()
            .capture()?;
        inner = cols;
    }
    Ok(left)
}
