use crate::bridge::native::{HandleValue, fix_error};
use fixscheduler::{
    collector::Coupon,
    executor::{self, Scheduler},
    io::Io,
    kernel::{Advice, worker},
};
use fixwasm::{
    Error,
    backend::{Tree, Value},
};
use rustpython_vm::{
    PyObjectRef, PyRef, PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyTuple, PyUtf8StrRef},
    protocol::PyIterReturn,
};
use std::cell::RefCell;

struct PythonScheduler<'vm> {
    vm: &'vm VirtualMachine,
    policy: PyObjectRef,
    invoke: PyObjectRef,
    advice: PyObjectRef,
    retain: PyObjectRef,
    exception: RefCell<Option<PyBaseExceptionRef>>,
}

impl PythonScheduler<'_> {
    fn report<T>(&self, result: PyResult<T>) -> Result<T, Error> {
        result.map_err(|exception| {
            self.exception.replace(Some(exception));
            Error::WrongType
        })
    }

    fn exception(&self, error: Error) -> PyBaseExceptionRef {
        self.exception
            .take()
            .unwrap_or_else(|| fix_error(error, self.vm))
    }

    async fn step(&self, operation: &str, input: &Value) -> PyResult<Value> {
        let vm = self.vm;
        let coroutine = self.invoke.call(
            (
                self.policy.clone(),
                vm.ctx.new_str(operation),
                HandleValue::wrap(input.clone(), vm),
            ),
            vm,
        )?;
        let send = coroutine.get_attr("send", vm)?;
        let mut state = send.call((vm.ctx.none(),), vm);
        loop {
            let request = match PyIterReturn::from_pyresult(state, vm)? {
                PyIterReturn::Return(value) => value
                    .downcast::<PyTuple>()
                    .map_err(|_| vm.new_type_error("expected a scheduler operation"))?,
                PyIterReturn::StopIteration(Some(result)) => {
                    return result
                        .downcast::<HandleValue>()
                        .map(|value| value.0.clone())
                        .map_err(|_| vm.new_type_error("expected a Fix value from the scheduler"));
                }
                PyIterReturn::StopIteration(None) => {
                    return Err(vm.new_type_error("expected a Fix value from the scheduler"));
                }
            };
            let [operation, value] = request.as_slice() else {
                return Err(vm.new_type_error("expected a scheduler operation and input"));
            };
            let operation: PyUtf8StrRef = operation.clone().try_into_value(vm)?;
            let value: PyRef<HandleValue> = value.clone().try_into_value(vm)?;
            let value = &value.0;
            let mut retain = |coupon: &Coupon| {
                self.retain_coupon(&fixscheduler::collector::coupon(coupon.force()?)?, false)
            };
            let result = match operation.as_str() {
                "eval" => fixscheduler::collector::eval(self, value, &mut retain).await,
                "think" => fixscheduler::collector::think(self, value, &mut retain).await,
                "force" => fixscheduler::collector::force(self, value, &mut retain).await,
                "apply" => fixscheduler::collector::apply(self, value, &mut retain).await,
                "select" => fixscheduler::collector::select(self, value, &mut retain).await,
                "load" => self.default_load(value).await.map(Coupon::from),
                _ => return Err(vm.new_value_error("unknown scheduler operation")),
            };
            state = match result.and_then(|coupon| coupon.force()) {
                Ok(value) => send.call((HandleValue::wrap(value, vm),), vm),
                Err(error) => coroutine
                    .get_attr("throw", vm)?
                    .call((self.exception(error),), vm),
            };
        }
    }
}

macro_rules! steps {
    ($($operation:ident),+ $(,)?) => {$(
        async fn $operation(&self, value: &Value) -> Result<Coupon, Error> {
            self.report(Box::pin(self.step(stringify!($operation), value)).await)
                .map(Coupon::from)
        }
    )+};
}

impl Scheduler for PythonScheduler<'_> {
    steps!(eval, think, force, select);

    async fn apply(&self, value: Value) -> Result<Coupon, Error> {
        self.report(Box::pin(self.step("apply", &value)).await)
            .map(Coupon::from)
    }

    async fn load(&self, value: &Value) -> Result<Value, Error> {
        self.report(Box::pin(self.step("load", value)).await)
    }

    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        let vm = self.vm;
        let wrap = |value: &Value| HandleValue::wrap(value.clone(), vm);
        self.report(self.advice.call(
            (
                self.policy.clone(),
                wrap(&advice.target),
                wrap(&advice.key),
                wrap(&advice.payload),
            ),
            vm,
        ))?;
        Ok(())
    }

    fn take_error_detail(&self) -> Option<String> {
        let exception = self.exception.take()?;
        let mut message = String::new();
        let _ = self.vm.write_exception(&mut message, &exception);
        Some(message)
    }

    fn complete(&self, result: &Value) -> Result<(), Error> {
        let coupon = fixscheduler::collector::coupon(result.clone())?;
        self.retain_coupon(&coupon, true)
    }
}

impl PythonScheduler<'_> {
    fn retain_coupon(&self, coupon: &Tree, complete: bool) -> Result<(), Error> {
        let vm = self.vm;
        let persist: bool = self.report(
            self.retain
                .call(
                    (
                        self.policy.clone(),
                        HandleValue::wrap(coupon.as_value().clone(), vm),
                        vm.ctx.new_bool(complete),
                    ),
                    vm,
                )
                .and_then(|value| value.try_into_value(vm)),
        )?;
        if persist {
            fixscheduler::storage::persist(coupon)?;
        } else {
            fixscheduler::storage::cache(coupon)?;
        }
        Ok(())
    }
}

pub(crate) fn run(
    policy: PyObjectRef,
    invoke: PyObjectRef,
    advice: PyObjectRef,
    retain: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<PyRef<HandleValue>> {
    let combination = fixwasm::backend::combination();
    if combination.len() != 4 {
        return Err(vm.new_type_error("expected a scheduler invocation"));
    }
    let policy = PythonScheduler {
        vm,
        policy,
        invoke,
        advice,
        retain,
        exception: RefCell::new(None),
    };
    let combination =
        fixscheduler::shell::as_tree(combination.as_value()).map_err(|e| fix_error(e, vm))?;
    let value =
        executor::run_inline(&combination, &policy, &Io).map_err(|e| policy.exception(e))?;
    worker::finish(&value).map_err(|e| fix_error(e, vm))?;
    Ok(HandleValue::wrap(value, vm))
}
