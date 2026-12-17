use crate::{
    expression::{self, Expression, capture},
    hint::{CanonicalizationHints, Hint},
    matrix::Shape,
    parallel::Parallel,
    plan::{self, Input, Plan, Rates},
};
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::cell::RefCell;
use fixscheduler::{
    collector::{Coupon, Exchange, eval_at, name_equivalence},
    executor::{self, Graph, Scheduler, task::try_join_all},
    io::Io,
    kernel::{self, Advice},
    remote::{Cluster, TaskTiming, Worker},
    shell::{Value, as_tree, fields},
    storage,
};
use fixwasm::{
    DataType, Error, Handle, Object, ThunkType, Tree, Value as AsValue, ValueType, tree,
};

struct Matmul<'a> {
    hint: &'a Hint<'a>,
    local: Parallel<'a>,
    rates: RefCell<BTreeMap<usize, Rates>>,
}

impl Scheduler for Matmul<'_> {
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        self.hint.eval(input).await
    }

    async fn eval_in(&self, input: &Value, theory: &Value) -> Result<Coupon, Error> {
        match self.schedule(input, theory).await? {
            Some(evaluation) => Ok(evaluation.coupon),
            None => self.hint.eval(input).await,
        }
    }

    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        self.hint.think(input).await
    }

    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        self.hint.force(input).await
    }

    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        self.hint.apply(input).await
    }

    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        self.hint.apply_coupon(input).await
    }

    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        self.hint.select(input).await
    }

    async fn load(&self, value: &Value) -> Result<Value, Error> {
        self.hint.load(value).await
    }

    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        self.hint.on_advice(advice)
    }

    fn complete(&self, result: &Value) -> Result<(), Error> {
        self.hint.complete(result)
    }

    fn take_error_detail(&self) -> Option<alloc::string::String> {
        self.hint.take_error_detail()
    }

    fn discovering(&self) -> bool {
        self.hint.discovering()
    }

    fn linear_continuations(&self) -> bool {
        self.hint.linear_continuations()
    }

    async fn finish_private_step(&self) -> Result<(), Error> {
        self.hint.finish_private_step().await
    }
}

fn strict_thunk(value: &Value, kind: ThunkType) -> Result<bool, Error> {
    Ok(value.value_type() == ValueType::Encode
        && value.is_strict()?
        && value.unsound_thunk_type()? == kind)
}

fn operands(input: &Value) -> Result<Option<[Value; 4]>, Error> {
    if !strict_thunk(input, ThunkType::Application)? {
        return Ok(None);
    }
    let Some(combination) = storage::identify(input)? else {
        return Ok(None);
    };
    let combination = as_tree(&combination)?;
    if combination.len()? != 4 || combination.is_tag()? {
        return Ok(None);
    }
    Ok(Some(combination.get_range(0)?.map(Value::from_inner)))
}

struct Matrix {
    term: Value,
    shape: Shape,
    backing: Value,
}

impl Matrix {
    fn parse(input: &Value) -> Result<Option<Self>, Error> {
        let (term, matrix) = if strict_thunk(input, ThunkType::Identification)? {
            let Some(matrix) = storage::identify(input)? else {
                return Ok(None);
            };
            (storage::thunk(input)?, matrix)
        } else if input.value_type() == ValueType::Object
            && input.data_type()? == DataType::Tree
            && input.is_value()?
        {
            (input.clone(), input.clone())
        } else {
            return Ok(None);
        };
        let matrix = as_tree(&matrix)?;
        let shape = Shape::read(&matrix)?;
        let [data] = matrix.get_range(2)?.map(Value::from_inner);
        let backing = if strict_thunk(&data, ThunkType::Identification)? {
            storage::reference(&storage::thunk(&data)?)?
        } else if data.value_type() == ValueType::Object {
            data
        } else {
            return Ok(None);
        };
        if !matches!(backing.value_type(), ValueType::Object | ValueType::Ref)
            || backing.data_type()? != DataType::Blob
            || backing.len()? != shape.bytes()?
        {
            return Ok(None);
        }
        Ok(Some(Self {
            term,
            shape,
            backing,
        }))
    }

