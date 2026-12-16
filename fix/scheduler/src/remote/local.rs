use crate::{
    abi::effect,
    executor::{self, Graph, Scheduler, graph::Failure},
    io::Io,
    shell::{Value, capture, child},
};
use fixwasm::{Blob, Error, Value as AsValue, tree};

pub(crate) async fn next(io: &Io) -> Result<Value, Error> {
    let (status, request) = io.request(tree![Blob::create(b"session_next")]).await?;
    if status != 0 {
        return Err(Error::WrongType);
    }
    Ok(request)
}

async fn execute(
    request: &Value,
    policy: &(impl Scheduler + ?Sized),
    graph: Option<&Graph>,
    io: &Io,
) -> Result<Value, Failure> {
    let combination = child(request, 1)?;
    let mode = child(&combination, 2)?;
    let input = child(&combination, 3)?;
    let raw = AsValue::equals(&mode, Blob::create(b"load"))?;
    let todo = AsValue::equals(&mode, Blob::create(b"todo"))?;
    let serve = AsValue::equals(&mode, Blob::create(b"serve"))?;
    if serve {
        let stdio = child(request, 2)?;
        let stdio = if stdio.len()? == 0 {
            None
        } else {
            Some(stdio.read_u64()?)
        };
        return Ok(crate::remote::server::serve(&input, policy, graph, io, stdio).await?);
    }
    if todo {
        return Ok(executor::todo(&input)?);
    }
    if raw {
        return Ok(executor::load(policy, &input).await?);
    }
    if AsValue::equals(&mode, Blob::create(b"eval-in"))? {
        return Ok(executor::eval_in(policy, &input).await?);
    }

    let node = executor::operation(&mode, &input)?;
    let result = if let Some(graph) = graph {
        graph.defer_detailed(&node).await?
    } else {
        node.dispatch(policy).await?
    }
    .force()?;
    policy.complete(&result)?;
    Ok(result)
}

pub(crate) async fn serve(
    request: Value,
    policy: &(impl Scheduler + ?Sized),
    graph: Option<&Graph>,
    io: &Io,
) -> Result<(), Error> {
    let id = child(&request, 0)?;
    let result = execute(&request, policy, graph, io).await;
    let (status, result) = match result {
        Ok(result) => (0u64, result),
        Err(error) => {
            let policy_detail = policy.take_error_detail();
            let detail = error.detail.as_deref().or(policy_detail.as_deref());
            let message = if let Some(detail) = detail {
                capture(Blob::create(detail.as_bytes()))?
            } else if error.code == Error::MemoryUnavailable {
                capture(Blob::create(b"memory admission rejected"))?
            } else {
                capture(Blob::create(
                    alloc::format!("scheduler request failed: {:?}", error.code).as_bytes(),
                ))?
            };
            (2, message)
        }
    };
    crate::progress::flush();
    effect(b"session_reply", &[id, capture(status)?, result])?;
    Ok(())
}
