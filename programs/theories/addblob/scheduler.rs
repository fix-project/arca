use crate::{
    addition,
    hint::{CanonicalizationHints, Hint},
};
use alloc::{boxed::Box, vec::Vec};
use core::ops::ControlFlow;
use fixscheduler::{
    collector::{Coupon, Exchange, eval_at, name_equivalence},
    executor::{self, Graph, Scheduler},
    io::Io,
    kernel::{self, Advice},
    shell::{Value, as_tree, capture, fields},
    storage,
};
use fixwasm::{
    DataType, Error, Handle, Object, ThunkType, Tree, Value as AsValue, ValueType, tree,
};

struct Addblob<'a, 'graph>(&'a Hint<'graph>);

impl Scheduler for Addblob<'_, '_> {
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        self.0.eval(input).await
    }

    async fn eval_in(&self, input: &Value, theory: &Value) -> Result<Coupon, Error> {
        let rewrite = match normalize(input, theory).await {
            Ok(Some(rewrite)) => rewrite,
            Ok(None) | Err(Error::OutOfBounds) => return self.0.eval(input).await,
            Err(error) => return Err(error),
        };
        let evaluated = eval_at(self.0.eval(&rewrite.value).await?, &rewrite.value)?;
        Ok(Coupon::exchange_in(
            theory,
            Exchange::EvalEq,
            input,
            &evaluated.result()?,
            &[evaluated, rewrite.equivalent],
        ))
    }

    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        self.0.think(input).await
    }

    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        self.0.force(input).await
    }

    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        self.0.apply(input).await
    }

    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        self.0.apply_coupon(input).await
    }

    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        self.0.select(input).await
    }

    async fn load(&self, value: &Value) -> Result<Value, Error> {
        self.0.load(value).await
    }

    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        self.0.on_advice(advice)
    }

    fn complete(&self, result: &Value) -> Result<(), Error> {
        self.0.complete(result)
    }

    fn take_error_detail(&self) -> Option<alloc::string::String> {
        self.0.take_error_detail()
    }

    fn discovering(&self) -> bool {
        self.0.discovering()
    }

    fn linear_continuations(&self) -> bool {
        self.0.linear_continuations()
    }

    async fn finish_private_step(&self) -> Result<(), Error> {
        self.0.finish_private_step().await
    }
}

struct Rewrite {
    value: Value,
    equivalent: Coupon,
}

async fn normalize(input: &Value, theory: &Value) -> Result<Option<Rewrite>, Error> {
    let (rewritten, equivalent) = match input.value_type() {
        ValueType::Object if input.data_type()? == DataType::Tree && !input.is_tag()? => {
            return normalize_tree(input, theory).await;
        }
        ValueType::Thunk => {
            let kind = input.unsound_thunk_type()?;
            if kind == ThunkType::Identification {
                return Ok(None);
            }
            let Some(tree) = storage::identify(input)? else {
                return Ok(None);
            };
            let Some(rewrite) = Box::pin(normalize(&tree, theory)).await? else {
                return Ok(None);
            };
            let thunk = match kind {
                ThunkType::Application => rewrite.value.application(),
                ThunkType::Selection => rewrite.value.selection(),
                ThunkType::Identification => unreachable!(),
            };
            (capture(thunk)?, rewrite.equivalent)
        }
        ValueType::Encode => {
            if let ControlFlow::Break(rewrite) = balanced_addition(input, theory).await? {
                return Ok(rewrite);
            }
            let thunk = storage::thunk(input)?;
            let Some(rewrite) = Box::pin(normalize(&thunk, theory)).await? else {
                return Ok(None);
            };
            let encode = if input.is_strict()? {
                rewrite.value.strict()
            } else {
                rewrite.value.shallow()
            };
            (capture(encode)?, rewrite.equivalent)
        }
        _ => return Ok(None),
    };
    Ok(Some(congruence(input, rewritten, theory, &[equivalent])))
}

async fn normalize_tree(input: &Value, theory: &Value) -> Result<Option<Rewrite>, Error> {
    let children = fields(input)?;
    let mut changes = Vec::with_capacity(children.len());
    for child in &children {
        changes.push(Box::pin(normalize(child, theory)).await?);
    }
    if changes.iter().all(Option::is_none) {
        return Ok(None);
    }
    let rewritten = capture(Tree::from_iter(children.iter().zip(&changes).map(
        |(child, rewrite)| rewrite.as_ref().map_or(child, |rewrite| &rewrite.value),
    )))?;
    let premises: Vec<_> = children
        .iter()
        .zip(changes)
        .map(|(child, rewrite)| match rewrite {
            Some(rewrite) => rewrite.equivalent,
            None => Coupon::exchange(Exchange::Reflexivity, child, child, &[]),
        })
        .collect();
    Ok(Some(congruence(input, rewritten, theory, &premises)))
}

