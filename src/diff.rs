use similar::{Algorithm, TextDiff};
use std::time::{Duration, Instant};

/// A text patch selected from multiple algorithms without allowing the UI to stall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenDiff {
    pub algorithm: Algorithm,
    pub patch: String,
}

/// Select the smallest unified patch found within `budget`.
///
/// Myers is generally a good default; patience often produces a much clearer patch
/// when code has moved. Both obey their configured timeouts. The caller retains its
/// existing Git patch when this returns `None`.
pub fn smallest_unified_diff(
    old: &str,
    new: &str,
    old_name: &str,
    new_name: &str,
    context_lines: usize,
    budget: Duration,
) -> Option<ChosenDiff> {
    const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
    if budget.is_zero()
        || old.len().saturating_add(new.len()) > MAX_TEXT_BYTES
        || old.contains('\0')
        || new.contains('\0')
    {
        return None;
    }
    let started = Instant::now();
    let algorithms = [Algorithm::Myers, Algorithm::Patience];
    let mut best: Option<ChosenDiff> = None;
    for (index, algorithm) in algorithms.into_iter().enumerate() {
        let elapsed = started.elapsed();
        if elapsed >= budget {
            break;
        }
        let remaining = budget.saturating_sub(elapsed);
        let slots_left = algorithms.len() - index;
        let timeout = remaining
            .checked_div(slots_left as u32)
            .unwrap_or(remaining);
        let diff = TextDiff::configure()
            .algorithm(algorithm)
            .timeout(timeout)
            .diff_lines(old, new);
        let patch = diff
            .unified_diff()
            .context_radius(context_lines)
            .header(old_name, new_name)
            .to_string();
        let candidate = ChosenDiff { algorithm, patch };
        if best
            .as_ref()
            .is_none_or(|current| candidate.patch.len() < current.patch.len())
        {
            best = Some(candidate);
        }
    }
    best.filter(|chosen| !chosen.patch.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_a_patch_with_file_headers() {
        let chosen = smallest_unified_diff(
            "one\ntwo\n",
            "one\nthree\n",
            "a/file.rs",
            "b/file.rs",
            3,
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(chosen.patch.starts_with("--- a/file.rs\n+++ b/file.rs\n"));
        assert!(chosen.patch.contains("-two\n+three\n"));
    }

    #[test]
    fn refuses_a_zero_budget() {
        assert_eq!(
            smallest_unified_diff("a", "b", "a", "b", 3, Duration::ZERO),
            None
        );
    }
}
