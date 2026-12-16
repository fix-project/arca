use super::{evaluation::Evaluation, test_program, test_runtime, test_runtime_with_storage};
use fixruntime::{Blob, Handle, Runtime, Thunk, Tree, arca::FixOnArca, stdlib};
use kernel::prelude::Vec;

impl Evaluation {
    pub(super) fn with_workers(runtime: FixOnArca, workers: usize) -> Self {
        Self::with_scheduler(runtime, workers, "FIX_SCHEDULER")
    }

    pub(super) fn runtime(&self) -> &FixOnArca {
        &self.runtime
    }

    pub(super) fn think(&self, input: Thunk) -> Handle {
        self.run("think", input.into())
    }
}

#[kernel::test]
fn scheduler_tcp_listener_round_trip() {
    use fixruntime::user_scheduler_driver::{PersistenceOnly, start};
    use kernel::prelude::Arc;

    let runtime = Arc::new(test_runtime());
    let storage = runtime.storage();
    let program = test_program(storage, kernel::testing::fixture("FIX_TCP_LISTENER"));
    let combination = storage.add_tree(&[
        Blob::literal(&(512u64 << 20).to_le_bytes()).unwrap().into(),
        program.into(),
        Tree::empty().into(),
    ]);
    let report = start(runtime.clone(), combination, 1, PersistenceOnly(Ok)).unwrap();
    let result = Blob::try_from(report.result.unwrap()).unwrap();
    assert_eq!(storage.get_blob(result).unwrap().as_ref(), b"roundtrip");
}

#[kernel::test]
fn discarded_advice_releases_admission_credit() {
    use fixruntime::user_scheduler_driver::{PersistenceOnly, start};
    use kernel::{memory, prelude::Arc};

    let runtime = Arc::new(test_runtime());
    let storage = runtime.storage();
    let program = test_program(storage, kernel::testing::fixture("FIX_DISCARD_ADVICE"));
    let budget: Handle = storage.add_blob(&(64u64 << 20).to_le_bytes()).into();
    let application = storage.add_tree(&[budget, program.into()]);
    let run = storage.add_tree(&[storage.add_blob(b"callable_run").into(), application.into()]);
    let request = storage.add_tree(&[
        storage.add_blob(b"application_start_live").into(),
        run.into(),
    ]);
    let discard = storage.add_tree(&[
        storage.add_blob(b"effect_discard").into(),
        storage.add_blob(&0u64.to_le_bytes()).into(),
    ]);
    let ready = storage.add_tree(&[storage.add_blob(b"effect_ready").into()]);
    let combination = storage.add_tree(&[
        budget,
        program.into(),
        request.into(),
        discard.into(),
        ready.into(),
    ]);
    let available = memory::available();
    let report = start(runtime.clone(), combination, 1, PersistenceOnly(Ok)).unwrap();
    let result = Blob::try_from(report.result.unwrap()).unwrap();
    assert_eq!(
        storage.get_blob(result).unwrap().as_ref(),
        &1u64.to_le_bytes()
    );
    assert_eq!(memory::available(), available);
}

#[kernel::test]
fn scheduler_evicts_only_with_a_saved_copy_and_a_matching_coupon() {
    run_eviction_scheduler(".eviction-test", |storage| {
        test_program(storage, stdlib::PRIMITIVES[0].1).into()
    });
}

#[kernel::test]
fn scheduler_can_evict_an_imported_blob_after_dropping_it() {
    let source = fixruntime::repository::Repository::init(".export-test")
        .unwrap()
        .unsigned();
    let blob = source.create_blob(&[9; 64]).unwrap();
    let transfer = fixremote::export(&source, &[blob.into()], &[]).unwrap();
    run_eviction_scheduler(".import-test", |storage| storage.add_blob(&transfer).into());
}

