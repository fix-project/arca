use crate::executor::Scheduler;
use crate::kernel;
use crate::shell::{self, Value, as_tree, capture, child, fields};
use crate::storage;
use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;
pub use fixwasm::coupon::Exchange;
use fixwasm::{DataType, Error, ThunkType, Value as AsValue, ValueType, backend::Tree, tree};

/// A coupon, or a straight-line proof of one that the runtime checks when forced.
#[derive(Clone)]
pub struct Coupon(Rc<State>);

enum State {
    Checked(Value),
    Pending {
        step: Step,
        checked: RefCell<Option<Value>>,
    },
}

enum Step {
    Identity(Value),
    Exchange(Exchange, Value, Value, Vec<Coupon>, Option<Value>),
}

/// A word of a `coupon_check` program: a number, an input, or an earlier step's result.
enum Word {
    Number(u64),
    Input(u64),
    Step(u64),
}

impl From<Value> for Coupon {
    fn from(coupon: Value) -> Self {
        Self(Rc::new(State::Checked(coupon)))
    }
}

impl Coupon {
    fn pending(step: Step) -> Self {
        Self(Rc::new(State::Pending {
            step,
            checked: RefCell::new(None),
        }))
    }

    /// Request the identity Eval coupon of a value.
    pub fn identity(value: &Value) -> Self {
        Self::pending(Step::Identity(value.clone()))
    }

    /// Request an exchange of premises for a conclusion.
    pub fn exchange(rule: Exchange, lhs: &Value, rhs: &Value, premises: &[Coupon]) -> Self {
        Self::exchange_with_author(rule, lhs, rhs, premises, None)
    }

    /// Request a conclusion under the named theory.
    pub fn exchange_in(
        theory: &Value,
        rule: Exchange,
        lhs: &Value,
        rhs: &Value,
        premises: &[Coupon],
    ) -> Self {
        Self::exchange_with_author(rule, lhs, rhs, premises, Some(theory))
    }

    fn exchange_with_author(
        rule: Exchange,
        lhs: &Value,
        rhs: &Value,
        premises: &[Coupon],
        theory: Option<&Value>,
    ) -> Self {
        Self::pending(Step::Exchange(
            rule,
            lhs.clone(),
            rhs.clone(),
            premises.to_vec(),
            theory.cloned(),
        ))
    }

    /// Read the claim of the checked coupon.
    pub fn claim(&self) -> Result<Tree, Error> {
        claim(&self.force()?)
    }

    /// Read the input of the claim. A step states its claim's input, so this does not check it.
    pub fn input(&self) -> Result<Value, Error> {
        match &*self.0 {
            State::Checked(_) => self.claim()?.get(1)?.ok_or(Error::OutOfBounds),
            State::Pending {
                step: Step::Identity(value),
                ..
            } => Ok(value.clone()),
            State::Pending {
                step: Step::Exchange(_, lhs, ..),
                ..
            } => Ok(lhs.clone()),
        }
    }

    /// Read the result of the claim. A step states its claim's result, so this does not check it,
    /// except when the collector creates the result: an Eval of a Tag from untagged fields.
    pub fn result(&self) -> Result<Value, Error> {
        match &*self.0 {
            State::Pending {
                step: Step::Identity(value),
                ..
            } => Ok(value.clone()),
            State::Pending {
                step: Step::Exchange(rule, lhs, rhs, ..),
                ..
            } if !(*rule == Exchange::Eval && lhs.is_tag()? && !rhs.is_tag()?) => Ok(rhs.clone()),
            _ => self.claim()?.get(2)?.ok_or(Error::OutOfBounds),
        }
    }

    fn unchecked(&self) -> Option<&Step> {
        match &*self.0 {
            State::Pending { step, checked } if checked.borrow().is_none() => Some(step),
            _ => None,
        }
    }

