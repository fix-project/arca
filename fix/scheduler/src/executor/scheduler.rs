use crate::collector::{self, Coupon};
use crate::shell;
use crate::{kernel::Advice, shell::Value};
use alloc::{boxed::Box, string::String};
use fixwasm::Error;

/// Fix evaluation with overridable steps. Defaults recurse through the trait methods.
#[allow(async_fn_in_trait)]
pub trait Scheduler {
    /// Evaluate a value, awaiting required dependencies.
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        collector::eval(self, input, &mut |_| Ok(())).await
    }
    /// Evaluate a request whose caller accepts coupons from the named theory.
    async fn eval_in(&self, input: &Value, _theory: &Value) -> Result<Coupon, Error> {
        self.eval(input).await
    }
    /// Perform one thunk step.
    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        collector::think(self, input, &mut |_| Ok(())).await
    }
    /// Follow thunk results to an Object or Ref.
    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        collector::force(self, input, &mut |_| Ok(())).await
    }
    /// Apply an evaluated combination.
    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        collector::apply(self, &input, &mut |_| Ok(())).await
    }
    /// Obtain an Apply coupon for an evaluated combination.
    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        crate::kernel::apply(input, &mut |advice| self.on_advice(advice)).await
    }
    /// Select from an evaluated combination.
    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        collector::select(self, input, &mut |_| Ok(())).await
    }
    /// Obtain backing data, awaiting acquisition.
    async fn load(&self, value: &Value) -> Result<Value, Error> {
        self.default_load(value).await
    }
    /// Observe advice synchronously without replying to its emitting invocation.
    fn on_advice(&self, _advice: &Advice) -> Result<(), Error> {
        Ok(())
    }

    /// Handle a completed evaluation request before returning its result.
    fn complete(&self, _result: &Value) -> Result<(), Error> {
        Ok(())
    }

    /// Supply the diagnostic for a failed local session request.
    fn take_error_detail(&self) -> Option<String> {
        None
    }

    fn discovering(&self) -> bool {
        false
    }

    /// Allow local-only proofs for private successors of public Force requests.
    fn linear_continuations(&self) -> bool {
        false
    }

    async fn finish_private_step(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Identify locally available backing data; report an error when it is unavailable.
    async fn default_load(&self, value: &Value) -> Result<Value, Error> {
        if let Some(value) = crate::storage::identify(value)? {
            return Ok(value);
        }
        recover_checkpoint(self, value)
            .await?
            .ok_or(Error::OutOfBounds)
    }
}

pub async fn recover_checkpoint(
    policy: &(impl Scheduler + ?Sized),
    state: &Value,
) -> Result<Option<Value>, Error> {
    use crate::storage;
    let Some((producer, original)) = storage::checkpoint_replay(state)? else {
        return Ok(None);
    };
    Box::pin(load_application(policy, &producer)).await?;
    let replayed =
        match crate::kernel::apply(&producer, &mut |advice| policy.on_advice(advice)).await {
            Err(Error::Busy) => {
                Box::pin(load_application(policy, &producer)).await?;
                crate::kernel::apply(&producer, &mut |advice| policy.on_advice(advice)).await?
            }
            result => result?,
        };
    let pair = collector::result(&replayed)?;
    let new_state = shell::child(&shell::child(&pair, 1)?, 1)?;
    let witness =
        collector::continuation_recovery(&replayed, &new_state)?.ok_or(Error::WrongType)?;
    let recipe = shell::child(&collector::claim(&witness)?.into(), 2)?;
    let reverse = collector::exchange(
        collector::Exchange::Symmetry,
        &recipe,
        &new_state,
        &[collector::coupon(witness)?],
    )?;
    let equivalent = collector::exchange(
        collector::Exchange::Transitivity,
        state,
        &new_state,
        &[collector::coupon(original)?, collector::coupon(reverse)?],
    )?;
    storage::restore_checkpoint(state, &equivalent)?;
    storage::identify(state)
}

pub(crate) async fn load_application(
    policy: &(impl Scheduler + ?Sized),
    combination: &Value,
) -> Result<(), Error> {
    if let Some(backing) = crate::storage::resume_backing(combination)? {
        policy.load(&backing).await?;
    }
    Ok(())
}
