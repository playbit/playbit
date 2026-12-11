//! Profile-local append intent and receipts. AP never receives this index.
use super::*;
use crate::store::{
    EntryId,
    bloblog::{self, Cursor},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Append {
    pub access: Access,
    pub volume: Id,
    pub log: EntryId,
    pub append: Id,
}

impl Append {
    fn encode_batch(&self, blobs: &[Vec<u8>]) -> Result<Vec<u8>> {
        bloblog::validate_blobs(blobs)?;
        let mut bytes = Vec::new();
        let size = blobs
            .iter()
            .try_fold(4usize, |n, blob| {
                n.checked_add(bloblog::ENTRY_HEADER_BYTES)?.checked_add(blob.len())
            })
            .ok_or(Error::LimitExceeded)?;
        bytes.try_reserve_exact(size).map_err(|_| Error::LimitExceeded)?;
        bytes.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
        let nonces =
            bloblog::append_nonces(self.access.account, self.volume, self.log, self.append);
        for (data, nonce) in blobs.iter().zip(nonces) {
            let hash = bloblog::entry_hasher(self.log, 1, nonce).update(data).finalize();
            let id = Id::from_bytes(hash.as_bytes()[..16].try_into().expect("ID width"));
            bytes.extend_from_slice(
                &bloblog::EntryHeader {
                    log: self.log,
                    id,
                    clock: 1,
                    nonce,
                    length: data.len() as u32,
                }
                .encode(),
            );
            bytes.extend_from_slice(data);
        }
        Ok(bytes)
    }
}

pub(crate) struct Upload {
    pub sequence: u64,
    pub intent: Append,
    pub bytes: Vec<u8>,
}

enum Limit {
    Pending = 1024,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Refusal {
    AccessDenied = 1,
    Conflict = 2,
    InvalidArgument = 3,
    Unsupported = 4,
}

impl Refusal {
    fn error(self) -> Error {
        match self {
            Self::AccessDenied => Error::AccessDenied("AP denied the append"),
            Self::Conflict => Error::AlreadyExists("AP has different contents for this append ID"),
            Self::InvalidArgument => Error::InvalidInput("AP refused the append request"),
            Self::Unsupported => Error::Unsupported("AP does not support this append"),
        }
    }
}

fn receipt(bytes: &[u8]) -> Result<(u64, &[u8], Option<Refusal>)> {
    let Some((record, status)) = bytes.split_at_checked(40) else {
        return Err(Error::corrupt("invalid append receipt"));
    };
    let refusal = match status {
        [] => None,
        [1] => Some(Refusal::AccessDenied),
        [2] => Some(Refusal::Conflict),
        [3] => Some(Refusal::InvalidArgument),
        [4] => Some(Refusal::Unsupported),
        _ => return Err(Error::corrupt("unknown append refusal")),
    };
    let sequence = u64::from_be_bytes(record[..8].try_into().expect("sequence width"));
    Ok((sequence, &record[8..], refusal))
}

impl Access {
    pub(crate) fn pin_bloblog_build(&mut self, build: &str) {
        self.build_id = Some(build.to_owned());
    }
}

fn identity(account: Id, volume: Id, log: EntryId, append: Id) -> String {
    format!("bloblog-id/{account}/{volume}/{log}/{append}")
}

fn counters(bytes: Option<&[u8]>) -> Result<(u64, u64)> {
    let Some(bytes) = bytes else { return Ok((0, 0)) };
    let pair: &[u8; 16] =
        bytes.try_into().map_err(|_| Error::corrupt("invalid append counters"))?;
    let next = u64::from_be_bytes(pair[..8].try_into().expect("counter width"));
    let count = u64::from_be_bytes(pair[8..].try_into().expect("counter width"));
    if count > next || count > Limit::Pending as u64 {
        return Err(Error::corrupt("invalid append count"));
    }
    Ok((next, count))
}

fn count_bytes(next: u64, count: u64) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&next.to_be_bytes());
    bytes[8..].copy_from_slice(&count.to_be_bytes());
    bytes
}

