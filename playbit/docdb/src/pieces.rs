//! Sources for physical sequence positions. Inserted bytes are already owned
//! by the history group. Only hidden, snapshot-only bytes need a payload here.
use super::{ModGroup, Visibility, read_u32};
use std::io::{Error, Read, Result, Write};
use std::ops::Range;

#[derive(Default)]
pub(super) struct Pieces(Vec<Piece>);

struct Piece {
    end: u32,
    source: Source,
}

enum Source {
    Insert { group: usize, offset: usize },
    Snapshot,
    Fragment(Vec<u8>),
}

impl Pieces {
    pub fn len(&self) -> u32 {
        self.0.last().map_or(0, |p| p.end)
    }

    pub fn baseline(len: u32) -> Self {
        if len == 0 {
            Self::default()
        } else {
            Self(vec![Piece { end: len, source: Source::Snapshot }])
        }
    }

    fn index(&self, at: u32) -> usize {
        self.0.partition_point(|p| p.end <= at)
    }

    fn start(&self, index: usize) -> u32 {
        if index == 0 { 0 } else { self.0[index - 1].end }
    }

    fn split(&mut self, at: u32) -> usize {
        let i = self.index(at);
        let start = self.start(i);
        if at == start {
            return i;
        }
        let p = &mut self.0[i];
        let delta = (at - start) as usize;
        let right = match &mut p.source {
            Source::Insert { group, offset } => {
                Source::Insert { group: *group, offset: *offset + delta }
            }
            Source::Snapshot => Source::Snapshot,
            Source::Fragment(bytes) => {
                let right = bytes.split_off(delta);
                bytes.shrink_to_fit();
                Source::Fragment(right)
            }
        };
        let end = std::mem::replace(&mut p.end, at);
        self.0.insert(i + 1, Piece { end, source: right });
        i + 1
    }

    // A visibility change only needs a new source boundary where it transfers
    // ownership of legacy bytes between the visible buffer and a fragment.
    fn split_legacy(&mut self, at: u32, revealing: bool) {
        let i = self.index(at);
        if let Some(p) = self.0.get(i)
            && ((revealing && matches!(p.source, Source::Fragment(_)))
                || (!revealing && matches!(p.source, Source::Snapshot)))
        {
            self.split(at);
        }
    }

    pub fn insert(&mut self, at: u32, count: u32, group: usize, offset: usize) {
        if count == 0 {
            return;
        }
        let i = if at == self.len() { self.0.len() } else { self.split(at) };
        for p in &mut self.0[i..] {
            p.end += count;
        }
        self.0.insert(i, Piece { end: at + count, source: Source::Insert { group, offset } });
    }

    pub fn remove(&mut self, span: Range<u32>) {
        let i = self.split(span.start);
        let j = self.split(span.end);
        self.0.drain(i..j);
        for p in &mut self.0[i..] {
            p.end -= span.end - span.start;
        }
    }

    pub fn replay_work(&self, span: Range<u32>, shifts_tail: bool) -> usize {
        let first = self.index(span.start);
        let last = if shifts_tail { self.0.len() } else { self.index(span.end) };
        (last - first + 1) * size_of::<Piece>()
    }

    pub fn hide(&mut self, span: Range<u32>, hidden: &Visibility, data: &[u8]) {
        self.split_legacy(span.start, false);
        self.split_legacy(span.end, false);
        let i = self.index(span.start);
        let mut start = self.start(i);
        for p in &mut self.0[i..] {
            if start >= span.end {
                break;
            }
            if matches!(p.source, Source::Snapshot) {
                let offset = hidden.visible(start) as usize;
                p.source =
                    Source::Fragment(data[offset..offset + (p.end - start) as usize].to_vec());
            }
            start = p.end;
        }
    }

    pub fn reveal(
        &mut self,
        span: Range<u32>,
        history: &[ModGroup],
        current: &[u8],
        out: &mut Vec<u8>,
    ) {
        self.split_legacy(span.start, true);
        self.split_legacy(span.end, true);
        let i = self.index(span.start);
        let mut start = self.start(i);
        for p in &mut self.0[i..] {
            if start >= span.end {
                break;
            }
            match &p.source {
                Source::Insert { group, offset } => {
                    let data =
                        if *group == history.len() { current } else { &history[*group].data };
                    let lo = offset + (span.start.saturating_sub(start)) as usize;
                    let hi = offset + (p.end.min(span.end) - start) as usize;
                    out.extend_from_slice(&data[lo..hi]);
                }
                Source::Fragment(bytes) => {
                    out.extend_from_slice(bytes);
                    p.source = Source::Snapshot;
                }
                Source::Snapshot => unreachable!("hidden legacy bytes have a fragment"),
            }
            start = p.end;
        }
    }

