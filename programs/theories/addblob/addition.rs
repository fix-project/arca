use alloc::{vec, vec::Vec};
use fixwasm::{Blob, DataType, Error, Object, Tree, Value as AsValue, backend::Value, tree};

pub fn is_addblob(value: &Value) -> Result<bool, Error> {
    let Ok(tag) = value.capture()?.checked::<Object<Tree>>() else {
        return Ok(false);
    };
    if !tag.is_tag()? || tag.len()? != 3 {
        return Ok(false);
    }
    let [_, executable, kind] = tag.get_range(0)?;
    let (Ok(executable), Ok(kind)) = (
        executable.checked::<Object<Blob>>(),
        kind.checked::<Object<Blob>>(),
    ) else {
        return Ok(false);
    };
    let addblob = include_bytes!(env!("ADDBLOB_ELF"));
    Ok(executable.len()? == addblob.len() as u64
        && kind.equals(Blob::create(b"Runnable"))?
        && executable.equals(Blob::create(addblob))?)
}

pub fn leaves(syntax: &Value) -> Result<Vec<u64>, Error> {
    let mut pending = vec![syntax.capture()?];
    let mut leaves = Vec::new();
    while let Some(node) = pending.pop() {
        if node.data_type()? == DataType::Blob {
            leaves.push(node.checked::<Object<Blob>>()?.read_u64()?);
        } else {
            let pair = node.checked::<Object<fixwasm::Tree>>()?;
            if pair.is_tag()? || pair.len()? != 2 {
                return Err(Error::WrongType);
            }
            pending.extend(pair.get_range::<2>(0)?);
        }
    }
    leaves.sort_unstable();
    Ok(leaves)
}

pub fn application(
    limit: &Value,
    add: &Value,
    left: &Value,
    right: &Value,
) -> Result<Value, Error> {
    capture(
        tree![limit, add, left, right]
            .reference()
            .application()
            .strict(),
    )
}

pub fn expression(limit: &Value, add: &Value, syntax: &Value) -> Result<Value, Error> {
    if syntax.data_type()? == DataType::Blob {
        return Ok(syntax.clone());
    }
    let pair = syntax.capture()?.checked::<Object<fixwasm::Tree>>()?;
    let [left, right] = pair.get_range(0)?.map(Value::from_inner);
    application(
        limit,
        add,
        &expression(limit, add, &left)?,
        &expression(limit, add, &right)?,
    )
}

pub fn capture(value: impl AsValue) -> Result<Value, Error> {
    Ok(Value::from_inner(value.capture()?))
}
