//! Finding text in the History pane's diff: every changed or context line holding the query.

use std::ops::Range;

use rune_kit::diff::{DiffState, LineKind, LineRef, Mark, Side};
use rune_kit::search::Fold;

/// Where the query is in one line of the diff.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct Hit {
    pub file: usize,
    pub at: LineRef,
    pub range: Range<usize>,
}

pub(in crate::ui) fn hits(diff: &DiffState, query: &str) -> Vec<Hit> {
    if query.is_empty() {
        return Vec::new();
    }
    let fold = Fold::default();
    let mut found = Vec::new();
    for (file, changes) in diff.files().iter().enumerate() {
        for hunk in &changes.hunks {
            for line in &hunk.lines {
                let at = match (line.kind, line.old, line.new) {
                    (LineKind::Removed, Some(old), _) => LineRef::new(Side::Old, old),
                    (_, _, Some(new)) => LineRef::new(Side::New, new),
                    _ => continue,
                };
                found.extend(fold.find(&line.text, query).into_iter().map(|range| Hit {
                    file,
                    at,
                    range,
                }));
            }
        }
    }
    found
}

pub(in crate::ui) fn marks(
    hits: &[Hit],
    active: Option<usize>,
    file: usize,
    at: LineRef,
) -> Vec<(Range<usize>, Mark)> {
    hits.iter()
        .enumerate()
        .filter(|(_, hit)| hit.file == file && hit.at == at)
        .map(|(i, hit)| {
            let mark = if Some(i) == active {
                Mark::Active
            } else {
                Mark::Match
            };
            (hit.range.clone(), mark)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use rune_kit::diff::{DiffState, LineRef, Mark, Side, parse};

    use crate::ui::history_find::{hits, marks};

    const PATCH: &str = "\
diff --git a/workflow.star b/workflow.star
--- a/workflow.star
+++ b/workflow.star
@@ -1,3 +1,3 @@
 draft = agent(name = \"draft\")
-shape = command(name = \"shape\", max_fanout = 4)
+shape = command(name = \"shape\", over = each(draft.items, max = 4))
 polish = agent(name = \"Polish\", after = [shape])
";

    fn diff() -> DiffState {
        DiffState::new(parse(PATCH))
    }

    #[test]
    fn every_side_of_a_change_and_its_context_is_searched_whatever_the_case() {
        let found = hits(&diff(), "shape");
        let places: Vec<(Side, u32)> = found.iter().map(|hit| (hit.at.side, hit.at.line)).collect();
        assert_eq!(
            places,
            [
                (Side::Old, 2),
                (Side::Old, 2),
                (Side::New, 2),
                (Side::New, 2),
                (Side::New, 3),
            ],
            "{found:?}"
        );
        assert_eq!(hits(&diff(), "POLISH").len(), 2, "matched without case");
        assert!(hits(&diff(), "").is_empty());
        assert!(hits(&diff(), "nowhere").is_empty());
    }

    #[test]
    fn a_line_marks_its_own_hits_with_the_active_one_set_apart() {
        let found = hits(&diff(), "shape");
        let new_two = LineRef::new(Side::New, 2);
        let line = marks(&found, Some(3), 0, new_two);
        assert_eq!(
            line.iter().map(|(_, mark)| *mark).collect::<Vec<_>>(),
            [Mark::Match, Mark::Active]
        );
        let text = "shape = command(name = \"shape\", over = each(draft.items, max = 4))";
        assert!(
            line.iter()
                .all(|(range, _)| &text[range.clone()] == "shape")
        );
        assert!(
            marks(&found, None, 1, new_two).is_empty(),
            "another file has none"
        );
        assert!(marks(&found, None, 0, LineRef::new(Side::New, 1)).is_empty());
    }
}
