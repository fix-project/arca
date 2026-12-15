use crate::executor::Scheduler;
use crate::kernel;
use crate::shell::{self, Value, as_tree, capture, child, fields};
use crate::storage;
use alloc::{boxed::Box, vec::Vec};
pub use fixwasm::coupon::Exchange;
use fixwasm::{DataType, Error, ThunkType, Value as AsValue, ValueType, backend::Tree, tree};

/// Exchange explicitly supplied coupons for a requested conclusion.
pub fn exchange(
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    coupons: &[Tree],
) -> Result<Value, Error> {
    kernel::collect(&request(rule, lhs, rhs, coupons)?)
}

/// Build an exchange request without invoking the collector.
pub fn request(rule: Exchange, lhs: &Value, rhs: &Value, coupons: &[Tree]) -> Result<Value, Error> {
    build_request(rule, lhs, rhs, coupons, true)
}

fn build_request(
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    coupons: &[Tree],
    canonicalize_mismatches: bool,
) -> Result<Value, Error> {
    let mut operands = None;
    if matches!(rule, Exchange::Eval | Exchange::Congruence)
        && !coupons.is_empty()
        && let (Ok(lhs), Ok(rhs)) = (as_tree(lhs), as_tree(rhs))
    {
        if lhs.len()? != coupons.len() as u64 || rhs.len()? != coupons.len() as u64 {
            return Err(Error::WrongType);
        }
        operands = Some((lhs, rhs));
    }
    let mut canonicalize = false;
    let mut witnesses = Vec::with_capacity(coupons.len());
    for (index, coupon) in coupons.iter().enumerate() {
        let [author, reference] = as_tree(coupon)?.get_range(0)?;
        let reference = capture(reference)?;
        let claim = storage::identify(&reference)?.ok_or(Error::OutOfBounds)?;
        if !canonicalize {
            let claim = as_tree(&claim)?;
            if claim.len()? != 3 {
                return Err(Error::WrongType);
            }
            canonicalize = !reference.capture()?.same_handle_bytes(&claim.reference())
                || !(author.value_type()? == ValueType::Object
                    && author.data_type()? == DataType::Tree
                    && author.len()? == 0
                    && !author.is_tag()?);
            if let Some((lhs, rhs)) = &operands
                && !canonicalize
            {
                let [input, output] = claim.get_range(1)?;
                canonicalize = !lhs.get(index).same_handle_bytes(&input)
                    || !rhs.get(index).same_handle_bytes(&output);
            }
        }
        witnesses.push(capture(tree![coupon, claim])?);
    }
    if operands.is_none() && !canonicalize {
        canonicalize = !same_exchange_operands(rule, lhs, rhs, &witnesses)?;
    }
    let request = capture(tree![
        rule as u64,
        lhs,
        rhs,
        fixwasm::Tree::from_iter(&witnesses)
    ])?;
    if canonicalize && canonicalize_mismatches {
        storage::canonical_value(&request)
    } else {
        Ok(request)
    }
}

