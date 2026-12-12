//! Pending payloads are ordered by (session, height, id). A separate index
//! survives ACK so retries never need to scan historical or archived blocks.
use super::*;
use myelin_session::{OutboxCursor, OutboxPage};
use rocksdb::{ReadOptions, Transaction};

type Tx<'a> = Transaction<'a, OptimisticTransactionDB>;

#[derive(Clone, Copy)]
pub(super) struct Index {
    pub height: u64,
    pub acknowledged: bool,
}

impl Index {
    // Bind the status and position to this exact session/message key. A
    // damaged height or a copied index must never delete a different payload.
    pub fn encode(self, key: &[u8]) -> [u8; 41] {
        let mut value = [0; 41];
        value[..8].copy_from_slice(&self.height.to_be_bytes());
        value[8] = u8::from(self.acknowledged);
        let mut hash = blake3::Hasher::new();
        hash.update(b"myelin:outbox-index");
        hash.update(key);
        hash.update(&value[..9]);
        value[9..].copy_from_slice(hash.finalize().as_bytes());
        value
    }

    fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != 41 {
            return Err(StoreError::Corrupt("malformed outbox index".into()));
        }
        let index = Self { height: u64::from_be_bytes(bytes[..8].try_into().unwrap()), acknowledged: bytes[8] == 1 };
        if bytes != index.encode(key) {
            return Err(StoreError::Corrupt("outbox index checksum mismatch".into()));
        }
        Ok(index)
    }
}

/// Retention can release a payload only after its exact ACK survived.
pub(super) fn pending(tx: &Tx<'_>, session: Hash32, height: u64, id: Hash32) -> Result<bool, StoreError> {
    let key = outbox_index_key(session, id);
    let bytes = tx.get_for_update(&key, false).map_err(backend)?.ok_or_else(|| StoreError::Corrupt("missing outbox index".into()))?;
    let index = Index::decode(&key, &bytes)?;
    if index.height != height {
        return Err(StoreError::Corrupt("outbox index height mismatch".into()));
    }
    Ok(!index.acknowledged)
}

impl RocksSessionStore {
    pub(super) fn outbox_page(&self, session: Hash32, cursor: Option<OutboxCursor>, limit: usize) -> Result<OutboxPage, StoreError> {
        let mut page = OutboxPage::default();
        if limit == 0 {
            return Ok(page);
        }
        let module = self.load_genesis(session)?.config.consensus_module_commitment;
        let snapshot = self.db.snapshot();
        let head = snapshot
            .get(session_key(KEY_HEAD, session))
            .map_err(backend)?
            .ok_or_else(|| StoreError::Corrupt("outbox session has no head".into()))?;
        let tip = decode_head_for_session(&head, session)?.finalised_height;
        let prefix = session_key(KEY_OUTBOX, session);
        let mut start = prefix.clone();
        if let Some(cursor) = cursor {
            if cursor.after.0 > cursor.through_height || Some(cursor.through_height) > tip {
                return Err(StoreError::Conflict("outbox cursor outside session history".into()));
            }
            start = outbox_key(session, cursor.after.0, cursor.after.1);
            // Seek strictly after the last fixed-length key, even if it was deleted.
            start.push(0);
        }
        let mut bytes = 0;
        let mut entries = snapshot.iterator(IteratorMode::From(&start, Direction::Forward));
        while page.deliveries.len() < limit.min(1024) {
            let Some(item) = entries.next() else { return Ok(page) };
            let (key, value) = item.map_err(backend)?;
            if !key.starts_with(&prefix) {
                return Ok(page);
            }
            if key.len() != prefix.len() + 8 + 32 {
                return Err(StoreError::Corrupt("malformed outbox key".into()));
            }
            let height = u64::from_be_bytes(key[prefix.len()..prefix.len() + 8].try_into().unwrap());
            if Some(height) > tip {
                return Err(StoreError::Corrupt("outbox height beyond session head".into()));
            }
            if cursor.is_some_and(|c| height > c.through_height) {
                return Ok(page);
            }
            if !page.deliveries.is_empty() && value.len() > READ_PAGE_BYTES.saturating_sub(bytes) {
                break;
            }
            let message = OutboxMessage::decode(&value).map_err(corrupt)?;
            if key[prefix.len() + 8..] != message.id || message.consensus_module_commitment != module {
                return Err(StoreError::Corrupt("outbox key or module mismatch".into()));
            }
            let index_key = outbox_index_key(session, message.id);
            let expected = Index { height, acknowledged: false }.encode(&index_key);
            if snapshot.get(index_key).map_err(backend)?.as_deref() != Some(expected.as_slice()) {
                return Err(StoreError::Corrupt("outbox payload/index mismatch".into()));
            }
            bytes += value.len();
            page.deliveries.push(PendingDelivery { height, message });
        }
        if let Some(last) = page.deliveries.last() {
            page.next = Some(OutboxCursor {
                after: (last.height, last.message.id),
                through_height: cursor.map_or_else(|| tip.expect("checked nonempty queue"), |c| c.through_height),
            });
        }
        Ok(page)
    }

