#![no_std]

use core::{
    future::Future,
    pin::pin,
    task::{Context, Waker},
};
use fixscheduler::{
    executor::block_on,
    io::Io,
    kernel,
    shell::{capture, child},
    storage,
};
use fixwasm::{Blob, Error, Handle, Object, Tree, Value, backend::Tree as ValueTree};

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<impl Value, Error> {
    let program = capture(combination.get(2))?;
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