fn same_exchange_operands(
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    witnesses: &[Value],
) -> Result<bool, Error> {
    let lhs = lhs.capture()?;
    let rhs = rhs.capture()?;
    let claim = |index: usize| as_tree(&child(&witnesses[index], 1)?);
    Ok(match (rule, witnesses.len()) {
        (Exchange::Reflexivity, 0) => lhs.same_handle_bytes(&rhs),
        (Exchange::Eval, 0) if lhs.data_type() != Ok(DataType::Tree) => lhs.same_handle_bytes(&rhs),
        (Exchange::Think, 0) if lhs.unsound_thunk_type()? == ThunkType::Identification => {
            lhs.same_handle_bytes(&rhs.identification())
        }
        (Exchange::Think, 2) => {
            let [input, evaluated] = claim(0)?.get_range(1)?;
            let thunk = match lhs.unsound_thunk_type()? {
                ThunkType::Application => input.application(),
                ThunkType::Selection => input.selection(),
                ThunkType::Identification => return Ok(true),
            };
            let [application, applied] = claim(1)?.get_range(1)?;
            lhs.same_handle_bytes(&thunk)
                && evaluated.same_handle_bytes(&application)
                && rhs.same_handle_bytes(&applied)
        }
        (Exchange::ThinkToForce | Exchange::ThunkEq | Exchange::EvalResultEq, 1) => {
            let [input, result] = claim(0)?.get_range(1)?;
            lhs.same_handle_bytes(&input) && rhs.same_handle_bytes(&result)
        }
        (Exchange::ThunkStrictEq | Exchange::ThunkShallowEq, 1) => {
            let [input, result] = claim(0)?.get_range(1)?;
            let encoded = if rule == Exchange::ThunkStrictEq {
                rhs.strict()
            } else {
                rhs.shallow()
            };
            lhs.same_handle_bytes(&input) && encoded.same_handle_bytes(&result)
        }
        (Exchange::ForceToEncode, 1) => {
            let [thunk, result] = claim(0)?.get_range(1)?;
            if lhs.is_strict()? {
                lhs.same_handle_bytes(&thunk.strict())
                    && if result.value_type()? == ValueType::Ref {
                        rhs.reference().same_handle_bytes(&result)
                    } else {
                        rhs.same_handle_bytes(&result)
                    }
            } else {
                lhs.same_handle_bytes(&thunk.shallow())
                    && if result.value_type()? == ValueType::Object {
                        rhs.same_handle_bytes(&result.reference())
                    } else {
                        rhs.same_handle_bytes(&result)
                    }
            }
        }
        (Exchange::Symmetry, 1) => {
            let [input, result] = claim(0)?.get_range(1)?;
            lhs.same_handle_bytes(&result) && rhs.same_handle_bytes(&input)
        }
        (Exchange::EvalEq | Exchange::ForceEq, 2) => {
            let [first_input, first_result] = claim(0)?.get_range(1)?;
            let [second_input, second_result] = claim(1)?.get_range(1)?;
            let (lhs_result, rhs_result) = if rule == Exchange::EvalEq {
                (&second_result, &first_result)
            } else {
                (&first_result, &second_result)
            };
            first_input.same_handle_bytes(&second_input)
                && lhs.same_handle_bytes(lhs_result)
                && rhs.same_handle_bytes(rhs_result)
        }
        _ => true,
    })
}

/// Prove equivalence between a continuation state Ref and its replay expression.
/// The Apply result must be the pair returned by `return_cc`.
pub fn continuation_recovery(apply: &Value, state: &Value) -> Result<Option<Value>, Error> {
    let Some((input, pair)) = continuation_apply_claim(apply)? else {
        return Ok(None);
    };
    let Ok(fields) = as_tree(&pair) else {
        return Ok(None);
    };
    if fields.len()? != 2 || pair.is_tag()? {
        return Ok(None);
    }
    prove_continuation_recovery(apply, &input, pair, &[1], state)
}

/// Prove that a state Ref equals a shallow projection from an Apply replay.
/// `tag_path` selects a kernel Continuation tag from the result through resident Object Trees.
pub fn continuation_recovery_at(
    apply: &Value,
    tag_path: &[usize],
    state: &Value,
) -> Result<Option<Value>, Error> {
    let Some((input, result)) = continuation_apply_claim(apply)? else {
        return Ok(None);
    };
    prove_continuation_recovery(apply, &input, result, tag_path, state)
}

fn continuation_apply_claim(apply: &Value) -> Result<Option<(Value, Value)>, Error> {
    let Ok(fields) = as_tree(apply) else {
        return Ok(None);
    };
    if !apply.is_tag()? || fields.len()? != 2 || !kernel_author(&child(apply, 0)?)? {
        return Ok(None);
    }
    let claim = claim(apply)?;
    if claim.len() != 3 || child(&claim, 0)?.read_u64()? != 2 {
        return Ok(None);
    }
    Ok(Some((child(&claim, 1)?, child(&claim, 2)?)))
}

