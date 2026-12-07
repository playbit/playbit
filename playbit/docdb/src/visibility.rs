//! A hide covers a half-open interval in the retained byte sequence. Keep each
//! interval separately so undo can lift one overlapping hide at a time.
use super::read_u32;
use std::io::{Error, Read, Result, Write};
use std::ops::Range;

#[derive(Default, Clone)]
pub(super) struct Visibility {
    spans: Vec<Range<u32>>, // Sorted by start, including coincident hides.
    gaps: Vec<Gap>,         // Disjoint union of spans, with prefix sums.
}

#[derive(Clone)]
struct Gap {
    start: u32,
    end: u32,
    visible_start: u32,
}

impl Visibility {
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    // Bound work for the staged inspector without charging a full scan for
    // tail appends or for projecting a formatting range through the index.
    pub fn replay_work(&self, m: super::Modification) -> usize {
        use super::ModKind;
        let scan = match m.kind {
            ModKind::Insert => self.gaps.last().is_some_and(|gap| m.offset < gap.end),
            ModKind::Hide => self.spans.last().is_some_and(|span| m.offset < span.start),
            ModKind::Show | ModKind::Remove => true,
            _ => false,
        };
        let lookup =
            (usize::BITS - self.gaps.len().leading_zeros()) as usize * 2 * size_of::<Gap>();
        lookup
            + if scan {
                self.spans.len() * 2 * (size_of::<Range<u32>>() + size_of::<Gap>())
            } else {
                0
            }
    }

    pub fn serialize(&self, write: &mut impl Write) -> Result<()> {
        write.write_all(&u32::try_from(self.spans.len()).expect("too many hides").to_le_bytes())?;
        for span in &self.spans {
            write.write_all(&span.start.to_le_bytes())?;
            write.write_all(&span.end.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn deserialize(read: &mut impl Read, len: u32) -> Result<Self> {
        let mut hidden = Self::default();
        for _ in 0..read_u32(read)? {
            let span = read_u32(read)?..read_u32(read)?;
            if span.is_empty()
                || span.end > len
                || hidden.spans.last().is_some_and(|s| s.start > span.start)
            {
                return Err(Error::other("Invalid snapshot hide interval"));
            }
            hidden.spans.push(span);
        }
        hidden.rebuild();
        Ok(hidden)
    }

    pub fn hide(&mut self, span: Range<u32>) {
        if self.spans.last().is_none_or(|last| last.start <= span.start) {
            Self::append_gap(&mut self.gaps, &span);
            self.spans.push(span);
        } else {
            let index = self.spans.partition_point(|s| s.start < span.start);
            self.spans.insert(index, span);
            self.rebuild();
        }
    }

    pub fn show(&mut self, span: Range<u32>) -> Result<()> {
        let index = self
            .spans
            .iter()
            .position(|s| *s == span)
            .ok_or_else(|| Error::other("Missing hide for undo"))?;
        self.spans.remove(index);
        self.rebuild();
        Ok(())
    }

    pub fn insert(&mut self, offset: u32, count: u32) {
        if self.gaps.last().is_none_or(|gap| offset >= gap.end) {
            return;
        }
        for span in &mut self.spans {
            after_insert(&mut span.start, &mut span.end, offset, count);
        }
        self.rebuild();
    }

    pub fn legacy_remove(&mut self, m: super::Modification) {
        if self.is_empty() {
            return;
        }
        self.spans.retain_mut(|span| {
            let mut count = span.end - span.start;
            if !super::fix_against_remove(&mut span.start, &mut count, m) {
                return false;
            }
            span.end = span.start + count;
            true
        });
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.gaps.clear();
        for span in &self.spans {
            Self::append_gap(&mut self.gaps, span);
        }
    }

    fn append_gap(gaps: &mut Vec<Gap>, span: &Range<u32>) {
        let visible_start = if let Some(last) = gaps.last_mut() {
            if span.start <= last.end {
                last.end = last.end.max(span.end);
                return;
            }
            last.visible_start + (span.start - last.end)
        } else {
            span.start
        };
        gaps.push(Gap { start: span.start, end: span.end, visible_start });
    }

    pub fn visible(&self, offset: u32) -> u32 {
        let i = self.gaps.partition_point(|gap| gap.start < offset);
        if i == 0 {
            offset
        } else {
            let gap = &self.gaps[i - 1];
            gap.visible_start + offset.saturating_sub(gap.end)
        }
    }

    // A new edit at a collapsed gap goes after all its hidden bytes.
    pub fn physical(&self, visible: u32) -> u32 {
        let i = self.gaps.partition_point(|gap| gap.visible_start <= visible);
        if i == 0 {
            visible
        } else {
            let gap = &self.gaps[i - 1];
            gap.end.checked_add(visible - gap.visible_start).expect("physical offset fits")
        }
    }

    pub fn hidden_runs(&self) -> impl Iterator<Item = Range<u32>> + '_ {
        self.gaps.iter().map(|gap| gap.start..gap.end)
    }

    pub fn for_visible(&self, range: Range<u32>, mut visit: impl FnMut(Range<u32>)) {
        let mut start = range.start;
        let i = self.gaps.partition_point(|gap| gap.end <= start);
        for gap in &self.gaps[i..] {
            if gap.start >= range.end {
                break;
            }
            if start < gap.start {
                visit(start..gap.start);
            }
            start = gap.end.min(range.end);
        }
        if start < range.end {
            visit(start..range.end);
        }
    }
}

// Inserts at either boundary survive. An insertion strictly inside inherits
// the hide. Stored hides and rebased Hide/Show operations use this same rule.
pub(super) fn after_insert(start: &mut u32, end: &mut u32, offset: u32, count: u32) {
    if offset <= *start {
        *start += count;
    }
    if offset < *end {
        *end += count;
    }
}
