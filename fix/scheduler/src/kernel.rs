use crate::abi::coordinated;
pub use crate::progress::cached;
use crate::shell::{Value, as_tree, capture, child};
use fixwasm::{Blob, Error, Value as AsValue, tree};
pub use fixwasm::{map, stream};

pub struct Advice {
    pub target: Value,
    pub key: Value,
    pub payload: Value,
}

impl Advice {
    pub fn key_is(&self, key: &str) -> Result<bool, Error> {
        AsValue::equals(&self.key, Blob::create(key.as_bytes()))
    }
}

/// Run an application and return its Apply coupon, delivering advice without a guest reply.
pub async fn apply(
    combination: &Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Value, Error> {
    apply_with_fallback(combination, on_advice, |_| Ok(false), async |_| Ok(None)).await
}

/// Try another executor after local admission refuses an application.
/// If local execution is preferred, wait for admission before trying the fallback.
pub async fn apply_with_fallback(
    combination: &Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
    prefer_local: impl FnMut(u64) -> Result<bool, Error>,
    fallback: impl AsyncFnMut(u64) -> Result<Option<Value>, Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::operation(2, combination);
    let result = async {
        observed(
            admitted(
                b"callable_apply",
                combination.clone(),
                on_advice,
                prefer_local,
                fallback,
            )
            .await?,
            on_advice,
        )
    }
    .await;
    evaluation.finish(result)
}

/// Consume a combination and return its value without creating an Apply coupon.
pub async fn run(
    combination: Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Value, Error> {
    let evaluation = crate::progress::operation(2, &combination);
    let result = async {
        observed(
            admitted(
                b"callable_run",
                combination,
                on_advice,
                |_| Ok(false),
                async |_| Ok(None),
            )
            .await?,
            on_advice,
        )
    }
    .await;
    evaluation.finish(result)
}

pub async fn resume_private(
    thunk: Value,
    recovery: &Value,
    evaluated_reply: &Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Option<Value>, Error> {
    private_step(
        b"callable_resume_private",
        thunk,
        recovery,
        evaluated_reply,
        on_advice,
    )
    .await
}

pub(crate) async fn think_private(
    thunk: Value,
    recovery: &Value,
    evaluated_reply: &Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Option<Value>, Error> {
    private_step(
        b"callable_think_private",
        thunk,
        recovery,
        evaluated_reply,
        on_advice,
    )
    .await
}

async fn private_step(
    operation: &[u8],
    thunk: Value,
    recovery: &Value,
    evaluated_reply: &Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Option<Value>, Error> {
    let arguments = capture(tree![&thunk, recovery, evaluated_reply])?;
    drop(thunk);
    let reply = admitted(
        operation,
        arguments,
        on_advice,
        |_| Ok(false),
        async |_| Ok(None),
    )
    .await?;
    if reply.0 == 1 {
        return Ok(None);
    }
    observed(reply, on_advice).map(Some)
}

async fn admitted(
    operation: &[u8],
    mut combination: Value,
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
    mut prefer_local: impl FnMut(u64) -> Result<bool, Error>,
    mut fallback: impl AsyncFnMut(u64) -> Result<Option<Value>, Error>,
) -> Result<(u64, Value), Error> {
    loop {
        let request = tree![Blob::create(operation), &combination];
        drop(combination);
        let reply = crate::io::Io.application(request, on_advice).await?;
        if reply.0 != 6 {
            return Ok(reply);
        }
        let required = child(&reply.1, 0)?;
        let required_bytes = required.read_u64()?;
        let available = child(&reply.1, 1)?.read_u64()?;
        combination = child(&reply.1, 2)?;
        drop(reply);
        let wait_first = prefer_local(required_bytes)?;
        if !wait_first && let Some(coupon) = fallback(required_bytes).await? {
            return Ok((0, coupon));
        }
        let (status, ready) = crate::io::Io
            .request(tree![Blob::create(b"memory_wait"), required])
            .await?;
        if status != 0 || ready.read_u64()? == 0 {
            if wait_first && let Some(coupon) = fallback(required_bytes).await? {
                return Ok((0, coupon));
            }
            if let Ok(application) = crate::executor::describe_application(&combination) {
                let _ = crate::io::log(&alloc::format!(
                    "memory admission rejected for {application}: requested {required_bytes} bytes, {available} bytes were available when the application requested admission"
                ));
            }
            return Err(Error::MemoryUnavailable);
        }
    }
}

pub fn collect(request: &Value) -> Result<Value, Error> {
    let (status, value) =
        crate::abi::coordinate(b"coupon_collect", core::slice::from_ref(request))?;
    if status != 0 {
        return Err(Error::WrongType);
    }
    Ok(value)
}

fn observed(
    reply: (u64, Value),
    on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
) -> Result<Value, Error> {
    match reply {
        (6, _) => Err(Error::MemoryUnavailable),
        (8, _) => Err(Error::Busy),
        (0, value) => Ok(value),
        (2, reply) => {
            if as_tree(&reply)?.len()? != 2 {
                return Err(Error::WrongType);
            }
            let events = child(&reply, 1)?;
            for index in 0..as_tree(&events)?.len()? as usize {
                let event = child(&events, index)?;
                if as_tree(&event)?.len()? != 3 {
                    return Err(Error::WrongType);
                }
                on_advice(&Advice {
                    target: child(&event, 0)?,
                    key: child(&event, 1)?,
                    payload: child(&event, 2)?,
                })?;
            }
            child(&reply, 0)
        }
        _ => Err(Error::WrongType),
    }
}

pub mod worker {
    use super::*;

    pub struct Notification(pub(crate) u64);

    pub fn listen() -> Result<Notification, Error> {
        Ok(Notification(
            coordinated(b"worker_listen", &[])?.read_u64()?,
        ))
    }

    impl Notification {
        pub fn wait(self) -> Result<(), Error> {
            coordinated(b"worker_wait", &[capture(self.0)?])?;
            Ok(())
        }
    }

    pub fn wake() -> Result<(), Error> {
        coordinated(b"worker_wake", &[])?;
        Ok(())
    }

    pub fn wake_one() -> Result<(), Error> {
        coordinated(b"worker_wake_one", &[])?;
        Ok(())
    }

    fn config(field: u64) -> Result<u64, Error> {
        coordinated(b"worker_config", &[capture(field)?])?.read_u64()
    }

    struct Constant(core::cell::Cell<Option<u64>>);
    // One kernel thread polls this scheduler instance.
    unsafe impl Sync for Constant {}
    static COUNT: Constant = Constant(core::cell::Cell::new(None));
    static MEMORY_CAPACITY: Constant = Constant(core::cell::Cell::new(None));

    fn constant(cache: &Constant, field: u64) -> Result<u64, Error> {
        if let Some(value) = cache.0.get() {
            return Ok(value);
        }
        let value = config(field)?;
        cache.0.set(Some(value));
        Ok(value)
    }

    pub fn id() -> Result<u64, Error> {
        config(0)
    }

    pub fn count() -> Result<u64, Error> {
        constant(&COUNT, 1)
    }

    pub fn available_memory() -> Result<u64, Error> {
        config(3)
    }

    pub fn memory_capacity() -> Result<u64, Error> {
        constant(&MEMORY_CAPACITY, 4)
    }

    pub fn monotonic_nanos() -> Result<u64, Error> {
        coordinated(b"worker_monotonic_nanos", &[])?.read_u64()
    }

    pub fn stopped() -> Result<bool, Error> {
        Ok(config(2)? != 0)
    }

    pub fn yield_now() -> Result<(), Error> {
        coordinated(b"worker_yield", &[])?;
        Ok(())
    }

    pub fn finish(value: &Value) -> Result<(), Error> {
        coordinated(b"worker_finish", core::slice::from_ref(value))?;
        Ok(())
    }
}

pub mod queue {
    use super::*;

    pub fn count() -> Result<u64, Error> {
        coordinated(b"queue_count", &[])?.read_u64()
    }

    pub struct Queue(u64);

    impl Queue {
        pub fn id(&self) -> u64 {
            self.0
        }

        pub fn open(index: u64) -> Self {
            Self(index)
        }

        /// Open or create a queue shared by name within this scheduler run.
        /// Reopening a queue requires the same capacity.
        pub fn named(name: &[u8], capacity: u64) -> Result<Self, Error> {
            Ok(Self(
                coordinated(
                    b"queue_named",
                    &[capture(fixwasm::Blob::create(name))?, capture(capacity)?],
                )?
                .read_u64()?,
            ))
        }

        pub fn create(capacity: u64) -> Result<Self, Error> {
            Ok(Self(
                coordinated(b"queue_create", &[capture(capacity)?])?.read_u64()?,
            ))
        }

        pub fn pop(&self) -> Result<Option<Value>, Error> {
            let (status, value) = crate::abi::coordinate(b"queue_pop", &[capture(self.0)?])?;
            match status {
                0 => Ok(Some(value)),
                1 => Ok(None),
                _ => panic!("queue pop failed"),
            }
        }

        pub fn push(&self, value: &Value) -> Result<bool, Error> {
            let (status, _) =
                crate::abi::coordinate(b"queue_push", &[capture(self.0)?, value.clone()])?;
            match status {
                0 => Ok(true),
                2 => Ok(false),
                _ => panic!("queue push failed"),
            }
        }
    }
}