fn prove_continuation_recovery(
    apply: &Value,
    input: &Value,
    result: Value,
    tag_path: &[usize],
    state: &Value,
) -> Result<Option<Value>, Error> {
    if state.value_type() != ValueType::Ref || state.data_type()? != DataType::Tree {
        return Ok(None);
    }
    let mut parents = Vec::with_capacity(tag_path.len() + 1);
    let mut tag = result;
    for &index in tag_path {
        let Ok(fields) = as_tree(&tag) else {
            return Ok(None);
        };
        if !tag.is_value()? || index as u64 >= fields.len()? {
            return Ok(None);
        }
        let next = child(&tag, index)?;
        parents.push(tag);
        tag = next;
    }
    let Ok(fields) = as_tree(&tag) else {
        return Ok(None);
    };
    if fields.len()? != 3
        || !tag.is_value()?
        || !tag.is_tag()?
        || !child(&tag, 2)?
            .capture()?
            .same_handle_bytes(&fixwasm::Blob::create(b"Continuation"))
        || !kernel_author(&child(&tag, 0)?)?
        || !child(&tag, 1)?
            .capture()?
            .same_handle_bytes(&state.capture()?)
    {
        return Ok(None);
    }
    parents.push(tag);

    let mut thunk = capture(input.application())?;
    let mut forced = derive_force(&thunk, &parents[0], [storage::eval(input)?, apply.clone()])?;
    for (&index, pair) in tag_path.iter().zip(parents.windows(2)) {
        (thunk, forced) = force_projection(&thunk, &pair[0], forced, index, &pair[1])?;
    }
    let tag = parents.last().unwrap();
    let (selection, force) = force_projection(&thunk, tag, forced, 1, state)?;
    let recipe = capture(selection.shallow())?;
    let equivalent = local_exchange(Exchange::ForceToEncode, &recipe, state, &[force])?;
    local_exchange(Exchange::Symmetry, state, &recipe, &[equivalent]).map(Some)
}

fn local_exchange(
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    premises: &[Value],
) -> Result<Value, Error> {
    let premises = premises
        .iter()
        .cloned()
        .map(coupon)
        .collect::<Result<Vec<_>, _>>()?;
    kernel::collect(&build_request(rule, lhs, rhs, &premises, false)?)
}

fn derive_force(thunk: &Value, result: &Value, premises: [Value; 2]) -> Result<Value, Error> {
    let thought = local_exchange(Exchange::Think, thunk, result, &premises)?;
    local_exchange(Exchange::ThinkToForce, thunk, result, &[thought])
}

fn derive_eval(expression: &Value, result: &Value, forced: Value) -> Result<Value, Error> {
    let equivalent = local_exchange(Exchange::ForceToEncode, expression, result, &[forced])?;
    let inverse = local_exchange(Exchange::Symmetry, result, expression, &[equivalent])?;
    local_exchange(
        Exchange::EvalEq,
        expression,
        result,
        &[storage::eval(result)?, inverse],
    )
}

fn force_projection(
    parent: &Value,
    evaluated: &Value,
    parent_force: Value,
    index: usize,
    result: &Value,
) -> Result<(Value, Value), Error> {
    let target = capture(parent.strict())?;
    let target_eval = derive_eval(&target, evaluated, parent_force)?;
    let index = capture(index as u64)?;
    let operands = capture(tree![&target, &index])?;
    let ready = capture(tree![evaluated, &index])?;
    let evaluated = local_exchange(
        Exchange::Eval,
        &operands,
        &ready,
        &[target_eval, storage::eval(&index)?],
    )?;
    let thunk = capture(operands.selection())?;
    let forced = derive_force(&thunk, result, [evaluated, storage::select(&ready)?])?;
    Ok((thunk, forced))
}

