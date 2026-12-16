use alloc::{boxed::Box, vec, vec::Vec};
use fixwasm::{
    Blob, DataType, Error, Object, Thunk, Tree, Value as AsValue, ValueType, backend::Value, tree,
};

pub enum Expression {
    Leaf(usize),
    Product(Box<Expression>, Box<Expression>),
}

impl Expression {
    pub fn product(left: Self, right: Self) -> Self {
        Self::Product(Box::new(left), Box::new(right))
    }

    pub fn parse(syntax: &Value) -> Result<Self, Error> {
        match syntax.data_type()? {
            DataType::Blob => Ok(Self::Leaf(usize::try_from(syntax.read_u64()?)?)),
            DataType::Tree => {
                let pair = syntax.capture()?.checked::<Object<Tree>>()?;
                if pair.len()? != 2 || pair.is_tag()? {
                    return Err(Error::WrongType);
                }
                let [left, right] = pair.get_range(0)?.map(Value::from_inner);
                Ok(Self::product(Self::parse(&left)?, Self::parse(&right)?))
            }
        }
    }

    pub fn leaves(&self) -> Vec<usize> {
        let mut leaves = Vec::new();
        let mut pending = vec![self];
        while let Some(expression) = pending.pop() {
            match expression {
                Self::Leaf(index) => leaves.push(*index),
                Self::Product(left, right) => {
                    pending.push(right);
                    pending.push(left);
                }
            }
        }
        leaves
    }

    pub fn syntax(&self) -> Result<Value, Error> {
        match self {
            Self::Leaf(index) => capture(*index as u64),
            Self::Product(left, right) => capture(tree![left.syntax()?, right.syntax()?]),
        }
    }

    pub fn build(&self, limit: &Value, matmul: &Value, terms: &[Value]) -> Result<Value, Error> {
        match self {
            Self::Leaf(index) => term(terms.get(*index).ok_or(Error::OutOfBounds)?),
            Self::Product(left, right) => application(
                limit,
                matmul,
                &left.build(limit, matmul, terms)?,
                &right.build(limit, matmul, terms)?,
            ),
        }
    }
}

pub fn is_matmul(candidate: &Value) -> Result<bool, Error> {
    let Ok(tag) = candidate.capture()?.checked::<Object<Tree>>() else {
        return Ok(false);
    };
    if !tag.is_tag()? || tag.len()? != 3 {
        return Ok(false);
    }
    let [_, program, kind] = tag.get_range(0)?;
    let (Ok(program), Ok(kind)) = (
        program.checked::<Object<Blob>>(),
        kind.checked::<Object<Blob>>(),
    ) else {
        return Ok(false);
    };
    let bytes = include_bytes!(env!("MATMUL_ELF"));
    Ok(program.len()? == bytes.len() as u64
        && kind.equals(Blob::create(b"Runnable"))?
        && program.equals(Blob::create(bytes))?)
}

pub fn application(
    limit: &Value,
    matmul: &Value,
    left: &Value,
    right: &Value,
) -> Result<Value, Error> {
    let combination = capture(tree![limit, matmul, left, right])?;
    capture(combination.application().strict())
}

pub fn term(value: &Value) -> Result<Value, Error> {
    if value.value_type() == ValueType::Thunk {
        return capture(value.capture()?.checked::<Thunk>()?.strict());
    }
    value.capture()?.checked::<Object<Tree>>()?;
    Ok(value.clone())
}

pub fn capture(value: impl AsValue) -> Result<Value, Error> {
    Ok(Value::from_inner(value.capture()?))
}
