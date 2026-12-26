use std::collections::HashMap;
use std::sync::Arc;

struct Node {
    data: Arc<[u8]>,
    pinned: bool,
    prev: Option<u32>,
    next: Option<u32>,
}

/// Outcome of [`PieceCache::insert`]. `evicted` lists pieces dropped to make
/// room so the owner can clear them from its bitmap — an evicted piece is
/// gone and must be re-requested if needed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertOutcome {
    Stored {
        evicted: Vec<u32>,
    },
    /// Single unpinned piece larger than the whole cap; never stored.
    RejectedOversize,
    /// Pinned bytes alone fill the cap; unpinned piece cannot be retained.
    RejectedNoRoom,
}

/// Byte-capped LRU cache of verified pieces.
///
/// Invariants:
/// - unpinned bytes are evicted least-recently-used first until the total
///   fits the cap;
/// - pinned pieces (head/tail of the file) are never evicted and may push
///   the total above the cap — correctness of demux probing beats the cap,
///   and head+tail are a bounded, configured number of pieces;
/// - `get` touches (marks most-recently-used), `peek` does not.
pub struct PieceCache {
    cap_bytes: u64,
    bytes: u64,
    map: HashMap<u32, Node>,
    lru: Option<u32>,
    mru: Option<u32>,
}

