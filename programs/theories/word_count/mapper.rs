#![no_std]
extern crate alloc;

use alloc::{vec, vec::Vec};
use fixwasm::{Blob, Error, Handle, Object, Tree, Value};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

struct Matches<'a> {
    needle: &'a [u8],
    prefixes: Vec<usize>,
    matched: usize,
    count: u64,
}

impl<'a> Matches<'a> {
    fn new(needle: &'a [u8]) -> Self {
        let mut prefixes = vec![0; needle.len()];
        let mut matched = 0;
        for (index, &byte) in needle.iter().enumerate().skip(1) {
            matched = advance(needle, &prefixes, matched, byte);
            prefixes[index] = matched;
        }
        Self {
            needle,
            prefixes,
            matched: 0,
            count: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        self.matched = advance(self.needle, &self.prefixes, self.matched, byte);
        if self.matched == self.needle.len() {
            self.count += 1;
            self.matched = self.prefixes[self.matched - 1];
        }
    }
}

fn advance(needle: &[u8], prefixes: &[usize], mut matched: usize, byte: u8) -> usize {
    while matched > 0 && byte != needle[matched] {
        matched = prefixes[matched - 1];
    }
    matched + usize::from(byte == needle[matched])
}

fn count(chunk: &Handle<Object<Blob>>, needle: &[u8]) -> Result<u64, Error> {
    if needle.is_empty() {
        return Ok(0);
    }
    if needle.contains(&b'\n') {
        return Err(Error::WrongType);
    }
    let mut matcher = Matches::new(needle);
    let mut pending_cr = false;
    let mut buffer = vec![0; 65536];
    let len = usize::try_from(chunk.len()?)?;
    let mut offset = 0;
    while offset < len {
        let size = (len - offset).min(buffer.len());
        let bytes = &mut buffer[..size];
        chunk.read_into(offset, bytes)?;
        for &byte in bytes.iter() {
            if byte == b'\n' {
                pending_cr = false;
                matcher.matched = 0;
            } else {
                if pending_cr {
                    matcher.push(b'\r');
                }
                pending_cr = byte == b'\r';
                if !pending_cr {
                    matcher.push(byte);
                }
            }
        }
        offset += size;
    }
    if pending_cr {
        matcher.push(b'\r');
    }
    Ok(matcher.count)
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Object<Blob>>, Error> {
    if combination.len()? != 4 {
        return Err(Error::WrongType);
    }
    let [_, _, chunk, needle] = combination.get_range(0)?;
    Ok(Blob::create(
        count(
            &chunk.checked::<Object<Blob>>()?,
            &needle.checked::<Object<Blob>>()?.read()?,
        )?
        .to_le_bytes(),
    ))
}
