//! Exercise the actual ordered queue, optimistic races and restart boundary.
use super::*;
use myelin_session::{EvidencePipelineDescriptor, EvidenceReceipt, EvidenceRecord, EvidenceStage, OutboxMessage};
use myelin_session_runtime::{EvidenceAdapter, EvidenceAdapterError, EvidenceFailureKind, EvidenceRuntime, EvidenceRuntimeError};
use std::{path::Path, sync::Barrier};

const SESSION: [u8; 32] = [3; 32];

fn queue(path: &Path, count: usize) -> Arc<RocksSessionStore> {
    let store = Arc::new(RocksSessionStore::open(path).unwrap());
    let (verifier, signer) = consensus();
    let executor = BudgetExecutor { messages: count, ..BudgetExecutor::new() };
    let mut chain = SessionChain::create(config(&verifier), verifier.clone(), executor, store.clone()).unwrap();
    commit_budget_block(&mut chain, &verifier, &signer, 0);
    store
}

struct Adapter;

#[async_trait::async_trait]
impl EvidenceAdapter for Adapter {
    fn descriptor(&self) -> EvidencePipelineDescriptor {
        EvidencePipelineDescriptor::data_availability("t", [[11; 32], [12; 32]]).unwrap()
    }

    async fn collect_evidence(
        &self,
        _: &OutboxMessage,
        stage: &EvidenceStage,
        _: Option<&EvidenceReceipt>,
    ) -> Result<Vec<u8>, EvidenceAdapterError> {
        // Let both workers read the same revision before either can persist.
        tokio::task::yield_now().await;
        Ok(stage.name.as_bytes().to_vec())
    }

    fn verify_evidence(
        &self,
        _: &OutboxMessage,
        stage: &EvidenceStage,
        _: Option<&EvidenceReceipt>,
        bytes: &[u8],
    ) -> Result<(), EvidenceAdapterError> {
        assert_eq!(bytes, stage.name.as_bytes());
        Ok(())
    }
}

fn worker(store: &Arc<RocksSessionStore>) -> EvidenceRuntime<RocksSessionStore> {
    let mut worker = EvidenceRuntime::new(store.clone());
    worker.register(Arc::new(Adapter)).unwrap();
    worker
}

#[test]
fn outbox_page_seeks_past_deleted_keys_and_stops_at_the_captured_tip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(RocksSessionStore::open(dir.path()).unwrap());
    let (verifier, signer) = consensus();
    let executor = BudgetExecutor { messages: 3, ..BudgetExecutor::new() };
    let mut chain = SessionChain::create(config(&verifier), verifier.clone(), executor, store.clone()).unwrap();
    commit_budget_block(&mut chain, &verifier, &signer, 0);
    let first = store.pending_outbox(SESSION, 10).unwrap();
    assert_eq!(first.len(), 3);
    assert!(first.windows(2).all(|w| w[0].message.id < w[1].message.id));
    assert!(store.pending_outbox(SESSION, 0).unwrap().is_empty());
    let mut cursor = None;
    for (i, expected) in first.iter().enumerate() {
        let page = store.pending_outbox_page(SESSION, cursor, 1).unwrap();
        assert_eq!(page.deliveries, std::slice::from_ref(expected));
        cursor = page.next;
        assert_eq!(cursor.unwrap().through_height, 0);
        store.acknowledge_outbox(SESSION, expected.message.id).unwrap();
        if i == 0 {
            commit_budget_block(&mut chain, &verifier, &signer, 1);
        }
    }
    assert!(store.pending_outbox_page(SESSION, cursor, 1).unwrap().deliveries.is_empty());
    assert_eq!(store.pending_outbox(SESSION, 1).unwrap()[0].height, 1);
}

