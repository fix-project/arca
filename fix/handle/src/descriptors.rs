/// Allocation state for a dense table of 32-byte Fix handles.
/// Closed entries in the backing table must be cleared before reuse.
///
/// Closed entries below `len` are marked in a caller-provided bitmap, one bit per entry. Every
/// call must pass the same bitmap, and it must have at least `len().div_ceil(64)` words.
#[derive(Default)]
pub struct Descriptors {
    len: u32,
    closed: u32,
    lowest: u32,
}

impl Descriptors {
    pub const fn new() -> Self {
        Self {
            len: 0,
            closed: 0,
            lowest: 0,
        }
    }

    pub fn allocate(&mut self, closed: &mut [u64], capacity: u32) -> Option<u32> {
        if self.closed != 0 {
            let mut word = self.lowest as usize / 64;
            while closed[word] == 0 {
                word += 1;
            }
            let bits = closed[word];
            closed[word] = bits & (bits - 1);
            let index = (word * 64) as u32 + bits.trailing_zeros();
            self.closed -= 1;
            self.lowest = index + 1;
            return Some(index);
        }
        if self.len >= capacity {
            return None;
        }
        let index = self.len;
        self.len += 1;
        self.lowest = self.len;
        Some(index)
    }

    pub fn contains(&self, closed: &[u64], index: u32) -> bool {
        index < self.len && !is_set(closed, index)
    }

    pub fn close(&mut self, closed: &mut [u64], index: u32) -> bool {
        if !self.contains(closed, index) {
            return false;
        }
        if index + 1 != self.len {
            closed[index as usize / 64] |= 1 << (index % 64);
            self.closed += 1;
            self.lowest = self.lowest.min(index);
            return true;
        }
        self.len = index;
        while self.len != 0 && is_set(closed, self.len - 1) {
            self.len -= 1;
            closed[self.len as usize / 64] &= !(1 << (self.len % 64));
            self.closed -= 1;
        }
        self.lowest = self.lowest.min(self.len);
        true
    }

    pub fn len(&self) -> u32 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

fn is_set(bits: &[u64], index: u32) -> bool {
    bits[index as usize / 64] & (1 << (index % 64)) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_reuses_lowest_closed_slot() {
        let mut table = Descriptors::new();
        let mut closed = [0; 1];
        for index in 0..8 {
            assert_eq!(table.allocate(&mut closed, 8), Some(index));
        }
        assert_eq!(table.allocate(&mut closed, 8), None);
        for index in [5, 1, 7, 3] {
            assert!(table.close(&mut closed, index));
        }
        assert!(!table.close(&mut closed, 1));
        assert!(!table.close(&mut closed, 8));
        for index in [1, 3, 5, 7] {
            assert!(!table.contains(&closed, index));
            assert_eq!(table.allocate(&mut closed, 8), Some(index));
            assert!(table.contains(&closed, index));
        }
        assert_eq!(table.len(), 8);
        assert_eq!(table.allocate(&mut closed, 8), None);
    }

    #[test]
    fn closing_the_last_slots_shrinks_the_table() {
        let mut table = Descriptors::new();
        let mut closed = [0; 2];
        for index in 0..100 {
            assert_eq!(table.allocate(&mut closed, 128), Some(index));
        }
        for index in [70, 98, 97, 99] {
            assert!(table.close(&mut closed, index));
        }
        assert_eq!(table.len(), 97);
        assert_eq!(table.allocate(&mut closed, 128), Some(70));
        assert_eq!(table.allocate(&mut closed, 128), Some(97));
        assert_eq!(closed, [0; 2]);
    }
}
