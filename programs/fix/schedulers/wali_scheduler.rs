use crate::hint;
use crate::onepass::{Job, candidate};
use alloc::{collections::BTreeMap, vec, vec::Vec};
use fixscheduler::{
    collector,
    executor::graph::Node,
    kernel::Advice,
    remote::Worker,
    shell::{AsValue, DataType, Value, ValueType, as_tree, child},
    storage,
};
use fixwasm::{Blob, Error, Handle, Object, Tree};

pub fn run(combination: &Handle<Object<Tree>>) -> Result<Value, Error> {
    hint::run_with_placement(combination, None, assign, Some(on_advice))
}

fn on_advice(advice: &Advice) {
    if !advice.key_is("wali::retire").unwrap_or(false) {
        return;
    }
    if let Ok(tags) = fixscheduler::shell::fields(&advice.target) {
        for tag in tags {
            let _ = retire_checkpoint(&tag);
        }
    }
}

fn retire_checkpoint(tag: &Value) -> Result<(), Error> {
    let Some(producer) = storage::checkpoint_producer(tag)? else {
        return Ok(());
    };
    let state = child(tag, 1)?;
    for apply in collector::claims(2, &producer)? {
        if let Some(witness) = collector::continuation_recovery(&apply, &state)?
            && storage::retire_checkpoint(tag, &apply, &witness)?
        {
            break;
        }
    }
    Ok(())
}

fn tree_len(value: &Value) -> Option<u64> {
    as_tree(value).ok()?.len().ok()
}

fn process_group(input: &Value) -> Option<(u32, u64)> {
    let field = |index| child(input, index).ok();
    // process_attempt emits a job with its context or a checkpoint with its reply.
    let (context, index) = match tree_len(input)? {
        8 if tree_len(&field(1)?)? == 3 => {
            let context = field(7)?;
            ((tree_len(&context)? == 17).then_some(context)?, 14)
        }
        3 => {
            let tag = field(1)?;
            if !tag.is_tag().ok()?
                || tree_len(&tag)? != 3
                || tree_len(&child(&tag, 0).ok()?)? != 0
                || !AsValue::equals(&child(&tag, 2).ok()?, Blob::create(b"Continuation")).ok()?
            {
                return None;
            }
            let reply = field(2)?;
            ((tree_len(&reply)? == 14).then_some(reply)?, 13)
        }
        _ => return None,
    };
    let group = child(&context, index).ok()?;
    if group.value_type() != ValueType::Object
        || group.data_type().ok()? != DataType::Blob
        || group.len().ok()? != 4
    {
        return None;
    }
    let mut bytes = [0; 4];
    group.read_into(0, &mut bytes).ok()?;
    let pgid = u32::from_le_bytes(bytes);
    (pgid != 0).then_some((pgid, field(0)?.read_u64().ok()?))
}

fn attempt<'a>(jobs: &'a BTreeMap<Node, Job>, mut node: &'a Node) -> Option<(u32, u64)> {
    for _ in 0..4 {
        if node.is_apply() {
            return process_group(node.input());
        }
        let mut next = jobs
            .get(node)?
            .dependencies
            .iter()
            .filter(|child| child.is_force() || child.is_think() || child.is_apply());
        node = next.next()?;
        if next.next().is_some() {
            return None;
        }
    }
    None
}

fn assign(
    root: &Node,
    jobs: &BTreeMap<Node, Job>,
    workers: &[Worker],
    assignments: &mut BTreeMap<Node, (usize, u64)>,
) -> Result<(), Node> {
    hint::assign(root, jobs, workers, assignments)?;
    if workers.len() < 2 {
        return Ok(());
    }
    for (wave, job) in jobs {
        if !wave.is_eval() || tree_len(wave.input()).is_none() || job.dependencies.len() < 2 {
            continue;
        }
        let mut groups = BTreeMap::<u32, Vec<(&Node, u64)>>::new();
        let mut slots = vec![0usize; workers.len()];
        let mut bytes = vec![0u64; workers.len()];
        for child in &job.dependencies {
            let Some((pgid, limit)) = attempt(jobs, child) else {
                break;
            };
            let Some(&(worker, _)) = assignments.get(child) else {
                break;
            };
            slots[worker] += 1;
            bytes[worker] = bytes[worker].saturating_add(limit);
            groups.entry(pgid).or_default().push((child, limit));
        }
        // A group number is scoped to this batch of process attempts.
        if slots.iter().sum::<usize>() != job.dependencies.len() {
            continue;
        }
        for group in groups.values().filter(|group| group.len() > 1) {
            let total = group
                .iter()
                .fold(0u64, |sum, (_, limit)| sum.saturating_add(*limit));
            let mut group_slots = vec![0usize; workers.len()];
            let mut group_bytes = vec![0u64; workers.len()];
            for &(member, limit) in group {
                let worker = assignments[member].0;
                group_slots[worker] += 1;
                group_bytes[worker] = group_bytes[worker].saturating_add(limit);
            }
            let preferred = (0..workers.len())
                .filter(|&target| {
                    group_slots[target] > 0
                        && slots[target] - group_slots[target] + group.len()
                            <= workers[target].parallelism as usize
                        && workers[target].memory_bytes.is_some_and(|memory| {
                            bytes[target]
                                .saturating_sub(group_bytes[target])
                                .saturating_add(total)
                                <= memory
                        })
                        && group.iter().all(|&(member, _)| {
                            let current = assignments[member].0;
                            let job = &jobs[member];
                            current == target
                                || (candidate(job, target, workers)
                                    && !job.cached.contains(&current)
                                    && job.present.get(&current).unwrap_or(&0)
                                        <= job.present.get(&target).unwrap_or(&0))
                        })
                })
                .max_by_key(|&target| (group_slots[target], core::cmp::Reverse(target)));
            if let Some(target) = preferred {
                for &(member, limit) in group {
                    let (current, score) = assignments[member];
                    slots[current] -= 1;
                    slots[target] += 1;
                    bytes[current] = bytes[current].saturating_sub(limit);
                    bytes[target] = bytes[target].saturating_add(limit);
                    assignments.insert(member.clone(), (target, score));
                }
            }
        }
    }
    Ok(())
}
