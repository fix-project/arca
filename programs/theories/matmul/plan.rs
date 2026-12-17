use crate::{expression::Expression, matrix::Shape};
use alloc::{boxed::Box, vec, vec::Vec};
use fixwasm::Error;

#[derive(Clone, Copy)]
pub struct Rates {
    pub multiply_adds_per_second: u64,
    pub bytes_per_second: u64,
    pub latency_ns: u64,
}

impl Rates {
    fn duration(units: u128, rate: u64) -> u128 {
        units
            .saturating_mul(1_000_000_000)
            .div_ceil(u128::from(rate.max(1)))
    }

    fn compute(self, left: Shape, right: Shape) -> u128 {
        Self::duration(left.work(right), self.multiply_adds_per_second)
    }

    fn transfer(self, bytes: u64) -> u128 {
        u128::from(self.latency_ns) + Self::duration(u128::from(bytes), self.bytes_per_second)
    }
}

impl Default for Rates {
    fn default() -> Self {
        Self {
            multiply_adds_per_second: 100_000_000,
            bytes_per_second: 100 << 20,
            latency_ns: 1_000_000,
        }
    }
}

pub struct Worker {
    pub rates: Rates,
    pub eligible: bool,
    pub slots: u32,
}

pub struct Input {
    pub shape: Shape,
    pub present: Vec<bool>,
}

pub enum Plan {
    Leaf(usize),
    Product {
        worker: usize,
        left: Box<Plan>,
        right: Box<Plan>,
    },
}

impl Plan {
    pub fn expression(&self) -> Expression {
        match self {
            Self::Leaf(index) => Expression::Leaf(*index),
            Self::Product { left, right, .. } => {
                Expression::product(left.expression(), right.expression())
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Step {
    time: u128,
    split: usize,
    left_worker: usize,
    right_worker: usize,
}

fn movement(workers: &[Worker], from: usize, to: usize, bytes: u64) -> u128 {
    if from == to {
        return 0;
    }
    let send = if from == 0 {
        0
    } else {
        workers[from].rates.transfer(bytes)
    };
    let receive = if to == 0 {
        0
    } else {
        workers[to].rates.transfer(bytes)
    };
    send + receive
}

fn input_time(input: &Input, workers: &[Worker], destination: usize, bytes: u64) -> u128 {
    input
        .present
        .iter()
        .enumerate()
        .filter_map(|(source, &present)| {
            present.then(|| movement(workers, source, destination, bytes))
        })
        .min()
        .unwrap_or_else(|| {
            workers[0].rates.transfer(bytes) + movement(workers, 0, destination, bytes)
        })
}

fn shape(inputs: &[Input], first: usize, end: usize) -> Shape {
    Shape {
        rows: inputs[first].shape.rows,
        cols: inputs[end - 1].shape.cols,
    }
}

fn arrivals(
    cells: &[Vec<Option<Step>>],
    inputs: &[Input],
    workers: &[Worker],
    first: usize,
    end: usize,
    destination: usize,
    bytes: u64,
) -> Vec<(usize, u128)> {
    if end - first == 1 {
        return vec![(
            destination,
            input_time(&inputs[first], workers, destination, bytes),
        )];
    }
    cells[first * inputs.len() + end - 1]
        .iter()
        .enumerate()
        .filter_map(|(source, entry)| {
            entry.map(|step| {
                (
                    source,
                    step.time
                        .saturating_add(movement(workers, source, destination, bytes)),
                )
            })
        })
        .collect()
}

fn recover(
    cells: &[Vec<Option<Step>>],
    len: usize,
    first: usize,
    end: usize,
    worker: usize,
) -> Plan {
    if end - first == 1 {
        return Plan::Leaf(first);
    }
    let step = cells[first * len + end - 1][worker].unwrap();
    Plan::Product {
        worker,
        left: Box::new(recover(cells, len, first, step.split, step.left_worker)),
        right: Box::new(recover(cells, len, step.split, end, step.right_worker)),
    }
}

pub fn choose(inputs: &[Input], workers: &[Worker], limit: u64) -> Result<Option<Plan>, Error> {
    let len = inputs.len();
    if len < 2 {
        return Ok(None);
    }
    let mut cells =
        vec![vec![None::<Step>; workers.len()]; len.checked_mul(len).ok_or(Error::OutOfBounds)?];
    for width in 2..=len {
        for first in 0..=len - width {
            let end = first + width;
            let output = shape(inputs, first, end);
            let Ok(output_bytes) = output.bytes() else {
                continue;
            };
            for split in first + 1..end {
                let left = shape(inputs, first, split);
                let right = shape(inputs, split, end);
                let (Ok(left_bytes), Ok(right_bytes)) = (left.bytes(), right.bytes()) else {
                    continue;
                };
                if u128::from(left_bytes) + u128::from(right_bytes) + u128::from(output_bytes)
                    > u128::from(limit)
                {
                    continue;
                }
                for (destination, worker) in workers
                    .iter()
                    .enumerate()
                    .filter(|(_, worker)| worker.eligible)
                {
                    let computation = worker.rates.compute(left, right);
                    let left = arrivals(
                        &cells,
                        inputs,
                        workers,
                        first,
                        split,
                        destination,
                        left_bytes,
                    );
                    let right = arrivals(
                        &cells,
                        inputs,
                        workers,
                        split,
                        end,
                        destination,
                        right_bytes,
                    );
                    for (left_worker, left_time) in left {
                        for &(right_worker, right_time) in &right {
                            let ready = if split - first > 1
                                && end - split > 1
                                && left_worker == right_worker
                                && workers[left_worker].slots == 1
                            {
                                left_time.saturating_add(right_time)
                            } else {
                                left_time.max(right_time)
                            };
                            let time = ready.saturating_add(computation);
                            let best = &mut cells[first * len + end - 1][destination];
                            if best.is_none_or(|step| time < step.time) {
                                *best = Some(Step {
                                    time,
                                    split,
                                    left_worker,
                                    right_worker,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    let bytes = shape(inputs, 0, len).bytes()?;
    let best = cells[len - 1]
        .iter()
        .enumerate()
        .filter_map(|(worker, entry)| {
            entry.map(|step| {
                (
                    step.time
                        .saturating_add(movement(workers, worker, 0, bytes)),
                    worker,
                )
            })
        })
        .min();
    Ok(best.map(|(_, worker)| recover(&cells, len, 0, len, worker)))
}