impl PieceCache {
    pub fn new(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            bytes: 0,
            map: HashMap::new(),
            lru: None,
            mru: None,
        }
    }

    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn contains(&self, piece: u32) -> bool {
        self.map.contains_key(&piece)
    }

    pub fn is_pinned(&self, piece: u32) -> bool {
        self.map.get(&piece).map(|n| n.pinned).unwrap_or(false)
    }

    pub fn pinned_bytes(&self) -> u64 {
        self.map
            .values()
            .filter(|n| n.pinned)
            .map(|n| n.data.len() as u64)
            .sum()
    }

    /// Returns the piece and marks it most-recently-used.
    pub fn get(&mut self, piece: u32) -> Option<Arc<[u8]>> {
        let data = self.map.get(&piece)?.data.clone();
        self.touch(piece);
        Some(data)
    }

    /// Returns the piece without affecting eviction order.
    pub fn peek(&self, piece: u32) -> Option<Arc<[u8]>> {
        self.map.get(&piece).map(|n| n.data.clone())
    }

    pub fn pin(&mut self, piece: u32) {
        if let Some(node) = self.map.get_mut(&piece) {
            node.pinned = true;
        }
    }

    pub fn unpin(&mut self, piece: u32) -> Vec<u32> {
        if let Some(node) = self.map.get_mut(&piece) {
            node.pinned = false;
        }
        self.evict_to_cap()
    }

    /// Inserts (or replaces) a piece as most-recently-used, evicting LRU
    /// unpinned pieces until the cap holds. Replacing keeps the stronger
    /// pin state (`pinned || was_pinned`).
    pub fn insert(&mut self, piece: u32, data: Arc<[u8]>, pinned: bool) -> InsertOutcome {
        let size = data.len() as u64;
        if !pinned && size > self.cap_bytes {
            return InsertOutcome::RejectedOversize;
        }
        let was_pinned = self.is_pinned(piece);
        if self.map.contains_key(&piece) {
            self.remove_node(piece);
        }
        let pinned = pinned || was_pinned;
        self.map.insert(
            piece,
            Node {
                data,
                pinned,
                prev: self.mru,
                next: None,
            },
        );
        if let Some(mru) = self.mru {
            if let Some(node) = self.map.get_mut(&mru) {
                node.next = Some(piece);
            }
        } else {
            self.lru = Some(piece);
        }
        self.mru = Some(piece);
        self.bytes = self.bytes.saturating_add(size);

        let evicted = self.evict_to_cap_except(piece);
        if !pinned && self.bytes > self.cap_bytes {
            // Pinned bytes alone exceed the cap: this piece cannot be kept.
            self.remove_node(piece);
            return InsertOutcome::RejectedNoRoom;
        }
        InsertOutcome::Stored { evicted }
    }

    pub fn remove(&mut self, piece: u32) -> Option<Arc<[u8]>> {
        self.remove_node(piece)
    }

    fn remove_node(&mut self, piece: u32) -> Option<Arc<[u8]>> {
        let node = self.map.remove(&piece)?;
        self.bytes = self.bytes.saturating_sub(node.data.len() as u64);
        match node.prev {
            Some(prev) => {
                if let Some(n) = self.map.get_mut(&prev) {
                    n.next = node.next;
                }
            }
            None => self.lru = node.next,
        }
        match node.next {
            Some(next) => {
                if let Some(n) = self.map.get_mut(&next) {
                    n.prev = node.prev;
                }
            }
            None => self.mru = node.prev,
        }
        Some(node.data)
    }

    fn touch(&mut self, piece: u32) {
        if self.mru == Some(piece) {
            return;
        }
        let Some(node) = self.map.get(&piece) else {
            return;
        };
        let (prev, next) = (node.prev, node.next);
        match prev {
            Some(p) => {
                if let Some(n) = self.map.get_mut(&p) {
                    n.next = next;
                }
            }
            None => self.lru = next,
        }
        if let Some(nx) = next
            && let Some(n) = self.map.get_mut(&nx)
        {
            n.prev = prev;
        }
        if let Some(mru) = self.mru
            && let Some(n) = self.map.get_mut(&mru)
        {
            n.next = Some(piece);
        }
        if let Some(n) = self.map.get_mut(&piece) {
            n.prev = self.mru;
            n.next = None;
        }
        self.mru = Some(piece);
    }

    fn evict_to_cap(&mut self) -> Vec<u32> {
        self.evict_to_cap_except(u32::MAX)
    }

    fn evict_to_cap_except(&mut self, keep: u32) -> Vec<u32> {
        let mut evicted = Vec::new();
        while self.bytes > self.cap_bytes {
            // Walk from LRU end for the first evictable piece.
            let mut cursor = self.lru;
            let mut victim = None;
            while let Some(p) = cursor {
                match self.map.get(&p) {
                    Some(node) if !node.pinned && p != keep => {
                        victim = Some(p);
                        break;
                    }
                    Some(node) => cursor = node.next,
                    None => break,
                }
            }
            let Some(victim) = victim else { break };
            self.remove_node(victim);
            evicted.push(victim);
        }
        evicted
    }

    /// Pieces from least- to most-recently-used; exposed for tests/debug.
    pub fn lru_order(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.map.len());
        let mut cursor = self.lru;
        while let Some(p) = cursor {
            out.push(p);
            cursor = self.map.get(&p).and_then(|n| n.next);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize) -> Arc<[u8]> {
        Arc::from(vec![7u8; n])
    }

    #[test]
    fn evicts_lru_until_cap_holds() {
        let mut c = PieceCache::new(300);
        assert_eq!(
            c.insert(0, data(100), false),
            InsertOutcome::Stored { evicted: vec![] }
        );
        c.insert(1, data(100), false);
        c.insert(2, data(100), false);
        assert_eq!(c.bytes(), 300);
        // Touch 0 -> order 1,2,0 ; inserting 3 evicts 1 (LRU), not 0.
        assert!(c.get(0).is_some());
        assert_eq!(c.lru_order(), vec![1, 2, 0]);
        assert_eq!(
            c.insert(3, data(100), false),
            InsertOutcome::Stored { evicted: vec![1] }
        );
        assert!(!c.contains(1));
        assert_eq!(c.bytes(), 300);
        assert_eq!(c.lru_order(), vec![2, 0, 3]);
    }

    #[test]
    fn peek_does_not_touch() {
        let mut c = PieceCache::new(200);
        c.insert(0, data(100), false);
        c.insert(1, data(100), false);
        assert!(c.peek(0).is_some());
        assert_eq!(c.lru_order(), vec![0, 1]);
        assert_eq!(
            c.insert(2, data(100), false),
            InsertOutcome::Stored { evicted: vec![0] }
        );
    }

    #[test]
    fn pinned_survives_and_may_exceed_cap() {
        let mut c = PieceCache::new(250);
        c.insert(0, data(100), true); // head, pinned
        c.insert(9, data(100), true); // tail, pinned
        c.insert(1, data(100), false);
        // 300 > 250: only unpinned 1 can go.
        assert!(!c.contains(1));
        assert!(c.contains(0) && c.contains(9));
        assert_eq!(c.bytes(), 200);
        // Another pinned piece pushes past the cap and is still kept.
        assert_eq!(
            c.insert(8, data(100), true),
            InsertOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(c.bytes(), 300);
        assert_eq!(c.pinned_bytes(), 300);
        // Now an unpinned piece has no room at all.
        assert_eq!(c.insert(2, data(10), false), InsertOutcome::RejectedNoRoom);
        assert!(!c.contains(2));
        // Unpinning re-applies the cap immediately.
        let evicted = c.unpin(0);
        assert_eq!(evicted, vec![0]);
        assert_eq!(c.bytes(), 200);
    }

    #[test]
    fn oversize_unpinned_rejected_oversize_pinned_kept() {
        let mut c = PieceCache::new(100);
        assert_eq!(
            c.insert(0, data(101), false),
            InsertOutcome::RejectedOversize
        );
        assert!(c.is_empty());
        assert_eq!(
            c.insert(0, data(101), true),
            InsertOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(c.bytes(), 101);
    }

    #[test]
    fn replace_updates_bytes_and_keeps_pin() {
        let mut c = PieceCache::new(1000);
        c.insert(0, data(100), true);
        c.insert(1, data(100), false);
        assert_eq!(
            c.insert(0, data(40), false),
            InsertOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(c.bytes(), 140);
        assert!(c.is_pinned(0), "replace must not drop the pin");
        assert_eq!(c.lru_order(), vec![1, 0], "replace marks MRU");
        assert_eq!(c.peek(0).map(|d| d.len()), Some(40));
    }

    #[test]
    fn remove_middle_and_ends_keeps_list_consistent() {
        let mut c = PieceCache::new(10_000);
        for p in 0..5 {
            c.insert(p, data(10), false);
        }
        assert!(c.remove(2).is_some());
        assert_eq!(c.lru_order(), vec![0, 1, 3, 4]);
        assert!(c.remove(0).is_some());
        assert!(c.remove(4).is_some());
        assert_eq!(c.lru_order(), vec![1, 3]);
        assert_eq!(c.bytes(), 20);
        assert!(c.remove(99).is_none());
        // Insert after removals appends at MRU.
        c.insert(7, data(10), false);
        assert_eq!(c.lru_order(), vec![1, 3, 7]);
    }
}
