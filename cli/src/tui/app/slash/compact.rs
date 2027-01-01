//! `/compact` — compact the conversation context.

use super::super::context::ContextUsage;
use super::super::op::{CompactState, Operation};
use super::App;

/// The smallest context worth folding.
///
/// Below this the summary's own overhead outweighs the fold — compacting a
/// tiny context makes it bigger (the summary framing costs ~100+ tokens).
const MIN_COMPACT_TOKENS: u64 = 1024;

/// Ask the core to fold the history into a summary, unless there is too
/// little to fold.
///
/// The compaction is tracked like a turn: the working line shows its
/// progress, submits are held off, and Esc cancels it.
pub(super) fn run(app: &mut App, _args: &str) {
    if let Some(note) = refusal(app.context.as_ref().map(ContextUsage::tokens)) {
        app.note(note);
        return;
    }
    let sub_id = app.submitter.compact();
    app.op = Operation::Compact(CompactState::new(sub_id));
    app.note("· Compacting the context — esc cancels".to_string());
}

/// Why a context of `tokens` is not folded, if it is not: the core has
/// reported no context yet (no turn has settled), or it is under
/// [`MIN_COMPACT_TOKENS`].
///
/// The size is the CORE's own number (`TokenUsage`), the same signal that
/// drives auto-compaction — never re-derived from UI state, so the gate stays
/// right after `/clear`, mode respawns, and resumes.
fn refusal(tokens: Option<u64>) -> Option<String> {
    let Some(tokens) = tokens else {
        return Some("· Nothing to compact yet".to_string());
    };
    (tokens < MIN_COMPACT_TOKENS).then(|| {
        format!("· The context is too small to compact ({tokens} of {MIN_COMPACT_TOKENS} tokens)")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_only_with_enough_context() {
        assert_eq!(refusal(Some(5_000)), None);
        // No settled turn yet: the core has reported nothing to fold.
        assert!(refusal(None).unwrap().contains("Nothing to compact"));
    }

    /// Below the minimum the fold is refused.
    ///
    /// The summary's overhead would make the context bigger, not smaller.
    #[test]
    fn small_contexts_are_refused_with_the_size() {
        let note = refusal(Some(200)).unwrap();
        assert!(note.contains("too small") && note.contains("200 of"));
        // The boundary: exactly the minimum compacts.
        assert_eq!(refusal(Some(MIN_COMPACT_TOKENS)), None);
        assert!(refusal(Some(MIN_COMPACT_TOKENS - 1)).is_some());
    }
}