    /// Check this coupon's proof and return the coupon.
    pub fn force(&self) -> Result<Value, Error> {
        let checked = match &*self.0 {
            State::Checked(coupon) => return Ok(coupon.clone()),
            State::Pending { checked, .. } => checked,
        };
        if let Some(coupon) = checked.borrow().as_ref() {
            return Ok(coupon.clone());
        }
        let mut indices = BTreeMap::<*const State, u64>::new();
        let mut inputs = Vec::new();
        let mut program = Vec::new();
        let mut input = |value: Value| {
            inputs.push(value);
            Word::Input(inputs.len() as u64 - 1)
        };
        let mut stack = Vec::from([(self.clone(), false)]);
        while let Some((coupon, expanded)) = stack.pop() {
            let key = Rc::as_ptr(&coupon.0);
            let Some(step) = coupon.unchecked() else {
                continue;
            };
            if indices.contains_key(&key) {
                continue;
            }
            if let (false, Step::Exchange(_, _, _, premises, _)) = (expanded, step) {
                stack.push((coupon.clone(), true));
                stack.extend(
                    premises
                        .iter()
                        .rev()
                        .map(|premise| (premise.clone(), false)),
                );
                continue;
            }
            match step {
                Step::Identity(value) => {
                    program.extend([Word::Number(1), input(value.clone())]);
                }
                Step::Exchange(rule, lhs, rhs, premises, theory) => {
                    if let Some(theory) = theory {
                        program.extend([
                            Word::Number(fixwasm::coupon::CHECK_EXCHANGE_IN_THEORY),
                            input(theory.clone()),
                        ]);
                    } else {
                        program.push(Word::Number(0));
                    }
                    program.extend([
                        Word::Number(*rule as u64),
                        input(lhs.clone()),
                        input(rhs.clone()),
                        Word::Number(premises.len() as u64),
                    ]);
                    for premise in premises {
                        let word = match indices.get(&Rc::as_ptr(&premise.0)) {
                            Some(&step) => Word::Step(step),
                            None => input(premise.force()?),
                        };
                        program.push(word);
                    }
                }
            }
            indices.insert(key, indices.len() as u64);
        }
        let program = program
            .iter()
            .flat_map(|word| {
                match *word {
                    Word::Number(word) | Word::Input(word) => word,
                    Word::Step(step) => inputs.len() as u64 + step,
                }
                .to_le_bytes()
            })
            .collect::<Vec<_>>();
        let program = capture(fixwasm::Blob::create(&program))?;
        let inputs = capture(fixwasm::Tree::from_iter(&inputs))?;
        let (status, coupon) = crate::abi::coordinate(b"coupon_check", &[program, inputs])?;
        if status != 0 {
            return Err(Error::WrongType);
        }
        *checked.borrow_mut() = Some(coupon.clone());
        Ok(coupon)
    }
}

/// Exchange explicitly supplied coupons for a requested conclusion.
pub fn exchange(
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    coupons: &[Tree],
) -> Result<Value, Error> {
    let premises = coupons
        .iter()
        .map(|coupon| capture(coupon).map(Coupon::from))
        .collect::<Result<Vec<_>, _>>()?;
    match Coupon::exchange(rule, lhs, rhs, &premises).force() {
        Err(Error::WrongType) => kernel::collect(&request(rule, lhs, rhs, coupons)?),
        proof => proof,
    }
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
    let mut forced = derive_force(
        &thunk,
        &parents[0],
        [Coupon::identity(input), apply.clone().into()],
    );
    for (&index, pair) in tag_path.iter().zip(parents.windows(2)) {
        (thunk, forced) = force_projection(&thunk, &pair[0], forced, index, &pair[1])?;
    }
    let tag = parents.last().unwrap();
    let (selection, force) = force_projection(&thunk, tag, forced, 1, state)?;
    let recipe = capture(selection.shallow())?;
    let equivalent = Coupon::exchange(Exchange::ForceToEncode, &recipe, state, &[force]);
    Coupon::exchange(Exchange::Symmetry, state, &recipe, &[equivalent])
        .force()
        .map(Some)
}

fn derive_force(thunk: &Value, result: &Value, premises: [Coupon; 2]) -> Coupon {
    let thought = Coupon::exchange(Exchange::Think, thunk, result, &premises);
    Coupon::exchange(Exchange::ThinkToForce, thunk, result, &[thought])
}

