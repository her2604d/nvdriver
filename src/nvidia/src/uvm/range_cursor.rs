//! First-match range lookup for sequential prefetch over an immutable snapshot.
//! Unlike a last-range cache alone, this preserves earlier-slot precedence
//! even when eligible ranges overlap or are out of address order.
pub struct RangeCursor<'a, T, F> {
    records: &'a [T],
    bounds: F,
    cached: Option<(usize, u64, u64)>,
}

impl<'a, T, F: Fn(&T) -> Option<(u64, u64)>> RangeCursor<'a, T, F> {
    pub fn new(records: &'a [T], bounds: F) -> Self {
        Self {
            records,
            bounds,
            cached: None,
        }
    }

    #[inline]
    pub fn find(&mut self, address: u64) -> Option<&'a T> {
        if let Some((index, start, end)) = self.cached {
            if address >= start && address < end {
                return self.records.get(index);
            }
        }
        self.cached = None;
        let mut next_earlier = u64::MAX;
        for (index, record) in self.records.iter().enumerate() {
            let Some((start, end)) = (self.bounds)(record) else {
                continue;
            };
            if start >= end {
                continue;
            }
            if address >= start && address < end {
                self.cached = Some((index, address, end.min(next_earlier)));
                return Some(record);
            }
            if start > address {
                next_earlier = next_earlier.min(start);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_first_match_across_overlap_holes_and_backward_queries() {
        let records = [
            (5, 9, true),
            (15, 20, true),
            (0, 25, true),
            (0, 30, false),
            (29, 29, true),
            (u64::MAX - 3, u64::MAX, true),
        ];
        let bounds = |r: &(u64, u64, bool)| r.2.then_some((r.0, r.1));
        let mut cursor = RangeCursor::new(&records, bounds);
        for va in
            (0..35)
                .chain((0..35).rev())
                .chain([u64::MAX - 4, u64::MAX - 3, u64::MAX - 1, u64::MAX])
        {
            assert_eq!(
                cursor.find(va),
                records.iter().find(|r| r.2 && va >= r.0 && va < r.1)
            );
        }
        assert_eq!(RangeCursor::new(&records[..0], bounds).find(0), None);
    }

    #[test]
    fn sequential_walk_matches_linear_lookup_for_many_unsorted_tables() {
        let mut seed = 7u64;
        for _ in 0..512 {
            let records: [(u64, u64, bool); 32] = core::array::from_fn(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let a = (seed >> 32) % 128;
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (a, a + ((seed >> 32) % 32), seed & 1 != 0)
            });
            let mut cursor = RangeCursor::new(&records, |r| r.2.then_some((r.0, r.1)));
            for va in 0..160 {
                assert_eq!(
                    cursor.find(va),
                    records.iter().find(|r| r.2 && va >= r.0 && va < r.1)
                );
            }
        }
    }
}