fn run_eviction_scheduler(
    directory: &str,
    input: impl FnOnce(&dyn fixruntime::storage::Storage) -> Handle,
) {
    use fixruntime::{
        Storage,
        repository::Repository,
        storage::repository::RepositoryStorage,
        user_scheduler_driver::{RepositoryServices, start},
    };
    use kernel::prelude::Arc;

    let storage = Arc::new(RepositoryStorage::new(
        Repository::init(directory).unwrap().unsigned(),
    ));
    let runtime = Arc::new(test_runtime_with_storage(storage.clone()));
    let scheduler = test_program(&*storage, kernel::testing::fixture("FIX_EVICT_RUN"));
    let combination = storage.add_tree(&[
        Blob::literal(&(512u64 << 20).to_le_bytes()).unwrap().into(),
        scheduler.into(),
        input(&*storage),
    ]);
    let services = RepositoryServices {
        storage: storage.clone(),
        todos: Vec::new(),
        remotes: Arc::default(),
    };
    let report = start(runtime, combination, 1, services).unwrap();
    let result = report.result.unwrap_or_else(Handle::from);
    if let Ok(error) = Tree::try_from(result) {
        let fields = storage.get_tree(error).unwrap();
        let message = storage
            .get_blob(Blob::try_from(fields[1]).unwrap())
            .unwrap();
        panic!("{}", core::str::from_utf8(&message).unwrap());
    }
    let result = Blob::try_from(result).unwrap();
    assert_eq!(storage.get_blob(result).unwrap().as_ref(), b"reloaded");
}

#[kernel::test]
fn scheduler_evaluates_wide_application_graphs() {
    for evaluator in [
        Evaluation::new(test_runtime()),
        Evaluation::with_workers(test_runtime(), 2),
    ] {
        let storage = evaluator.storage();
        let program = test_program(storage, stdlib::PRIMITIVES[0].1);
        let values: Vec<Handle> = (0u64..256)
            .map(|index| {
                let value = storage.add_blob(&((512u64 << 20) + index).to_le_bytes());
                let leaf = storage.add_tree(&[value.into()]);
                let data = storage.add_tree(&[leaf.into()]);
                storage
                    .add_tree(&[
                        Blob::literal(&(512u64 << 20).to_le_bytes()).unwrap().into(),
                        program.into(),
                        data.into(),
                    ])
                    .into()
            })
            .collect();
        let encodes: Vec<_> = values
            .iter()
            .map(|value| {
                Tree::try_from(*value)
                    .unwrap()
                    .into_ref()
                    .application()
                    .strict()
                    .into()
            })
            .collect();
        let input = storage.add_tree(&encodes);
        let expected = storage.add_tree(&values);
        let result = evaluator.eval(input.into());
        assert!(storage.equals(result, expected.into()).unwrap());
    }
}

#[kernel::test]
fn scheduler_resolves_long_force_chains() {
    for evaluator in [
        Evaluation::new(test_runtime()),
        Evaluation::with_workers(test_runtime(), 2),
    ] {
        let storage = evaluator.storage();
        let expected: Handle = storage.add_blob(b"result").into();
        let mut input = expected;
        for _ in 0..256 {
            let values = storage.add_tree(&[input]);
            let arguments =
                storage.add_tree(&[values.into(), storage.add_blob(&0u64.to_le_bytes()).into()]);
            input = arguments.into_ref().selection().into();
        }
        let input = Thunk::try_from(input).unwrap().strict();
        assert!(
            storage
                .equals(evaluator.eval(input.into()), expected)
                .unwrap()
        );
    }
}

#[kernel::test]
fn scheduler_thinks_once_and_forces_through_thunks() {
    let evaluator = Evaluation::new(test_runtime());
    let storage = evaluator.storage();
    let expected: Handle = storage.add_blob(b"result").into();
    let mut input = expected;
    let mut first_step = expected;
    for _ in 0..4 {
        first_step = input;
        let values = storage.add_tree(&[input]);
        let arguments = storage.add_tree(&[
            values.into(),
            Blob::literal(&0u64.to_le_bytes()).unwrap().into(),
        ]);
        input = storage
            .canonicalize(arguments.into_ref().selection().into())
            .unwrap()
            .into();
    }
    let thunk = Thunk::try_from(input).unwrap();
    assert!(evaluator.think(thunk).same_encoding(&first_step));
    assert!(
        storage
            .equals(evaluator.eval(thunk.strict().into()), expected)
            .unwrap()
    );
}