/// Find available coupons authored by the kernel.
pub fn claims(code: u64, input: &Value) -> Result<Vec<Value>, Error> {
    let mut results = Vec::new();
    for coupon in fields(&storage::claims(code, input)?)? {
        if !coupon.is_tag()? || as_tree(&coupon)?.len()? != 2 {
            continue;
        }
        let author = child(&coupon, 0)?;
        if !kernel_author(&author)? {
            continue;
        }
        let Some(claim) = storage::identify(&child(&coupon, 1)?)? else {
            continue;
        };
        if as_tree(&claim)?.len()? != 3 {
            continue;
        }
        results.push(coupon);
    }
    Ok(results)
}
fn produced(
    coupon: Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let coupon = self::coupon(coupon)?;
    retain(&coupon)?;
    Ok(coupon.into_value())
}
fn kernel_author(author: &Value) -> Result<bool, Error> {
    let Ok(author) = as_tree(author) else {
        return Ok(false);
    };
    Ok(!author.is_tag()? && author.len()? == 0)
}

/// Validate a kernel coupon against the operation and its input.
pub fn validate(coupon: Value, operation: u64, input: &Value) -> Result<Option<Value>, Error> {
    if !coupon.is_tag()? || as_tree(&coupon)?.len()? != 2 {
        return Ok(None);
    }
    let author = child(&coupon, 0)?;
    if !kernel_author(&author)? {
        return Ok(None);
    }
    let reference = child(&coupon, 1)?;
    if reference.value_type() != ValueType::Ref {
        return Ok(None);
    }
    let Some(claim) = storage::identify(&reference)? else {
        return Ok(None);
    };
    let claim = fields(&claim)?;
    if claim.len() != 3 || !AsValue::equals(&claim[0], operation)? {
        return Ok(None);
    }
    if !claim[1].capture()?.same_handle_bytes(&input.capture()?)
        && storage::canonical_value(&claim[1])?.raw_handle_bytes()?
            != storage::canonical_value(input)?.raw_handle_bytes()?
    {
        return Ok(None);
    }
    Ok(Some(coupon))
}
async fn collect(
    policy: &(impl Scheduler + ?Sized),
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    premises: &[Value],
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    if policy.discovering() {
        return core::future::pending().await;
    }
    let premises = premises
        .iter()
        .cloned()
        .map(coupon)
        .collect::<Result<Vec<_>, _>>()?;
    let combination = request(rule, lhs, rhs, &premises)?;
    let coupon = self::coupon(kernel::collect(&combination)?)?;
    retain(&coupon)?;
    Ok(coupon.into_value())
}

async fn rebase_input(
    policy: &(impl Scheduler + ?Sized),
    rule: Exchange,
    input: &Value,
    coupon: Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let proved_input = child(&claim(&coupon)?.into_value(), 1)?;
    if input.same_handle_bytes(&proved_input) || policy.discovering() {
        return Ok(coupon);
    }

    let equality = storage::canonicalize(input)?;
    if !proved_input.same_handle_bytes(&result(&equality)?) {
        return Ok(coupon);
    }
    let equality = collect(
        policy,
        Exchange::Symmetry,
        &proved_input,
        input,
        &[equality],
        retain,
    )
    .await?;
    let output = result(&coupon)?;
    let premises = match rule {
        Exchange::EvalEq => [coupon, equality],
        Exchange::ForceEq => [equality, coupon],
        _ => unreachable!(),
    };
    collect(policy, rule, input, &output, &premises, retain).await
}

