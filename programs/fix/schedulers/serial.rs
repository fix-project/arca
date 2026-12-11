use core::cell::RefCell;
use fixscheduler::collector;
use fixscheduler::{
    executor::Scheduler,
    shell::{Value, fields},
    storage,
};
use fixwasm::Error;

pub struct Serial {
    cluster: RefCell<Option<alloc::rc::Rc<fixscheduler::remote::Cluster>>>,
}

impl Scheduler for Serial {
    fn complete(&self, result: &Value) -> Result<(), Error> {
        fixscheduler::storage::persist(result)?;
        Ok(())
    }

    /// For eval, reuse a coupon or execute inline.
    async fn eval(&self, input: &Value) -> Result<Value, Error> {
        if let Some(coupon) = collector::claims(1, input)?.into_iter().next() {
            fixscheduler::kernel::cached(1, input)?;
            return Ok(coupon);
        }
        collector::eval(self, input, &mut |coupon| storage::cache(coupon).map(drop)).await
    }
    /// For think, reuse a coupon or execute inline.
    async fn think(&self, input: &Value) -> Result<Value, Error> {
        if let Some(coupon) = collector::claims(4, input)?.into_iter().next() {
            fixscheduler::kernel::cached(4, input)?;
            return Ok(coupon);
        }
        collector::think(self, input, &mut |coupon| storage::cache(coupon).map(drop)).await
    }
    /// For force, reuse a coupon or execute inline.
    async fn force(&self, input: &Value) -> Result<Value, Error> {
        if let Some(coupon) = collector::claims(3, input)?.into_iter().next() {
            fixscheduler::kernel::cached(3, input)?;
            return Ok(coupon);
        }
        collector::force(self, input, &mut |coupon| storage::cache(coupon).map(drop)).await
    }
    /// For apply, reuse a coupon or execute inline.
    async fn apply(&self, input: Value) -> Result<Value, Error> {
        if let Some(coupon) = collector::claims(2, &input)?.into_iter().next() {
            fixscheduler::kernel::cached(2, &input)?;
            return Ok(coupon);
        }
        collector::apply(self, &input, &mut |coupon| storage::cache(coupon).map(drop)).await
    }
    /// For select, reuse a coupon or execute inline.
    async fn select(&self, input: &Value) -> Result<Value, Error> {
        if let Some(coupon) = collector::claims(6, input)?.into_iter().next() {
            fixscheduler::kernel::cached(6, input)?;
            return Ok(coupon);
        }
        collector::select(self, input, &mut |coupon| storage::cache(coupon).map(drop)).await
    }

    /// Identify data locally, then try its registered sources in order.
    async fn load(&self, value: &Value) -> Result<Value, Error> {
        if let Some(value) = storage::identify(value)? {
            return Ok(value);
        }
        for uri in fields(&storage::sources(value)?)? {
            if let Some(value) = storage::acquire_from(value, &uri)? {
                return Ok(value);
            }
        }
        let cluster = self.cluster().await?;
        let mut failures = alloc::vec::Vec::new();
        for (location, name) in cluster.sources(value)? {
            match cluster.request_transfer(location, value).await {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => (),
                Err(error) => failures.push(alloc::format!("{name}: {error:?}")),
            }
        }
        if !failures.is_empty() {
            panic!("could not load data: {}", failures.join("; "));
        }
        Err(Error::OutOfBounds)
    }
}

impl Serial {
    /// Reuse the connections and inventories of the configured remote machines.
    pub(crate) async fn cluster(
        &self,
    ) -> Result<alloc::rc::Rc<fixscheduler::remote::Cluster>, Error> {
        if let Some(cluster) = self.cluster.borrow().clone() {
            return Ok(cluster);
        }
        let cluster = alloc::rc::Rc::new(
            fixscheduler::remote::Cluster::connect(&fixscheduler::io::Io, true).await?,
        );
        Ok(self.cluster.borrow_mut().get_or_insert(cluster).clone())
    }

    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            cluster: RefCell::new(None),
        })
    }
}

/// Run this scheduler and return its result.
pub fn run(combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>) -> Result<Value, Error> {
    use fixscheduler::{executor, kernel::worker};
    let io = fixscheduler::io::Io;
    let result = executor::run_inline(combination, &Serial::new()?, &io)?;
    worker::finish(&result)?;
    Ok(result)
}
