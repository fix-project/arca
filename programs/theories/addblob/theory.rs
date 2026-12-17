#![no_std]
extern crate alloc;

mod addition;

use fixwasm::{Error, Handle, Object, Tree, Value as AsValue, backend::Value, tree};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Object<Tree>>, Error> {
    let terms = match combination.len()? {
        5 => None,
        6 => Some(combination.get(5).checked::<Object<Tree>>()?),
        _ => return Err(Error::WrongType),
    };
    let [limit, theory, add, left, right] = combination.get_range(0)?.map(Value::from_inner);
    if !addition::is_addblob(&add)? || addition::leaves(&left)? != addition::leaves(&right)? {
        return Ok(Tree::create::<fixwasm::Any>([]));
    }
    limit.read_u64()?;
    let lhs = addition::expression(&limit, &add, &left, terms.as_ref())?;
    let rhs = addition::expression(&limit, &add, &right, terms.as_ref())?;
    tree![theory, tree![0u64, lhs, rhs].reference()].tag()
}