    fn placement(&self, workers: &[Worker]) -> Result<Input, Error> {
        let local = storage::identify(&self.backing)?.is_some();
        let mut present = Vec::with_capacity(workers.len());
        present.push(local);
        if workers.len() > 1 {
            let mut name = storage::canonical_value(&self.backing)?.raw_handle_bytes()?;
            name[31] &= 0xe0;
            present.extend(
                workers
                    .iter()
                    .skip(1)
                    .map(|worker| worker.has_backing(&name)),
            );
        }
        Ok(Input {
            shape: self.shape,
            present,
        })
    }
}

fn parse(
    input: &Value,
    limit: &Value,
    matmul: &Value,
    matrices: &mut Vec<Matrix>,
) -> Result<Option<Expression>, Error> {
    if let Some([budget, callable, left, right]) = operands(input)?
        && budget.same_handle_bytes(limit)
        && callable.same_handle_bytes(matmul)
    {
        let Some(left) = parse(&left, limit, matmul, matrices)? else {
            return Ok(None);
        };
        let Some(right) = parse(&right, limit, matmul, matrices)? else {
            return Ok(None);
        };
        return Ok(Some(Expression::product(left, right)));
    }
    let Some(matrix) = Matrix::parse(input)? else {
        return Ok(None);
    };
    let index = matrices.len();
    matrices.push(matrix);
    Ok(Some(Expression::Leaf(index)))
}

fn reflexivity(value: &Value) -> Coupon {
    Coupon::exchange(Exchange::Reflexivity, value, value, &[])
}

struct Evaluation {
    coupon: Coupon,
    modulo: bool,
}

struct Rewrite {
    value: Value,
    equality: Coupon,
    modulo: bool,
}

fn exchange(
    theory: &Value,
    modulo: bool,
    rule: Exchange,
    lhs: &Value,
    rhs: &Value,
    premises: &[Coupon],
) -> Coupon {
    if modulo {
        Coupon::exchange_in(theory, rule, lhs, rhs, premises)
    } else {
        Coupon::exchange(rule, lhs, rhs, premises)
    }
}

impl Rewrite {
    fn lift(self, input: &Value, value: Value, theory: &Value) -> Self {
        let equality = exchange(
            theory,
            self.modulo,
            Exchange::Congruence,
            input,
            &value,
            &[self.equality],
        );
        Self {
            value,
            equality,
            modulo: self.modulo,
        }
    }

    fn evaluate(self, evaluation: Evaluation, theory: &Value) -> Result<Evaluation, Error> {
        let original = self.equality.input()?;
        let reverse = exchange(
            theory,
            self.modulo,
            Exchange::Symmetry,
            &self.value,
            &original,
            &[self.equality],
        );
        let modulo = self.modulo || evaluation.modulo;
        let result = evaluation.coupon.result()?;
        let coupon = exchange(
            theory,
            modulo,
            Exchange::EvalEq,
            &original,
            &result,
            &[evaluation.coupon, reverse],
        );
        Ok(Evaluation { coupon, modulo })
    }
}

struct Prepared {
    value: Value,
    equality: Option<Coupon>,
    shape: Shape,
    work: u128,
}

impl Prepared {
    fn original(&self) -> Result<Value, Error> {
        self.equality
            .as_ref()
            .map_or_else(|| Ok(self.value.clone()), Coupon::input)
    }

    fn premise(self) -> Coupon {
        self.equality.unwrap_or_else(|| reflexivity(&self.value))
    }

    fn evaluated(evaluation: Coupon, shape: Shape) -> Result<Self, Error> {
        let value = evaluation.result()?;
        let equality = Coupon::exchange(
            Exchange::EvalResultEq,
            &evaluation.input()?,
            &value,
            &[evaluation],
        );
        Ok(Self {
            value,
            equality: Some(equality),
            shape,
            work: 0,
        })
    }
}

struct Execution<'a, 'graph> {
    scheduler: &'a Matmul<'graph>,
    cluster: &'a Cluster,
    inputs: &'a [Input],
    matrices: &'a [Matrix],
    limit: &'a Value,
    matmul: &'a Value,
}