/// Produce an Eval coupon eagerly, asking the scheduler for dependency coupons.
pub async fn eval(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::evaluation(1, input);
    let result = async {
        if input.value_type() == ValueType::Encode {
            let thunk = storage::thunk(input)?;
            let forced = Box::pin(policy.force(&thunk)).await?;
            let forced = rebase_input(policy, Exchange::ForceEq, &thunk, forced, retain).await?;
            let forced_result = result(&forced)?;
            let result = if input.is_strict()? {
                policy.load(&forced_result).await?
            } else {
                shell::reference(&forced_result)?
            };
            let evaluated = Box::pin(policy.eval(&result)).await?;
            let evaluated =
                rebase_input(policy, Exchange::EvalEq, &result, evaluated, retain).await?;
            let eq = collect(
                policy,
                Exchange::ForceToEncode,
                input,
                &result,
                &[forced],
                retain,
            )
            .await?;
            let sym = collect(policy, Exchange::Symmetry, &result, input, &[eq], retain).await?;
            collect(
                policy,
                Exchange::EvalEq,
                input,
                &self::result(&evaluated)?,
                &[evaluated, sym],
                retain,
            )
            .await
        } else if input.is_value()? {
            if input.value_type() == ValueType::Object {
                policy.load(input).await?;
            }
            produced(crate::storage::eval(input)?, retain)
        } else {
            let data = policy.load(input).await?;
            let mut coupons = Vec::new();
            let children = fields(&data)?;
            let progress = crate::progress::tree(input, children.len(), !policy.discovering());
            let result = async {
                for value in &children {
                    coupons.push(Box::pin(policy.eval(value)).await?);
                    progress.completed();
                }
                eval_tree(policy, input, &coupons, retain).await
            }
            .await;
            progress.finish(result)
        }
    }
    .await;
    evaluation.finish(result)
}
/// Produce a Think coupon eagerly, asking the scheduler for dependency coupons.
pub async fn think(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::evaluation(4, input);
    let result = async {
        let kind = input.unsound_thunk_type()?;
        if kind == ThunkType::Identification {
            return collect(
                policy,
                Exchange::Think,
                input,
                &storage::reference(input)?,
                &[],
                retain,
            )
            .await;
        }
        let data = policy.load(input).await?;
        let evaluated = Box::pin(policy.eval(&data)).await?;
        let evaluated = rebase_input(policy, Exchange::EvalEq, &data, evaluated, retain).await?;
        let result = result(&evaluated)?;
        let coupon = match kind {
            ThunkType::Application => Box::pin(policy.apply(result)).await?,
            ThunkType::Selection => Box::pin(policy.select(&result)).await?,
            _ => unreachable!(),
        };
        collect(
            policy,
            Exchange::Think,
            input,
            &self::result(&coupon)?,
            &[evaluated, coupon],
            retain,
        )
        .await
    }
    .await;
    evaluation.finish(result)
}
/// Produce a Force coupon eagerly, asking the scheduler for dependency coupons.
pub async fn force(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::evaluation(3, input);
    evaluation.finish(force_chain(policy, input, None, retain).await)
}

fn recovery_witness(
    origin: &Value,
    current: &Value,
    successor: &Value,
    step: &Value,
) -> Result<Option<Value>, Error> {
    if origin.same_handle_bytes(current) {
        return Ok(Some(step.clone()));
    }
    if let Some((replay, witness)) = storage::application_recovery(current)?
        && origin.same_handle_bytes(&replay)
    {
        return local_exchange(
            Exchange::Transitivity,
            origin,
            successor,
            &[witness, step.clone()],
        )
        .map(Some);
    }
    let Some(combination) = storage::identify(origin)? else {
        return Ok(None);
    };
    for applied in claims(2, &combination)? {
        let Some((input, output)) = continuation_apply_claim(&applied)? else {
            continue;
        };
        if !input.same_handle_bytes(&combination) || !output.same_handle_bytes(successor) {
            continue;
        }
        if !combination.is_value()? {
            return Ok(None);
        }
        let thought = local_exchange(
            Exchange::Think,
            origin,
            successor,
            &[storage::eval(&combination)?, applied],
        )?;
        return local_exchange(Exchange::ThunkEq, origin, successor, &[thought]).map(Some);
    }
    Ok(None)
}

