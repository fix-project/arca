#![no_std]
extern crate alloc;

pub mod expression;

use expression::Expression;
use fixwasm::{Any, Error, Handle, Object, Tree, Value as _, backend::Value, tree};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Object<Tree>>, Error> {
    if combination.len()? != 6 {
        return Err(Error::WrongType);
    }
    let [limit, theory, matmul, lhs, rhs, terms] = combination.get_range(0)?.map(Value::from_inner);
    if !expression::is_matmul(&matmul)? {
        return Ok(Tree::create::<Any>([]));
    }
    limit.read_u64()?;
    let lhs = Expression::parse(&lhs)?;
    let rhs = Expression::parse(&rhs)?;
    if lhs.leaves() != rhs.leaves() {
        return Ok(Tree::create::<Any>([]));
    }
    let terms = terms.capture()?.checked::<Object<Tree>>()?;
    let terms = terms
        .get_all()?
        .into_iter()
        .map(Value::from_inner)
        .collect::<alloc::vec::Vec<_>>();
    let lhs = lhs.build(&limit, &matmul, &terms)?;
    let rhs = rhs.build(&limit, &matmul, &terms)?;
    tree![theory, tree![0u64, lhs, rhs].reference()].tag()
}
