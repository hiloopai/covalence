//! Bounded prefix and suffix patches for Wikipedia text.

/// Find common prefix and suffix lengths and the middle bytes to insert.
pub fn parts<'a>(base: &[u8], target: &'a [u8]) -> (usize, usize, &'a [u8]) {
    let prefix = base.iter().zip(target).take_while(|(a, b)| a == b).count();
    let suffix = base[prefix..]
        .iter()
        .rev()
        .zip(target[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (prefix, suffix, &target[prefix..target.len() - suffix])
}

/// Apply a single splice, rejecting overlapping or impossible ranges.
pub fn apply(base: &[u8], prefix: usize, suffix: usize, middle: &[u8]) -> Option<Vec<u8>> {
    let tail = base.len().checked_sub(suffix)?;
    let head = base.get(..prefix).filter(|_| prefix <= tail)?;
    let size = prefix.checked_add(suffix)?.checked_add(middle.len())?;
    let mut output = Vec::new();
    output.try_reserve_exact(size).ok()?;
    output.extend_from_slice(head);
    output.extend_from_slice(middle);
    output.extend_from_slice(&base[tail..]);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::{apply, parts};

    #[test]
    fn patch_roundtrips_bytes() {
        for (base, target) in [
            (&b"abc"[..], &b"abc"[..]),
            (b"abc", b"ab\x00\xffc"),
            (b"abcabc", b"abc"),
            (b"abc", b"abcabc"),
            (b"left old right", b"left new right"),
            (b"old", b"new"),
            (b"", b"new"),
            (b"old", b""),
        ] {
            let (prefix, suffix, middle) = parts(base, target);
            assert_eq!(apply(base, prefix, suffix, middle).unwrap(), target);
        }
    }

    #[test]
    fn patch_rejects_overlapping_and_out_of_bounds_ranges() {
        assert!(apply(b"abc", 2, 2, b"").is_none());
        assert!(apply(b"abc", 4, 0, b"").is_none());
        assert!(apply(b"abc", 0, usize::MAX, b"").is_none());
    }
}