fn congruence(input: &Value, value: Value, theory: &Value, premises: &[Coupon]) -> Rewrite {
    let equivalent = Coupon::exchange_in(theory, Exchange::Congruence, &value, input, premises);
    Rewrite { value, equivalent }
}

async fn balanced_addition(
    input: &Value,
    theory: &Value,
) -> Result<ControlFlow<Option<Rewrite>>, Error> {
    let Some([limit, add, left, right]) = operands(input)? else {
        return Ok(ControlFlow::Continue(()));
    };
    if !addition::is_addblob(&add)? {
        return Ok(ControlFlow::Continue(()));
    }
    let (Some(left), Some(right)) = (syntax(&left, &limit, &add)?, syntax(&right, &limit, &add)?)
    else {
        return Ok(ControlFlow::Continue(()));
    };
    let original = capture(tree![left, right])?;
    let normal = balanced(&addition::leaves(&original)?)?;
    if normal.same_handle_bytes(&original) {
        return Ok(ControlFlow::Break(None));
    }
    let request = capture(tree![limit, theory, add, normal, original])?;
    let equivalent = kernel::run(request, &mut |_| Ok(())).await?;
    if !equivalent.is_tag()? {
        return Ok(ControlFlow::Continue(()));
    }
    let equivalent = Coupon::from(equivalent);
    let value = equivalent.input()?;
    if !syntax(&value, &limit, &add)?.is_some_and(|returned| returned.same_handle_bytes(&normal)) {
        return Ok(ControlFlow::Continue(()));
    }
    let proved_input = equivalent.result()?;
    if proved_input.same_handle_bytes(input) {
        return Ok(ControlFlow::Break(Some(Rewrite { value, equivalent })));
    }
    let Some(bridge) = name_equivalence(&proved_input, input)? else {
        return Ok(ControlFlow::Continue(()));
    };
    let equivalent = Coupon::exchange_in(
        theory,
        Exchange::Transitivity,
        &value,
        input,
        &[equivalent, bridge],
    );
    Ok(ControlFlow::Break(Some(Rewrite { value, equivalent })))
}

fn balanced(leaves: &[u64]) -> Result<Value, Error> {
    match leaves {
        [] => Err(Error::WrongType),
        [leaf] => capture(*leaf),
        leaves => {
            let (left, right) = leaves.split_at(leaves.len() / 2);
            capture(tree![balanced(left)?, balanced(right)?])
        }
    }
}

fn operands(value: &Value) -> Result<Option<[Value; 4]>, Error> {
    if value.value_type() != ValueType::Encode
        || !value.is_strict()?
        || value.unsound_thunk_type()? != ThunkType::Application
    {
        return Ok(None);
    }
    let Some(combination) = storage::identify(value)? else {
        return Ok(None);
    };
    if as_tree(&combination)?.len()? != 4 || combination.is_tag()? {
        return Ok(None);
    }
    Ok(fields(&combination)?.try_into().ok())
}

fn syntax(value: &Value, limit: &Value, add: &Value) -> Result<Option<Value>, Error> {
    if value.value_type() == ValueType::Object
        && value.data_type()? == DataType::Blob
        && value.len()? == 8
    {
        return Ok(Some(value.clone()));
    }
    let Some([budget, callable, left, right]) = operands(value)? else {
        return Ok(None);
    };
    if !budget.is_comparable()
        || !limit.is_comparable()
        || !callable.is_comparable()
        || !(budget.same_handle_bytes(limit) || budget.equals(limit)?)
        || !(callable.same_handle_bytes(add) || callable.equals(add)?)
    {
        return Ok(None);
    }
    match (syntax(&left, limit, add)?, syntax(&right, limit, add)?) {
        (Some(left), Some(right)) => capture(tree![left, right]).map(Some),
        _ => Ok(None),
    }
}

pub fn run(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    let graph = Graph::default();
    let hints = CanonicalizationHints::default();
    let hint = Hint::new(&graph, &hints)?;
    let io = Io;
    let result = executor::run(combination, &Addblob(&hint), &graph, &io)?;
    hint.finish(&result, &io)?;
    Ok(result)
}
