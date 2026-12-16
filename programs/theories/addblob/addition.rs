use alloc::{vec, vec::Vec};
use fixwasm::{
    Blob, DataType, Error, Handle, Object, Thunk, Tree, Value as AsValue, backend::Value, tree,
};

pub fn is_addblob(value: &Value) -> Result<bool, Error> {
    is_runnable(value, include_bytes!(env!("ADDBLOB_ELF")))
}

pub fn is_runnable(value: &Value, bytes: &[u8]) -> Result<bool, Error> {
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
    Ok(executable.len()? == bytes.len() as u64
        && kind.equals(Blob::create(b"Runnable"))?
        && executable.equals(Blob::create(bytes))?)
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

pub fn expression(
    limit: &Value,
    add: &Value,
    syntax: &Value,
    terms: Option<&Handle<Object<Tree>>>,
) -> Result<Value, Error> {
    if syntax.data_type()? == DataType::Blob {
        if let Some(terms) = terms {
            let index = usize::try_from(syntax.read_u64()?)?;
            let [thunk] = terms.get_range(index)?;
            return capture(thunk.checked::<Thunk>()?.strict());
        }
        return Ok(syntax.clone());
    }
    let pair = syntax.capture()?.checked::<Object<fixwasm::Tree>>()?;
    let [left, right] = pair.get_range(0)?.map(Value::from_inner);
    application(
        limit,
        add,
        &expression(limit, add, &left, terms)?,
        &expression(limit, add, &right, terms)?,
    )
}

pub fn capture(value: impl AsValue) -> Result<Value, Error> {
    Ok(Value::from_inner(value.capture()?))
}