impl Execution<'_, '_> {
    async fn prepare(&self, plan: &Plan, destination: usize) -> Result<Prepared, Error> {
        match plan {
            Plan::Leaf(index) => {
                let matrix = &self.matrices[*index];
                let input = expression::term(&matrix.term)?;
                if destination != 0 && !self.inputs[*index].present[destination] {
                    return Prepared::evaluated(
                        eval_at(self.scheduler.hint.eval(&input).await?, &input)?,
                        matrix.shape,
                    );
                }
                Ok(Prepared {
                    value: input,
                    equality: None,
                    shape: matrix.shape,
                    work: 0,
                })
            }
            Plan::Product { worker, .. } if *worker != destination => {
                let (evaluation, shape) = Box::pin(self.evaluate(plan)).await?;
                Prepared::evaluated(evaluation, shape)
            }
            Plan::Product { left, right, .. } => {
                let mut children = try_join_all(
                    [left.as_ref(), right.as_ref()]
                        .map(|child| Box::pin(self.prepare(child, destination))),
                )
                .await?;
                let right = children.pop().ok_or(Error::WrongType)?;
                let left = children.pop().ok_or(Error::WrongType)?;
                self.product(left, right)
            }
        }
    }

    fn product(&self, left: Prepared, right: Prepared) -> Result<Prepared, Error> {
        let shape = left.shape.product(right.shape)?;
        let work = left
            .work
            .saturating_add(right.work)
            .saturating_add(left.shape.work(right.shape));
        if left.equality.is_none() && right.equality.is_none() {
            return Ok(Prepared {
                value: expression::application(self.limit, self.matmul, &left.value, &right.value)?,
                equality: None,
                shape,
                work,
            });
        }
        let original = capture(tree![
            self.limit,
            self.matmul,
            left.original()?,
            right.original()?
        ])?;
        let ready = capture(tree![self.limit, self.matmul, left.value, right.value])?;
        let proof = Coupon::exchange(
            Exchange::Congruence,
            &original,
            &ready,
            &[
                reflexivity(self.limit),
                reflexivity(self.matmul),
                left.premise(),
                right.premise(),
            ],
        );
        let original = capture(original.application())?;
        let ready = capture(ready.application())?;
        let proof = Coupon::exchange(Exchange::Congruence, &original, &ready, &[proof]);
        let original = capture(original.strict())?;
        let value = capture(ready.strict())?;
        let equality = Coupon::exchange(Exchange::Congruence, &original, &value, &[proof]);
        Ok(Prepared {
            value,
            equality: Some(equality),
            shape,
            work,
        })
    }

    async fn evaluate(&self, plan: &Plan) -> Result<(Coupon, Shape), Error> {
        let Plan::Product { worker, .. } = plan else {
            return Err(Error::WrongType);
        };
        let ready = Box::pin(self.prepare(plan, *worker)).await?;
        let input = &ready.value;
        let evaluation = if *worker == 0 {
            let started = clock();
            let result = self.scheduler.local.eval(input).await?;
            self.scheduler
                .record(*worker, ready.work, clock().saturating_sub(started), None);
            result
        } else if let Ok(Some((result, timing))) =
            self.cluster.execute_timed(*worker, 1, input).await
        {
            if let Some(timing) = timing {
                self.scheduler
                    .record(*worker, ready.work, timing.evaluation_ns, Some(timing));
            }
            result.into()
        } else {
            self.scheduler.hint.eval(input).await?
        };
        let evaluation = eval_at(evaluation, input)?;
        let Some(equality) = ready.equality else {
            return Ok((evaluation, ready.shape));
        };
        let original = equality.input()?;
        let reverse = Coupon::exchange(Exchange::Symmetry, input, &original, &[equality]);
        Ok((
            Coupon::exchange(
                Exchange::EvalEq,
                &original,
                &evaluation.result()?,
                &[evaluation, reverse],
            ),
            ready.shape,
        ))
    }
}

fn clock() -> u64 {
    unsafe { fixwasm::ffi::clock() }
}

fn sample(rate: &mut u64, quantity: u128, elapsed: u64) {
    if elapsed > 0 && quantity > 0 {
        let estimate = quantity.saturating_mul(1_000_000_000) / u128::from(elapsed);
        let smoothed = (u128::from(*rate) * 3 + estimate.min(u128::from(u64::MAX))) / 4;
        *rate = smoothed.max(1) as u64;
    }
}