    pub fn serialize(&self, write: &mut impl Write) -> Result<()> {
        write.write_all(&(self.0.len() as u32).to_le_bytes())?;
        for p in &self.0 {
            write.write_all(&p.end.to_le_bytes())?;
            match &p.source {
                Source::Insert { group, offset } => {
                    write.write_all(&[0])?;
                    for n in [group, offset] {
                        write.write_all(&u32::try_from(*n).map_err(Error::other)?.to_le_bytes())?;
                    }
                }
                Source::Snapshot => write.write_all(&[1])?,
                Source::Fragment(bytes) => {
                    write.write_all(&[2])?;
                    write.write_all(bytes)?;
                }
            }
        }
        Ok(())
    }

    pub fn deserialize(
        read: &mut impl Read,
        hidden: &Visibility,
        physical_len: u32,
    ) -> Result<Self> {
        let mut pieces = Self::default();
        for _ in 0..read_u32(read)? {
            let start = pieces.len();
            let end = read_u32(read)?;
            if end <= start || end > physical_len {
                return Err(Error::other("Invalid snapshot piece boundary"));
            }
            let mut tag = [0];
            read.read_exact(&mut tag)?;
            let visible = hidden.visible(end) - hidden.visible(start);
            let source = match tag[0] {
                0 => Source::Insert {
                    group: read_u32(read)? as usize,
                    offset: read_u32(read)? as usize,
                },
                1 if visible == end - start => Source::Snapshot,
                2 if visible == 0 => {
                    let mut bytes = Vec::new();
                    if read.take(u64::from(end - start)).read_to_end(&mut bytes)?
                        != (end - start) as usize
                    {
                        return Err(Error::other("Truncated legacy fragment"));
                    }
                    Source::Fragment(bytes)
                }
                _ => return Err(Error::other("Invalid snapshot piece source")),
            };
            pieces.0.push(Piece { end, source });
        }
        Ok(pieces)
    }

    // Validate before publishing a snapshot. A reference must stay inside an
    // insertion for this object, even if another object's payload is adjacent.
    pub fn validate_sources(
        &mut self,
        key: &[u8],
        inserts: &[Vec<(usize, usize, &[u8])>],
        base: usize,
    ) -> Result<()> {
        let mut start = 0;
        for p in &mut self.0 {
            if let Source::Insert { group, offset } = &mut p.source {
                let runs =
                    inserts.get(*group).ok_or_else(|| Error::other("Invalid source group"))?;
                let i = runs.partition_point(|(_, end, _)| *end <= *offset);
                if !runs.get(i).is_some_and(|(lo, hi, object)| {
                    *object == key
                        && *lo <= *offset
                        && offset
                            .checked_add((p.end - start) as usize)
                            .is_some_and(|end| end <= *hi)
                }) {
                    return Err(Error::other("Invalid insertion source"));
                }
                *group += base;
            }
            start = p.end;
        }
        Ok(())
    }

    // An older snapshot's materialized object is authoritative, including
    // when it was overlaid onto history from another document.
    pub fn from_legacy(
        data: &[u8],
        edits: &[(usize, usize, super::Modification)],
        history: &[ModGroup],
        base: usize,
    ) -> Self {
        use super::ModKind;
        let physical = data.len() as u32;
        let baseline = edits.iter().rev().try_fold(physical, |len, (_, _, m)| {
            if m.kind == ModKind::Insert {
                len.checked_sub(m.count)
            } else {
                len.checked_add(m.count)
            }
        });
        let Some(len) = baseline else { return Self::baseline(physical) };
        let mut pieces = Self::baseline(len);
        for &(group, offset, m) in edits {
            if !m.fits_object(pieces.len() as usize, 1, u32::MAX) {
                return Self::baseline(physical);
            }
            if m.kind == ModKind::Insert {
                pieces.insert(m.offset, m.count, group, offset);
            } else {
                pieces.remove(m.offset..m.end());
            }
        }
        let mut start = 0;
        for p in &mut pieces.0 {
            if let Source::Insert { group, offset } = &mut p.source {
                if history[*group].data[*offset..*offset + (p.end - start) as usize]
                    == data[start as usize..p.end as usize]
                {
                    *group += base;
                } else {
                    p.source = Source::Snapshot;
                }
            }
            start = p.end;
        }
        pieces
    }
}