#[kernel::test]
fn scheduler_evaluates_shared_dependencies() {
    for evaluator in [
        Evaluation::new(test_runtime()),
        Evaluation::with_workers(test_runtime(), 4),
    ] {
        let storage = evaluator.storage();
        let program = test_program(storage, stdlib::PRIMITIVES[0].1);
        let shared = storage.add_tree(&[
            Blob::literal(&(512u64 << 20).to_le_bytes()).unwrap().into(),
            program.into(),
        ]);
        let encoded = shared.into_ref().application().strict();
        let mut inputs = Vec::new();
        let mut expected = Vec::new();
        for index in 0u64..64 {
            let metadata = storage.add_blob(&((512u64 << 20) + index).to_le_bytes());
            let input = storage.add_tree(&[
                metadata.into(),
                program.into(),
                encoded.into(),
                encoded.into(),
            ]);
            inputs.push(input.into_ref().application().strict().into());
            expected.push(
                storage
                    .add_tree(&[
                        metadata.into(),
                        program.into(),
                        shared.into(),
                        shared.into(),
                    ])
                    .into(),
            );
        }
        let input = storage.add_tree(&inputs);
        let expected = storage.add_tree(&expected);
        let result = evaluator.eval(input.into());
        assert!(storage.equals(result, expected.into()).unwrap());
        assert!(
            storage
                .equals(evaluator.eval(input.into()), result)
                .unwrap()
        );
    }
}

#[kernel::test]
fn scheduler_preserves_tree_order_and_duplicate_premises() {
    for evaluator in [
        Evaluation::new(test_runtime()),
        Evaluation::with_workers(test_runtime(), 4),
    ] {
        let storage = evaluator.storage();
        let program = test_program(storage, stdlib::PRIMITIVES[0].1);
        let values: Vec<Handle> = (0u64..16)
            .map(|index| {
                storage
                    .add_tree(&[
                        storage
                            .add_blob(&((512u64 << 20) + index).to_le_bytes())
                            .into(),
                        program.into(),
                    ])
                    .into()
            })
            .collect();
        let order = [7, 1, 7, 15, 0, 1, 8, 15, 3, 8, 7, 0];
        let inputs: Vec<Handle> = order
            .iter()
            .map(|&index| {
                Tree::try_from(values[index])
                    .unwrap()
                    .into_ref()
                    .application()
                    .strict()
                    .into()
            })
            .collect();
        let expected: Vec<Handle> = order.iter().map(|&index| values[index]).collect();
        let input = storage.add_tree(&inputs);
        let expected = storage.add_tree(&expected);
        let result = evaluator.eval(input.into());
        assert!(storage.equals(result, expected.into()).unwrap());
        assert!(
            storage
                .equals(evaluator.eval(input.into()), result)
                .unwrap()
        );
    }
}

#[kernel::test]
fn scheduler_resumes_requests_blocked_on_shared_dependencies() {
    for evaluator in [
        Evaluation::new(test_runtime()),
        Evaluation::with_workers(test_runtime(), 4),
    ] {
        let storage = evaluator.storage();
        let program = test_program(storage, stdlib::PRIMITIVES[0].1);
        let leaf: Handle = storage.add_blob(b"leaf").into();
        let mut inputs = [leaf, leaf];
        let mut values = [leaf, leaf];
        for index in 0u64..32 {
            let metadata: Handle = storage
                .add_blob(&((512u64 << 20) + index).to_le_bytes())
                .into();
            let combination = storage.add_tree(&[metadata, program.into(), inputs[1], inputs[0]]);
            let input = combination.into_ref().application().strict().into();
            let value = storage
                .add_tree(&[metadata, program.into(), values[1], values[0]])
                .into();
            inputs = [inputs[1], input];
            values = [values[1], value];
        }
        let result = evaluator.eval(inputs[1]);
        assert!(storage.equals(result, values[1]).unwrap());
    }
}

#[kernel::test]
fn collector_rejects_witness_lists_above_its_limit() {
    let runtime = test_runtime();
    let storage = runtime.storage();
    let value: Handle = storage.add_blob(b"leaf").into();
    let equivalent = storage.add_blob(&0u64.to_le_bytes());
    let claim = storage.add_tree(&[equivalent.into(), value, value]);
    let kernel_author = storage.add_tree(&[]);
    let tag = storage
        .add_tree(&[kernel_author.into(), claim.into_ref().into()])
        .tag_descriptor();
    let witness = storage.add_tree(&[tag.into(), claim.into()]);
    let count = fixruntime::coupon::MAX_WITNESSES + 1;
    let fields = storage.add_tree(&kernel::prelude::vec![value; count]);
    let witnesses = storage.add_tree(&kernel::prelude::vec![witness.into(); count]);
    let request = storage.add_tree(&[
        equivalent.into(),
        fields.into(),
        fields.into(),
        witnesses.into(),
    ]);
    assert!(runtime.collect(request).is_none());
}
