//! ELF64 dynamic-table checks shared by the fixture linker and container
//! inspection. Callers keep their own tag policy, limits and error mapping.

/// Walk 16-byte `(tag, value)` records up to DT_NULL. `visit` sees every record
/// through the terminator, before the terminator's value is checked. Later
/// records must be zero padding. A nonzero terminator value, nonzero padding or
/// a missing terminator returns `invalid`. Trailing partial records are ignored;
/// callers check the table size first. O(n) time for n records, no allocation.
pub(crate) fn walk_records<E: Copy>(
    bytes: &[u8],
    invalid: E,
    mut visit: impl FnMut(u64, u64) -> Result<(), E>,
) -> Result<(), E> {
    let mut terminated = false;
    for record in bytes.as_chunks::<16>().0 {
        let (tag, value) = record.split_at(8);
        let tag = u64::from_le_bytes(tag.try_into().expect("16-byte record"));
        let value = u64::from_le_bytes(value.try_into().expect("16-byte record"));
        if terminated {
            if tag != 0 || value != 0 {
                return Err(invalid);
            }
            continue;
        }
        visit(tag, value)?;
        if tag == 0 {
            if value != 0 {
                return Err(invalid);
            }
            terminated = true;
        }
    }
    if terminated { Ok(()) } else { Err(invalid) }
}

/// DT_HASH bucket and chain words, after the 8-byte nbucket/nchain header, must
/// all index the `nchain` symbol table. Chains are never traversed. O(words).
pub(crate) fn hash_words_valid(words: &[u8], nchain: u64) -> bool {
    words
        .as_chunks::<4>()
        .0
        .iter()
        .all(|word| u64::from(u32::from_le_bytes(*word)) < nchain)
}

/// Sort by 8-byte destination and report whether none overlap. The end is
/// checked, so a destination ending past u64::MAX counts as overlapping.
/// O(n log n) time, in place.
pub(crate) fn sort_disjoint_words<T>(items: &mut [T], target: impl Fn(&T) -> u64) -> bool {
    items.sort_unstable_by_key(&target);
    !items.windows(2).any(|pair| {
        target(&pair[0])
            .checked_add(8)
            .is_none_or(|end| end > target(&pair[1]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(records: &[(u64, u64)]) -> Vec<u8> {
        records
            .iter()
            .flat_map(|(t, v)| t.to_le_bytes().into_iter().chain(v.to_le_bytes()))
            .collect()
    }
    fn walk(records: &[(u64, u64)]) -> Result<Vec<(u64, u64)>, ()> {
        let mut seen = Vec::new();
        walk_records(&table(records), (), |t, v| {
            seen.push((t, v));
            Ok(())
        })?;
        Ok(seen)
    }

    #[test]
    fn walk_visits_through_terminator_and_requires_zero_padding() {
        assert_eq!(walk(&[(5, 1), (0, 0), (0, 0)]), Ok(vec![(5, 1), (0, 0)]));
        assert_eq!(walk(&[(0, 0)]), Ok(vec![(0, 0)]));
        for bad in [
            &[(5, 1)][..],
            &[],
            &[(0, 1)],
            &[(0, 0), (5, 0)],
            &[(0, 0), (0, 1)],
        ] {
            assert_eq!(walk(bad), Err(()), "{bad:?}");
        }
        // A visitor error stops the walk before the terminator's value check.
        let r = walk_records(&table(&[(0, 1)]), 1, |_, _| Err(2));
        assert_eq!(r, Err(2));
    }

    #[test]
    fn hash_words_are_strictly_below_nchain() {
        let words: Vec<u8> = [0u32, 2, 1].iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(hash_words_valid(&words, 3));
        assert!(!hash_words_valid(&words, 2));
        assert!(hash_words_valid(&[], 1));
    }

    #[test]
    fn word_destinations_sort_and_reject_overlap_and_end_overflow() {
        let mut ok = [16u64, 0, 8];
        assert!(sort_disjoint_words(&mut ok, |&t| t));
        assert_eq!(ok, [0, 8, 16]);
        assert!(!sort_disjoint_words(&mut [7u64, 0], |&t| t));
        assert!(!sort_disjoint_words(&mut [4u64, 4], |&t| t));
        assert!(!sort_disjoint_words(&mut [u64::MAX - 7, u64::MAX], |&t| t));
        assert!(sort_disjoint_words(
            &mut [u64::MAX - 15, u64::MAX - 7],
            |&t| t
        ));
        assert!(sort_disjoint_words::<u64>(&mut [], |&t| t));
    }
}