impl LocalStore {
    pub(crate) fn enqueue_bloblog(
        &self,
        mut intent: Append,
        blobs: &[Vec<u8>],
    ) -> Result<(Cursor, u64)> {
        let account = self.account.id;
        if intent.access.account != account || intent.access.invitation_peer.is_some() {
            return Err(Error::AccessDenied("append belongs to a different account"));
        }

        let bytes = intent.encode_batch(blobs)?;
        let hash = blake3::hash(&bytes);
        let identity = identity(account, intent.volume, intent.log, intent.append);
        let control = format!("bloblog-count/{account}");

        self.with_bloblog(
            &intent.access.clone(),
            intent.volume,
            intent.log,
            Permission::Write,
            true,
            |log, _| {
                let cursor = log.start_cursor();
                self.bind_bloblog_selection(&mut intent)?;
                let _guard = self.lock_profile()?;
                if bytes.len() > kvdb::VALUE_SIZE_MAX {
                    profile_format::enable_app_scopes(self, profile::format::BLOBLOG_PARTS)?;
                }
                let mut tx = self.metadata.begin_write(now_unix_secs())?;
                if let Some(previous) = tx.get(identity.as_bytes())? {
                    let (sequence, saved_hash, refusal) = receipt(previous.as_ref())?;
                    if saved_hash != hash.as_bytes() {
                        return Err(Error::AlreadyExists("append ID with different contents"));
                    }
                    if refusal == Some(Refusal::Conflict) {
                        return Err(Refusal::Conflict.error());
                    }
                    return Ok((cursor, sequence));
                }
                let (next, count) =
                    counters(tx.get(control.as_bytes())?.as_ref().map(|v| v.as_ref()))?;
                if count == Limit::Pending as u64 {
                    return Err(Error::LimitExceeded);
                }
                if next == 0
                    && let Some(descriptor) =
                        profile_format::publish_requirement(self, profile::format::BLOBLOG_OUTBOX)?
                {
                    tx.put(profile::format::KEY, &descriptor)?;
                }
                let seq = next.checked_add(1).ok_or(Error::LimitExceeded)?;
                let mut value = [0; 40];
                value[..8].copy_from_slice(&seq.to_be_bytes());
                value[8..].copy_from_slice(hash.as_bytes());
                tx.put(identity.as_bytes(), &value)?;
                tx.put(format!("bloblog-queue/{account}/{seq:020}").as_bytes(), &encode(&intent)?)?;
                let key = format!("bloblog-payload/{account}/{seq:020}");
                let root = bloblog::parts::prepare(&mut tx, &key, &bytes)?;
                tx.put(key.as_bytes(), &root)?;
                tx.put(control.as_bytes(), &count_bytes(seq, count + 1))?;
                tx.commit()?;
                self.changes.bloblog_queued();
                Ok((cursor, seq))
            },
        )
    }

    fn bind_bloblog_selection(&self, intent: &mut Append) -> Result<()> {
        if let Some(session) = intent.access.session_id()
            && let Some(grant) = self
                .personal_volume_selections(session)?
                .unwrap_or_default()
                .into_iter()
                .find(|grant| grant.volume == intent.volume)
        {
            intent.access.personal_incarnation = Some((intent.volume, grant.incarnation));
        }
        Ok(())
    }

