//! Slice scanning helpers shared by parsers and format checks.

/// Find the first index where `needle` occurs in `haystack`.
///
/// Returns `None` when `needle` does not occur, and `Some(0)` for an empty
/// needle.
pub fn find_subslice<T: PartialEq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Get the slice between the first two occurrences of `needle`.
///
/// Returns `None` when `needle` occurs fewer than twice. An empty needle
/// yields an empty slice.
pub fn between_subslice<'a, T: PartialEq>(haystack: &'a [T], needle: &[T]) -> Option<&'a [T]> {
    let start = find_subslice(haystack, needle)? + needle.len();
    let end = find_subslice(&haystack[start..], needle)?;
    Some(&haystack[start..start + end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_subslice_reports_the_first_match() {
        assert_eq!(find_subslice(b"abcabc", b"bc"), Some(1));
        assert_eq!(find_subslice(b"abc", b"z"), None);
        assert_eq!(find_subslice(b"abc", b""), Some(0));
    }

    #[test]
    fn between_subslice_ignores_text_outside_the_marks() {
        let dump = b"banner<MARK>payload\n<MARK>logout";
        assert_eq!(between_subslice(dump, b"<MARK>"), Some(&b"payload\n"[..]));
    }

    #[test]
    fn between_subslice_needs_two_marks() {
        assert_eq!(between_subslice(b"<MARK>payload", b"<MARK>"), None);
        assert_eq!(between_subslice(b"payload", b"<MARK>"), None);
    }

    #[test]
    fn subslice_helpers_accept_non_byte_elements() {
        let haystack = ["start", "open", "payload", "close", "open", "tail"];

        assert_eq!(find_subslice(&haystack, &["open", "payload"]), Some(1));
        assert_eq!(
            between_subslice(&haystack, &["open"]),
            Some(&["payload", "close"][..])
        );
    }
}
