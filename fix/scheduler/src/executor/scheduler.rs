use crate::shell::{self, fields};
use crate::{kernel::Advice, shell::Value};
use alloc::{boxed::Box, string::String, vec::Vec};
use fixwasm::{Error, ThunkType, Value as AsValue, ValueType, backend::Tree};

/// Fix evaluation with overridable steps. Defaults recurse through the trait methods.
#[allow(async_fn_in_trait)]
pub trait Scheduler {
    /// Evaluate a value, awaiting required dependencies.
    async fn eval(&self, input: &Value) -> Result<Value, Error> {
        self.default_eval(input).await
    }
    /// Perform one thunk step.
    async fn think(&self, input: &Value) -> Result<Value, Error> {
        self.default_think(input).await
    }
    /// Follow thunk results to an Object or Ref.
    async fn force(&self, input: &Value) -> Result<Value, Error> {
        self.default_force(input).await
    }
    /// Apply an evaluated combination.
    async fn apply(&self, input: Value) -> Result<Value, Error> {
        self.default_apply(input).await
    }
    /// Obtain an Apply coupon for an evaluated combination.
    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        crate::kernel::apply(input, &mut |advice| self.on_advice(advice)).await
    }
    /// Select from an evaluated combination.
    async fn select(&self, input: &Value) -> Result<Value, Error> {
        self.default_select(input).await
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

    /// Evaluate without creating coupons, recursing through the scheduler's steps.
    /// Reconstructing Tags requires the scheduler to be a trusted tagger.
    async fn default_eval(&self, input: &Value) -> Result<Value, Error> {
        let evaluation = crate::progress::evaluation(1, input);
        let result = async {
            if input.value_type() == ValueType::Encode {
                let thunk = crate::storage::thunk(input)?;
                let forced = Box::pin(self.force(&thunk)).await?;
                let result = if input.is_strict()? {
                    self.load(&forced).await?
                } else {
                    shell::reference(&forced)?
                };
                Box::pin(self.eval(&result)).await
            } else if input.is_value()? {
                if input.value_type() == ValueType::Object {
                    self.load(input).await?;
                }
                Ok(input.clone())
            } else {
                let data = self.load(input).await?;
                let mut results = Vec::new();
                let children = fields(&data)?;
                let progress = crate::progress::tree(input, children.len(), !self.discovering());
                let result = async {
                    for value in &children {
                        results.push(Box::pin(self.eval(value)).await?);
                        progress.completed();
                    }
                    let result = Tree::new(&results);
                    if data.is_tag()? {
                        shell::capture(result.inner().tag_unchecked()?)
                    } else {
                        Ok(result.into_value())
                    }
                }
                .await;
                progress.finish(result)
            }
        }
        .await;
        evaluation.finish(result)
    }

    /// Perform one thunk step without creating coupons.
    async fn default_think(&self, input: &Value) -> Result<Value, Error> {
        let evaluation = crate::progress::evaluation(4, input);
        let result = async {
            let kind = input.unsound_thunk_type()?;
            if kind == ThunkType::Identification {
                return crate::storage::reference(input);
            }
            let data = self.load(input).await?;
            let evaluated = Box::pin(self.eval(&data)).await?;
            drop(data);
            match kind {
                ThunkType::Application => self.apply(evaluated).await,
                ThunkType::Selection => self.select(&evaluated).await,
                _ => unreachable!(),
            }
        }
        .await;
        evaluation.finish(result)
    }

    /// Follow thunk results without creating coupons.
    async fn default_force(&self, input: &Value) -> Result<Value, Error> {
        let evaluation = crate::progress::evaluation(3, input);
        let result = async {
            let mut current = input.clone();
            loop {
                let result = match Box::pin(self.think(&current)).await {
                    Ok(result) => result,
                    Err(error) => {
                        let Some((replay, _)) = crate::storage::application_recovery(&current)?
                        else {
                            return Err(error);
                        };
                        let origin = self.load(&replay).await?;
                        load_application(self, &origin).await?;
                        crate::kernel::run(origin, &mut |advice| self.on_advice(advice)).await?
                    }
                };
                if matches!(result.value_type(), ValueType::Object | ValueType::Ref) {
                    return Ok(result);
                }
                current = crate::storage::thunk(&result)?;
            }
        }
        .await;
        evaluation.finish(result)
    }

    /// Run an ordinary application without requesting an Apply coupon.
    async fn default_apply(&self, input: Value) -> Result<Value, Error> {
        let evaluation = crate::progress::evaluation(2, &input);
        let result = async {
            load_application(self, &input).await?;
            crate::kernel::run(input, &mut |advice| self.on_advice(advice)).await
        }
        .await;
        evaluation.finish(result)
    }

    /// Select a value without requesting a Select coupon.
    async fn default_select(&self, input: &Value) -> Result<Value, Error> {
        let evaluation = crate::progress::evaluation(6, input);
        let result = async {
            let target = fixwasm::backend::Tree::try_from(input.clone())?
                .get(0)?
                .ok_or(Error::OutOfBounds)?;
            if !matches!(target.value_type(), ValueType::Object | ValueType::Ref) {
                return Err(Error::WrongType);
            }
            self.load(&target).await?;
            crate::storage::selection(input)
        }
        .await;
        evaluation.finish(result)
    }

    /// Identify locally available backing data; report an error when it is unavailable.
    async fn default_load(&self, value: &Value) -> Result<Value, Error> {
        crate::storage::identify(value)?.ok_or(Error::OutOfBounds)
    }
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
