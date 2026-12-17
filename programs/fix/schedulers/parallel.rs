use core::cell::RefCell;
use fixscheduler::collector::{self, Coupon};
use fixscheduler::executor::Graph;
use fixscheduler::{
    executor::{Scheduler, graph::Node},
    shell::{Value, ValueType, fields},
    storage,
};
use fixwasm::{Error, Value as AsValue};

pub struct Parallel<'a> {
    graph: &'a Graph,
    cluster: RefCell<Option<alloc::rc::Rc<fixscheduler::remote::Cluster>>>,
}

impl Scheduler for Parallel<'_> {
    fn complete(&self, result: &Value) -> Result<(), Error> {
        fixscheduler::storage::persist_completion(result)
    }

    /// Reuse an Eval coupon or queue dependency evaluation for any worker.
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(1, input)?.into_iter().next() {
            fixscheduler::kernel::cached(1, input)?;
            return Ok(coupon.into());
        }
        let node = Node::eval(input)?;
        if self.graph.current().is_some_and(|parent| parent.is_eval()) {
            return self.graph.defer(&node).await;
        }
        self.graph
            .evaluate(&node, async {
                Self::eval_using(self, input, &mut |coupon| {
                    storage::cache(&coupon.force()?).map(drop)
                })
                .await
            })
            .await
    }
    /// For think, reuse a coupon or evaluate with shared dependencies.
    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(4, input)?.into_iter().next() {
            fixscheduler::kernel::cached(4, input)?;
            return Ok(coupon.into());
        }
        let node = Node::think(input)?;
        self.graph
            .evaluate(&node, async {
                collector::think(self, input, &mut |coupon| {
                    storage::cache(&coupon.force()?).map(drop)
                })
                .await
            })
            .await
    }
    /// For force, reuse a coupon or evaluate with shared dependencies.
    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(3, input)?.into_iter().next() {
            fixscheduler::kernel::cached(3, input)?;
            return Ok(coupon.into());
        }
        let node = Node::force(input)?;
        self.graph
            .evaluate(&node, async {
                collector::force(self, input, &mut |coupon| {
                    storage::cache(&coupon.force()?).map(drop)
                })
                .await
            })
            .await
    }
    /// For apply, reuse a coupon or queue dependency work.
    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(2, &input)?.into_iter().next() {
            fixscheduler::kernel::cached(2, &input)?;
            return Ok(coupon.into());
        }
        let node = Node::apply(&input)?;
        if self.graph.current().is_some() {
            return self.graph.defer(&node).await;
        }
        self.graph
            .evaluate(&node, async {
                collector::apply(self, &input, &mut |coupon| {
                    storage::cache(&coupon.force()?).map(drop)
                })
                .await
            })
            .await
    }
    /// For select, reuse a coupon or queue dependency work.
    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        if let Some(coupon) = collector::claims(5, input)?.into_iter().next() {
            fixscheduler::kernel::cached(5, input)?;
            return Ok(coupon.into());
        }
        let node = Node::select(input)?;
        if self.graph.current().is_some() {
            return self.graph.defer(&node).await;
        }
        self.graph
            .evaluate(&node, async {
                collector::select(self, input, &mut |coupon| {
                    storage::cache(&coupon.force()?).map(drop)
                })
                .await
            })
            .await
    }

    /// Identify data locally, then try its registered sources in order.
    async fn load(&self, value: &Value) -> Result<Value, Error> {
        if let Some(value) = storage::identify(value)? {
            return Ok(value);
        }
        if let Some(value) =
            fixscheduler::executor::scheduler::recover_checkpoint(self, value).await?
        {
            return Ok(value);
        }
        for uri in fields(&storage::sources(value)?)? {
            if let Some(value) = storage::acquire_from(value, &uri)? {
                return Ok(value);
            }
        }
        let cluster = self.cluster().await?;
        match cluster.load_backing(value).await {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(Error::OutOfBounds),
            Err(error) => Err(self.graph.fail(
                Error::OutOfBounds,
                alloc::format!("could not load data: {error}"),
            )),
        }
    }
}

impl<'a> Parallel<'a> {
    /// Evaluate tree children concurrently using the supplied scheduler's overrides.
    pub async fn eval_using(
        policy: &(impl Scheduler + ?Sized),
        input: &Value,
        retain: collector::Retain<'_>,
    ) -> Result<Coupon, Error> {
        if input.value_type() == ValueType::Encode || input.is_value()? {
            return alloc::boxed::Box::pin(collector::eval(policy, input, retain)).await;
        }
        let data = policy.load(input).await?;
        let children = fields(&data)?;
        let progress = fixscheduler::progress::tree(input, children.len(), !policy.discovering());
        let result = async {
            let coupons =
                fixscheduler::executor::task::try_join_all(children.iter().map(|child| {
                    let progress = &progress;
                    alloc::boxed::Box::pin(async move {
                        policy.eval(child).await.inspect(|_| progress.completed())
                    })
                }))
                .await?;
            collector::eval_tree(policy, input, &coupons, retain).await
        }
        .await;
        progress.finish(result)
    }

    /// Reuse the connections and inventories of the configured remote machines.
    pub(crate) async fn cluster(
        &self,
    ) -> Result<alloc::rc::Rc<fixscheduler::remote::Cluster>, Error> {
        if let Some(cluster) = self.cluster.borrow().clone() {
            return Ok(cluster);
        }
        let cluster = alloc::rc::Rc::new(
            fixscheduler::remote::Cluster::connect(&fixscheduler::io::Io).await?,
        );
        Ok(self.cluster.borrow_mut().get_or_insert(cluster).clone())
    }

    /// Share local evaluation through the supplied dependency graph.
    pub fn new(graph: &'a Graph) -> Result<Self, Error> {
        Ok(Self {
            graph,
            cluster: RefCell::new(None),
        })
    }
}

/// Run this scheduler and return its result.
pub fn run(combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>) -> Result<Value, Error> {
    use fixscheduler::{executor, kernel::worker};
    let graph = Graph::default();
    let policy = Parallel::new(&graph)?;
    let io = fixscheduler::io::Io;
    let result = executor::run(combination, &policy, &graph, &io)?;
    worker::finish(&result)?;
    Ok(result)
}
