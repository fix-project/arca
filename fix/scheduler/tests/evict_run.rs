#![no_std]

use core::{
    future::Future,
    pin::pin,
    task::{Context, Waker},
};
use fixscheduler::{
    collector::{self, Coupon, Exchange},
    executor::{Scheduler, block_on},
    io::Io,
    kernel, remote,
    shell::{Value as Captured, capture, child},
    storage,
};
use fixwasm::{Blob, Error, Handle, Object, Tree, Value, backend::Tree as ValueTree};

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<impl Value, Error> {
    if let Ok(transfer) = combination.get(2).checked::<Object<Blob>>() {
        let roots = remote::import(&transfer.read()?).unwrap();
        let [blob] = roots.as_slice() else {
            return Err(Error::WrongType);
        };
        let target = storage::reference(blob)?;
        assert!(!storage::evict(&target)?);
        assert_eq!(blob.read()?, [9; 64]);
        drop(roots);
        assert!(storage::evict(&target)?);
        let reloaded = storage::identify(&target)?.ok_or(Error::OutOfBounds)?;
        assert_eq!(reloaded.read()?, [9; 64]);
        return Ok(Blob::create(b"reloaded"));
    }
    let program = capture(combination.get(2))?;
    let fields = combination.len()?;
    if fields >= 4 {
        block_on(private_resume(program, fields == 5), &Io)??;
        return Ok(Blob::create(b"reloaded"));
    }
    block_on(
        async {
            let blob = capture(Blob::create([7; 64]))?;
            let target = storage::reference(&blob)?;
            let coupon = storage::canonicalize(&target)?;
            let other = capture(Blob::create([8; 64]))?;
            let wrong_coupon = storage::canonicalize(&storage::reference(&other)?)?;
            assert!(!storage::evict_with_coupon(&target, &coupon)?);
            drop(storage::put(&blob)?);
            let nested = ValueTree::new(&[blob]).into_value();
            let limit = capture(512u64 << 20)?;
            let input = ValueTree::new(&[limit, program, nested]).into_value();
            let retained = input.clone();

            {
                let mut on_advice = |_: &kernel::Advice| Ok(());
                let mut abandoned = pin!(kernel::run(input.clone(), &mut on_advice));
                let mut context = Context::from_waker(Waker::noop());
                assert!(abandoned.as_mut().poll(&mut context).is_pending());
            }

            let output = kernel::run(input, &mut |_| Ok(())).await?;
            let blob = child(&child(&output, 2)?, 0)?;
            assert!(Value::equals(&blob, Blob::create([7; 64]))?);
            drop(blob);
            drop(output);

            assert!(!storage::evict_with_coupon(&target, &coupon)?);
            drop(retained);
            assert!(!storage::evict(&target)?);
            assert!(!storage::evict_with_coupon(&target, &wrong_coupon)?);
            assert!(storage::evict_with_coupon(&target, &coupon)?);
            let reloaded = storage::identify(&target)?.ok_or(Error::OutOfBounds)?;
            assert!(Value::equals(&reloaded, Blob::create([7; 64]))?);
            Ok::<_, Error>(())
        },
        &Io,
    )??;
    Ok(Blob::create(b"reloaded"))
}

async fn private_resume(program: Captured, save_first: bool) -> Result<(), Error> {
    let input = capture(fixwasm::tree![2u64 << 30, &program, 41u64, 1u64])?;
    let replay = capture(input.application())?;
    let applied = kernel::apply(&input, &mut |_| Ok(())).await?;
    storage::cache(&applied)?;
    let thunk = collector::result(&applied)?;
    let pending = capture(fixwasm::tree![&applied])?;
    let identity = collector::coupon(storage::eval(&input)?)?;
    let thought = collector::exchange(
        Exchange::Think,
        &replay,
        &thunk,
        &[identity, collector::coupon(applied)?],
    )?;
    storage::cache(&thought)?;
    let equivalent = collector::exchange(
        Exchange::ThunkEq,
        &replay,
        &thunk,
        &[collector::coupon(thought)?],
    )?;
    let expression = storage::private_reply(&thunk)?.ok_or(Error::OutOfBounds)?;
    assert!(expression.is_strict()?);
    let evaluated = Cached.eval(&expression).await?;
    assert_eq!(evaluated.result()?.read_u64()?, 41);
    let evaluated = evaluated.force()?;
    if save_first {
        storage::persist(&pending)?;
        assert!(storage::private_reply(&thunk)?.is_none());
        assert!(
            kernel::resume_private(thunk.clone(), &equivalent, &evaluated, &mut |_| Ok(()))
                .await?
                .is_none()
        );
        let result = Cached.force(&thunk).await?;
        assert_eq!(result.result()?.read_u64()?, 42);
        return Ok(());
    }
    let result = kernel::resume_private(thunk.clone(), &equivalent, &evaluated, &mut |_| Ok(()))
        .await?
        .ok_or(Error::OutOfBounds)?;
    assert_eq!(result.read_u64()?, 42);
    assert!(storage::private_reply(&thunk)?.is_none());
    assert!(matches!(
        storage::persist(&pending),
        Err(Error::OutOfBounds)
    ));
    drop(equivalent);
    let replayed = Cached.force(&thunk).await?;
    assert_eq!(replayed.result()?.read_u64()?, 42);
    Ok(())
}

struct Cached;

impl Scheduler for Cached {
    async fn think(&self, input: &Captured) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(4, input)?.into_iter().next() {
            return Ok(coupon.into());
        }
        collector::think(self, input, &mut |_| Ok(())).await
    }

    async fn apply(&self, input: Captured) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(2, &input)?.into_iter().next() {
            return Ok(coupon.into());
        }
        collector::apply(self, &input, &mut |_| Ok(())).await
    }
}
