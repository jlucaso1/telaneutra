/// Fixed-size piece bitmap. Bit `i` set means piece `i` is present
/// (verified and retained — see `SparseReader` for the exact contract).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PieceBitmap {
    words: Vec<u64>,
    len: u32,
}

impl PieceBitmap {
    pub fn new(len: u32) -> Self {
        Self {
            words: vec![0; (len as usize).div_ceil(64)],
            len,
        }
    }

    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, piece: u32) -> bool {
        if piece >= self.len {
            return false;
        }
        match self.words.get((piece / 64) as usize) {
            Some(word) => word & (1u64 << (piece % 64)) != 0,
            None => false,
        }
    }

    /// Sets the bit; returns the previous value. Out-of-range is ignored.
    pub fn set(&mut self, piece: u32) -> bool {
        let prev = self.get(piece);
        if piece < self.len
            && let Some(word) = self.words.get_mut((piece / 64) as usize)
        {
            *word |= 1u64 << (piece % 64);
        }
        prev
    }

    /// Clears the bit; returns the previous value. Out-of-range is ignored.
    pub fn clear(&mut self, piece: u32) -> bool {
        let prev = self.get(piece);
        if piece < self.len
            && let Some(word) = self.words.get_mut((piece / 64) as usize)
        {
            *word &= !(1u64 << (piece % 64));
        }
        prev
    }

    pub fn count_set(&self) -> u32 {
        self.words.iter().map(|w| w.count_ones()).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.count_set() == self.len
    }

    /// Number of consecutive set pieces starting at `from` (0 if `from`
    /// itself is missing or out of range). Used for buffered-ahead math.
    pub fn contiguous_from(&self, from: u32) -> u32 {
        let mut n = 0;
        while self.get(from.saturating_add(n)) {
            n += 1;
        }
        n
    }

    pub fn iter_set(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len).filter(|&p| self.get(p))
    }

    pub fn iter_missing(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len).filter(|&p| !self.get(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_clear_across_word_boundary() {
        let mut bm = PieceBitmap::new(130);
        assert_eq!(bm.len(), 130);
        assert!(!bm.get(0));
        assert!(!bm.set(0));
        assert!(bm.set(0), "second set reports previous value");
        assert!(!bm.set(63));
        assert!(!bm.set(64));
        assert!(!bm.set(129));
        assert_eq!(bm.count_set(), 4);
        assert!(bm.get(129));
        assert!(!bm.get(130), "out of range reads as missing");
        assert!(!bm.set(130), "out of range set is a no-op");
        assert_eq!(bm.count_set(), 4);
        assert!(bm.clear(64));
        assert!(!bm.get(64));
        assert_eq!(bm.count_set(), 3);
        assert_eq!(bm.iter_set().collect::<Vec<_>>(), vec![0, 63, 129]);
        assert_eq!(bm.iter_missing().count(), 127);
    }

    #[test]
    fn contiguous_from_stops_at_first_gap() {
        let mut bm = PieceBitmap::new(10);
        for p in [2, 3, 4, 6, 7] {
            bm.set(p);
        }
        assert_eq!(bm.contiguous_from(2), 3);
        assert_eq!(bm.contiguous_from(3), 2);
        assert_eq!(bm.contiguous_from(5), 0);
        assert_eq!(bm.contiguous_from(6), 2);
        assert_eq!(bm.contiguous_from(10), 0);
        assert!(!bm.is_complete());
        for p in 0..10 {
            bm.set(p);
        }
        assert!(bm.is_complete());
        assert_eq!(bm.contiguous_from(0), 10);
    }

    #[test]
    fn empty_bitmap() {
        let bm = PieceBitmap::new(0);
        assert!(bm.is_empty());
        assert!(bm.is_complete());
        assert_eq!(bm.count_set(), 0);
        assert_eq!(bm.contiguous_from(0), 0);
    }
}