impl Matmul<'_> {
    fn record(&self, worker: usize, work: u128, elapsed: u64, timing: Option<TaskTiming>) {
        let mut rates = self.rates.borrow_mut();
        let rates = rates.entry(worker).or_default();
        sample(&mut rates.multiply_adds_per_second, work, elapsed);
        if let Some(timing) = timing {
            let bytes = timing.upload_bytes.saturating_add(timing.download_bytes);
            let elapsed = timing.upload_ns.saturating_add(timing.download_ns);
            if bytes >= 4096 {
                sample(&mut rates.bytes_per_second, u128::from(bytes), elapsed);
            } else if elapsed > 0 {
                rates.latency_ns = rates.latency_ns.saturating_mul(3).saturating_add(elapsed) / 4;
            }
        }
    }

    async fn schedule(&self, input: &Value, theory: &Value) -> Result<Option<Evaluation>, Error> {
        let mut input = input.clone();
        let mut steps = Vec::new();
        loop {
            if let Some(mut evaluation) = self.search(&input, theory).await? {
                for rewrite in steps.into_iter().rev() {
                    evaluation = Rewrite::evaluate(rewrite, evaluation, theory)?;
                }
                return Ok(Some(evaluation));
            }
            if input.value_type() != ValueType::Encode
                || !input.is_strict()?
                || input.unsound_thunk_type()? == ThunkType::Identification
            {
                break;
            }
            let thunk = storage::thunk(&input)?;
            let thought = self.hint.think(&thunk).await?;
            let result = thought.result()?;
            let (next, rule) = match result.value_type() {
                ValueType::Thunk => (result, Exchange::ThunkEq),
                ValueType::Encode => {
                    let rule = if result.is_strict()? {
                        Exchange::ThunkStrictEq
                    } else {
                        Exchange::ThunkShallowEq
                    };
                    (storage::thunk(&result)?, rule)
                }
                _ => break,
            };
            let proved = thought.input()?;
            let mut equality = Coupon::exchange(rule, &proved, &next, &[thought]);
            if !proved.same_handle_bytes(&thunk) {
                let Some(bridge) = name_equivalence(&thunk, &proved)? else {
                    return Ok(None);
                };
                equality =
                    Coupon::exchange(Exchange::Transitivity, &thunk, &next, &[bridge, equality]);
            }
            let value = capture(next.strict())?;
            let equality = Coupon::exchange(Exchange::Congruence, &input, &value, &[equality]);
            steps.push(Rewrite {
                value: value.clone(),
                equality,
                modulo: false,
            });
            input = value;
        }
        Ok(None)
    }

    async fn search(&self, input: &Value, theory: &Value) -> Result<Option<Evaluation>, Error> {
        if let Some(evaluation) = self.product(input, theory).await? {
            return Ok(Some(evaluation));
        }
        let rewrite = match input.value_type() {
            ValueType::Object
                if input.data_type()? == DataType::Tree
                    && !input.is_tag()?
                    && !input.is_value()? =>
            {
                self.rewrite_tree(input, theory).await?
            }
            ValueType::Encode if input.is_strict()? => {
                let thunk = storage::thunk(input)?;
                let kind = thunk.unsound_thunk_type()?;
                if kind == ThunkType::Identification {
                    return Ok(None);
                }
                let Some(value) = storage::identify(&thunk)? else {
                    return Ok(None);
                };
                let Some(rewrite) = self.rewrite_tree(&value, theory).await? else {
                    return Ok(None);
                };
                let rebuilt = match kind {
                    ThunkType::Application => capture(rewrite.value.application())?,
                    ThunkType::Selection => capture(rewrite.value.selection())?,
                    ThunkType::Identification => unreachable!(),
                };
                let ready = capture(rebuilt.strict())?;
                Some(
                    rewrite
                        .lift(&thunk, rebuilt, theory)
                        .lift(input, ready, theory),
                )
            }
            _ => None,
        };
        let Some(rewrite) = rewrite else {
            return Ok(None);
        };
        let evaluation = eval_at(self.hint.eval(&rewrite.value).await?, &rewrite.value)?;
        Ok(Some(rewrite.evaluate(
            Evaluation {
                coupon: evaluation,
                modulo: false,
            },
            theory,
        )?))
    }

    async fn rewrite_tree(&self, input: &Value, theory: &Value) -> Result<Option<Rewrite>, Error> {
        if input.is_tag()? || input.is_value()? {
            return Ok(None);
        }
        let children = fields(input)?;
        let evaluations = try_join_all(
            children
                .iter()
                .map(|child| Box::pin(self.schedule(child, theory))),
        )
        .await?;
        if evaluations.iter().all(Option::is_none) {
            return Ok(None);
        }
        let modulo = evaluations
            .iter()
            .flatten()
            .any(|evaluation| evaluation.modulo);
        let mut ready = Vec::with_capacity(children.len());
        let mut premises = Vec::with_capacity(children.len());
        for (child, evaluation) in children.into_iter().zip(evaluations) {
            if let Some(evaluation) = evaluation {
                let value = evaluation.coupon.result()?;
                premises.push(exchange(
                    theory,
                    evaluation.modulo,
                    Exchange::EvalResultEq,
                    &child,
                    &value,
                    &[evaluation.coupon],
                ));
                ready.push(value);
            } else {
                premises.push(reflexivity(&child));
                ready.push(child);
            }
        }
        let value = capture(Tree::from_iter(&ready))?;
        let equality = exchange(
            theory,
            modulo,
            Exchange::Congruence,
            input,
            &value,
            &premises,
        );
        Ok(Some(Rewrite {
            value,
            equality,
            modulo,
        }))
    }

    async fn product(&self, input: &Value, theory: &Value) -> Result<Option<Evaluation>, Error> {
        let Some([limit, matmul, _, _]) = operands(input)? else {
            return Ok(None);
        };
        if !expression::is_matmul(&matmul)? {
            return Ok(None);
        }
        let mut matrices = Vec::new();
        let original = match parse(input, &limit, &matmul, &mut matrices) {
            Ok(Some(original)) => original,
            Ok(None) | Err(Error::WrongType | Error::OutOfBounds) => return Ok(None),
            Err(error) => return Err(error),
        };
        if matrices
            .windows(2)
            .any(|pair| pair[0].shape.cols != pair[1].shape.rows)
        {
            return Ok(None);
        }
        let budget = limit.read_u64()?;
        let (cluster, workers) = self.hint.workers().await?;
        let inputs = matrices
            .iter()
            .map(|matrix| matrix.placement(&workers))
            .collect::<Result<Vec<_>, _>>()?;
        let workers = workers
            .iter()
            .enumerate()
            .map(|(index, worker)| plan::Worker {
                rates: self.rates.borrow().get(&index).copied().unwrap_or_default(),
                eligible: worker.parallelism > 0
                    && worker
                        .memory_capacity_bytes
                        .is_none_or(|bytes| bytes >= budget)
                    && worker.memory_bytes.is_none_or(|bytes| bytes >= budget),
                slots: worker.parallelism,
            })
            .collect::<Vec<_>>();
        let Some(plan) = plan::choose(&inputs, &workers, budget)? else {
            return Ok(None);
        };
        let planned = plan.expression().syntax()?;
        let original = original.syntax()?;
        let equality = if planned.same_handle_bytes(&original) {
            None
        } else {
            let terms = capture(Tree::from_iter(matrices.iter().map(|matrix| &matrix.term)))?;
            let request = capture(tree![limit, theory, matmul, planned, original, terms])?;
            let result = kernel::run(request, &mut |_| Ok(())).await?;
            if !result.is_tag()? {
                return Ok(None);
            }
            Some(Coupon::from(result))
        };
        let execution = Execution {
            scheduler: self,
            cluster: &cluster,
            inputs: &inputs,
            matrices: &matrices,
            limit: &limit,
            matmul: &matmul,
        };
        let (evaluation, _) = execution.evaluate(&plan).await?;
        let Some(mut equality) = equality else {
            return Ok(Some(Evaluation {
                coupon: eval_at(evaluation, input)?,
                modulo: false,
            }));
        };
        let proved = equality.result()?;
        if !proved.same_handle_bytes(input) {
            let Some(bridge) = name_equivalence(&proved, input)? else {
                return Ok(None);
            };
            equality = Coupon::exchange_in(
                theory,
                Exchange::Transitivity,
                &equality.input()?,
                input,
                &[equality, bridge],
            );
        }
        let evaluated = eval_at(evaluation, &equality.input()?)?;
        let coupon = Coupon::exchange_in(
            theory,
            Exchange::EvalEq,
            input,
            &evaluated.result()?,
            &[evaluated, equality],
        );
        Ok(Some(Evaluation {
            coupon,
            modulo: true,
        }))
    }
}

pub fn run(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    let graph = Graph::default();
    let hints = CanonicalizationHints::default();
    let hint = Hint::new(&graph, &hints)?;
    let scheduler = Matmul {
        hint: &hint,
        local: Parallel::new(&graph)?,
        rates: RefCell::default(),
    };
    let io = Io;
    let result = executor::run(combination, &scheduler, &graph, &io)?;
    hint.finish(&result, &io)?;
    Ok(result)
}