#[tokio::test]
async fn evidence_workers_isolate_revision_conflicts_and_converge_on_terminal_ack() {
    let dir = tempfile::tempdir().unwrap();
    let store = queue(dir.path(), 2);
    let deliveries = store.pending_outbox(SESSION, 2).unwrap();
    let first = &deliveries[0];
    let a = worker(&store);
    let b = worker(&store);
    let (left, right) = tokio::join!(a.advance_pending(SESSION, 2), b.advance_pending(SESSION, 2));
    let batches = [left.unwrap(), right.unwrap()];
    assert_eq!(batches.iter().map(|b| b.advances.len()).sum::<usize>(), 2);
    assert_eq!(batches.iter().map(|b| b.failures.len()).sum::<usize>(), 2);
    assert!(batches.iter().all(|b| b.scanned == 2 && b.failures.iter().all(|f| matches!(f.error, EvidenceFailureKind::Conflict(_)))));
    for delivery in &deliveries {
        assert_eq!(store.load_evidence(SESSION, delivery.message.id).unwrap().unwrap().revision, 0);
        assert!(matches!(store.acknowledge_outbox(SESSION, delivery.message.id), Err(StoreError::Conflict(_))));
    }
    let (left, right) = tokio::join!(a.advance_delivery(SESSION, first.clone()), b.advance_delivery(SESSION, first.clone()));
    let winner = left.unwrap();
    assert_eq!(winner, right.unwrap());
    assert!(winner.complete);
    assert_eq!(winner.revision, 1);
    assert_eq!(store.pending_outbox(SESSION, 2).unwrap(), deliveries[1..]);
    drop((a, b, store));
    let reopened = Arc::new(RocksSessionStore::open(dir.path()).unwrap());
    assert_eq!(worker(&reopened).advance_delivery(SESSION, first.clone()).await.unwrap(), winner);
    assert_eq!(reopened.load_evidence(SESSION, first.message.id).unwrap().unwrap().receipts.len(), 2);
}

#[tokio::test]
async fn evidence_terminal_before_ack_survives_restart_and_competing_acknowledgements() {
    let dir = tempfile::tempdir().unwrap();
    let store = queue(dir.path(), 1);
    let delivery = store.pending_outbox(SESSION, 1).unwrap().remove(0);
    let message = &delivery.message;
    let descriptor = Adapter.descriptor();
    let chain = |initial: u8| {
        let first = EvidenceReceipt::new(&descriptor, 0, [0; 32], vec![initial]).unwrap();
        let link = first.commitment(descriptor.commitment(), message.commitment());
        let partial = EvidenceRecord::append(None, SESSION, message, &descriptor, first).unwrap();
        let last = EvidenceReceipt::new(&descriptor, 1, link, vec![2]).unwrap();
        let terminal = EvidenceRecord::append(Some(&partial), SESSION, message, &descriptor, last).unwrap();
        (partial, terminal)
    };
    let (partial, terminal) = chain(1);
    store.compare_and_set_evidence(None, &partial).unwrap();
    assert!(matches!(store.compare_and_set_evidence(Some(0), &chain(3).1), Err(StoreError::Corrupt(_))));
    assert_eq!(store.load_evidence(SESSION, message.id).unwrap(), Some(partial));
    store.compare_and_set_evidence(Some(0), &terminal).unwrap();
    drop(store);
    let store = Arc::new(RocksSessionStore::open(dir.path()).unwrap());
    assert_eq!(store.pending_outbox(SESSION, 1).unwrap()[0], delivery);
    let start = Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                start.wait();
                store.acknowledge_outbox(SESSION, message.id).unwrap();
            });
        }
    });
    let retry = worker(&store).advance_delivery(SESSION, delivery.clone()).await.unwrap();
    assert!(retry.complete);
    assert!(store.pending_outbox(SESSION, 1).unwrap().is_empty());
    assert_eq!(store.load_evidence(SESSION, message.id).unwrap(), Some(terminal));
}

#[tokio::test]
async fn damaged_outbox_index_stops_the_scan_and_preserves_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let store = queue(dir.path(), 2);
    let deliveries = store.pending_outbox(SESSION, 2).unwrap();
    let key = |n: usize| [b"i".as_slice(), &SESSION, &deliveries[n].message.id].concat();
    drop(store);
    let db: OptimisticTransactionDB = OptimisticTransactionDB::open(&Options::default(), dir.path()).unwrap();
    let original = db.get(key(0)).unwrap().unwrap();
    db.put(key(0), db.get(key(1)).unwrap().unwrap()).unwrap();
    drop(db);
    let store = Arc::new(RocksSessionStore::open(dir.path()).unwrap());
    assert!(matches!(worker(&store).advance_pending(SESSION, 2).await, Err(EvidenceRuntimeError::Store(StoreError::Corrupt(_)))));
    assert!(matches!(store.acknowledge_outbox(SESSION, deliveries[0].message.id), Err(StoreError::Corrupt(_))));
    drop(store);
    let db: OptimisticTransactionDB = OptimisticTransactionDB::open(&Options::default(), dir.path()).unwrap();
    db.put(key(0), original).unwrap();
    drop(db);
    let reopened = RocksSessionStore::open(dir.path()).unwrap();
    assert_eq!(reopened.pending_outbox(SESSION, 10).unwrap(), deliveries);
    for delivery in deliveries {
        assert!(reopened.load_evidence(SESSION, delivery.message.id).unwrap().is_none());
    }
}
