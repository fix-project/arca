#![no_std]
#![no_main]

use benchmark_cases::Operation;
use benchmark_guest::{batches, fixture, timed};
use core::time::Duration;
use fix_benchmark::{fix_program, number};
use fixruntime::arca::{FixOnArca, trust::Trust};
use fixruntime::storage::{Storage, memory::MemoryStorage};
use fixruntime::user_scheduler_driver::{self, PersistenceOnly};
use fixruntime::{Blob, Handle, Tree, coupon::Exchange};
use kernel::prelude::*;

const SUM_INPUTS: u64 = 1 << 12;

struct Benchmark {
    operation: Operation,
    workers: usize,
}

impl benchmark_guest::Benchmark for Benchmark {
    fn run(&mut self, iterations: u64) -> Duration {
        batches(iterations, 1, |_| {
            let memory = Arc::new(MemoryStorage::default());
            let compiler = memory
                .add_blob(fixruntime::stdlib::PRIMITIVES[0].1)
                .object()
                .into_ref();
            let authority: Handle = memory.canonicalize(compiler.into()).unwrap().into();
            let trust = Trust::parse(&format!("{authority}\n")).unwrap();
            let runtime = Arc::new(FixOnArca::new(memory.clone()).with_trust(trust));
            if matches!(self.operation, Operation::CollectPair) {
                let children = [number(1), number(2)];
                let witnesses = children.map(|value| {
                    let coupon = memory.evaluation_certificate(value).unwrap();
                    let claim = memory.certificate_claim(coupon).unwrap();
                    memory.add_tree(&[coupon.into(), claim.into()]).into()
                });
                let input = memory.add_tree(&children);
                let request = memory.add_tree(&[
                    number(Exchange::Eval as u64),
                    input.into(),
                    input.into(),
                    memory.add_tree(&witnesses).into(),
                ]);
                runtime.collect(request).unwrap();
                let (elapsed, result) = timed(|| runtime.collect(request).unwrap());
                check_result(&memory, result.into(), input.into());
                return elapsed;
            }

            let scheduler = fix_program(&memory, compiler.into(), fixture("SCHEDULER"));
            let (input, expected) = match self.operation {
                Operation::SumOne | Operation::SumEight => {
                    let add = fix_program(&memory, compiler.into(), fixture("ADD"));
                    let mut layer: Vec<_> = (1..=SUM_INPUTS).map(number).collect();
                    while layer.len() > 1 {
                        layer = layer
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| {
                                memory
                                    .add_tree(&[number(512u64 << 20), add.into(), pair[0], pair[1]])
                                    .into_ref()
                                    .application()
                                    .strict()
                                    .into()
                            })
                            .collect();
                    }
                    (layer[0], number((1..=SUM_INPUTS).sum()))
                }
                _ => {
                    let count = if matches!(self.operation, Operation::EvalEight) {
                        8
                    } else {
                        64
                    };
                    let identity = fix_program(
                        &memory,
                        compiler.into(),
                        fixruntime::stdlib::PRIMITIVES[0].1,
                    );
                    let mut values = Vec::new();
                    let mut expected = Vec::new();
                    for value in 1..=count {
                        let combination = memory.add_tree(&[
                            number(512u64 << 20),
                            identity.into(),
                            number(value),
                        ]);
                        values.push(combination.into_ref().application().strict().into());
                        expected.push(combination.into());
                    }
                    (
                        memory.add_tree(&values).into(),
                        memory.add_tree(&expected).into(),
                    )
                }
            };
            let combination = memory.add_tree(&[
                number(512u64 << 20),
                scheduler.into(),
                Blob::literal(b"eval").unwrap().into(),
                input,
            ]);
            let (elapsed, report) = timed(|| {
                user_scheduler_driver::start(
                    runtime,
                    combination,
                    self.workers,
                    PersistenceOnly(|value| Ok(value)),
                )
                .unwrap()
            });
            if matches!(self.operation, Operation::SumOne | Operation::SumEight) {
                assert_eq!(report.executed.iter().sum::<usize>() as u64, SUM_INPUTS - 1);
            }
            check_result(&memory, report.result.unwrap(), expected);
            elapsed
        })
    }
}

fn check_result(memory: &MemoryStorage, result: Handle, expected: Handle) {
    let coupon = Tree::try_from(result).unwrap();
    let claim = memory.certificate_claim(coupon).unwrap();
    let actual = memory.get_tree(claim).unwrap()[2];
    assert!(memory.equals(actual, expected).unwrap());
}

#[kmain]
fn main() {
    benchmark_guest::run(|index, _| {
        let operation = Operation::ALL[index];
        let workers = operation.cores();
        assert_eq!(kernel::ncores(), workers);
        Benchmark { operation, workers }
    });
}
