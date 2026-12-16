#![no_std]
extern crate alloc;

pub mod matrix;

use alloc::{vec, vec::Vec};
use fixwasm::{Blob, Error, Handle, Object, Tree, Value, tree};
use matrix::Shape;

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

fn entries(matrix: &Handle<Object<Tree>>, shape: Shape) -> Result<Vec<u64>, Error> {
    let [data] = matrix.get_range(2)?;
    let data = data.checked::<Object<Blob>>()?;
    if data.len()? != shape.bytes()? {
        return Err(Error::WrongType);
    }
    let bytes = data.read()?;
    Ok(bytes
        .as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(u64::from_le_bytes)
        .collect())
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Object<Tree>>, Error> {
    if combination.len()? != 4 {
        return Err(Error::WrongType);
    }
    let [left, right] = combination.get_range(2)?;
    let left = left.checked::<Object<Tree>>()?;
    let right = right.checked::<Object<Tree>>()?;
    let left_shape = Shape::read(&left)?;
    let right_shape = Shape::read(&right)?;
    let output = left_shape.product(right_shape)?;
    let left = entries(&left, left_shape)?;
    let right = entries(&right, right_shape)?;
    let shared = usize::try_from(left_shape.cols)?;
    let cols = usize::try_from(right_shape.cols)?;
    let mut product = vec![0u64; usize::try_from(output.bytes()? / 8)?];
    for (left_row, output_row) in left
        .chunks_exact(shared)
        .zip(product.chunks_exact_mut(cols))
    {
        for (&factor, right_row) in left_row.iter().zip(right.chunks_exact(cols)) {
            for (entry, &value) in output_row.iter_mut().zip(right_row) {
                *entry = entry.wrapping_add(factor.wrapping_mul(value));
            }
        }
    }
    let bytes = product
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect::<Vec<_>>();
    let data = Blob::create(bytes);
    tree![output.rows, output.cols, data].capture()?.checked()
}