fn derive_eval(expression: &Value, result: &Value, forced: Coupon) -> Coupon {
    let equivalent = Coupon::exchange(Exchange::ForceToEncode, expression, result, &[forced]);
    let inverse = Coupon::exchange(Exchange::Symmetry, result, expression, &[equivalent]);
    Coupon::exchange(
        Exchange::EvalEq,
        expression,
        result,
        &[Coupon::identity(result), inverse],
    )
}

fn force_projection(
    parent: &Value,
    evaluated: &Value,
    parent_force: Coupon,
    index: usize,
    result: &Value,
) -> Result<(Value, Coupon), Error> {
    let target = capture(parent.strict())?;
    let target_eval = derive_eval(&target, evaluated, parent_force);
    let index = capture(index as u64)?;
    let operands = capture(tree![&target, &index])?;
    let ready = capture(tree![evaluated, &index])?;
    let evaluated = Coupon::exchange(
        Exchange::Eval,
        &operands,
        &ready,
        &[target_eval, Coupon::identity(&index)],
    );
    let thunk = capture(operands.selection())?;
    let forced = derive_force(&thunk, result, [evaluated, storage::select(&ready)?.into()]);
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
/// Decide whether to save a coupon. Saving requires forcing it.
pub type Retain<'a> = &'a mut dyn FnMut(&Coupon) -> Result<(), Error>;

fn produced(coupon: Coupon, retain: Retain) -> Result<Coupon, Error> {
    retain(&coupon)?;
    Ok(coupon)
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
    premises: &[Coupon],
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    if policy.discovering() {
        return core::future::pending().await;
    }
    produced(Coupon::exchange(rule, lhs, rhs, premises), retain)
}

async fn rebase_input(
    policy: &(impl Scheduler + ?Sized),
    rule: Exchange,
    input: &Value,
    coupon: Coupon,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let proved_input = coupon.input()?;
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
        &[equality.into()],
        retain,
    )
    .await?;
    let output = coupon.result()?;
    let premises = match rule {
        Exchange::EvalEq => [coupon, equality],
        Exchange::ForceEq => [equality, coupon],
        _ => unreachable!(),
    };
    collect(policy, rule, input, &output, &premises, retain).await
}

/// Rename an Eval coupon's result to `target` when `target` is the result's canonical name.
async fn rebase_result(
    policy: &(impl Scheduler + ?Sized),
    evaluated: Coupon,
    target: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let result = evaluated.result()?;
    if result.same_handle_bytes(target) || policy.discovering() {
        return Ok(evaluated);
    }
    let renamed = storage::canonicalize(&result)?;
    if !target.same_handle_bytes(&self::result(&renamed)?) {
        return Ok(evaluated);
    }
    let input = evaluated.input()?;
    let equal = collect(
        policy,
        Exchange::EvalResultEq,
        &input,
        &result,
        &[evaluated],
        retain,
    )
    .await?;
    let equal = collect(
        policy,
        Exchange::Transitivity,
        &input,
        target,
        &[equal, renamed.into()],
        retain,
    )
    .await?;
    let inverse = collect(policy, Exchange::Symmetry, target, &input, &[equal], retain).await?;
    collect(
        policy,
        Exchange::EvalEq,
        &input,
        target,
        &[Coupon::identity(target), inverse],
        retain,
    )
    .await
}

/// Prove equivalence between two handles for the same canonically named value.
pub fn name_equivalence(lhs: &Value, rhs: &Value) -> Result<Option<Coupon>, Error> {
    if lhs.same_handle_bytes(rhs) {
        return Ok(Some(Coupon::exchange(Exchange::Reflexivity, lhs, rhs, &[])));
    }

    let left = Coupon::from(storage::canonicalize(lhs)?);
    let name = left.result()?;
    if name.same_handle_bytes(rhs) {
        return Ok(Some(left));
    }

    let right = Coupon::from(storage::canonicalize(rhs)?);
    if !name.same_handle_bytes(&right.result()?) {
        return Ok(None);
    }
    let reverse = Coupon::exchange(Exchange::Symmetry, &name, rhs, &[right]);
    Ok(Some(Coupon::exchange(
        Exchange::Transitivity,
        lhs,
        rhs,
        &[left, reverse],
    )))
}

