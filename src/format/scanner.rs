use std::{ops::Range, sync::LazyLock};

use regex::Regex;

use super::{
    PlaceholderNamespace,
    restoration::{LiteralCodeRegion, literal_code_regions},
};

static CODE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```(\w*)\n?(.*?)```").unwrap());

#[derive(Debug)]
struct CodeRegion {
    range: Range<usize>,
    rendered: String,
}

#[derive(Debug)]
enum Candidate {
    Literal(LiteralCodeRegion),
    Fence(CodeRegion),
    Inline(CodeRegion),
}

impl Candidate {
    fn range(&self) -> &Range<usize> {
        match self {
            Self::Literal(region) => &region.range,
            Self::Fence(region) | Self::Inline(region) => &region.range,
        }
    }

    fn priority(&self) -> u8 {
        match self {
            Self::Fence(_) => 0,
            Self::Literal(_) => 1,
            Self::Inline(_) => 2,
        }
    }
}

#[derive(Default)]
pub(super) struct ScannedCode {
    pub(super) text: String,
    pub(super) inline_codes: Vec<String>,
    pub(super) code_blocks: Vec<String>,
    pub(super) literal_code_regions: Vec<String>,
}

fn fence_code_regions(text: &str) -> Vec<CodeRegion> {
    CODE_BLOCK_RE
        .captures_iter(text)
        .map(|captures| {
            let matched = captures.get(0).expect("whole fence match");
            let language = captures.get(1).expect("fence language").as_str();
            let code = captures.get(2).expect("fence code").as_str().trim();
            let rendered = if language.is_empty() {
                format!("<pre>{code}</pre>")
            } else {
                format!("<pre><code class=\"language-{language}\">{code}</code></pre>")
            };
            CodeRegion {
                range: matched.range(),
                rendered,
            }
        })
        .collect()
}

/// All possible inline ranges. The cursor scan later applies the same
/// leftmost, non-overlapping selection as the former inline regex.
fn inline_code_regions(text: &str) -> Vec<CodeRegion> {
    let backticks: Vec<usize> = text.match_indices('`').map(|(index, _)| index).collect();
    backticks
        .windows(2)
        .filter_map(|pair| {
            let start = pair[0];
            let close = pair[1];
            if close == start + 1 || text[start + 1..close].contains('\n') {
                return None;
            }
            let content = &text[start + 1..close];
            Some(CodeRegion {
                range: start..close + 1,
                rendered: format!("<code>{content}</code>"),
            })
        })
        .collect()
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn discard_fence_overlaps(inline: Vec<CodeRegion>, fences: &[CodeRegion]) -> Vec<CodeRegion> {
    let mut fence_index = 0;
    inline
        .into_iter()
        .filter(|candidate| {
            while fence_index < fences.len()
                && fences[fence_index].range.end <= candidate.range.start
            {
                fence_index += 1;
            }
            !fences
                .get(fence_index)
                .is_some_and(|fence| ranges_overlap(&candidate.range, &fence.range))
        })
        .collect()
}

fn code_candidates(text: &str) -> Vec<Candidate> {
    let fences = fence_code_regions(text);
    let inline = discard_fence_overlaps(inline_code_regions(text), &fences);
    let mut candidates: Vec<Candidate> = fences
        .into_iter()
        .map(Candidate::Fence)
        .chain(inline.into_iter().map(Candidate::Inline))
        .chain(
            literal_code_regions(text)
                .into_iter()
                .map(Candidate::Literal),
        )
        .collect();
    candidates.sort_unstable_by(|left, right| {
        let left_range = left.range();
        let right_range = right.range();
        left_range
            .start
            .cmp(&right_range.start)
            .then_with(|| left.priority().cmp(&right.priority()))
            .then_with(|| left_range.end.cmp(&right_range.end))
    });
    candidates
}

/// Assign every source byte to at most one code-region owner before any
/// placeholder can change backtick or newline pairing.
pub(super) fn scan_code_regions(text: &str, placeholders: &PlaceholderNamespace) -> ScannedCode {
    let mut scanned = ScannedCode::default();
    let mut cursor = 0;
    for candidate in code_candidates(text) {
        let range = candidate.range().clone();
        if range.start < cursor {
            continue;
        }
        scanned.text.push_str(&text[cursor..range.start]);
        match candidate {
            Candidate::Literal(region) => {
                let index = scanned.literal_code_regions.len();
                scanned.text.push_str(&placeholders.marker("LC", index));
                scanned.literal_code_regions.push(region.restored);
            }
            Candidate::Fence(region) => {
                let index = scanned.code_blocks.len();
                scanned.text.push_str(&placeholders.marker("CB", index));
                scanned.code_blocks.push(region.rendered);
            }
            Candidate::Inline(region) => {
                let index = scanned.inline_codes.len();
                scanned.text.push_str(&placeholders.marker("IC", index));
                scanned.inline_codes.push(region.rendered);
            }
        }
        cursor = range.end;
    }
    scanned.text.push_str(&text[cursor..]);
    scanned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_inline_ranges(text: &str) -> Vec<Range<usize>> {
        let mut cursor = 0;
        inline_code_regions(text)
            .into_iter()
            .filter_map(|region| {
                if region.range.start < cursor {
                    return None;
                }
                cursor = region.range.end;
                Some(region.range)
            })
            .collect()
    }

    #[test]
    fn inline_selection_matches_former_regex() {
        let regex = Regex::new(r"`([^`\n]+)`").expect("inline regex");
        for input in [
            "`a` `b`",
            "`a``b`",
            "`` `a` ``",
            "`a\n` `b`",
            "`é`",
            "``",
            "`a`\n`b`",
            "`a`b`c`",
        ] {
            let expected: Vec<Range<usize>> = regex
                .find_iter(input)
                .map(|matched| matched.range())
                .collect();
            assert_eq!(selected_inline_ranges(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn literal_ranges_use_utf8_byte_offsets() {
        let input = crate::format::escape_html("é<code>x</code>");
        let regions = literal_code_regions(&input);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].range, 2..input.len());
        assert_eq!(regions[0].restored, "<code>x</code>");
    }

    #[test]
    fn scan_handles_many_independent_conflicts() {
        let input = crate::format::escape_html(&"<code>foo`</code> `**y**`\n".repeat(2_000));
        let placeholders = PlaceholderNamespace::new(&input);
        let scanned = scan_code_regions(&input, &placeholders);
        assert_eq!(scanned.literal_code_regions.len(), 2_000);
        assert_eq!(scanned.inline_codes.len(), 2_000);
        assert!(scanned.code_blocks.is_empty());
    }
}
