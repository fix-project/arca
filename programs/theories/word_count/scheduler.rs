use crate::{
    addition,
    hint::{CanonicalizationHints, Hint},
};
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::cell::RefCell;
use fixscheduler::{
    collector::{Coupon, Exchange, eval_at, name_equivalence},
    executor::{self, Graph, Scheduler, task::try_join_all},
    io::Io,
    kernel::{self, Advice},
    remote::Cluster,
    shell::{Value, as_tree, capture, fields},
    storage,
};
use fixwasm::{DataType, Error, Handle, Object, ThunkType, Tree, Value as _, ValueType, tree};

struct WordCount<'a, 'graph>(&'a Hint<'graph>);

impl Scheduler for WordCount<'_, '_> {
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        self.0.eval(input).await
    }

    async fn eval_in(&self, input: &Value, theory: &Value) -> Result<Coupon, Error> {
        if let Some(coupon) = schedule(self.0, input, theory).await? {
            return Ok(coupon);
        }
        self.0.eval(input).await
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

fn application(value: &Value, arity: usize) -> Result<Option<Value>, Error> {
    if value.value_type() != ValueType::Encode
        || !value.is_strict()?
        || value.unsound_thunk_type()? != ThunkType::Application
    {
        return Ok(None);
    }
    let Some(combination) = storage::identify(value)? else {
        return Ok(None);
    };
    if combination.is_tag()? || as_tree(&combination)?.len()? != arity as u64 {
        return Ok(None);
    }
    Ok(Some(combination))
}

enum Plan {
    Map(usize),
    Sum(Value, Box<Plan>, Box<Plan>),
}

impl Plan {
    fn parse(value: &Value, addition: &Addition, maps: &mut Vec<Value>) -> Result<Self, Error> {
        if let Some(combination) = application(value, 4)? {
            let [limit, add, left, right] =
                as_tree(&combination)?.get_range(0)?.map(Value::from_inner);
            if limit.same_handle_bytes(&addition.limit) && add.same_handle_bytes(&addition.add) {
                return Ok(Self::Sum(
                    combination,
                    Box::new(Self::parse(&left, addition, maps)?),
                    Box::new(Self::parse(&right, addition, maps)?),
                ));
            }
        }
        let index = maps.len();
        maps.push(value.clone());
        Ok(Self::Map(index))
    }

    fn syntax(&self) -> Result<Value, Error> {
        match self {
            Self::Map(index) => capture(*index as u64),
            Self::Sum(_, left, right) => capture(tree![left.syntax()?, right.syntax()?]),
        }
    }

    fn substitute(&self, addition: &Addition, maps: &[Coupon]) -> Result<(Value, Coupon), Error> {
        match self {
            Self::Map(index) => {
                let map = &maps[*index];
                Ok((map.result()?, result_eq(map)?))
            }
            Self::Sum(combination, left, right) => {
                let (left_syntax, left_eq) = left.substitute(addition, maps)?;
                let (right_syntax, right_eq) = right.substitute(addition, maps)?;
                Ok((
                    capture(tree![left_syntax, right_syntax])?,
                    addition.congruence(combination, left_eq, right_eq)?,
                ))
            }
        }
    }
}

struct Addition {
    limit: Value,
    add: Value,
    fixed_fields: [Coupon; 2],
}

impl Addition {
    fn combination(&self, left: &Value, right: &Value) -> Result<Value, Error> {
        capture(tree![self.limit, self.add, left, right])
    }

    fn congruence(&self, lhs: &Value, left: Coupon, right: Coupon) -> Result<Coupon, Error> {
        let rhs = self.combination(&left.result()?, &right.result()?)?;
        let [limit, add] = &self.fixed_fields;
        let combination = Coupon::exchange(
            Exchange::Congruence,
            lhs,
            &rhs,
            &[limit.clone(), add.clone(), left, right],
        );
        let lhs = capture(lhs.application())?;
        let rhs = capture(rhs.application())?;
        let thunk = Coupon::exchange(Exchange::Congruence, &lhs, &rhs, &[combination]);
        let lhs = capture(lhs.strict())?;
        let rhs = capture(rhs.strict())?;
        Ok(Coupon::exchange(Exchange::Congruence, &lhs, &rhs, &[thunk]))
    }

    async fn merge(
        &self,
        hint: &Hint<'_>,
        left: Partial,
        right: Partial,
    ) -> Result<Partial, Error> {
        let left_eq = result_eq(&left.evaluation)?;
        let right_eq = result_eq(&right.evaluation)?;
        let combination = self.combination(&left_eq.input()?, &right_eq.input()?)?;
        let lift = self.congruence(&combination, left_eq, right_eq)?;
        let ready = lift.result()?;
        let evaluated = eval_at(hint.eval(&ready).await?, &ready)?;
        let evaluation = Coupon::exchange(
            Exchange::EvalEq,
            &lift.input()?,
            &evaluated.result()?,
            &[evaluated, symmetry(lift)?],
        );
        Ok(Partial {
            syntax: capture(tree![left.syntax, right.syntax])?,
            evaluation,
        })
    }

    async fn accumulate(
        &self,
        hint: &Hint<'_>,
        available: &RefCell<Option<Partial>>,
        mut partial: Partial,
    ) -> Result<(), Error> {
        loop {
            let other = available.borrow_mut().take();
            let Some(other) = other else {
                available.replace(Some(partial));
                return Ok(());
            };
            partial = self.merge(hint, other, partial).await?;
        }
    }
}

struct Partial {
    syntax: Value,
    evaluation: Coupon,
}

fn result_eq(evaluation: &Coupon) -> Result<Coupon, Error> {
    Ok(Coupon::exchange(
        Exchange::EvalResultEq,
        &evaluation.input()?,
        &evaluation.result()?,
        core::slice::from_ref(evaluation),
    ))
}

fn symmetry(equality: Coupon) -> Result<Coupon, Error> {
    Ok(Coupon::exchange(
        Exchange::Symmetry,
        &equality.result()?,
        &equality.input()?,
        &[equality],
    ))
}

fn transitivity(theory: &Value, first: Coupon, second: Coupon) -> Result<Coupon, Error> {
    Ok(Coupon::exchange_in(
        theory,
        Exchange::Transitivity,
        &first.input()?,
        &second.result()?,
        &[first, second],
    ))
}

fn group_syntax(indices: &[u64]) -> Result<Value, Error> {
    match indices {
        [] => Err(Error::WrongType),
        [index] => capture(*index),
        _ => {
            let (left, right) = indices.split_at(indices.len() / 2);
            capture(tree![group_syntax(left)?, group_syntax(right)?])
        }
    }
}

async fn grouped(
    hint: &Hint<'_>,
    theory: &Value,
    addition: &Addition,
    requested: &Plan,
    maps: &[Value],
    cluster: &Cluster,
    placements: Vec<usize>,
) -> Result<Option<(Coupon, Coupon)>, Error> {
    let thunks = maps
        .iter()
        .map(storage::thunk)
        .collect::<Result<Vec<_>, _>>()?;
    let terms = capture(Tree::from_iter(&thunks))?;
    let term_tree = as_tree(&terms)?;
    let mut groups = BTreeMap::<usize, Vec<u64>>::new();
    for (index, worker) in placements.into_iter().enumerate() {
        groups.entry(worker).or_default().push(index as u64);
    }
    let available = RefCell::new(None);
    try_join_all(groups.into_iter().map(|(worker, indices)| {
        let available = &available;
        let term_tree = &term_tree;
        async move {
            let syntax = group_syntax(&indices)?;
            let expression =
                addition::expression(&addition.limit, &addition.add, &syntax, Some(term_tree))?;
            let evaluation = if worker != 0
                && let Ok(Some(coupon)) = cluster.execute(worker, 1, &expression, None).await
            {
                eval_at(coupon.into(), &expression)?
            } else {
                eval_at(hint.eval(&expression).await?, &expression)?
            };
            addition
                .accumulate(hint, available, Partial { syntax, evaluation })
                .await
        }
    }))
    .await?;
    let actual = available.into_inner().ok_or(Error::WrongType)?;
    let request = capture(tree![
        addition.limit,
        theory,
        addition.add,
        actual.syntax,
        requested.syntax()?,
        terms
    ])?;
    let equivalent = kernel::run(request, &mut |_| Ok(())).await?;
    if !equivalent.is_tag()? {
        return Ok(None);
    }
    Ok(Some((actual.evaluation, equivalent.into())))
}

async fn finish_first(
    hint: &Hint<'_>,
    theory: &Value,
    addition: &Addition,
    requested: &Plan,
    maps: &[Value],
) -> Result<Option<(Coupon, Coupon)>, Error> {
    let available = RefCell::new(None);
    let mapper_coupons = try_join_all(maps.iter().map(|map| async {
        let coupon = eval_at(hint.eval(map).await?, map)?;
        let count = coupon.result()?;
        let partial = Partial {
            syntax: count.clone(),
            evaluation: Coupon::identity(&count),
        };
        addition.accumulate(hint, &available, partial).await?;
        Ok::<_, Error>(coupon)
    }))
    .await?;
    let actual = available.into_inner().ok_or(Error::WrongType)?;
    let (requested_syntax, substituted) = requested.substitute(addition, &mapper_coupons)?;
    let request = capture(tree![
        addition.limit,
        theory,
        addition.add,
        actual.syntax,
        requested_syntax
    ])?;
    let reordered = kernel::run(request, &mut |_| Ok(())).await?;
    if !reordered.is_tag()? {
        return Ok(None);
    }
    let equivalent = transitivity(theory, reordered.into(), symmetry(substituted)?)?;
    Ok(Some((actual.evaluation, equivalent)))
}

async fn schedule(hint: &Hint<'_>, input: &Value, theory: &Value) -> Result<Option<Coupon>, Error> {
    let Some(combination) = application(input, 4)? else {
        return Ok(None);
    };
    let [limit, closure, _, _] = as_tree(&combination)?.get_range(0)?.map(Value::from_inner);
    if closure.value_type() != ValueType::Object
        || closure.data_type()? != DataType::Tree
        || closure.is_tag()?
        || closure.len()? != 5
    {
        return Ok(None);
    }
    let [_, planner, _, add, _] = fields(&closure)?.try_into().map_err(|_| Error::WrongType)?;
    if !addition::is_runnable(&planner, include_bytes!(env!("WORD_COUNT_ELF")))?
        || !addition::is_addblob(&add)?
    {
        return Ok(None);
    }
    let fixed_fields =
        [&limit, &add].map(|value| Coupon::exchange(Exchange::Reflexivity, value, value, &[]));
    let addition = Addition {
        limit,
        add,
        fixed_fields,
    };
    let thunk = storage::thunk(input)?;
    let thought = hint.think(&thunk).await?;
    let plan = thought.result()?;
    let mut maps = Vec::new();
    let requested = Plan::parse(&plan, &addition, &mut maps)?;
    if matches!(requested, Plan::Map(_)) {
        return Ok(None);
    }

    let result = if let Some((cluster, placements)) = hint.placements(&maps).await?
        && addition::is_runnable(theory, include_bytes!(env!("ADD_THEORY_ELF")))?
    {
        grouped(
            hint, theory, &addition, &requested, &maps, &cluster, placements,
        )
        .await?
    } else {
        finish_first(hint, theory, &addition, &requested, &maps).await?
    };
    let Some((evaluation, reordered)) = result else {
        return Ok(None);
    };
    let thought_input = thought.input()?;
    let planned_thunk = storage::thunk(&plan)?;
    let thunk_eq = Coupon::exchange(
        Exchange::ThunkStrictEq,
        &thought_input,
        &planned_thunk,
        &[thought],
    );
    let thunk_eq = if thunk.same_handle_bytes(&thought_input) {
        thunk_eq
    } else {
        let renamed = name_equivalence(&thunk, &thought_input)?.ok_or(Error::WrongType)?;
        Coupon::exchange(
            Exchange::Transitivity,
            &thunk,
            &planned_thunk,
            &[renamed, thunk_eq],
        )
    };
    let planned = Coupon::exchange(Exchange::Congruence, input, &plan, &[thunk_eq]);
    let equivalent = transitivity(theory, reordered, symmetry(planned)?)?;
    Ok(Some(Coupon::exchange_in(
        theory,
        Exchange::EvalEq,
        input,
        &evaluation.result()?,
        &[evaluation, equivalent],
    )))
}

pub fn run(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    let graph = Graph::default();
    let hints = CanonicalizationHints::default();
    let hint = Hint::new(&graph, &hints)?;
    let io = Io;
    let result = executor::run(combination, &WordCount(&hint), &graph, &io)?;
    hint.finish(&result, &io)?;
    Ok(result)
}