/// Match an Eval coupon to an equivalent input handle.
pub fn eval_at(evaluation: Coupon, input: &Value) -> Result<Coupon, Error> {
    let proved_input = evaluation.input()?;
    if proved_input.same_handle_bytes(input) {
        return Ok(evaluation);
    }
    let equivalence = name_equivalence(&proved_input, input)?.ok_or(Error::WrongType)?;
    Ok(Coupon::exchange(
        Exchange::EvalEq,
        input,
        &evaluation.result()?,
        &[evaluation, equivalence],
    ))
}

/// Prove that `local` equals `named` when `named` is the canonical name of `local`.
fn renaming(local: &Value, named: &Value) -> Result<Option<Coupon>, Error> {
    if local.same_handle_bytes(named) {
        return Ok(None);
    }
    let equality = storage::canonicalize(local)?;
    Ok(named
        .same_handle_bytes(&result(&equality)?)
        .then(|| equality.into()))
}

/// Produce an Eval coupon, asking the scheduler for dependency coupons.
pub async fn eval(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let evaluation = crate::progress::evaluation(1, input);
    let result = async {
        if input.value_type() == ValueType::Encode {
            let thunk = storage::thunk(input)?;
            let forced = Box::pin(policy.force(&thunk)).await?;
            let forced = rebase_input(policy, Exchange::ForceEq, &thunk, forced, retain).await?;
            let forced_result = forced.result()?;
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
                &evaluated.result()?,
                &[evaluated, sym],
                retain,
            )
            .await
        } else if input.is_value()? {
            if input.value_type() == ValueType::Object {
                policy.load(input).await?;
            }
            produced(Coupon::identity(input), retain)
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
/// Produce a Think coupon, asking the scheduler for dependency coupons.
pub async fn think(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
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
        let result = evaluated.result()?;
        let coupon = match kind {
            ThunkType::Application => Box::pin(policy.apply(result)).await?,
            ThunkType::Selection => Box::pin(policy.select(&result)).await?,
            _ => unreachable!(),
        };
        let evaluated = rebase_result(policy, evaluated, &coupon.input()?, retain).await?;
        collect(
            policy,
            Exchange::Think,
            input,
            &coupon.result()?,
            &[evaluated, coupon],
            retain,
        )
        .await
    }
    .await;
    evaluation.finish(result)
}
/// Produce a Force coupon, asking the scheduler for dependency coupons.
pub async fn force(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let evaluation = crate::progress::evaluation(3, input);
    evaluation.finish(force_chain(policy, input, None, retain).await)
}

fn recovery_witness(
    origin: &Value,
    current: &Value,
    successor: &Value,
    step: &Coupon,
) -> Result<Option<Coupon>, Error> {
    if origin.same_handle_bytes(current) {
        return Ok(Some(step.clone()));
    }
    if let Some((replay, witness)) = storage::application_recovery(current)?
        && origin.same_handle_bytes(&replay)
    {
        return Ok(Some(Coupon::exchange(
            Exchange::Transitivity,
            origin,
            successor,
            &[witness.into(), step.clone()],
        )));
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
        let thought = Coupon::exchange(
            Exchange::Think,
            origin,
            successor,
            &[Coupon::identity(&combination), applied.into()],
        );
        return Ok(Some(Coupon::exchange(
            Exchange::ThunkEq,
            origin,
            successor,
            &[thought],
        )));
    }
    Ok(None)
}

async fn force_chain(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    mut prefetched: Option<Coupon>,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let mut current = input.clone();
    let mut equivalence = None;
    let mut first = true;
    let mut private = false;
    let mut local = |_: &Coupon| Ok(());
    let forced = loop {
        if !first
            && prefetched.is_none()
            && let Some(coupon) = claims(3, &current)?.into_iter().next()
        {
            if policy.discovering() {
                return core::future::pending().await;
            }
            kernel::cached(3, &current)?;
            break Coupon::from(coupon);
        }
        first = false;
        let thought = match prefetched.take() {
            Some(thought) => Ok(thought),
            None => Box::pin(policy.think(&current)).await,
        };
        let keep: Retain = if private { &mut local } else { &mut *retain };
        let (next, step, reply) = match thought {
            Ok(thought) => {
                let result = thought.result()?;
                let thunk = thought.input()?;
                let renamed = renaming(&current, &thunk)?;
                let kind = result.value_type();
                if matches!(kind, ValueType::Object | ValueType::Ref) {
                    break collect(
                        policy,
                        Exchange::ThinkToForce,
                        &thunk,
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
                    let step = collect(policy, rule, &thunk, &next, &[thought], keep).await?;
                    let step = match renamed {
                        Some(renamed) => {
                            collect(
                                policy,
                                Exchange::Transitivity,
                                &current,
                                &next,
                                &[renamed, step],
                                keep,
                            )
                            .await?
                        }
                        None => step,
                    };
                    (Some(step), reply)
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
                break Box::pin(force_from_replay(policy, &current, replay, witness, keep)).await?;
            }
        };
        if let Some(step) = step {
            let resume = if let Some((origin, reply)) = reply {
                recovery_witness(&origin, &current, &next, &step)?.map(|witness| (reply, witness))
            } else {
                None
            };
            let keep: Retain = if private || resume.is_some() {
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
                let evaluated = Box::pin(policy.eval(&reply)).await?.force()?;
                if let Some(thought) = kernel::think_private(
                    next.clone(),
                    &witness.force()?,
                    &evaluated,
                    &mut |advice| policy.on_advice(advice),
                )
                .await?
                {
                    storage::cache(&thought)?;
                    policy.finish_private_step().await?;
                    private = true;
                    prefetched = Some(thought.into());
                }
            }
            equivalence = Some(proof);
        }
        current = next;
    };
    let keep: Retain = if private { &mut local } else { &mut *retain };
    let forced = rebase_input(policy, Exchange::ForceEq, &current, forced, keep).await?;
    let Some(equivalence) = equivalence else {
        return Ok(forced);
    };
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
        &forced.result()?,
        &[sym, forced],
        retain,
    )
    .await
}
async fn force_from_replay(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    replay: Value,
    witness: Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let mut local = |_: &Coupon| Ok(());
    let forced = if let Some(complete) = claims(3, &replay)?.into_iter().next() {
        complete.into()
    } else {
        let origin = policy.load(&replay).await?;
        crate::executor::load_application(policy, &origin).await?;
        let fresh = Coupon::from(policy.apply_coupon(&origin).await?);
        let thought = collect(
            policy,
            Exchange::Think,
            &replay,
            &fresh.result()?,
            &[Coupon::identity(&origin), fresh],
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
        &forced.result()?,
        &[witness.into(), forced],
        retain,
    )
    .await
}

/// Run an application and pass its Apply coupon to the supplied retention callback.
pub async fn apply(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let evaluation = crate::progress::evaluation(2, input);
    let result = async {
        crate::executor::load_application(policy, input).await?;
        let coupon = match policy.apply_coupon(input).await {
            Err(Error::Busy) => {
                crate::executor::load_application(policy, input).await?;
                policy.apply_coupon(input).await?
            }
            result => result?,
        };
        produced(coupon.into(), retain)
    }
    .await;
    evaluation.finish(result)
}
/// Request a Select coupon and pass it to the supplied retention callback.
pub async fn select(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
    let evaluation = crate::progress::evaluation(5, input);
    let result = async {
        let target = Tree::try_from(input.clone())?
            .get(0)?
            .ok_or(Error::OutOfBounds)?;
        if !matches!(target.value_type(), ValueType::Object | ValueType::Ref) {
            return Err(Error::WrongType);
        }
        policy.load(&target).await?;
        produced(storage::select(input)?.into(), retain)
    }
    .await;
    evaluation.finish(result)
}

/// Exchange the supplied child Eval coupons for a tree Eval coupon.
pub async fn eval_tree(
    policy: &(impl Scheduler + ?Sized),
    input: &Value,
    coupons: &[Coupon],
    retain: Retain<'_>,
) -> Result<Coupon, Error> {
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
    let results = premises
        .iter()
        .map(Coupon::result)
        .collect::<Result<Vec<_>, _>>()?;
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