async fn force_chain(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    mut prefetched: Option<Value>,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    async {
        let mut current = input.clone();
        let mut equivalence = None;
        let mut first = true;
        let mut private = false;
        let mut local = |_: &Tree| Ok(());
        let forced = loop {
            if !first
                && prefetched.is_none()
                && let Some(coupon) = claims(3, &current)?.into_iter().next()
            {
                if policy.discovering() {
                    return core::future::pending().await;
                }
                kernel::cached(3, &current)?;
                break coupon;
            }
            first = false;
            let thought = match prefetched.take() {
                Some(thought) => Ok(thought),
                None => Box::pin(policy.think(&current)).await,
            };
            let keep: &mut dyn FnMut(&Tree) -> Result<(), Error> =
                if private { &mut local } else { &mut *retain };
            let (next, step, reply) = match thought {
                Ok(thought) => {
                    let result = result(&thought)?;
                    let kind = result.value_type();
                    if matches!(kind, ValueType::Object | ValueType::Ref) {
                        break collect(
                            policy,
                            Exchange::ThinkToForce,
                            &current,
                            &result,
                            &[thought],
                            keep,
                        )
                        .await?;
                    }
                    let next = storage::thunk(&result)?;
                    let (step, reply) = if policy.discovering() {
                        (None, None)
                    } else {
                        let rule = if kind == ValueType::Thunk {
                            Exchange::ThunkEq
                        } else if result.is_strict()? {
                            Exchange::ThunkStrictEq
                        } else {
                            Exchange::ThunkShallowEq
                        };
                        let reply = if rule == Exchange::ThunkEq && policy.linear_continuations() {
                            storage::private_replay(&next)?
                        } else {
                            None
                        };
                        let keep = if reply.is_some() { &mut local } else { keep };
                        (
                            Some(collect(policy, rule, &current, &next, &[thought], keep).await?),
                            reply,
                        )
                    };
                    (next, step, reply)
                }
                Err(error) => {
                    let Some((replay, witness)) = storage::application_recovery(&current)? else {
                        return Err(error);
                    };
                    if policy.discovering() {
                        return core::future::pending().await;
                    }
                    break Box::pin(force_from_replay(policy, &current, replay, witness, keep))
                        .await?;
                }
            };
            if let Some(step) = step {
                let resume = if let Some((origin, reply)) = reply {
                    recovery_witness(&origin, &current, &next, &step)?
                        .map(|witness| (reply, witness))
                } else {
                    None
                };
                let keep: &mut dyn FnMut(&Tree) -> Result<(), Error> =
                    if private || resume.is_some() {
                        &mut local
                    } else {
                        &mut *retain
                    };
                let proof = match equivalence {
                    Some(previous) => {
                        collect(
                            policy,
                            Exchange::Transitivity,
                            input,
                            &next,
                            &[previous, step],
                            keep,
                        )
                        .await?
                    }
                    None => step,
                };
                if let Some((reply, witness)) = resume {
                    let evaluated = Box::pin(policy.eval(&reply)).await?;
                    if let Some(thought) =
                        kernel::think_private(next.clone(), &witness, &evaluated, &mut |advice| {
                            policy.on_advice(advice)
                        })
                        .await?
                    {
                        storage::cache(&thought)?;
                        policy.finish_private_step().await?;
                        private = true;
                        prefetched = Some(thought);
                    }
                }
                equivalence = Some(proof);
            }
            current = next;
        };
        let keep: &mut dyn FnMut(&Tree) -> Result<(), Error> =
            if private { &mut local } else { &mut *retain };
        let forced = rebase_input(policy, Exchange::ForceEq, &current, forced, keep).await?;
        if let Some(equivalence) = equivalence {
            let sym = collect(
                policy,
                Exchange::Symmetry,
                &current,
                input,
                &[equivalence],
                keep,
            )
            .await?;
            collect(
                policy,
                Exchange::ForceEq,
                input,
                &self::result(&forced)?,
                &[sym, forced],
                retain,
            )
            .await
        } else {
            Ok(forced)
        }
    }
    .await
}
async fn force_from_replay(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    replay: Value,
    witness: Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let mut local = |_: &Tree| Ok(());
    let forced = if let Some(complete) = claims(3, &replay)?.into_iter().next() {
        complete
    } else {
        let origin = policy.load(&replay).await?;
        let identity = storage::eval(&origin)?;
        crate::executor::load_application(policy, &origin).await?;
        let fresh = policy.apply_coupon(&origin).await?;
        let thought = collect(
            policy,
            Exchange::Think,
            &replay,
            &result(&fresh)?,
            &[identity, fresh],
            &mut local,
        )
        .await?;
        Box::pin(force_chain(policy, &replay, Some(thought), &mut local)).await?
    };
    let forced = rebase_input(policy, Exchange::ForceEq, &replay, forced, &mut local).await?;
    collect(
        policy,
        Exchange::ForceEq,
        input,
        &result(&forced)?,
        &[witness, forced],
        retain,
    )
    .await
}