    pub(crate) fn bloblog_uploads(
        &self,
        eligible: impl Fn(u64, Id, EntryId) -> bool,
        limit: usize,
    ) -> Result<Vec<Upload>> {
        let account = self.account.id;
        let prefix = format!("bloblog-queue/{account}/");
        let tx = self.metadata.begin_read()?;
        let mut uploads = Vec::with_capacity(limit);
        for item in tx.iter_from(prefix.as_bytes()) {
            let (key, value) = item?;
            let Some(suffix) = key.strip_prefix(prefix.as_bytes()) else { break };
            let sequence = std::str::from_utf8(suffix)
                .ok()
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|&n| n > 0 && suffix.len() == 20)
                .ok_or(Error::corrupt("invalid append position"))?;
            let intent: Append = decode(&value)?;
            if intent.access.account != account {
                return Err(Error::corrupt("append belongs to another account"));
            }
            if !eligible(sequence, intent.volume, intent.log) {
                continue;
            }
            let key = format!("bloblog-payload/{account}/{sequence:020}");
            let root = tx.get(key.as_bytes())?.ok_or(Error::corrupt("missing append payload"))?;
            let bytes = bloblog::parts::read(&key, root.as_ref(), |part, output| {
                output.extend_from_slice(
                    tx.get(part.as_bytes())?.ok_or(Error::corrupt("missing append part"))?.as_ref(),
                );
                Ok(())
            })?
            .into_owned();
            let saved = tx
                .get(identity(account, intent.volume, intent.log, intent.append).as_bytes())?
                .ok_or(Error::corrupt("missing append identity"))?;
            let (position, hash, _) = receipt(saved.as_ref())?;
            if position != sequence || hash != blake3::hash(&bytes).as_bytes() {
                return Err(Error::corrupt("append identity or payload mismatch"));
            }
            uploads.push(Upload { sequence, intent, bytes });
            if uploads.len() == limit {
                break;
            }
        }
        Ok(uploads)
    }

    pub(crate) fn bloblog_confirmed(
        &self,
        volume: Id,
        log: EntryId,
        append: Id,
        sequence: u64,
    ) -> Result<bool> {
        let tx = self.metadata.begin_read()?;
        let key = identity(self.account.id, volume, log, append);
        let record = tx.get(key.as_bytes())?.ok_or(Error::corrupt("missing append receipt"))?;
        let (stored, _, refusal) = receipt(record.as_ref())?;
        if stored != 0 && stored != sequence {
            return Err(Error::corrupt("append receipt position changed"));
        }
        if let Some(reason) = refusal {
            return Err(reason.error());
        }
        Ok(stored == 0)
    }

    #[cfg(all(not(target_os = "ios"), feature = "process"))]
    pub(crate) fn has_bloblog_uploads(&self) -> Result<bool> {
        let tx = self.metadata.begin_read()?;
        Ok(counters(
            tx.get(format!("bloblog-count/{}", self.account.id).as_bytes())?
                .as_ref()
                .map(|v| v.as_ref()),
        )?
        .1 != 0)
    }

    pub(crate) fn record_bloblog_result(
        &self,
        upload: &Upload,
        refusal: Option<Refusal>,
    ) -> Result<()> {
        let account = self.account.id;
        let sequence = upload.sequence;
        let intent = &upload.intent;
        let identity = identity(account, intent.volume, intent.log, intent.append);
        let control = format!("bloblog-count/{account}");
        let _guard = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        let prior = tx.get(identity.as_bytes())?.ok_or(Error::corrupt("missing append receipt"))?;
        let (position, saved_hash, previous) = receipt(prior.as_ref())?;
        let hash = blake3::hash(&upload.bytes);
        if saved_hash != hash.as_bytes() || position != 0 && position != sequence {
            return Err(Error::corrupt("append receipt identity mismatch"));
        }
        drop(prior);
        let settled = refusal.is_none() || refusal == Some(Refusal::Conflict);
        if position == 0 || !settled && previous.is_some() {
            return Ok(());
        }
        let mut record = [0; 41];
        record[8..40].copy_from_slice(hash.as_bytes());
        if settled {
            let (next, count) = counters(tx.get(control.as_bytes())?.as_ref().map(|v| v.as_ref()))?;
            if count == 0
                || !tx.del(format!("bloblog-queue/{account}/{sequence:020}").as_bytes())?
                || !bloblog::parts::remove(
                    &mut tx,
                    &format!("bloblog-payload/{account}/{sequence:020}"),
                )?
            {
                return Err(Error::corrupt("missing queued append"));
            }
            // On a conflict AP holds different bytes. This is the recovery copy.
            if refusal == Some(Refusal::Conflict) {
                let recovery = format!(
                    "bloblog-conflict/{account}/{}/{}/{}",
                    intent.volume, intent.log, intent.append
                );
                if tx.get(recovery.as_bytes())?.is_some() {
                    return Err(Error::corrupt("append conflict already archived"));
                }
                let root = bloblog::parts::prepare(&mut tx, &recovery, &upload.bytes)?;
                tx.put(recovery.as_bytes(), &root)?;
            }
            tx.put(control.as_bytes(), &count_bytes(next, count - 1))?;
        } else {
            record[..8].copy_from_slice(&sequence.to_be_bytes());
        }
        // Already-issued handles retain their error even if a later retry succeeds.
        let value = if let Some(reason) = refusal.or(previous) {
            record[40] = reason as u8;
            &record[..]
        } else {
            &record[..40]
        };
        tx.put(identity.as_bytes(), value)?;
        tx.commit()?;
        Ok(())
    }
}
