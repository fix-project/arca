#![no_main]

use anyhow::{Context, Result};
use fixwasm::{Any, Blob, Error, Handle, Object, Tree, Value, ValueType, files, tree};
use flatware_adapt::link_program;
use std::collections::VecDeque;

fn materialize(mut value: Handle<Any>) -> std::result::Result<Handle<Any>, Error> {
    loop {
        value = match value.value_type()? {
            ValueType::Ref => value.identification().strict().eval()?,
            ValueType::Thunk => value.strict().eval()?,
            ValueType::Encode => value.eval()?,
            _ => return Ok(value),
        };
    }
}

fn read_library(
    root: &Handle<Object<Tree>>,
    name: &str,
) -> std::result::Result<Option<Vec<u8>>, Error> {
    let mut directories = vec![root.clone()];
    let mut parts = VecDeque::from([name.as_bytes().to_vec()]);
    let mut symlinks = 0;
    while let Some(part) = parts.pop_front() {
        match part.as_slice() {
            b"." => continue,
            b".." => {
                if directories.len() == 1 {
                    return Ok(None);
                }
                directories.pop();
                continue;
            }
            _ => {}
        }
        let directory = directories.last().unwrap();
        let part = Blob::create(part);
        let mut entry = None;
        for descriptor in directory.iter()? {
            let descriptor = materialize(descriptor)?.checked::<Object<Tree>>()?;
            if files::name(&descriptor)?.equals(&part)? {
                entry = Some(descriptor);
                break;
            }
        }
        let Some(entry) = entry else { return Ok(None) };
        let stat = materialize(files::stat(&entry)?)?.checked::<Object<Tree>>()?;
        let contents = || materialize(files::contents(&entry)?);
        match files::read_stat(&stat)?.filetype {
            3 => directories.push(contents()?.checked::<Object<Tree>>()?),
            4 if parts.is_empty() => {
                return Ok(Some(contents()?.checked::<Object<Blob>>()?.read()?));
            }
            7 => {
                let target = contents()?.checked::<Object<Blob>>()?.read()?;
                symlinks += 1;
                if symlinks > 40
                    || target.is_empty()
                    || target.starts_with(b"/")
                    || target.contains(&0)
                {
                    return Ok(None);
                }
                for part in target
                    .rsplit(|&byte| byte == b'/')
                    .filter(|part| !part.is_empty())
                {
                    parts.push_front(part.to_vec());
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn library(root: &Handle<Object<Tree>>, name: &str) -> Result<Vec<u8>> {
    read_library(root, name)
        .map_err(|error| anyhow::anyhow!("reading /lib/{name}: {error:?}"))?
        .with_context(|| format!("missing library /lib/{name}"))
}

fn library_root(input: Handle<Any>) -> Result<Handle<Object<Tree>>> {
    materialize(input)
        .and_then(|value| value.checked::<Object<Tree>>())
        .map_err(|error| anyhow::anyhow!("reading /lib: {error:?}"))
}

fn loader_tag(
    combination: &Handle<Object<Tree>>,
    payload: impl Value,
    kind: &[u8],
) -> std::result::Result<Handle<Any>, Error> {
    Ok(
        tree![combination.get(1).get(1), payload, Blob::create(kind)]
            .tag()?
            .erase(),
    )
}

fn shebang(
    guest: &Handle<Object<Blob>>,
    combination: &Handle<Object<Tree>>,
) -> std::result::Result<Option<Handle<Any>>, Error> {
    let mut header = [0u8; 256];
    let length = guest.len()?;
    let count = length.min(header.len() as u64) as usize;
    guest.read_into(0, &mut header[..count])?;
    let Some(line) = header[..count].strip_prefix(b"#!") else {
        return Ok(None);
    };
    let end = line
        .iter()
        .position(|&byte| byte == b'\n' || byte == 0)
        .unwrap_or(line.len());
    let space = |byte: &u8| matches!(byte, b' ' | b'\t');
    let line = &line[..end];
    let start = line.iter().position(|byte| !space(byte));
    let Some(start) = start else {
        return loader_tag(
            combination,
            Blob::create(b"missing script interpreter"),
            b"Error",
        )
        .map(Some);
    };
    let line = &line[start..];
    let split = line.iter().position(space).unwrap_or(line.len());
    if split == line.len() && end == header.len() - 2 && length > count as u64 {
        return loader_tag(
            combination,
            Blob::create(b"truncated script interpreter"),
            b"Error",
        )
        .map(Some);
    }
    let option = &line[split..];
    let option_start = option
        .iter()
        .position(|byte| !space(byte))
        .unwrap_or(option.len());
    let option_end = option
        .iter()
        .rposition(|byte| !space(byte))
        .map_or(option.len(), |last| last + 1);
    loader_tag(
        combination,
        tree![
            Blob::create(&line[..split]),
            Blob::create(&option[option_start..option_end])
        ],
        b"Script",
    )
    .map(Some)
}

fn load(combination: &Handle<Object<Tree>>) -> std::result::Result<Handle<Any>, Error> {
    let guest = combination.get(2).checked::<Object<Blob>>()?;
    if let Some(script) = shebang(&guest, combination)? {
        return Ok(script);
    }
    let mut root = None;
    match link_program(&guest.read()?, |name| {
        let root = match &mut root {
            Some(root) => root,
            slot => slot.insert(library_root(combination.get(3))?),
        };
        library(root, name)
    }) {
        Ok(None) => Ok(tree![guest.reference()].erase()),
        Ok(Some(bytes)) => Ok(tree![Blob::create(bytes).reference()].erase()),
        Err(error) => loader_tag(combination, Blob::create(format!("{error:#}")), b"Error"),
    }
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> std::result::Result<Handle<Any>, Error> {
    match combination.len()? {
        4 => return load(combination),
        6 => {}
        8 => return Ok(tree![combination.get(1).get(1).get(2)].erase()),
        _ => return Err(Error::WrongType),
    }
    let loaded = load(combination)?;
    if loaded.is_tag()? {
        return Ok(tree![0u64, combination.get(1), loaded].erase());
    }
    let module = loaded.get(0);
    let compiler = combination.get(4);
    let size = match combination.get(5).read_u64()? {
        u64::MAX => module.len()?,
        size => size,
    };
    let memory = (512 + (size.div_ceil(128 << 10) + 1) * 4) << 20;
    let compiled = tree![memory, compiler, module].application();
    fixwasm::advise(&compiled, fixwasm::advice::CANONICALIZE, b"")?;
    Ok(compiled.erase())
}
