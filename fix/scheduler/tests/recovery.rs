#![no_std]

use fixscheduler::collector;
use fixscheduler::executor::{self, Scheduler};
use fixscheduler::shell::{AsValue, Value, as_tree, capture, child};
use fixwasm::{Error, Handle, Object, Tree};
#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

struct Recovery;
impl Scheduler for Recovery {
    async fn eval(&self, input: &Value) -> Result<Value, Error> {
        collector::eval(self, input, &mut |_| Ok(())).await
    }

    async fn think(&self, input: &Value) -> Result<Value, Error> {
        collector::think(self, input, &mut |_| Ok(())).await
    }

    async fn force(&self, input: &Value) -> Result<Value, Error> {
        collector::force(self, input, &mut |_| Ok(())).await
    }

    async fn select(&self, input: &Value) -> Result<Value, Error> {
        collector::select(self, input, &mut |_| Ok(())).await
    }

    async fn apply(&self, input: Value) -> Result<Value, Error> {
        collector::apply(self, &input, &mut |applied| {
            let result = collector::result(applied)?;
            if as_tree(&result)?.len()? == 2 {
                let state = child(&child(&result, 1)?, 1)?;
                let witness =
                    collector::continuation_recovery(applied, &state)?.ok_or(Error::WrongType)?;
                check_witness(&witness, &input, &state, &[1, 1])?;
                fixscheduler::io::log("recovery witness issued")?;
            } else {
                let inner = child(&result, 2)?;
                let state = child(&child(&inner, 0)?, 1)?;
                let witness = collector::continuation_recovery_at(applied, &[2, 0], &state)?
                    .ok_or(Error::WrongType)?;
                check_witness(&witness, &input, &state, &[2, 0, 1])?;
                for path in [&[1, 0][..], &[2, 1], &[3], &[]] {
                    assert!(collector::continuation_recovery_at(applied, path, &state)?.is_none());
                }
                let wrong_state = capture(inner.reference())?;
                assert!(
                    collector::continuation_recovery_at(applied, &[2, 0], &wrong_state)?.is_none()
                );
                fixscheduler::io::log("nested recovery witness issued")?;
            }
            Ok(())
        })
        .await
    }
}

fn check_witness(
    witness: &Value,
    application: &Value,
    state: &Value,
    path: &[u64],
) -> Result<(), Error> {
    let claim = collector::claim(witness)?;
    assert_eq!(child(&claim, 0)?.read_u64()?, 0);
    assert!(child(&claim, 1)?.same_handle_bytes(state));
    let mut expression = child(&claim, 2)?;
    assert!(expression.is_shallow()?);
    for &index in path.iter().rev() {
        let selection = fixscheduler::storage::thunk(&expression)?;
        let operands = fixscheduler::storage::identify(&selection)?.ok_or(Error::OutOfBounds)?;
        assert_eq!(child(&operands, 1)?.read_u64()?, index);
        expression = child(&operands, 0)?;
        assert!(expression.is_strict()?);
    }
    assert!(expression.same_handle_bytes(&capture(application.application().strict())?));
    Ok(())
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    let result = executor::run_inline(combination, &Recovery, &fixscheduler::io::Io)?;
    fixscheduler::kernel::worker::finish(&result)?;
    Ok(result)
}
