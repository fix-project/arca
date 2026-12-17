use fixwasm::{Blob, Error, Handle, Object, Tree, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub rows: u64,
    pub cols: u64,
}

impl Shape {
    pub fn read(matrix: &Handle<Object<Tree>>) -> Result<Self, Error> {
        if matrix.len()? != 3 || matrix.is_tag()? {
            return Err(Error::WrongType);
        }
        let [rows, cols] = matrix.get_range(0)?;
        let shape = Self {
            rows: rows.checked::<Object<Blob>>()?.read_u64()?,
            cols: cols.checked::<Object<Blob>>()?.read_u64()?,
        };
        shape.bytes()?;
        Ok(shape)
    }

    pub fn bytes(self) -> Result<u64, Error> {
        if self.rows == 0 || self.cols == 0 {
            return Err(Error::OutOfBounds);
        }
        self.rows
            .checked_mul(self.cols)
            .and_then(|entries| entries.checked_mul(8))
            .ok_or(Error::OutOfBounds)
    }

    pub fn product(self, right: Self) -> Result<Self, Error> {
        if self.cols != right.rows {
            return Err(Error::WrongType);
        }
        let shape = Self {
            rows: self.rows,
            cols: right.cols,
        };
        shape.bytes()?;
        Ok(shape)
    }

    pub fn work(self, right: Self) -> u128 {
        u128::from(self.rows) * u128::from(self.cols) * u128::from(right.cols)
    }
}
