#![no_std]
extern crate alloc;

use alloc::{vec, vec::Vec};
use fixwasm::{
    Any, Blob, DataType, Error, Handle, Object, Ref, Tree, Value as _, backend::Value, tree,
};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

fn split_blob(haystack: &Handle<Object<Blob>>, split: u64) -> Result<Vec<Value>, Error> {
    let len = haystack.len()?;
    let reference = haystack.reference();
    let mut chunks = Vec::new();
    let mut buffer = vec![0; 4096];
    let mut start = 0;
    while start < len {
        let mut end = start.saturating_add(split).min(len);
        if end < len {
            let mut offset = end - 1;
            while offset < len {
                let size = (len - offset).min(buffer.len() as u64) as usize;
                let bytes = &mut buffer[..size];
                haystack.read_into(usize::try_from(offset)?, bytes)?;
                if let Some(newline) = bytes.iter().position(|&byte| byte == b'\n') {
                    end = offset + newline as u64 + 1;
                    break;
                }
                offset += size as u64;
                end = offset;
            }
        }
        let chunk = tree![reference, start, end]
            .reference()
            .selection()
            .strict();
        chunks.push(Value::from_inner(chunk.capture()?));
        start = end;
    }
    Ok(chunks)
}

fn supplied_chunks(chunks: &Handle<Object<Tree>>) -> Result<Vec<Value>, Error> {
    chunks
        .iter()?
        .map(|chunk| {
            let chunk = chunk.checked::<Ref<Blob>>()?;
            Ok(Value::from_inner(
                chunk.identification().strict().capture()?,
            ))
        })
        .collect()
}

struct Job {
    limit: Value,
    mapper: Value,
    add: Value,
    needle: Handle<Object<Blob>>,
}

impl Job {
    fn plan(&self, chunks: &[Value]) -> Result<Value, Error> {
        let expression = match chunks {
            [] => return Ok(Value::from_inner(Blob::create(0u64.to_le_bytes()).erase())),
            [chunk] => tree![self.limit, self.mapper, chunk, self.needle]
                .reference()
                .application()
                .strict(),
            _ => {
                let (left, right) = chunks.split_at(chunks.len() / 2);
                let left = self.plan(left)?;
                let right = self.plan(right)?;
                tree![self.limit, self.add, left, right]
                    .reference()
                    .application()
                    .strict()
            }
        };
        Ok(Value::from_inner(expression.capture()?))
    }
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Any>, Error> {
    if combination.len()? != 4 {
        return Err(Error::WrongType);
    }
    let [limit, closure, haystack, needle] = combination.get_range(0)?;
    let closure = closure.checked::<Object<Tree>>()?;
    if closure.len()? != 5 {
        return Err(Error::WrongType);
    }
    let [mapper, add, split] = closure.get_range(2)?;
    let split = split.checked::<Object<Blob>>()?.read_u64()?;
    if split == 0 {
        return Err(Error::OutOfBounds);
    }
    let haystack = haystack.checked::<Object>()?;
    let needle = needle.checked::<Object<Blob>>()?;
    if needle.is_empty()? {
        return Ok(Blob::create(0u64.to_le_bytes()).erase());
    }
    let chunks = match haystack.data_type()? {
        DataType::Blob => split_blob(&haystack.checked::<Object<Blob>>()?, split)?,
        DataType::Tree => supplied_chunks(&haystack.checked::<Object<Tree>>()?)?,
    };
    Job {
        limit: Value::from_inner(limit),
        mapper: Value::from_inner(mapper),
        add: Value::from_inner(add),
        needle,
    }
    .plan(&chunks)?
    .capture()
}
