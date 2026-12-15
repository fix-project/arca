#![no_std]

use fixruntime::{Handle, Runtime, Thunk, evaluator::Rules};

struct Sequential<'a>(&'a dyn Runtime);

impl Rules for Sequential<'_> {
    fn runtime(&self) -> &dyn Runtime {
        self.0
    }
}

pub fn think(runtime: &impl Runtime, thunk: Thunk) -> Handle {
    Sequential(runtime).think(thunk).unwrap()
}

pub fn eval(runtime: &impl Runtime, input: Handle) -> Handle {
    Sequential(runtime).eval(input).unwrap()
}