    pub(super) fn ack(&self, session: Hash32, id: Hash32) -> Result<(), StoreError> {
        // Two workers can observe the terminal receipt together. Re-read once
        // on an optimistic race so the losing ACK observes the winner's marker.
        let mut retried = false;
        loop {
            let tx = self.sync_transaction();
            let entry = Entry::load(&tx, session, id)?;
            if entry.message.is_none() {
                return Ok(());
            }
            if entry.evidence.as_ref().is_some_and(|record| !record.is_complete()) {
                return Err(StoreError::Conflict("outbox evidence is incomplete".into()));
            }
            let key = outbox_index_key(session, id);
            let ack = Index { height: entry.height, acknowledged: true }.encode(&key);
            tx.delete(outbox_key(session, entry.height, id)).map_err(backend)?;
            tx.put(key, ack).map_err(backend)?;
            match tx.commit().map_err(commit_error) {
                Err(StoreError::Conflict(_)) if !retried => retried = true,
                result => return result,
            }
        }
    }

    pub(super) fn append_evidence(&self, expected: Option<u64>, record: &EvidenceRecord) -> Result<(), StoreError> {
        let tx = self.sync_transaction();
        let entry = Entry::load(&tx, record.session_id, record.message_id)?;
        let message = entry.message.ok_or_else(|| StoreError::Conflict("outbox already acknowledged".into()))?;
        if entry.evidence.as_ref().map(|r| r.revision) != expected {
            return Err(StoreError::Conflict("evidence revision changed".into()));
        }
        record.validate_for(record.session_id, &message, &record.descriptor).map_err(corrupt)?;
        let previous = entry.evidence.as_ref().map_or(&[][..], |r| r.receipts.as_slice());
        if record.receipts.len() != previous.len() + 1
            || !record.receipts.starts_with(previous)
            || entry.evidence.is_some_and(|r| r.descriptor != record.descriptor)
        {
            return Err(StoreError::Corrupt("evidence must append exactly one receipt to the same pipeline".into()));
        }
        tx.put(evidence_key(record.session_id, record.message_id), record.encode().map_err(corrupt)?).map_err(backend)?;
        tx.commit().map_err(commit_error)
    }
}

struct Entry {
    height: u64,
    message: Option<OutboxMessage>,
    evidence: Option<EvidenceRecord>,
}

impl Entry {
    fn load(tx: &Tx<'_>, session: Hash32, id: Hash32) -> Result<Self, StoreError> {
        // All three reads share the transaction snapshot. Otherwise a racing
        // ACK could remove the payload between the index and payload reads.
        let snapshot = tx.snapshot();
        let mut options = ReadOptions::default();
        options.set_snapshot(&snapshot);
        let key = outbox_index_key(session, id);
        let bytes = tx
            .get_for_update_opt(&key, true, &options)
            .map_err(backend)?
            .ok_or_else(|| StoreError::NotFound("outbox message".into()))?;
        let index = Index::decode(&key, &bytes)?;
        let message = tx
            .get_for_update_opt(outbox_key(session, index.height, id), false, &options)
            .map_err(backend)?
            .map(|bytes| OutboxMessage::decode(&bytes).map_err(corrupt))
            .transpose()?;
        if index.acknowledged != message.is_none() || message.as_ref().is_some_and(|m| m.id != id) {
            return Err(StoreError::Corrupt("outbox index/payload mismatch".into()));
        }
        let evidence = tx
            .get_for_update_opt(evidence_key(session, id), true, &options)
            .map_err(backend)?
            .map(|bytes| EvidenceRecord::decode(&bytes).map_err(corrupt))
            .transpose()?;
        if let Some(record) = &evidence {
            if let Some(message) = &message {
                record.validate_for(session, message, &record.descriptor).map_err(corrupt)?;
            } else if record.session_id != session || record.message_id != id || !record.is_complete() {
                return Err(StoreError::Corrupt("invalid acknowledged evidence".into()));
            }
        }
        Ok(Self { height: index.height, message, evidence })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbox_index_binds_identity_height_and_acknowledgement() {
        let key = outbox_index_key([1; 32], [2; 32]);
        let pending = Index { height: 42, acknowledged: false };
        let bytes = pending.encode(&key);
        assert_eq!(bytes, pending.encode(&key));
        for changed in [Index { height: 43, ..pending }, Index { acknowledged: true, ..pending }] {
            let encoded = changed.encode(&key);
            assert_ne!(bytes[9..], encoded[9..]);
            let decoded = Index::decode(&key, &encoded).unwrap();
            assert_eq!((decoded.height, decoded.acknowledged), (changed.height, changed.acknowledged));
        }
        for other in [outbox_index_key([3; 32], [2; 32]), outbox_index_key([1; 32], [3; 32])] {
            assert_ne!(bytes, pending.encode(&other));
            assert!(matches!(Index::decode(&other, &bytes), Err(StoreError::Corrupt(_))));
        }
        assert!(matches!(Index::decode(&key, &bytes[..40]), Err(StoreError::Corrupt(_))));
        for i in 0..bytes.len() {
            let mut damaged = bytes;
            damaged[i] ^= 1;
            assert!(matches!(Index::decode(&key, &damaged), Err(StoreError::Corrupt(_))));
        }
    }
}
