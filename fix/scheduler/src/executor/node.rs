use crate::{
    shell::{Value, child},
    storage,
};
use alloc::{rc::Rc, string::String};
use core::fmt::Write;
use fixwasm::{Error, ThunkType, Value as AsValue, ValueType};

pub(super) type NodeKey = (u64, [u8; 32]);

/// A dependency-graph node, keyed by operation and input identity.
#[derive(Clone)]
pub struct Node {
    input: Rc<Value>,
    pub(super) key: NodeKey,
}

impl Node {
    /// Borrow the input whose identity names this graph node.
    pub fn input(&self) -> &Value {
        &self.input
    }

    fn new(code: u64, input: &Value) -> Result<Self, Error> {
        Ok(Self {
            input: Rc::new(input.clone()),
            key: (code, input.raw_handle_bytes()?),
        })
    }
    pub fn eval(input: &Value) -> Result<Self, Error> {
        Self::new(1, input)
    }
    pub fn apply(input: &Value) -> Result<Self, Error> {
        Self::new(2, input)
    }
    pub fn force(input: &Value) -> Result<Self, Error> {
        Self::new(3, input)
    }
    pub fn think(input: &Value) -> Result<Self, Error> {
        Self::new(4, input)
    }
    pub fn select(input: &Value) -> Result<Self, Error> {
        Self::new(5, input)
    }
    pub fn is_eval(&self) -> bool {
        self.key.0 == 1
    }
    pub fn is_apply(&self) -> bool {
        self.key.0 == 2
    }
    pub fn is_force(&self) -> bool {
        self.key.0 == 3
    }
    pub fn is_think(&self) -> bool {
        self.key.0 == 4
    }
    pub fn is_select(&self) -> bool {
        self.key.0 == 5
    }
    pub fn code(&self) -> u64 {
        self.key.0
    }

    pub fn application_description(&self) -> Result<String, Error> {
        if !self.is_application()? {
            return Err(Error::WrongType);
        }
        describe_application(self.input())
    }

    pub fn is_application(&self) -> Result<bool, Error> {
        Ok(self.is_apply()
            || (matches!(
                self.input().value_type(),
                ValueType::Thunk | ValueType::Encode
            ) && self.input.unsound_thunk_type()? == ThunkType::Application))
    }
    pub(crate) async fn dispatch(
        &self,
        policy: &(impl super::Scheduler + ?Sized),
    ) -> Result<crate::collector::Coupon, Error> {
        let evaluation = crate::progress::evaluation(self.key.0, &self.input);
        let result = match self.key.0 {
            1 => crate::io::within_evaluation(self.key.1, policy.eval(&self.input)).await,
            2 => policy.apply(self.input().clone()).await,
            3 => policy.force(&self.input).await,
            4 => policy.think(&self.input).await,
            5 => policy.select(&self.input).await,
            _ => unreachable!(),
        };
        evaluation.finish(result)
    }
}

pub(crate) fn describe_application(input: &Value) -> Result<String, Error> {
    let combination = storage::identify(input)?.ok_or(Error::OutOfBounds)?;
    let budget = child(&combination, 0)?.read_u64()?;
    let name = combination.raw_handle_bytes()?;
    let mut description = String::from("combination ");
    for byte in name {
        let _ = write!(description, "{byte:02x}");
    }
    let _ = write!(description, " (requested {budget} bytes)");
    Ok(description)
}
impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for Node {}
impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Node {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}
