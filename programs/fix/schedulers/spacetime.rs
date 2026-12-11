use fixscheduler::shell::Value;
use fixwasm::{Error, Handle, Object, Tree};

pub fn run(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    crate::hint::run_with(combination, Some(should_memoize))
}

fn should_memoize(bytes: u64, nanos: u64) -> bool {
    u128::from(bytes) * 1_000_000_000 < u128::from(nanos) * (100 << 20)
}
