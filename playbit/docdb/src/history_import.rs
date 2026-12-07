//! Bounded replay of the history packets that SyncHelper writes to a log.
use super::{Doc, ModGroup, ModKind, Range, UUID, read_u32};
use std::{
    collections::HashSet,
    io::{Error, Result},
};

pub(super) const OBJECT_BYTES: u32 = 16 * 1024 * 1024;
const IMPORT_WORK: usize = 128 * 1024 * 1024;
const HISTORY_MAGIC: u32 = 0x88a5a221;

/// A staged, read-only import. Discard it on error, and publish the document
/// only after all transaction dependencies have been resolved.
pub struct HistoryImport {
    doc: Doc,
    applied: HashSet<UUID>,
    pending: Vec<ModGroup>,
    budget: usize,
}

impl Default for HistoryImport {
    fn default() -> Self {
        Self { doc: Doc::new(), applied: HashSet::new(), pending: Vec::new(), budget: IMPORT_WORK }
    }
}

impl HistoryImport {
    pub fn push(&mut self, mut packet: &[u8]) -> Result<()> {
        charge(&mut self.budget, 1 + packet.len())?;
        if read_u32(&mut packet)? != HISTORY_MAGIC {
            return Err(Error::other("Expected a DocDB history packet"));
        }
        let count = read_u32(&mut packet)?;
        for _ in 0..count {
            let group = ModGroup::deserialize(&mut packet)?;
            charge(&mut self.budget, group_work(&group))?;
            if group.abstract_id == UUID::zero()
                || group.modifications.iter().any(|m| m.end() > OBJECT_BYTES)
            {
                return Err(Error::other("Invalid transaction identity or modification size"));
            }
            if let Some(group) = self.apply_or_defer(group)? {
                self.pending.push(group);
            }
        }
        if !packet.is_empty() {
            return Err(Error::other("Unexpected bytes after DocDB history packet"));
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Doc> {
        while !self.pending.is_empty() {
            let count = self.pending.len();
            for group in std::mem::take(&mut self.pending) {
                if let Some(group) = self.apply_or_defer(group)? {
                    self.pending.push(group);
                }
            }
            if self.pending.len() == count {
                return Err(Error::other("The log is missing DocDB transaction data"));
            }
        }
        Ok(self.doc)
    }

    fn apply_or_defer(&mut self, mut group: ModGroup) -> Result<Option<ModGroup>> {
        charge(&mut self.budget, 1)?;
        let already_applied = self.applied.contains(&group.abstract_id);
        if !self.doc.can_reach_head_from(group.z_base) || (!group.has_bytes && !already_applied) {
            return Ok(Some(group));
        }
        // A repeated group may describe a new route to the same changes.
        let advances_head = self.doc.resolve_history(&mut group, Some(&mut self.budget), false)?;
        if advances_head == already_applied {
            return Err(Error::other("Conflicting DocDB transaction history"));
        }
        if already_applied {
            return Ok(None);
        }
        let mut view = Vec::new();
        for (i, (payload, item)) in group.edits_with_offsets().enumerate() {
            let m = item.modification;
            let object = self.doc.objects.get(item.object_key);
            let len = object.map_or(0, |object| object.physical_len());
            let actions = object.map_or(0, |object| object.applied_actions);
            let ranges = object.map_or(0, |object| object.ranges.len());
            let end = m.end() as usize;
            if !m.fits_object(len, actions, OBJECT_BYTES) {
                return Err(Error::other("Invalid modification for the current object"));
            }
            let hide_work = object.map_or(0, |o| {
                let shifts_tail = matches!(m.kind, ModKind::Insert | ModKind::Remove);
                let pieces = if shifts_tail || matches!(m.kind, ModKind::Hide | ModKind::Show) {
                    o.pieces.replay_work(m.offset..m.end(), shifts_tail)
                } else {
                    0
                };
                o.hidden.replay_work(m) + pieces
            });
            let range_work = (ranges + 2) * size_of::<Range>();
            let work = match m.kind {
                ModKind::Insert => (len - m.offset as usize) * 2 + range_work,
                ModKind::Remove => len - end + range_work,
                ModKind::Hide | ModKind::Show => len - m.offset as usize,
                ModKind::Range => range_work,
                ModKind::Set => end.saturating_sub(len),
                _ => 0,
            };
            charge(
                &mut self.budget,
                work + hide_work + item.bytes.len() + item.object_key.len() + 64,
            )?;
            if let Some(edit) = Doc::apply(
                &mut self.doc.objects,
                &self.doc.history,
                &group.data,
                payload,
                m,
                item.object_key,
            )? {
                view.push((i, edit));
            }
        }
        group.view = view;
        self.applied.insert(group.abstract_id);
        self.doc.history.push(group);
        Ok(None)
    }
}

fn group_work(group: &ModGroup) -> usize {
    128 + group.data.len() + group.modifications.len() * 2 * size_of::<super::Modification>()
}

pub(super) fn charge_rebase(budget: &mut usize, route: &ModGroup, group: &ModGroup) -> Result<()> {
    // Bound both retained routes and pairwise key comparisons.
    let comparisons = route.modifications.len().saturating_mul(group.modifications.len());
    let route_key_bytes =
        route.iter(false).fold(0usize, |n, item| n.saturating_add(item.object_key.len()));
    let work =
        route_key_bytes.saturating_mul(group.modifications.len()).saturating_add(comparisons);
    charge(budget, group_work(route).saturating_add(work))
}

pub(super) fn charge(budget: &mut usize, work: usize) -> Result<()> {
    *budget = budget.checked_sub(work).ok_or_else(|| Error::other("DocDB import is too large"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RNG;

    #[derive(Default)]
    struct Counter(u8);

    impl RNG for Counter {
        fn secure_random_bytes(&mut self, bytes: *mut u8, len: usize) {
            // Single-bit IDs keep the deterministic XOR heads unique.
            let id = 1u128 << self.0;
            self.0 += 1;
            assert_eq!(len, 16);
            unsafe { std::slice::from_raw_parts_mut(bytes, len) }
                .copy_from_slice(&id.to_le_bytes());
        }
    }

    #[test]
    fn history_import_resolves_out_of_order_packets_and_deduplicates_replays() {
        let (mut source, mut random) = (Doc::new(), Counter::default());
        source.mod_insert(b"root/0", 0, b"abc");
        let mut first = Vec::new();
        source.serialize_history(&mut first, 0, 1, &mut random).unwrap();
        source.mod_insert(b"root/0", 3, b"def");
        let mut second = Vec::new();
        source.serialize_history(&mut second, 1, 2, &mut random).unwrap();

        let mut import = HistoryImport::default();
        import.push(&second).unwrap();
        import.push(&first).unwrap();
        import.push(&first).unwrap();
        let doc = import.finish().unwrap();
        assert_eq!(doc.get_history_len(), 2);
        assert_eq!(doc.get_data(b"root/0"), b"abcdef");

        let mut incomplete = HistoryImport::default();
        incomplete.push(&second).unwrap();
        assert!(incomplete.finish().is_err());
    }

    #[test]
    fn repeated_group_connects_a_third_writers_base() {
        // C learns about B after editing locally. Its packet carries B at a new
        // base without copying B's payload, followed by a change based on both.
        let mut import = HistoryImport::default();
        let mut writer_packet = |key, seed| {
            let mut writer = Doc::new();
            writer.mod_set(key, 0, &[1]);
            let packet =
                crate::SyncHelper::default().query(&mut writer, &mut Counter(seed)).unwrap();
            import.push(&packet).unwrap();
            packet
        };
        writer_packet(b"a", 0);
        let b = writer_packet(b"b", 1);
        let (mut c, mut sync, mut rng) = (Doc::new(), crate::SyncHelper::default(), Counter(3));
        c.mod_set(b"c", 0, &[1]);
        sync.import(&mut c, &mut b.as_slice(), &mut rng);
        c.mod_set(b"d", 0, &[4]);
        import.push(&sync.query(&mut c, &mut rng).unwrap()).unwrap();
        let doc = import.finish().unwrap();
        assert_eq!(doc.get_history_len(), 4);
        assert_eq!(doc.get_data(b"d"), &[4]);
    }

    #[test]
    fn append_work_is_proportional_to_the_rows_added() {
        // Generate one table transaction per batch and replay 4,096 tail appends.
        let (mut source, mut import) = (Doc::new(), HistoryImport::default());
        for batch in 0..32 {
            for row in batch * 128..(batch + 1) * 128 {
                source.mod_insert(b"Table:Row/", row * 16, &u128::from(row).to_le_bytes());
            }
            let mut packet = Vec::new();
            source
                .serialize_history(
                    &mut packet,
                    batch as usize,
                    batch as usize + 1,
                    &mut Counter(batch as u8),
                )
                .unwrap();
            import.push(&packet).unwrap();
        }
        assert_eq!(
            import.finish().unwrap().get_data(b"Table:Row/"),
            source.get_data(b"Table:Row/")
        );
    }

    #[test]
    fn conflicting_later_hop_leaves_the_original_routes_intact() {
        // A scalar-width conflict follows a successful rebase across another key.
        let (mut doc, mut rng) = (Doc::new(), Counter(0));
        doc.mod_set(b"a", 0, &[1]);
        doc.commit_transaction(&mut rng);
        doc.mod_set(b"b", 0, &[2, 2]);
        doc.commit_transaction(&mut rng);
        let routes = doc.down.len();
        let mut peer = Doc::new();
        peer.mod_set(b"b", 0, &[3]);
        let mut packet = Vec::new();
        peer.serialize_history(&mut packet, 0, 1, &mut Counter(3)).unwrap();
        assert!(doc.import(&mut packet.as_slice(), &mut rng).is_err());
        assert_eq!(doc.down.len(), routes);
        assert!(!doc.can_reach_head_from(peer.z_head));
        assert_eq!(doc.get_data(b"b"), &[2, 2]);
    }

    #[test]
    fn history_import_rejects_truncated_packets_and_invalid_edits() {
        let (mut source, mut random) = (Doc::new(), Counter::default());
        source.mod_insert(b"root/0", 0, b"x");
        let mut packet = Vec::new();
        source.serialize_history(&mut packet, 0, 1, &mut random).unwrap();
        // The modification is the final 16 bytes. Change its offset while
        // leaving the packet syntactically intact.
        let offset = packet.len() - 12;
        for bad in [1, OBJECT_BYTES, u32::MAX] {
            packet[offset..offset + 4].copy_from_slice(&bad.to_le_bytes());
            assert!(HistoryImport::default().push(&packet).is_err());
        }
        packet[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(HistoryImport::default().push(&packet).is_err());
    }
}
