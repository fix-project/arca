#![no_std]

use fixwasm::{Any, Blob, Error, Handle, Object, Tree, Value, advice, tree};

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Handle<Any>, Error> {
    let mode = combination.get(2);
    if mode.equals(Blob::create(b"late"))? {
        fixwasm::advise(&combination.get(3), advice::CANONICALIZE, b"")?;
        return combination.get(4).capture();
    }
    if mode.equals(Blob::create(b"probe"))? {
        fixwasm::advise(combination, advice::TITLE, b"memoization probe")?;
        return combination.get(3).capture();
    }
    let probe = tree![
        combination.get(0),
        combination.get(1),
        Blob::create(b"probe"),
        combination.get(3)
    ]
    .application()
    .strict();
    let target = tree![probe];
    fixwasm::advise(&target, advice::CANONICALIZE, b"")?;
    tree![combination.get(4), target].erase().capture()
}