/// Run an application and pass its Apply coupon to the supplied retention callback.
pub async fn apply(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::evaluation(2, input);
    let result = async {
        crate::executor::load_application(policy, input).await?;
        produced(policy.apply_coupon(input).await?, retain)
    }
    .await;
    evaluation.finish(result)
}
/// Request a Select coupon and pass it to the supplied retention callback.
pub async fn select(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::evaluation(6, input);
    let result = async {
        let target = Tree::try_from(input.clone())?
            .get(0)?
            .ok_or(Error::OutOfBounds)?;
        if !matches!(target.value_type(), ValueType::Object | ValueType::Ref) {
            return Err(Error::WrongType);
        }
        policy.load(&target).await?;
        produced(crate::storage::select(input)?, retain)
    }
    .await;
    evaluation.finish(result)
}

/// Exchange the supplied child Eval coupons for a tree Eval coupon.
pub async fn eval_tree(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    coupons: &[Value],
    retain: &mut dyn FnMut(&Tree) -> Result<(), Error>,
) -> Result<Value, Error> {
    let mut premises = Vec::with_capacity(coupons.len());
    let operands = as_tree(input).ok();
    for (index, coupon) in coupons.iter().enumerate() {
        let coupon = if let Some(operands) = &operands {
            let operand = capture(operands.get(index))?;
            rebase_input(policy, Exchange::EvalEq, &operand, coupon.clone(), retain).await?
        } else {
            coupon.clone()
        };
        premises.push(coupon);
    }
    let results = premises.iter().map(result).collect::<Result<Vec<_>, _>>()?;
    collect(
        policy,
        Exchange::Eval,
        input,
        &Tree::new(&results),
        &premises,
        retain,
    )
    .await
}

/// Check a coupon Tag and its locally available claim.
pub fn coupon(value: Value) -> Result<Tree, Error> {
    let coupon = Tree::try_from(value)?;
    if !coupon.is_tag() || coupon.len() != 2 {
        return Err(Error::WrongType);
    }
    if claim(&coupon)?.len() != 3 {
        return Err(Error::WrongType);
    }
    Ok(coupon)
}

/// Load the claim referred to by a coupon.
pub fn claim(coupon: &Value) -> Result<Tree, Error> {
    Tree::try_from(storage::identify(&child(coupon, 1)?)?.ok_or(Error::OutOfBounds)?)
        .map_err(Into::into)
}

/// Read the result named in a coupon claim.
pub fn result(coupon: &Value) -> Result<Value, Error> {
    claim(coupon)?.get(2)?.ok_or(Error::OutOfBounds)
}
