use crate::{Any, Error, Handle, Value, coordinate};

pub struct Entry {
    pub version: u64,
    pub value: Handle<Any>,
}

/// A shared map scoped to the current scheduler run. Keys use their exact
/// 32-byte handle representations; capture a constructed key to reuse it.
#[derive(Clone, Copy)]
pub struct Map(u64);

impl Map {
    pub fn id(self) -> u64 {
        self.0
    }

    pub fn open(index: u64) -> Self {
        Self(index)
    }

    pub fn create() -> Result<Self, Error> {
        let (status, value) = coordinate(b"map_create", &[])?;
        assert_eq!(status, 0, "map create failed");
        Ok(Self(value.read_u64()?))
    }

    /// Open or create a map shared by name within the current scheduler run.
    pub fn named(name: &[u8]) -> Result<Self, Error> {
        let (status, value) = coordinate(b"map_named", &[crate::Blob::create(name).erase()])?;
        assert_eq!(status, 0, "named map failed");
        Ok(Self(value.read_u64()?))
    }

    pub fn count() -> Result<u64, Error> {
        let (status, value) = coordinate(b"map_count", &[])?;
        assert_eq!(status, 0, "map count failed");
        value.read_u64()
    }

    pub fn get(&self, key: impl Value) -> Result<Option<Entry>, Error> {
        let (status, value) = coordinate(b"map_get", &[self.0.erase(), key.erase()])?;
        match status {
            0 => {
                let entry = Handle::<crate::Object<crate::Tree>>::try_from(&value)?;
                Ok(Some(Entry {
                    version: entry.get(0).read_u64()?,
                    value: entry.get(1).capture()?,
                }))
            }
            1 => Ok(None),
            _ => panic!("map get failed"),
        }
    }

    /// Check a batch of keys in one shared-map operation, preserving input order.
    #[cfg(feature = "alloc")]
    pub fn contains_keys<V: Value>(
        &self,
        keys: impl IntoIterator<Item = V>,
    ) -> Result<alloc::vec::Vec<bool>, Error> {
        let (status, present) = coordinate(
            b"map_contains_keys",
            &[self.0.erase(), crate::Tree::from_iter(keys).erase()],
        )?;
        assert_eq!(status, 0, "map contains keys failed");
        Ok(present.read()?.into_iter().map(|byte| byte != 0).collect())
    }

    pub fn insert(&self, key: impl Value, value: impl Value) -> Result<Option<Handle<Any>>, Error> {
        let key = key.capture()?;
        loop {
            let entry = self.get(&key)?;
            let version = entry.as_ref().map_or(0, |entry| entry.version);
            if self.compare_exchange(&key, version, &value)? {
                return Ok(entry.map(|entry| entry.value));
            }
        }
    }

    /// Version zero inserts an absent key. Versions are never reused within a run.
    pub fn compare_exchange(
        &self,
        key: impl Value,
        version: u64,
        value: impl Value,
    ) -> Result<bool, Error> {
        let (status, _) = coordinate(
            b"map_compare_exchange",
            &[self.0.erase(), key.erase(), version.erase(), value.erase()],
        )?;
        match status {
            0 => Ok(true),
            1 => Ok(false),
            _ => panic!("map compare-exchange failed"),
        }
    }

    pub fn remove(&self, key: impl Value) -> Result<Option<Handle<Any>>, Error> {
        let (status, value) = coordinate(b"map_remove", &[self.0.erase(), key.erase()])?;
        match status {
            0 => Ok(Some(value)),
            1 => Ok(None),
            _ => panic!("map remove failed"),
        }
    }
}
